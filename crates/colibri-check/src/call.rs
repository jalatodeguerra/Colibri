//! Checking calls: resolving the callee, matching arguments to parameters (named and default
//! arguments become positional), and keeping evaluation order stable.

use std::rc::Rc;

use colibri_syntax::ast::{self, ExprKind};
use colibri_syntax::{Diagnostic, Span};

use crate::body::FnCtx;
use crate::body::GenericCall;
use crate::checker::{Checker, Dep, HostFnInfo, ParamInfo, ValueRef};
use crate::deprecated::DeprKey;
use crate::hir::{self, Arg, Block, Callee, Expr, FnId, Intrinsic, LocalId, Place, Stmt, StmtKind};
use crate::infer::VarKind;
use crate::obligations::{Obligation, Origin};
use crate::place::Action;
use crate::traits::GenericParamInfo;
use crate::types::{ParamId, Ty};

/// An argument matched to a parameter.
pub(crate) struct Bound {
    pub expr: Expr,
    /// The position in the source for an explicit argument; `None` for a default.
    pub source: Option<usize>,
}

/// The fresh type arguments of a call and the substitution that maps parameters to them.
pub(crate) type Instance = (Vec<Ty>, Vec<(ParamId, Ty)>);

impl FnCtx<'_, '_> {
    #[inline(never)]
    pub fn check_call(
        &mut self,
        callee: &ast::Expr,
        args: &[ast::Arg],
        expected: Option<&Ty>,
        span: Span,
    ) -> Expr {
        if let Some(built) = self.check_constructor(callee, args, expected, span) {
            return built;
        }
        // `module.f(..)` calls the function `module.f` of the scope (ARCHITECTURE §11.3).
        let qualified;
        let id = match &callee.kind {
            ExprKind::Ident(id) => id,
            ExprKind::Field { base, name } => match self.qualified_parts(base, name) {
                Some(q) => {
                    qualified = q;
                    &qualified
                }
                None => {
                    if let ExprKind::Ident(m) = &base.kind
                        && m.name == "task"
                        && !self.is_local("task")
                        && !self.ck.values.contains_key("task")
                    {
                        return self.check_task_member(name, args, span);
                    }
                    return self.check_member_call(base, name, None, args, span);
                }
            },
            ExprKind::Paren(inner) if matches!(inner.kind, ExprKind::Ident(_)) => {
                return self.check_call(inner, args, expected, span);
            }
            ExprKind::Index {
                base,
                args: type_args,
            } if self.is_generic_fn_name(base) => {
                return self.check_instantiated_call(base, type_args, args, span);
            }
            _ => return self.check_value_call(callee, args, span),
        };
        let name = id.name.as_str();
        if self.lookup_local(name).is_some() {
            return self.check_value_call(callee, args, span);
        }
        if let Some(f) = self.lookup_fn(&crate::prelude::value_key(name, id.span)) {
            self.ck.note_deprecated_use(DeprKey::Fn(f), id.span);
            return self.check_fn_call(f, args, span);
        }
        if matches!(self.ck.values.get(name), Some(ValueRef::Global(_))) {
            return self.check_value_call(callee, args, span);
        }
        match name {
            "print" if !self.ck.values.contains_key(name) => self.check_print(args, span),
            "some" => self.check_some(args, expected, span),
            "ok" | "err" => self.check_ok_err(name == "ok", args, expected, span),
            "error" if !self.ck.values.contains_key(name) => self.check_error_fn(args, span),
            "panic" if !self.ck.values.contains_key(name) => self.check_panic(args, span),
            "assert" if !self.ck.values.contains_key(name) => self.check_assert(args, span),
            "assert_eq" if !self.ck.values.contains_key(name) => self.check_assert_eq(args, span),
            "compare" if !self.ck.values.contains_key(name) => self.check_compare(args, span),
            "wait" | "wait_until" | "wait_real" | "wait_for"
                if !self.ck.values.contains_key(name) =>
            {
                self.check_wait(name, args, span)
            }
            _ => {
                self.check_args_loosely(args);
                if self.ck.values.contains_key(name) {
                    self.ck.report(Diagnostic::error(
                        format!("`{name}` is a value, not a function"),
                        callee.span,
                    ));
                } else {
                    self.report_unknown_name(name, callee.span);
                }
                self.error_expr(span)
            }
        }
    }

    /// Whether `base` of `base[..](..)` names a function (so the brackets are type arguments)
    /// or a method after a dot, rather than a variable being indexed.
    fn is_generic_fn_name(&mut self, base: &ast::Expr) -> bool {
        match &base.kind {
            ExprKind::Ident(id) => {
                !self.is_local(&id.name)
                    && !matches!(self.ck.values.get(&id.name), Some(ValueRef::Global(_)))
            }
            ExprKind::Field { base, name } if self.qualified_parts(base, name).is_some() => self
                .qualified_parts(base, name)
                .is_some_and(|q| !matches!(self.ck.values.get(&q.name), Some(ValueRef::Global(_)))),
            // `x.map[int](..)` names a generic method; `self.handlers[0](..)` indexes a field.
            // (`is` and `as` are keywords, so no field has those names: `e.is[T]()` is the
            // downcast of an `Error`.)
            ExprKind::Field { name, .. } => {
                matches!(name.name.as_str(), "is" | "as")
                    // `p.cast[u8]()` on a `ptr[T]`, unless some struct has a field `cast`.
                    || (name.name == "cast" && !self.ck.has_cast_field)
                    || self.ck.generic_method_names.contains(&name.name)
            }
            _ => false,
        }
    }

    /// Checks arguments of a call that cannot be resolved, so their own errors still show.
    pub(crate) fn check_args_loosely(&mut self, args: &[ast::Arg]) {
        for a in args {
            // A closure whose callee is unknown has no expected type to take its parameters
            // from; type them as errors so only the real mistake is reported.
            let expected = match &a.value.kind {
                ExprKind::Closure(c) => {
                    Some(Ty::Fn(vec![Ty::Error; c.params.len()], Box::new(Ty::Error)))
                }
                _ => None,
            };
            self.check_expr(&a.value, expected.as_ref());
        }
    }

