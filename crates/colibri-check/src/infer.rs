//! Unification of inference variables, scoped to one function body (DESIGN §5.4, §17.3).
//!
//! Variables come in three kinds. A *general* variable stands for any type. An *integer
//! literal* variable (the type of an untyped `1`) may become any integer or float type, and a
//! *float literal* variable (the type of `2.0`) only a float type, which is how untyped
//! numeric literals adapt to what they are used as (DESIGN §3.4). Whatever is left unbound at
//! the end of the function defaults to `int` / `float`.

use std::cell::Cell;

use crate::types::{MAX_TYPE_PARTS, ParamId, Ty, TyVar};

/// What a variable is allowed to become.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VarKind {
    General,
    /// The type of an untyped integer literal.
    IntLit,
    /// The type of an untyped float literal.
    FloatLit,
}

#[derive(Clone, Debug)]
struct Var {
    kind: VarKind,
    rank: u8,
    parent: Cell<Option<TyVar>>,
    bound: Option<Ty>,
}

enum Shallow<'a> {
    Var(TyVar),
    Ty(&'a Ty),
}

/// Two types that cannot be made equal.
#[derive(Clone, Debug, PartialEq)]
pub struct Mismatch;

/// The unification table of one function body.
#[derive(Default, Debug)]
pub struct InferCtx {
    vars: Vec<Var>,
    /// How many times [`InferCtx::finalize`] met a type of more than [`MAX_TYPE_PARTS`] parts
    /// (and gave [`Ty::Error`] for it).
    oversized: usize,
    /// Whether the body is the prelude's, whose types are known to be small: they are not
    /// counted ([`InferCtx::trust_sizes`]).
    trusted: bool,
}

impl InferCtx {
    pub fn new() -> Self {
        Self::default()
    }

    /// A fresh unbound variable of the given kind.
    pub fn fresh(&mut self, kind: VarKind) -> Ty {
        self.vars.push(Var {
            kind,
            rank: 0,
            parent: Cell::new(None),
            bound: None,
        });
        Ty::Infer(TyVar(self.vars.len() as u32 - 1))
    }

    /// Finds the union-find root of `v` with full iterative path compression.
    fn find_root(&self, mut v: TyVar) -> TyVar {
        let mut root = v;
        while let Some(p) = self.vars[root.0 as usize].parent.get() {
            root = p;
        }
        while let Some(p) = self.vars[v.0 as usize].parent.get() {
            if p == root {
                break;
            }
            self.vars[v.0 as usize].parent.set(Some(root));
            v = p;
        }
        root
    }

    /// Follows variable bindings at the top of `ty` without cloning.
    fn shallow_ref<'a>(&'a self, mut ty: &'a Ty) -> Shallow<'a> {
        while let Ty::Infer(v) = ty {
            let root = self.find_root(*v);
            match &self.vars[root.0 as usize].bound {
                Some(next) => ty = next,
                None => return Shallow::Var(root),
            }
        }
        Shallow::Ty(ty)
    }

    /// The kind of `ty` if it is an unbound variable.
    pub fn unbound_kind(&self, ty: &Ty) -> Option<VarKind> {
        match self.shallow_ref(ty) {
            Shallow::Var(v) => Some(self.vars[v.0 as usize].kind),
            Shallow::Ty(_) => None,
        }
    }

    /// Follows variable bindings at the top of `ty`.
    pub fn shallow(&self, ty: &Ty) -> Ty {
        match self.shallow_ref(ty) {
            Shallow::Var(v) => Ty::Infer(v),
            Shallow::Ty(t) => t.clone(),
        }
    }

    /// Whether `ty`, with its bound variables replaced by what they are bound to, has more than
    /// `cap` parts (a variable counts as one). It stops counting at `cap`, so it costs at most
    /// that much however large the type is.
    pub fn exceeds(&self, ty: &Ty, cap: usize) -> bool {
        // Most types are small and shallow: count them by recursion, with no allocation.
        let mut left = cap;
        match self.count_shallow(ty, &mut left, 0) {
            Some(over) => over,
            None => self.exceeds_deep(ty, cap),
        }
    }

