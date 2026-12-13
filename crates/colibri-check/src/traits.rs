//! Interface implementations: which types implement which interfaces (DESIGN §9.2, §7.4).
//!
//! A type implements an interface through an explicit `impl`, through a derived
//! implementation of a built-in interface (`Eq`, `Ord`, `Hash` follow the structure of the
//! type; `Show` and `Clone` exist for every type), through a bound when it is a type
//! parameter, or because it is the interface value itself. [`Env::implements`] answers the
//! question for bounds, operators and `Map` keys alike, and names the part of the type that
//! is to blame when the answer is no.

use std::collections::HashMap;

use colibri_syntax::Span;

use crate::hir::{ImplId, TypeDef, TypeDefKind, TypeKey};
use crate::types::{
    ADD, CLONE, EQ, ERROR_TYPE, HASH, INTO_ERROR, ITER, ITERABLE, IntTy, NEG, OPTION_TYPE, ORD,
    ParamId, SHOW, Ty, TypeId, is_binary_operator, is_operator,
};

/// `T: Hash + Eq`, one bound: an interface and its type arguments.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BoundRef {
    pub iface: TypeId,
    pub args: Vec<Ty>,
    pub span: Span,
    /// The bound was not written here: an `impl` header takes it from the type it is for
    /// (`impl[T] Sorted[T]` has the bound `T: Ord` that `struct Sorted[T: Ord]` declares).
    /// Nothing checks it again where the impl's methods are called: the type itself was
    /// checked where it was written.
    pub implied: bool,
}

/// A declared type parameter with its bounds.
#[derive(Clone, Debug)]
pub(crate) struct GenericParamInfo {
    pub id: ParamId,
    pub name: String,
    pub span: Span,
    pub bounds: Vec<BoundRef>,
    /// The default type argument of an interface's parameter (`R = Self`), written in terms of
    /// the interface's `Self` and its earlier parameters.
    pub default: Option<Ty>,
}

impl GenericParamInfo {
    /// The parameter as a type.
    pub fn ty(&self) -> Ty {
        Ty::Param(self.id, self.name.as_str().into())
    }
}

/// An `impl Interface for Type` block, as the checker keeps it.
#[derive(Clone, Debug)]
pub(crate) struct ImplInfo {
    pub iface: TypeId,
    pub iface_args: Vec<Ty>,
    pub target: Ty,
    pub key: TypeKey,
    /// The type parameters of the `impl[..]` header.
    pub generics: Vec<GenericParamInfo>,
    /// One entry per interface method: the impl's own function, if it wrote one.
    pub methods: Vec<Option<crate::hir::FnId>>,
    pub span: Span,
    pub derived: bool,
}

/// How a type satisfies an interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    /// An explicit `impl`.
    User(ImplId),
    /// Derived from the structure of the type (DESIGN §7.4).
    Derived,
    /// A type parameter with the interface among its bounds.
    Bound,
    /// The interface value itself.
    Dyn,
}

/// The head of a type, which interface dispatch works on.
pub(crate) fn key_of(ty: &Ty) -> Option<TypeKey> {
    Some(match ty {
        Ty::Int(t) => TypeKey::Int(*t),
        Ty::Float => TypeKey::Float,
        Ty::F32 => TypeKey::F32,
        Ty::Bool => TypeKey::Bool,
        Ty::Char => TypeKey::Char,
        Ty::Str => TypeKey::Str,
        Ty::Bytes => TypeKey::Bytes,
        Ty::Unit => TypeKey::Unit,
        Ty::Tuple(_) => TypeKey::Tuple,
        Ty::List(_) => TypeKey::List,
        Ty::Map(..) => TypeKey::Map,
        Ty::Set(_) => TypeKey::Set,
        Ty::Range(_) => TypeKey::Range,
        Ty::Ptr(_) => TypeKey::Ptr,
        Ty::Option(_) => TypeKey::Adt(OPTION_TYPE),
        Ty::Adt(id, _) => TypeKey::Adt(*id),
        _ => return None,
    })
}

