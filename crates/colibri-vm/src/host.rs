//! What the embedding program attaches to the machine: host functions and host class hooks,
//! and the calls of them from Colibri code (EMBEDDING §1, §6; vm-plan §1.10). The state that is
//! not tied to this engine (host types, host state, the root slab) is in `colibri_core::host`.
//!
//! A host function runs on the native stack of whoever called it, with a frame of its own on the
//! fiber (a `HostShim`: no code, no registers) so that a trace names it, the call depth counts it
//! and a host object it borrows is held under its body. Everything it does to Colibri code in
//! turn (a callback, `Ctx::call`) is a nested dispatch loop on the same fiber. The exception is
//! a call from a coroutine's own code of a function that may wait for a background operation: it
//! runs on a native stack of its own, which can be parked (`stacks`, `host_async`).

use std::collections::HashMap;
use std::rc::Rc;

use colibri_check::hir::{Body, HostFnId, Program};
use colibri_check::types::{Ty, TypeId};
use colibri_core::ctl::{Ctl, Eval};
use colibri_core::host::{HookSet, HostHook};
use colibri_core::prelude::*;
use colibri_core::value::Value;
use colibri_syntax::Span;

pub use colibri_core::host::HostFault;

use crate::bytecode::{Chunk, Op, Site};
use crate::fiber::{Frame, FrameKind, VmFiber};
use crate::host_async::{Called, HostCont, HostDest};
use crate::machine::Machine;
use crate::stacks::{self, Step};

/// A host function as the machine calls it. The arguments are references of their own that the
/// machine made for the call: it releases them when the function returns (so a function that
/// keeps one clones it), and it reuses the buffer that holds them, so a call allocates nothing
/// for them.
pub type HostImpl = Rc<dyn Fn(&mut Machine, &mut VmFiber, &[Value]) -> Result<Value, HostFault>>;

/// The most argument buffers kept for reuse (one per host call or entry call in progress), and
/// the longest buffer worth keeping.
const ARG_BUFS: usize = 16;
const ARG_BUF_LEN: usize = 32;

/// What a host class customises: how its objects are shown and compared (`print`, `"{x}"`,
/// `==`, `Map` and `Set` lookups). The implementations take the objects as ordinary arguments
/// (one for `show`, two for `eq`) and return a `str` or a `bool`.
#[derive(Clone, Default)]
pub struct HostClassHooks {
    pub show: Option<HostImpl>,
    pub eq: Option<HostImpl>,
    /// The hash of one object, as an `int`, consistent with `eq` (what `hash()` gives).
    pub hash: Option<HostImpl>,
}

/// The host functions and class hooks that were installed. They are closures over [`Machine`]
/// and [`VmFiber`], so unlike the rest of what the host attached they stay with the engine.
#[derive(Default)]
pub(crate) struct HostImpls {
    /// Indexed by [`HostFnId`]; `None` for a function the host did not install (a trap slot).
    pub fns: Vec<Option<HostImpl>>,
    /// The classes that customise `Show`, `==` or `hash`, by type.
    pub class_hooks: HashMap<TypeId, HostClassHooks>,
    /// The frame chunk of each host function, made at its first call (see [`Machine::shim`]).
    shims: Vec<Option<Rc<Chunk>>>,
    /// By [`HostFnId`], the functions that never wait for anything outside the program
    /// (`Registration::no_await`): a coroutine calls them on its own stack.
    no_await: Vec<bool>,
    /// Empty argument buffers, taken by [`Machine::take_arg_buf`] and given back as the call
    /// that holds one ends.
    arg_bufs: Vec<Vec<Value>>,
}

impl HostImpls {
    /// Whether host function `id` is marked as one that never waits.
    pub(crate) fn is_no_await(&self, id: HostFnId) -> bool {
        self.no_await.get(id.0 as usize).copied().unwrap_or(false)
    }
}

impl Machine {
    /// An empty buffer for the arguments of a call, from the ones that earlier calls left (a
    /// call that makes its arguments here, and passes them to [`Machine::call`] or a host
    /// function, does not allocate once the buffers exist).
    pub fn take_arg_buf(&mut self) -> Vec<Value> {
        self.host_impls.arg_bufs.pop().unwrap_or_default()
    }

