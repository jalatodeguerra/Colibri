//! Calls: the window of consecutive argument registers, intrinsics.

use std::rc::Rc;

use colibri_check::hir::{
    Anchor, Arg, Builtin, Call, Callee, Expr, ExprKind, FnId, Intrinsic, Lit, Place, Storage,
};
use colibri_check::types::Ty;
use colibri_syntax::Span;

use super::expr::writes_locals;
use super::{FnCompiler, Item, Kind};
use crate::bytecode::{
    AnchorKind, BufKind, ChanKind, GoSite, IfaceSite, JoinKind, Op, PauseKind, PlaceSite, Reg,
    Site, SyncKind,
};

/// Registers `base..` that a call's callee sees as its first locals.
pub(super) struct Window {
    pub base: Reg,
    /// Every register allocated for the window, in allocation order (freed newest first).
    allocated: Vec<Reg>,
}

impl FnCompiler<'_> {
    /// Evaluates `args` left to right into consecutive temporaries after `reserve` placeholder
    /// registers. The values normally land contiguously on their own; when an argument leaves a
    /// value alive that must live to the statement end, they do not, and the values are copied
    /// (moved, for `consume`) into a fresh window above everything: the originals stay where
    /// they are and die in the order the tree-walker's temporaries stack would drop them.
    pub(super) fn eval_window(&mut self, reserve: usize, args: &[&Expr], consume: bool) -> Window {
        self.eval_window_then(reserve, args, consume, |_| ()).0
    }

    /// [`FnCompiler::eval_window`] that runs `after` once the arguments are evaluated and before
    /// the window's layout is settled: what it leaves alive above them (the anchor operands of a
    /// `mut self` receiver, evaluated after the arguments) pushes the window up.
    pub(super) fn eval_window_then<T>(
        &mut self,
        reserve: usize,
        args: &[&Expr],
        consume: bool,
        after: impl FnOnce(&mut Self) -> T,
    ) -> (Window, T) {
        let first = self.next_reg();
        let mut allocated = Vec::new();
        for _ in 0..reserve {
            allocated.push(self.alloc(Kind::Scalar));
        }
        let mut arg_regs = Vec::new();
        for a in args {
            let t = self.alloc_for(&a.ty);
            self.expr(a, t);
            self.own(t);
            allocated.push(t);
            arg_regs.push(t);
        }
        let extra = after(self);
        // The values must sit side by side, and nothing may be alive above the last of them: a
        // callee's window starts at the first value and covers every register above it.
        let contiguous = self.next_reg() == first + reserve + args.len()
            && arg_regs
                .iter()
                .enumerate()
                .all(|(i, &r)| usize::from(r) == first + reserve + i);
        if contiguous {
            return (
                Window {
                    base: first as Reg,
                    allocated,
                },
                extra,
            );
        }
        let base = self.next_reg() as Reg;
        for _ in 0..reserve {
            allocated.push(self.alloc(Kind::Scalar));
        }
        for (a, &s) in args.iter().zip(&arg_regs) {
            let d = self.alloc_for(&a.ty);
            let op = if consume {
                Op::Move { d, s }
            } else {
                Op::Copy { d, s }
            };
            self.emit(op, a.span);
            self.own(d);
            allocated.push(d);
        }
        (Window { base, allocated }, extra)
    }

    /// Frees the registers of a window whose arguments the callee only borrowed.
    pub(super) fn free_window(&mut self, w: Window, span: Span) {
        for r in w.allocated.into_iter().rev() {
            self.free(r, span);
        }
    }

    /// Drops the values of a window now, last first, because the callee that borrowed them is
    /// done (the tree-walker's callee releases its parameters when it returns).
    pub(super) fn drop_window(&mut self, w: Window) {
        for r in w.allocated.into_iter().rev() {
            self.drop_now(r);
            if self.temp_kind(r).is_some() && usize::from(r) + 1 == self.next_reg() {
                self.temps.pop();
            }
        }
    }

    /// Frees the registers of a window whose arguments an instruction took.
    pub(super) fn free_window_moved(&mut self, w: Window) {
        for r in w.allocated.into_iter().rev() {
            self.free_moved(r);
        }
    }

    pub(super) fn call(&mut self, e: &Expr, c: &Call, dst: Option<Reg>) {
        match &c.callee {
            Callee::Fn(f) => {
                let mut values = Vec::new();
                let mut receiver = None;
                for a in &c.args {
                    match a {
                        Arg::Value(v) => values.push(v),
                        Arg::Place(p) => receiver = Some(p),
                    }
                }
                // The prelude's own code calls only the prelude's own functions.
                let hidden = self.free.then_some(None);
                self.call_fn_charging(*f, hidden, &values, receiver, &e.ty, dst, e.span);
            }
            Callee::Intrinsic(which) => self.intrinsic(which, c, e, dst),
            Callee::Host(id) => self.call_host_fn(*id, c, e, dst),
            Callee::Value => self.call_value(e, c, dst),
            Callee::Bound { iface, method } | Callee::Dyn { iface, method } => {
                let is_dyn = matches!(c.callee, Callee::Dyn { .. });
                let mut values = Vec::new();
                let mut receiver = None;
                for a in &c.args {
                    match a {
                        Arg::Value(v) => values.push(v),
                        Arg::Place(p) => receiver = Some(p),
                    }
                }
                self.call_iface(*iface, *method, is_dyn, &values, receiver, e, dst);
            }
        }
    }

    /// A call of a function value: the function is the first value of the window, the arguments
    /// follow, and the callee's window starts at the first argument.
    fn call_value(&mut self, e: &Expr, c: &Call, dst: Option<Reg>) {
        let span = e.span;
        let mut args: Vec<&Expr> = Vec::new();
        for a in &c.args {
            match a {
                Arg::Value(v) => args.push(v),
                Arg::Place(_) => {
                    return self.unsupported("a place argument of a function value", span);
                }
            }
        }
        let d = match dst {
            Some(d) => d,
            None => self.alloc_for(&e.ty),
        };
        if self.free
            && let Some((callee, rest)) = args.split_first()
        {
            // The prelude calls the closure it was given once for each element: the function
            // value stays in its register, and the window holds only the arguments.
            let f = self.anchor_operand(callee, rest.iter().any(|a| writes_locals(a)));
            let w = self.eval_window(0, rest, false);
            self.emit(Op::CallValueIn { d, f, base: w.base }, span);
            self.free_window(w, span);
            self.free(f, span);
        } else {
            let w = self.eval_window(0, &args, false);
            self.emit(Op::CallValue { d, base: w.base }, span);
            self.free_window(w, span);
        }
        if dst.is_none() {
            self.own(d);
            self.free(d, span);
        }
    }

    /// A call of a method of an interface. The receiver is the first value, or, for a `mut self`
    /// method, the place it lives in.
    #[allow(clippy::too_many_arguments)]
    fn call_iface(
        &mut self,
        iface: colibri_check::types::TypeId,
        method: u32,
        is_dyn: bool,
        args: &[&Expr],
        receiver: Option<&Place>,
        e: &Expr,
        dst: Option<Reg>,
    ) {
        let span = e.span;
        let Ok(argc) = u16::try_from(args.len() + usize::from(receiver.is_some())) else {
            return self.fail("a call with too many arguments");
        };
        let site = self.add_site(Site::Iface(Box::new(IfaceSite::new(iface, method, argc))));
        if let Some(place) = receiver {
            return self.call_iface_on_place(site, args, place, &e.ty, dst, span);
        }
        let d = match dst {
            Some(d) => d,
            None => self.alloc_for(&e.ty),
        };
        let w = self.eval_window(0, args, false);
        let base = w.base;
        self.emit(
            if is_dyn {
                Op::CallDyn { d, base, site }
            } else {
                Op::CallBound { d, base, site }
            },
            span,
        );
        self.free_window(w, span);
        if dst.is_none() {
            self.own(d);
            self.free(d, span);
        }
    }

    /// A `mut self` call through an interface: like [`FnCompiler::call_fn_on_place`], with the
    /// receiver unwrapped from its interface value for the call and boxed again before it is
    /// written back (also when the call panics).
    fn call_iface_on_place(
        &mut self,
        site: u16,
        args: &[&Expr],
        place: &Place,
        ret: &Ty,
        dst: Option<Reg>,
        span: Span,
    ) {
        let via_temp = matches!(dst, Some(d) if usize::from(d) < self.nlocals);
        let d = match dst {
            Some(d) if !via_temp => d,
            _ => self.alloc_for(ret),
        };
        let (w, res) =
            self.eval_window_then(2, args, false, |c| c.resolve_anchor(place, false, span));
        self.emit_hold(&res, span);
        let place_site = |c: &mut Self, guarded: bool| {
            c.add_site(Site::Place(Box::new(PlaceSite {
                anchor: res.kind,
                path: place.path.clone().into_boxed_slice(),
                name: Rc::clone(&res.name),
                guarded,
            })))
        };
        if res.kind == AnchorKind::Local {
            let take = place_site(self, false);
            self.emit(
                Op::PlaceTake {
                    d: w.base,
                    a: res.a,
                    b: res.b,
                },
                span,
            );
            self.emit(Op::Site { site: take }, span);
        } else {
            self.emit_place_get(&res, &place.path, w.base, span);
        }
        let back = place_site(self, false);
        self.push_item(Item::Place {
            site: back,
            a: res.a,
            b: res.b,
            r: w.base,
        });
        self.push_item(Item::Rewrap {
            shell: w.base,
            recv: w.base + 1,
        });
        self.emit(
            Op::CallIfaceInout {
                d,
                base: w.base,
                site,
            },
            span,
        );
        let depth = self.cleanup_depth();
        self.truncate_stack(depth - 2);
        self.emit(
            Op::Rewrap {
                shell: w.base,
                recv: w.base + 1,
            },
            span,
        );
        self.emit(
            Op::PlaceSet {
                a: res.a,
                b: res.b,
                v: w.base,
            },
            span,
        );
        self.emit(Op::Site { site: back }, span);
        self.note_release(&place.ty);
        self.emit_unhold(&res, span);
        self.free_window(w, span);
        if let (true, Some(local)) = (via_temp, dst) {
            self.own(d);
            self.emit(Op::Move { d: local, s: d }, span);
            self.free_moved(d);
        } else if dst.is_none() {
            self.own(d);
            self.free(d, span);
        }
    }

    /// A call of the function `f`. The callee's window starts at the first argument register,
    /// so its parameters are the caller's argument registers: nothing is copied, and the callee
    /// never releases them (the caller does, as the tree-walker's twins do). The receiver of a
    /// `mut self` call is moved into register 0 last, and moved back after the call.
    pub(super) fn call_fn(
        &mut self,
        f: FnId,
        args: &[&Expr],
        receiver: Option<&Place>,
        ret: &Ty,
        dst: Option<Reg>,
        span: Span,
    ) {
        self.call_fn_charging(f, None, args, receiver, ret, dst, span);
    }

    /// [`FnCompiler::call_fn`] where `hidden` is `Some(work)` when `f` is a function of the
    /// prelude: the call is a `CallHidden`, which charges what the native built-in `work`
    /// stands for charged (nothing, for `None`).
    #[allow(clippy::too_many_arguments)]
    fn call_fn_charging(
        &mut self,
        f: FnId,
        hidden: Option<Option<Builtin>>,
        args: &[&Expr],
        receiver: Option<&Place>,
        ret: &Ty,
        dst: Option<Reg>,
        span: Span,
    ) {
        let recv_local = match receiver {
            None => None,
            Some(p) => match (&p.anchor, p.path.is_empty()) {
                (Anchor::Local(l), true) if self.storage(*l) == Storage::Slot => Some(*l),
                _ => {
                    return self.call_fn_on_place(f, args, p, ret, dst, span);
                }
            },
        };
        let d = match dst {
            Some(d) => d,
            None => self.alloc_for(ret),
        };
        let w = self.eval_window(usize::from(recv_local.is_some()), args, false);
        if let Some(l) = recv_local {
            let l = self.local(l);
            self.emit(Op::Move { d: w.base, s: l }, span);
            // If the call panics, the receiver goes back to its local before anything dies.
            self.push_item(Item::Recv { l, r: w.base });
        }
        let op = match hidden {
            Some(work) => {
                let site = self.add_site(Site::Hidden { f, work });
                Op::CallHidden {
                    d,
                    base: w.base,
                    site,
                }
            }
            None => {
                let site = self.add_site(Site::Call(f));
                Op::Call {
                    d,
                    base: w.base,
                    site,
                }
            }
        };
        self.emit(op, span);
        if let Some(l) = recv_local {
            let l = self.local(l);
            self.emit(Op::Move { d: l, s: w.base }, span);
            let depth = self.cleanup_depth();
            self.truncate_stack(depth - 1);
        }
        self.free_window(w, span);
        if dst.is_none() {
            self.own(d);
            self.free(d, span);
        }
    }

    /// A `mut self` call on any place but a whole local: the arguments first, then the place's
    /// operands, once. The receiver is copied in (a plain local's field is moved out), the
    /// collection a place is an element of stays guarded for the whole call, and the callee's
    /// final value is written back, unguarded, on every way out, a panic included
    /// (ARCHITECTURE §4, DESIGN §11.6).
    fn call_fn_on_place(
        &mut self,
        f: FnId,
        args: &[&Expr],
        place: &Place,
        ret: &Ty,
        dst: Option<Reg>,
        span: Span,
    ) {
        // A result stored straight into a local could overwrite an index or key register that the
        // write-back below still reads (`i = xs[i].bump()`): it goes through a temporary.
        let via_temp = matches!(dst, Some(d) if usize::from(d) < self.nlocals);
        let d = match dst {
            Some(d) if !via_temp => d,
            _ => self.alloc_for(ret),
        };
        let (w, res) =
            self.eval_window_then(1, args, false, |c| c.resolve_anchor(place, false, span));
        self.emit_hold(&res, span);
        // A field of a plain local is moved out, so the callee owns it uniquely and changes it in
        // place; so is a global's value (or a part of it) when nothing the callee runs can look at
        // the global while it is out (`isolated_from`). Everything else is copied.
        let take = match res.kind {
            AnchorKind::Local => true,
            AnchorKind::Global(g) => self.env.isolated_from(f, colibri_check::hir::GlobalId(g)),
            _ => false,
        };
        if take {
            let site = self.add_site(Site::Place(Box::new(PlaceSite {
                anchor: res.kind,
                path: place.path.clone().into_boxed_slice(),
                name: Rc::clone(&res.name),
                guarded: false,
            })));
            self.emit(
                Op::PlaceTake {
                    d: w.base,
                    a: res.a,
                    b: res.b,
                },
                span,
            );
            self.emit(Op::Site { site }, span);
        } else {
            self.emit_place_get(&res, &place.path, w.base, span);
        }
        let back = self.add_site(Site::Place(Box::new(PlaceSite {
            anchor: res.kind,
            path: place.path.clone().into_boxed_slice(),
            name: Rc::clone(&res.name),
            guarded: false,
        })));
        self.push_item(Item::Place {
            site: back,
            a: res.a,
            b: res.b,
            r: w.base,
        });
        let site = self.add_site(Site::Call(f));
        self.emit(
            Op::Call {
                d,
                base: w.base,
                site,
            },
            span,
        );
        // The write-back is the last thing the call does; a failure in it is one of the
        // statement, with the receiver already handed over.
        let depth = self.cleanup_depth();
        self.truncate_stack(depth - 1);
        self.emit(
            Op::PlaceSet {
                a: res.a,
                b: res.b,
                v: w.base,
            },
            span,
        );
        self.emit(Op::Site { site: back }, span);
        self.note_release(&place.ty);
        self.emit_unhold(&res, span);
        self.free_window(w, span);
        if let (true, Some(local)) = (via_temp, dst) {
            self.own(d);
            self.emit(Op::Move { d: local, s: d }, span);
            self.free_moved(d);
        } else if dst.is_none() {
            self.own(d);
            self.free(d, span);
        }
    }

    /// A type as a refusal names it: a user type by its name, not its table position.
    fn type_key_name(&self, key: colibri_check::hir::TypeKey) -> String {
        match key {
            colibri_check::hir::TypeKey::Adt(t) => match self.env.type_names.get(t.0 as usize) {
                Some(name) => format!("`{name}`"),
                None => format!("`{key:?}`"),
            },
            other => format!("`{other:?}`"),
        }
    }

    /// An intrinsic that only looks at its arguments (they die with the caller's statement).
    fn borrowing_intrinsic(
        &mut self,
        which: &Intrinsic,
        args: &[&Expr],
        e: &Expr,
        dst: Option<Reg>,
    ) {
        let d = match dst {
            Some(d) => d,
            None => self.alloc_for(&e.ty),
        };
        let w = self.eval_window(0, args, false);
        let site = self.add_site(Site::Intrinsic {
            which: which.clone(),
            argc: args.len() as u16,
        });
        self.emit(
            Op::Intrinsic {
                d,
                base: w.base,
                site,
            },
            e.span,
        );
        // A comparison can run a user `Eq`/`Ord`, and a failed one drops what it was given.
        self.releases += 1;
        self.free_window(w, e.span);
        if dst.is_none() {
            self.own(d);
            self.free(d, e.span);
        }
    }

    /// `Op::Sync` for a method of an `Atomic[T]`, a `ParamValues` or a `Ring`.
    fn sync_op(&mut self, b: Builtin, args: &[&Expr], e: &Expr, dst: Option<Reg>) {
        let span = e.span;
        let kind = match b {
            Builtin::AtomicLoad => SyncKind::Load,
            Builtin::AtomicStore => SyncKind::Store,
            Builtin::AtomicSwap => SyncKind::Swap,
            Builtin::AtomicFetchAdd => SyncKind::FetchAdd,
            Builtin::AtomicCompareExchange => SyncKind::CompareExchange,
            Builtin::ParamsGet => SyncKind::ParamGet,
            Builtin::ParamsSet => SyncKind::ParamSet,
            Builtin::RingPushFrom => SyncKind::RingPush,
            Builtin::RingPopInto => SyncKind::RingPopInto,
            Builtin::RingPopOr => SyncKind::RingPopOr,
            Builtin::SlotPublish => SyncKind::SlotPublish,
            Builtin::SlotCollect => SyncKind::SlotCollect,
            Builtin::SlotLatch => SyncKind::SlotLatch,
            Builtin::SlotCurrent => SyncKind::SlotCurrent,
            Builtin::SlotSwapped => SyncKind::SlotSwapped,
            _ => SyncKind::ParamLen,
        };
        // A store and a `set` give no value: the result register is the handle's, which the
        // instruction leaves alone.
        let gives = !matches!(
            kind,
            SyncKind::Store | SyncKind::ParamSet | SyncKind::SlotPublish
        );
        let d = match dst {
            Some(d) => d,
            None if gives => self.alloc_for(&e.ty),
            None => 0,
        };
        let later = args[1..].iter().any(|a| writes_locals(a));
        let h = self.anchor_operand(args[0], later);
        let x = if gives { d } else { h };
        match &args[1..] {
            [] => {
                self.emit(Op::Sync { kind, x, h, a: h }, span);
            }
            [arg] => {
                let a = self.operand(arg, false);
                self.emit(Op::Sync { kind, x, h, a }, span);
                self.free(a, span);
            }
            two => {
                let w = self.eval_window(0, two, false);
                self.emit(
                    Op::Sync {
                        kind,
                        x,
                        h,
                        a: w.base,
                    },
                    span,
                );
                self.free_window(w, span);
            }
        }
        self.free(h, span);
        if gives {
            if dst.is_none() {
                self.free(d, span);
            }
        } else if let Some(d) = dst {
            self.emit(Op::LoadUnit { d }, span);
        }
    }

    /// A built-in of `str`, `List`, `Map`, `Set`, `Option`, `Result`...: the hottest are
    /// instructions of their own, the rest go through core's `builtin`.
    fn builtin(&mut self, b: Builtin, args: &[&Expr], e: &Expr, dst: Option<Reg>) {
        let span = e.span;
        // The built-ins that take a closure are Colibri code: a call of the function of the
        // prelude, so the closure runs as bytecode and may pause (vm-plan §2.9).
        if let Some(f) = self.env.builtin_fn(b) {
            // Whatever the built-in drops or replaces may run a `Drop` hook, as for the native one.
            self.releases += 1;
            return self.call_fn_charging(f, Some(Some(b)), args, None, &e.ty, dst, span);
        }
        match b {
            Builtin::ListPush if args.len() == 2 => {
                let l = self.anchor_operand(args[0], writes_locals(args[1]));
                let v = self.operand(args[1], false);
                if self.temp_kind(v) == Some(Kind::Inert) {
                    // A temporary of scalars and strings: the list takes it over.
                    self.emit(Op::ListPushMove { l, v }, span);
                    self.free_moved(v);
                } else {
                    self.emit(Op::ListPush { l, v }, span);
                    self.free(v, span);
                }
                self.free(l, span);
                if let Some(d) = dst {
                    self.emit(Op::LoadUnit { d }, span);
                }
            }
            Builtin::ListLen if args.len() == 1 => {
                let d = match dst {
                    Some(d) => d,
                    None => self.alloc_for(&Ty::INT),
                };
                let l = self.anchor_operand(args[0], false);
                self.emit(Op::ListLen { d, l }, span);
                self.free(l, span);
                if dst.is_none() {
                    self.free(d, span);
                }
            }
            Builtin::BufLen if args.len() == 1 => {
                let d = match dst {
                    Some(d) => d,
                    None => self.alloc_for(&Ty::INT),
                };
                let b = self.anchor_operand(args[0], false);
                let op = Op::Buf {
                    kind: BufKind::BufLen,
                    x: d,
                    b,
                    i: 0,
                };
                self.emit(op, span);
                self.free(b, span);
                if dst.is_none() {
                    self.free(d, span);
                }
            }
            // The methods of an `Atomic[T]` and a `ParamValues`: one instruction (`Op::Sync`)
            // that reads the handle's payload pointer, with no site and no argument window
            // (but for the two instructions with two arguments, which sit side by side).
            Builtin::AtomicLoad
            | Builtin::AtomicStore
            | Builtin::AtomicSwap
            | Builtin::AtomicFetchAdd
            | Builtin::AtomicCompareExchange
            | Builtin::ParamsGet
            | Builtin::ParamsSet
            | Builtin::ParamsLen
            | Builtin::RingPushFrom
            | Builtin::RingPopInto
            | Builtin::RingPopOr
            | Builtin::SlotPublish
            | Builtin::SlotCollect
            | Builtin::SlotLatch
            | Builtin::SlotCurrent
            | Builtin::SlotSwapped
                if args.len() == sync_arity(b) + 1 =>
            {
                self.sync_op(b, args, e, dst)
            }
            Builtin::StrStartsWith if args.len() == 2 => {
                let d = match dst {
                    Some(d) => d,
                    None => self.alloc_for(&Ty::Bool),
                };
                let s = self.operand(args[0], false);
                if let ExprKind::Lit(lit @ Lit::Str(_)) = &args[1].kind
                    && let Ok(k) = u16::try_from(self.add_const(colibri_core::ops::literal(lit)))
                {
                    self.emit(Op::StrStartsWithK { d, s, k }, span);
                    self.free(s, span);
                } else {
                    let p = self.operand(args[1], false);
                    self.emit(Op::StrStartsWith { d, s, p }, span);
                    self.free(p, span);
                    self.free(s, span);
                }
                if dst.is_none() {
                    self.free(d, span);
                }
            }
            Builtin::StrLen if args.len() == 1 => {
                let d = match dst {
                    Some(d) => d,
                    None => self.alloc_for(&Ty::INT),
                };
                let s = self.operand(args[0], false);
                self.emit(Op::StrLen { d, s }, span);
                self.free(s, span);
                if dst.is_none() {
                    self.free(d, span);
                }
            }
            // `join`, `join_result` and `join_all` pause the running coroutine (or drive the
            // event loop, on the main fiber); so does the `join` of a thread task.
            Builtin::CoroutineJoin
            | Builtin::CoroutineJoinResult
            | Builtin::CoGroupJoinAll
            | Builtin::TaskJoin
                if args.len() == 1 =>
            {
                let kind = match b {
                    Builtin::CoroutineJoin => JoinKind::Join,
                    Builtin::CoroutineJoinResult => JoinKind::JoinResult,
                    Builtin::TaskJoin => JoinKind::Task,
                    _ => JoinKind::JoinAll,
                };
                let d = match dst {
                    Some(d) => d,
                    None => self.alloc_for(&e.ty),
                };
                let a = self.operand(args[0], false);
                self.emit(Op::Join { d, a, kind }, span);
                // Other code runs while it waits, and what that drops may run a `Drop` hook.
                self.releases += 1;
                self.free(a, span);
                if dst.is_none() {
                    self.own(d);
                    self.free(d, span);
                }
            }
            // `send` and `recv` of a channel can make the coroutine wait (or, on the main fiber,
            // run the event loop), so they are an instruction of their own that runs again when
            // the coroutine is resumed. `ch.send(x.clone())` leaves the clone out: the copy the
            // channel makes is the same walk (decided at run time, see `chan_send`).
            Builtin::ChannelSend | Builtin::ChannelRecv | Builtin::ChannelSelect
                if args.len() == if b == Builtin::ChannelRecv { 1 } else { 2 } =>
            {
                let d = match dst {
                    Some(d) => d,
                    None => self.alloc_for(&e.ty),
                };
                let (kind, window): (ChanKind, Vec<&Expr>) = match (b, args) {
                    (Builtin::ChannelSend, [ch, sent]) => match clone_operand(sent) {
                        Some(inner) => (ChanKind::SendClone, vec![*ch, inner]),
                        None => (ChanKind::Send, args.to_vec()),
                    },
                    (Builtin::ChannelSelect, _) => (ChanKind::Select, args.to_vec()),
                    _ => (ChanKind::Recv, args.to_vec()),
                };
                let w = self.eval_window(0, &window, false);
                self.emit(
                    Op::Chan {
                        d,
                        base: w.base,
                        kind,
                    },
                    span,
                );
                // Other code runs while it waits, and what that drops may run a `Drop` hook.
                self.releases += 1;
                self.free_window(w, span);
                if dst.is_none() {
                    self.own(d);
                    self.free(d, span);
                }
            }
            _ => {
                let Ok(argc) = u16::try_from(args.len()) else {
                    return self.fail("a call with too many arguments");
                };
                let d = match dst {
                    Some(d) => d,
                    None => self.alloc_for(&e.ty),
                };
                let w = self.eval_window(0, args, false);
                let site = self.add_site(Site::Intrinsic {
                    which: Intrinsic::Builtin(b),
                    argc,
                });
                self.emit(
                    Op::Builtin {
                        d,
                        base: w.base,
                        site,
                    },
                    span,
                );
                // Whatever the operation drops or replaces may run a `Drop` hook, unless nothing
                // it touches can hold a class object.
                if !(self.env.inert(&e.ty) && args.iter().all(|a| self.env.inert(&a.ty))) {
                    self.releases += 1;
                }
                self.free_window(w, span);
                if dst.is_none() {
                    self.own(d);
                    self.free(d, span);
                }
            }
        }
    }

    /// `wait_until(cond)`: a loop that runs the condition in the waiting coroutine and pauses
    /// until it is next resumed while the answer is `false` (vm-plan §2.8). The check before
    /// the loop gives the panics of a pause that cannot happen here.
    fn wait_until(&mut self, cond: &Expr, e: &Expr, dst: Option<Reg>) {
        let span = e.span;
        // The answer lives below the window: the callee's window covers everything above the
        // function value.
        let t = self.alloc(Kind::Scalar);
        let w = self.eval_window(0, &[cond], false);
        let site = self.add_site(Site::Intrinsic {
            which: Intrinsic::WaitUntil,
            argc: 1,
        });
        self.emit(
            Op::Intrinsic {
                d: t,
                base: w.base,
                site,
            },
            span,
        );
        let top = self.new_label();
        let done = self.new_label();
        self.bind(top);
        self.emit(Op::CallValue { d: t, base: w.base }, span);
        self.emit_to(Op::JmpIf { r: t, off: 0 }, span, done);
        self.emit(Op::SuspendReady, span);
        self.emit_to(Op::Loop { off: 0, steps: 0 }, span, top);
        self.bind(done);
        self.free_window(w, span);
        self.free(t, span);
        if let Some(d) = dst {
            self.emit(Op::LoadUnit { d }, span);
        }
    }

    /// `wait`, `wait_real` and `wait_for`: one instruction that pauses the running coroutine (or,
    /// for `wait` on the main fiber, runs the event loop).
    fn pause(&mut self, kind: PauseKind, arg: &Expr, e: &Expr, dst: Option<Reg>) {
        let span = e.span;
        let a = self.operand(arg, false);
        self.emit(Op::Pause { a, kind }, span);
        // Other code runs meanwhile, and what it drops may run a `Drop` hook.
        self.releases += 1;
        self.free(a, span);
        if let Some(d) = dst {
            self.emit(Op::LoadUnit { d }, span);
        }
    }

    /// `go call(..)` and `group.go(call(..))`: the group (if any) and the arguments are
    /// evaluated here, in order, into a window; the call itself runs on the new coroutine.
    pub(super) fn go_expr(&mut self, group: Option<&Expr>, call: &Expr, e: &Expr, dst: Reg) {
        let span = e.span;
        let ExprKind::Call(c) = &call.kind else {
            return self.unsupported("`go` without a call", span);
        };
        let mut args: Vec<&Expr> = group.into_iter().collect();
        for a in &c.args {
            match a {
                Arg::Value(v) => args.push(v),
                Arg::Place(_) => return self.unsupported("`go` with a receiver place", span),
            }
        }
        let Ok(argc) = u16::try_from(args.len()) else {
            return self.fail("a call with too many arguments");
        };
        let w = self.eval_window(0, &args, false);
        let site = self.add_site(Site::Go(Box::new(GoSite {
            callee: c.callee.clone(),
            type_args: c.type_args.clone(),
            argc,
            grouped: group.is_some(),
        })));
        self.emit(
            Op::Go {
                d: dst,
                base: w.base,
                site,
            },
            span,
        );
        // The coroutine runs until it first pauses, and what it drops may run a `Drop` hook.
        self.releases += 1;
        self.free_window(w, span);
    }

    fn intrinsic(&mut self, which: &Intrinsic, c: &Call, e: &Expr, dst: Option<Reg>) {
        let span = e.span;
        let mut args: Vec<&Expr> = Vec::new();
        for a in &c.args {
            match a {
                Arg::Value(v) => args.push(v),
                Arg::Place(_) => {
                    self.unsupported("`mut self` intrinsics", span);
                    return;
                }
            }
        }
        match which {
            Intrinsic::Print if args.len() == 1 => {
                let r = self.operand(args[0], false);
                self.emit(Op::Print { r }, span);
                self.free(r, span);
                if let Some(d) = dst {
                    self.emit(Op::LoadUnit { d }, span);
                }
            }
            Intrinsic::Show if args.len() == 1 => {
                let d = match dst {
                    Some(d) => d,
                    None => self.alloc_for(&Ty::Str),
                };
                let r = self.operand(args[0], false);
                self.emit(Op::Show { d, r }, span);
                self.free(r, span);
                if dst.is_none() {
                    self.own(d);
                    self.free(d, span);
                }
            }
            Intrinsic::Format(spec) if args.len() == 1 => {
                let d = match dst {
                    Some(d) => d,
                    None => self.alloc_for(&Ty::Str),
                };
                let r = self.operand(args[0], false);
                let site = self.add_site(Site::Format(spec.clone()));
                self.emit(Op::Format { d, r, site }, span);
                self.free(r, span);
                if dst.is_none() {
                    self.own(d);
                    self.free(d, span);
                }
            }
            Intrinsic::Math(f) if args.len() == f.arity() => {
                let d = match dst {
                    Some(d) => d,
                    None => self.alloc_for(&e.ty),
                };
                // The second operand is evaluated after the first: a local the second one
                // assigns must not be read through its own register.
                let later_writes = args.get(1).is_some_and(|x| super::expr::writes_locals(x));
                let a = self.operand(args[0], later_writes);
                let b = match args.get(1) {
                    Some(x) => self.operand(x, false),
                    None => a,
                };
                self.emit(Op::Math { f: *f, d, a, b }, span);
                if args.len() == 2 {
                    self.free(b, span);
                }
                self.free(a, span);
            }
            Intrinsic::Panic
            | Intrinsic::Assert
            | Intrinsic::AssertEq
            | Intrinsic::Convert { .. }
            | Intrinsic::Ptr(_)
            | Intrinsic::NumMethod(..)
            | Intrinsic::TaskTick
            | Intrinsic::TaskRun
            | Intrinsic::NewChannel
            | Intrinsic::NewShared
            | Intrinsic::NewMutex
            | Intrinsic::NewCoGroup
            | Intrinsic::NewSignal => {
                let d = match dst {
                    Some(d) => d,
                    None => self.alloc_for(&e.ty),
                };
                let w = self.eval_window(0, &args, true);
                let Ok(argc) = u16::try_from(args.len()) else {
                    self.fail("a call with too many arguments");
                    return;
                };
                let site = self.add_site(Site::Intrinsic {
                    which: which.clone(),
                    argc,
                });
                self.emit(
                    Op::Intrinsic {
                        d,
                        base: w.base,
                        site,
                    },
                    span,
                );
                // The intrinsic consumes (and releases) its arguments.
                for a in &args {
                    self.note_release(&a.ty);
                }
                if matches!(which, Intrinsic::TaskTick) {
                    // A tick runs coroutines, and what they drop may run a `Drop` hook.
                    self.releases += 1;
                }
                self.free_window_moved(w);
                if dst.is_none() {
                    self.own(d);
                    self.free(d, span);
                }
            }
            // The receiver is only looked at: it dies with the caller's statement.
            Intrinsic::HostAlive
            | Intrinsic::ErrorIs(_)
            | Intrinsic::ErrorAs(_)
            | Intrinsic::DynIs(_)
            | Intrinsic::DynAs(_)
                if args.len() == 1 =>
            {
                self.borrowing_intrinsic(which, &args, e, dst);
            }
            // The arguments stay on the caller's temporaries and the operation gets references
            // of its own (the tree-walker's twins).
            Intrinsic::Compare if args.len() == 2 => self.borrowing_intrinsic(which, &args, e, dst),
            Intrinsic::Builtin(b) => self.builtin(*b, &args, e, dst),
            Intrinsic::WaitUntil if args.len() == 1 => self.wait_until(args[0], e, dst),
            Intrinsic::Wait if args.len() == 1 => self.pause(PauseKind::Wait, args[0], e, dst),
            Intrinsic::WaitReal if args.len() == 1 => {
                self.pause(PauseKind::WaitReal, args[0], e, dst)
            }
            Intrinsic::WaitFor if args.len() == 1 => {
                self.pause(PauseKind::WaitFor, args[0], e, dst)
            }
            other => {
                let what = match other {
                    Intrinsic::Builtin(b) => format!("the built-in `{b:?}`"),
                    Intrinsic::ErrorIs(k) => format!("`ErrorIs` of {}", self.type_key_name(*k)),
                    Intrinsic::ErrorAs(k) => format!("`ErrorAs` of {}", self.type_key_name(*k)),
                    Intrinsic::DynIs(k) => format!("`DynIs` of {}", self.type_key_name(*k)),
                    Intrinsic::DynAs(k) => format!("`DynAs` of {}", self.type_key_name(*k)),
                    other => format!("`{other:?}`"),
                };
                self.unsupported(&what, span);
            }
        }
    }
}

/// The `x` of a sent `x.clone()` (the built-in deep copy; a user `impl Clone` is a call of its own,
/// which this is not).
fn clone_operand(e: &Expr) -> Option<&Expr> {
    let ExprKind::Call(call) = &e.kind else {
        return None;
    };
    if !matches!(
        call.callee,
        Callee::Intrinsic(Intrinsic::Builtin(Builtin::Clone))
    ) {
        return None;
    }
    match call.args.as_slice() {
        [Arg::Value(inner)] => Some(inner),
        _ => None,
    }
}

/// The number of arguments after the receiver of an `Atomic` or `ParamValues` method.
fn sync_arity(b: Builtin) -> usize {
    match b {
        Builtin::AtomicLoad
        | Builtin::ParamsLen
        | Builtin::SlotCollect
        | Builtin::SlotLatch
        | Builtin::SlotCurrent
        | Builtin::SlotSwapped => 0,
        Builtin::AtomicCompareExchange | Builtin::ParamsSet => 2,
        _ => 1,
    }
}
