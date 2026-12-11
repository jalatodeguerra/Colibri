//! Formatting expressions, chains, calls, match arms, closures, and literals.

use std::cell::Cell;
use std::rc::Rc;

use super::super::doc::{Doc, concat, group, indent, join, render, shared, text};
use super::{BRACE, BRACKET, Fmt, ListSpec, PADDED_BRACE, PAREN, is_nil, open_end, stmt_open_end};
use crate::TokenKind;
use crate::ast::*;

/// The widest item (in columns) a list may have to be filled instead of one item per line.
const FILL_ITEM_WIDTH: usize = 12;

/// The binding power of `a or b`.
const OR_POWER: u8 = 2;

/// Whether `e` is a "simple" list item, one that a list fills lines with (documented in
/// ARCHITECTURE section 12): a number, `true`/`false`, `none`, a char, a string written on one
/// line, a plain name, or a negated number. Calls, field accesses, operators, nested
/// collections and struct literals are not simple.
fn is_simple_item(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::Char(_)
        | ExprKind::Bool(_)
        | ExprKind::None
        | ExprKind::Str(_)
        | ExprKind::Ident(_) => true,
        ExprKind::Unary {
            op: UnOp::Neg,
            expr,
        } => matches!(expr.kind, ExprKind::Int(_) | ExprKind::Float(_)),
        _ => false,
    }
}

/// The width of `doc` if it is nothing but text on a single line (no comments around it).
fn plain_width(doc: &Doc) -> Option<usize> {
    match doc {
        Doc::Text(s) if !s.contains('\n') => Some(s.chars().count()),
        Doc::Concat(parts) => {
            let mut total = 0;
            for part in parts {
                if !is_nil(part) {
                    total += plain_width(part)?;
                }
            }
            Some(total)
        }
        _ => None,
    }
}

fn binop_text(op: BinOp) -> &'static str {
    match op {
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "/",
        BinOp::Rem => "%",
        BinOp::Eq => "==",
        BinOp::Ne => "!=",
        BinOp::Lt => "<",
        BinOp::Le => "<=",
        BinOp::Gt => ">",
        BinOp::Ge => ">=",
        BinOp::And => "&&",
        BinOp::Or => "||",
        BinOp::Is => "is",
        BinOp::BitOr => "|",
        BinOp::BitXor => "^",
        BinOp::BitAnd => "&",
        BinOp::Shl => "<<",
        BinOp::Shr => ">>",
    }
}

/// The binding power of a binary operator (the parser's table).
fn binop_power(op: BinOp) -> u8 {
    match op {
        BinOp::Or => 4,
        BinOp::And => 6,
        BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => 8,
        BinOp::Is => 10,
        BinOp::BitOr => 12,
        BinOp::BitXor => 14,
        BinOp::BitAnd => 16,
        BinOp::Shl | BinOp::Shr => 18,
        BinOp::Add | BinOp::Sub => 22,
        BinOp::Mul | BinOp::Div | BinOp::Rem => 24,
    }
}

/// A line that starts with these operators continues the previous statement (DESIGN §3.2), so
/// a long chain breaks before them. Every other operator stays at the end of its line: a line
/// ending with an operator continues too, in every context.
fn breaks_before(op: &str) -> bool {
    matches!(op, "&&" | "||" | "or")
}

/// Whether an expression ends in a construct with a body that spans lines (a closure with a
/// block, a `match`), so that a call whose last argument it is can keep it on the line of the
/// call: `print(xs.any(fn(x) {`.
fn huggable(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Closure(c) => matches!(*c.body, FnBody::Block(_)),
        ExprKind::Match { .. } | ExprKind::Block(_) | ExprKind::Unsafe(_) => true,
        ExprKind::Call { args, .. } => args.last().is_some_and(|a| huggable(&a.value)),
        ExprKind::Binary { rhs, .. } | ExprKind::Or { rhs, .. } => huggable(rhs),
        _ => false,
    }
}

