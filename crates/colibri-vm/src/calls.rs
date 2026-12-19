//! The calls that are not a plain `Call`: function values and closures, interface methods with
//! their inline caches, operators reached through a bound, user iterators, and building
//! closures (vm-plan step 7). Out of line, like the other cold arms of the dispatch loop.

use std::rc::Rc;

use colibri_check::hir::{CaptureMode, FnId};
use colibri_core::closure::{Captured, ClosureObj};
use colibri_core::ctl::Ctl;
use colibri_core::dispatch::runtime_key;
use colibri_core::item_of;
use colibri_core::prelude::*;
use colibri_core::value::{DynVal, Value};

use crate::bytecode::{Chunk, IcEntry, IcKey, OpIcEntry, Site};
use crate::compile::CompileError;
use crate::fiber::VmFiber;
use crate::machine::Machine;

impl Machine {
    /// The compiled body of `f`, or the internal error the call reports.
    pub(crate) fn callee_chunk(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        pc: usize,
        f: FnId,
    ) -> Result<Rc<Chunk>, Ctl> {
        match self.fns.get(f.0 as usize).and_then(|s| s.chunk.get()) {
            Some(c) => Ok(Rc::clone(c)),
            None => self.callee_slow(fiber, chunk, pc, f),
        }
    }

    /// Fills the capture registers of a closure's frame, whose window starts at `new_base`: a
    /// weak capture is a strong `T?` for the length of the call.
    pub(crate) fn install_captures(
        &mut self,
        fiber: &mut VmFiber,
        new_base: usize,
        c: &ClosureObj,
    ) {
        for cap in &c.captures {
            let value = match (&cap.mode, &cap.value) {
                (CaptureMode::Weak, Value::Weak(w)) => {
                    self.core.option(w.upgrade().map(Value::Obj))
                }
                (_, v) => v.clone(),
            };
            Self::put_reg(fiber, new_base + cap.inner.0 as usize, value);
        }
    }

    /// The chunk of a closure's lifted body, checked to expect the closure's captures. A closure
    /// of the current generation whose body is compiled (every call but the first) is found with
    /// one table read. Note that `Machine::patch` swaps function bodies without advancing
    /// `core.generation()`, so `captures_match` cannot be skipped within a generation.
    #[inline]
    pub(crate) fn closure_chunk(&mut self, c: &ClosureObj) -> Result<Rc<Chunk>, ClosureError> {
        if c.generation == self.core.generation()
            && let Some(chunk) = self.fns.get(c.f.0 as usize).and_then(|s| s.chunk.get())
        {
            if Self::captures_match(chunk, c) {
                return Ok(Rc::clone(chunk));
            }
            return Err(ClosureError::Mismatch);
        }
        self.closure_chunk_slow(c)
    }

    #[inline]
    fn captures_match(chunk: &Chunk, c: &ClosureObj) -> bool {
        chunk.body.captures.len() == c.captures.len()
            && chunk
                .body
                .captures
                .iter()
                .zip(&c.captures)
                .all(|(a, b)| *a == b.inner)
    }

    #[inline(never)]
    fn closure_chunk_slow(&mut self, c: &ClosureObj) -> Result<Rc<Chunk>, ClosureError> {
        let Some(f) = self.core.closure_fn(c) else {
            return Err(ClosureError::Gone);
        };
        let chunk = match self.chunk_of(f) {
            Some(Ok(chunk)) => chunk,
            Some(Err(e)) => return Err(ClosureError::Compile(e)),
            None => return Err(ClosureError::Gone),
        };
        if Self::captures_match(&chunk, c) {
            Ok(chunk)
        } else {
            Err(ClosureError::Mismatch)
        }
    }

    /// `CallValue`: the function value is in register `a`, its arguments follow.
    #[inline(never)]
    pub(crate) fn op_call_value(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        base: usize,
        pc: usize,
        d: u16,
        a: u16,
    ) -> Result<(), Ctl> {
        let at = base + usize::from(a);
        self.call_value_at_reg(fiber, chunk, base, pc, d, at, at + 1)
    }

