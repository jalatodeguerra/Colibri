//! Block, statement, control-flow, and assignment checking.

use colibri_syntax::ast::{self, AssignOp, BindKind, ExprKind, PatKind, StmtKind};
use colibri_syntax::{Diagnostic, Span};

use crate::exhaust::{self, ArmInfo};
use crate::hir::{self, ArithOp, BinOp, BitOp, Block, Expr, LocalId, LoopId, Num, Stmt};
use crate::pat::PatCx;
use crate::types::{IntTy, Ty};

use super::{BlockMode, FnCtx, LocalKind, LoopFrame};

impl<'c, 'a> FnCtx<'c, 'a> {
    // ---- blocks ----

    /// A block with its own scope.
    pub fn check_block(&mut self, b: &ast::Block, mode: BlockMode<'_>) -> Block {
        self.push_scope();
        let (stmts, tail, ty) = self.block_in_scope(b, mode);
        let locals = self.pop_scope();
        Block {
            locals,
            stmts,
            tail,
            ty,
            span: b.span,
        }
    }

    /// The statements and value of a block, in the already-open innermost scope.
    pub(crate) fn block_in_scope(
        &mut self,
        b: &ast::Block,
        mode: BlockMode<'_>,
    ) -> (Vec<Stmt>, Option<Box<Expr>>, Ty) {
        let mut stmts = Vec::new();
        let mut diverges = false;
        let mut warned = false;
        for s in &b.stmts {
            if diverges && !warned {
                self.warn_unreachable(s.span);
                warned = true;
            }
            diverges |= self.check_stmt(s, &mut stmts);
        }
        if diverges
            && !warned
            && let Some(tail) = &b.tail
        {
            self.warn_unreachable(tail.span);
        }
        match (&b.tail, mode) {
            (Some(tail), BlockMode::Value(expected)) => {
                let value = self.check_expr(tail, expected);
                let ty = value.ty.clone();
                (stmts, Some(Box::new(value)), ty)
            }
            (Some(tail), BlockMode::Stmts) => {
                let (stmt, never) = self.expr_stmt(tail);
                stmts.push(stmt);
                let ty = if diverges || never {
                    Ty::Never
                } else {
                    Ty::Unit
                };
                (stmts, None, ty)
            }
            (None, _) => {
                let ty = if diverges { Ty::Never } else { Ty::Unit };
                (stmts, None, ty)
            }
        }
    }

    /// The lint for a statement that only computes a plain value and throws it away
    /// (`-b`, `a + 1`, `x`). It is most often a line that was meant to continue the one above:
    /// a line that starts with `-` is a new statement, because a statement ends at the end of its
    /// line (`let c = a` and then `- b` is `let c = a` and an unused `-b`).
    ///
    /// Narrow on purpose: only numbers, `bool`, `char` and `str` built from literals, names, fields
    /// and the operators on them. A call, an assignment, an index (which may panic) or an
    /// operator on a user's type (which runs their `impl`) can have an effect, and the tail of a
    /// block is its value, so none of those warn.
    pub(crate) fn warn_discarded_value(&mut self, e: &ast::Expr, value: &Expr, in_closure: bool) {
        if self.defer_depth != 0 || !self.ck.mods[self.ck.cur_mod.0 as usize].root {
            return;
        }
        // Decided on the checked expression, not on what was written: `p == q` may run a
        // user's `impl Eq`, which only the types say.
        if !self.plain_hir(value) {
            return;
        }
        let starts_with_operator = matches!(
            &e.kind,
            ExprKind::Unary {
                op: ast::UnOp::Neg,
                ..
            }
        );
        let hint = if in_closure {
            "this closure's value is dropped because a function that returns nothing is expected: did you mean to change something (`+=`), or to use `map` to keep the results?"
        } else if starts_with_operator {
            "a line that starts with `-` is a new statement, not a continuation of the line above: put the operator at the end of the previous line, or use parentheses"
        } else {
            "the value is not used; remove the statement, or use it (`let _ = ...` ignores a value on purpose)"
        };
        let diag = Diagnostic::warning("unused value: this expression has no effect", e.span)
            .with_hint(hint)
            .with_lint("unused_value");
        self.ck.report_lint(diag);
    }

