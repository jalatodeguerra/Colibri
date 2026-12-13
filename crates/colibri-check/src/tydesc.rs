//! Type descriptors: how generic code learns its type arguments at run time.
//!
//! Generics are erased: one body serves every instantiation. A host function marked `@typed`
//! (`json.decode[T]`) reads its type arguments, so a generic function that calls one with its own
//! type parameter has to be told the type. This pass, which runs on the checked program,
//! does that by dictionary passing:
//!
//! - A *descriptor* is a `str` holding a compact text form of a concrete type ([`pieces`],
//!   [`decode`]). Being text, it crosses threads, tasks and coroutines like any other value.
//! - A function *needs* a type parameter when a `@typed` host call in it names the parameter, when
//!   it passes the parameter on to a function that needs it (through a call or a function value),
//!   or when a closure inside it needs it. The set is a fixpoint over the call graph.
//! - A needy function gets one hidden `str` parameter (`$T`) per needed parameter, after its
//!   declared ones. A closure gets hidden captures instead. Every call of a needy function appends
//!   the descriptors of its type arguments, built from literals and the caller's own hidden
//!   locals, so a descriptor of `List[T]` inside `read[T]` is `"L" + $T`.
//! - A needy function used as a value becomes a closure that carries the descriptors.
//! - A `@typed` host call with a type parameter in its type arguments gets one descriptor
//!   argument per type argument; the VM decodes them into the call's real type arguments.
//!
//! A function that needs nothing is not touched, so generic code that never reads a type
//! compiles exactly as it did.

use std::collections::BTreeSet;
use std::rc::Rc;

use colibri_syntax::{Diagnostic, Span};

use crate::hir::{
    Anchor, Arg, Arm, Block, Body, Call, Callee, Capture, CaptureMode, ClosureExpr, Expr, ExprKind,
    FnDef, FnId, ForBinding, ForSource, GlobalId, Lit, LocalId, LocalInfo, Pat, PatKind, Place,
    Program, Stmt, StmtKind, Storage,
};
use crate::types::{FnSig, IntTy, ParamId, Ty, TypeId};

/// The prefix of the name of a hidden local that holds a descriptor.
pub const HIDDEN_PREFIX: &str = "$";

// ---- the text form of a type ----

/// A piece of a descriptor: text that is known, or the descriptor of a type parameter.
#[derive(Clone, Debug, PartialEq)]
pub enum Piece {
    Lit(String),
    Param(ParamId),
}

/// The descriptor of `ty` as pieces; a type without parameters is one literal.
pub fn pieces(ty: &Ty) -> Vec<Piece> {
    let mut out = Vec::new();
    encode(ty, &mut out);
    out
}

fn lit(out: &mut Vec<Piece>, text: &str) {
    if let Some(Piece::Lit(last)) = out.last_mut() {
        last.push_str(text);
    } else {
        out.push(Piece::Lit(text.to_string()));
    }
}

fn encode(ty: &Ty, out: &mut Vec<Piece>) {
    match ty {
        Ty::Int(t) => lit(out, &format!("I{};", t.name())),
        Ty::Float => lit(out, "F"),
        Ty::F32 => lit(out, "G"),
        Ty::Bool => lit(out, "B"),
        Ty::Char => lit(out, "C"),
        Ty::Str => lit(out, "S"),
        Ty::Bytes => lit(out, "Y"),
        Ty::Unit => lit(out, "U"),
        Ty::Never => lit(out, "N"),
        Ty::Tuple(items) => {
            lit(out, &format!("T{};", items.len()));
            items.iter().for_each(|t| encode(t, out));
        }
        Ty::Adt(id, args) => {
            lit(out, &format!("A{};{};", id.0, args.len()));
            args.iter().for_each(|t| encode(t, out));
        }
        Ty::Dyn(id, args) => {
            lit(out, &format!("D{};{};", id.0, args.len()));
            args.iter().for_each(|t| encode(t, out));
        }
        Ty::List(t) => {
            lit(out, "L");
            encode(t, out);
        }
        Ty::Set(t) => {
            lit(out, "E");
            encode(t, out);
        }
        Ty::Option(t) => {
            lit(out, "O");
            encode(t, out);
        }
        Ty::Ptr(t) => {
            lit(out, "P");
            encode(t, out);
        }
        Ty::Range(t) => {
            lit(out, "R");
            encode(t, out);
        }
        Ty::Map(k, v) => {
            lit(out, "M");
            encode(k, out);
            encode(v, out);
        }
        Ty::Fn(params, ret) => {
            lit(out, &format!("X{};", params.len()));
            params.iter().for_each(|t| encode(t, out));
            encode(ret, out);
        }
        Ty::Param(id, _) => out.push(Piece::Param(*id)),
        Ty::Infer(_) | Ty::Error => lit(out, "?"),
    }
}

