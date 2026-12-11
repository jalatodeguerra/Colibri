//! Formatting blocks and statements.

use super::super::doc::{Doc, concat, text};
use super::{Fmt, semi_if, starts_with_dot, stmt_open_end, stmt_starts_with_dot};
use crate::ast::*;

fn assign_text(op: AssignOp) -> &'static str {
    match op {
        AssignOp::Assign => "=",
        AssignOp::Add => "+=",
        AssignOp::Sub => "-=",
        AssignOp::Mul => "*=",
        AssignOp::Div => "/=",
        AssignOp::Rem => "%=",
        AssignOp::BitAnd => "&=",
        AssignOp::BitOr => "|=",
        AssignOp::BitXor => "^=",
        AssignOp::Shl => "<<=",
        AssignOp::Shr => ">>=",
    }
}

fn bind_text(kind: BindKind) -> &'static str {
    match kind {
        BindKind::Let => "let",
        BindKind::Var => "let mut",
        BindKind::Const => "const",
    }
}

impl<'a> Fmt<'a> {
    pub(super) fn block(&mut self, b: &Block) -> Doc {
        self.block_pair(b).0
    }

    /// A block, and when it may stay on one line (`{ x }`) its two forms: the one-line one and
    /// the expanded one. `if`/`else` chains use them to break all their blocks together.
    pub(super) fn block_pair(&mut self, b: &Block) -> (Doc, Option<(Doc, Doc)>) {
        let open = b.span.start;
        let close = b.span.end.saturating_sub(1);
        let mut seq = self.new_seq(open, close);
        let count = b.stmts.len();
        for (i, s) in b.stmts.iter().enumerate() {
            // An explicit `;` after the last expression statement is what keeps it from being
            // the value of the block, so it stays.
            let last_expr =
                i + 1 == count && b.tail.is_none() && matches!(s.kind, StmtKind::Expr(_));
            let next_dot = b.stmts.get(i + 1).map_or_else(
                || b.tail.as_ref().is_some_and(|t| starts_with_dot(t)),
                stmt_starts_with_dot,
            );
            let semi =
                last_expr || next_dot || (stmt_open_end(s) && (i + 1 < count || b.tail.is_some()));
            self.seq_push(&mut seq, s.span.start, s.span.end, |f| {
                let doc = f.stmt(s);
                semi_if(doc, semi)
            });
        }
        if let Some(tail) = &b.tail {
            self.seq_push(&mut seq, tail.span.start, tail.span.end, |f| f.expr(tail));
        }
        // A single statement that is itself a block construct makes the block expand.
        let nested = |e: &Expr| {
            matches!(
                e.kind,
                ExprKind::If { .. }
                    | ExprKind::IfLet { .. }
                    | ExprKind::Match { .. }
                    | ExprKind::Block(_)
                    | ExprKind::Unsafe(_)
            )
        };
        let nested_stmt = |s: &Stmt| match &s.kind {
            StmtKind::Expr(e) => nested(e),
            StmtKind::For { .. } | StmtKind::While { .. } | StmtKind::WhileLet { .. } => true,
            StmtKind::Defer(inner) => matches!(&inner.kind, StmtKind::Expr(e) if nested(e)),
            _ => false,
        };
        if b.stmts.iter().any(nested_stmt) || b.tail.as_deref().is_some_and(nested) {
            seq.one_line = false;
        }
        self.seq_braces_pair(seq, close, false)
    }

    pub(super) fn let_stmt(&mut self, l: &LetStmt) -> Doc {
        let mut parts = vec![text(format!("{} ", bind_text(l.kind))), self.pat(&l.pat)];
        if let Some(ty) = &l.ty {
            parts.push(text(": "));
            parts.push(self.ty(ty));
        }
        parts.push(text(" = "));
        parts.push(self.expr(&l.init));
        concat(parts)
    }

    fn label(label: &Option<Label>) -> Doc {
        label
            .as_ref()
            .map_or(Doc::Nil, |l| text(format!("'{}: ", l.name)))
    }

    pub(super) fn stmt(&mut self, s: &Stmt) -> Doc {
        match &s.kind {
            StmtKind::Let(l) => self.let_stmt(l),
            StmtKind::Assign { op, target, value } => {
                let target = self.expr(target);
                let value = self.expr(value);
                concat(vec![target, text(format!(" {} ", assign_text(*op))), value])
            }
            StmtKind::Expr(e) => self.expr(e),
            StmtKind::Return(value) => match value {
                Some(v) => concat(vec![text("return "), self.expr(v)]),
                None => text("return"),
            },
            StmtKind::Break { label, value } => {
                let mut parts = vec![text("break")];
                if let Some(l) = label {
                    parts.push(text(format!(" '{}", l.name)));
                }
                if let Some(v) = value {
                    parts.push(text(" "));
                    parts.push(self.expr(v));
                }
                concat(parts)
            }
            StmtKind::Continue { label } => match label {
                Some(l) => text(format!("continue '{}", l.name)),
                None => text("continue"),
            },
            StmtKind::Defer(inner) => concat(vec![text("defer "), self.stmt(inner)]),
            StmtKind::For {
                label,
                mutable,
                pat,
                iter,
                body,
            } => concat(vec![
                Self::label(label),
                text(if *mutable { "for mut " } else { "for " }),
                self.pat(pat),
                text(" in "),
                self.expr(iter),
                text(" "),
                self.block(body),
            ]),
            StmtKind::While { label, cond, body } => concat(vec![
                Self::label(label),
                text("while "),
                self.expr(cond),
                text(" "),
                self.block(body),
            ]),
            StmtKind::WhileLet {
                label,
                pat,
                scrutinee,
                body,
            } => concat(vec![
                Self::label(label),
                text("while let "),
                self.pat(pat),
                text(" = "),
                self.expr(scrutinee),
                text(" "),
                self.block(body),
            ]),
            StmtKind::Error => text(self.slice(s.span)),
        }
    }
}
