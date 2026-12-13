//! Which functions can run while a module-level struct is taken out of its slot.
//!
//! A `mut self` call on a struct that lives in a global (`GLOBAL.step()`) copies the struct into
//! the call's window and writes the final value back. While the global's slot still holds its
//! reference the callee's `Rc::make_mut` sees two owners and clones the struct, so every such call
//! allocates. The call can instead take the value out of the slot (`Op::PlaceTake`, leaving `()`
//! behind), change it in place and store it back, but only when nothing can read or write that
//! global while it is out. This module decides that, conservatively: a function qualifies for a
//! global when its body, and the body of every function it calls, is made of a small set of forms
//! that provably run no code of the program besides direct calls of functions that qualify, never
//! name the global, and never pause the coroutine. Anything else (a call through a function
//! value, an interface or a host function, a closure, a `defer`, a `match`, a type with a `Drop`
//! hook, a string or collection operation that compares with a user `Eq`) declines, and the call
//! keeps the copy that is correct for every program.

use std::collections::HashMap;
use std::rc::Rc;

use colibri_check::hir::{
    Anchor, Arg, BinOp, Block, Body, Builtin, Callee, Coercion, Expr, ExprKind, FnId, ForBinding,
    ForSource, GlobalId, Intrinsic, Operand, Place, Stmt, StmtKind, UnOp,
};
use colibri_check::types::Ty;

use super::CompileEnv;

/// The answers so far, by function and global: `Some(callees)` for a body that qualifies on its own
/// (the functions it calls directly), `None` for one that does not.
pub(super) type Memo = HashMap<(u32, u32), Option<Vec<FnId>>>;

impl CompileEnv {
    /// Whether `f` (a `mut self` method called on a place of the global `g`) can run with `g`
    /// taken out of its slot. A debugger can stop anywhere and show the globals, so it never
    /// qualifies in a debug build of the program.
    pub(crate) fn isolated_from(&self, f: FnId, g: GlobalId) -> bool {
        if self.debug.is_some() {
            return false;
        }
        let mut seen = vec![f];
        let mut next = 0;
        while let Some(&at) = seen.get(next) {
            next += 1;
            let Some(callees) = self.body_isolated(at, g) else {
                return false;
            };
            for c in callees {
                if !seen.contains(&c) {
                    seen.push(c);
                }
            }
        }
        true
    }

    fn body_isolated(&self, f: FnId, g: GlobalId) -> Option<Vec<FnId>> {
        let key = (f.0, g.0);
        if let Some(known) = self.isolation.borrow().get(&key) {
            return known.clone();
        }
        let answer = match self.bodies.get(f.0 as usize) {
            Some(Some(body)) => {
                let mut w = Walk {
                    env: self,
                    body,
                    g,
                    callees: Vec::new(),
                };
                w.run().then_some(w.callees)
            }
            _ => None,
        };
        self.isolation.borrow_mut().insert(key, answer.clone());
        answer
    }
}

struct Walk<'a> {
    env: &'a CompileEnv,
    body: &'a Rc<Body>,
    g: GlobalId,
    callees: Vec<FnId>,
}