/// The type a descriptor stands for; `None` for text that is not one.
pub fn decode(text: &str) -> Option<Ty> {
    let mut p = Reader {
        s: text.as_bytes(),
        i: 0,
        depth: 0,
    };
    let ty = p.ty()?;
    (p.i == text.len()).then_some(ty)
}

struct Reader<'a> {
    s: &'a [u8],
    i: usize,
    depth: usize,
}

impl Reader<'_> {
    fn byte(&mut self) -> Option<u8> {
        let b = *self.s.get(self.i)?;
        self.i += 1;
        Some(b)
    }

    /// Up to the next `;`.
    fn word(&mut self) -> Option<&str> {
        let start = self.i;
        while *self.s.get(self.i)? != b';' {
            self.i += 1;
        }
        let w = std::str::from_utf8(&self.s[start..self.i]).ok();
        self.i += 1;
        w
    }

    fn count(&mut self) -> Option<usize> {
        self.word()?.parse().ok()
    }

    fn list(&mut self, n: usize) -> Option<Vec<Ty>> {
        // Every element takes at least one byte, so a count beyond what is left is damage.
        if n > self.s.len() - self.i {
            return None;
        }
        (0..n).map(|_| self.ty()).collect()
    }

    fn boxed(&mut self) -> Option<Box<Ty>> {
        self.ty().map(Box::new)
    }

    fn ty(&mut self) -> Option<Ty> {
        self.depth += 1;
        if self.depth > 256 {
            return None;
        }
        let ty = self.ty_inner();
        self.depth -= 1;
        ty
    }

    fn ty_inner(&mut self) -> Option<Ty> {
        Some(match self.byte()? {
            b'I' => Ty::Int(IntTy::from_name(self.word()?)?),
            b'F' => Ty::Float,
            b'G' => Ty::F32,
            b'B' => Ty::Bool,
            b'C' => Ty::Char,
            b'S' => Ty::Str,
            b'Y' => Ty::Bytes,
            b'U' => Ty::Unit,
            b'N' => Ty::Never,
            b'T' => {
                let n = self.count()?;
                Ty::Tuple(self.list(n)?)
            }
            b'A' => {
                let id = self.count()?;
                let n = self.count()?;
                Ty::Adt(TypeId(u32::try_from(id).ok()?), self.list(n)?)
            }
            b'D' => {
                let id = self.count()?;
                let n = self.count()?;
                Ty::Dyn(TypeId(u32::try_from(id).ok()?), self.list(n)?)
            }
            b'L' => Ty::List(self.boxed()?),
            b'E' => Ty::Set(self.boxed()?),
            b'O' => Ty::Option(self.boxed()?),
            b'P' => Ty::Ptr(self.boxed()?),
            b'R' => Ty::Range(self.boxed()?),
            b'M' => Ty::Map(self.boxed()?, self.boxed()?),
            b'X' => {
                let n = self.count()?;
                let params = self.list(n)?;
                Ty::Fn(params, self.boxed()?)
            }
            b'?' => Ty::Error,
            _ => return None,
        })
    }
}

/// Adds the type parameters that occur in `ty` to `out`.
fn params_of(ty: &Ty, out: &mut BTreeSet<ParamId>) {
    match ty {
        Ty::Param(id, _) => {
            out.insert(*id);
        }
        Ty::Tuple(items) => items.iter().for_each(|t| params_of(t, out)),
        Ty::Adt(_, args) | Ty::Dyn(_, args) => args.iter().for_each(|t| params_of(t, out)),
        Ty::List(t) | Ty::Set(t) | Ty::Option(t) | Ty::Range(t) | Ty::Ptr(t) => params_of(t, out),
        Ty::Map(k, v) => {
            params_of(k, out);
            params_of(v, out);
        }
        Ty::Fn(params, ret) => {
            params.iter().for_each(|t| params_of(t, out));
            params_of(ret, out);
        }
        _ => {}
    }
}

/// What stands in the type arguments of a host call whose real types arrive as descriptor
/// arguments, one for each type argument, after the declared ones.
pub fn descriptor_marker() -> Ty {
    Ty::Infer(crate::types::TyVar(u32::MAX))
}

/// Whether `ty` is [`descriptor_marker`].
pub fn is_descriptor_marker(ty: &Ty) -> bool {
    matches!(ty, Ty::Infer(crate::types::TyVar(u32::MAX)))
}

/// Whether `ty` names a type parameter.
pub fn mentions_param(ty: &Ty) -> bool {
    let mut set = BTreeSet::new();
    params_of(ty, &mut set);
    !set.is_empty()
}

// ---- walking a body ----

