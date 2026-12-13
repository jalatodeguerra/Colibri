//! The last step of checking a body: replace inference variables by their final types, give
//! untyped literals and operators their concrete form, and report what could not be inferred.

use colibri_syntax::{Diagnostic, Span};

use crate::checker::Checker;
use crate::hir::{
    Anchor, Arg, BinOp, BitOp, Block, Builtin, Callee, CaptureMode, Coercion, Expr, ExprKind,
    ForBinding, ForSource, Intrinsic, Lit, LocalInfo, Num, Operand, Pat, PatKind, Place, Stmt,
    StmtKind, Storage, UnOp,
};
use crate::infer::InferCtx;
use crate::insight::{RawFact, Target, expr_facts, type_fact};
use crate::traits::Source;
use crate::types::{IntTy, MAX_TYPE_PARTS, Ty, is_operator};

pub(crate) fn zonk_body(
    ck: &mut Checker<'_>,
    infer: &mut InferCtx,
    block: &mut Block,
    locals: &mut [LocalInfo],
    diags: &mut Vec<Diagnostic>,
    had_errors: bool,
    param_count: usize,
) {
    let mut z = Zonker {
        ck,
        infer,
        diags,
        reported_unresolved: false,
        reported_oversized: false,
        had_errors,
        storage: Vec::new(),
        locals: Vec::new(),
        lent_locals: Vec::new(),
        lent_parts: false,
    };
    // No type of this body can hold a slice before one is named (`Checker::slices_named`).
    z.lent_parts = z.ck.slices_named;
    // What settling the body finalized before this.
    z.oversized(block.span);
    for local in locals.iter_mut() {
        z.ty(&mut local.ty, local.span);
    }
    if z.ck.facts.is_some() {
        z.locals = locals
            .iter()
            .enumerate()
            .map(|(i, l)| {
                let binding = match (l.mutable, i < param_count) {
                    (false, _) => "",
                    (true, true) => "mut ",
                    (true, false) => "let mut ",
                };
                (l.name.clone(), binding, l.span, l.ty.clone())
            })
            .collect();
        if let Some(out) = z.ck.facts.as_mut() {
            for (name, binding, span, ty) in &z.locals {
                if name != "<temp>" && !ty.is_error() {
                    out.push(RawFact {
                        span: *span,
                        ty: ty.clone(),
                        target: Target::Local {
                            name: name.clone(),
                            binding,
                            def: *span,
                        },
                    });
                }
            }
        }
    }
    z.storage = locals.iter().map(|l| l.storage).collect();
    if z.ck.slices_named {
        z.lent_locals = locals
            .iter()
            .map(|l| z.ck.is_lent_ty(&l.ty).map(|hit| (l.name.clone(), hit)))
            .collect();
    }
    z.block(block);
    z.oversized(block.span);
}