    /// [`InferCtx::exceeds`] by recursion, `Some(answer)`; `None` when the type nests deeper than
    /// recursion should go.
    fn count_shallow(&self, ty: &Ty, left: &mut usize, depth: u32) -> Option<bool> {
        if depth > 16 {
            return None;
        }
        if *left == 0 {
            return Some(true);
        }
        *left -= 1;
        let Shallow::Ty(t) = self.shallow_ref(ty) else {
            return Some(false);
        };
        let mut each = |parts: &mut dyn Iterator<Item = &Ty>| -> Option<bool> {
            for part in parts {
                if self.count_shallow(part, left, depth + 1)? {
                    return Some(true);
                }
            }
            Some(false)
        };
        match t {
            Ty::Tuple(ts) | Ty::Adt(_, ts) | Ty::Dyn(_, ts) => each(&mut ts.iter()),
            Ty::List(x) | Ty::Set(x) | Ty::Option(x) | Ty::Range(x) | Ty::Ptr(x) => {
                each(&mut std::iter::once(&**x))
            }
            Ty::Map(k, v) => each(&mut [&**k, &**v].into_iter()),
            Ty::Fn(ps, r) => each(&mut ps.iter().chain(std::iter::once(&**r))),
            _ => Some(false),
        }
    }

    /// [`InferCtx::exceeds`] with a stack of its own, for types that nest deeply.
    #[cold]
    fn exceeds_deep(&self, ty: &Ty, cap: usize) -> bool {
        let mut left = cap;
        let mut stack = vec![ty];
        while let Some(t) = stack.pop() {
            if left == 0 {
                return true;
            }
            left -= 1;
            let Shallow::Ty(t) = self.shallow_ref(t) else {
                continue;
            };
            match t {
                Ty::Tuple(ts) | Ty::Adt(_, ts) | Ty::Dyn(_, ts) => stack.extend(ts),
                Ty::List(x) | Ty::Set(x) | Ty::Option(x) | Ty::Range(x) | Ty::Ptr(x) => {
                    stack.push(x);
                }
                Ty::Map(k, v) => stack.extend([&**k, &**v]),
                Ty::Fn(ps, r) => {
                    stack.extend(ps);
                    stack.push(r);
                }
                _ => {}
            }
        }
        false
    }

    /// `ty` with every bound variable replaced; unbound ones stay.
    pub fn resolve(&self, ty: &Ty) -> Ty {
        self.map(ty, &mut |v| Ty::Infer(v))
    }

    /// `ty` for a message: unbound variables are named by what is known of them, so an
    /// untyped literal reads `{integer}` or `{float}` and anything else `_`, at any depth.
    pub fn display_ty(&self, ty: &Ty) -> Ty {
        self.map(ty, &mut |v| {
            let name = match self.vars[v.0 as usize].kind {
                VarKind::IntLit => "{integer}",
                VarKind::FloatLit => "{float}",
                VarKind::General => "_",
            };
            Ty::Param(ParamId(u32::MAX), name.into())
        })
    }

    /// `ty` for a message about something other than the literal itself (a missing method, a
    /// loop over a value): an untyped literal reads as the type it would default to, so
    /// `List[{integer}]` shows as `List[int]`.
    pub fn display_ty_defaulted(&self, ty: &Ty) -> Ty {
        self.map(ty, &mut |v| {
            let name = match self.vars[v.0 as usize].kind {
                VarKind::IntLit => "int",
                VarKind::FloatLit => "float",
                VarKind::General => "_",
            };
            Ty::Param(ParamId(u32::MAX), name.into())
        })
    }