    /// `CallValueIn`: like `CallValue`, with the function value in register `f` and the
    /// arguments in the window that starts at `a`: no copy of the function value is made.
    #[inline(never)]
    pub(crate) fn op_call_value_in(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        base: usize,
        pc: usize,
        [d, f, a]: [u16; 3],
    ) -> Result<(), Ctl> {
        let (at, window) = (base + usize::from(f), base + usize::from(a));
        self.call_value_at_reg(fiber, chunk, base, pc, d, at, window)
    }

    /// Calls the function value in the absolute register `at`, whose arguments start at
    /// `window`; the result goes to register `d` of the caller whose window starts at `base`.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn call_value_at_reg(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        base: usize,
        pc: usize,
        d: u16,
        at: usize,
        window: usize,
    ) -> Result<(), Ctl> {
        let (callee, captures) = match &fiber.regs[at] {
            Value::Fn(id, _) => {
                let id = *id;
                (self.callee_chunk(fiber, chunk, pc, id)?, None)
            }
            Value::Closure(c) => match self.closure_chunk(c) {
                Ok(callee) => (callee, (!c.captures.is_empty()).then(|| Rc::clone(c))),
                Err(msg) => {
                    let span = chunk.spans[pc - 1];
                    return Err(self.panic(fiber, span, msg.message()));
                }
            },
            _ => {
                let span = chunk.spans[pc - 1];
                return Err(self.internal(
                    fiber,
                    span,
                    "a call of something that is not a function",
                ));
            }
        };
        // The call does not touch the caller's registers, but the closure is held here anyway: the
        // captures go in before a debugger can stop in the callee (see `push_call_with`).
        self.push_call_with(
            fiber,
            callee,
            window,
            base + usize::from(d),
            chunk,
            pc,
            captures.as_deref(),
        )?;
        Ok(())
    }

    /// `MakeClosure`: each capture reads its variable in the running frame.
    #[inline(never)]
    pub(crate) fn op_make_closure(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        base: usize,
        pc: usize,
        d: u16,
        site: u16,
    ) -> Result<(), Ctl> {
        let span = chunk.spans[pc - 1];
        let Site::Closure { f, captures } = &chunk.sites[usize::from(site)] else {
            return Err(self.internal(fiber, span, "a closure without its site"));
        };
        let mut made = Vec::with_capacity(captures.len());
        for cap in captures.iter() {
            let slot = &fiber.regs[base + cap.outer.0 as usize];
            let value = match (cap.mode, slot) {
                (CaptureMode::ByValue, Value::Cell(cell)) => Some(cell.get()),
                (CaptureMode::ByValue, v) => Some(v.clone()),
                (CaptureMode::Cell, v @ Value::Cell(_)) => Some(v.clone()),
                (CaptureMode::Weak, v) => match colibri_core::value::unwrap_cell_ref(v) {
                    Value::Obj(o) => Some(Value::Weak(Rc::downgrade(&o))),
                    _ => None,
                },
                _ => None,
            };
            match value {
                Some(value) => made.push(Captured {
                    inner: cap.inner,
                    mode: cap.mode,
                    value,
                }),
                None => {
                    let released = made.into_iter().map(|c: Captured| c.value).collect();
                    self.release_all(released);
                    return Err(self.internal(
                        fiber,
                        span,
                        "a closure captured a missing variable",
                    ));
                }
            }
        }
        let closure = Rc::new(ClosureObj {
            f: *f,
            generation: self.core.generation(),
            captures: made,
        });
        self.core.track_closure(&closure, Some(span));
        Self::put_reg(fiber, base + usize::from(d), Value::Closure(closure));
        Ok(())
    }

    /// `CallBound` and `CallDyn`: the implementation is found from the receiver in register `a`
    /// (through the site's cache), the receiver is unwrapped from its interface value, and the
    /// method runs with the window starting at `a`.
    #[inline(never)]
    pub(crate) fn op_call_iface(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        base: usize,
        pc: usize,
        [d, a, site]: [u16; 3],
    ) -> Result<(), Ctl> {
        let span = chunk.spans[pc - 1];
        let Site::Iface(s) = &chunk.sites[usize::from(site)] else {
            return Err(self.internal(fiber, span, "an interface call without its site"));
        };
        let at = base + usize::from(a);
        let key = match &fiber.regs[at] {
            Value::Dyn(dv) => Some(IcKey::Impl(dv.impl_id)),
            other => runtime_key(other).map(IcKey::Type),
        };
        let cached = key.and_then(|k| s.lookup(self.epoch, k));
        let target = match cached {
            Some(target) => target,
            None => {
                let impl_id = match &fiber.regs[at] {
                    Value::Dyn(dv) => Some(dv.impl_id),
                    other => {
                        let v = other.clone();
                        self.impl_for(&v, s.iface)
                    }
                };
                let target = self.target_of(impl_id, s.method);
                if let Some(key) = key {
                    s.insert(IcEntry {
                        epoch: self.epoch,
                        key,
                        target,
                    });
                }
                target
            }
        };
        // The receiver is replaced by what the interface value holds.
        if let Value::Dyn(dv) = &fiber.regs[at] {
            let inner = dv.val.clone();
            let wrapper = std::mem::replace(&mut fiber.regs[at], inner);
            self.release(wrapper);
        }
        match target {
            Some(f) => {
                let callee = self.callee_chunk(fiber, chunk, pc, f)?;
                self.push_call(fiber, callee, at, base + usize::from(d), chunk, pc)
            }
            None => {
                let values: Vec<Value> = fiber.regs[at..at + usize::from(s.argc)].to_vec();
                let result = self.derived_call(fiber, s.iface, values, span)?;
                Self::put_reg(fiber, base + usize::from(d), result);
                Ok(())
            }
        }
    }

    /// `CallIfaceInout`: a `mut self` method through an interface. The place's value is in
    /// register `a`; the receiver proper goes to `a + 1`, which is where the callee's window
    /// starts, and `a` keeps the interface value's shell (an empty one for a plain value).
    #[inline(never)]
    pub(crate) fn op_call_iface_inout(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        base: usize,
        pc: usize,
        [d, a, site]: [u16; 3],
    ) -> Result<(), Ctl> {
        let span = chunk.spans[pc - 1];
        let Site::Iface(s) = &chunk.sites[usize::from(site)] else {
            return Err(self.internal(fiber, span, "an interface call without its site"));
        };
        let at = base + usize::from(a);
        let key = match &fiber.regs[at] {
            Value::Dyn(dv) => Some(IcKey::Impl(dv.impl_id)),
            other => runtime_key(other).map(IcKey::Type),
        };
        let cached = key.and_then(|k| s.lookup(self.epoch, k));
        let current = std::mem::replace(&mut fiber.regs[at], Value::Unit);
        let (impl_id, inner) = match current {
            Value::Dyn(mut rc) => {
                let id = rc.impl_id;
                // The value comes out of its box and the box stays as the shell `Rewrap` fills
                // again, so a call allocates nothing when the interface value is not shared.
                let inner = match Rc::get_mut(&mut rc) {
                    Some(dv) => std::mem::replace(&mut dv.val, Value::Unit),
                    None => {
                        let inner = rc.val.clone();
                        rc = Rc::new(DynVal {
                            impl_id: id,
                            val: Value::Unit,
                        });
                        inner
                    }
                };
                fiber.regs[at] = Value::Dyn(rc);
                (Some(id), inner)
            }
            other => {
                let id = if cached.is_some() {
                    None
                } else {
                    self.impl_for(&other, s.iface)
                };
                (id, other)
            }
        };
        if s.iface == colibri_check::types::ITER
            && s.method == 0
            && let Value::Iter(obj) = &inner
        {
            // A built-in iterator is an object: advancing it changes nothing in its place.
            let obj = Rc::clone(obj);
            Self::put_reg(fiber, at + 1, inner);
            let stepped = self.native_next(fiber, &obj, span)?;
            Self::put_reg(fiber, base + usize::from(d), Value::option(stepped));
            return Ok(());
        }
        Self::put_reg(fiber, at + 1, inner);
        let target = match cached {
            Some(target) => target,
            None => {
                let target = self.target_of(impl_id, s.method);
                if let Some(key) = key {
                    s.insert(IcEntry {
                        epoch: self.epoch,
                        key,
                        target,
                    });
                }
                target
            }
        };
        let Some(f) = target else {
            return Err(self.internal(fiber, span, "a derived method that changes its receiver"));
        };
        let callee = self.callee_chunk(fiber, chunk, pc, f)?;
        self.push_call(fiber, callee, at + 1, base + usize::from(d), chunk, pc)
    }

    /// `Rewrap`: the receiver in `recv` goes back into the interface value whose shell is in
    /// `shell`, or into `shell` itself when the receiver was a plain value.
    #[inline(never)]
    pub(crate) fn op_rewrap(&mut self, fiber: &mut VmFiber, base: usize, shell: u16, recv: u16) {
        let s = base + usize::from(shell);
        let v = std::mem::replace(&mut fiber.regs[base + usize::from(recv)], Value::Unit);
        match &mut fiber.regs[s] {
            Value::Dyn(shell_rc) => match Rc::get_mut(shell_rc) {
                Some(shell) => shell.val = v,
                None => {
                    let impl_id = shell_rc.impl_id;
                    *shell_rc = Rc::new(DynVal { impl_id, val: v });
                }
            },
            _ => Self::put_reg(fiber, s, v),
        }
    }

    /// `CallOperator`.
    #[inline(never)]
    pub(crate) fn op_call_operator(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        base: usize,
        pc: usize,
        [d, a, site]: [u16; 3],
    ) -> Result<(), Ctl> {
        let span = chunk.spans[pc - 1];
        let Site::Operator(s) = &chunk.sites[usize::from(site)] else {
            return Err(self.internal(fiber, span, "an operator without its site"));
        };
        let at = base + usize::from(a);
        let end = at + usize::from(s.argc);
        let values = &fiber.regs[at..end];
        let left = values.first().and_then(runtime_key);
        let right = s.rhs.or_else(|| values.get(1).and_then(runtime_key));
        let cached = left.and_then(|l| {
            s.cache
                .get()
                .filter(|e| e.epoch == self.epoch && e.left == l && e.right == right)
        });
        let target = match cached {
            Some(e) => e.target,
            None => {
                let target = self.operator_target(s.iface, s.rhs, values);
                if let Some(l) = left {
                    s.cache.set(Some(OpIcEntry {
                        epoch: self.epoch,
                        left: l,
                        right,
                        target,
                    }));
                }
                target
            }
        };
        match target {
            Some(f) => {
                let callee = self.callee_chunk(fiber, chunk, pc, f)?;
                self.push_call(fiber, callee, at, base + usize::from(d), chunk, pc)
            }
            None => {
                let values: Vec<Value> = fiber.regs[at..end].to_vec();
                let result = self.builtin_operator(fiber, s.iface, values, span)?;
                Self::put_reg(fiber, base + usize::from(d), result);
                Ok(())
            }
        }
    }

    /// Whether the iterator in a register is a boxed user iterator that has a `next` of Colibri
    /// code (a built-in iterator, boxed or not, is stepped natively).
    pub(crate) fn iter_is_user(&self, v: &Value) -> bool {
        let Value::Dyn(dv) = v else {
            return false;
        };
        !matches!(dv.val, Value::Iter(_))
            && self
                .target_of(Some(dv.impl_id), 0)
                .is_some_and(|f| self.fn_span(f).is_some())
    }

    /// `IterNextCall`.
    #[inline(never)]
    pub(crate) fn op_iter_next_call(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        base: usize,
        pc: usize,
        a: u16,
        w: u16,
    ) -> Result<(), Ctl> {
        let span = chunk.spans[pc - 1];
        let at = base + usize::from(a);
        let Value::Dyn(mut rc) = std::mem::replace(&mut fiber.regs[at], Value::Unit) else {
            return Err(self.internal(fiber, span, "not an interface value"));
        };
        let impl_id = rc.impl_id;
        // Reuse the DynVal shell in-place when uniquely owned, matching `op_call_iface_inout`.
        let inner = match Rc::get_mut(&mut rc) {
            Some(dv) => std::mem::replace(&mut dv.val, Value::Unit),
            None => {
                let inner = rc.val.clone();
                rc = Rc::new(DynVal {
                    impl_id,
                    val: Value::Unit,
                });
                inner
            }
        };
        fiber.regs[at] = Value::Dyn(rc);
        let wr = base + usize::from(w);
        Self::put_reg(fiber, wr, inner);
        let Some(f) = self.target_of(Some(impl_id), 0) else {
            return Err(self.internal(fiber, span, "an iterator without a `next`"));
        };
        let callee = self.callee_chunk(fiber, chunk, pc, f)?;
        self.push_call(fiber, callee, wr, wr - 1, chunk, pc)
    }

    /// `IterNextEnd`: `Ok(true)` when there is an item (in `d`, one budget step charged).
    #[inline(never)]
    pub(crate) fn op_iter_next_end(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        base: usize,
        pc: usize,
        [d, a, w]: [u16; 3],
    ) -> Result<bool, Ctl> {
        let span = chunk.spans[pc - 1];
        self.op_rewrap(fiber, base, a, w);
        let next = std::mem::replace(&mut fiber.regs[base + usize::from(w) - 1], Value::Unit);
        let item = item_of(&next);
        self.release(next);
        match item {
            Some(Some(item)) => {
                if let Err(ctl) = self.step(fiber, span) {
                    self.release(item);
                    return Err(ctl);
                }
                Self::put_reg(fiber, base + usize::from(d), item);
                Ok(true)
            }
            Some(None) => Ok(false),
            None => Err(self.internal(fiber, span, "`next` did not return an `Option`")),
        }
    }
}