    /// Whether the checked expression `e` is a plain value: a literal, a local or global, a
    /// field of one, or numbers, `bool`, `char` and `str` combined with the built-in
    /// operators. Anything that dispatches to a user's code (an operator on another type, a
    /// call), indexes, or can panic on its own (`/`, `%`) is not.
    fn plain_hir(&self, e: &Expr) -> bool {
        let primitive = |this: &Self, x: &Expr| {
            matches!(
                this.infer.shallow(&x.ty),
                Ty::Int(_) | Ty::Float | Ty::F32 | Ty::Bool | Ty::Char | Ty::Str | Ty::Infer(_)
            )
        };
        match &e.kind {
            hir::ExprKind::Lit(_) => true,
            hir::ExprKind::Read(place) => match &place.anchor {
                hir::Anchor::Local(_) | hir::Anchor::Global(_) => true,
                hir::Anchor::ClassField(obj, _) => self.plain_hir(obj),
                hir::Anchor::ListElem(..)
                | hir::Anchor::MapEntry(..)
                | hir::Anchor::BufElem(..) => false,
            },
            hir::ExprKind::Unary(op, x) => {
                !matches!(op, hir::UnOp::User(_)) && primitive(self, x) && self.plain_hir(x)
            }
            hir::ExprKind::Binary(op, a, b) => {
                let ok = match op {
                    hir::BinOp::Arith(arith, _) => {
                        !matches!(arith, hir::ArithOp::Div | hir::ArithOp::Rem)
                    }
                    hir::BinOp::Bit(bit, _) => !matches!(bit, hir::BitOp::Shl | hir::BitOp::Shr),
                    hir::BinOp::Concat | hir::BinOp::Cmp(..) => true,
                    hir::BinOp::User(_) | hir::BinOp::Is => false,
                };
                ok && primitive(self, a)
                    && primitive(self, b)
                    && self.plain_hir(a)
                    && self.plain_hir(b)
            }
            hir::ExprKind::And(a, b) | hir::ExprKind::Or(a, b) => {
                self.plain_hir(a) && self.plain_hir(b)
            }
            _ => false,
        }
    }

    /// The lint for code after `return`, `break`, `continue` or a call that never returns: one
    /// warning per block, at the first statement that cannot run. Dependencies are not linted.
    fn warn_unreachable(&mut self, span: Span) {
        if !self.ck.mods[self.ck.cur_mod.0 as usize].root {
            return;
        }
        let diag = Diagnostic::warning("unreachable code", span)
            .with_hint(
                "nothing before this point lets the block continue; remove the code or the early exit",
            )
            .with_lint("unreachable_code");
        self.ck.report_lint(diag);
    }

    // ---- statements ----

    /// Checks a statement into `out`; returns whether control cannot continue past it.
    pub(crate) fn check_stmt(&mut self, s: &ast::Stmt, out: &mut Vec<Stmt>) -> bool {
        match &s.kind {
            StmtKind::Let(l) => self.check_let(s, l, out),
            StmtKind::Assign { op, target, value } => {
                if let Some(stmt) = self.check_assign(s.span, *op, target, value) {
                    out.push(stmt);
                }
                false
            }
            StmtKind::Expr(e) => {
                let (stmt, never) = self.expr_stmt(e);
                if let hir::StmtKind::Expr(value) = &stmt.kind {
                    self.warn_discarded_value(e, value, false);
                }
                out.push(stmt);
                never
            }
            StmtKind::Return(value) => {
                self.check_return(s.span, value.as_ref(), out);
                true
            }
            StmtKind::Break { label, value } => {
                if let Some(v) = value {
                    self.ck.report(
                        Diagnostic::error(
                            "`break` cannot carry a value out of a `while` loop",
                            v.span,
                        )
                        .with_hint("`while` loops do not produce a value"),
                    );
                }
                if let Some(id) = self.find_loop(label.as_ref(), "break", s.span) {
                    self.broken_loops.push(id.0);
                    out.push(Stmt {
                        span: s.span,
                        kind: hir::StmtKind::Break(id),
                    });
                }
                true
            }
            StmtKind::Continue { label } => {
                if let Some(id) = self.find_loop(label.as_ref(), "continue", s.span) {
                    out.push(Stmt {
                        span: s.span,
                        kind: hir::StmtKind::Continue(id),
                    });
                }
                true
            }
            StmtKind::While { label, cond, body } => {
                let id = self.next_loop;
                let value = self.check_while(s.span, label.as_ref(), cond, body);
                out.push(Stmt {
                    span: s.span,
                    kind: hir::StmtKind::Expr(value),
                });
                // `while true` that nothing `break`s out of never ends.
                matches!(cond.kind, ast::ExprKind::Bool(true)) && !self.broken_loops.contains(&id)
            }
            StmtKind::WhileLet {
                label,
                pat,
                scrutinee,
                body,
            } => {
                let value = self.check_while_let(s.span, label.as_ref(), pat, scrutinee, body);
                out.push(Stmt {
                    span: s.span,
                    kind: hir::StmtKind::Expr(value),
                });
                false
            }
            StmtKind::For {
                label,
                mutable,
                pat,
                iter,
                body,
            } => {
                let value = self.check_for(s.span, label.as_ref(), *mutable, pat, iter, body);
                out.push(Stmt {
                    span: s.span,
                    kind: hir::StmtKind::Expr(value),
                });
                false
            }
            StmtKind::Defer(inner) => {
                self.check_defer(s.span, inner, out);
                false
            }
            StmtKind::Error => false,
        }
    }