struct Zonker<'a, 'b> {
    ck: &'a mut Checker<'b>,
    infer: &'a mut InferCtx,
    diags: &'a mut Vec<Diagnostic>,
    /// Whether an unresolved type was already reported in this body: the others are the same
    /// mistake seen again (the binding, the literal, each use).
    reported_unresolved: bool,
    /// Whether a type too large to finalize was already reported in this body.
    reported_oversized: bool,
    /// The body already has an error, which probably explains any open type or bad key.
    had_errors: bool,
    /// How each local of the body is stored, to give captures of cell variables their mode.
    storage: Vec<Storage>,
    /// Name, mutability, declaration and type of each local, kept only when recording.
    locals: Vec<(String, &'static str, Span, Ty)>,
    /// For each local whose type is or holds a lent type (`Slice`, `SliceMut`), its name and
    /// where: a closure cannot capture it.
    lent_locals: Vec<Option<(String, crate::lent::LentHit)>>,
    /// Whether a type of this body may still be reported for a lent part: a slice type was
    /// named, and no such error was reported in this body yet.
    lent_parts: bool,
}

/// The arithmetic kind of a resolved operand type.
fn num_of(ty: &Ty) -> Num {
    Num::of(ty).unwrap_or(Num::Int(IntTy::I64))
}

/// The integer type of a resolved operand of a bitwise operator (`int` after an error).
fn int_of(ty: &Ty) -> IntTy {
    match ty {
        Ty::Int(i) => *i,
        _ => IntTy::I64,
    }
}

/// The comparison kind of a resolved operand type.
fn operand_of(ty: &Ty) -> Operand {
    match ty {
        Ty::Float => Operand::Float,
        Ty::F32 => Operand::F32,
        Ty::Int(i) => Operand::Int(*i),
        Ty::Bool => Operand::Bool,
        Ty::Char => Operand::Char,
        Ty::Str => Operand::Str,
        Ty::Unit => Operand::Unit,
        // A type parameter stands for any type, so it compares by what the values are.
        Ty::Tuple(_)
        | Ty::Adt(..)
        | Ty::List(_)
        | Ty::Map(..)
        | Ty::Set(_)
        | Ty::Option(_)
        | Ty::Range(_)
        | Ty::Ptr(_)
        | Ty::Bytes
        | Ty::Param(..) => Operand::Structural,
        _ => Operand::Int(IntTy::I64),
    }
}

/// An operator re-derived from the resolved type of its operands, which the checker could
/// not know while a literal was still untyped.
fn resolve_binop(op: BinOp, operand: &Ty) -> BinOp {
    match op {
        BinOp::Arith(..) | BinOp::Concat if matches!(operand, Ty::Str | Ty::Bytes) => BinOp::Concat,
        BinOp::Arith(a, _) => BinOp::Arith(a, num_of(operand)),
        BinOp::Bit(b, _) => BinOp::Bit(b, int_of(operand)),
        BinOp::Concat => BinOp::Concat,
        BinOp::Cmp(c, _) => BinOp::Cmp(c, operand_of(operand)),
        BinOp::Is => BinOp::Is,
        BinOp::User(_) => op,
    }
}

impl Zonker<'_, '_> {
    /// Reports, once for the body, a type that [`InferCtx::finalize`] refused for its size.
    #[inline(always)]
    fn oversized(&mut self, span: Span) {
        if self.infer.take_oversized() {
            self.report_oversized(span);
        }
    }

    #[cold]
    #[inline(never)]
    fn report_oversized(&mut self, span: Span) {
        if !self.reported_oversized {
            self.reported_oversized = true;
            self.diags.push(
                Diagnostic::error(
                    format!(
                        "the type of this expression is too large (more than {MAX_TYPE_PARTS} parts)"
                    ),
                    span,
                )
                .with_hint("give the pieces a name with a `struct`"),
            );
        }
    }

    fn ty(&mut self, ty: &mut Ty, span: Span) {
        let (resolved, unresolved) = self.infer.finalize(ty);
        self.oversized(span);
        if unresolved && !self.reported_unresolved && !self.had_errors {
            self.reported_unresolved = true;
            let (message, hint) = match &resolved {
                Ty::List(_) => (
                    "cannot infer the element type of this list",
                    "add a type annotation, for example `let xs: List[int] = []`",
                ),
                Ty::Map(..) => (
                    "cannot infer the key and value types of this map",
                    "add a type annotation, for example `let m: Map[str, int] = {:}`",
                ),
                Ty::Set(_) => (
                    "cannot infer the element type of this set",
                    "add a type annotation, for example `let s: Set[int] = Set([])`",
                ),
                Ty::Option(_) => (
                    "cannot infer the type of this optional value",
                    "add a type annotation, for example `let x: int? = none`",
                ),
                _ => (
                    "cannot infer the type of this expression",
                    "add a type annotation",
                ),
            };
            self.diags
                .push(Diagnostic::error(message, span).with_hint(hint));
        }
        // A lent type may be a parameter or a local, and an expression of that type; anything
        // that holds one would keep it past the call (the part of the rules a signature,
        // a field or a global cannot see: what is inferred).
        if self.lent_parts {
            self.lent_part(&resolved, span);
        } else if cfg!(debug_assertions) {
            // Checks that no slice type is missed by the flag.
            self.ck.lent_possible(&resolved);
        }
        *ty = resolved;
    }

    /// Reports a lent type held in a part of `ty` (the first one in the body).
    #[cold]
    #[inline(never)]
    fn lent_part(&mut self, ty: &Ty, span: Span) {
        if let Some(hit) = self.ck.is_lent_ty(ty)
            && !hit.is_whole()
        {
            self.lent_parts = false;
            let whole = self.ck.show_ty(ty);
            self.ck
                .report_lent_to(self.diags, &crate::lent::LentSite::Part(whole), &hit, span);
        }
    }

    /// A lent type among the type arguments of a call or a function value.
    fn type_arg(&mut self, ty: &mut Ty, span: Span) {
        self.ty(ty, span);
        if let Some(hit) = self.ck.is_lent_ty(ty) {
            self.ck
                .report_lent_to(self.diags, &crate::lent::LentSite::TypeArg, &hit, span);
        }
    }