    /// `panic(msg)`: stops the program with a message. It has type `!`, so it can end a
    /// handler block or a branch.
    fn check_panic(&mut self, args: &[ast::Arg], span: Span) -> Expr {
        let [arg] = args else {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error(
                    format!("`panic` takes exactly one message, found {}", args.len()),
                    span,
                )
                .with_hint("write `panic(\"what went wrong\")`"),
            );
            return self.error_expr(span);
        };
        if let Some(name) = &arg.name {
            self.check_expr(&arg.value, None);
            self.ck.report(Diagnostic::error(
                "`panic` does not take a named argument",
                name.span,
            ));
            return self.error_expr(span);
        }
        let msg = self.check_expr(&arg.value, Some(&Ty::Str));
        self.expect(&msg, &Ty::Str, None);
        let call = hir::ExprKind::Call(Box::new(hir::Call {
            callee: Callee::Intrinsic(Intrinsic::Panic),
            type_args: Vec::new(),
            args: vec![Arg::Value(msg)],
        }));
        self.mk(call, Ty::Never, span)
    }

    /// `assert(cond)` or `assert(cond, "message")`: panics when `cond` is false. The message
    /// may be named (`msg: ..`). Type `()` (ARCHITECTURE §15).
    fn check_assert(&mut self, args: &[ast::Arg], span: Span) -> Expr {
        let shape_ok = (1..=2).contains(&args.len())
            && args[0].name.is_none()
            && args
                .get(1)
                .is_none_or(|a| a.name.as_ref().is_none_or(|n| n.name == "msg"));
        if !shape_ok {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error(
                    format!(
                        "`assert` takes a condition and an optional message, found {} arguments",
                        args.len()
                    ),
                    span,
                )
                .with_hint("write `assert(x > 0)` or `assert(x > 0, \"x must be positive\")`"),
            );
            return self.error_expr(span);
        }
        let cond = self.check_expr(&args[0].value, Some(&Ty::Bool));
        let cond_ok = self.expect(&cond, &Ty::Bool, None);
        let msg = match args.get(1) {
            Some(a) => {
                let m = self.check_expr(&a.value, Some(&Ty::Str));
                let ok = self.expect(&m, &Ty::Str, None);
                ok.then_some(m)
            }
            None => Some(self.mk(
                hir::ExprKind::Lit(hir::Lit::Str(std::rc::Rc::from("assertion failed"))),
                Ty::Str,
                span,
            )),
        };
        let (true, Some(msg)) = (cond_ok, msg) else {
            return self.error_expr(span);
        };
        self.mk(
            hir::ExprKind::Call(Box::new(hir::Call {
                callee: Callee::Intrinsic(Intrinsic::Assert),
                type_args: Vec::new(),
                args: vec![Arg::Value(cond), Arg::Value(msg)],
            })),
            Ty::Unit,
            span,
        )
    }

    /// `assert_eq(a, b)`: panics unless `a == b`, showing both values. The two sides must have
    /// the same type, which must support `==` (`Eq`); every type can be shown.
    fn check_assert_eq(&mut self, args: &[ast::Arg], span: Span) -> Expr {
        if args.len() != 2 || args.iter().any(|a| a.name.is_some()) {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error(
                    format!(
                        "`assert_eq` takes exactly two values, found {} arguments",
                        args.len()
                    ),
                    span,
                )
                .with_hint("write `assert_eq(actual, expected)`"),
            );
            return self.error_expr(span);
        }
        let mut l = self.check_expr(&args[0].value, None);
        let mut r = self.check_expr(&args[1].value, Some(&l.ty));
        if !self.unify_operands(ast::BinOp::Eq, &mut l, &mut r, span) {
            return self.error_expr(span);
        }
        if !self.supports_eq(&l.ty) {
            let shown = self.show(&l.ty);
            let mut diag = Diagnostic::error(
                format!("`assert_eq` cannot compare values of type `{shown}`"),
                span,
            );
            if let Some(hint) = self.comparison_hint(&l.ty, true) {
                diag = diag.with_hint(hint);
            }
            self.ck.report(diag);
            return self.error_expr(span);
        }
        self.mk(
            hir::ExprKind::Call(Box::new(hir::Call {
                callee: Callee::Intrinsic(Intrinsic::AssertEq),
                type_args: Vec::new(),
                args: vec![Arg::Value(l), Arg::Value(r)],
            })),
            Ty::Unit,
            span,
        )
    }

    /// `compare(a, b) -> int`: -1, 0 or 1 for two values of one ordered type (`<` works on it:
    /// numbers, `str`, `char`, `bool`, enums without payloads, tuples of those, and types with a
    /// user `impl Ord`). Tuples compare lexicographically, which gives tie-breaks:
    /// `compare((b.total, a.name), (a.total, b.name))`.
    fn check_compare(&mut self, args: &[ast::Arg], span: Span) -> Expr {
        if args.len() != 2 || args.iter().any(|a| a.name.is_some()) {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error(
                    format!(
                        "`compare` takes exactly two values, found {} arguments",
                        args.len()
                    ),
                    span,
                )
                .with_hint("write `compare(a, b)`; it returns -1, 0 or 1"),
            );
            return self.error_expr(span);
        }
        let mut l = self.check_expr(&args[0].value, None);
        let mut r = self.check_expr(&args[1].value, Some(&l.ty));
        if !self.unify_operands(ast::BinOp::Lt, &mut l, &mut r, span) {
            return self.error_expr(span);
        }
        if !self.supports_ord(&l.ty) {
            let shown = self.show(&l.ty);
            let mut diag = Diagnostic::error(
                format!("`compare` cannot order values of type `{shown}`"),
                span,
            );
            if let Some(hint) = self.comparison_hint(&l.ty, false) {
                diag = diag.with_hint(hint);
            }
            self.ck.report(diag);
            return self.error_expr(span);
        }
        self.mk(
            hir::ExprKind::Call(Box::new(hir::Call {
                callee: Callee::Intrinsic(Intrinsic::Compare),
                type_args: Vec::new(),
                args: vec![Arg::Value(l), Arg::Value(r)],
            })),
            Ty::INT,
            span,
        )
    }

    /// `wait(seconds)`, `wait_until(cond)` and `wait_real(seconds)`
    /// (DESIGN §14.2). Type `()`. Whether a coroutine is running is a run-time question: any
    /// function can wait.
    fn check_wait(&mut self, name: &str, args: &[ast::Arg], span: Span) -> Expr {
        let (param_ty, intrinsic, what) = match name {
            "wait" => (Ty::Float, Intrinsic::Wait, "a number of seconds"),
            "wait_real" => (Ty::Float, Intrinsic::WaitReal, "a number of seconds"),
            "wait_for" => (
                Ty::Adt(crate::types::SIGNAL_TYPE, Vec::new()),
                Intrinsic::WaitFor,
                "a `Signal`",
            ),
            _ => (
                Ty::Fn(Vec::new(), Box::new(Ty::Bool)),
                Intrinsic::WaitUntil,
                "a condition `fn() -> bool`",
            ),
        };
        if args.len() != 1 || args[0].name.is_some() {
            self.check_args_loosely(args);
            self.ck.report(Diagnostic::error(
                format!("`{name}` takes exactly one argument: {what}"),
                span,
            ));
            return self.error_expr(span);
        }
        let arg = self.check_expr(&args[0].value, Some(&param_ty));
        if !self.expect(&arg, &param_ty, None) {
            return self.error_expr(span);
        }
        self.mk(
            hir::ExprKind::Call(Box::new(hir::Call {
                callee: Callee::Intrinsic(intrinsic),
                type_args: Vec::new(),
                args: vec![Arg::Value(arg)],
            })),
            Ty::Unit,
            span,
        )
    }

    /// `task.tick(dt)`: the scheduler of the coroutines (DESIGN §14.2). `task` needs no import;
    /// a local, a module-level value or an imported module called `task` takes precedence.
    fn check_task_member(&mut self, name: &ast::Ident, args: &[ast::Arg], span: Span) -> Expr {
        if name.name == "run" && self.ck.host.is_web() {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error("thread tasks are not available in a web build", name.span)
                    .with_hint("a page has one thread: use `go` for a coroutine, which `wait`s without blocking the page"),
            );
            return self.error_expr(span);
        }
        if name.name == "run" {
            return self.check_task_run(args, span);
        }
        if name.name == "select" {
            return self.check_task_select(args, span);
        }
        if name.name != "tick" {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error(format!("`task` has no function `{}`", name.name), name.span)
                    .with_hint("`task.tick(dt)` resumes the coroutines, `task.run(f)` starts a thread task and `task.select(channels)` waits on several channels; they are the only three"),
            );
            return self.error_expr(span);
        }
        if args.len() != 1 || args[0].name.is_some() {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error(
                    "`task.tick` takes exactly one argument: `dt` in seconds",
                    span,
                )
                .with_hint("write `task.tick(1.0 / 60.0)`"),
            );
            return self.error_expr(span);
        }
        // On the web every piece of code that runs after start-up is in a coroutine (`main` and
        // the script are), and a coroutine cannot tick: it is refused wherever it is written.
        if self.ck.host.is_web() {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error(
                    "`task.tick` is not available in a web build: the page ticks the coroutines itself",
                    span,
                )
                .with_hint("`wait(seconds)` in `main` lets the other coroutines run"),
            );
            return self.error_expr(span);
        }
        let arg = self.check_expr(&args[0].value, Some(&Ty::Float));
        if !self.expect(&arg, &Ty::Float, None) {
            return self.error_expr(span);
        }
        self.mk(
            hir::ExprKind::Call(Box::new(hir::Call {
                callee: Callee::Intrinsic(Intrinsic::TaskTick),
                type_args: Vec::new(),
                args: vec![Arg::Value(arg)],
            })),
            Ty::Unit,
            span,
        )
    }

    /// `task.select(chans, timeout: seconds)` (`chans:` may be named; the timeout may also be the
    /// second positional argument): waits until one of the channels of the list has
    /// a value or is closed and empty, and gives `some((index, value))` for the first one that
    /// does (`value` is `none` for a closed channel). Without a timeout it waits for ever; with
    /// one, it gives `none` when the time is up, and `timeout: 0` never waits (a `default` arm).
    fn check_task_select(&mut self, args: &[ast::Arg], span: Span) -> Expr {
        let mut list_arg = None;
        let mut timeout_arg = None;
        let mut bad = false;
        for (i, a) in args.iter().enumerate() {
            match &a.name {
                None if i == 0 => list_arg = Some(a),
                Some(n) if n.name == "chans" && i == 0 => list_arg = Some(a),
                None if i == 1 && timeout_arg.is_none() => timeout_arg = Some(a),
                Some(n) if n.name == "timeout" && timeout_arg.is_none() => timeout_arg = Some(a),
                _ => bad = true,
            }
        }
        let (false, Some(list_arg)) = (bad, list_arg) else {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error(
                    "`task.select` takes a list of channels and, optionally, `timeout:` in seconds",
                    span,
                )
                .with_hint("write `task.select([a, b])` or `task.select([a, b], timeout: 0.5)`"),
            );
            return self.error_expr(span);
        };
        let elem = self.infer.fresh(crate::infer::VarKind::General);
        let chan = Ty::Adt(crate::types::CHANNEL_TYPE, vec![elem.clone()]);
        let list_ty = Ty::List(Box::new(chan));
        let list = self.check_expr(&list_arg.value, Some(&list_ty));
        let reason = Some((
            list_arg.value.span,
            "`task.select` takes a list of channels that carry the same type".to_string(),
        ));
        let mut ok = self.expect(&list, &list_ty, reason);
        let timeout = match timeout_arg {
            Some(a) => {
                let t = self.check_expr(&a.value, Some(&Ty::Float));
                ok &= self.expect(&t, &Ty::Float, None);
                t
            }
            None => self.mk(
                hir::ExprKind::Lit(hir::Lit::Float(f64::INFINITY)),
                Ty::Float,
                span,
            ),
        };
        if !ok {
            return self.error_expr(span);
        }
        let item = Ty::Tuple(vec![Ty::INT, Ty::Option(Box::new(elem))]);
        self.mk(
            hir::ExprKind::Call(Box::new(hir::Call {
                callee: Callee::builtin(hir::Builtin::ChannelSelect),
                type_args: Vec::new(),
                args: vec![Arg::Value(list), Arg::Value(timeout)],
            })),
            Ty::Option(Box::new(item)),
            span,
        )
    }

    /// `task.run(f)` (DESIGN §14.1): starts `f`, a function without parameters, on another thread
    /// and gives its `Task[T]`, `T` being what `f` returns.
    ///
    /// The closure is the visible boundary of the copy (Q2): what it captures and what it returns
    /// are copied implicitly, so each must be sendable (`crate::sendable`). What the function
    /// refers to is kept for the module-state rule (`Checker::check_task_state`).
    fn check_task_run(&mut self, args: &[ast::Arg], span: Span) -> Expr {
        if args.len() != 1 || args[0].name.is_some() {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error(
                    "`task.run` takes exactly one argument: the function to run",
                    span,
                )
                .with_hint(
                    "write `task.run(fn() { ... })`; give the task its data by capturing it",
                ),
            );
            return self.error_expr(span);
        }
        let ret = self.infer.fresh(crate::infer::VarKind::General);
        let want = Ty::Fn(Vec::new(), Box::new(ret.clone()));
        let mark = self.deps_mark();
        let ob_mark = self.obligations.len();
        let arg = self.check_expr(&args[0].value, Some(&want));
        let reason = Some((
            args[0].value.span,
            "`task.run` takes a function without parameters".to_string(),
        ));
        if !self.expect(&arg, &want, reason) {
            return self.error_expr(span);
        }
        // A closure written here, or held in a `let` that was initialised with one, is seen:
        // its captures are known. Any other function value (a parameter, a field, the result
        // of a call) is not seen, so its captures are copied at run time without the checks
        // below.
        let closure = self.note_thread_boundary(&arg);
        let seen = match &arg.kind {
            hir::ExprKind::Closure(c) => Some(c.f),
            hir::ExprKind::Read(p) if p.path.is_empty() => match &p.anchor {
                hir::Anchor::Local(l) => self.closure_lets.get(&(self.frame_id, *l)).copied(),
                _ => None,
            },
            _ => None,
        };
        if let Some(f) = seen {
            self.task_closures.push((f, arg.span));
        }
        self.note_task_site(closure, mark, ob_mark, span);
        self.require_sendable(&ret, crate::sendable::SendOrigin::Result, arg.span);
        self.mk(
            hir::ExprKind::Call(Box::new(hir::Call {
                callee: Callee::Intrinsic(Intrinsic::TaskRun),
                type_args: Vec::new(),
                args: vec![Arg::Value(arg)],
            })),
            Ty::Adt(crate::types::TASK_TYPE, vec![ret]),
            span,
        )
    }

    /// `go call(args)`: starts a coroutine and gives its `Coroutine[T]` handle, `T` being what
    /// the call returns. The call must go through a function, a function value, an interface
    /// method or a host function, and cannot be a method that takes `mut self` (the receiver
    /// would have to be written back into the caller's variable while the coroutine runs).
    pub(crate) fn check_go(&mut self, call: &ast::Expr, span: Span) -> Expr {
        match self.check_go_call(call, span) {
            Some(inner) => {
                let ty = Ty::Adt(crate::types::COROUTINE_TYPE, vec![inner.ty.clone()]);
                self.mk(hir::ExprKind::Go(Box::new(inner)), ty, span)
            }
            None => self.error_expr(span),
        }
    }

    /// `group.go(call(args))` on a `CoGroup`: like `go call(args)`, and the coroutine belongs to
    /// the group. The single argument must be a call expression.
    pub(crate) fn check_group_go(&mut self, group: Expr, args: &[ast::Arg], span: Span) -> Expr {
        let call = match args {
            [a] if a.name.is_none() && matches!(a.value.kind, ExprKind::Call { .. }) => &a.value,
            _ => {
                self.check_args_loosely(args);
                let (what, at) = match args {
                    [a] if a.name.is_none() => ("a value that is not a call", a.value.span),
                    _ => ("the wrong number of arguments", span),
                };
                self.ck.report(
                    Diagnostic::error(
                        format!("`go` on a `CoGroup` needs a call to start, but got {what}"),
                        at,
                    )
                    .with_hint(
                        "pass the call itself, not its result: `group.go(worker(1))`; to run a block of code, wrap it in a closure and call it: `group.go((fn() { .. })())`",
                    ),
                );
                return self.error_expr(span);
            }
        };
        match self.check_go_call(call, span) {
            Some(inner) => {
                let ty = Ty::Adt(crate::types::COROUTINE_TYPE, vec![inner.ty.clone()]);
                self.mk(
                    hir::ExprKind::GoIn(Box::new(group), Box::new(inner)),
                    ty,
                    span,
                )
            }
            None => self.error_expr(span),
        }
    }

    /// The checked call of a `go` (or `group.go(..)`), or `None` after reporting why not.
    fn check_go_call(&mut self, call: &ast::Expr, span: Span) -> Option<Expr> {
        if !matches!(call.kind, ExprKind::Call { .. }) {
            self.check_expr(call, None);
            return None;
        }
        let inner = self.check_expr(call, None);
        let ok = match &inner.kind {
            hir::ExprKind::Call(c) => {
                matches!(
                    c.callee,
                    Callee::Fn(_)
                        | Callee::Value
                        | Callee::Bound { .. }
                        | Callee::Dyn { .. }
                        | Callee::Host(_)
                        // `go math.sin(x)`: an operation of the VM made of a host call.
                        | Callee::Intrinsic(Intrinsic::Math(_))
                ) && c.args.iter().all(|a| matches!(a, Arg::Value(_)))
            }
            hir::ExprKind::Error => return None,
            _ => false,
        };
        if !ok {
            if inner.ty != Ty::Error {
                self.ck.report(
                    Diagnostic::error("`go` cannot start this call", call.span).with_hint(
                        "`go` needs a call of a function, a closure or a method; a method that mutates a struct through `mut self` cannot run on its own, so call it inside a closure",
                    ),
                );
            }
            return None;
        }
        let _ = span;
        // The coroutine runs after this call returns, so it cannot be handed a lent buffer.
        if let hir::ExprKind::Call(c) = &inner.kind {
            for a in &c.args {
                if let Arg::Value(v) = a {
                    let ty = self.infer.resolve(&v.ty);
                    if let Some(hit) = self.ck.is_lent_ty(&ty) {
                        self.ck
                            .report_lent(&crate::lent::LentSite::Go, &hit, v.span);
                        return None;
                    }
                }
            }
        }
        Some(inner)
    }

    fn check_print(&mut self, args: &[ast::Arg], span: Span) -> Expr {
        if args.len() != 1 || args[0].name.is_some() {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error(
                    format!("`print` takes exactly one argument, found {}", args.len()),
                    span,
                )
                .with_hint(
                    "to print several values, use string interpolation: `print(\"{a} {b}\")`",
                ),
            );
            return self.error_expr(span);
        }
        let value = self.check_expr(&args[0].value, None);
        let ty = self.default_ty(&value.ty);
        if !matches!(
            ty,
            Ty::Int(_)
                | Ty::Float
                | Ty::F32
                | Ty::Bool
                | Ty::Char
                | Ty::Str
                | Ty::Bytes
                | Ty::Unit
                | Ty::Error
                | Ty::Tuple(_)
                | Ty::Adt(..)
                | Ty::Dyn(..)
                | Ty::Param(..)
                | Ty::List(_)
                | Ty::Map(..)
                | Ty::Set(_)
                | Ty::Option(_)
                | Ty::Fn(..)
                | Ty::Range(_)
                | Ty::Ptr(_)
        ) {
            let shown = self.show(&ty);
            self.ck.report(Diagnostic::error(
                format!("a value of type `{shown}` cannot be printed"),
                value.span,
            ));
            return self.error_expr(span);
        }
        let value = match &ty {
            Ty::Adt(id, _) if crate::types::is_slice_type(*id) => self.show_slice(value),
            _ => value,
        };
        self.mk(
            hir::ExprKind::Call(Box::new(hir::Call {
                callee: Callee::Intrinsic(Intrinsic::Print),
                type_args: Vec::new(),
                args: vec![Arg::Value(value)],
            })),
            Ty::Unit,
            span,
        )
    }

    /// A struct whose fields are all plain values (numbers, text, bool, char): a copy of it
    /// shares nothing with the original, so a change to the copy cannot reach the caller.
    fn is_plain_struct(&self, ty: &Ty) -> bool {
        let Ty::Adt(id, _) = self.infer.shallow(ty) else {
            return false;
        };
        let def = &self.ck.types[id.0 as usize];
        !def.is_class()
            && !def.is_enum()
            && !def.is_interface()
            && def.fields().iter().all(|f| {
                matches!(
                    f.ty,
                    Ty::Int(_) | Ty::Float | Ty::F32 | Ty::Bool | Ty::Char | Ty::Str | Ty::Bytes
                )
            })
    }

    /// For a call with too many arguments to `m.f` where `m` also has `f_with`: the help that
    /// names it and its parameters (`log.debug(msg, fields)` wants `log.debug_with`).
    fn with_variant_hint(
        &self,
        f: FnId,
        name: &str,
        params: usize,
        args: &[ast::Arg],
    ) -> Option<String> {
        let info = &self.ck.fns[f.0 as usize];
        if info.self_ty.is_some()
            || info.module == self.ck.cur_mod
            || args.iter().filter(|a| a.name.is_none()).count() <= params
        {
            return None;
        }
        let module = &self.ck.mods[info.module.0 as usize];
        let with = format!("{name}_with");
        let ValueRef::Fn(g) = module.exports.values.get(&with)?.target else {
            return None;
        };
        let listed: Vec<&str> = self.ck.fns[g.0 as usize]
            .params
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        let short = module.name.rsplit('.').next().unwrap_or(&module.name);
        Some(format!(
            "`{short}.{name}` takes no more than {params}; `{short}.{with}({})` takes the rest",
            listed.join(", ")
        ))
    }

    pub(crate) fn check_fn_call(&mut self, f: FnId, args: &[ast::Arg], span: Span) -> Expr {
        self.check_fn_call_with(f, None, None, args, span)
    }

    /// A call of a function. `explicit` gives the type arguments written at the call
    /// (`max[f32](a, b)`), `owner` the type written before a static function
    /// (`Pair[int, str].new(..)`); anything not given is inferred (DESIGN §5.4).
    pub(crate) fn check_fn_call_with(
        &mut self,
        f: FnId,
        explicit: Option<Vec<Ty>>,
        owner: Option<Ty>,
        args: &[ast::Arg],
        span: Span,
    ) -> Expr {
        self.add_dep(Dep::Fn(f), span);
        let info = Rc::clone(&self.ck.fns[f.0 as usize]);
        if info.is_poisoned() {
            self.check_args_loosely(args);
            return self.error_expr(span);
        }
        if let Some(host) = &info.host {
            let module = &self.ck.mods[info.module.0 as usize];
            // A function of a named module reads as it is written: `fs.read`.
            let shown = if module.kind == crate::modules::ModKind::Host {
                let short = module.name.rsplit('.').next().unwrap_or(&module.name);
                format!("{short}.{}", info.name)
            } else {
                info.name.clone()
            };
            self.check_host_capability(&shown, host, span);
            if host.positional
                && let Some(named) = args.iter().find(|a| a.name.is_some())
            {
                self.check_args_loosely(args);
                self.ck.report(
                    Diagnostic::error(
                        format!("`{}` takes positional arguments only", info.name),
                        named.value.span,
                    )
                    .with_hint("a host function registered as a closure has unnamed parameters"),
                );
                return self.error_expr_typed(span, info.ret.clone());
            }
        }
        let outer = info.generics.len() - self.own_generic_count(f);
        let Some((type_args, map)) =
            self.instantiate(&info.generics, outer, explicit, &info.name, span)
        else {
            self.check_args_loosely(args);
            return self.error_expr(span);
        };
        if let (Some(owner), Some(self_ty)) = (&owner, &info.self_ty) {
            let _ = self.infer.unify(&self_ty.subst(&map), owner);
        }
        let subst_params: Vec<ParamInfo<'_>>;
        let params: &[ParamInfo<'_>] = if map.is_empty() {
            &info.params
        } else {
            subst_params = info
                .params
                .iter()
                .map(|p| ParamInfo {
                    name: p.name.clone(),
                    ty: p.ty.subst(&map),
                    span: p.span,
                    default: p.default,
                    mutable: p.mutable,
                    module: p.module,
                })
                .collect();
            &subst_params
        };
        let ret = info.ret.subst(&map);
        self.too_many_hint = self.with_variant_hint(f, &info.name, params.len(), args);
        let scope: Vec<(String, Ty)> = info
            .generics
            .iter()
            .map(|g| g.name.clone())
            .zip(type_args.iter().cloned())
            .collect();
        let saved_scope = std::mem::replace(&mut self.default_scope, scope);
        let bound = self.bind_args(&info.name, params, args, span, 0);
        self.default_scope = saved_scope;
        self.too_many_hint = None;
        let Some(bound) = bound else {
            return self.error_expr_typed(span, ret);
        };
        for (param, arg) in params.iter().zip(&bound) {
            if param.mutable
                && let hir::ExprKind::Read(place) = &arg.expr.kind
                && let hir::Anchor::Local(l) = place.anchor
                && place.path.is_empty()
                && self.is_plain_struct(&place.ty)
            {
                self.passed_to_mut_param
                    .insert((self.frame_id, l), (info.name.clone(), arg.expr.span));
            }
        }
        let callee = match &info.host {
            // `@op(name)`: the operation itself, not a call of the host function. An editor
            // still sees a call of the function (hover and go to definition on its name).
            Some(HostFnInfo {
                op: Some(op), id, ..
            }) => {
                if let Some(facts) = self.ck.facts.as_mut() {
                    facts.push(crate::insight::RawFact {
                        span,
                        ty: ret.clone(),
                        target: crate::insight::Target::Call(Callee::Host(*id)),
                    });
                }
                Callee::Intrinsic(Intrinsic::Math(*op))
            }
            Some(host) => Callee::Host(host.id),
            None => Callee::Fn(f),
        };
        self.finish_call(callee, None, bound, ret, type_args, span)
    }

    /// Reports a use of a host item whose capability the host did not grant.
    pub(crate) fn check_host_capability(
        &mut self,
        name: &str,
        host: &crate::checker::HostFnInfo,
        span: Span,
    ) {
        if let Some(cap) = &host.requires
            && !self.ck.host.is_granted(cap)
        {
            self.ck.report(
                Diagnostic::error(
                    format!("`{name}` needs the `{cap}` capability, which this host did not grant"),
                    span,
                )
                .with_hint(format!(
                    "the host grants it with `VmBuilder::allow(Cap::{})`",
                    capitalised(cap)
                )),
            );
        }
    }

    /// How many type parameters function `f` declares itself (not counting its `impl`'s).
    pub(crate) fn own_generic_count(&self, f: FnId) -> usize {
        let info = &self.ck.fns[f.0 as usize];
        match info.decl {
            Some(d) => d.generics.len().min(info.generics.len()),
            None => 0,
        }
    }

    /// Fresh inference variables for `generics`, the substitution that maps each parameter to
    /// its variable, and the requirements the parameters' bounds make. The first `skip`
    /// parameters belong to the enclosing `impl` and are never given explicitly. `None` after
    /// reporting a wrong number of explicit type arguments.
    pub(crate) fn instantiate(
        &mut self,
        generics: &[GenericParamInfo],
        skip: usize,
        explicit: Option<Vec<Ty>>,
        func: &str,
        span: Span,
    ) -> Option<Instance> {
        let skip = skip.min(generics.len());
        let vars: Vec<Ty> = generics
            .iter()
            .map(|_| self.fresh_var(VarKind::General))
            .collect();
        if let Some(given) = explicit {
            let own = generics.len() - skip;
            if given.len() != own {
                let plural = if own == 1 { "" } else { "s" };
                self.ck.report(
                    Diagnostic::error(
                        format!(
                            "`{func}` takes {own} type argument{plural}, found {}",
                            given.len()
                        ),
                        span,
                    )
                    .with_hint(if own == 0 {
                        format!("`{func}` is not generic")
                    } else {
                        let names: Vec<&str> =
                            generics[skip..].iter().map(|g| g.name.as_str()).collect();
                        format!("its type parameters are: {}", names.join(", "))
                    }),
                );
                return None;
            }
            for (var, ty) in vars[skip..].iter().zip(&given) {
                let _ = self.infer.unify(var, ty);
            }
        }
        let map = Checker::param_map(generics, &vars);
        for g in generics {
            for b in g.bounds.iter().filter(|b| !b.implied) {
                if !b.args.is_empty() {
                    self.bounds_open.push(self.obligations.len());
                }
                self.obligations.push(Obligation {
                    ty: g.ty().subst(&map),
                    iface: b.iface,
                    args: b.args.iter().map(|a| a.subst(&map)).collect(),
                    span,
                    origin: Origin::Bound {
                        param: g.name.clone(),
                        func: func.to_string(),
                        bound_span: b.span,
                        // The bound's right-hand type is a type parameter of the function
                        // (`T: Mul[U, T]`): generic code finds the impl by the run-time type
                        // of the right value, which for a narrow integer carries no width.
                        dyn_rhs: b.args.first().is_some_and(|a| matches!(a, Ty::Param(..))),
                    },
                });
            }
        }
        if !generics.is_empty() {
            self.generic_calls.push(GenericCall {
                args: vars.clone(),
                names: generics.iter().map(|g| g.name.clone()).collect(),
                skip,
                func: func.to_string(),
                span,
            });
        }
        Some((vars, map))
    }

    /// The type arguments written in `f[int, str]`.
    pub(crate) fn explicit_type_args(&mut self, args: &[ast::IndexArg]) -> Option<Vec<Ty>> {
        let mut out = Vec::new();
        let mut ok = true;
        for a in args {
            let texpr = match a {
                ast::IndexArg::Type(t) => Some(t.clone()),
                ast::IndexArg::Expr(e) => crate::collections::expr_as_type(e),
            };
            match texpr {
                Some(t) => {
                    let ty = self.resolve_type_infer(&t);
                    ok &= !ty.is_error();
                    out.push(ty);
                }
                None => {
                    if let ast::IndexArg::Expr(e) = a {
                        self.ck
                            .report(Diagnostic::error("expected a type here", e.span));
                    }
                    ok = false;
                }
            }
        }
        ok.then_some(out)
    }

    /// `max[f32](a, b)` and `x.map[int](..)`: a call with explicit type arguments. The `[..]`
    /// parses like an index; it is instantiation when `base` names a generic function or
    /// method (DESIGN §3.5).
    fn check_instantiated_call(
        &mut self,
        base: &ast::Expr,
        type_args: &[ast::IndexArg],
        args: &[ast::Arg],
        span: Span,
    ) -> Expr {
        if let ExprKind::Ident(id) = &base.kind
            && matches!(id.name.as_str(), "size_of" | "align_of")
            && self.lookup_local(&id.name).is_none()
            && self.lookup_fn(&id.name).is_none()
        {
            return self.check_size_of(id, type_args, args, span);
        }
        let qualified = self.qualified(base);
        let ident = match &base.kind {
            ExprKind::Ident(id) => Some(id),
            _ => qualified.as_ref(),
        };
        match &base.kind {
            _ if ident.is_some_and(|id| self.lookup_local(&id.name).is_none()) => {
                let id = ident.expect("checked above");
                if let Some(f) = self.lookup_fn(&id.name) {
                    let Some(explicit) = self.explicit_type_args(type_args) else {
                        self.check_args_loosely(args);
                        return self.error_expr(span);
                    };
                    return self.check_fn_call_with(f, Some(explicit), None, args, span);
                }
                self.check_args_loosely(args);
                let hint = if self.ck.values.contains_key(&id.name)
                    || self.ck.type_by_name(&id.name).is_some()
                {
                    format!("`{}` is not a generic function", id.name)
                } else {
                    format!("unknown function `{}`", id.name)
                };
                self.ck.report(
                    Diagnostic::error(format!("`{}[..]` cannot be called", id.name), base.span)
                        .with_hint(hint),
                );
                self.error_expr(span)
            }
            ExprKind::Field { base: recv, name } => {
                let Some(explicit) = self.explicit_type_args(type_args) else {
                    self.check_args_loosely(args);
                    return self.error_expr(span);
                };
                self.check_member_call(recv, name, Some(explicit), args, span)
            }
            _ => {
                self.check_args_loosely(args);
                self.unsupported("calling anything but a named function", base.span)
            }
        }
    }

    /// The place a `mut self` method changes: `recv` must be a variable or a part of one, and
    /// that variable must be mutable.
    pub(crate) fn receiver_place(&mut self, recv: Expr, method: &str, span: Span) -> Option<Place> {
        match recv.kind {
            hir::ExprKind::Error => None,
            hir::ExprKind::Read(place) => self
                .require_mutable(&place, span, Action::Call(method))
                .then_some(*place),
            _ => {
                self.ck.report(
                    Diagnostic::error(
                        format!("`{method}` changes its receiver, so it needs a variable, not a temporary value"),
                        span,
                    )
                    .with_hint("store the value in a `let mut` binding first, then call the method on it"),
                );
                None
            }
        }
    }

    pub(crate) fn error_expr_typed(&self, span: Span, ty: Ty) -> Expr {
        self.mk(hir::ExprKind::Error, ty, span)
    }

    /// Matches arguments to parameters; `None` after reporting a problem.
    pub(crate) fn bind_args(
        &mut self,
        fname: &str,
        params: &[ParamInfo<'_>],
        args: &[ast::Arg],
        span: Span,
        first_source: usize,
    ) -> Option<Vec<Bound>> {
        // What the caller set for this call's defaults; the calls among the arguments see
        // none of it (a call that does not set its own would otherwise read this one's).
        let default_scope = std::mem::take(&mut self.default_scope);
        let mut slots: Vec<Option<Bound>> = params.iter().map(|_| None).collect();
        let mut pending: Vec<(usize, usize)> = Vec::new();
        let mut ok = true;
        let mut next_positional = 0;
        let mut seen_named = false;
        let mut too_many_reported = false;
        for (source, arg) in args.iter().enumerate() {
            let target = match &arg.name {
                Some(n) => {
                    seen_named = true;
                    match params.iter().position(|p| p.name == n.name) {
                        Some(i) => Some(i),
                        None => {
                            let names: Vec<&str> = params.iter().map(|p| p.name.as_str()).collect();
                            let mut diag = Diagnostic::error(
                                format!("`{fname}` has no parameter named `{}`", n.name),
                                n.span,
                            );
                            diag = diag.with_hint(if names.is_empty() {
                                format!("`{fname}` takes no arguments")
                            } else {
                                format!("its parameters are: {}", names.join(", "))
                            });
                            self.ck.report(diag);
                            ok = false;
                            None
                        }
                    }
                }
                None => {
                    if seen_named {
                        self.ck.report(
                            Diagnostic::error(
                                "a positional argument cannot follow a named argument",
                                arg.value.span,
                            )
                            .with_hint("put positional arguments first"),
                        );
                        ok = false;
                        self.check_expr(&arg.value, None);
                        continue;
                    }
                    let i = next_positional;
                    next_positional += 1;
                    if i < params.len() {
                        Some(i)
                    } else {
                        if !too_many_reported {
                            let plural = if params.len() == 1 { "" } else { "s" };
                            let mut diag = Diagnostic::error(
                                format!(
                                    "too many arguments: `{fname}` takes {} argument{plural}, found {}",
                                    params.len(),
                                    args.iter().filter(|a| a.name.is_none()).count()
                                ),
                                arg.value.span,
                            )
                            .with_label(span, format!("in this call to `{fname}`"));
                            if let Some(hint) = self.too_many_hint.take() {
                                diag = diag.with_hint(hint);
                            }
                            self.ck.report(diag);
                            too_many_reported = true;
                        }
                        ok = false;
                        None
                    }
                }
            };
            let Some(i) = target else {
                self.check_expr(&arg.value, None);
                continue;
            };
            pending.push((source, i));
        }
        // Arguments are checked left to right, except that closures wait for the others, so
        // the types the other arguments fix (`xs` before `fn(x) => ..`) reach the closure's
        // parameters whatever the order they are written in (DESIGN §5.4).
        let is_closure = |source: usize| matches!(&args[source].value.kind, ExprKind::Closure(_));
        pending.sort_by_key(|&(source, _)| (is_closure(source), source));
        let mut bounds_tried = false;
        for (source, i) in pending {
            // What the other arguments fixed reaches the closures through the bounds too:
            // `fn apply[T, S: Spans[T]](s: S, f: fn(T) -> str)` knows `T` from `s` before `f`.
            if !bounds_tried && is_closure(source) {
                bounds_tried = true;
                self.infer_from_bounds();
            }
            let arg = &args[source];
            let param = &params[i];
            let expr = self.check_expr(&arg.value, Some(&param.ty));
            if let Some(vec_name) = fname.strip_prefix("std.vec.")
                && crate::checker::is_vec_name(vec_name)
                && let Ty::Adt(id, _) = self.infer.shallow(&expr.ty)
                && crate::checker::is_vec_name(self.ck.types[id.0 as usize].display_name().as_ref())
                && matches!(param.ty, Ty::Float | Ty::Int(_))
            {
                let given = self.ck.types[id.0 as usize].display_name().to_string();
                let method = if given.starts_with('i') {
                    "to_vec"
                } else {
                    "to_ivec"
                };
                self.ck.report(
                    Diagnostic::error(
                        format!("`{vec_name}` takes its components, not a `{given}`"),
                        arg.value.span,
                    )
                    .with_hint(format!(
                        "there are no conversion constructors: write `v.{method}()` to convert a `{given}`"
                    )),
                );
                ok = false;
                continue;
            }
            let reason = Some((
                param.span,
                format!(
                    "parameter `{}` is declared `{}` here",
                    param.name,
                    self.show(&param.ty)
                ),
            ));
            self.expect(&expr, &param.ty, reason);
            if slots[i].is_some() {
                self.ck.report(Diagnostic::error(
                    format!("the parameter `{}` is given more than once", param.name),
                    arg.value.span,
                ));
                ok = false;
            } else {
                slots[i] = Some(Bound {
                    expr,
                    source: Some(first_source + source),
                });
            }
        }
        let mut bound = Vec::new();
        let mut missing: Vec<&ParamInfo<'_>> = Vec::new();
        for (param, slot) in params.iter().zip(slots) {
            match (slot, param.default) {
                (Some(b), _) => bound.push(b),
                (None, Some(default)) => {
                    let expr = self.check_default_at_call(
                        default,
                        &param.ty,
                        span,
                        param.module,
                        &default_scope,
                    );
                    bound.push(Bound { expr, source: None });
                }
                (None, None) => missing.push(param),
            }
        }
        if !missing.is_empty() && ok {
            let names: Vec<String> = missing.iter().map(|p| format!("`{}`", p.name)).collect();
            let plural = if missing.len() == 1 { "" } else { "s" };
            let mut diag = Diagnostic::error(
                format!(
                    "missing argument{plural} for {} in the call to `{fname}`",
                    names.join(", ")
                ),
                span,
            );
            for p in &missing {
                diag = diag.with_label(p.span, format!("parameter `{}` is declared here", p.name));
            }
            if let Some(vec_name) = fname.strip_prefix("std.vec.")
                && crate::checker::is_vec_name(vec_name)
                && missing.len() + 1 == params.len()
            {
                let n: usize = vec_name
                    .chars()
                    .last()
                    .and_then(|c| c.to_digit(10))
                    .unwrap_or(2) as usize;
                let list = vec!["7"; n].join(", ");
                diag = diag.with_hint(format!(
                    "there is no splat constructor: write every component, for example `{vec_name}({list})`"
                ));
            }
            self.ck.report(diag);
            ok = false;
        }
        ok.then_some(bound)
    }

    /// Builds the call from matched arguments (and the receiver of a method call).
    pub(crate) fn finish_call(
        &mut self,
        callee: Callee,
        receiver: Option<Receiver>,
        mut bound: Vec<Bound>,
        ret: Ty,
        type_args: Vec<Ty>,
        span: Span,
    ) -> Expr {
        self.infer_from_bounds();
        let mut place = None;
        match receiver {
            Some(Receiver::Value(expr)) => bound.insert(
                0,
                Bound {
                    expr,
                    source: Some(0),
                },
            ),
            Some(Receiver::Place(p)) => place = Some(p),
            None => {}
        }
        let (values, lets, temps) = self.order_args(bound);
        let mut args: Vec<Arg> = place.into_iter().map(Arg::Place).collect();
        args.extend(values.into_iter().map(Arg::Value));
        let call = hir::ExprKind::Call(Box::new(hir::Call {
            callee,
            type_args,
            args,
        }));
        let call = self.mk(call, ret, span);
        self.wrap_hoisted(call, lets, temps, span)
    }

    /// Puts matched arguments in evaluation order. Arguments run in source order, then
    /// defaults in parameter order (ARCHITECTURE §6); when that differs from parameter order
    /// and more than one of them has an effect, they are evaluated into temporaries first.
    /// Returns the argument expressions in parameter order and the statements that fill the
    /// temporaries (with the locals they declare).
    pub(crate) fn order_args(&mut self, bound: Vec<Bound>) -> (Vec<Expr>, Vec<Stmt>, Vec<LocalId>) {
        // Fast path: when explicit arguments are already in strictly increasing source order and
        // precede all defaults, evaluation order equals parameter order and no hoisting is needed.
        let mut in_order = true;
        let mut seen_default = false;
        let mut prev_source: Option<usize> = None;
        for b in &bound {
            match b.source {
                Some(s) => {
                    if seen_default || prev_source.is_some_and(|p| p >= s) {
                        in_order = false;
                        break;
                    }
                    prev_source = Some(s);
                }
                None => {
                    seen_default = true;
                }
            }
        }
        if in_order {
            return (
                bound.into_iter().map(|b| b.expr).collect(),
                Vec::new(),
                Vec::new(),
            );
        }
        // The evaluation rank each argument should have.
        let explicit = bound.iter().filter(|b| b.source.is_some()).count();
        let mut default_rank = explicit;
        let ranks: Vec<usize> = bound
            .iter()
            .map(|b| match b.source {
                Some(_) => bound
                    .iter()
                    .filter(|o| matches!((o.source, b.source), (Some(x), Some(y)) if x < y))
                    .count(),
                None => {
                    default_rank += 1;
                    default_rank - 1
                }
            })
            .collect();
        let effectful: Vec<usize> = (0..bound.len())
            .filter(|&i| !is_pure(&bound[i].expr))
            .collect();
        let needs_hoist = effectful.windows(2).any(|w| ranks[w[0]] > ranks[w[1]]);

        let mut lets = Vec::new();
        let mut temps = Vec::new();
        let mut order: Vec<usize> = (0..bound.len()).collect();
        order.sort_by_key(|&i| ranks[i]);
        let mut slots: Vec<Option<Expr>> = bound.into_iter().map(|b| Some(b.expr)).collect();
        if needs_hoist {
            for i in order {
                let Some(expr) = slots[i].take() else {
                    continue;
                };
                if is_pure(&expr) {
                    slots[i] = Some(expr);
                    continue;
                }
                let (ty, espan) = (expr.ty.clone(), expr.span);
                let local = self.declare_temp(ty.clone(), espan);
                temps.push(local);
                lets.push(Stmt {
                    span: espan,
                    kind: StmtKind::Let { local, init: expr },
                });
                let place = hir::Place {
                    anchor: hir::Anchor::Local(local),
                    path: Vec::new(),
                    ty: ty.clone(),
                    display: "<argument>".to_string(),
                };
                slots[i] = Some(self.mk(hir::ExprKind::Read(Box::new(place)), ty, espan));
            }
        }
        (slots.into_iter().flatten().collect(), lets, temps)
    }

    /// Wraps `value` in a block that first runs the hoisting statements, if there are any.
    pub(crate) fn wrap_hoisted(
        &mut self,
        value: Expr,
        lets: Vec<Stmt>,
        temps: Vec<LocalId>,
        span: Span,
    ) -> Expr {
        if lets.is_empty() {
            return value;
        }
        let ty = value.ty.clone();
        let block = Block {
            locals: temps,
            stmts: lets,
            tail: Some(Box::new(value)),
            ty: ty.clone(),
            span,
        };
        self.mk(hir::ExprKind::Block(Box::new(block)), ty, span)
    }
}

/// `fs` as `Fs`, for the name of a capability in a hint.
fn capitalised(cap: &str) -> String {
    let mut chars = cap.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// A parameter with its type's type parameters replaced.
pub(crate) fn subst_param<'a>(mut p: ParamInfo<'a>, map: &[(ParamId, Ty)]) -> ParamInfo<'a> {
    p.ty = p.ty.subst(map);
    p
}

/// The receiver of a method call.
pub(crate) enum Receiver {
    /// `self`: read-only, passed by value.
    Value(Expr),
    /// `mut self`: a place the method changes in place.
    Place(Place),
}

/// Whether `e` is a literal, which can be evaluated at any time. Everything else (even a
/// plain variable read, which an earlier argument could change) keeps its place.
fn is_pure(e: &Expr) -> bool {
    matches!(e.kind, hir::ExprKind::Lit(_))
}