    /// Like [`InferCtx::resolve`], but unbound literal variables become their default (`int`,
    /// `float`) and unbound general variables become [`Ty::Error`]. Returns whether a general
    /// variable was left unresolved.
    ///
    /// A type of more than [`MAX_TYPE_PARTS`] parts is [`Ty::Error`] and noted
    /// ([`InferCtx::take_oversized`]): variables bound after the expressions that mention them were
    /// checked can make a type far larger than any of those expressions had.
    pub fn finalize(&mut self, ty: &Ty) -> (Ty, bool) {
        let mut unresolved = false;
        // `map` only reads the table, so the closure can read it too: no copy of every
        // variable's kind per call.
        let vars = &self.vars;
        let mut unbound = |v: TyVar| match vars[v.0 as usize].kind {
            VarKind::IntLit => Ty::INT,
            VarKind::FloatLit => Ty::Float,
            VarKind::General => {
                unresolved = true;
                Ty::Error
            }
        };
        if self.trusted {
            let out = self.map(ty, &mut unbound);
            return (out, unresolved);
        }
        let mut left = MAX_TYPE_PARTS;
        match self.map_capped(ty, &mut left, &mut unbound) {
            Some(out) => (out, unresolved),
            None => {
                self.oversized += 1;
                (Ty::Error, false)
            }
        }
    }

    /// Whether [`InferCtx::finalize`] refused a type for its size since the last call.
    #[inline]
    pub fn take_oversized(&mut self) -> bool {
        self.oversized > 0 && std::mem::take(&mut self.oversized) > 0
    }

    /// Says that the body's types need not be counted by [`InferCtx::finalize`]: the body is
    /// the prelude's own code, fixed and small.
    pub fn trust_sizes(&mut self) {
        self.trusted = true;
    }

    fn map(&self, ty: &Ty, unbound: &mut dyn FnMut(TyVar) -> Ty) -> Ty {
        match self.shallow_ref(ty) {
            Shallow::Var(v) => unbound(v),
            Shallow::Ty(t) => {
                let mut go = |x: &Ty| self.map(x, unbound);
                match t {
                    Ty::Tuple(ts) => Ty::Tuple(ts.iter().map(&mut go).collect()),
                    Ty::Adt(id, ts) => Ty::Adt(*id, ts.iter().map(&mut go).collect()),
                    Ty::Dyn(id, ts) => Ty::Dyn(*id, ts.iter().map(&mut go).collect()),
                    Ty::List(x) => Ty::List(Box::new(go(x))),
                    Ty::Set(x) => Ty::Set(Box::new(go(x))),
                    Ty::Option(x) => Ty::Option(Box::new(go(x))),
                    Ty::Range(x) => Ty::Range(Box::new(go(x))),
                    Ty::Ptr(x) => Ty::Ptr(Box::new(go(x))),
                    Ty::Map(k, v) => Ty::Map(Box::new(go(k)), Box::new(go(v))),
                    Ty::Fn(ps, r) => Ty::Fn(ps.iter().map(&mut go).collect(), Box::new(go(r))),
                    _ => t.clone(),
                }
            }
        }
    }

    /// [`InferCtx::map`], `None` when the type has more than `left` parts (a part is a name, a
    /// type argument, a tuple element).
    fn map_capped(
        &self,
        ty: &Ty,
        left: &mut usize,
        unbound: &mut dyn FnMut(TyVar) -> Ty,
    ) -> Option<Ty> {
        *left = left.checked_sub(1)?;
        Some(match self.shallow_ref(ty) {
            Shallow::Var(v) => unbound(v),
            Shallow::Ty(t) => {
                // Exactly as many as there are: a `collect` into `Option` would not know.
                let mut each = |ts: &[Ty]| -> Option<Vec<Ty>> {
                    let mut out = Vec::with_capacity(ts.len());
                    for x in ts {
                        out.push(self.map_capped(x, left, unbound)?);
                    }
                    Some(out)
                };
                match t {
                    Ty::Tuple(ts) => Ty::Tuple(each(ts)?),
                    Ty::Adt(id, ts) => Ty::Adt(*id, each(ts)?),
                    Ty::Dyn(id, ts) => Ty::Dyn(*id, each(ts)?),
                    Ty::Fn(ps, r) => {
                        let ps = each(ps)?;
                        Ty::Fn(ps, Box::new(self.map_capped(r, left, unbound)?))
                    }
                    Ty::List(x) => Ty::List(Box::new(self.map_capped(x, left, unbound)?)),
                    Ty::Set(x) => Ty::Set(Box::new(self.map_capped(x, left, unbound)?)),
                    Ty::Option(x) => Ty::Option(Box::new(self.map_capped(x, left, unbound)?)),
                    Ty::Range(x) => Ty::Range(Box::new(self.map_capped(x, left, unbound)?)),
                    Ty::Ptr(x) => Ty::Ptr(Box::new(self.map_capped(x, left, unbound)?)),
                    Ty::Map(k, v) => Ty::Map(
                        Box::new(self.map_capped(k, left, unbound)?),
                        Box::new(self.map_capped(v, left, unbound)?),
                    ),
                    _ => t.clone(),
                }
            }
        })
    }

