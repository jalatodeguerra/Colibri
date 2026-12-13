//! Expressions.

use std::cell::Cell;

use colibri_check::hir::{
    Anchor, Arg, ArithOp, BinOp, BitOp, Callee, CmpOp, Coercion, Expr, ExprKind, Intrinsic, Lit,
    Num, Operand, UnOp, UserOp,
};
use colibri_check::types::{IntTy, Ty};
use colibri_syntax::Span;

use super::{FnCompiler, Kind, kind_of};
use crate::bytecode::{BufKind, Op, OperatorSite, Reg, Site};
use colibri_core::value::Value;

/// Whether evaluating `e` may assign a local of the running frame. Conservative: anything that
/// can contain a statement counts. A call cannot (a callee has its own registers), except that a
/// `mut self` receiver is written back.
pub(super) fn writes_locals(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Lit(_) | ExprKind::Read(_) | ExprKind::FnRef { .. } | ExprKind::Error => false,
        ExprKind::Unary(_, x) | ExprKind::Coerce(x, _) => writes_locals(x),
        ExprKind::Binary(_, a, b) | ExprKind::And(a, b) | ExprKind::Or(a, b) => {
            writes_locals(a) || writes_locals(b)
        }
        ExprKind::StrConcat(parts) => parts.iter().any(writes_locals),
        ExprKind::Call(c) => c.args.iter().any(|a| match a {
            colibri_check::hir::Arg::Value(e) => writes_locals(e),
            colibri_check::hir::Arg::Place(_) => true,
        }),
        _ => true,
    }
}

/// Whether `e` writes its destination only as its last act, so the destination may be a live
/// local that `e` also reads.
pub(super) fn dst_safe(e: &Expr) -> bool {
    matches!(
        &e.kind,
        ExprKind::Lit(_)
            | ExprKind::Read(_)
            | ExprKind::Unary(..)
            | ExprKind::Binary(..)
            | ExprKind::Call(_)
            | ExprKind::StrConcat(_)
            | ExprKind::Coerce(..)
            | ExprKind::FnRef { .. }
            | ExprKind::Closure(_)
    )
}

fn node_name(e: &ExprKind) -> &'static str {
    match e {
        ExprKind::Coerce(..) => "this coercion",
        ExprKind::FnRef { .. } => "function values",
        ExprKind::Closure(_) => "closures",
        ExprKind::Error => "unchecked expressions",
        _ => "this expression",
    }
}

fn imm16(op: ArithOp, k: i64) -> Option<i16> {
    match op {
        ArithOp::Add => i16::try_from(k).ok(),
        ArithOp::Sub => i16::try_from(k.checked_neg()?).ok(),
        _ => None,
    }
}

/// The argument of a `Show` of an integer, else `part`: `StrConcat` writes an integer itself.
fn unshown_int(part: &Expr) -> &Expr {
    if let ExprKind::Call(c) = &part.kind
        && matches!(c.callee, Callee::Intrinsic(Intrinsic::Show))
        && let [Arg::Value(arg)] = c.args.as_slice()
        && matches!(arg.ty, Ty::Int(_))
    {
        arg
    } else {
        part
    }
}

