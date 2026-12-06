//! Unwinding, frame-verification fallback, and call-limit / hook-folding helpers.

use std::rc::Rc;

use colibri_core::ctl::Ctl;
use colibri_core::prelude::*;
use colibri_core::value::ClosureObj;

use crate::bytecode::Chunk;
use crate::fiber::VmFiber;
use crate::machine::Machine;
use crate::unchecked;

impl Machine {
    /// The error of a call whose callee may not be run (see `Running::set_trusted`): the call
    /// fails like any panic at the call, and unwinds the usual way.
    #[cold]
    #[inline(never)]
    pub(crate) fn unrunnable(&mut self, fiber: &mut VmFiber, caller: &Chunk, pc: usize) -> Ctl {
        let span = caller.spans[pc - 1];
        self.internal(fiber, span, "a frame that cannot be run")
    }

    /// The top frame as the dispatch loop may run it, when it cannot run the frame it has: its
    /// chunk was not verified (the shim of a host call) or its pc is not an instruction. That
    /// never happens to frames the machine makes; this is what keeps the unchecked fetch from
    /// running anything else. The failure is an internal error that takes the usual way out: it
    /// unwinds (`catch`) frame by frame, so every pad runs and every frame is popped, until a
    /// frame can run (a landing pad) or the entry frame is gone (`Err`).
    #[cold]
    #[inline(never)]
    pub(super) fn runnable_top(
        &mut self,
        fiber: &mut VmFiber,
    ) -> Result<(unchecked::Running, usize, usize), Ctl> {
        loop {
            let top = fiber.frames.last().expect("exec needs a frame");
            let (base, pc) = (top.base as usize, top.pc as usize);
            if let Some(running) = unchecked::Running::new(Rc::clone(&top.chunk), pc) {
                return Ok((running, base, pc));
            }
            let span = Self::position(fiber).unwrap_or(colibri_syntax::Span::new(
                colibri_syntax::FileId(0),
                0,
                0,
            ));
            let ctl = self.internal(fiber, span, "a frame that cannot be run");
            // The frame that cannot be run is left without its pad (`skip_top`): nothing of it
            // runs, and the unwinding goes on from its caller.
            self.catch(fiber, ctl, true)?;
        }
    }

    /// Folds the panics of `Drop` hooks into the panic this frame's pad is running for.
    #[cold]
    #[inline(never)]
    pub(super) fn op_fold_hooks(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        pc: usize,
    ) -> Result<(), Ctl> {
        let idx = fiber.frames.len() - 1;
        let Some(inflight) = fiber.take_unwinding(idx) else {
            let span = chunk.spans[pc - 1];
            return Err(self.internal(fiber, span, "a hook fold outside a landing pad"));
        };
        let folded = self.fold_hook_panics(Err(*inflight));
        if let Err(ctl) = folded {
            fiber.set_unwinding(idx, Box::new(ctl));
        }
        Ok(())
    }

    /// A call that the depth or the window of the budget stops: refused, or (when only a slice
    /// ended) made, and then its safepoint runs, once the callee's frame is there. The call is
    /// charged to the caller, but a debugger that stops at every step stops inside the callee.
    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn push_call_slow(
        &mut self,
        fiber: &mut VmFiber,
        callee: Rc<Chunk>,
        new_base: usize,
        ret: usize,
        start: u32,
        caller: &Chunk,
        pc: usize,
        captures: Option<&ClosureObj>,
    ) -> Result<(), Ctl> {
        let slice_ended = self.call_refused(fiber, caller, pc)?;
        Self::push_frame(fiber, callee, new_base, ret, start);
        // Before the safepoint: that is where a debugger stops, and it reads the registers.
        if let Some(c) = captures {
            self.install_captures(fiber, new_base, c);
        }
        if slice_ended {
            self.safepoint(fiber)?;
        }
        Ok(())
    }

    /// A call that may not be made: too deep, or the window of the budget ended. `Ok(true)`
    /// when only a slice ended (its safepoint is due, and the call goes on); `Err` when the call
    /// is refused: too deep, or out of budget.
    #[cold]
    #[inline(never)]
    fn call_refused(
        &mut self,
        fiber: &mut VmFiber,
        caller: &Chunk,
        pc: usize,
    ) -> Result<bool, Ctl> {
        let span = caller.spans[pc - 1];
        if fiber.visible_depth() >= self.max_depth {
            Err(self.overflow(fiber, span))
        } else if self.core.slice_ended() {
            Ok(true)
        } else {
            Err(self.budget_exhausted(fiber, span))
        }
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn overflow(&mut self, fiber: &mut VmFiber, span: colibri_syntax::Span) -> Ctl {
        let message = format!("stack overflow: more than {} nested calls", self.max_depth);
        self.panic(fiber, span, message)
    }
}