/// What the implementation queries need to see of the checker.
pub(crate) struct Env<'a> {
    pub types: &'a [TypeDef],
    pub impls: &'a [ImplInfo],
    /// The explicit implementations, by implementing type head and interface.
    pub by_key: &'a HashMap<(TypeKey, TypeId), ImplId>,
    /// The implementations of `Add`, `Sub`, `Mul` and `Div`: several for one type, one for each
    /// right-hand type.
    pub op_impls: &'a crate::checker::OpImpls,
    /// The bounds of every type parameter.
    pub bounds: &'a HashMap<ParamId, Vec<BoundRef>>,
}

/// Binds the parameters of `pattern` (those in `params`) so that it equals `ty`. An unresolved
/// or erroneous part of `ty` matches anything.
pub(crate) fn match_ty(
    pattern: &Ty,
    ty: &Ty,
    params: &[ParamId],
    subst: &mut Vec<(ParamId, Ty)>,
) -> bool {
    let all = |ps: &[Ty], ts: &[Ty], subst: &mut Vec<(ParamId, Ty)>| {
        ps.len() == ts.len()
            && ps
                .iter()
                .zip(ts)
                .all(|(p, t)| match_ty(p, t, params, subst))
    };
    match (pattern, ty) {
        (Ty::Param(p, _), _) if params.contains(p) => match subst.iter().find(|(q, _)| q == p) {
            Some((_, bound)) => bound == ty || matches!(ty, Ty::Infer(_) | Ty::Error),
            None => {
                subst.push((*p, ty.clone()));
                true
            }
        },
        (_, Ty::Infer(_) | Ty::Error) => true,
        (Ty::Tuple(a), Ty::Tuple(b)) => all(a, b, subst),
        (Ty::Adt(i, a), Ty::Adt(j, b)) | (Ty::Dyn(i, a), Ty::Dyn(j, b)) => {
            i == j && all(a, b, subst)
        }
        (Ty::List(a), Ty::List(b)) | (Ty::Set(a), Ty::Set(b)) | (Ty::Option(a), Ty::Option(b)) => {
            match_ty(a, b, params, subst)
        }
        (Ty::Map(a, b), Ty::Map(c, d)) => {
            match_ty(a, c, params, subst) && match_ty(b, d, params, subst)
        }
        (Ty::Range(a), Ty::Range(b)) | (Ty::Ptr(a), Ty::Ptr(b)) => match_ty(a, b, params, subst),
        (Ty::Fn(a, r), Ty::Fn(b, s)) => all(a, b, subst) && match_ty(r, s, params, subst),
        _ => pattern == ty,
    }
}

/// Whether `ty` mentions one of the type parameters `params`.
fn mentions_param(ty: &Ty, params: &[ParamId]) -> bool {
    let any = |ts: &[Ty]| ts.iter().any(|t| mentions_param(t, params));
    match ty {
        Ty::Param(p, _) => params.contains(p),
        Ty::Tuple(ts) | Ty::Adt(_, ts) | Ty::Dyn(_, ts) => any(ts),
        Ty::List(t) | Ty::Set(t) | Ty::Option(t) | Ty::Range(t) | Ty::Ptr(t) => {
            mentions_param(t, params)
        }
        Ty::Map(a, b) => mentions_param(a, params) || mentions_param(b, params),
        Ty::Fn(ps, r) => any(ps) || mentions_param(r, params),
        _ => false,
    }
}

const MAX_TRAIT_DEPTH: usize = 64;

#[derive(Default)]
struct Visit {
    derive: Vec<(TypeId, TypeId, Vec<Ty>)>,
    user: Vec<(ImplId, Ty, Vec<Ty>)>,
}