/// What `closure_chunk` says of a closure whose function is not in the tables: it was made by an
/// entry of a REPL session that failed and was rolled back, or in a function the session replaced.
const CLOSURE_GONE: &str = "this closure was made by a REPL entry that failed and was rolled back, or in a function that a REPL entry replaced; its code is gone";

/// Why a closure cannot be called.
#[derive(Debug)]
pub(crate) enum ClosureError {
    /// Its function is not in the tables (see `CLOSURE_GONE`): the program's doing.
    Gone,
    /// Its captures are not those its body expects.
    Mismatch,
    /// Its body did not compile.
    Compile(CompileError),
}

impl ClosureError {
    /// The text of the panic for a closure that cannot be called: what is the program's doing is
    /// said plainly, anything else is an internal error.
    pub(crate) fn message(&self) -> String {
        match self {
            ClosureError::Gone => CLOSURE_GONE.to_string(),
            ClosureError::Mismatch => {
                "internal error: a closure does not match its body".to_string()
            }
            ClosureError::Compile(e) => e.panic_message(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use colibri_check::hir::TypeKey;
    use colibri_check::types::IntTy;
    use colibri_core::value::Value;

    use crate::bytecode::{Chunk, IcEntry, IcKey, OpIcEntry, Site};
    use crate::fiber::VmFiber;
    use crate::machine::Machine;
    use crate::source::check_source;

    #[derive(Clone, Default)]
    struct Out(Rc<RefCell<Vec<u8>>>);

    impl std::io::Write for Out {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn op_cache_of(chunk: &Chunk) -> Option<OpIcEntry> {
        chunk.sites.iter().find_map(|s| match s {
            Site::Operator(op) => Some(op.cache.get()),
            _ => None,
        })?
    }

    #[test]
    fn operator_ic_hits_switches_types_and_invalidates_on_patch() {
        let src = |op: &str| {
            format!(
                "struct V {{ x: int }}
impl Add for V {{ fn add(self, o: V) -> V => V {{ x: self.x {op} o.x }} }}
fn combine[T: Add](a: T, b: T) -> T => a + b
fn sum_v(a: int, b: int) -> int => combine(V {{ x: a }}, V {{ x: b }}).x
fn sum_i(a: int, b: int) -> int => combine(a, b)
"
            )
        };
        let (p1, _) = check_source(&src("+")).expect("checks");
        let mut m = Machine::new(Box::new(Out::default()), 100);
        m.load(&p1);
        let mut fiber = VmFiber::new();
        let combine = p1.fn_by_name("combine").expect("combine");
        let sum_v = p1.fn_by_name("sum_v").expect("sum_v");
        let sum_i = p1.fn_by_name("sum_i").expect("sum_i");

        // First call with `V` populates the operator IC.
        let r = m
            .call(&mut fiber, sum_v, vec![Value::Int(2), Value::Int(3)])
            .expect("runs");
        assert!(matches!(r, Value::Int(5)), "{r:?}");
        let old = m.chunk_of(combine).expect("exists").expect("compiles");
        let first = op_cache_of(&old).expect("populated IC");
        assert_eq!(first.epoch, m.epoch);
        assert!(matches!(first.left, TypeKey::Adt(_)));
        assert_eq!(first.right, Some(first.left));
        assert!(first.target.is_some());

        // Second call with `V` hits the same entry.
        let r = m
            .call(&mut fiber, sum_v, vec![Value::Int(4), Value::Int(6)])
            .expect("runs");
        assert!(matches!(r, Value::Int(10)), "{r:?}");
        assert_eq!(op_cache_of(&old), Some(first));

        // Polymorphic call with `int` replaces the monomorphic IC with a built-in (`target: None`).
        let r = m
            .call(&mut fiber, sum_i, vec![Value::Int(10), Value::Int(20)])
            .expect("runs");
        assert!(matches!(r, Value::Int(30)), "{r:?}");
        let int_entry = op_cache_of(&old).expect("int IC");
        assert_eq!(int_entry.epoch, m.epoch);
        assert_eq!(int_entry.left, TypeKey::Int(IntTy::I64));
        assert_eq!(int_entry.right, Some(TypeKey::Int(IntTy::I64)));
        assert_eq!(int_entry.target, None);

        // Calling with `V` again restores the `V` entry.
        let r = m
            .call(&mut fiber, sum_v, vec![Value::Int(2), Value::Int(3)])
            .expect("runs");
        assert!(matches!(r, Value::Int(5)), "{r:?}");
        assert_eq!(op_cache_of(&old), Some(first));

        // Hot-reload patch bumps `epoch`: new chunk starts empty, old chunk refreshes its entry.
        let (p2, _) = check_source(&src("*")).expect("checks");
        m.patch(&p2).expect("patches");
        assert_ne!(first.epoch, m.epoch);
        let fresh = m.chunk_of(combine).expect("exists").expect("compiles");
        assert!(op_cache_of(&fresh).is_none());

        let r = m
            .call(&mut fiber, sum_v, vec![Value::Int(2), Value::Int(3)])
            .expect("runs patched");
        assert!(matches!(r, Value::Int(6)), "{r:?}");
        let fresh_entry = op_cache_of(&fresh).expect("fresh IC");
        assert_eq!(fresh_entry.epoch, m.epoch);

        // Running the pre-patch `combine` chunk with two `V`s refreshes its stale IC to `m.epoch`.
        let v_type_id = match first.left {
            TypeKey::Adt(id) => id,
            other => panic!("expected Adt, got {other:?}"),
        };
        let mk_v = |x: i64| {
            Value::Struct(Rc::new(colibri_core::value::StructVal {
                ty: v_type_id,
                fields: vec![Value::Int(x)].into(),
            }))
        };
        let old_res = m
            .enter(&mut fiber, Rc::clone(&old), vec![mk_v(3), mk_v(4)])
            .0;
        let Value::Struct(st) = old_res.expect("old chunk runs") else {
            panic!("expected struct");
        };
        assert!(matches!(st.fields[0], Value::Int(12)));
        let refreshed = op_cache_of(&old).expect("refreshed IC");
        assert_eq!(refreshed.epoch, m.epoch);
    }

    #[test]
    fn closure_chunk_still_catches_capture_mismatch_after_patch() {
        let v1 = "
let mut keep: fn() -> int = fn() => 0
fn setup(a: int) {
    keep = fn() => a + 1
}
fn call_keep() -> int => keep()
";
        let v2 = "
let mut keep: fn() -> int = fn() => 0
fn setup(a: int) {
    let b = a + 1
    let c = a + 2
    keep = fn() => b + c
}
fn call_keep() -> int => keep()
";
        let (p1, _) = check_source(v1).expect("v1 checks");
        let (p2, _) = check_source(v2).expect("v2 checks");
        let mut m = Machine::new(Box::new(Out::default()), 100);
        m.load(&p1);
        let mut fiber = VmFiber::new();
        m.run_module(&mut fiber).expect("module runs");
        m.call(
            &mut fiber,
            p1.fn_by_name("setup").unwrap(),
            vec![Value::Int(10)],
        )
        .expect("setup runs");
        let call_keep = p1.fn_by_name("call_keep").unwrap();
        let r = m.call(&mut fiber, call_keep, vec![]).expect("v1 runs");
        assert!(matches!(r, Value::Int(11)), "{r:?}");

        m.patch(&p2).expect("patch succeeds with same declarations");
        let err = m
            .call(&mut fiber, call_keep, vec![])
            .expect_err("capture mismatch after patch must error");
        assert!(
            err.message.contains("a closure does not match its body"),
            "{}",
            err.message
        );
    }

    fn iface_cache_of(chunk: &Chunk) -> ([Option<IcEntry>; 4], u8) {
        chunk
            .sites
            .iter()
            .find_map(|s| match s {
                Site::Iface(i) => Some((std::array::from_fn(|k| i.cache[k].get()), i.next.get())),
                _ => None,
            })
            .expect("chunk has an IfaceSite")
    }

    #[test]
    fn interface_ic_caches_3_types_without_misses_and_invalidates_on_patch() {
        let src = |bonus: i64| {
            format!(
                "interface Shape {{ fn area(self) -> int }}
interface Bump {{ fn bump(mut self, d: int) -> int }}
struct Square {{ side: int }}
struct Rect {{ w: int, h: int }}
struct Tri {{ b: int }}
class Circle {{ r: int }}
impl Shape for Square {{ fn area(self) -> int => self.side * self.side + {bonus} }}
impl Shape for Rect {{ fn area(self) -> int => self.w * self.h + {bonus} }}
impl Shape for Circle {{ fn area(self) -> int => 3 * self.r * self.r + {bonus} }}
impl Bump for Square {{ fn bump(mut self, d: int) -> int {{ self.side += d; return self.side + {bonus} }} }}
impl Bump for Rect {{ fn bump(mut self, d: int) -> int {{ self.w += d; return self.w + {bonus} }} }}
impl Bump for Tri {{ fn bump(mut self, d: int) -> int {{ self.b += d; return self.b + {bonus} }} }}
fn get_area[T: Shape](s: T) -> int => s.area()
fn bump_it[T: Bump](mut s: T, d: int) -> int => s.bump(d)
fn run_all(n: int) -> int {{
    let sq = Square {{ side: n }}
    let rc = Rect {{ w: n, h: n + 1 }}
    let ci = Circle {{ r: n }}
    return get_area(sq) + get_area(rc) + get_area(ci)
}}
fn run_bump(n: int) -> int {{
    let sq = Square {{ side: n }}
    let rc = Rect {{ w: n, h: n + 1 }}
    let tr = Tri {{ b: n }}
    return bump_it(sq, 1) + bump_it(rc, 2) + bump_it(tr, 3)
}}
"
            )
        };
        let (p1, _) = check_source(&src(0)).expect("p1 checks");
        let mut m = Machine::new(Box::new(Out::default()), 100);
        m.load(&p1);
        let mut fiber = VmFiber::new();
        let get_area = p1.fn_by_name("get_area").expect("get_area");
        let bump_it = p1.fn_by_name("bump_it").expect("bump_it");
        let run_all = p1.fn_by_name("run_all").expect("run_all");
        let run_bump = p1.fn_by_name("run_bump").expect("run_bump");

        // Warmup with 3 distinct concrete types populates 3 slots in both CallBound & CallIfaceInout.
        let r = m
            .call(&mut fiber, run_all, vec![Value::Int(2)])
            .expect("runs");
        assert!(matches!(r, Value::Int(22)), "{r:?}");
        let rb = m
            .call(&mut fiber, run_bump, vec![Value::Int(2)])
            .expect("runs");
        assert!(matches!(rb, Value::Int(12)), "{rb:?}");

        let old_area = m.chunk_of(get_area).expect("exists").expect("compiles");
        let old_bump = m.chunk_of(bump_it).expect("exists").expect("compiles");
        let (warm_slots, warm_next) = iface_cache_of(&old_area);
        let (warm_bump_slots, warm_bump_next) = iface_cache_of(&old_bump);
        assert_eq!(warm_next, 0);
        assert_eq!(warm_bump_next, 0);
        let populated: Vec<_> = warm_slots.iter().flatten().collect();
        assert_eq!(populated.len(), 3, "{warm_slots:?}");
        assert!(warm_slots[3].is_none());
        assert_eq!(warm_bump_slots.iter().flatten().count(), 3);
        assert!(warm_bump_slots[3].is_none());
        // All 3 keys and targets are distinct and match the current epoch.
        assert!(populated.iter().all(|e| e.epoch == m.epoch));
        assert_ne!(populated[0].key, populated[1].key);
        assert_ne!(populated[1].key, populated[2].key);
        assert_ne!(populated[0].key, populated[2].key);

        // Subsequent calls across all 3 types hit the 3 cached slots without replacements/misses.
        for n in [3, 4, 5] {
            let expected = n * n + n * (n + 1) + 3 * n * n;
            let r = m
                .call(&mut fiber, run_all, vec![Value::Int(n)])
                .expect("runs");
            assert!(matches!(r, Value::Int(x) if x == expected), "{r:?}");
            assert_eq!(iface_cache_of(&old_area), (warm_slots, 0));

            let rb = m
                .call(&mut fiber, run_bump, vec![Value::Int(n)])
                .expect("runs");
            assert!(matches!(rb, Value::Int(x) if x == 3 * n + 6), "{rb:?}");
            assert_eq!(iface_cache_of(&old_bump), (warm_bump_slots, 0));
        }

        // Patching bumps `epoch`: new chunks start empty, and pre-patch chunks refresh in place.
        let (p2, _) = check_source(&src(100)).expect("p2 checks");
        m.patch(&p2).expect("patches");
        assert_ne!(populated[0].epoch, m.epoch);
        let fresh_area = m.chunk_of(get_area).expect("exists").expect("compiles");
        assert_eq!(iface_cache_of(&fresh_area), ([None; 4], 0));

        let r = m
            .call(&mut fiber, run_all, vec![Value::Int(2)])
            .expect("runs patched");
        assert!(matches!(r, Value::Int(322)), "{r:?}");
        let (fresh_slots, _) = iface_cache_of(&fresh_area);
        assert_eq!(fresh_slots.iter().flatten().count(), 3);
        assert!(fresh_slots.iter().flatten().all(|e| e.epoch == m.epoch));

        // Running the pre-patch `old_area` chunk against patched impls refreshes stale slots in place.
        let type_ids: Vec<_> = populated
            .iter()
            .map(|e| match e.key {
                IcKey::Type(TypeKey::Adt(id)) => id,
                other => panic!("expected Adt key, got {other:?}"),
            })
            .collect();
        let sq = Value::Struct(Rc::new(colibri_core::value::StructVal {
            ty: type_ids[0],
            fields: vec![Value::Int(2)].into(),
        }));
        let rc = Value::Struct(Rc::new(colibri_core::value::StructVal {
            ty: type_ids[1],
            fields: vec![Value::Int(2), Value::Int(3)].into(),
        }));
        let ci = Value::Obj(colibri_core::value::ClassObj::new(
            type_ids[2],
            vec![Value::Int(2)],
        ));
        for (recv, expected) in [(sq, 104), (rc, 106), (ci, 112)] {
            let res = m.enter(&mut fiber, Rc::clone(&old_area), vec![recv]).0;
            assert!(
                matches!(res, Ok(Value::Int(v)) if v == expected),
                "{res:?} != {expected}"
            );
        }
        let (refreshed_slots, refreshed_next) = iface_cache_of(&old_area);
        assert_eq!(refreshed_next, 0);
        assert_eq!(refreshed_slots.iter().flatten().count(), 3);
        assert!(refreshed_slots[3].is_none());
        assert!(refreshed_slots.iter().flatten().all(|e| e.epoch == m.epoch));
    }
}