/// Evaluates pure compile-time constant expressions. Overflowing integer operations,
/// division/modulo by zero, and non-finite float results are never folded so runtime traps and
/// IEEE edge values keep their exact runtime behavior and source lines.
fn eval_const(e: &Expr) -> Option<Lit> {
    match &e.kind {
        ExprKind::Lit(lit) => match lit {
            Lit::Int(_) if matches!(e.ty, Ty::Int(IntTy::I64)) => Some(lit.clone()),
            Lit::Float(_) if matches!(e.ty, Ty::Float) => Some(lit.clone()),
            Lit::Bool(_) if matches!(e.ty, Ty::Bool) => Some(lit.clone()),
            _ => None,
        },
        ExprKind::Unary(op, x) => match (op, eval_const(x)?) {
            (UnOp::Neg(Num::Int(IntTy::I64)), Lit::Int(i)) => i.checked_neg().map(Lit::Int),
            (UnOp::Neg(Num::Float), Lit::Float(f)) => {
                let res = -f;
                res.is_finite().then_some(Lit::Float(res))
            }
            (UnOp::Not, Lit::Bool(b)) => Some(Lit::Bool(!b)),
            (UnOp::BitNot(IntTy::I64), Lit::Int(i)) => Some(Lit::Int(!i)),
            _ => None,
        },
        ExprKind::Binary(op, l, r) => match (op, eval_const(l)?, eval_const(r)?) {
            (BinOp::Arith(ao, Num::Int(IntTy::I64)), Lit::Int(a), Lit::Int(b)) => {
                colibri_core::ops::int_arith(*ao, a, b).ok().map(Lit::Int)
            }
            (BinOp::Bit(bo, IntTy::I64), Lit::Int(a), Lit::Int(b)) => match bo {
                BitOp::And => Some(Lit::Int(a & b)),
                BitOp::Or => Some(Lit::Int(a | b)),
                BitOp::Xor => Some(Lit::Int(a ^ b)),
                BitOp::Shl | BitOp::Shr => None,
            },
            (BinOp::Arith(ao, Num::Float), Lit::Float(a), Lit::Float(b)) => {
                let res = match ao {
                    ArithOp::Add => a + b,
                    ArithOp::Sub => a - b,
                    ArithOp::Mul => a * b,
                    ArithOp::Div => a / b,
                    ArithOp::Rem => a % b,
                };
                res.is_finite().then_some(Lit::Float(res))
            }
            (BinOp::Cmp(c, Operand::Int(IntTy::I64)), Lit::Int(a), Lit::Int(b)) => {
                let res = match c {
                    CmpOp::Eq => a == b,
                    CmpOp::Ne => a != b,
                    CmpOp::Lt => a < b,
                    CmpOp::Le => a <= b,
                    CmpOp::Gt => a > b,
                    CmpOp::Ge => a >= b,
                };
                Some(Lit::Bool(res))
            }
            (BinOp::Cmp(c, Operand::Bool), Lit::Bool(a), Lit::Bool(b)) => {
                let res = match c {
                    CmpOp::Eq => a == b,
                    CmpOp::Ne => a != b,
                    CmpOp::Lt => !a && b,
                    CmpOp::Le => a <= b,
                    CmpOp::Gt => a && !b,
                    CmpOp::Ge => a >= b,
                };
                Some(Lit::Bool(res))
            }
            _ => None,
        },
        ExprKind::And(l, r) => match (eval_const(l)?, eval_const(r)?) {
            (Lit::Bool(a), Lit::Bool(b)) => Some(Lit::Bool(a && b)),
            _ => None,
        },
        ExprKind::Or(l, r) => match (eval_const(l)?, eval_const(r)?) {
            (Lit::Bool(a), Lit::Bool(b)) => Some(Lit::Bool(a || b)),
            _ => None,
        },
        _ => None,
    }
}

