//! Entry points for checking function, test, script, initialiser, and default bodies, plus
//! settling inference and obligations.

use std::collections::HashSet;

use colibri_syntax::ast;
use colibri_syntax::{Diagnostic, Span};

use crate::checker::{Dep, ParamInfo, ScriptStep};
use crate::hir::{self, Block, Body, Expr};
use crate::modules::ModId;
use crate::obligations::Obligation;
use crate::types::Ty;
use crate::zonk;

use super::{BlockMode, FnCtx, LocalKind, is_unit_result};

/// Where a function body comes from: a `fn`'s block or `=>` expression, or a test's block.
enum BodySrc<'x> {
    Block(&'x ast::Block),
    Expr(&'x ast::Expr),
}

/// The error for a body whose variables could not be numbered by the bytecode VM.
pub(crate) fn too_many_locals(count: usize, span: Span) -> Option<Diagnostic> {
    (count > crate::types::MAX_REGISTERS).then(|| {
        Diagnostic::error(
            format!(
                "this function has too many local variables ({count}; at most {})",
                crate::types::MAX_REGISTERS
            ),
            span,
        )
        .with_hint("split it into smaller functions")
    })
}

impl<'c, 'a> FnCtx<'c, 'a> {
    // ---- entry points ----

    /// Finishes a body: resolves every type and fixes literals and operators accordingly. The
    /// closures created in it are finished with it: they share its inference table, and
    /// whether a variable needs a cell depends on every closure that captures it.
    fn finish(mut self, block: Block, ret: Ty, span: Span, param_count: u32) -> Body {
        let mut block = block;
        let mut diags = Vec::new();
        // The prelude's own types are fixed and small: finishing them needs no count.
        if crate::prelude::in_prelude(span) {
            self.infer.trust_sizes();
        }
        self.flush_task_sites();
        self.settle();
        self.settle_storage();
        // Types left open by an earlier mistake in this body are not worth a second error.
        let had_errors = self.ck.error_count() > self.errors_at_start;
        zonk::zonk_body(
            self.ck,
            &mut self.infer,
            &mut block,
            &mut self.locals,
            &mut diags,
            had_errors,
            param_count as usize,
        );
        let ret = self.infer.finalize(&ret).0;
        self.finish_closures(&mut diags, had_errors);
        // A return type that only grew too large as the body settled.
        if self.infer.take_oversized() {
            diags.push(
                Diagnostic::error(
                    format!(
                        "a type in this function is too large (more than {} parts)",
                        crate::types::MAX_TYPE_PARTS
                    ),
                    span,
                )
                .with_hint("give the pieces a name with a `struct`"),
            );
        }
        if let Some(d) = too_many_locals(self.locals.len(), self.name_span.unwrap_or(span)) {
            diags.push(d);
        }
        for d in diags {
            self.ck.report(d);
        }
        Body {
            name: self.name,
            span,
            param_count,
            locals: self.locals,
            block,
            ret,
            mutates_self: self.self_mut,
            captures: Vec::new(),
        }
    }

    /// Decides what had to wait for the body's types: type arguments that were never fixed,
    /// then the bounds the body relies on.
    fn settle(&mut self) {
        self.infer_from_bounds();
        for ret in std::mem::take(&mut self.diverging_rets) {
            if matches!(self.infer.shallow(&ret), Ty::Infer(_)) {
                let _ = self.infer.unify(&ret, &Ty::Unit);
            }
        }
        let calls = std::mem::take(&mut self.generic_calls);
        for call in calls {
            for (arg, name) in call.args.iter().zip(&call.names) {
                let (_, unresolved) = self.infer.finalize(arg);
                if unresolved && self.ck.error_count() == self.errors_at_start {
                    // The type arguments the call can be written with: the ones that are
                    // known as they are, `<T>` where the caller has to choose.
                    let mut shown = Vec::new();
                    for (a, n) in call.args.iter().zip(&call.names).skip(call.skip) {
                        shown.push(match self.infer.finalize(a) {
                            (ty, false) => ty.render(&self.ck.types),
                            _ => format!("<{n}>"),
                        });
                    }
                    self.ck.report(
                        Diagnostic::error(
                            format!("cannot infer `{name}` in the call to `{}`", call.func),
                            call.span,
                        )
                        .with_hint(format!(
                            "`{name}` is fixed by neither the arguments nor how the result is used: write the type arguments explicitly, like `{}[{}](...)` with a type in place of `<{name}>`, or annotate the result",
                            call.func,
                            shown.join(", ")
                        )),
                    );
                    break;
                }
            }
        }
        self.settle_sends();
        self.settle_dyns();
        let obligations = std::mem::take(&mut self.obligations);
        let mut seen: HashSet<(Ty, crate::types::TypeId, Span)> = HashSet::new();
        for ob in obligations {
            let ty = self.infer.finalize(&ob.ty).0;
            let mut args_open = false;
            let args: Vec<Ty> = ob
                .args
                .iter()
                .map(|a| {
                    let (a, open) = self.infer.finalize(a);
                    args_open |= open;
                    a
                })
                .collect();
            // An argument left open was reported already (`cannot infer`): do not blame the
            // type for not implementing `Spans[{error}]` as well.
            if args_open && self.ck.error_count() > self.errors_at_start {
                continue;
            }
            if !seen.insert((ty.clone(), ob.iface, ob.span)) {
                continue;
            }
            self.ck.check_obligation(&Obligation { ty, args, ..ob });
        }
    }

    /// Fixes a type argument that only a bound mentions. In
    /// `fn first_lo[T: Ord, S: Spans[T]](items: List[S]) -> T` no parameter has a `T`, but once
    /// `S` is `Iv[int]` the bound `Iv[int]: Spans[T]` has one impl, and it says `T` is `int`.
    /// Runs before the closures of a call are checked, when the call has its arguments, and
    /// again when the body is settled.
    pub(crate) fn infer_from_bounds(&mut self) {
        let open = std::mem::take(&mut self.bounds_open);
        let mut still_open = Vec::with_capacity(open.len());
        for i in open {
            let Some(ob) = self.obligations.get(i) else {
                continue;
            };
            let iface = ob.iface;
            let args: Vec<Ty> = ob.args.iter().map(|a| self.infer.shallow(a)).collect();
            if !args.iter().any(|a| matches!(a, Ty::Infer(_))) {
                continue;
            }
            let ty = self.infer.resolve(&ob.ty);
            if matches!(ty, Ty::Infer(_)) {
                still_open.push(i);
                continue;
            }
            let wanted = self.ck.env().impl_iface_args(&ty, iface);
            match wanted {
                Some(wanted) if wanted.len() == args.len() => {
                    for (have, want) in args.iter().zip(&wanted) {
                        if matches!(have, Ty::Infer(_)) {
                            let _ = self.infer.unify(have, want);
                        }
                    }
                }
                _ => still_open.push(i),
            }
        }
        self.bounds_open = still_open;
    }

    fn settle_dyns(&mut self) {
        let checks = std::mem::take(&mut self.dyn_checks);
        let mut seen: HashSet<(Ty, crate::types::TypeId, Vec<Ty>, Span)> = HashSet::new();
        for (ty, iface, args, span) in checks {
            let (ty, ty_unresolved) = self.infer.finalize(&ty);
            let mut args_unresolved = false;
            let args: Vec<Ty> = args
                .into_iter()
                .map(|a| {
                    let (a, u) = self.infer.finalize(&a);
                    args_unresolved |= u;
                    a
                })
                .collect();
            if ty_unresolved || args_unresolved || ty.is_error() || args.iter().any(Ty::is_error) {
                continue;
            }
            if !seen.insert((ty.clone(), iface, args.clone(), span)) {
                continue;
            }
            match self.ck.env().implements(&ty, iface, &args) {
                Ok(crate::traits::Source::Derived)
                    if crate::types::is_operator(iface) && !matches!(ty, Ty::Never) =>
                {
                    self.report_dyn_mismatch(&ty, iface, &args, &ty, span);
                }
                Err(blame) => {
                    self.report_dyn_mismatch(&ty, iface, &args, &blame, span);
                }
                Ok(_) => {}
            }
        }
    }

    pub fn check_fn_body(
        mut self,
        decl: &ast::FnDecl,
        params: &[ParamInfo<'a>],
        ret: &Ty,
        ret_span: Option<Span>,
        span: Span,
    ) -> (Body, Vec<(Dep, Span)>) {
        let src = match &decl.body {
            Some(ast::FnBody::Block(b)) => Some(BodySrc::Block(b)),
            Some(ast::FnBody::Expr(e)) => Some(BodySrc::Expr(e)),
            None => None,
        };
        self.name_span = Some(decl.name.span);
        self.check_body_src(src, params, ret, ret_span, span)
    }

    /// The body of a `test "name" { .. }` block: a function without parameters that returns
    /// `Result[()]` (ARCHITECTURE §15).
    pub fn check_test_body(
        mut self,
        block: &ast::Block,
        ret: &Ty,
        span: Span,
    ) -> (Body, Vec<(Dep, Span)>) {
        self.test_body = true;
        self.check_body_src(Some(BodySrc::Block(block)), &[], ret, None, span)
    }

    fn check_body_src(
        mut self,
        src: Option<BodySrc<'_>>,
        params: &[ParamInfo<'a>],
        ret: &Ty,
        ret_span: Option<Span>,
        span: Span,
    ) -> (Body, Vec<(Dep, Span)>) {
        self.push_scope();
        for p in params {
            let kind = if p.mutable {
                LocalKind::Var
            } else {
                LocalKind::Param
            };
            let local = self.declare(&p.name, p.span, p.ty.clone(), kind);
            // `mut self` is a promise to the caller (the value is written back), not a local
            // that is merely assigned, and the interface decides it.
            if p.mutable && p.name != "self" {
                self.note_mut_binding(vec![local], p.span);
            }
        }
        let block = match src {
            Some(BodySrc::Block(b)) => {
                let (stmts, mut tail, mut ty) = self.block_in_scope(b, BlockMode::Stmts);
                let locals = self.pop_scope();
                let returns_value = *ret != Ty::Unit && !ret.is_error();
                let falls_off = returns_value && self.infer.shallow(&ty) != Ty::Never;
                if falls_off && is_unit_result(ret) {
                    // DESIGN §6.1: a `Result[()]` body that reaches its end returns `ok(())`.
                    let close = Span::new(b.span.file, b.span.end.saturating_sub(1), b.span.end);
                    tail = Some(Box::new(self.ok_unit(ret, close)));
                    ty = ret.clone();
                } else if falls_off {
                    let close = Span::new(b.span.file, b.span.end.saturating_sub(1), b.span.end);
                    let never = *ret == Ty::Never;
                    let mut diag = Diagnostic::error(
                        if never {
                            format!("`{}` is declared `-> !`, but its body can end", self.name)
                        } else {
                            format!(
                                "`{}` must return `{}`, but its body can end without returning",
                                self.name,
                                self.show(ret)
                            )
                        },
                        close,
                    )
                    .with_hint(if never {
                        "end every path with `panic(..)`, `os.exit(..)`, another `-> !` call or an endless loop"
                    } else {
                        "end every path with `return value`"
                    });
                    if let Some(rs) = ret_span {
                        diag = diag.with_label(rs, "the return type is declared here");
                    }
                    self.ck.report(diag);
                }
                Block {
                    locals,
                    stmts,
                    tail,
                    ty,
                    span: b.span,
                }
            }
            Some(BodySrc::Expr(e)) => {
                self.arrow_body = Some(e.span);
                let value = self.check_expr(e, Some(ret));
                let reason = ret_span.map(|s| (s, "the return type is declared here".to_string()));
                self.expect(&value, ret, reason);
                let locals = self.pop_scope();
                Block {
                    locals,
                    stmts: Vec::new(),
                    ty: value.ty.clone(),
                    span: e.span,
                    tail: Some(Box::new(value)),
                }
            }
            None => {
                let locals = self.pop_scope();
                Block {
                    locals,
                    stmts: Vec::new(),
                    tail: None,
                    ty: Ty::Unit,
                    span,
                }
            }
        };
        let deps = self.take_deps();
        let body = self.finish(block, ret.clone(), span, params.len() as u32);
        (body, deps)
    }

    /// The top-level statements of a script, run in order.
    /// The top-level code of the entry file, in source order. A [`ScriptStep::Global`] (a
    /// script `let`/`let mut`, whose initialiser was checked already) becomes an
    /// [`hir::StmtKind::InitGlobal`] at its place. Also returns, for each step, the module-level
    /// items it refers to with their first use (an initialiser's are its own).
    pub fn check_script(
        mut self,
        steps: &[ScriptStep<'_>],
        span: Span,
    ) -> (Body, Vec<Vec<(Dep, Span)>>) {
        self.push_scope();
        let mut out = Vec::new();
        let mut step_deps = Vec::with_capacity(steps.len());
        for step in steps {
            match *step {
                ScriptStep::Stmt(s) => {
                    let mark = self.deps.len();
                    self.check_stmt(s, &mut out);
                    step_deps.push(self.deps_since(mark));
                }
                ScriptStep::Global(g) => {
                    let info = &self.ck.globals[g.0 as usize];
                    let init = info
                        .body
                        .clone()
                        .expect("a script value's initialiser is checked before the script");
                    step_deps.push(info.deps.clone());
                    out.push(hir::Stmt {
                        span: info.span,
                        kind: hir::StmtKind::InitGlobal { global: g, init },
                    });
                }
            }
        }
        let locals = self.pop_scope();
        let block = Block {
            locals,
            stmts: out,
            tail: None,
            ty: Ty::Unit,
            span,
        };
        (self.finish(block, Ty::Unit, span, 0), step_deps)
    }

    /// A module-level initialiser; returns the body and the value's type.
    pub fn check_initialiser(
        mut self,
        init: &ast::Expr,
        declared: Option<&Ty>,
        annotation: Option<Span>,
        span: Span,
    ) -> (Body, Ty, Vec<(Dep, Span)>) {
        self.push_scope();
        let value = self.check_expr(init, declared);
        let ty = match declared {
            Some(t) => {
                let reason =
                    annotation.map(|s| (s, "expected because of this type annotation".to_string()));
                self.expect(&value, t, reason);
                t.clone()
            }
            None => self.default_ty(&value.ty),
        };
        let ty = self.infer.finalize(&ty).0;
        let locals = self.pop_scope();
        let block = Block {
            locals,
            stmts: Vec::new(),
            ty: ty.clone(),
            span: init.span,
            tail: Some(Box::new(value)),
        };
        let deps = self.take_deps();
        let body = self.finish(block, ty.clone(), span, 0);
        (body, ty, deps)
    }

    /// Checks a default argument against its parameter type (once, to report its errors).
    pub fn check_default(mut self, default: &ast::Expr, ty: &Ty) -> Body {
        self.push_scope();
        let value = self.check_expr(default, Some(ty));
        self.expect(
            &value,
            ty,
            Some((default.span, "the default value".to_string())),
        );
        let locals = self.pop_scope();
        let span = default.span;
        let block = Block {
            locals,
            stmts: Vec::new(),
            ty: ty.clone(),
            span,
            tail: Some(Box::new(value)),
        };
        self.finish(block, ty.clone(), span, 0)
    }

    /// Re-checks a default argument at a call site, in the callee's module-level scope, with
    /// its diagnostics already reported once.
    ///
    /// `scope` names the type parameters of what is called and the types the call gives them,
    /// so that a default that writes `empty[T]()` means the `T` of this call.
    pub fn check_default_at_call(
        &mut self,
        default: &ast::Expr,
        ty: &Ty,
        call: Span,
        module: ModId,
        scope: &[(String, Ty)],
    ) -> Expr {
        let floor = std::mem::replace(&mut self.scope_floor, self.scopes.len());
        let scope_mark = self.ck.type_scope.len();
        self.ck.type_scope.extend(scope.iter().cloned());
        let muted_before = self.ck.muted_errors();
        self.ck.mute();
        let back = self.ck.enter_module(module);
        let mark = self.deps.len();
        let mut value = self.check_expr(default, Some(ty));
        // What the default uses is used by this call: errors point at the call.
        for dep in &mut self.deps[mark..] {
            dep.1 = call;
        }
        let ok = self.infer.coerce(&value.ty, ty).is_ok();
        self.ck.enter_module(back);
        self.ck.unmute();
        self.ck.type_scope.truncate(scope_mark);
        self.scope_floor = floor;
        value.span = call;
        // The default was checked where it is written, so an error here is the checker's, not
        // the program's. It is said, because the expression that is left has no type and the
        // program would stop at run time with "unchecked expression".
        if ok && self.ck.muted_errors() == muted_before {
            return value;
        }
        // A default with a mistake of its own fails here too, and that mistake was reported
        // where it is written: the program does not run, so this is said only when nothing
        // else is (`Checker::report_default_failures`).
        self.ck.default_failures.push(call);
        self.error_expr(call)
    }
}