    fn block(&mut self, b: &mut Block) {
        self.ty(&mut b.ty, b.span);
        for s in &mut b.stmts {
            self.stmt(s);
        }
        if let Some(t) = &mut b.tail {
            self.expr(t);
        }
    }

    fn stmt(&mut self, s: &mut Stmt) {
        match &mut s.kind {
            StmtKind::Let { init, .. } => self.expr(init),
            StmtKind::Expr(e) => self.expr(e),
            StmtKind::LetPat { pat, init } => {
                self.pat(pat);
                self.expr(init);
            }
            StmtKind::Assign { place, op, rhs } => {
                self.place(place);
                self.expr(rhs);
                if let Some(op) = op {
                    *op = resolve_binop(*op, &place.ty);
                }
            }
            StmtKind::Return(v) => {
                if let Some(v) = v {
                    self.expr(v);
                }
            }
            // The initialiser is a body of its own, finished when it was checked.
            StmtKind::Break(_) | StmtKind::Continue(_) | StmtKind::InitGlobal { .. } => {}
            StmtKind::Defer(inner) => {
                // The deferred statement is shared by the cleanup list at runtime, but is
                // still uniquely owned here.
                if let Some(inner) = std::rc::Rc::get_mut(inner) {
                    self.stmt(inner);
                }
            }
        }
    }

    fn error(&mut self, message: String, span: Span) {
        self.diags.push(Diagnostic::error(message, span));
    }

    /// A bitwise operand whose type turned out, after inference, not to be an integer (an
    /// untyped literal that something else made a float).
    fn require_integer(&mut self, symbol: &str, ty: &Ty, span: Span) {
        if !matches!(ty, Ty::Int(_) | Ty::Error) {
            self.error(
                format!("`{symbol}` cannot be applied to a value of type `{ty}`"),
                span,
            );
        }
    }

    /// Gives an untyped literal its final form: an integer literal used as a float becomes
    /// one, and an integer literal must fit the type it ended up with.
    fn literal(&mut self, lit: &mut Lit, ty: &Ty, span: Span) {
        let value = match lit {
            Lit::Int(i) => Some(i128::from(*i)),
            Lit::U64(u) => Some(i128::from(*u)),
            _ => None,
        };
        match (ty, value) {
            (Ty::Int(t), Some(v)) => {
                if !t.fits(v) {
                    self.literal_does_not_fit(v, *t, span);
                } else if *t == IntTy::U64 {
                    *lit = Lit::U64(v as u64);
                } else {
                    *lit = Lit::Int(v as i64);
                }
            }
            (Ty::Float, Some(v)) => *lit = Lit::Float(v as f64),
            (Ty::F32, Some(v)) => *lit = Lit::F32(v as f32),
            (Ty::F32, None) => {
                if let Lit::Float(x) = lit {
                    *lit = Lit::F32(*x as f32);
                }
            }
            _ => {}
        }
    }

    /// The value of an integer literal of a pattern, wide enough for a `u64` above `i64::MAX`.
    fn pat_int(l: &Lit) -> Option<i128> {
        match l {
            Lit::Int(v) => Some(i128::from(*v)),
            Lit::U64(v) => Some(i128::from(*v)),
            _ => None,
        }
    }

    fn literal_does_not_fit(&mut self, value: i128, ty: IntTy, span: Span) {
        let name = ty.name();
        self.diags.push(
            Diagnostic::error(format!("literal {value} does not fit in `{name}`"), span)
                .with_hint(format!("`{name}` holds {} to {}", ty.min(), ty.max())),
        );
    }

    fn pat(&mut self, p: &mut Pat) {
        self.ty(&mut p.ty, p.span);
        if let Ty::Int(t) = p.ty {
            let bounds = match &p.kind {
                PatKind::Lit(l) => Self::pat_int(l).into_iter().collect(),
                PatKind::Range { lo, hi, .. } => [lo, hi]
                    .into_iter()
                    .flatten()
                    .filter_map(Self::pat_int)
                    .collect(),
                _ => Vec::new(),
            };
            for v in bounds {
                if !t.fits(v) {
                    self.literal_does_not_fit(v, t, p.span);
                }
            }
        }
        match &mut p.kind {
            PatKind::Bind(_, Some(inner)) => self.pat(inner),
            PatKind::Variant { args: items, .. }
            | PatKind::Struct { fields: items, .. }
            | PatKind::Tuple(items)
            | PatKind::Or(items) => items.iter_mut().for_each(|item| self.pat(item)),
            PatKind::Bind(_, None)
            | PatKind::Wild
            | PatKind::Lit(_)
            | PatKind::Range { .. }
            | PatKind::Const(_) => {}
        }
    }