/// One operand and the operator that precedes it, flattened from a left-nested chain.
struct Operand<'e> {
    op: &'static str,
    expr: &'e Expr,
    /// Where the operator is (for comments before it).
    op_pos: u32,
}

impl<'a> Fmt<'a> {
    fn arg(&mut self, a: &Arg) -> Doc {
        let start = a.name.as_ref().map_or(a.value.span.start, |n| n.span.start);
        self.element(start, a.value.span.end, |f| {
            let value = f.expr(&a.value);
            match &a.name {
                Some(n) => concat(vec![text(format!("{}: ", n.name)), value]),
                None => value,
            }
        })
    }

    /// `(a, b)` of a call. A last argument that is a closure with a block body stays on the
    /// line of the call (`f(a, fn(x) {`) when the start of the call fits.
    fn call_args(&mut self, args: &[Arg], close: u32) -> Doc {
        let open_c = self.open_comments(close);
        let items: Vec<Doc> = args.iter().map(|a| shared(self.arg(a))).collect();
        let hug_candidate = args.last().is_some_and(|a| huggable(&a.value))
            && items.last().is_some_and(Doc::forced)
            && items[..items.len() - 1].iter().all(|d| !d.forced())
            && is_nil(&open_c);
        let hug = hug_candidate
            .then(|| concat(vec![text("("), join(&text(", "), items.clone()), text(")")]));
        let parts = self.list_parts(PAREN, close, open_c, items);
        match hug {
            Some(hug) if !parts.magic && !parts.dangling => {
                Doc::Either(Box::new(hug), Box::new(parts.doc))
            }
            _ => parts.doc,
        }
    }

    fn index_args(&mut self, args: &[IndexArg], close: u32) -> Doc {
        let open_c = self.open_comments(close);
        let items = args
            .iter()
            .map(|a| match a {
                IndexArg::Expr(e) => self.element(e.span.start, e.span.end, |f| f.expr(e)),
                IndexArg::Type(t) => self.element(t.span.start, t.span.end, |f| f.ty(t)),
            })
            .collect();
        self.list(BRACKET, close, items, open_c)
    }

    fn postfix(&mut self, op: &Expr) -> Doc {
        let close = op.span.end.saturating_sub(1);
        match &op.kind {
            ExprKind::Call { args, .. } => self.call_args(args, close),
            ExprKind::Field { name, .. } => text(format!(".{}", name.name)),
            ExprKind::TupleIndex { index, .. } => text(format!(".{index}")),
            ExprKind::Index { args, .. } => self.index_args(args, close),
            ExprKind::Try(_) => text("?"),
            _ => unreachable!("postfix is only called on postfix operations"),
        }
    }