/// What the pass does at the nodes of a body.
trait Visitor {
    /// Every local id a node names (the bindings, the places, the captures taken from this body).
    fn local(&mut self, _l: &mut LocalId) {}
    /// Every expression, after its operands.
    fn expr(&mut self, _e: &mut Expr) {}
    /// The script's line that runs the initialiser of a global: a body of its own.
    fn init_global(&mut self, _g: GlobalId, _b: &mut Rc<Body>) {}
}

fn walk_block<V: Visitor>(b: &mut Block, v: &mut V) {
    b.locals.iter_mut().for_each(|l| v.local(l));
    for s in &mut b.stmts {
        walk_stmt(s, v);
    }
    if let Some(t) = &mut b.tail {
        walk_expr(t, v);
    }
}

fn walk_stmt<V: Visitor>(s: &mut Stmt, v: &mut V) {
    match &mut s.kind {
        StmtKind::Let { local, init } => {
            v.local(local);
            walk_expr(init, v);
        }
        StmtKind::Expr(e) => walk_expr(e, v),
        StmtKind::Assign { place, rhs, .. } => {
            walk_place(place, v);
            walk_expr(rhs, v);
        }
        StmtKind::LetPat { pat, init } => {
            walk_pat(pat, v);
            walk_expr(init, v);
        }
        StmtKind::Return(e) => {
            if let Some(e) = e {
                walk_expr(e, v);
            }
        }
        StmtKind::Break(_) | StmtKind::Continue(_) => {}
        StmtKind::InitGlobal { global, init } => v.init_global(*global, init),
        StmtKind::Defer(inner) => walk_stmt(Rc::make_mut(inner), v),
    }
}

fn walk_place<V: Visitor>(p: &mut Place, v: &mut V) {
    match &mut p.anchor {
        Anchor::Local(l) => v.local(l),
        Anchor::Global(_) => {}
        Anchor::ClassField(e, _) => walk_expr(e, v),
        Anchor::ListElem(a, b, _) | Anchor::MapEntry(a, b, _) | Anchor::BufElem(a, b) => {
            walk_expr(a, v);
            walk_expr(b, v);
        }
    }
}

fn walk_pat<V: Visitor>(p: &mut Pat, v: &mut V) {
    match &mut p.kind {
        PatKind::Bind(l, sub) => {
            v.local(l);
            if let Some(sub) = sub {
                walk_pat(sub, v);
            }
        }
        PatKind::Variant { args: items, .. }
        | PatKind::Struct { fields: items, .. }
        | PatKind::Tuple(items)
        | PatKind::Or(items) => items.iter_mut().for_each(|p| walk_pat(p, v)),
        PatKind::Wild | PatKind::Lit(_) | PatKind::Range { .. } | PatKind::Const(_) => {}
    }
}

fn walk_call<V: Visitor>(c: &mut Call, v: &mut V) {
    for a in &mut c.args {
        match a {
            Arg::Value(e) => walk_expr(e, v),
            Arg::Place(p) => walk_place(p, v),
        }
    }
}

fn walk_expr<V: Visitor>(e: &mut Expr, v: &mut V) {
    match &mut e.kind {
        ExprKind::Lit(_) | ExprKind::FnRef { .. } | ExprKind::Error => {}
        ExprKind::Read(p) => walk_place(p, v),
        ExprKind::Unary(_, x)
        | ExprKind::Go(x)
        | ExprKind::ToWeak(x)
        | ExprKind::FromWeak(x)
        | ExprKind::Project(x, _)
        | ExprKind::Coerce(x, _) => walk_expr(x, v),
        ExprKind::Binary(_, a, b)
        | ExprKind::And(a, b)
        | ExprKind::Or(a, b)
        | ExprKind::GoIn(a, b) => {
            walk_expr(a, v);
            walk_expr(b, v);
        }
        ExprKind::Range { start, end, .. } => {
            walk_expr(start, v);
            walk_expr(end, v);
        }
        ExprKind::Call(c) => walk_call(c, v),
        ExprKind::StrConcat(items)
        | ExprKind::Tuple(items)
        | ExprKind::ListLit(items)
        | ExprKind::Struct { fields: items, .. }
        | ExprKind::Object { fields: items, .. }
        | ExprKind::Variant { args: items, .. } => items.iter_mut().for_each(|x| walk_expr(x, v)),
        ExprKind::MapLit(pairs) => {
            for (k, x) in pairs {
                walk_expr(k, v);
                walk_expr(x, v);
            }
        }
        ExprKind::If { cond, then, else_ } => {
            walk_expr(cond, v);
            walk_block(then, v);
            if let Some(b) = else_ {
                walk_block(b, v);
            }
        }
        ExprKind::Block(b) => walk_block(b, v),
        ExprKind::Loop { body, .. } => walk_block(body, v),
        ExprKind::For(f) => {
            match &mut f.source {
                ForSource::Range { start, end, .. } => {
                    walk_expr(start, v);
                    walk_expr(end, v);
                }
                ForSource::List { list: x, .. }
                | ForSource::Map(x)
                | ForSource::Set(x)
                | ForSource::Iter(x) => walk_expr(x, v),
            }
            match &mut f.binding {
                ForBinding::None => {}
                ForBinding::Local(l) => v.local(l),
                ForBinding::Pat(p) => walk_pat(p, v),
            }
            walk_block(&mut f.body, v);
        }
        ExprKind::Match { scrutinee, arms } => {
            walk_expr(scrutinee, v);
            for Arm { pat, guard, body } in arms {
                walk_pat(pat, v);
                if let Some(g) = guard {
                    walk_expr(g, v);
                }
                walk_block(body, v);
            }
        }
        ExprKind::Closure(c) => c
            .captures
            .iter_mut()
            .for_each(|cap| v.local(&mut cap.outer)),
    }
    v.expr(e);
}