    /// `defer stmt`: the statement runs when the enclosing block exits (DESIGN §6.1). It is
    /// checked in place, so it sees the bindings declared before it.
    fn check_defer(&mut self, span: Span, inner: &ast::Stmt, out: &mut Vec<Stmt>) {
        if !matches!(inner.kind, StmtKind::Expr(_) | StmtKind::Assign { .. }) {
            self.ck.report(
                Diagnostic::error("`defer` needs a call or an assignment", inner.span)
                    .with_hint("write `defer cleanup()`; to run several statements, put them in a function or a block"),
            );
            return;
        }
        // A `break` or `continue` inside would jump out of a block that is already exiting.
        let loops = std::mem::take(&mut self.loops);
        self.defer_depth += 1;
        let mut checked = Vec::new();
        self.check_stmt(inner, &mut checked);
        self.defer_depth -= 1;
        self.loops = loops;
        for stmt in checked {
            out.push(Stmt {
                span,
                kind: hir::StmtKind::Defer(std::rc::Rc::new(stmt)),
            });
        }
    }

    /// An expression in statement position: its value is dropped, so an `if` there need not
    /// have matching branch types.
    pub(crate) fn expr_stmt(&mut self, e: &ast::Expr) -> (Stmt, bool) {
        let value = match &e.kind {
            ExprKind::If { cond, then, else_ } => {
                self.check_if(e.span, cond, then, else_.as_deref(), BlockMode::Stmts)
            }
            ExprKind::IfLet {
                pat,
                scrutinee,
                then,
                else_,
            } => self.check_if_let(
                e.span,
                pat,
                scrutinee,
                then,
                else_.as_deref(),
                BlockMode::Stmts,
            ),
            ExprKind::Match { scrutinee, arms } => {
                self.check_match(e.span, scrutinee, arms, BlockMode::Stmts)
            }
            ExprKind::Block(b) => {
                let block = self.check_block(b, BlockMode::Stmts);
                let ty = block.ty.clone();
                self.mk(hir::ExprKind::Block(Box::new(block)), ty, e.span)
            }
            _ => self.check_expr(e, None),
        };
        let never = self.infer.shallow(&value.ty) == Ty::Never;
        // A deferred call (`defer file.close()`) has nowhere to propagate a failure to, so it
        // is allowed to ignore the `Result`.
        if self.defer_depth == 0
            && matches!(
                self.infer.shallow(&value.ty),
                Ty::Adt(crate::types::RESULT_TYPE, _)
            )
        {
            self.ck.report(
                Diagnostic::warning("unused `Result`; handle it with `?`, `or`, `match`, or `let _ = ...`", e.span)
                    .with_hint("an ignored `Result` hides a failure: propagate it with `?`, give a fallback with `or`, or write `let _ = ...` to ignore it on purpose")
                    .with_lint("unused_result"),
            );
        }
        (
            Stmt {
                span: e.span,
                kind: hir::StmtKind::Expr(value),
            },
            never,
        )
    }