    /// A chain of calls, fields, indexes and `?`. With two or more method calls it may break
    /// before each `.method(..)`, indented, when it does not fit on one line.
    fn chain(&mut self, e: &Expr) -> Doc {
        let mut ops: Vec<&Expr> = Vec::new();
        let mut cur = e;
        while let ExprKind::Call { callee: base, .. }
        | ExprKind::Field { base, .. }
        | ExprKind::TupleIndex { base, .. }
        | ExprKind::Index { base, .. }
        | ExprKind::Try(base) = &cur.kind
        {
            ops.push(cur);
            cur = base;
        }
        ops.reverse();
        let mut base = self.expr(cur);
        // `0 .0` is the field `0` of the number `0`; printed as `0.0` it would be a float.
        if matches!(cur.kind, ExprKind::Int(_) | ExprKind::Float(_))
            && matches!(
                ops.first().map(|o| &o.kind),
                Some(ExprKind::TupleIndex { .. })
            )
        {
            base = concat(vec![base, text(" ")]);
        }
        // A `.name(` can start a line, unless `.Name` would be read as a match arm.
        let breakable = |i: usize| {
            matches!(&ops[i].kind, ExprKind::Field { name, .. } if !name.name.starts_with(char::is_uppercase))
                && matches!(ops.get(i + 1).map(|o| &o.kind), Some(ExprKind::Call { .. }))
        };
        let mut starts: Vec<usize> = (0..ops.len()).filter(|&i| breakable(i)).collect();
        if starts.len() < 2 {
            let mut parts = vec![base];
            for op in &ops {
                parts.push(self.postfix(op));
            }
            return concat(parts);
        }
        // Keep `module.fn(...)` as the chain head in 2-call chains (`fs.write(...).expect(...)`),
        // so chains break at `.expect(...)` instead of between `fs` and `.write`.
        if starts.len() == 2 && starts[0] == 0 && matches!(cur.kind, ExprKind::Ident(_)) {
            starts.remove(0);
        }
        let mut head = vec![base];
        for op in &ops[..starts[0]] {
            head.push(self.postfix(op));
        }
        let mut any_comment = false;
        if starts[0] > 0 {
            let head_end = ops[starts[0] - 1].span.end;
            let before = self.next;
            head.push(self.flush_inside(head_end));
            head.push(self.take_trailing(head_end));
            any_comment |= self.next != before;
        }
        let mut links: Vec<Doc> = Vec::new();
        let mut leading: Vec<Doc> = Vec::new();
        for (k, &start) in starts.iter().enumerate() {
            let end = starts.get(k + 1).copied().unwrap_or(ops.len());
            let before = self.next;
            let lead = match &ops[start].kind {
                ExprKind::Field { name, .. } => self.take_leading(name.span.start),
                _ => Doc::Nil,
            };
            any_comment |= self.next != before;
            leading.push(lead);
            let mut docs: Vec<Doc> = ops[start..end].iter().map(|op| self.postfix(op)).collect();
            // A trailing comment after the last link belongs to the whole expression.
            if end < ops.len() {
                let link_end = ops[end - 1].span.end;
                docs.push(self.flush_inside(link_end));
                docs.push(self.take_trailing(link_end));
            }
            links.push(shared(concat(docs)));
        }
        let head = shared(concat(head));
        let flat_ok =
            !any_comment && !head.forced() && links[..links.len() - 1].iter().all(|l| !l.forced());
        let flat = concat(
            std::iter::once(head.clone())
                .chain(links.iter().cloned())
                .collect(),
        );
        let broken = group(concat(vec![
            head,
            indent(concat(
                links
                    .into_iter()
                    .zip(leading)
                    .map(|(link, lead)| concat(vec![Doc::SoftLine, lead, link]))
                    .collect(),
            )),
        ]));
        if flat_ok {
            Doc::Either(Box::new(flat), Box::new(broken))
        } else {
            broken
        }
    }