fn walk_body<V: Visitor>(b: &mut Body, v: &mut V) {
    walk_block(&mut b.block, v);
}

// ---- the analysis ----

/// What one body does that matters here.
#[derive(Default)]
struct Facts {
    /// `@typed` host calls whose type arguments mention a parameter: the parameters and where.
    direct: Vec<(BTreeSet<ParamId>, Span)>,
    /// Calls and function values of functions: callee, type arguments, where.
    calls: Vec<(usize, Vec<Ty>, Span)>,
    /// The closures created in the body.
    children: Vec<usize>,
}

struct Collect<'a> {
    typed: &'a [bool],
    facts: Facts,
}

impl Visitor for Collect<'_> {
    fn expr(&mut self, e: &mut Expr) {
        match &e.kind {
            ExprKind::Call(c) => match &c.callee {
                Callee::Fn(g) => self
                    .facts
                    .calls
                    .push((g.0 as usize, c.type_args.clone(), e.span)),
                Callee::Host(h)
                    if self.typed.get(h.0 as usize).copied().unwrap_or(false)
                        && c.type_args.iter().any(mentions_param) =>
                {
                    let mut set = BTreeSet::new();
                    c.type_args.iter().for_each(|t| params_of(t, &mut set));
                    self.facts.direct.push((set, e.span));
                }
                _ => {}
            },
            ExprKind::FnRef { f, type_args } => {
                self.facts
                    .calls
                    .push((f.0 as usize, type_args.clone(), e.span));
            }
            ExprKind::Closure(c) => self.facts.children.push(c.f.0 as usize),
            _ => {}
        }
    }
}

/// What the rewrite knows about every function.
struct Plan {
    /// The type parameters of each function, in the order of its calls' type arguments.
    generics: Vec<Vec<ParamId>>,
    /// The parameters each function gets descriptors for, in the order of its hidden locals.
    hidden: Vec<Vec<ParamId>>,
    /// The local of a function's first hidden local.
    base: Vec<u32>,
    /// Whether the first parameter of each function is `mut`: its final value is the caller's to
    /// take back (`Mutex.with`), so a function value made from the function has to pass it on.
    first_mut: Vec<bool>,
    typed: Vec<bool>,
}

impl Plan {
    fn hidden_local(&self, f: usize, p: ParamId) -> Option<LocalId> {
        let at = self.hidden.get(f)?.iter().position(|q| *q == p)?;
        Some(LocalId(self.base[f] + at as u32))
    }
}

/// Shifts the locals after the parameters to make room for the hidden ones.
struct Renumber {
    from: u32,
    by: u32,
}

impl Visitor for Renumber {
    fn local(&mut self, l: &mut LocalId) {
        if l.0 >= self.from {
            l.0 += self.by;
        }
    }
}

struct Rewrite<'a> {
    plan: &'a Plan,
    cur: Option<usize>,
    /// The function the body belongs to, as a closure in it is named.
    owner: String,
    /// The id the next local added to the body gets.
    next_local: u32,
    added: Vec<LocalInfo>,
    new_fns: &'a mut Vec<FnDef>,
    fn_base: u32,
    diags: &'a mut Vec<Diagnostic>,
}

fn local_read(id: LocalId, ty: Ty, name: &str, span: Span) -> Expr {
    Expr {
        kind: ExprKind::Read(Box::new(Place {
            anchor: Anchor::Local(id),
            path: Vec::new(),
            ty: ty.clone(),
            display: name.to_string(),
        })),
        ty,
        span,
    }
}