impl FnCompiler<'_> {
    /// Evaluates `e` and puts its value, owned, in `dst`. `dst` must be a temporary or a local
    /// that holds no value (see [`dst_safe`] for writing into a live local).
    pub(super) fn expr(&mut self, e: &Expr, dst: Reg) {
        let span = e.span;
        // Only the expression a statement hands straight to its local may use the fact.
        let persists = self.persist_dst.take() == Some(dst);
        // The local this expression's value will overwrite, when it is the whole right-hand side.
        let overwrites = self
            .overwrite
            .take()
            .filter(|&(d, _)| d == dst)
            .map(|(_, l)| l);
        if !matches!(&e.kind, ExprKind::Lit(_))
            && let Some(lit) = eval_const(e)
        {
            self.lit(&lit, dst, span);
            return;
        }
        match &e.kind {
            ExprKind::Lit(lit) => self.lit(lit, dst, span),
            ExprKind::Read(place) => self.read_place(place, dst, span),
            ExprKind::Unary(op, x) => self.unary(*op, x, dst, span),
            ExprKind::Binary(op, l, r) => self.binary(*op, l, r, dst, span),
            ExprKind::And(l, r) => self.logic(true, l, r, dst, span),
            ExprKind::Or(l, r) => self.logic(false, l, r, dst, span),
            ExprKind::Call(c) => self.call(e, c, Some(dst)),
            ExprKind::StrConcat(parts) => {
                // An integer part is written into the string as it is: no `Show` string first.
                let refs: Vec<&Expr> = parts.iter().map(unshown_int).collect();
                let w = self.eval_window(0, &refs, false);
                let Ok(n) = u16::try_from(parts.len()) else {
                    self.fail("a string with too many parts");
                    return;
                };
                self.emit(
                    Op::StrConcat {
                        d: dst,
                        base: w.base,
                        n,
                    },
                    span,
                );
                self.free_window(w, span);
            }
            ExprKind::If { cond, then, else_ } => {
                self.if_expr(cond, then, else_.as_deref(), Some(dst), span);
            }
            ExprKind::Block(b) => self.block(b, Some(dst)),
            ExprKind::Match { scrutinee, arms } => {
                self.match_expr(scrutinee, arms, Some(dst), span);
            }
            ExprKind::Loop { id, body } => {
                self.loop_expr(*id, body, span);
                self.emit(Op::LoadUnit { d: dst }, span);
            }
            ExprKind::For(f) => {
                self.for_expr(f, span);
                self.emit(Op::LoadUnit { d: dst }, span);
            }
            // `float(b[i])` of an `f32` buffer: the load and the widening are one instruction.
            ExprKind::Coerce(inner, Coercion::F32ToFloat)
                if matches!(
                    &inner.kind,
                    ExprKind::Read(p) if matches!(p.anchor, Anchor::BufElem(..)) && p.path.is_empty()
                ) =>
            {
                if let ExprKind::Read(p) = &inner.kind {
                    let res = self.resolve_anchor(p, false, span);
                    self.emit(
                        Op::Buf {
                            kind: BufKind::BufGetW,
                            x: dst,
                            b: res.a,
                            i: res.b,
                        },
                        span,
                    );
                }
            }
            // A `Buffer` lent as a `Slice` is the same object: nothing to run.
            ExprKind::Coerce(inner, Coercion::ToSlice) => self.expr(inner, dst),
            ExprKind::Coerce(inner, how) => {
                let s = self.operand(inner, false);
                let site = match how {
                    Coercion::F32ToFloat => self.add_site(Site::F32ToFloat),
                    other => self.add_site(Site::Coerce(*other)),
                };
                self.emit(Op::Coerce { d: dst, s, site }, span);
                self.free(s, span);
            }
            ExprKind::FnRef { f, .. } => {
                let name = self
                    .env
                    .fn_names
                    .get(f.0 as usize)
                    .cloned()
                    .unwrap_or_else(|| "?".into());
                let k = self.add_const(Value::Fn(*f, name));
                self.emit(Op::LoadK { d: dst, k }, span);
            }
            ExprKind::Closure(c) => {
                let site = self.add_site(Site::Closure {
                    f: c.f,
                    captures: c.captures.clone().into_boxed_slice(),
                });
                self.emit(Op::MakeClosure { d: dst, site }, span);
            }
            ExprKind::Struct { ty, fields } => {
                self.construct(fields.iter().collect(), dst, span, |regs| {
                    (Site::Struct(*ty, regs), |d, site| Op::NewStruct { d, site })
                });
            }
            ExprKind::Object { ty, fields } => {
                self.construct_taking(fields.iter().collect(), dst, span, overwrites, |regs| {
                    (Site::Object(*ty, regs), |d, site| Op::NewObject { d, site })
                });
            }
            ExprKind::Variant { ty, variant, args }
                if persists
                    && *ty == colibri_check::types::OPTION_TYPE
                    && *variant == colibri_check::types::VARIANT_SOME
                    && let [arg] = args.as_slice()
                    && let ExprKind::Object { ty: class, fields } = &arg.kind
                    && self.env.debug.is_none()
                    && self.env.observer_free(&arg.ty) =>
            {
                // `some(Class { .. })` that lands in a local which outlives the statement: the
                // object is made inside the variant. The temporary the two-step form keeps for
                // the object until the statement ends would hold the object no longer than the
                // local does, so nothing can tell the difference (a class without hooks: if a
                // check at the statement end unwinds, the object would die at another point
                // among the temporaries otherwise). The instruction and its drops carry the
                // object's span, as `NewObject` did: the leak detector reports where an object
                // was made, and `--profile-rc` counts by line.
                self.construct_taking(fields.iter().collect(), dst, arg.span, overwrites, |regs| {
                    (Site::Object(*class, regs), |d, site| Op::NewSomeObj {
                        d,
                        site,
                    })
                });
            }
            ExprKind::Variant { ty, variant, args }
                if overwrites.is_some()
                    && *ty == colibri_check::types::OPTION_TYPE
                    && *variant == colibri_check::types::VARIANT_SOME
                    && let [arg] = args.as_slice()
                    && matches!(arg.kind, ExprKind::Object { .. }) =>
            {
                // `some(Class { .. })` that the fused form above leaves alone (a class that may
                // have an observer): the object is made in a temporary as for any argument, and
                // that is the constructor that takes the overwritten local. `NewVariant` cannot
                // fail, so nothing runs between the object's construction and the store.
                let t = self.alloc_for(&arg.ty);
                self.overwrite = overwrites.map(|l| (t, l));
                self.expr(arg, t);
                self.overwrite = None;
                self.own(t);
                let site = self.add_site(Site::Variant(*ty, *variant, Box::new([t])));
                self.emit(Op::NewVariant { d: dst, site }, span);
                self.free(t, span);
            }
            ExprKind::Variant { ty, variant, args } => {
                self.construct(args.iter().collect(), dst, span, |regs| {
                    (Site::Variant(*ty, *variant, regs), |d, site| {
                        Op::NewVariant { d, site }
                    })
                });
            }
            ExprKind::Tuple(items) => {
                self.construct(items.iter().collect(), dst, span, |regs| {
                    (Site::Regs(regs), |d, site| Op::NewTuple { d, site })
                });
            }
            ExprKind::ListLit(items) => {
                self.construct(items.iter().collect(), dst, span, |regs| {
                    (Site::Regs(regs), |d, site| Op::NewList { d, site })
                });
            }
            ExprKind::MapLit(entries) => self.map_lit(entries, dst, span),
            ExprKind::ToWeak(inner) => {
                // The strong value is released as soon as the weak one exists.
                let s = self.alloc_for(&inner.ty);
                self.expr(inner, s);
                self.emit(Op::ToWeak { d: dst, s }, span);
                self.free_moved(s);
                self.count_release(&inner.ty);
            }
            ExprKind::FromWeak(inner) => {
                let s = self.operand(inner, false);
                self.emit(Op::FromWeak { d: dst, s }, span);
                self.free(s, span);
            }
            ExprKind::Project(base, proj) => {
                // The projected-from value is a temporary: it dies at the end of the statement.
                let t = self.alloc_for(&base.ty);
                self.expr(base, t);
                self.own(t);
                self.emit_get_path(dst, t, &[*proj], span);
            }
            ExprKind::Range {
                start,
                end,
                inclusive,
            } => {
                let a = self.operand(start, writes_locals(end));
                let b = self.operand(end, false);
                self.emit(
                    Op::NewRange {
                        d: dst,
                        a,
                        b,
                        incl: *inclusive,
                    },
                    span,
                );
                self.free(b, span);
                self.free(a, span);
            }
            ExprKind::Go(call) => self.go_expr(None, call, e, dst),
            ExprKind::GoIn(group, call) => self.go_expr(Some(group), call, e, dst),
            other => self.unsupported(node_name(other), span),
        }
    }

    /// A value built from the values of `items`, evaluated left to right into temporaries that
    /// live to the statement end (the tree-walker keeps a second reference on its temporaries
    /// stack for each, and `Drop` order depends on it). `make` turns their registers into the
    /// site and the instruction.
    pub(super) fn construct(
        &mut self,
        items: Vec<&Expr>,
        dst: Reg,
        span: Span,
        make: impl FnOnce(Box<[Reg]>) -> (Site, fn(Reg, u16) -> Op),
    ) {
        self.construct_taking(items, dst, span, None, make);
    }

    /// `construct`, for a value that the statement stores into the plain local `overwrites`
    /// (`head = some(Node { next: head })`): if one of the items is a bare read of that local,
    /// the constructor takes the local's value instead of cloning it (`Site::Take`).
    ///
    /// Why this changes no lifetime. The local owns the value until the constructor runs: the
    /// item is not copied into a temporary, the other items run first (`take_slot` rules out
    /// any that could write the local), and a panic, `?`, cancellation or suspension among them
    /// finds the local intact, so the value dies exactly where it did with a copy. The
    /// constructor then moves the value into the new object, and the store that follows
    /// overwrites the empty local: the old value is not released but lives on in its new
    /// owner, the "store into a field" transfer of DESIGN section 11.2. Nothing can fail or
    /// run code between the move and the store (a memory limit is checked before the move).
    pub(super) fn construct_taking(
        &mut self,
        items: Vec<&Expr>,
        dst: Reg,
        span: Span,
        overwrites: Option<colibri_check::hir::LocalId>,
        make: impl FnOnce(Box<[Reg]>) -> (Site, fn(Reg, u16) -> Op),
    ) {
        let take = overwrites.and_then(|l| self.take_slot(&items, l));
        let mut regs = Vec::with_capacity(items.len());
        for (i, e) in items.iter().enumerate() {
            if Some(i) == take {
                // Read where it is; the constructor empties it.
                let ExprKind::Read(p) = &e.kind else {
                    unreachable!("take_slot picked a read")
                };
                let Anchor::Local(l) = p.anchor else {
                    unreachable!("take_slot picked a local")
                };
                regs.push(self.local(l));
                continue;
            }
            let later_writes = items[i + 1..].iter().any(|x| writes_locals(x));
            regs.push(self.operand(e, later_writes));
        }
        let (mut site, op) = make(regs.clone().into_boxed_slice());
        if let Some(at) = take {
            site = Site::Take(Box::new(site), at as u16);
        }
        let site = self.add_site(site);
        self.emit(op(dst, site), span);
        for (i, r) in regs.into_iter().enumerate().rev() {
            if Some(i) != take {
                self.free(r, span);
            }
        }
    }

    /// The item of a constructor whose value the constructor may take from the plain local `l`
    /// that the statement overwrites with the result: the last item that is a bare read of `l`,
    /// when no item after it can write a local (see `writes_locals`: a call cannot, it has registers
    /// of its own, but a call that lends a place can). Only for a value that is reference counted
    /// (a scalar or string local is read in place already) and not under the debugger, which
    /// shows locals.
    fn take_slot(&self, items: &[&Expr], l: colibri_check::hir::LocalId) -> Option<usize> {
        if self.env.debug.is_some() || self.storage(l) != colibri_check::hir::Storage::Slot {
            return None;
        }
        let at = items.iter().rposition(|e| {
            matches!(&e.kind, ExprKind::Read(p)
                if p.path.is_empty()
                    && matches!(p.anchor, Anchor::Local(x) if x == l)
                    && kind_of(&e.ty) == Kind::Owned)
        })?;
        if at > usize::from(u16::MAX) || items[at + 1..].iter().any(|x| writes_locals(x)) {
            return None;
        }
        Some(at)
    }

    /// Evaluates `items` left to right, each into a temporary of its own that stays alive.
    pub(super) fn eval_each(&mut self, items: &[&Expr]) -> Vec<Reg> {
        let mut regs = Vec::with_capacity(items.len());
        for (i, e) in items.iter().enumerate() {
            // A scalar or string local that no later item assigns is read where it is: a copy of it
            // would hold nothing that outlives the statement in a way a `Drop` hook can see.
            let later_writes = items[i + 1..].iter().any(|x| writes_locals(x));
            regs.push(self.operand(e, later_writes));
        }
        regs
    }

    /// `{k: v, ..}`: built in a temporary of its own, so a panic in a later entry leaves
    /// nothing half-made in `dst`.
    fn map_lit(&mut self, entries: &[(Expr, Expr)], dst: Reg, span: Span) {
        if entries.is_empty() {
            self.emit(Op::NewMap { d: dst }, span);
            return;
        }
        let m = self.alloc(Kind::Owned);
        self.emit(Op::NewMap { d: m }, span);
        self.own(m);
        for (k, v) in entries {
            let regs = self.eval_each(&[k, v]);
            let (kr, vr) = (regs[0], regs[1]);
            self.emit(Op::MapInsert { m, k: kr, v: vr }, span);
            // A repeated key releases the value it replaces.
            self.note_release(&v.ty);
            for r in regs.into_iter().rev() {
                self.free(r, span);
            }
        }
        self.emit(Op::Move { d: dst, s: m }, span);
        self.free_moved(m);
    }

    /// Evaluates `e` for its effect only.
    pub(super) fn expr_discard(&mut self, e: &Expr) {
        let span = e.span;
        match &e.kind {
            ExprKind::If { cond, then, else_ } => {
                self.if_expr(cond, then, else_.as_deref(), None, span);
            }
            ExprKind::Block(b) => self.block(b, None),
            ExprKind::Match { scrutinee, arms } => self.match_expr(scrutinee, arms, None, span),
            ExprKind::Loop { id, body } => self.loop_expr(*id, body, span),
            ExprKind::For(f) => self.for_expr(f, span),
            ExprKind::Call(c) => self.call(e, c, None),
            _ => {
                let t = self.alloc_for(&e.ty);
                self.expr(e, t);
                self.own(t);
                self.free(t, span);
            }
        }
    }

    /// A register holding the value of `e` for reading: a local's own register when that is
    /// safe (`later_writes`: a later operand may assign it), else a fresh temporary.
    pub(super) fn operand(&mut self, e: &Expr, later_writes: bool) -> Reg {
        if !later_writes
            && let ExprKind::Read(p) = &e.kind
            && p.path.is_empty()
            && let Anchor::Local(l) = p.anchor
            && self.storage(l) == colibri_check::hir::Storage::Slot
            && kind_of(&e.ty) != Kind::Owned
        {
            return self.local(l);
        }
        let t = self.alloc_for(&e.ty);
        self.expr(e, t);
        self.own(t);
        t
    }

    pub(super) fn lit(&mut self, lit: &Lit, dst: Reg, span: Span) {
        match lit {
            Lit::Unit => {
                self.emit(Op::LoadUnit { d: dst }, span);
            }
            Lit::Bool(b) => {
                self.emit(Op::LoadBool { d: dst, b: *b }, span);
            }
            Lit::Int(i) if i32::try_from(*i).is_ok() => {
                self.emit(
                    Op::LoadInt {
                        d: dst,
                        i: *i as i32,
                    },
                    span,
                );
            }
            other => {
                let k = self.add_const(colibri_core::ops::literal(other));
                self.emit(Op::LoadK { d: dst, k }, span);
            }
        }
    }

    fn unary(&mut self, op: UnOp, x: &Expr, dst: Reg, span: Span) {
        match op {
            UnOp::User(UserOp::Fn(f)) => {
                self.call_fn(f, &[x], None, &x.ty, Some(dst), span);
            }
            UnOp::User(UserOp::Bound { iface, rhs }) => {
                let w = self.eval_window(0, &[x], false);
                let site = self.add_site(Site::Operator(Box::new(OperatorSite {
                    iface,
                    rhs,
                    argc: 1,
                    cache: Cell::new(None),
                })));
                self.emit(
                    Op::CallOperator {
                        d: dst,
                        base: w.base,
                        site,
                    },
                    span,
                );
                self.free_window(w, span);
            }
            UnOp::Neg(Num::Int(IntTy::I64)) => {
                let a = self.operand(x, false);
                self.emit(Op::NegI { d: dst, a }, span);
                self.free(a, span);
            }
            UnOp::Neg(Num::Float) => {
                let a = self.operand(x, false);
                self.emit(Op::NegF { d: dst, a }, span);
                self.free(a, span);
            }
            UnOp::Not => {
                let a = self.operand(x, false);
                self.emit(Op::Not { d: dst, a }, span);
                self.free(a, span);
            }
            _ => {
                let a = self.operand(x, false);
                let site = self.add_site(Site::Unary(op));
                self.emit(Op::Unary { d: dst, a, site }, span);
                self.free(a, span);
            }
        }
    }

    fn binary(&mut self, op: BinOp, l: &Expr, r: &Expr, dst: Reg, span: Span) {
        match op {
            BinOp::User(UserOp::Fn(f)) => {
                self.call_fn(f, &[l, r], None, &l.ty, Some(dst), span);
                return;
            }
            BinOp::User(UserOp::Bound { iface, rhs }) => {
                let w = self.eval_window(0, &[l, r], false);
                let site = self.add_site(Site::Operator(Box::new(OperatorSite {
                    iface,
                    rhs,
                    argc: 2,
                    cache: Cell::new(None),
                })));
                self.emit(
                    Op::CallOperator {
                        d: dst,
                        base: w.base,
                        site,
                    },
                    span,
                );
                self.free_window(w, span);
                return;
            }
            BinOp::Concat if l.ty == Ty::Str && r.ty == Ty::Str => {
                let w = self.eval_window(0, &[l, r], false);
                self.emit(
                    Op::StrConcat {
                        d: dst,
                        base: w.base,
                        n: 2,
                    },
                    span,
                );
                self.free_window(w, span);
                return;
            }
            BinOp::Arith(ArithOp::Add, Num::Int(IntTy::I64)) => {
                if matches!(eval_const(r), Some(Lit::Int(0))) {
                    self.emit_identity(l, dst, span);
                    return;
                }
                if matches!(eval_const(l), Some(Lit::Int(0))) {
                    self.emit_identity(r, dst, span);
                    return;
                }
                if let Some(Lit::Int(k)) = eval_const(r)
                    && let Some(i) = imm16(ArithOp::Add, k)
                {
                    let a = self.operand(l, false);
                    self.emit(Op::AddIK { d: dst, a, i }, span);
                    self.free(a, span);
                    return;
                }
            }
            BinOp::Arith(ArithOp::Sub, Num::Int(IntTy::I64)) => {
                if matches!(eval_const(r), Some(Lit::Int(0))) {
                    self.emit_identity(l, dst, span);
                    return;
                }
                if let Some(Lit::Int(k)) = eval_const(r)
                    && let Some(i) = imm16(ArithOp::Sub, k)
                {
                    let a = self.operand(l, false);
                    self.emit(Op::AddIK { d: dst, a, i }, span);
                    self.free(a, span);
                    return;
                }
            }
            BinOp::Arith(ao, Num::Int(IntTy::I64))
                if matches!(ao, ArithOp::Mul | ArithOp::Div | ArithOp::Rem) =>
            {
                if ao == ArithOp::Mul {
                    if matches!(eval_const(r), Some(Lit::Int(1))) {
                        self.emit_identity(l, dst, span);
                        return;
                    }
                    if matches!(eval_const(l), Some(Lit::Int(1))) {
                        self.emit_identity(r, dst, span);
                        return;
                    }
                } else if ao == ArithOp::Div && matches!(eval_const(r), Some(Lit::Int(1))) {
                    self.emit_identity(l, dst, span);
                    return;
                }
                if let Some(Lit::Int(k)) = eval_const(r)
                    && let Ok(i) = i16::try_from(k)
                    && (ao == ArithOp::Mul || !matches!(k, 0 | -1))
                {
                    let a = self.operand(l, false);
                    let op = match ao {
                        ArithOp::Mul => Op::MulIK { d: dst, a, i },
                        ArithOp::Div => Op::DivIK { d: dst, a, i },
                        _ => Op::RemIK { d: dst, a, i },
                    };
                    self.emit(op, span);
                    self.free(a, span);
                    return;
                }
            }
            BinOp::Bit(BitOp::Or | BitOp::Xor, IntTy::I64) => {
                if matches!(eval_const(r), Some(Lit::Int(0))) {
                    self.emit_identity(l, dst, span);
                    return;
                }
                if matches!(eval_const(l), Some(Lit::Int(0))) {
                    self.emit_identity(r, dst, span);
                    return;
                }
            }
            BinOp::Cmp(c, Operand::Int(ty))
                if matches!(c, CmpOp::Eq | CmpOp::Ne)
                    && ty != IntTy::U64
                    && let Some(Lit::Int(k)) = eval_const(r)
                    && let Ok(i) = i16::try_from(k) =>
            {
                let a = self.operand(l, false);
                let op = if c == CmpOp::Eq {
                    Op::EqIK { d: dst, a, i }
                } else {
                    Op::NeIK { d: dst, a, i }
                };
                self.emit(op, span);
                self.free(a, span);
                return;
            }
            _ => {}
        }
        let a = self.operand(l, writes_locals(r));
        let b = self.operand(r, false);
        self.binary_regs(op, a, b, dst, span);
        self.free(b, span);
        self.free(a, span);
    }

    /// `dst = a op b` on registers: a typed instruction when the operand types allow it, else
    /// core's operator.
    pub(super) fn binary_regs(&mut self, op: BinOp, a: Reg, b: Reg, d: Reg, span: Span) {
        let typed = match op {
            BinOp::Arith(ao, Num::Int(IntTy::I64)) => match ao {
                ArithOp::Add => Some(Op::AddI { d, a, b }),
                ArithOp::Sub => Some(Op::SubI { d, a, b }),
                ArithOp::Mul => Some(Op::MulI { d, a, b }),
                ArithOp::Div => Some(Op::DivI { d, a, b }),
                ArithOp::Rem => Some(Op::RemI { d, a, b }),
            },
            BinOp::Arith(ao, Num::Float) => match ao {
                ArithOp::Add => Some(Op::AddF { d, a, b }),
                ArithOp::Sub => Some(Op::SubF { d, a, b }),
                ArithOp::Mul => Some(Op::MulF { d, a, b }),
                ArithOp::Div => Some(Op::DivF { d, a, b }),
                ArithOp::Rem => None,
            },
            BinOp::Cmp(c, Operand::Int(ty)) if ty != IntTy::U64 => Some(match c {
                CmpOp::Lt => Op::LtI { d, a, b },
                CmpOp::Le => Op::LeI { d, a, b },
                CmpOp::Gt => Op::LtI { d, a: b, b: a },
                CmpOp::Ge => Op::LeI { d, a: b, b: a },
                CmpOp::Eq => Op::EqI { d, a, b },
                CmpOp::Ne => Op::NeI { d, a, b },
            }),
            BinOp::Cmp(c, Operand::Float) => Some(match c {
                CmpOp::Lt => Op::LtF { d, a, b },
                CmpOp::Le => Op::LeF { d, a, b },
                CmpOp::Gt => Op::LtF { d, a: b, b: a },
                CmpOp::Ge => Op::LeF { d, a: b, b: a },
                CmpOp::Eq => Op::EqF { d, a, b },
                CmpOp::Ne => Op::NeF { d, a, b },
            }),
            _ => None,
        };
        match typed {
            Some(op) => {
                self.emit(op, span);
            }
            None => {
                let site = self.add_site(Site::Binary(op));
                self.emit(Op::Binary { d, a, b }, span);
                self.emit(Op::Site { site }, span);
            }
        }
    }

    /// Emits `inner` into `dst` for an algebraic identity, preserving the `dst_safe` invariant
    /// when `dst` is a live local and `inner` is not `dst_safe`.
    fn emit_identity(&mut self, inner: &Expr, dst: Reg, span: Span) {
        if dst_safe(inner) {
            self.expr(inner, dst);
        } else {
            let t = self.alloc_for(&inner.ty);
            self.expr(inner, t);
            self.emit(Op::Copy { d: dst, s: t }, span);
            self.free(t, span);
        }
    }

    /// `l && r` (`and`) and `l || r`: the left value is the result when it decides.
    fn logic(&mut self, and: bool, l: &Expr, r: &Expr, dst: Reg, span: Span) {
        self.expr(l, dst);
        let end = self.new_label();
        let op = if and {
            Op::JmpIfNot { r: dst, off: 0 }
        } else {
            Op::JmpIf { r: dst, off: 0 }
        };
        self.emit_to(op, span, end);
        self.expr(r, dst);
        self.bind(end);
    }
}