    /// Releases the arguments of a call that is over, and keeps their buffer for the next one.
    pub(crate) fn release_args(&mut self, mut args: Vec<Value>) {
        for v in args.drain(..) {
            self.release(v);
        }
        self.keep_arg_buf(args);
    }

    /// Keeps the empty buffer `args` for [`Machine::take_arg_buf`].
    pub(crate) fn keep_arg_buf(&mut self, args: Vec<Value>) {
        debug_assert!(args.is_empty(), "a buffer is kept without its values");
        let bufs = &mut self.host_impls.arg_bufs;
        if args.capacity() > 0 && args.capacity() <= ARG_BUF_LEN && bufs.len() < ARG_BUFS {
            bufs.push(args);
        }
    }

    /// Forgets the host functions of an earlier program; `program`'s start out as trap slots.
    pub(crate) fn load_host_impls(&mut self, program: &Program) {
        self.host_impls.fns = vec![None; program.host_fns.len()];
        self.host_impls.class_hooks.clear();
        self.host_impls.shims = vec![None; program.host_fns.len()];
        self.host_impls.no_await = vec![false; program.host_fns.len()];
    }

    /// Charges `steps` to the instruction budget on behalf of the host function that is
    /// running on `fiber`, and runs the safepoint (the cancel, the memory flag) when the
    /// window of steps ends, as a loop of the script does. `Err` when the budget is used up or
    /// the run is cancelled: the host function must stop and let the error through.
    pub fn charge_host(&mut self, fiber: &mut VmFiber, steps: usize) -> Eval<()> {
        let span = fiber
            .frames
            .iter()
            .rev()
            .find(|f| f.kind != FrameKind::HostShim)
            .map_or(Span::new(colibri_syntax::FileId(0), 0, 0), Frame::span);
        self.charge(fiber, span, steps)
    }

    /// Installs the implementation of host function `id`.
    pub fn set_host_fn(&mut self, id: HostFnId, f: HostImpl) {
        if let Some(slot) = self.host_impls.fns.get_mut(id.0 as usize) {
            *slot = Some(f);
        }
    }

    /// Marks host function `id` as one that never waits for a background operation (its calls
    /// need no stack of their own when a coroutine makes them). A function that is not marked
    /// may wait, and a coroutine that calls it can be parked in it.
    pub fn set_host_no_await(&mut self, id: HostFnId) {
        if let Some(slot) = self.host_impls.no_await.get_mut(id.0 as usize) {
            *slot = true;
        }
    }

    /// Installs how the objects of the host class `ty` are shown and compared.
    pub fn set_host_class_hooks(&mut self, ty: TypeId, hooks: HostClassHooks) {
        self.core.set_host_hook_set(
            ty,
            HookSet {
                show: hooks.show.is_some(),
                eq: hooks.eq.is_some(),
                hash: hooks.hash.is_some(),
            },
        );
        self.host_impls.class_hooks.insert(ty, hooks);
    }

    /// The chunk of the frame a call of host function `id` gets: it has no code, and its body is
    /// the host function's empty one, which names it in a trace and holds what it borrows.
    pub(crate) fn shim(&mut self, id: HostFnId, body: &Rc<Body>) -> Rc<Chunk> {
        let slot = id.0 as usize;
        if self.host_impls.shims.len() <= slot {
            self.host_impls.shims.resize(slot + 1, None);
        }
        // A hot reload swaps the bodies; the chunk follows.
        if let Some(chunk) = &self.host_impls.shims[slot]
            && Rc::ptr_eq(&chunk.body, body)
        {
            return Rc::clone(chunk);
        }
        let chunk = Rc::new(Chunk {
            fn_id: None,
            body: Rc::clone(body),
            code: Box::new([]),
            spans: Box::new([]),
            consts: Box::new([]),
            sites: Box::new([]),
            unwind: Box::new([]),
            defers: Box::new([]),
            nregs: 0,
            nparams: 0,
            hidden: false,
            debug: None,
            leaf: None,
            verified_len: 0,
            #[cfg(native_tier)]
            native: Default::default(),
        });
        self.host_impls.shims[slot] = Some(Rc::clone(&chunk));
        chunk
    }