impl Rewrite<'_> {
    /// The descriptor of `ty` as an expression, built from literals and the hidden locals.
    fn descriptor(&mut self, ty: &Ty, span: Span) -> Expr {
        let mut parts = Vec::new();
        for piece in pieces(ty) {
            parts.push(match piece {
                Piece::Lit(text) => Expr {
                    kind: ExprKind::Lit(Lit::Str(Rc::from(text.as_str()))),
                    ty: Ty::Str,
                    span,
                },
                Piece::Param(p) => match self.cur.and_then(|f| self.plan.hidden_local(f, p)) {
                    Some(id) => local_read(id, Ty::Str, "$type", span),
                    None => {
                        self.diags.push(Diagnostic::error(
                            "internal error: a type parameter has no descriptor here",
                            span,
                        ));
                        Expr {
                            kind: ExprKind::Lit(Lit::Str(Rc::from("?"))),
                            ty: Ty::Str,
                            span,
                        }
                    }
                },
            });
        }
        if parts.len() == 1 {
            return parts.remove(0);
        }
        Expr {
            kind: ExprKind::StrConcat(parts),
            ty: Ty::Str,
            span,
        }
    }

    /// The descriptors a call of `g` appends, one for each parameter it needs.
    fn args_for(&mut self, g: usize, type_args: &[Ty], span: Span) -> Vec<Expr> {
        let plan = self.plan;
        let mut out = Vec::new();
        for p in &plan.hidden[g] {
            let at = plan.generics[g].iter().position(|q| q == p);
            match at.and_then(|at| type_args.get(at)) {
                Some(t) => out.push(self.descriptor(t, span)),
                None => {
                    self.diags.push(Diagnostic::error(
                        "internal error: a call has no type argument for a type it needs",
                        span,
                    ));
                    return Vec::new();
                }
            }
        }
        out
    }

    /// `f` (a function that needs descriptors) as a value: a closure that calls it with them.
    fn function_value(
        &mut self,
        g: usize,
        type_args: &[Ty],
        fn_ty: &Ty,
        span: Span,
    ) -> Option<Expr> {
        let Ty::Fn(param_tys, ret) = fn_ty else {
            self.diags.push(Diagnostic::error(
                "internal error: a function value that is not of a function type",
                span,
            ));
            return None;
        };
        let descs = self.args_for(g, type_args, span);
        let n = param_tys.len() as u32;
        let k = descs.len() as u32;
        let info = |name: String, ty: Ty| LocalInfo {
            name,
            ty,
            mutable: false,
            storage: Storage::Slot,
            span,
        };
        let mut locals: Vec<LocalInfo> = param_tys
            .iter()
            .enumerate()
            .map(|(i, t)| info(format!("a{i}"), t.clone()))
            .collect();
        for j in 0..k {
            locals.push(info(format!("{HIDDEN_PREFIX}{j}"), Ty::Str));
        }
        let mut args: Vec<Arg> = param_tys
            .iter()
            .enumerate()
            .map(|(i, t)| {
                Arg::Value(local_read(
                    LocalId(i as u32),
                    t.clone(),
                    &format!("a{i}"),
                    span,
                ))
            })
            .collect();
        if n > 0 && self.plan.first_mut[g] {
            // The function may reassign its first `mut` parameter and the caller of the closure
            // takes the final value from the closure's own: write it back through.
            locals[0].mutable = true;
            args[0] = Arg::Place(Place {
                anchor: Anchor::Local(LocalId(0)),
                path: Vec::new(),
                ty: param_tys[0].clone(),
                display: "a0".to_string(),
            });
        }
        for j in 0..k {
            args.push(Arg::Value(local_read(
                LocalId(n + j),
                Ty::Str,
                "$type",
                span,
            )));
        }
        let call = Expr {
            kind: ExprKind::Call(Box::new(Call {
                callee: Callee::Fn(FnId(g as u32)),
                type_args: type_args.to_vec(),
                args,
            })),
            ty: (**ret).clone(),
            span,
        };
        // A closure of the function it is made in, like any other, so that the tools that pair
        // closures across edits (the REPL) and the stack traces treat it as one.
        let name = format!("<closure in {}>", self.owner);
        let body = Body {
            name: name.clone(),
            span,
            param_count: n,
            locals,
            block: Block {
                locals: (0..n).map(LocalId).collect(),
                stmts: Vec::new(),
                tail: Some(Box::new(call)),
                ty: (**ret).clone(),
                span,
            },
            ret: (**ret).clone(),
            mutates_self: false,
            captures: (n..n + k).map(LocalId).collect(),
        };
        let id = FnId(self.fn_base + self.new_fns.len() as u32);
        self.new_fns.push(FnDef {
            name,
            sig: FnSig {
                params: param_tys.clone(),
                ret: (**ret).clone(),
            },
            span,
            body: Rc::new(body),
            type_params: 0,
            host: None,
            realtime: false,
        });
        // The descriptors are computed where the value is made, into locals of a block around the
        // closure, which copies them.
        let mut block_locals = Vec::new();
        let mut stmts = Vec::new();
        let mut captures = Vec::new();
        for (j, d) in descs.into_iter().enumerate() {
            let local = LocalId(self.next_local);
            self.next_local += 1;
            self.added
                .push(info(format!("{HIDDEN_PREFIX}{j}"), Ty::Str));
            block_locals.push(local);
            captures.push(Capture {
                outer: local,
                inner: LocalId(n + j as u32),
                mode: CaptureMode::ByValue,
            });
            stmts.push(Stmt {
                span,
                kind: StmtKind::Let { local, init: d },
            });
        }
        let closure = Expr {
            kind: ExprKind::Closure(Box::new(ClosureExpr { f: id, captures })),
            ty: fn_ty.clone(),
            span,
        };
        Some(Expr {
            kind: ExprKind::Block(Box::new(Block {
                locals: block_locals,
                stmts,
                tail: Some(Box::new(closure)),
                ty: fn_ty.clone(),
                span,
            })),
            ty: fn_ty.clone(),
            span,
        })
    }
}