    /// Checks a `let`; whether its initialiser never finishes (`let x: int = die()`), so that
    /// control cannot continue past the statement.
    fn check_let(&mut self, s: &ast::Stmt, l: &ast::LetStmt, out: &mut Vec<Stmt>) -> bool {
        let annotated = l.ty.as_ref().map(|t| (self.ck.resolve_type(t), t.span));
        let value = self.check_expr(&l.init, annotated.as_ref().map(|(t, _)| t));
        let never = self.infer.shallow(&value.ty) == Ty::Never;
        let ty = match &annotated {
            Some((t, span)) => {
                let reason = Some((
                    *span,
                    "expected because of this type annotation".to_string(),
                ));
                self.expect(&value, t, reason);
                t.clone()
            }
            None => self.default_ty(&value.ty),
        };
        let kind = match l.kind {
            BindKind::Let => LocalKind::Let,
            BindKind::Var => LocalKind::Var,
            BindKind::Const => LocalKind::Const,
        };
        match &l.pat.kind {
            PatKind::Ident(name) => {
                let local = self.declare(&name.name, name.span, ty, kind);
                if kind != LocalKind::Const && !name.name.starts_with('_') {
                    self.flags[local.0 as usize].lint_unused = true;
                }
                if kind == LocalKind::Var {
                    self.note_mut_binding(vec![local], name.span);
                }
                if kind == LocalKind::Let
                    && let hir::ExprKind::Closure(c) = &value.kind
                {
                    self.closure_lets.insert((self.frame_id, local), c.f);
                }
                out.push(Stmt {
                    span: s.span,
                    kind: hir::StmtKind::Let { local, init: value },
                });
            }
            PatKind::Wild => out.push(Stmt {
                span: s.span,
                kind: hir::StmtKind::Expr(value),
            }),
            PatKind::Error => {}
            _ => {
                let first = self.locals.len();
                let mut cx = PatCx::new(kind);
                let pat = self.check_pat(&l.pat, &ty, &mut cx);
                if kind == LocalKind::Var {
                    let bound = (first..self.locals.len())
                        .map(|i| LocalId(i as u32))
                        .filter(|l| self.kinds[l.0 as usize] == LocalKind::Var)
                        .collect();
                    self.note_mut_binding(bound, l.pat.span);
                }
                self.require_irrefutable(&pat, &ty, l.pat.span);
                out.push(Stmt {
                    span: s.span,
                    kind: hir::StmtKind::LetPat { pat, init: value },
                });
            }
        }
        never
    }

    /// A `let` pattern must match every value of its type.
    pub(crate) fn require_irrefutable(&mut self, pat: &hir::Pat, ty: &Ty, span: Span) {
        if ty.is_error() {
            return;
        }
        let ty = self.infer.resolve(ty);
        let arms = [ArmInfo {
            pat,
            guarded: false,
        }];
        let analysis = exhaust::analyze(&self.ck.types, &ty, &arms);
        if analysis.gave_up {
            self.report_gave_up(span, "`let` pattern");
        } else if !analysis.missing.is_empty() {
            let shown = analysis.missing.join(", ");
            self.ck.report(
                Diagnostic::error(
                    format!("this `let` pattern does not match every value; missing case: {shown}"),
                    span,
                )
                .with_hint("use `if let` or `match` to handle the other cases"),
            );
        }
    }

    fn check_return(&mut self, span: Span, value: Option<&ast::Expr>, out: &mut Vec<Stmt>) {
        if self.defer_depth > 0 {
            self.ck.report(
                Diagnostic::error("`return` cannot be used inside `defer`", span)
                    .with_hint("a deferred statement runs while the block is already exiting"),
            );
            return;
        }
        let Some((ret, ret_span)) = self.ret.clone() else {
            self.ck.report(
                Diagnostic::error("`return` outside of a function", span)
                    .with_hint("module-level code and initialisers cannot return"),
            );
            return;
        };
        let reason = ret_span.map(|s| (s, "the return type is declared here".to_string()));
        if self.infer.shallow(&ret) == Ty::Never {
            if let Some(v) = value {
                self.check_expr(v, None);
            }
            let mut diag = Diagnostic::error("`return` in a function that never returns", span)
                .with_hint("a `-> !` function ends in `panic`, `os.exit`, another `-> !` call or an endless loop");
            if let Some((s, text)) = reason {
                diag = diag.with_label(s, text);
            }
            self.ck.report(diag);
            return;
        }
        let value = match value {
            Some(v) => {
                let e = self.check_expr(v, Some(&ret));
                self.expect(&e, &ret, reason);
                Some(e)
            }
            // In a test, `return` alone ends it successfully: `return ok(())`.
            None if self.test_body && self.parents.is_empty() => Some(self.ok_unit(&ret, span)),
            None => {
                // A closure whose result is not known yet returns `()` here.
                if matches!(self.infer.shallow(&ret), Ty::Infer(_)) {
                    let _ = self.infer.unify(&ret, &Ty::Unit);
                }
                let ret = self.infer.shallow(&ret);
                if ret != Ty::Unit && !ret.is_error() {
                    let shown = self.show(&ret);
                    let mut diag = Diagnostic::error(
                        format!("`return` needs a value of type `{shown}`"),
                        span,
                    );
                    if let Some((s, text)) = reason {
                        diag = diag.with_label(s, text);
                    }
                    self.ck.report(diag);
                }
                None
            }
        };
        out.push(Stmt {
            span,
            kind: hir::StmtKind::Return(value),
        });
    }