    /// `CallHost`: the host function of the site gets references of its own to the arguments in
    /// the window (in a buffer that is reused), which stay for the caller to drop. `Ok(true)`: the coroutine parked in the
    /// function, and the loop must end.
    #[inline(never)]
    pub(crate) fn op_call_host(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        base: usize,
        pc: usize,
        op: Op,
    ) -> Result<bool, Ctl> {
        let Op::CallHost { d, base: a, site } = op else {
            unreachable!("op_call_host is called for its own instruction")
        };
        let span = chunk.spans[pc - 1];
        let Site::Host(id, argc, type_args) = &chunk.sites[usize::from(site)] else {
            return Err(self.internal(fiber, span, "a host call without its function"));
        };
        let from = base + usize::from(a);
        let mut args = self.take_arg_buf();
        args.extend_from_slice(&fiber.regs[from..from + usize::from(*argc)]);
        let dest = base + usize::from(d);
        match self.call_host(fiber, *id, type_args, args, span, HostDest::Reg(dest))? {
            Called::Done(result) => {
                Self::put_reg(fiber, dest, result);
                Ok(false)
            }
            // The coroutine waits inside the host function: the loop ends, the call completes
            // when the coroutine is resumed.
            Called::Parked => Ok(true),
        }
    }

    /// A call of the host function `id` from Colibri code: the depth check, one budget step, a
    /// frame of its own, the type arguments of the call for a function that reads them
    /// (`json.decode[T]`), and the fault mapped to a panic or a cancellation. A coroutine's
    /// call of a function that may wait runs on a native stack of its own; if the function
    /// waits, the coroutine is parked in it ([`Called::Parked`]) and the call completes, with
    /// its result going to `dest`, when the coroutine is resumed.
    pub(crate) fn call_host(
        &mut self,
        fiber: &mut VmFiber,
        id: HostFnId,
        type_args: &[Ty],
        mut args: Vec<Value>,
        span: Span,
        dest: HostDest,
    ) -> Result<Called, Ctl> {
        // A call in generic code names a type parameter: the program passes the type as one more
        // argument for each type argument and marks the type arguments (`colibri_check::tydesc`).
        // The descriptors are the real type arguments.
        let resolved: Vec<Ty>;
        let type_args = if type_args
            .iter()
            .any(colibri_check::tydesc::is_descriptor_marker)
        {
            let at = args.len().saturating_sub(type_args.len());
            let descs = args.split_off(at);
            let tys: Option<Vec<Ty>> = descs
                .iter()
                .map(|d| match d {
                    Value::Str(s) => colibri_check::tydesc::decode(s),
                    _ => None,
                })
                .collect();
            self.release_all(descs);
            match tys {
                Some(tys) if tys.len() == type_args.len() => {
                    resolved = tys;
                    &resolved[..]
                }
                _ => {
                    self.release_all(args);
                    // The one way a descriptor the program wrote can fail to decode: polymorphic
                    // recursion that made the type deeper than the decoder reads.
                    return Err(self.panic(
                        fiber,
                        span,
                        "the type this call was made for is nested too deeply to be read at run time (generic recursion that builds a bigger type at every level, more than 256 deep)",
                    ));
                }
            }
        } else {
            type_args
        };
        let installed = self
            .host_impls
            .fns
            .get(id.0 as usize)
            .cloned()
            .flatten()
            .zip(self.core.host.bodies.get(id.0 as usize).cloned());
        let Some((imp, body)) = installed else {
            self.release_all(args);
            return Err(self.internal(fiber, span, "a host function is not installed"));
        };
        if fiber.visible_depth() >= self.max_depth {
            self.release_all(args);
            return Err(self.overflow(fiber, span));
        }
        if let Err(ctl) = self.step(fiber, span) {
            self.release_all(args);
            return Err(ctl);
        }
        let shim = self.shim(id, &body);
        let base = fiber.top() as u32;
        fiber.frames.push(Frame {
            chunk: shim,
            pc: 0,
            base,
            ret: u32::MAX,
            kind: FrameKind::HostShim,
            noted: Some((0, span)),
            temps_mark: fiber.temps.len() as u32,
        });
        fiber.state.host_depth += 1;
        let outer_type_args = std::mem::replace(&mut self.core.host.type_args, type_args.to_vec());
        let step = if self.may_park(fiber, id) {
            stacks::run(self, fiber, imp, args)
        } else {
            let result = imp(self, fiber, &args);
            self.release_args(args);
            Step::Done(result)
        };
        match step {
            Step::Done(result) => {
                self.core.host.type_args = outer_type_args;
                self.finish_host_call(fiber, id, &body, type_args, span, result)
                    .map(Called::Done)
            }
            Step::Parked(parked) => {
                // Other code runs while the function waits: it sees the type arguments it had.
                let own = std::mem::replace(&mut self.core.host.type_args, outer_type_args);
                fiber.redo = false;
                fiber.pending_host =
                    Some(Box::new(HostCont::new(parked, id, body, own, span, dest)));
                Ok(Called::Parked)
            }
        }
    }