impl Visitor for Rewrite<'_> {
    fn expr(&mut self, e: &mut Expr) {
        let span = e.span;
        match &mut e.kind {
            ExprKind::Call(c) => match c.callee.clone() {
                Callee::Fn(g) if !self.plan.hidden[g.0 as usize].is_empty() => {
                    let extra = self.args_for(g.0 as usize, &c.type_args, span);
                    c.args.extend(extra.into_iter().map(Arg::Value));
                }
                Callee::Host(h)
                    if self.plan.typed.get(h.0 as usize).copied().unwrap_or(false)
                        && c.type_args.iter().any(mentions_param) =>
                {
                    let tys = std::mem::take(&mut c.type_args);
                    for t in &tys {
                        let d = self.descriptor(t, span);
                        c.args.push(Arg::Value(d));
                    }
                    c.type_args = tys.iter().map(|_| descriptor_marker()).collect();
                }
                _ => {}
            },
            ExprKind::FnRef { f, type_args } if !self.plan.hidden[f.0 as usize].is_empty() => {
                let (g, targs) = (f.0 as usize, type_args.clone());
                let fn_ty = e.ty.clone();
                if let Some(value) = self.function_value(g, &targs, &fn_ty, span) {
                    *e = value;
                }
            }
            ExprKind::Closure(c) => {
                let child = c.f.0 as usize;
                let wanted: Vec<ParamId> = self.plan.hidden.get(child).cloned().unwrap_or_default();
                for p in wanted {
                    let outer = self.cur.and_then(|f| self.plan.hidden_local(f, p));
                    let inner = self.plan.hidden_local(child, p);
                    match (outer, inner) {
                        (Some(outer), Some(inner)) => c.captures.push(Capture {
                            outer,
                            inner,
                            mode: CaptureMode::ByValue,
                        }),
                        _ => self.diags.push(Diagnostic::error(
                            "internal error: a closure needs a type its function does not have",
                            span,
                        )),
                    }
                }
            }
            _ => {}
        }
    }
}