    /// Makes `a` and `b` the same type, binding variables as needed. [`Ty::Error`] unifies with
    /// everything.
    pub fn unify(&mut self, a: &Ty, b: &Ty) -> Result<(), Mismatch> {
        match (self.shallow_ref(a), self.shallow_ref(b)) {
            (Shallow::Ty(Ty::Error), _) | (_, Shallow::Ty(Ty::Error)) => Ok(()),
            (Shallow::Var(x), Shallow::Var(y)) if x == y => Ok(()),
            (Shallow::Var(x), Shallow::Var(y)) => {
                let (kx, ky) = (self.kind(x), self.kind(y));
                // Bind the more general variable to the more specific one. An integer literal
                // meeting a float literal becomes a float.
                let combined = match (kx, ky) {
                    (VarKind::FloatLit, _) | (_, VarKind::FloatLit) => VarKind::FloatLit,
                    (VarKind::IntLit, _) | (_, VarKind::IntLit) => VarKind::IntLit,
                    (VarKind::General, VarKind::General) => VarKind::General,
                };
                let rx = self.vars[x.0 as usize].rank;
                let ry = self.vars[y.0 as usize].rank;
                let (loser, winner) = if rx < ry {
                    (x, y)
                } else {
                    if rx == ry {
                        self.vars[x.0 as usize].rank = rx.saturating_add(1);
                    }
                    (y, x)
                };
                self.vars[winner.0 as usize].kind = combined;
                self.vars[loser.0 as usize].parent.set(Some(winner));
                Ok(())
            }
            (Shallow::Var(v), Shallow::Ty(other)) | (Shallow::Ty(other), Shallow::Var(v)) => {
                let ok = match self.kind(v) {
                    VarKind::General => !self.occurs(v, other),
                    VarKind::IntLit => matches!(other, Ty::Int(_) | Ty::Float | Ty::F32),
                    VarKind::FloatLit => matches!(other, Ty::Float | Ty::F32),
                };
                if ok {
                    let ty = other.clone();
                    self.bind(v, ty);
                    Ok(())
                } else {
                    Err(Mismatch)
                }
            }
            (Shallow::Ty(ta), Shallow::Ty(tb)) => {
                if ta == tb {
                    return Ok(());
                }
                match (ta, tb) {
                    (Ty::Tuple(xs), Ty::Tuple(ys)) if xs.len() == ys.len() => {
                        let (xs, ys) = (xs.clone(), ys.clone());
                        xs.iter().zip(&ys).try_for_each(|(x, y)| self.unify(x, y))
                    }
                    (Ty::Adt(i, xs), Ty::Adt(j, ys)) | (Ty::Dyn(i, xs), Ty::Dyn(j, ys))
                        if i == j && xs.len() == ys.len() =>
                    {
                        let (xs, ys) = (xs.clone(), ys.clone());
                        xs.iter().zip(&ys).try_for_each(|(x, y)| self.unify(x, y))
                    }
                    (Ty::List(x), Ty::List(y))
                    | (Ty::Set(x), Ty::Set(y))
                    | (Ty::Option(x), Ty::Option(y))
                    | (Ty::Range(x), Ty::Range(y))
                    | (Ty::Ptr(x), Ty::Ptr(y)) => {
                        let (x, y) = ((**x).clone(), (**y).clone());
                        self.unify(&x, &y)
                    }
                    (Ty::Map(k1, v1), Ty::Map(k2, v2)) => {
                        let (k1, v1, k2, v2) = (
                            (**k1).clone(),
                            (**v1).clone(),
                            (**k2).clone(),
                            (**v2).clone(),
                        );
                        self.unify(&k1, &k2)?;
                        self.unify(&v1, &v2)
                    }
                    (Ty::Fn(p1, r1), Ty::Fn(p2, r2)) if p1.len() == p2.len() => {
                        let (p1, r1, p2, r2) =
                            (p1.clone(), (**r1).clone(), p2.clone(), (**r2).clone());
                        p1.iter().zip(&p2).try_for_each(|(x, y)| self.unify(x, y))?;
                        self.unify(&r1, &r2)
                    }
                    _ => Err(Mismatch),
                }
            }
        }
    }

