//! Checking one body (a function, an initialiser or the script): scopes, blocks and
//! statements. Expressions are in [`crate::expr`], calls in [`crate::call`].

mod entry;
pub(crate) use entry::too_many_locals;
mod scope;
mod stmt;

use std::collections::HashMap;

use colibri_syntax::{Diagnostic, Span};

use crate::checker::{Checker, Dep, ValueRef};
use crate::hir::{self, Block, CaptureMode, FnId, LocalId, LocalInfo, LoopId};
use crate::infer::{InferCtx, VarKind};
use crate::obligations::Obligation;
use crate::types::{IntTy, Ty};

/// How the value of a block is used.
#[derive(Clone, Copy)]
pub(crate) enum BlockMode<'t> {
    /// The block is an expression: its trailing expression is its value.
    Value(Option<&'t Ty>),
    /// The block is a statement list: a trailing expression is evaluated and dropped
    /// (DESIGN §6.1: `{ }` bodies use `return`).
    Stmts,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalKind {
    Param,
    Let,
    Var,
    Const,
    Temp,
}

/// What the checker learned about a local, to decide how it is stored (ARCHITECTURE §1).
#[derive(Clone, Copy, Default)]
pub(crate) struct LocalFlags {
    /// It is the variable of a `for` loop (for the hint of an assignment).
    pub for_var: bool,
    /// A closure captures it by reference to the variable.
    pub captured: bool,
    /// It is assigned (or changed by a `mut self` call) somewhere after its initialisation,
    /// in this body or in a closure that captures it.
    pub assigned: bool,
    /// Its value is read somewhere (or a closure captures it, or a place inside it is used).
    pub read: bool,
    /// An unused-variable warning applies to it if nothing reads it: a plain `let` or `let mut`.
    pub lint_unused: bool,
    /// How many times a name has been resolved to it (a read, a place, a capture). A `for mut`
    /// loop compares the count before and after its body to learn whether the body names its
    /// source list.
    pub names: u32,
}

/// A `mut` whose use is decided when the whole body is known (a closure further down may be the
/// one that assigns the variable): `FnCtx::lint_unused_muts`.
///
/// The test is the one the checker applies when it refuses a write: `mut` is needed exactly when
/// some assignment, field write or `mut self` call reaches the variable itself
/// (`FnCtx::require_mutable` sets `LocalFlags::assigned` on that path, and
/// `FnCtx::settle_storage` adds the writes of closures). A write that goes through a list, a map,
/// a set or a class object is not a write to the variable, so `let mut xs = []; xs.push(1)` has
/// an unneeded `mut`, as `let xs = []` accepts the same call.
pub(crate) struct MutLint {
    /// The frame whose locals these are (0 for the function body, one per closure).
    pub frame: usize,
    /// One variable, or all of those a `let mut (a, b) = ..` pattern binds: they share one `mut`,
    /// so it is unneeded only when none of them is written.
    pub locals: Vec<LocalId>,
    pub span: Span,
}

/// One variable a closure captures, as recorded while its body is checked.
#[derive(Clone, Copy)]
pub(crate) struct CaptureRec {
    pub outer: LocalId,
    pub inner: LocalId,
    pub mode: CaptureMode,
}

/// The state of one frame: a function body or a closure body being checked. The live frame's
/// fields are stored directly in [`FnCtx`]; the enclosing frames of a closure wait in
/// `FnCtx::parents` and are swapped in while a captured name is looked up.
pub(crate) struct Frame {
    pub locals: Vec<LocalInfo>,
    pub kinds: Vec<LocalKind>,
    pub flags: Vec<LocalFlags>,
    scopes: Vec<Scope>,
    scope_floor: usize,
    pub loops: Vec<LoopFrame>,
    pub next_loop: u32,
    pub broken_loops: Vec<u32>,
    pub ret: Option<(Ty, Option<Span>)>,
    defer_depth: u32,
    pub captures: Vec<CaptureRec>,
    pub id: usize,
}

impl Frame {
    pub(crate) fn new(id: usize, ret: Option<(Ty, Option<Span>)>) -> Frame {
        Frame {
            locals: Vec::new(),
            kinds: Vec::new(),
            flags: Vec::new(),
            scopes: Vec::new(),
            scope_floor: 0,
            loops: Vec::new(),
            next_loop: 0,
            broken_loops: Vec::new(),
            ret,
            defer_depth: 0,
            captures: Vec::new(),
            id,
        }
    }
}

/// A closure whose body is checked; its storage and types are settled when the outermost body
/// finishes (see [`FnCtx::finish`]).
pub(crate) struct DoneClosure {
    pub f: FnId,
    pub frame: Frame,
    /// The frame it was created in.
    pub parent: usize,
    pub param_count: u32,
    pub block: Block,
    pub ret: Ty,
    pub span: Span,
}

#[derive(Default)]
struct Scope {
    names: HashMap<String, LocalId>,
    /// Every local declared directly in the scope, in declaration order.
    locals: Vec<LocalId>,
}

pub(crate) struct LoopFrame {
    pub id: LoopId,
    pub label: Option<String>,
}

/// The state of checking one body.
pub(crate) struct FnCtx<'c, 'a> {
    pub ck: &'c mut Checker<'a>,
    pub infer: InferCtx,
    pub(crate) name: String,
    pub locals: Vec<LocalInfo>,
    pub kinds: Vec<LocalKind>,
    pub flags: Vec<LocalFlags>,
    scopes: Vec<Scope>,
    /// Scopes below this index are invisible (used for default arguments, which cannot see
    /// the caller's locals).
    scope_floor: usize,
    pub loops: Vec<LoopFrame>,
    pub next_loop: u32,
    /// Ids of loops in the current frame that some `break` leaves (a `while true` without one
    /// never ends). Saved and restored in [`Self::swap_frame`].
    broken_loops: Vec<u32>,
    /// The declared return type and its span; `None` where `return` is not allowed.
    pub(crate) ret: Option<(Ty, Option<Span>)>,
    /// Module-level items referred to, each with the span of a use.
    deps: Vec<(Dep, Span)>,
    depth: u32,
    /// The body is a `mut self` method.
    self_mut: bool,
    /// The body is a `test` block, where a bare `return` means `return ok(())`.
    test_body: bool,
    /// How many `defer` statements are being checked (`return` is not allowed in them).
    pub(crate) defer_depth: u32,
    /// The variables the live closure captures (empty in a function body).
    pub captures: Vec<CaptureRec>,
    /// The id of the live frame: 0 for the function body, one per closure.
    pub frame_id: usize,
    pub(crate) next_frame_id: usize,
    /// The frames enclosing the live closure, outermost first.
    pub parents: Vec<Frame>,
    /// The inner frames swapped out while an enclosing frame is live (see `enter_parent`).
    children: Vec<Frame>,
    /// Closures whose bodies are checked, innermost first.
    pub done: Vec<DoneClosure>,
    /// How many errors the checker had when this body started.
    errors_at_start: usize,
    /// The span of the `=> expression` body being checked: an `if` without `else` there keeps
    /// the type of the body, which is `()` when the return type is not declared.
    pub arrow_body: Option<Span>,
    /// The name of the `fn` being checked: where a bound on the whole function points.
    pub name_span: Option<Span>,
    /// The body of the `fn(..) => value` closure being checked, for the hint of a value where
    /// none is expected.
    pub closure_arrow: Option<Span>,
    /// A help line for the next "too many arguments" error of `bind_args`.
    pub too_many_hint: Option<String>,
    /// Bounds to decide once the body's types are known.
    pub obligations: Vec<Obligation>,
    /// Calls of generic functions, whose type arguments must all be known by the end.
    pub generic_calls: Vec<GenericCall>,
    /// The `Origin::Bound` obligations, by index in `obligations`, with an interface argument
    /// that may still be an open variable: what [`FnCtx::infer_from_bounds`] looks at. Each is
    /// dropped once its arguments are known, so a long body does not walk every bound at every
    /// call.
    pub bounds_open: Vec<usize>,
    /// The type parameters of the function being called, by name, with the types this call gives
    /// them: what a default value that names `T` (`empty[T]()`) means at the call.
    pub default_scope: Vec<(String, Ty)>,
    /// The result types of closures whose body never returns (it ends in `panic`): `()` unless
    /// something fixed them by the time the body is settled.
    pub(crate) diverging_rets: Vec<Ty>,
    /// Types that must be sendable to another thread, decided with the bounds.
    pub(crate) send_checks: Vec<crate::sendable::SendCheck>,
    /// Interface coercions whose type or arguments had inference variables, re-checked at settle.
    pub(crate) dyn_checks: Vec<(Ty, crate::types::TypeId, Vec<Ty>, Span)>,
    /// `ch.send(v)` calls whose value must be a visible copy if it is not plain data.
    pub(crate) fresh_sends: Vec<crate::sendable::FreshSend>,
    /// The thread boundaries met so far, each with the range of bound obligations its argument
    /// made, until their bound impls can be resolved (see `FnCtx::flush_task_sites`).
    pub(crate) pending_sites: Vec<(crate::checker::TaskSite, std::ops::Range<usize>)>,
    /// How many `unsafe` blocks enclose the code being checked (a closure starts again at 0).
    pub(crate) unsafe_depth: u32,
    /// The target of a plain `x = value` is being resolved: naming `x` there is not a read.
    pub(crate) whole_assign_target: bool,
    /// The `mut` bindings of the program's own code, judged once every closure is checked.
    pub(crate) mut_lints: Vec<MutLint>,
    /// Struct variables (frame, local) passed whole to a `mut` parameter, with the function's
    /// name and the argument's span: the callee changes its own copy, which the unused-`mut` warning then explains.
    pub(crate) passed_to_mut_param: HashMap<(usize, LocalId), (String, Span)>,
    /// The closures written directly as the argument of `task.run`, judged once every write
    /// inside them is known (`FnCtx::refuse_lost_task_writes`).
    pub(crate) task_closures: Vec<(FnId, Span)>,
    /// The `let` variables (frame, local) that were initialised with a closure literal, so
    /// `task.run(f)` can look through them to the closure.
    pub(crate) closure_lets: HashMap<(usize, LocalId), FnId>,
}

/// A call with type arguments that are inferred, kept so one that is never fixed is reported.
pub(crate) struct GenericCall {
    pub args: Vec<Ty>,
    pub names: Vec<String>,
    /// How many leading parameters belong to the enclosing `impl` (never written out).
    pub skip: usize,
    pub func: String,
    pub span: Span,
}

/// Whether `ty` is `Result[(), E]`, the type of a procedure that can fail (DESIGN §6.1).
/// Whether a shown type is a number type (or an untyped numeric literal).
pub(crate) fn numeric_name(t: &str) -> bool {
    matches!(t, "float" | "f32" | "{integer}" | "{float}") || IntTy::from_name(t).is_some()
}

/// The hint for a mismatch between two numeric types (DESIGN §5.1): only `f32` widens to
/// `float` implicitly, everything else converts by a call that names the target.
pub(crate) fn numeric_hint(expected: &str, found: &str) -> Option<String> {
    if !(numeric_name(expected) && numeric_name(found)) {
        return None;
    }
    Some(match (expected, found) {
        ("f32", "float") => {
            "`float` never narrows to `f32` implicitly; convert it with `f32(x)`".to_string()
        }
        (_, "{float}") => {
            "a float literal never becomes an integer; write an integer literal, or convert a float value with `int(x)`".to_string()
        }
        _ => format!(
            "numbers never convert implicitly (only `f32` widens to `float`); convert with `{expected}(x)`"
        ),
    })
}

/// The hint for a value of the wrong kind that has an obvious conversion: an optional or a
/// `Result` where its content is wanted, text where a number is wanted and the other way round.
fn wrapper_hint(expected: &str, found: &str) -> Option<String> {
    if found.strip_suffix('?') == Some(expected) {
        return Some(
            "the value may be `none`: unwrap it with `if let some(v) = ...`, give a default with `x or default`, or stop the program with `x.expect(\"message\")`".to_string(),
        );
    }
    if let Some(inner) = found
        .strip_prefix("Result[")
        .and_then(|r| r.strip_suffix(']'))
        && (inner == expected || inner.split_once(',').is_some_and(|(t, _)| t == expected))
    {
        return Some(
            "this value can be an error: pass it up with `?` (in a function that returns a `Result`), give a default with `or`, or handle it with `match`".to_string(),
        );
    }
    let number = |t: &str| numeric_name(t) && !t.starts_with('{');
    if found == "str" && number(expected) {
        return Some(
            "text is not a number; to read a number out of text use `import str` and `str.parse_int(s)` or `str.parse_float(s)` (both give a `Result`)".to_string(),
        );
    }
    if expected == "str"
        && (number(found) || matches!(found, "{integer}" | "{float}" | "bool" | "char"))
    {
        return Some(
            "values are not converted to text implicitly; interpolate it in a string, like `\"{x}\"`".to_string(),
        );
    }
    None
}

pub(crate) fn is_unit_result(ty: &Ty) -> bool {
    matches!(ty, Ty::Adt(crate::types::RESULT_TYPE, args) if args.first() == Some(&Ty::Unit))
}

/// How deeply expressions may nest before the checker gives up, whatever the stack budget.
const MAX_DEPTH: u32 = 2_000;

impl<'c, 'a> FnCtx<'c, 'a> {
    pub fn new(ck: &'c mut Checker<'a>, name: String, ret: Option<(Ty, Option<Span>)>) -> Self {
        FnCtx {
            errors_at_start: ck.error_count(),
            arrow_body: None,
            name_span: None,
            closure_arrow: None,
            too_many_hint: None,
            ck,
            infer: InferCtx::new(),
            name,
            locals: Vec::new(),
            kinds: Vec::new(),
            flags: Vec::new(),
            scopes: Vec::new(),
            scope_floor: 0,
            loops: Vec::new(),
            next_loop: 0,
            broken_loops: Vec::new(),
            ret,
            deps: Vec::new(),
            depth: 0,
            self_mut: false,
            test_body: false,
            defer_depth: 0,
            captures: Vec::new(),
            frame_id: 0,
            next_frame_id: 1,
            parents: Vec::new(),
            children: Vec::new(),
            done: Vec::new(),
            obligations: Vec::new(),
            generic_calls: Vec::new(),
            bounds_open: Vec::new(),
            default_scope: Vec::new(),
            diverging_rets: Vec::new(),
            send_checks: Vec::new(),
            dyn_checks: Vec::new(),
            fresh_sends: Vec::new(),
            pending_sites: Vec::new(),
            unsafe_depth: 0,
            whole_assign_target: false,
            mut_lints: Vec::new(),
            passed_to_mut_param: HashMap::new(),
            task_closures: Vec::new(),
            closure_lets: HashMap::new(),
        }
    }

    /// Marks the body as a `mut self` method.
    pub fn mutating_self(mut self, yes: bool) -> Self {
        self.self_mut = yes;
        self
    }

    /// The module-level items this body refers to, each once with the span of its first use.
    pub fn take_deps(&mut self) -> Vec<(Dep, Span)> {
        self.add_bound_impl_deps();
        let deps = self.deps_since(0);
        self.deps.clear();
        deps
    }

    /// A generic call with a bound runs the impl that satisfies it (and the impls that impl's
    /// own bounds pick), so what their methods read must be initialised before this body's
    /// initialiser runs: the methods are used here too. Only interfaces with exactly one method
    /// are followed, because the call reaches it; for a larger interface the methods a generic
    /// function reaches are not recorded, and listing them all would report initialisation
    /// cycles that cannot happen.
    fn add_bound_impl_deps(&mut self) {
        let all = 0..self.obligations.len();
        for (f, span) in self.bound_impl_fns(all) {
            self.add_dep(Dep::Fn(f), span);
        }
    }

    /// The methods of the impls that the bounds among `self.obligations[range]` pick, each with
    /// the span of the call that needs it.
    fn bound_impl_fns(&mut self, range: std::ops::Range<usize>) -> Vec<(FnId, Span)> {
        let mut out = Vec::new();
        let pending = std::mem::take(&mut self.obligations);
        for ob in pending.get(range).unwrap_or_default() {
            if !matches!(ob.origin, crate::obligations::Origin::Bound { .. }) {
                continue;
            }
            let ty = self.infer.finalize(&ob.ty).0;
            let args: Vec<Ty> = ob.args.iter().map(|a| self.infer.finalize(a).0).collect();
            let mut methods = Vec::new();
            let ck = &*self.ck;
            let single = |i: crate::types::TypeId| {
                crate::types::is_operator(i)
                    || ck.ifaces.get(&i).is_some_and(|f| f.methods.len() == 1)
            };
            ck.env().single_method_impl_methods(
                &ty,
                ob.iface,
                &args,
                &single,
                &mut Vec::new(),
                &mut methods,
            );
            out.extend(methods.into_iter().map(|f| (f, ob.span)));
        }
        self.obligations = pending;
        out
    }

    /// Hands the thread boundaries of this body to the checker, with the impl methods that the
    /// bounds in their arguments pick: those run on the worker too. Done before the bounds are
    /// decided, while they are still there.
    pub(super) fn flush_task_sites(&mut self) {
        for (mut site, range) in std::mem::take(&mut self.pending_sites) {
            for (f, span) in self.bound_impl_fns(range) {
                site.deps.push((Dep::Fn(f), span));
            }
            self.ck.task_sites.push(site);
        }
    }

    /// How many uses of module-level items are recorded so far, for [`FnCtx::deps_since`].
    pub(crate) fn deps_mark(&self) -> usize {
        self.deps.len()
    }

    /// Records a use of a module-level item at `span`.
    pub fn add_dep(&mut self, dep: Dep, span: Span) {
        self.deps.push((dep, span));
    }

    /// The items referred to since `mark` (a length of the list), each once with its first use.
    pub(crate) fn deps_since(&self, mark: usize) -> Vec<(Dep, Span)> {
        let mut seen = std::collections::HashSet::new();
        self.deps[mark..]
            .iter()
            .filter(|(d, _)| seen.insert(*d))
            .copied()
            .collect()
    }

    // ---- building and reporting ----

    pub fn mk(&self, kind: hir::ExprKind, ty: Ty, span: Span) -> hir::Expr {
        hir::Expr { kind, ty, span }
    }

    /// The placeholder left after an error; its type is [`Ty::Error`], so nothing cascades.
    pub fn error_expr(&self, span: Span) -> hir::Expr {
        self.mk(hir::ExprKind::Error, Ty::Error, span)
    }

    /// Reports a construct the checker does not support and returns a placeholder.
    pub fn unsupported(&mut self, what: &str, span: Span) -> hir::Expr {
        self.ck.unsupported(what, span);
        self.error_expr(span)
    }

    /// A type as shown in a message: unresolved literals read `{integer}` and `{float}`, also
    /// inside tuples.
    pub fn show(&self, ty: &Ty) -> String {
        self.infer.display_ty(ty).render(&self.ck.types)
    }

    /// Like [`Self::show`], with untyped literals shown as the type they default to.
    pub fn show_defaulted(&self, ty: &Ty) -> String {
        self.infer.display_ty_defaulted(ty).render(&self.ck.types)
    }

    pub fn report_mismatch(
        &mut self,
        span: Span,
        expected: &Ty,
        found: &Ty,
        reason: Option<(Span, String)>,
    ) {
        let (exp, got) = (self.show(expected), self.show(found));
        let mut diag = Diagnostic::error(format!("expected `{exp}`, found `{got}`"), span);
        if let Some((s, text)) = reason {
            diag = diag.with_label(s, text);
        }
        if let Some(hint) = numeric_hint(&exp, &got) {
            diag = diag.with_hint(hint);
        } else if exp == "Bytes" && got == "str" {
            diag = diag.with_hint("use `s.to_bytes()` to get the bytes of a string");
        } else if exp == "str" && got == "Bytes" {
            diag = diag.with_hint(
                "use `b.to_str()` (an error when the bytes are not UTF-8) or `b.to_str_lossy()`",
            );
        } else if let Some(hint) = wrapper_hint(&exp, &got) {
            diag = diag.with_hint(hint);
        } else if let Some(hint) = self.buffer_hint(expected, found) {
            diag = diag.with_hint(hint);
        } else if exp == "()" && self.closure_arrow == Some(span) {
            diag = diag.with_hint("this closure is expected to return nothing, and `fn(..) => value` gives a value; write it with a block that discards the value: `fn(x) { call(x) }`");
        } else if exp == "()" {
            diag = diag.with_hint("this position has no value; if a value is wanted, declare a return type with `-> T`");
        } else if got == "()" {
            diag = diag.with_hint("`()` means no value: the expression ends in a statement, or a call to a function without a return type");
        }
        self.ck.report(diag);
    }

    /// Why a `Buffer`, `Slice` or `SliceMut` does not fit where another of the three is
    /// expected: only `Buffer` to `Slice`/`SliceMut` and `SliceMut` to `Slice` convert, and only
    /// with the same element type.
    fn buffer_hint(&self, expected: &Ty, found: &Ty) -> Option<&'static str> {
        use crate::types::{BUFFER_TYPE, SLICE_MUT_TYPE, SLICE_TYPE, is_buffer_family};
        let (Ty::Adt(want, _), Ty::Adt(have, _)) =
            (self.infer.shallow(expected), self.infer.shallow(found))
        else {
            return None;
        };
        if want == have || !is_buffer_family(want) || !is_buffer_family(have) {
            return None;
        }
        Some(if want == BUFFER_TYPE {
            "a slice is lent for one call and never becomes an owned `Buffer`; to keep the samples, make a `Buffer[T](s.len())` and `copy_from` the slice"
        } else if want == SLICE_MUT_TYPE && have == SLICE_TYPE {
            "a `Slice` is read-only and never becomes a `SliceMut`; take a `SliceMut[T]` (or a `Buffer[T]`) where this one comes from"
        } else {
            // A conversion that exists, so the element types differ.
            "the element types must be the same: a `Buffer[float]` is lent as a `Slice[float]`, not as a `Slice[f32]`; convert the elements one by one into a buffer of the other type"
        })
    }

    /// Checks that `e` can be used as `expected`, reporting a mismatch otherwise.
    pub fn expect(&mut self, e: &hir::Expr, expected: &Ty, reason: Option<(Span, String)>) -> bool {
        if self.infer.coerce(&e.ty, expected).is_ok() {
            return true;
        }
        self.report_mismatch(e.span, expected, &e.ty, reason);
        false
    }

    /// Ends literal polymorphism at a binding (DESIGN §3.4): an untyped literal type becomes
    /// `int` or `float`.
    pub fn default_ty(&mut self, ty: &Ty) -> Ty {
        if let Ty::Tuple(items) = self.infer.shallow(ty) {
            for item in &items {
                self.default_ty(item);
            }
        }
        match self.infer.unbound_kind(ty) {
            Some(VarKind::IntLit) => {
                let _ = self.infer.unify(ty, &Ty::INT);
            }
            Some(VarKind::FloatLit) => {
                let _ = self.infer.unify(ty, &Ty::Float);
            }
            _ => {}
        }
        self.infer.resolve(ty)
    }

    pub fn report_unknown_name(&mut self, name: &str, span: Span) {
        if let Some((alias, member)) = self.ck.split_qualified(name)
            && let Some(diag) = self.ck.unknown_member(alias, member, span)
        {
            self.ck.report(diag);
            return;
        }
        if self.ck.scoped_param(name).is_some() {
            self.ck.report(
                Diagnostic::error(format!("`{name}` is a type parameter, not a value"), span)
                    .with_hint("a type parameter has no static functions yet; pass a value of the type instead"),
            );
            return;
        }
        let mut diag = Diagnostic::error(format!("unknown name `{name}`"), span);
        if let Some(hint) = self.ck.names_only_hint(name) {
            self.ck.report(diag.with_hint(hint));
            return;
        }
        if let Some(hint) = self.ck.excluded_hint(self.ck.cur_mod, name) {
            self.ck.report(diag.with_hint(hint));
            return;
        }
        if crate::checker::is_vec_name(name) {
            diag = diag.with_hint(format!(
                "the vector types are in the `vec` module: write `import vec` and then `vec.{name}(..)`, or `import vec.{{{name}}}`"
            ));
            self.ck.report(diag);
            return;
        }
        if name == "wait_frames" {
            diag = diag.with_hint(
                "there is no `wait_frames`; use `wait(seconds)`, or `wait_until(cond)` to wait for a condition",
            );
            self.ck.report(diag);
            return;
        }
        if self.ck.is_std_module_name(name) {
            self.ck.report(diag.with_hint(format!(
                "`{name}` is a module of the standard library; add `import {name}` at the top of the file"
            )));
            return;
        }
        let owners: Vec<&str> = self
            .ck
            .types
            .iter()
            .filter(|t| t.variants().iter().any(|v| v.name == name))
            .map(|t| t.name.as_str())
            .collect();
        if let [owner] = owners.as_slice() {
            diag = diag.with_hint(format!(
                "`{name}` is a variant of `{owner}`; write `{owner}.{name}`, or `.{name}` where the type is known"
            ));
        } else if let Some(s) = self.suggestion(name) {
            diag = diag.with_hint(format!("did you mean `{s}`?"));
        } else if let Some(hint) = crate::suggest::foreign_name_hint(name) {
            diag = diag.with_hint(hint);
        }
        self.ck.report(diag);
    }

    // ---- shared helpers for calls ----

    /// The id of the function a name refers to, if any.
    pub fn lookup_fn(&self, name: &str) -> Option<FnId> {
        match self.ck.values.get(name) {
            Some(ValueRef::Fn(f)) => Some(*f),
            _ => None,
        }
    }

    pub fn enter(&mut self) -> bool {
        if self.depth >= MAX_DEPTH || self.ck.out_of_stack() {
            return false;
        }
        self.depth += 1;
        true
    }

    pub fn leave(&mut self) {
        self.depth -= 1;
    }

    pub fn fresh_var(&mut self, kind: VarKind) -> Ty {
        self.infer.fresh(kind)
    }

    /// Whether `ty` is (or may still become) an integer or float.
    pub fn is_numeric(&self, ty: &Ty) -> bool {
        match self.infer.shallow(ty) {
            Ty::Int(_) | Ty::Float | Ty::F32 => true,
            t => matches!(
                self.infer.unbound_kind(&t),
                Some(VarKind::IntLit | VarKind::FloatLit)
            ),
        }
    }
}