/// Runs the pass. `generics[f]` are the type parameters of function `f`, in the order of the type
/// arguments of its calls. The program grows by the functions made for function values.
pub fn run(program: &mut Program, generics: Vec<Vec<ParamId>>) -> Vec<Diagnostic> {
    let mut diags = Vec::new();
    let nfns = program.fns.len();
    let typed: Vec<bool> = program.host_fns.iter().map(|h| h.typed).collect();

    // What every body does.
    let mut facts: Vec<Facts> = Vec::with_capacity(nfns);
    for f in &mut program.fns {
        if f.host.is_some() {
            facts.push(Facts::default());
            continue;
        }
        let mut c = Collect {
            typed: &typed,
            facts: Facts::default(),
        };
        walk_body(Rc::make_mut(&mut f.body), &mut c);
        facts.push(c.facts);
    }

    // Which parameters each function needs, to a fixpoint.
    let mut need: Vec<BTreeSet<ParamId>> = facts
        .iter()
        .map(|f| {
            f.direct
                .iter()
                .flat_map(|(set, _)| set.iter().copied())
                .collect()
        })
        .collect();
    loop {
        let mut changed = false;
        for i in 0..nfns {
            let mut add = BTreeSet::new();
            for (g, targs, _) in &facts[i].calls {
                let Some(gen_g) = generics.get(*g) else {
                    continue;
                };
                for (at, p) in gen_g.iter().enumerate() {
                    if need[*g].contains(p)
                        && let Some(t) = targs.get(at)
                    {
                        params_of(t, &mut add);
                    }
                }
            }
            for c in &facts[i].children {
                add.extend(need[*c].iter().copied());
            }
            if !add.is_subset(&need[i]) {
                need[i].extend(add);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    if need.iter().all(BTreeSet::is_empty) {
        return diags;
    }

    // A method that an interface dispatches to is called with the arguments of the interface's
    // method: it has nowhere to receive a descriptor.
    let dispatched: BTreeSet<usize> = program
        .impls
        .iter()
        .flat_map(|i| i.methods.iter().flatten().map(|f| f.0 as usize))
        .collect();
    for &f in &dispatched {
        if need[f].is_empty() {
            continue;
        }
        let span = facts[f]
            .direct
            .first()
            .map(|(_, s)| *s)
            .or_else(|| {
                facts[f]
                    .calls
                    .iter()
                    .find(|(g, targs, _)| {
                        generics.get(*g).is_some_and(|gen_g| {
                            gen_g.iter().enumerate().any(|(at, p)| {
                                need[*g].contains(p) && targs.get(at).is_some_and(mentions_param)
                            })
                        })
                    })
                    .map(|(_, _, s)| *s)
            })
            .unwrap_or(program.fns[f].span);
        diags.push(
            Diagnostic::error(
                "this code needs to know a type at run time, but it is a method that an interface calls, and the interface cannot pass the type",
                span,
            )
            .with_hint("generic code learns its type arguments from the code that calls it, but a method that an interface calls (`impl I for T`, or through a value of the interface) has no such caller; implement the interface for a concrete type (`impl I for Holder[Config]`), or keep a decoder in the value (`decode: fn(str) -> Result[T]`)"),
        );
    }
    if !diags.is_empty() {
        return diags;
    }

    // The closures: every function that is the body of a closure expression.
    let mut closure = vec![false; nfns];
    for f in &facts {
        for c in &f.children {
            closure[*c] = true;
        }
    }

    // The hidden locals of each function.
    let mut hidden: Vec<Vec<ParamId>> = vec![Vec::new(); nfns];
    let mut base = vec![0u32; nfns];
    for i in 0..nfns {
        if need[i].is_empty() {
            continue;
        }
        if closure[i] {
            hidden[i] = need[i].iter().copied().collect();
            base[i] = program.fns[i].body.locals.len() as u32;
        } else {
            let own = generics.get(i).map(Vec::as_slice).unwrap_or(&[]);
            hidden[i] = own
                .iter()
                .copied()
                .filter(|p| need[i].contains(p))
                .collect();
            if hidden[i].len() != need[i].len() {
                diags.push(Diagnostic::error(
                    "internal error: a function needs a type that is not its own",
                    program.fns[i].span,
                ));
            }
            base[i] = program.fns[i].body.param_count;
        }
    }
    if !diags.is_empty() {
        return diags;
    }
    let plan = Plan {
        generics,
        hidden,
        base,
        first_mut: program
            .fns
            .iter()
            .map(|f| f.body.param_count > 0 && f.body.locals.first().is_some_and(|l| l.mutable))
            .collect(),
        typed,
    };

    let mut new_fns: Vec<FnDef> = Vec::new();
    let fn_base = nfns as u32;
    for i in 0..nfns {
        if program.fns[i].host.is_some() {
            continue;
        }
        let body = Rc::make_mut(&mut program.fns[i].body);
        rewrite_body(
            body,
            Some(i),
            &plan,
            closure[i],
            &mut new_fns,
            fn_base,
            &mut diags,
        );
    }
    for g in &mut program.globals {
        let body = Rc::make_mut(&mut g.init);
        rewrite_body(body, None, &plan, false, &mut new_fns, fn_base, &mut diags);
    }
    {
        let script = Rc::make_mut(&mut program.script);
        rewrite_body(
            script,
            None,
            &plan,
            false,
            &mut new_fns,
            fn_base,
            &mut diags,
        );
        // The script's own `let` runs the initialiser the global holds.
        let globals = &program.globals;
        let mut share = ShareInits { globals };
        walk_body(script, &mut share);
    }
    program.fns.extend(new_fns);
    diags
}

/// Points the script's `InitGlobal` at the (rewritten) body of the global again.
struct ShareInits<'a> {
    globals: &'a [crate::hir::GlobalDef],
}

impl Visitor for ShareInits<'_> {
    fn init_global(&mut self, g: GlobalId, init: &mut Rc<Body>) {
        if let Some(def) = self.globals.get(g.0 as usize) {
            *init = Rc::clone(&def.init);
        }
    }
}

/// What a closure made in a body is named after: the function at the root of the closures.
fn owner_of(body_name: &str) -> String {
    body_name
        .strip_prefix("<closure in ")
        .and_then(|n| n.strip_suffix('>'))
        .unwrap_or(body_name)
        .to_string()
}

fn rewrite_body(
    body: &mut Body,
    cur: Option<usize>,
    plan: &Plan,
    is_closure: bool,
    new_fns: &mut Vec<FnDef>,
    fn_base: u32,
    diags: &mut Vec<Diagnostic>,
) {
    if let Some(f) = cur
        && !plan.hidden[f].is_empty()
    {
        let k = plan.hidden[f].len() as u32;
        let infos: Vec<LocalInfo> = plan.hidden[f]
            .iter()
            .enumerate()
            .map(|(n, _)| LocalInfo {
                name: format!("{HIDDEN_PREFIX}{n}"),
                ty: Ty::Str,
                mutable: false,
                storage: Storage::Slot,
                span: body.span,
            })
            .collect();
        if is_closure {
            for (n, info) in infos.into_iter().enumerate() {
                body.captures.push(LocalId(plan.base[f] + n as u32));
                body.locals.push(info);
            }
        } else {
            let p = body.param_count;
            walk_body(body, &mut Renumber { from: p, by: k });
            body.locals.splice(p as usize..p as usize, infos);
            let at = (p as usize).min(body.block.locals.len());
            body.block
                .locals
                .splice(at..at, (0..k).map(|n| LocalId(p + n)));
            body.param_count = p + k;
        }
    }
    let mut rw = Rewrite {
        plan,
        cur,
        owner: owner_of(&body.name),
        next_local: body.locals.len() as u32,
        added: Vec::new(),
        new_fns,
        fn_base,
        diags,
    };
    walk_body(body, &mut rw);
    body.locals.append(&mut rw.added);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every() -> Vec<Ty> {
        let list = |t| Ty::List(Box::new(t));
        vec![
            Ty::INT,
            Ty::Int(IntTy::U8),
            Ty::Int(IntTy::U64),
            Ty::Float,
            Ty::F32,
            Ty::Bool,
            Ty::Char,
            Ty::Str,
            Ty::Bytes,
            Ty::Unit,
            Ty::Never,
            Ty::Tuple(vec![Ty::INT, Ty::Str]),
            Ty::Tuple(vec![]),
            Ty::Adt(TypeId(12), vec![Ty::INT, list(Ty::Str)]),
            Ty::Dyn(TypeId(3), vec![Ty::Bool]),
            list(list(Ty::INT)),
            Ty::Set(Box::new(Ty::Char)),
            Ty::Option(Box::new(Ty::Adt(TypeId(40), vec![]))),
            Ty::Ptr(Box::new(Ty::Int(IntTy::I32))),
            Ty::Range(Box::new(Ty::INT)),
            Ty::Map(Box::new(Ty::Str), Box::new(list(Ty::Float))),
            Ty::Fn(vec![Ty::INT, Ty::Str], Box::new(Ty::Unit)),
            Ty::Fn(vec![], Box::new(Ty::Never)),
        ]
    }

    fn text(ty: &Ty) -> String {
        match pieces(ty).as_slice() {
            [Piece::Lit(s)] => s.clone(),
            other => panic!("not a literal: {other:?}"),
        }
    }

    #[test]
    fn every_type_round_trips_through_its_descriptor() {
        for ty in every() {
            assert_eq!(decode(&text(&ty)), Some(ty.clone()), "{ty:?}");
        }
    }

    #[test]
    fn a_descriptor_that_is_not_one_is_refused() {
        for bad in [
            "",
            "Z",
            "I;",
            "Iint",
            "Inope;",
            "L",
            "T2;I",
            "A1;99999999;",
            "Sx",
            "M",
            "X1;",
            "T99999;",
            "A99999999999;0;",
        ] {
            assert_eq!(decode(bad), None, "{bad:?}");
        }
        // Deeply nested text is an answer, not a stack overflow.
        let deep = "L".repeat(10_000) + "S";
        assert_eq!(decode(&deep), None);
    }

    #[test]
    fn a_type_parameter_is_a_hole_between_the_literals() {
        let p = ParamId(7);
        let ty = Ty::Map(
            Box::new(Ty::Str),
            Box::new(Ty::List(Box::new(Ty::Param(p, "T".into())))),
        );
        assert_eq!(
            pieces(&ty),
            [Piece::Lit("MSL".into()), Piece::Param(p)],
            "the text before the hole is one piece"
        );
        assert_eq!(pieces(&Ty::Param(p, "T".into())), [Piece::Param(p)]);
        assert!(mentions_param(&ty) && !mentions_param(&Ty::Str));
    }
}