    fn place(&mut self, p: &mut Place) {
        // A place's type is that of a resolved local or global; nothing to report here.
        p.ty = self.infer.finalize(&p.ty).0;
        match &mut p.anchor {
            Anchor::Local(_) | Anchor::Global(_) => {}
            Anchor::ClassField(e, _) => self.expr(e),
            Anchor::ListElem(a, b, _) | Anchor::MapEntry(a, b, _) | Anchor::BufElem(a, b) => {
                self.expr(a);
                self.expr(b);
            }
        }
    }

    fn expr(&mut self, e: &mut Expr) {
        self.ty(&mut e.ty, e.span);
        if let Some(out) = self.ck.facts.as_mut() {
            type_fact(e, out);
        }
        match &mut e.kind {
            ExprKind::Lit(lit) => self.literal(lit, &e.ty, e.span),
            ExprKind::Read(p) => self.place(p),
            ExprKind::Unary(op, x) => {
                self.expr(x);
                match op {
                    UnOp::Neg(_) => {
                        if let Ty::Int(t) = x.ty
                            && !t.is_signed()
                        {
                            self.error(
                                format!("cannot negate a value of type `{}`", t.name()),
                                e.span,
                            );
                        }
                        *op = UnOp::Neg(num_of(&x.ty));
                    }
                    UnOp::BitNot(_) => {
                        self.require_integer("~", &x.ty, e.span);
                        *op = UnOp::BitNot(int_of(&x.ty));
                    }
                    UnOp::Not | UnOp::User(_) => {}
                }
            }
            ExprKind::Binary(op, l, r) => {
                self.expr(l);
                self.expr(r);
                if let BinOp::Bit(b, _) = op {
                    let symbol = match b {
                        BitOp::And => "&",
                        BitOp::Or => "|",
                        BitOp::Xor => "^",
                        BitOp::Shl => "<<",
                        BitOp::Shr => ">>",
                    };
                    self.require_integer(symbol, &l.ty, e.span);
                    self.require_integer(symbol, &r.ty, e.span);
                }
                *op = resolve_binop(*op, &l.ty);
            }
            ExprKind::And(l, r) | ExprKind::Or(l, r) => {
                self.expr(l);
                self.expr(r);
            }
            ExprKind::Call(call) => {
                for t in &mut call.type_args {
                    self.type_arg(t, e.span);
                }
                for a in &mut call.args {
                    match a {
                        Arg::Value(v) => self.expr(v),
                        Arg::Place(p) => self.place(p),
                    }
                }
                // The sum of an empty list of floats is `0.0`: the engine cannot tell from
                // the (empty) list, so the checker hands it the zero.
                if e.ty == Ty::Float
                    && call.callee == Callee::Intrinsic(Intrinsic::Builtin(Builtin::ListSum))
                {
                    let zero = Expr {
                        kind: ExprKind::Lit(Lit::Float(0.0)),
                        ty: Ty::Float,
                        span: e.span,
                    };
                    call.args.push(Arg::Value(zero));
                }
                // `it.sum()` has the same need: the prelude's `__iter_sum` starts from the zero
                // of its type, `0` or `0.0`.
                if call.callee == Callee::Intrinsic(Intrinsic::Builtin(Builtin::IterSum)) {
                    let (lit, ty) = if e.ty == Ty::Float {
                        (Lit::Float(0.0), Ty::Float)
                    } else {
                        (Lit::Int(0), Ty::INT)
                    };
                    call.args.push(Arg::Value(Expr {
                        kind: ExprKind::Lit(lit),
                        ty,
                        span: e.span,
                    }));
                }
            }
            ExprKind::StrConcat(parts) => parts.iter_mut().for_each(|p| self.expr(p)),
            ExprKind::If { cond, then, else_ } => {
                self.expr(cond);
                self.block(then);
                if let Some(b) = else_ {
                    self.block(b);
                }
            }
            ExprKind::Block(b) => self.block(b),
            ExprKind::Loop { body, .. } => self.block(body),
            ExprKind::For(f) => {
                match &mut f.source {
                    ForSource::Range { start, end, .. } => {
                        self.expr(start);
                        self.expr(end);
                    }
                    ForSource::List { list: e, .. }
                    | ForSource::Map(e)
                    | ForSource::Set(e)
                    | ForSource::Iter(e) => self.expr(e),
                }
                if let ForBinding::Pat(p) = &mut f.binding {
                    self.pat(p);
                }
                self.block(&mut f.body);
            }
            ExprKind::Struct { fields: items, .. }
            | ExprKind::Object { fields: items, .. }
            | ExprKind::Variant { args: items, .. }
            | ExprKind::ListLit(items)
            | ExprKind::Tuple(items) => items.iter_mut().for_each(|item| self.expr(item)),
            ExprKind::MapLit(entries) => {
                for (k, v) in entries {
                    self.expr(k);
                    self.expr(v);
                }
            }
            ExprKind::ToWeak(inner) | ExprKind::FromWeak(inner) | ExprKind::Go(inner) => {
                self.expr(inner)
            }
            ExprKind::Coerce(inner, how) => {
                self.expr(inner);
                if matches!(how, Coercion::ToDyn(_) | Coercion::ToDynBound(_))
                    && let Ty::Dyn(iface, args) = &e.ty
                    && !inner.ty.is_error()
                    && !matches!(inner.ty, Ty::Never)
                    && !args.iter().any(Ty::is_error)
                {
                    match self.ck.env().implements(&inner.ty, *iface, args) {
                        Ok(Source::User(id)) => *how = Coercion::ToDyn(id),
                        Ok(Source::Bound) => *how = Coercion::ToDynBound(*iface),
                        Ok(Source::Derived) if !is_operator(*iface) => {
                            if let Some(id) = self.ck.impl_of(&inner.ty, *iface) {
                                *how = Coercion::ToDyn(id);
                            }
                        }
                        Ok(Source::Dyn) => {
                            let span = e.span;
                            let inner_expr = std::mem::replace(
                                inner.as_mut(),
                                Expr {
                                    kind: ExprKind::Error,
                                    ty: Ty::Error,
                                    span,
                                },
                            );
                            *e = inner_expr;
                            e.span = span;
                        }
                        Ok(Source::Derived) | Err(_) => {}
                    }
                }
            }
            ExprKind::GoIn(group, call) => {
                self.expr(group);
                self.expr(call);
            }
            ExprKind::Project(base, _) => self.expr(base),
            ExprKind::Match { scrutinee, arms } => {
                self.expr(scrutinee);
                for arm in arms {
                    self.pat(&mut arm.pat);
                    if let Some(g) = &mut arm.guard {
                        self.expr(g);
                    }
                    self.block(&mut arm.body);
                }
            }
            ExprKind::FnRef { type_args, .. } => {
                for t in type_args {
                    self.type_arg(t, e.span);
                }
            }
            ExprKind::Range { start, end, .. } => {
                self.expr(start);
                self.expr(end);
            }
            ExprKind::Closure(c) => {
                // A captured variable that lives in a cell is shared, not copied.
                for cap in &mut c.captures {
                    let cell = self.storage.get(cap.outer.0 as usize) == Some(&Storage::Cell);
                    if cap.mode == CaptureMode::ByValue && cell {
                        cap.mode = CaptureMode::Cell;
                    }
                    if let Some(Some((name, hit))) = self.lent_locals.get(cap.outer.0 as usize) {
                        self.ck.report_lent_to(
                            self.diags,
                            &crate::lent::LentSite::Capture(name.clone()),
                            hit,
                            e.span,
                        );
                    }
                }
            }
            ExprKind::Error => {}
        }
        if let Some(out) = self.ck.facts.as_mut() {
            let locals = &self.locals;
            let lookup = |id: crate::hir::LocalId| locals.get(id.0 as usize).cloned();
            expr_facts(e, &lookup, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hir::{ArithOp, CmpOp};

    #[test]
    fn operators_follow_operand_types() {
        let add = BinOp::Arith(ArithOp::Add, Num::Int(IntTy::I64));
        assert_eq!(
            resolve_binop(add, &Ty::Float),
            BinOp::Arith(ArithOp::Add, Num::Float)
        );
        assert_eq!(resolve_binop(add, &Ty::Str), BinOp::Concat);
        let lt = BinOp::Cmp(CmpOp::Lt, Operand::Int(IntTy::I64));
        assert_eq!(
            resolve_binop(lt, &Ty::Str),
            BinOp::Cmp(CmpOp::Lt, Operand::Str)
        );
    }
}