impl Env<'_> {
    /// Whether `ty` implements the interface `iface[args]`. On failure, the innermost type
    /// that does not (the type itself, or a field, element or argument inside it).
    pub fn implements(&self, ty: &Ty, iface: TypeId, args: &[Ty]) -> Result<Source, Ty> {
        let mut visit = Visit::default();
        self.implements_in(ty, iface, args, &mut visit, 0)
    }

    fn implements_in(
        &self,
        ty: &Ty,
        iface: TypeId,
        args: &[Ty],
        visit: &mut Visit,
        depth: usize,
    ) -> Result<Source, Ty> {
        if depth >= MAX_TRAIT_DEPTH {
            return Err(ty.clone());
        }
        match ty {
            // An unresolved or erroneous type is not blamed; it was or will be reported.
            Ty::Infer(_) | Ty::Error | Ty::Never => return Ok(Source::Derived),
            Ty::Param(p, _) => return self.param_implements(ty, *p, iface, args),
            Ty::Dyn(id, dargs) if *id == iface && dargs == args => return Ok(Source::Dyn),
            _ => {}
        }
        // A lent buffer is memory somebody else owns: it has no `==` (what would compare, the
        // address or the samples?). It has no order, hash or `clone` either; those are refused
        // where they are asked for (the order of a built-in class, the nested-type rule for a
        // key, `check_clone`), not here.
        if matches!(ty, Ty::Adt(id, _) if crate::types::is_slice_type(*id)) && iface == EQ {
            return Err(ty.clone());
        }
        // Every type has `Show` and `Clone`: each concrete type derives them (§7.4).
        if iface == SHOW || iface == CLONE {
            return if self.user_impl_for(ty, iface).is_some() {
                self.user(ty, iface, args, visit, depth)
            } else if iface == CLONE
                && matches!(ty, Ty::Adt(id, _) if self.types.get(id.0 as usize).is_some_and(TypeDef::is_host_class))
            {
                // A host object is one thing in the host: there is no copy of it to make.
                Err(ty.clone())
            } else {
                Ok(Source::Derived)
            };
        }
        if is_operator(iface) {
            return self.operator_implements(ty, iface, args, visit, depth);
        }
        if self.user_impl_for(ty, iface).is_some() {
            return self.user(ty, iface, args, visit, depth);
        }
        match iface {
            EQ => self.derive_with(ty, iface, visit, depth, Self::eq_part),
            ORD => self.derive_with(ty, iface, visit, depth, Self::ord_part),
            HASH => self.derive_with(ty, iface, visit, depth, Self::hash_part),
            ITERABLE => self.iterable_builtin(ty, args),
            // `str` and `Error` convert to `Error` on their own (DESIGN §10.1).
            INTO_ERROR
                if matches!(ty, Ty::Str) || matches!(ty, Ty::Adt(id, _) if *id == ERROR_TYPE) =>
            {
                Ok(Source::Derived)
            }
            _ => Err(ty.clone()),
        }
    }

    fn param_implements(
        &self,
        ty: &Ty,
        p: ParamId,
        iface: TypeId,
        args: &[Ty],
    ) -> Result<Source, Ty> {
        if iface == SHOW || iface == CLONE {
            return Ok(Source::Derived);
        }
        let bounds = self.bounds.get(&p).map(Vec::as_slice).unwrap_or_default();
        let found = bounds.iter().any(|b| {
            (b.iface == iface && b.args == args)
                // Being ordered implies being comparable for equality.
                || (iface == EQ && b.iface == ORD)
        });
        if found {
            Ok(Source::Bound)
        } else {
            Err(ty.clone())
        }
    }

    /// Whether `ty` has its own `impl Eq` and no `impl Ord`: its order is then not derived, because
    /// an order made from the fields could disagree with the `==` the author wrote (DESIGN §7.4).
    pub fn user_eq_blocks_ord(&self, ty: &Ty) -> bool {
        matches!(ty, Ty::Adt(..))
            && self.user_impl_for(ty, EQ).is_some()
            && self.user_impl_for(ty, ORD).is_none()
    }

    /// The interface arguments that the explicit `impl` of `iface` for `ty` fixes: for
    /// `impl[T: Ord] Spans[T] for Iv[T]` and `Iv[int]`, `[int]`. `None` when `ty` has no such
    /// impl, or when the impl leaves one of its arguments open (a parameter that only a bound
    /// of the impl mentions). Operators and the derived interfaces are left out.
    pub fn impl_iface_args(&self, ty: &Ty, iface: TypeId) -> Option<Vec<Ty>> {
        if is_operator(iface) || iface == SHOW || iface == CLONE {
            return None;
        }
        let id = self.user_impl_for(ty, iface)?;
        let info = &self.impls[id.0 as usize];
        let params: Vec<ParamId> = info.generics.iter().map(|g| g.id).collect();
        let mut subst = Vec::new();
        if !match_ty(&info.target, ty, &params, &mut subst) {
            return None;
        }
        let args: Vec<Ty> = info.iface_args.iter().map(|a| a.subst(&subst)).collect();
        if args.iter().any(|a| mentions_param(a, &params)) {
            return None;
        }
        Some(args)
    }

    /// The explicit implementation of `iface` for the head of `ty`, if there is one.
    fn user_impl_for(&self, ty: &Ty, iface: TypeId) -> Option<ImplId> {
        self.by_key.get(&(key_of(ty)?, iface)).copied()
    }

    /// The built-in collections, ranges and iterators are `Iterable` of their items.
    fn iterable_builtin(&self, ty: &Ty, args: &[Ty]) -> Result<Source, Ty> {
        let item = match ty {
            Ty::List(t) | Ty::Set(t) => (**t).clone(),
            Ty::Map(k, v) => Ty::Tuple(vec![(**k).clone(), (**v).clone()]),
            Ty::Range(_) => Ty::INT,
            Ty::Bytes => Ty::Int(crate::types::IntTy::U8),
            Ty::Dyn(id, a) if *id == ITER && a.len() == 1 => a[0].clone(),
            _ => return Err(ty.clone()),
        };
        match args.first() {
            Some(a) if !matches!(a, Ty::Infer(_) | Ty::Error) && *a != item => Err(ty.clone()),
            _ => Ok(Source::Derived),
        }
    }

    /// Checks an explicit implementation against a particular instantiation: the target
    /// pattern must match, the interface arguments must agree and the bounds of the `impl`'s
    /// own parameters must hold.
    fn user(
        &self,
        ty: &Ty,
        iface: TypeId,
        args: &[Ty],
        visit: &mut Visit,
        depth: usize,
    ) -> Result<Source, Ty> {
        let Some(id) = self.user_impl_for(ty, iface) else {
            return Err(ty.clone());
        };
        self.user_with(id, ty, args, visit, depth)
    }

    /// Whether `ty` implements an operator interface: by one of the impls written for its head
    /// (the one whose arguments agree), or because it is a number (or, for `Add`, a string):
    /// those are derived, so `T: Add` accepts `int`, `float`, `f32`, `u64` and `str`. The
    /// narrow integer types are not: generic code reaches the operator through the runtime type
    /// of the values, which for them carries no width.
    fn operator_implements(
        &self,
        ty: &Ty,
        iface: TypeId,
        args: &[Ty],
        visit: &mut Visit,
        depth: usize,
    ) -> Result<Source, Ty> {
        // A narrow integer is refused before any impl is consulted (see `check_obligation`).
        if matches!(ty, Ty::Int(t) if !matches!(t, IntTy::I64 | IntTy::U64)) {
            return Err(ty.clone());
        }
        let ids: Vec<ImplId> = match key_of(ty) {
            Some(k) if is_binary_operator(iface) => self
                .op_impls
                .get(&(k, iface))
                .map(|l| l.iter().map(|(_, id)| *id).collect())
                .unwrap_or_default(),
            Some(k) => self.by_key.get(&(k, iface)).copied().into_iter().collect(),
            None => Vec::new(),
        };
        for id in ids {
            if let Ok(source) = self.user_with(id, ty, args, visit, depth) {
                return Ok(source);
            }
        }
        let same = |a: &Ty| matches!(a, Ty::Infer(_) | Ty::Error) || a == ty;
        let numeric = match ty {
            Ty::Int(IntTy::I64) | Ty::Float | Ty::F32 => true,
            Ty::Int(IntTy::U64) => iface != NEG,
            Ty::Str | Ty::Bytes => iface == ADD,
            _ => false,
        };
        if numeric && args.iter().all(same) {
            Ok(Source::Derived)
        } else {
            Err(ty.clone())
        }
    }

    /// The methods of the impls that run when `ty` is used through an interface with exactly
    /// one method (`single` says which): the impl that satisfies it, and the impls its own
    /// bounds of such interfaces pick (`impl[T: Add] Add for W[T]` runs `T`'s `add`),
    /// recursively. With one method, every method listed is reached by the call. `seen` holds
    /// the (impl, type) pairs already walked, which bounds the walk.
    pub fn single_method_impl_methods(
        &self,
        ty: &Ty,
        iface: TypeId,
        args: &[Ty],
        single: &dyn Fn(TypeId) -> bool,
        seen: &mut Vec<(ImplId, Ty)>,
        out: &mut Vec<crate::hir::FnId>,
    ) {
        if !single(iface) {
            return;
        }
        let Ok(Source::User(id)) = self.implements(ty, iface, args) else {
            return;
        };
        if seen.iter().any(|(i, t)| *i == id && t == ty) {
            return;
        }
        seen.push((id, ty.clone()));
        let info = &self.impls[id.0 as usize];
        out.extend(info.methods.iter().flatten().copied());
        let params: Vec<ParamId> = info.generics.iter().map(|g| g.id).collect();
        let mut subst = Vec::new();
        if !match_ty(&info.target, ty, &params, &mut subst) {
            return;
        }
        for g in &info.generics {
            let Some((_, arg)) = subst.iter().find(|(q, _)| *q == g.id) else {
                continue;
            };
            for b in &g.bounds {
                let bargs: Vec<Ty> = b.args.iter().map(|a| a.subst(&subst)).collect();
                self.single_method_impl_methods(arg, b.iface, &bargs, single, seen, out);
            }
        }
    }

    /// The narrow integer that makes `ty` fail `iface` (an operator interface), when that is
    /// the reason: `ty` is one, or an impl of `ty` that matches in everything else needs an
    /// operator bound of its own on one (`impl[T: Add] Add for W[T]` with `W[i32]`). `None`
    /// when the impl is simply missing.
    pub fn narrow_blocker(&self, ty: &Ty, iface: TypeId, args: &[Ty], depth: usize) -> Option<Ty> {
        if !crate::types::is_operator(iface) || depth > 64 {
            return None;
        }
        if matches!(ty, Ty::Int(t) if !matches!(t, IntTy::I64 | IntTy::U64)) {
            return Some(ty.clone());
        }
        let key = key_of(ty)?;
        let ids: Vec<ImplId> = if is_binary_operator(iface) {
            self.op_impls
                .get(&(key, iface))
                .map(|l| l.iter().map(|(_, id)| *id).collect())
                .unwrap_or_default()
        } else {
            self.by_key
                .get(&(key, iface))
                .copied()
                .into_iter()
                .collect()
        };
        for id in ids {
            let info = &self.impls[id.0 as usize];
            let params: Vec<ParamId> = info.generics.iter().map(|g| g.id).collect();
            let mut subst = Vec::new();
            if !match_ty(&info.target, ty, &params, &mut subst) {
                continue;
            }
            let wanted: Vec<Ty> = info.iface_args.iter().map(|a| a.subst(&subst)).collect();
            let agree = wanted.len() == args.len()
                && wanted
                    .iter()
                    .zip(args)
                    .all(|(w, a)| matches!(a, Ty::Infer(_) | Ty::Error) || w == a);
            if !agree {
                continue;
            }
            for g in &info.generics {
                let Some((_, arg)) = subst.iter().find(|(q, _)| *q == g.id) else {
                    continue;
                };
                for b in &g.bounds {
                    let bargs: Vec<Ty> = b.args.iter().map(|a| a.subst(&subst)).collect();
                    if let Some(n) = self.narrow_blocker(arg, b.iface, &bargs, depth + 1) {
                        return Some(n);
                    }
                }
            }
        }
        None
    }

    /// [`Env::user`] for one particular impl.
    ///
    /// `visiting` is the derivations under way. The bounds of the impl are checked with it, not
    /// with a fresh list: with `struct Bad { w: W[Bad] }` and `impl[T: Eq] Eq for W[T]`, whether
    /// `Bad` is `Eq` asks whether `W[Bad]` is, which asks whether `Bad` is. A fresh list would
    /// forget that `Bad` is already being derived and ask for ever.
    fn user_with(
        &self,
        id: ImplId,
        ty: &Ty,
        args: &[Ty],
        visit: &mut Visit,
        depth: usize,
    ) -> Result<Source, Ty> {
        if depth >= MAX_TRAIT_DEPTH {
            return Err(ty.clone());
        }
        let info = &self.impls[id.0 as usize];
        let params: Vec<ParamId> = info.generics.iter().map(|g| g.id).collect();
        let mut subst = Vec::new();
        if !match_ty(&info.target, ty, &params, &mut subst) {
            return Err(ty.clone());
        }
        let wanted: Vec<Ty> = info.iface_args.iter().map(|a| a.subst(&subst)).collect();
        let agree = wanted.len() == args.len()
            && wanted
                .iter()
                .zip(args)
                .all(|(w, a)| matches!(a, Ty::Infer(_) | Ty::Error) || w == a);
        if !agree {
            return Err(ty.clone());
        }
        if visit
            .user
            .iter()
            .any(|(i, t, a)| *i == id && t == ty && a.as_slice() == args)
        {
            return Ok(Source::User(id));
        }
        visit.user.push((id, ty.clone(), args.to_vec()));
        let mut res = Ok(Source::User(id));
        'bounds: for g in &info.generics {
            let Some((_, arg)) = subst.iter().find(|(q, _)| *q == g.id) else {
                continue;
            };
            for b in &g.bounds {
                let bargs: Vec<Ty> = b.args.iter().map(|a| a.subst(&subst)).collect();
                if let Err(blame) = self.implements_in(arg, b.iface, &bargs, visit, depth + 1) {
                    res = Err(blame);
                    break 'bounds;
                }
            }
        }
        visit.user.pop();
        res
    }

    /// Derives `iface` from the parts of `ty` (DESIGN §7.4). `part` decides the leaf cases and
    /// says which types have to be checked inside `ty`.
    fn derive_with(
        &self,
        ty: &Ty,
        iface: TypeId,
        visit: &mut Visit,
        depth: usize,
        part: fn(&Self, &Ty) -> Part,
    ) -> Result<Source, Ty> {
        if depth >= MAX_TRAIT_DEPTH {
            return Err(ty.clone());
        }
        let inner = match part(self, ty) {
            Part::Ok => return Ok(Source::Derived),
            Part::Fail => return Err(ty.clone()),
            Part::Inside(inner) => inner,
            Part::Fields(id, targs) => {
                if visit
                    .derive
                    .iter()
                    .any(|(i, d, a)| *i == iface && *d == id && *a == targs)
                {
                    return Ok(Source::Derived);
                }
                visit.derive.push((iface, id, targs.clone()));
                let result = self.field_types(id, &targs).into_iter().try_for_each(|f| {
                    self.implements_in(&f, iface, &[], visit, depth + 1)
                        .map(|_| ())
                });
                visit.derive.pop();
                result?;
                return Ok(Source::Derived);
            }
        };
        for t in &inner {
            self.implements_in(t, iface, &[], visit, depth + 1)?;
        }
        Ok(Source::Derived)
    }

    /// The types of every field of a struct or class, or payload of an enum, instantiated.
    pub fn field_types(&self, id: TypeId, args: &[Ty]) -> Vec<Ty> {
        let Some(def) = self.types.get(id.0 as usize) else {
            return Vec::new();
        };
        let map: Vec<(ParamId, Ty)> = def
            .params
            .iter()
            .copied()
            .zip(args.iter().cloned())
            .collect();
        let raw: Vec<&Ty> = match &def.kind {
            TypeDefKind::Enum { variants } => variants
                .iter()
                .flat_map(|v| v.fields.iter().map(|f| &f.ty))
                .collect(),
            TypeDefKind::Struct { fields } | TypeDefKind::Class { fields } => {
                fields.iter().map(|f| &f.ty).collect()
            }
            TypeDefKind::Interface { .. } | TypeDefKind::HostClass => Vec::new(),
        };
        raw.into_iter().map(|t| t.subst(&map)).collect()
    }

    fn is_class(&self, id: TypeId) -> bool {
        self.types.get(id.0 as usize).is_some_and(TypeDef::is_class)
    }

    /// `==` is derived for scalars, and structurally for the types made of them; a class is
    /// compared by identity (DESIGN §7.2).
    fn eq_part(&self, ty: &Ty) -> Part {
        match ty {
            Ty::Int(_)
            | Ty::Float
            | Ty::F32
            | Ty::Bool
            | Ty::Char
            | Ty::Str
            | Ty::Bytes
            | Ty::Unit
            | Ty::Ptr(_)
            | Ty::Range(_) => Part::Ok,
            Ty::Tuple(items) => Part::Inside(items.clone()),
            Ty::List(t) | Ty::Set(t) | Ty::Option(t) => Part::Inside(vec![(**t).clone()]),
            Ty::Map(k, v) => Part::Inside(vec![(**k).clone(), (**v).clone()]),
            Ty::Adt(id, _) if self.is_class(*id) => Part::Ok,
            Ty::Adt(id, args) => Part::Fields(*id, args.clone()),
            _ => Part::Fail,
        }
    }

    /// `<` is derived for scalars and tuples of ordered parts; for a struct, field by field
    /// in declaration order; for an enum, by variant in declaration order and then by payload.
    /// Every field or payload has to be ordered. A class and the prelude's own enums
    /// (`Result`, `Error`) are not ordered, and neither is a type with its own `impl Eq`
    /// (and none for `Ord`): the author decided what equal means, so the order is theirs too.
    fn ord_part(&self, ty: &Ty) -> Part {
        if self.user_eq_blocks_ord(ty) {
            return Part::Fail;
        }
        match ty {
            Ty::Int(_) | Ty::Float | Ty::F32 | Ty::Bool | Ty::Char | Ty::Str | Ty::Bytes => {
                Part::Ok
            }
            Ty::Tuple(items) => Part::Inside(items.clone()),
            Ty::Adt(id, args) => match self.types.get(id.0 as usize).map(|d| &d.kind) {
                Some(TypeDefKind::Enum { variants })
                    if variants.iter().all(|v| v.fields.is_empty()) =>
                {
                    Part::Ok
                }
                Some(TypeDefKind::Enum { .. } | TypeDefKind::Struct { .. })
                    if id.0 >= crate::types::FIRST_USER_TYPE =>
                {
                    Part::Fields(*id, args.clone())
                }
                _ => Part::Fail,
            },
            _ => Part::Fail,
        }
    }

    /// Hashing is derived structurally. A `float` or `f32` is not hashable (`nan != nan`), nor is a
    /// mutable collection; a class hashes by identity (DESIGN §5.3).
    fn hash_part(&self, ty: &Ty) -> Part {
        match ty {
            Ty::Int(_) | Ty::Bool | Ty::Char | Ty::Str | Ty::Bytes | Ty::Unit | Ty::Ptr(_) => {
                Part::Ok
            }
            Ty::Tuple(items) => Part::Inside(items.clone()),
            Ty::Option(t) => Part::Inside(vec![(**t).clone()]),
            Ty::Adt(id, _) if self.is_class(*id) => Part::Ok,
            Ty::Adt(id, args) => Part::Fields(*id, args.clone()),
            _ => Part::Fail,
        }
    }
}

/// What deriving needs to look at next.
enum Part {
    Ok,
    Fail,
    /// The element types of a tuple, list or map.
    Inside(Vec<Ty>),
    /// The fields of a struct or the payloads of an enum, instantiated with these arguments.
    Fields(TypeId, Vec<Ty>),
}