    /// Whether `actual` can be used where `expected` is wanted: unification, except that
    /// [`Ty::Never`] converts to anything.
    pub fn coerce(&mut self, actual: &Ty, expected: &Ty) -> Result<(), Mismatch> {
        if matches!(self.shallow_ref(actual), Shallow::Ty(Ty::Never)) {
            return Ok(());
        }
        self.unify(actual, expected)
    }

    fn kind(&self, v: TyVar) -> VarKind {
        self.vars[v.0 as usize].kind
    }

    fn bind(&mut self, v: TyVar, ty: Ty) {
        self.vars[v.0 as usize].bound = Some(ty);
    }

    fn occurs(&self, v: TyVar, ty: &Ty) -> bool {
        match self.shallow_ref(ty) {
            Shallow::Var(w) => v == w,
            Shallow::Ty(t) => match t {
                Ty::Tuple(ts) | Ty::Adt(_, ts) | Ty::Dyn(_, ts) => {
                    ts.iter().any(|t| self.occurs(v, t))
                }
                Ty::List(t) | Ty::Set(t) | Ty::Option(t) | Ty::Range(t) | Ty::Ptr(t) => {
                    self.occurs(v, t)
                }
                Ty::Map(a, b) => self.occurs(v, a) || self.occurs(v, b),
                Ty::Fn(ps, r) => ps.iter().any(|t| self.occurs(v, t)) || self.occurs(v, r),
                _ => false,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_adapts_to_float_but_not_to_str() {
        let mut cx = InferCtx::new();
        let lit = cx.fresh(VarKind::IntLit);
        assert!(cx.unify(&lit, &Ty::Float).is_ok());
        assert_eq!(cx.resolve(&lit), Ty::Float);

        let lit = cx.fresh(VarKind::IntLit);
        assert!(cx.unify(&lit, &Ty::Str).is_err());
    }

    #[test]
    fn float_literal_rejects_int() {
        let mut cx = InferCtx::new();
        let lit = cx.fresh(VarKind::FloatLit);
        assert!(cx.unify(&lit, &Ty::INT).is_err());
        assert!(cx.unify(&lit, &Ty::Float).is_ok());
        let lit = cx.fresh(VarKind::FloatLit);
        assert!(cx.unify(&lit, &Ty::Int(crate::types::IntTy::U8)).is_err());
        assert!(cx.unify(&lit, &Ty::F32).is_ok());
    }

    #[test]
    fn f32_and_float_are_distinct() {
        let mut cx = InferCtx::new();
        assert!(cx.unify(&Ty::F32, &Ty::Float).is_err());
        assert!(
            cx.unify(&Ty::Int(crate::types::IntTy::U8), &Ty::INT)
                .is_err()
        );
    }

    #[test]
    fn int_and_float_literals_unify_to_float() {
        let mut cx = InferCtx::new();
        let a = cx.fresh(VarKind::IntLit);
        let b = cx.fresh(VarKind::FloatLit);
        assert!(cx.unify(&a, &b).is_ok());
        assert_eq!(cx.finalize(&a).0, Ty::Float);
        assert_eq!(cx.finalize(&b).0, Ty::Float);
    }

    #[test]
    fn unbound_literals_default() {
        let mut cx = InferCtx::new();
        let a = cx.fresh(VarKind::IntLit);
        let b = cx.fresh(VarKind::FloatLit);
        let c = cx.fresh(VarKind::General);
        assert_eq!(cx.finalize(&a), (Ty::INT, false));
        assert_eq!(cx.finalize(&b), (Ty::Float, false));
        assert_eq!(cx.finalize(&c), (Ty::Error, true));
    }

    #[test]
    fn general_variables_bind_and_chain() {
        let mut cx = InferCtx::new();
        let a = cx.fresh(VarKind::General);
        let b = cx.fresh(VarKind::General);
        assert!(cx.unify(&a, &b).is_ok());
        assert!(cx.unify(&b, &Ty::Str).is_ok());
        assert_eq!(cx.resolve(&a), Ty::Str);
        assert!(cx.unify(&a, &Ty::Bool).is_err());
    }

    #[test]
    fn occurs_check_rejects_infinite_types() {
        let mut cx = InferCtx::new();
        let a = cx.fresh(VarKind::General);
        let list = Ty::List(Box::new(a.clone()));
        assert!(cx.unify(&a, &list).is_err());
    }

    #[test]
    fn structural_unification() {
        let mut cx = InferCtx::new();
        let a = cx.fresh(VarKind::General);
        let x = Ty::Tuple(vec![a.clone(), Ty::Str]);
        let y = Ty::Tuple(vec![Ty::Bool, Ty::Str]);
        assert!(cx.unify(&x, &y).is_ok());
        assert_eq!(cx.resolve(&a), Ty::Bool);
        assert!(
            cx.unify(&Ty::Tuple(vec![Ty::Bool]), &Ty::Tuple(vec![]))
                .is_err()
        );
    }

    #[test]
    fn error_and_never() {
        let mut cx = InferCtx::new();
        assert!(cx.unify(&Ty::Error, &Ty::Str).is_ok());
        assert!(cx.coerce(&Ty::Never, &Ty::Str).is_ok());
        assert!(cx.unify(&Ty::Never, &Ty::Str).is_err());
    }

    #[test]
    fn long_unification_chain_uses_path_compression_and_rank() {
        let start = std::time::Instant::now();
        let mut cx = InferCtx::new();
        let n = 5_000;
        let vars: Vec<Ty> = (0..n).map(|_| cx.fresh(VarKind::General)).collect();
        for pair in vars.windows(2) {
            assert!(cx.unify(&pair[0], &pair[1]).is_ok());
        }
        // Repeatedly resolve across the chain before and after binding.
        for v in &vars {
            assert_eq!(cx.shallow(v), cx.shallow(&vars[0]));
        }
        assert!(cx.unify(&vars[n - 1], &Ty::Str).is_ok());
        for v in &vars {
            assert_eq!(cx.resolve(v), Ty::Str);
        }
        // Occurs check on a long chain should also stay fast and accurate.
        let mut cx2 = InferCtx::new();
        let chain: Vec<Ty> = (0..n).map(|_| cx2.fresh(VarKind::General)).collect();
        for pair in chain.windows(2) {
            assert!(cx2.unify(&pair[0], &pair[1]).is_ok());
        }
        assert!(
            cx2.unify(&chain[n - 1], &Ty::List(Box::new(chain[0].clone())))
                .is_err()
        );
        assert!(
            start.elapsed() < std::time::Duration::from_secs(1),
            "5,000-var unification chain took {:?}",
            start.elapsed()
        );
    }
}