#[cfg(test)]
mod tests {
    use crate::{Options, compile_source, run_source_with};

    fn dis(src: &str, name: &str) -> String {
        compile_source(src)
            .expect("compiles")
            .into_iter()
            .find(|(n, _)| n == name)
            .expect("function exists")
            .1
    }

    #[test]
    fn folds_pure_constants_and_leaves_overflows_and_non_finite_floats() {
        let src = "fn ints() -> int => (2 + 3) * 4 - (10 / 2) + (7 % 3) + ((6 & 3) | (1 ^ 3))
fn floats() -> float => -(1.5 + 2.25) * 2.0
fn bools() -> bool => !(1 == 2) && (3 < 4 && 4 <= 4) || (true != true)
";
        let d_int = dis(src, "ints");
        assert!(d_int.contains("LoadInt r0 18"), "{d_int}");
        assert!(!d_int.contains("AddI"), "{d_int}");
        assert!(!d_int.contains("MulI"), "{d_int}");

        let d_flt = dis(src, "floats");
        assert!(d_flt.contains("LoadK r0"), "{d_flt}");
        assert!(!d_flt.contains("AddF"), "{d_flt}");
        assert!(!d_flt.contains("MulF"), "{d_flt}");
        assert!(!d_flt.contains("NegF"), "{d_flt}");

        let d_bool = dis(src, "bools");
        assert!(d_bool.contains("LoadBool r0 true"), "{d_bool}");
        assert!(!d_bool.contains("JmpIf"), "{d_bool}");

        let out = run_source_with(
            &format!("{src}fn main() {{ print(ints())\n print(floats())\n print(bools()) }}\n"),
            &Options::default(),
        );
        assert_eq!(out.panic, None);
        assert_eq!(out.stdout, "18\n-7.5\ntrue\n");

        // Overflowing constant expressions must NOT be folded, so they trap at runtime at their line.
        let ov_src = "fn main() {
    let a = 9223372036854775807 + 1
    print(a)
}";
        let ov_dis = dis(ov_src, "main");
        assert!(ov_dis.contains("AddIK"), "{ov_dis}");
        let ov = run_source_with(ov_src, &Options::default());
        assert_eq!(ov.panic.as_deref(), Some("integer overflow"));
        assert_eq!(ov.trace[0].1, 2);