    /// Splits a left-nested chain of operators of one precedence into its operands.
    fn operands<'e>(&self, e: &'e Expr) -> (&'e Expr, Vec<Operand<'e>>) {
        let power = match &e.kind {
            ExprKind::Binary { op, .. } => binop_power(*op),
            _ => OR_POWER,
        };
        let mut rest: Vec<Operand<'e>> = Vec::new();
        let mut cur = e;
        loop {
            let (op, lhs, rhs) = match &cur.kind {
                ExprKind::Binary { op, lhs, rhs } if binop_power(*op) == power => {
                    (binop_text(*op), lhs, rhs)
                }
                ExprKind::Or { lhs, rhs } if power == OR_POWER => ("or", lhs, rhs),
                _ => break,
            };
            let op_pos = self.toks[self.tok_from(lhs.span.end)..]
                .first()
                .map_or(rhs.span.start, |t| t.start);
            rest.push(Operand {
                op,
                expr: rhs,
                op_pos,
            });
            cur = lhs;
        }
        rest.reverse();
        (cur, rest)
    }

    fn binary_chain(&mut self, e: &Expr) -> Doc {
        let (first, rest) = self.operands(e);
        let first_doc = shared(self.element(first.span.start, first.span.end, |f| f.expr(first)));
        let count = rest.len();
        let mut broken = Vec::new();
        let mut flat = vec![first_doc.clone()];
        let mut inline_ok = !first_doc.forced();
        for (i, operand) in rest.iter().enumerate() {
            let before = breaks_before(operand.op);
            let (suffixes, lead, _) = self.take_leading_parts(if before {
                operand.op_pos
            } else {
                operand.expr.span.start
            });
            // A trailing comment after the last operand belongs to the whole expression.
            let rhs = shared(if i + 1 == count {
                self.expr(operand.expr)
            } else {
                self.operand(operand.expr)
            });
            inline_ok &= is_nil(&lead) && is_nil(&suffixes) && (i + 1 == count || !rhs.forced());
            flat.push(text(format!(" {} ", operand.op)));
            flat.push(rhs.clone());
            broken.push(if before {
                concat(vec![
                    suffixes,
                    Doc::Line,
                    lead,
                    text(format!("{} ", operand.op)),
                    rhs,
                ])
            } else {
                concat(vec![
                    text(format!(" {}", operand.op)),
                    suffixes,
                    Doc::Line,
                    lead,
                    rhs,
                ])
            });
        }
        let broken = group(concat(vec![first_doc, indent(concat(broken))]));
        // `a + match x { .. }`: when only the last operand spans lines, it stays on the line of
        // the operator.
        if inline_ok && broken.forced() {
            Doc::Either(Box::new(concat(flat)), Box::new(broken))
        } else {
            broken
        }
    }

    fn operand(&mut self, e: &Expr) -> Doc {
        self.element(e.span.start, e.span.end, |f| f.expr(e))
    }

    fn opt_expr(&mut self, e: &Option<Box<Expr>>) -> Doc {
        match e {
            Some(e) => self.expr(e),
            None => Doc::Nil,
        }
    }

    pub(super) fn expr(&mut self, e: &Expr) -> Doc {
        match &e.kind {
            ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::Char(_) | ExprKind::Str(_) => {
                text(self.slice(e.span))
            }
            ExprKind::Bool(b) => text(if *b { "true" } else { "false" }),
            ExprKind::None => text("none"),
            ExprKind::Ident(id) => text(id.name.clone()),
            ExprKind::SelfValue => text("self"),
            ExprKind::List(items) => {
                let close = e.span.end.saturating_sub(1);
                let open_c = self.open_comments(close);
                let docs: Vec<Doc> = items
                    .iter()
                    .map(|a| self.element(a.span.start, a.span.end, |f| f.expr(a)))
                    .collect();
                // The magic trailing comma keeps one item per line, unless some items share a
                // line: that is a filled list (our own output), which is filled again.
                let one_per_line = items
                    .windows(2)
                    .all(|w| self.sl(w[0].span.end, w[1].span.start).contains('\n'));
                let widths: Option<Vec<usize>> = if items.iter().all(is_simple_item) {
                    docs.iter().map(plain_width).collect()
                } else {
                    None
                }
                .filter(|w: &Vec<usize>| w.iter().all(|&n| n <= FILL_ITEM_WIDTH));
                match widths {
                    Some(widths) if is_nil(&open_c) && !(self.magic(close) && one_per_line) => {
                        self.filled_list(close, docs, &widths)
                    }
                    _ => self.list(BRACKET, close, docs, open_c),
                }
            }
            ExprKind::Map(entries) => {
                let close = e.span.end.saturating_sub(1);
                let open_c = self.open_comments(close);
                if entries.is_empty() {
                    if let Some(colon) = self.toks[self.tok_from(e.span.start)..]
                        .iter()
                        .take_while(|t| t.start < close)
                        .find(|t| t.kind == TokenKind::Colon)
                    {
                        let item = self.element(colon.start, colon.end, |_| text(":"));
                        let spec = ListSpec {
                            trailing_comma: false,
                            ..BRACE
                        };
                        return self.list(spec, close, vec![item], open_c);
                    }
                    return concat(vec![
                        text("{"),
                        open_c,
                        text(":"),
                        self.dangling(close, None),
                        text("}"),
                    ]);
                }
                let docs = entries
                    .iter()
                    .map(|(k, v)| {
                        self.element(k.span.start, v.span.end, |f| {
                            concat(vec![f.expr(k), text(": "), f.expr(v)])
                        })
                    })
                    .collect();
                self.list(BRACE, close, docs, open_c)
            }
            ExprKind::Tuple(items) => {
                let close = e.span.end.saturating_sub(1);
                if items.is_empty() {
                    return self.empty_parens(close);
                }
                let open_c = self.open_comments(close);
                let docs = items
                    .iter()
                    .map(|a| self.element(a.span.start, a.span.end, |f| f.expr(a)))
                    .collect();
                let spec = ListSpec {
                    force_comma: items.len() == 1,
                    ..PAREN
                };
                self.list(spec, close, docs, open_c)
            }
            ExprKind::Paren(inner) => {
                let lead = self.take_leading(inner.span.start);
                let doc = self.expr(inner);
                let tail = concat(vec![
                    self.flush_inside(inner.span.end),
                    self.take_trailing(inner.span.end),
                ]);
                group(concat(vec![
                    text("("),
                    indent(concat(vec![Doc::SoftLine, lead, doc, tail])),
                    Doc::SoftLine,
                    text(")"),
                ]))
            }
            ExprKind::DotVariant { name, args } => {
                let mut parts = vec![text(format!(".{}", name.name))];
                if let Some(args) = args {
                    parts.push(self.call_args(args, e.span.end.saturating_sub(1)));
                }
                concat(parts)
            }
            ExprKind::StructLit { ty, fields, base } => {
                let close = e.span.end.saturating_sub(1);
                let ty = self.ty(ty);
                let open_c = self.open_comments(close);
                let mut docs: Vec<_> = fields
                    .iter()
                    .map(|fi| {
                        let end = fi.value.span.end.max(fi.name.span.end);
                        self.element(fi.name.span.start, end, |f| {
                            if fi.shorthand {
                                text(fi.name.name.clone())
                            } else {
                                concat(vec![text(format!("{}: ", fi.name.name)), f.expr(&fi.value)])
                            }
                        })
                    })
                    .collect();
                if let Some(base) = base {
                    let start = self.toks[..self.tok_from(base.span.start)]
                        .iter()
                        .rfind(|t| t.kind == TokenKind::DotDot)
                        .map_or_else(|| base.span.start.saturating_sub(2), |t| t.start);
                    docs.push(self.element(start, base.span.end, |f| {
                        concat(vec![text(".."), f.expr(base)])
                    }));
                }
                let list = self.list(PADDED_BRACE, close, docs, open_c);
                concat(vec![ty, text(" "), list])
            }
            ExprKind::Unary { op, expr } => {
                let sign = match op {
                    UnOp::Neg => "-",
                    UnOp::Not => "!",
                    UnOp::BitNot => "~",
                };
                concat(vec![text(sign), self.expr(expr)])
            }
            ExprKind::Go(call) => concat(vec![text("go "), self.expr(call)]),
            ExprKind::Binary { .. } | ExprKind::Or { .. } => self.binary_chain(e),
            ExprKind::Range {
                start,
                end,
                inclusive,
            } => concat(vec![
                self.opt_expr(start),
                text(if *inclusive { "..=" } else { ".." }),
                self.opt_expr(end),
            ]),
            ExprKind::Cast { expr, ty } => concat(vec![self.expr(expr), text(" as "), self.ty(ty)]),
            ExprKind::OrHandler {
                lhs,
                binding,
                handler,
            } => {
                let mut parts = vec![self.expr(lhs), text(" or ")];
                if let Some(b) = binding {
                    parts.push(text(format!("|{}| ", b.name)));
                }
                // `or return x` and `or |e| => x` written without braces (the parser makes a
                // block whose span equals the inner statement/expression's) keep their bare form.
                match (handler.stmts.as_slice(), &handler.tail) {
                    ([only], None) if handler.span == only.span => {
                        parts.push(self.stmt(only));
                    }
                    ([], Some(tail)) if handler.span == tail.span => {
                        parts.push(text("=> "));
                        parts.push(self.take_leading(tail.span.start));
                        parts.push(self.expr(tail));
                    }
                    _ => parts.push(self.block(handler)),
                }
                concat(parts)
            }
            ExprKind::Call { .. }
            | ExprKind::Field { .. }
            | ExprKind::TupleIndex { .. }
            | ExprKind::Index { .. }
            | ExprKind::Try(_) => self.chain(e),
            ExprKind::If { .. } | ExprKind::IfLet { .. } => self.if_expr(e),
            ExprKind::Match { scrutinee, arms } => self.match_expr(e, scrutinee, arms),
            ExprKind::Closure(c) => self.closure(e, c),
            ExprKind::Unsafe(b) => concat(vec![text("unsafe "), self.block(b)]),
            ExprKind::Block(b) => self.block(b),
            ExprKind::Error => text(self.slice(e.span)),
        }
    }

    fn if_expr(&mut self, e: &Expr) -> Doc {
        let (head, then, else_) = match &e.kind {
            ExprKind::If { cond, then, else_ } => {
                (concat(vec![text("if "), self.expr(cond)]), then, else_)
            }
            ExprKind::IfLet {
                pat,
                scrutinee,
                then,
                else_,
            } => (
                concat(vec![
                    text("if let "),
                    self.pat(pat),
                    text(" = "),
                    self.expr(scrutinee),
                ]),
                then,
                else_,
            ),
            _ => unreachable!("if_expr is called on if expressions"),
        };
        // `flat` and `broken` are the chain with every block on one line and with every block
        // expanded; they are used when every block of the chain may stay on one line, so that
        // if one block has to break, all of them do.
        let head_forced = head.forced();
        let head = shared(head);
        let (then_doc, then_pair) = self.block_pair(then);
        let mut parts = vec![head, text(" "), then_doc];
        let mut balanced = then_pair.is_some() && !head_forced;
        let mut flat = vec![parts[0].clone(), text(" ")];
        let mut broken = flat.clone();
        if let Some((f, x)) = then_pair {
            flat.push(f);
            broken.push(x);
        }
        if let Some(else_) = else_ {
            let else_pos = self
                .toks
                .get(self.tok_from(then.span.end))
                .map_or(else_.span.start, |t| t.start);
            let (comments, own_line) = self.take_leading_ex(else_pos);
            balanced &= !own_line && is_nil(&comments);
            if own_line {
                parts.push(Doc::HardLine);
            } else {
                parts.push(text(" "));
            }
            parts.push(comments);
            parts.push(text("else "));
            match &else_.kind {
                ExprKind::Block(b) if balanced => {
                    let (doc, pair) = self.block_pair(b);
                    parts.push(doc);
                    match pair {
                        Some((f, x)) => {
                            flat.extend([text(" else "), f]);
                            broken.extend([text(" else "), x]);
                        }
                        None => balanced = false,
                    }
                }
                ExprKind::If { .. } | ExprKind::IfLet { .. } if balanced => {
                    let doc = self.if_expr(else_);
                    // A nested chain that is balanced is an `Either` of its two forms.
                    match &doc {
                        Doc::Either(f, x) => {
                            flat.extend([text(" else "), (**f).clone()]);
                            broken.extend([text(" else "), (**x).clone()]);
                        }
                        _ => balanced = false,
                    }
                    parts.push(doc);
                }
                _ => {
                    balanced = false;
                    parts.push(self.expr(else_));
                }
            }
        } else {
            balanced = false;
        }
        if balanced {
            return Doc::Either(Box::new(concat(flat)), Box::new(concat(broken)));
        }
        concat(parts)
    }

    fn match_expr(&mut self, e: &Expr, scrutinee: &Expr, arms: &[MatchArm]) -> Doc {
        let head = concat(vec![text("match "), self.expr(scrutinee), text(" ")]);
        let close = e.span.end.saturating_sub(1);
        let open = self.find_open(close);
        let mut seq = self.new_seq(open, close);
        // Arms with a short pattern and a one-line body in a row have their `=>` aligned.
        let mut run: Option<Rc<Cell<usize>>> = None;
        let mut prev_end = open;
        for (i, arm) in arms.iter().enumerate() {
            let last_arm = i + 1 == arms.len();
            let joined = run.is_some()
                && !self.gap_blank(prev_end, arm.span.start)
                && !self.has_own_line_comment_between(prev_end, arm.span.start);
            if !joined {
                run = None;
            }
            let mut current = run.take();
            self.seq_push(&mut seq, arm.span.start, arm.span.end, |f| {
                let (doc, aligned) = f.arm(arm, &mut current);
                if !aligned {
                    current = None;
                }
                let open = match &arm.body {
                    ArmBody::Expr(e) => open_end(e),
                    ArmBody::Stmt(s) => stmt_open_end(s),
                };
                if open && !last_arm {
                    concat(vec![doc, text(",")])
                } else {
                    doc
                }
            });
            run = current;
            prev_end = arm.span.end;
        }
        seq.one_line = false;
        concat(vec![head, self.seq_braces(seq, close, false)])
    }

    /// An arm; `run` is the alignment of the arms before it, taken over when the arm joins it.
    fn arm(&mut self, arm: &MatchArm, run: &mut Option<Rc<Cell<usize>>>) -> (Doc, bool) {
        let mut lhs = vec![self.pat(&arm.pat)];
        if let Some(guard) = &arm.guard {
            lhs.push(text(" if "));
            lhs.push(self.expr(guard));
        }
        let lhs = concat(lhs);
        let body = match &arm.body {
            ArmBody::Expr(e) => self.expr(e),
            ArmBody::Stmt(s) => self.stmt(s),
        };
        let flat = render(&lhs, usize::MAX / 2);
        if body.forced() || lhs.forced() || flat.contains('\n') {
            return (concat(vec![lhs, text(" => "), body]), false);
        }
        let width = flat.chars().count();
        let widest = run.get_or_insert_with(|| Rc::new(Cell::new(0))).clone();
        widest.set(widest.get().max(width));
        let doc = concat(vec![lhs, Doc::Pad(widest, width), text(" => "), body]);
        (doc, true)
    }

    fn closure(&mut self, e: &Expr, c: &Closure) -> Doc {
        let mut parts = vec![text("fn")];
        match self.bracket_after(e.span.start + 2, &TokenKind::LParen) {
            Some((_, close)) => parts.push(self.params(None, &c.params, close)),
            None => parts.push(text("()")),
        }
        if let Some(ret) = &c.ret {
            parts.push(text(" -> "));
            parts.push(self.ty(ret));
        }
        if !c.captures.is_empty() {
            let names: Vec<String> = c
                .captures
                .iter()
                .map(|cap| {
                    if cap.weak {
                        format!("weak {}", cap.name.name)
                    } else {
                        cap.name.name.clone()
                    }
                })
                .collect();
            parts.push(text(format!(" use({})", names.join(", "))));
        }
        match &*c.body {
            FnBody::Block(b) => {
                parts.push(text(" "));
                parts.push(self.block(b));
            }
            FnBody::Expr(body) => {
                parts.push(text(" => "));
                parts.push(self.expr(body));
            }
        }
        concat(parts)
    }
}