    fn find_loop(&mut self, label: Option<&ast::Label>, what: &str, span: Span) -> Option<LoopId> {
        match label {
            None => match self.loops.last() {
                Some(l) => Some(l.id),
                None => {
                    self.ck.report(
                        Diagnostic::error(format!("`{what}` outside of a loop"), span)
                            .with_hint(format!("`{what}` only works inside `while`")),
                    );
                    None
                }
            },
            Some(label) => {
                let found = self
                    .loops
                    .iter()
                    .rev()
                    .find(|l| l.label.as_deref() == Some(label.name.as_str()))
                    .map(|l| l.id);
                if found.is_none() {
                    self.ck.report(Diagnostic::error(
                        format!("there is no enclosing loop labelled `'{}`", label.name),
                        label.span,
                    ));
                }
                found
            }
        }
    }

    fn check_while(
        &mut self,
        span: Span,
        label: Option<&ast::Label>,
        cond: &ast::Expr,
        body: &ast::Block,
    ) -> Expr {
        let id = LoopId(self.next_loop);
        self.next_loop += 1;
        let cond = self.check_cond(cond);
        self.loops.push(LoopFrame {
            id,
            label: label.map(|l| l.name.clone()),
        });
        let body = self.check_block(body, BlockMode::Stmts);
        self.loops.pop();
        // `while c { body }` is `loop { if c { body } else { break } }`.
        let exit = Block {
            locals: Vec::new(),
            stmts: vec![Stmt {
                span,
                kind: hir::StmtKind::Break(id),
            }],
            tail: None,
            ty: Ty::Never,
            span,
        };
        let test = self.mk(
            hir::ExprKind::If {
                cond: Box::new(cond),
                then: Box::new(body),
                else_: Some(Box::new(exit)),
            },
            Ty::Unit,
            span,
        );
        let wrapper = Block {
            locals: Vec::new(),
            stmts: vec![Stmt {
                span,
                kind: hir::StmtKind::Expr(test),
            }],
            tail: None,
            ty: Ty::Unit,
            span,
        };
        self.mk(
            hir::ExprKind::Loop {
                id,
                body: Box::new(wrapper),
            },
            Ty::Unit,
            span,
        )
    }

    /// An `if` or `while` condition: it must be a `bool`.
    pub fn check_cond(&mut self, cond: &ast::Expr) -> Expr {
        let e = self.check_expr(cond, Some(&Ty::Bool));
        if self.infer.coerce(&e.ty, &Ty::Bool).is_err() {
            let found = self.show(&e.ty);
            self.ck.report(
                Diagnostic::error(format!("expected `bool`, found `{found}`"), e.span).with_hint(
                    "a condition must be a `bool`; compare explicitly, for example `x != 0`",
                ),
            );
        }
        e
    }

    // ---- assignment ----