        let neg_min_src = "fn main() {
    let m = -(-9223372036854775807 - 1)
    print(m)
}";
        let neg_min = run_source_with(neg_min_src, &Options::default());
        assert_eq!(neg_min.panic.as_deref(), Some("integer overflow"));
        assert_eq!(neg_min.trace[0].1, 2);

        // Non-finite floats are not folded.
        let nan_src = "fn nan_val() -> float => 0.0 / 0.0\nfn inf_val() -> float => 1.0 / 0.0\n";
        assert!(dis(nan_src, "nan_val").contains("DivF"));
        assert!(dis(nan_src, "inf_val").contains("DivF"));
    }

    #[test]
    fn simplifies_safe_int_identities_preserving_side_effects_and_dst_safety() {
        let src = "fn id_ops(x: int) -> int {
    let a = x + 0
    let b = 0 + a
    let c = b - 0
    let d = c * 1
    let e = 1 * d
    let f = e / 1
    let g = f | 0
    let h = 0 | g
    let i = h ^ 0
    return 0 ^ i
}
fn live_dst(mut x: int, cond: bool) -> int {
    x = (if cond { x + 5 } else { x + 9 }) + 0
    return x
}
fn side_effect(x: int) -> int {
    print(\"ran\")
    return x
}
fn main() {
    print(id_ops(42))
    print(live_dst(10, true))
    print(live_dst(10, false))
    print(side_effect(7) * 0)
}
";
        let d = dis(src, "id_ops");
        for op in ["AddI", "SubI", "MulI", "DivI", "Binary"] {
            assert!(!d.contains(op), "unexpected {op} in:\n{d}");
        }
        let out = run_source_with(src, &Options::default());
        assert_eq!(out.panic, None);
        assert_eq!(out.stdout, "42\n15\n19\nran\n0\n");
    }

    #[test]
    fn lowers_str_add_to_str_concat_and_keeps_bytes_binary() {
        let src = "fn add_str(a: str, b: str) -> str => a + b
fn add_bytes(a: Bytes, b: Bytes) -> Bytes => a + b
fn main() {
    print(add_str(\"hel\", \"lo\"))
    let x = \"ab\".to_bytes()
    let y = \"cd\".to_bytes()
    print(add_bytes(x, y).len())
}
";
        let d_str = dis(src, "add_str");
        assert!(d_str.contains("StrConcat"), "{d_str}");
        assert!(!d_str.contains("Binary"), "{d_str}");

        let d_bytes = dis(src, "add_bytes");
        assert!(d_bytes.contains("Binary"), "{d_bytes}");
        assert!(d_bytes.contains("site Concat"), "{d_bytes}");
        assert!(!d_bytes.contains("StrConcat"), "{d_bytes}");

        let out = run_source_with(src, &Options::default());
        assert_eq!(out.panic, None);
        assert_eq!(out.stdout, "hello\n4\n");
    }
}