impl Walk<'_> {
    fn run(&mut self) -> bool {
        // A local that is released when the body ends must not run a `Drop` hook.
        self.body.locals.iter().all(|l| self.env.observer_free(&l.ty))
            && self.env.observer_free(&self.body.ret)
            && self.block(&self.body.block)
    }

    fn free(&self, ty: &Ty) -> bool {
        self.env.observer_free(ty)
    }

    fn block(&mut self, b: &Block) -> bool {
        b.stmts.iter().all(|s| self.stmt(s))
            && b.tail.as_ref().is_none_or(|e| self.expr(e))
            && self.free(&b.ty)
    }

    fn stmt(&mut self, s: &Stmt) -> bool {
        match &s.kind {
            StmtKind::Let { init, .. } => self.expr(init),
            StmtKind::Expr(e) => self.expr(e),
            StmtKind::Assign { place, op, rhs } => {
                !matches!(op, Some(BinOp::User(_)))
                    && self.free(&place.ty)
                    && self.place(place)
                    && self.expr(rhs)
            }
            StmtKind::Return(e) => e.as_ref().is_none_or(|e| self.expr(e)),
            StmtKind::Break(_) | StmtKind::Continue(_) => true,
            StmtKind::LetPat { .. } | StmtKind::InitGlobal { .. } | StmtKind::Defer(_) => false,
        }
    }

    /// A place read or written: not the global itself, and no map entry (a lookup compares keys,
    /// which may run a user `Eq` or `Hash`).
    fn place(&mut self, p: &Place) -> bool {
        match &p.anchor {
            Anchor::Local(_) => true,
            Anchor::Global(h) => *h != self.g,
            Anchor::ClassField(obj, _) => self.expr(obj),
            Anchor::ListElem(list, index, _) | Anchor::BufElem(list, index) => {
                self.expr(list) && self.expr(index)
            }
            Anchor::MapEntry(..) => false,
        }
    }

    fn expr(&mut self, e: &Expr) -> bool {
        // Every temporary of the expression is released at the end of its statement.
        if !self.free(&e.ty) {
            return false;
        }
        match &e.kind {
            ExprKind::Lit(_) => true,
            ExprKind::Read(p) => self.place(p),
            ExprKind::Unary(op, a) => !matches!(op, UnOp::User(_)) && self.expr(a),
            ExprKind::Binary(op, a, b) => {
                let plain = match op {
                    BinOp::Arith(..) | BinOp::Bit(..) | BinOp::Concat | BinOp::Is => true,
                    BinOp::Cmp(_, operand) => !matches!(operand, Operand::Structural),
                    BinOp::User(_) => false,
                };
                plain && self.expr(a) && self.expr(b)
            }
            ExprKind::And(a, b) | ExprKind::Or(a, b) => self.expr(a) && self.expr(b),
            ExprKind::Call(c) => self.call(&c.callee, &c.args),
            ExprKind::StrConcat(parts) => parts.iter().all(|p| self.expr(p)),
            ExprKind::If { cond, then, else_ } => {
                self.expr(cond)
                    && self.block(then)
                    && else_.as_ref().is_none_or(|b| self.block(b))
            }
            ExprKind::Block(b) => self.block(b),
            ExprKind::Loop { body, .. } => self.block(body),
            ExprKind::For(f) => {
                let ForSource::Range { start, end, .. } = &f.source else {
                    return false;
                };
                matches!(f.binding, ForBinding::None | ForBinding::Local(_))
                    && !f.places
                    && self.expr(start)
                    && self.expr(end)
                    && self.block(&f.body)
            }
            ExprKind::Struct { fields, .. } | ExprKind::Tuple(fields) => {
                fields.iter().all(|x| self.expr(x))
            }
            ExprKind::Project(x, _) => self.expr(x),
            ExprKind::Coerce(x, how) => {
                matches!(how, Coercion::F32ToFloat | Coercion::ToSlice) && self.expr(x)
            }
            _ => false,
        }
    }

    fn call(&mut self, callee: &Callee, args: &[Arg]) -> bool {
        let args_ok = args.iter().all(|a| match a {
            Arg::Value(e) => self.expr(e),
            Arg::Place(p) => self.free(&p.ty) && self.place(p),
        });
        if !args_ok {
            return false;
        }
        match callee {
            Callee::Fn(f) => {
                if !self.callees.contains(f) {
                    self.callees.push(*f);
                }
                true
            }
            Callee::Intrinsic(i) => match i {
                Intrinsic::Convert { .. } | Intrinsic::NumMethod(..) | Intrinsic::Math(_) => true,
                Intrinsic::Builtin(b) => {
                    use Builtin::*;
                    matches!(
                        b,
                        ListLen
                            | ListIsEmpty
                            | ListPush
                            | StrLen
                            | StrIsEmpty
                            | BufLen
                            | BufFill
                            | BufCopyFrom
                            | BufScale
                            | BufAddFrom
                            | BufScaleFrom
                    ) && self.env.builtin_fn(*b).is_none()
                }
                _ => false,
            },
            Callee::Bound { .. } | Callee::Dyn { .. } | Callee::Host(_) | Callee::Value => false,
        }
    }
}