    fn check_assign(
        &mut self,
        span: Span,
        op: AssignOp,
        target: &ast::Expr,
        value: &ast::Expr,
    ) -> Option<Stmt> {
        self.whole_assign_target =
            op == AssignOp::Assign && matches!(target.kind, ExprKind::Ident(_));
        let place = self.check_place(target);
        self.whole_assign_target = false;
        let place = place?;
        let weak = self.is_weak_place(&place);
        if weak && op != AssignOp::Assign {
            self.check_expr(value, None);
            let name = &place.display;
            self.ck.report(
                Diagnostic::error(
                    format!("cannot use compound assignment on the weak field `{name}`"),
                    span,
                )
                .with_hint(format!(
                    "`{name}` is a weak reference and reads as an optional value; unwrap it first and assign with `=`"
                )),
            );
            return None;
        }
        let place_ty = place.ty.clone();
        // `p += v` on a user type is `p = p + v` through its operator impl.
        let user_iface = match op {
            AssignOp::Add => Some(crate::types::ADD),
            AssignOp::Sub => Some(crate::types::SUB),
            AssignOp::Mul => Some(crate::types::MUL),
            AssignOp::Div => Some(crate::types::DIV),
            _ => None,
        };
        if let Some(iface) = user_iface {
            let left = self.infer.shallow(&place_ty);
            if self.left_uses_operator(&left, iface) {
                return self.check_user_assign(span, op, place, target.span, iface, value);
            }
        }
        // A shift count may have any integer type; every other right-hand side has the type
        // of the place.
        let shift = matches!(op, AssignOp::Shl | AssignOp::Shr);
        let mut rhs = self.check_expr(value, if shift { None } else { Some(&place_ty) });
        if shift {
            self.default_ty(&rhs.ty);
        }
        let arith = match op {
            AssignOp::Add => Some(ArithOp::Add),
            AssignOp::Sub => Some(ArithOp::Sub),
            AssignOp::Mul => Some(ArithOp::Mul),
            AssignOp::Div => Some(ArithOp::Div),
            AssignOp::Rem => Some(ArithOp::Rem),
            _ => None,
        };
        let bit = match op {
            AssignOp::BitAnd => Some((BitOp::And, "&=")),
            AssignOp::BitOr => Some((BitOp::Or, "|=")),
            AssignOp::BitXor => Some((BitOp::Xor, "^=")),
            AssignOp::Shl => Some((BitOp::Shl, "<<=")),
            AssignOp::Shr => Some((BitOp::Shr, ">>=")),
            _ => None,
        };
        let reason = Some((target.span, format!("this is `{}`", self.show(&place_ty))));
        let left_unknown = matches!(self.infer.shallow(&place_ty), Ty::Infer(_));
        let stored = if weak && op == AssignOp::Assign {
            rhs = self.coerce_to_weak(rhs, &place_ty, reason.clone())?;
            true
        } else if shift {
            true
        } else {
            self.expect(&rhs, &place_ty, reason)
        };
        if stored && let Some(arith) = arith {
            let ok = match self.infer.shallow(&place_ty) {
                Ty::Error => true,
                Ty::Str | Ty::Bytes => arith == ArithOp::Add,
                t => self.is_numeric(&t),
            };
            if !ok && left_unknown {
                let sym = match op {
                    AssignOp::Add => "+=",
                    AssignOp::Sub => "-=",
                    AssignOp::Mul => "*=",
                    AssignOp::Div => "/=",
                    _ => "%=",
                };
                self.report_unknown_operand(sym, target.span, span);
            } else if !ok {
                let sym = match op {
                    AssignOp::Add => "+=",
                    AssignOp::Sub => "-=",
                    AssignOp::Mul => "*=",
                    AssignOp::Div => "/=",
                    _ => "%=",
                };
                let shown = self.show(&place_ty);
                self.ck.report(Diagnostic::error(
                    format!("`{sym}` cannot be applied to `{shown}`"),
                    span,
                ));
            }
        }
        if stored && let Some((_, sym)) = bit {
            let symbol = sym.trim_end_matches('=');
            self.require_integer_ty(symbol, &place_ty, target.span, span);
            if shift {
                self.require_integer_ty(symbol, &rhs.ty, rhs.span, span);
            }
        }
        let op = match (arith, bit) {
            (Some(_), _) if matches!(self.infer.shallow(&place_ty), Ty::Str | Ty::Bytes) => {
                Some(BinOp::Concat)
            }
            (Some(a), _) => Some(BinOp::Arith(a, Num::Int(IntTy::I64))),
            (None, Some((b, _))) => Some(BinOp::Bit(b, IntTy::I64)),
            (None, None) => None,
        };
        Some(Stmt {
            span,
            kind: hir::StmtKind::Assign { place, op, rhs },
        })
    }
}