    /// The end of a call of host function `id`, whether it ended at once or after a pause: the
    /// frame and the depth of the call go, the result is checked against the function's type,
    /// and a fault becomes a panic or a cancellation. The trace of a panic includes the host
    /// function's frame, so it is popped after.
    pub(crate) fn finish_host_call(
        &mut self,
        fiber: &mut VmFiber,
        id: HostFnId,
        body: &Rc<Body>,
        type_args: &[Ty],
        span: Span,
        result: Result<Value, HostFault>,
    ) -> Eval {
        fiber.state.host_depth -= 1;
        // The host cancelled the run while the function ran (it blocked, or a callback it made
        // was cancelled and it went on, failed or panicked): the cancel takes effect as it
        // returns, whatever it returned, not thousands of steps later. Only the host's cancel:
        // a pool that stops lets the task in progress go on to its next safepoint, as before.
        // The memory limit and a coroutine's cancellation keep their own unwinding.
        let host_cancel_due = self.core.host_cancel_due(fiber.cancel_shielded());
        let outcome = match result {
            Ok(v) if host_cancel_due => {
                self.release(v);
                Err(self.cancel_unwind(fiber, span))
            }
            Err(HostFault::Panic(_) | HostFault::Message(_) | HostFault::Failure(_))
                if host_cancel_due =>
            {
                Err(self.cancel_unwind(fiber, span))
            }
            Ok(v) => match self
                .core
                .host_result_mismatch(id.0 as usize, body, type_args, &v)
            {
                None => Ok(v),
                Some(message) => {
                    self.release(v);
                    Err(self.panic(fiber, span, message))
                }
            },
            Err(HostFault::Panic(message) | HostFault::Message(message)) => {
                Err(self.panic(fiber, span, message))
            }
            Err(HostFault::Cancel) => {
                fiber.state.cancelling = true;
                Err(Ctl::Cancel)
            }
            Err(HostFault::Failure(info)) => Err(Ctl::Panic(info)),
            Err(HostFault::MemoryLimit) => Err(self.memory_exceeded(fiber, span)),
            Err(_) => Err(self.panic(fiber, span, "internal error: an unknown host fault")),
        };
        let shim = fiber.frames.pop();
        debug_assert!(
            shim.is_some_and(|f| f.kind == FrameKind::HostShim),
            "the host call's frame is not on top"
        );
        outcome
    }

    /// A hook of a host class (`Show`, `==`, `hash`), called by core on behalf of `print`, `==`,
    /// map and set lookups. It runs without a frame of its own, as in the tree-walker.
    pub(crate) fn run_host_hook(
        &mut self,
        fiber: &mut VmFiber,
        ty: TypeId,
        hook: HostHook,
        args: Vec<Value>,
    ) -> Result<Value, HostFault> {
        let hooks = self.host_impls.class_hooks.get(&ty);
        let hook = hooks.and_then(|h| match hook {
            HostHook::Show => h.show.clone(),
            HostHook::Eq => h.eq.clone(),
            HostHook::Hash => h.hash.clone(),
        });
        match hook {
            Some(hook) => {
                let result = hook(self, fiber, &args);
                self.release_args(args);
                result
            }
            None => {
                self.release_all(args);
                Err(HostFault::Message(
                    "internal error: the host class has no such hook".to_string(),
                ))
            }
        }
    }
}
