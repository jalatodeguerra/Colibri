//! Panics and the instruction budget, for any [`Engine`].

use colibri_syntax::{FileId, Span};

use crate::ctl::{Ctl, PanicInfo};
use crate::engine::Engine;
use crate::host::HostFault;

/// Making panics and counting steps. Blanket-implemented for every engine, so
/// `self.panic(fiber, span, "...")` and `self.step(fiber, span)` read as they always did.
#[doc(hidden)]
pub trait Protocol: Engine {
    /// Creates a panic at `span`, capturing the Colibri stack as it is now.
    fn panic(&self, fiber: &mut Self::Fiber, span: Span, message: impl Into<String>) -> Ctl {
        let span = Self::visible_span(fiber, span);
        Self::note_position(fiber, span);
        let stack = self.stack_trace(fiber);
        Ctl::Panic(Box::new(PanicInfo {
            message: message.into(),
            span,
            stack,
            notes: Vec::new(),
            budget: false,
            debug_serial: 0,
            memory: None,
        }))
    }

    /// Native code is about to call user code (a hook, a `next`, an error's `message`): a
    /// coroutine cannot pause until [`Protocol::leave_native`] (`FiberState::native_depth`).
    #[inline]
    fn enter_native(fiber: &mut Self::Fiber) {
        Self::fiber_state_mut(fiber).native_depth += 1;
    }

    /// The call that [`Protocol::enter_native`] announced is over, however it ended.
    #[inline]
    fn leave_native(fiber: &mut Self::Fiber) {
        let state = Self::fiber_state_mut(fiber);
        state.native_depth = state.native_depth.saturating_sub(1);
    }

    /// A panic for a state the checker should have made impossible.
    fn internal(&self, fiber: &mut Self::Fiber, span: Span, what: &str) -> Ctl {
        self.panic(fiber, span, format!("internal error: {what}"))
    }

    /// The control flow a failed host function or host hook ends the running operation with:
    /// a panic at the position of the innermost frame, or cancellation.
    fn host_fault_ctl(&mut self, fiber: &mut Self::Fiber, fault: HostFault) -> Ctl {
        match fault {
            HostFault::Panic(message) | HostFault::Message(message) => {
                let span = Self::position(fiber).unwrap_or(Span::new(FileId(0), 0, 0));
                self.panic(fiber, span, message)
            }
            HostFault::Cancel => {
                Self::fiber_state_mut(fiber).cancelling = true;
                Ctl::Cancel
            }
            HostFault::Failure(info) => Ctl::Panic(info),
            HostFault::MemoryLimit => {
                let span = Self::position(fiber).unwrap_or(Span::new(FileId(0), 0, 0));
                self.memory_exceeded(fiber, span)
            }
        }
    }

    /// Asks whether `bytes` more fit under the memory limit, before a built-in allocates in
    /// proportion to an argument. Costs one comparison when no limit is set.
    #[inline]
    fn mem_reserve(
        &mut self,
        fiber: &mut Self::Fiber,
        span: Span,
        bytes: usize,
    ) -> crate::ctl::Eval<()> {
        if self.core().mem_reserve(bytes) {
            Ok(())
        } else {
            Err(self.memory_exceeded(fiber, span))
        }
    }

    /// The memory limit was passed: the panic that unwinds with a grace and reaches the host as
    /// `Error::MemoryLimit`. The first one begins the grace, the second ends it.
    #[cold]
    #[inline(never)]
    fn memory_exceeded(&mut self, fiber: &mut Self::Fiber, span: Span) -> Ctl {
        // A host function that says the limit was passed when none is set has made a mistake:
        // an ordinary panic says so, and no grace begins.
        if self.core().memory_limit().is_none() {
            return self.panic(
                fiber,
                span,
                "a host function reported that the memory limit was passed, but none is set",
            );
        }
        let limit = self.core_mut().exhaust_memory();
        let message = crate::mem::limit_message(limit);
        match self.panic(fiber, span, message) {
            Ctl::Panic(mut info) => {
                info.budget = true;
                info.memory = Some(limit);
                Ctl::Panic(info)
            }
            other => other,
        }
    }

    /// Counts one step; `Err` when the budget is used up.
    #[inline(always)]
    fn step(&mut self, fiber: &mut Self::Fiber, span: Span) -> crate::ctl::Eval<()> {
        let budget = &mut self.core_mut().budget;
        budget.left -= 1;
        if budget.left < 0 {
            return self.step_over(fiber, span);
        }
        Ok(())
    }

    /// Counts `n` steps at once (a built-in that loops over `n` elements).
    #[inline]
    fn charge(&mut self, fiber: &mut Self::Fiber, span: Span, n: usize) -> crate::ctl::Eval<()> {
        let budget = &mut self.core_mut().budget;
        budget.left = budget
            .left
            .saturating_sub(i64::try_from(n).unwrap_or(i64::MAX));
        if budget.left < 0 {
            return self.step_over(fiber, span);
        }
        Ok(())
    }

    /// [`Self::charge`] for a built-in that works on `bytes` bytes (0 for a collection): when it
    /// is the call that uses the budget up and it is a large one, the error says so, so that
    /// the report does not suggest an endless loop.
    fn charge_bulk(
        &mut self,
        fiber: &mut Self::Fiber,
        span: Span,
        n: usize,
        op: colibri_check::hir::Builtin,
        bytes: usize,
    ) -> crate::ctl::Eval<()> {
        match self.charge(fiber, span, n) {
            Err(Ctl::Panic(mut info)) if info.budget && n >= BULK_NOTE => {
                let of = if bytes > 0 {
                    format!(" of {bytes} bytes")
                } else {
                    String::new()
                };
                info.notes.push(format!(
                    "the last call, `{}`{of}, cost {n} steps",
                    crate::builtin::op_label(op)
                ));
                Err(Ctl::Panic(info))
            }
            other => other,
        }
    }

    /// The window of the budget ended below zero after a step was counted. When only a slice
    /// ended, the safepoint runs and the step stands; when the budget is used up, `Err`.
    #[cold]
    #[inline(never)]
    fn step_over(&mut self, fiber: &mut Self::Fiber, span: Span) -> crate::ctl::Eval<()> {
        if self.core_mut().slice_ended() {
            return self.safepoint(fiber);
        }
        Err(self.budget_exhausted(fiber, span))
    }

    /// The unwinding of code that must stop (`Core::cancel_due`): the host's
    /// cancellation is a panic of its own ([`crate::cancel::CANCELLED_MESSAGE`]) that the program
    /// cannot catch and that leaves the budget alone, so the `defer`s run as after any panic; a
    /// pool's stop (or `Vm::stop_handle`) is an exhausted budget, as it always was.
    #[cold]
    #[inline(never)]
    fn cancel_unwind(&mut self, fiber: &mut Self::Fiber, span: Span) -> Ctl {
        if self.core().cancelled_flag() || !self.core().host_cancel_requested() {
            return self.budget_exhausted(fiber, span);
        }
        match self.panic(fiber, span, crate::cancel::CANCELLED_MESSAGE) {
            Ctl::Panic(mut info) => {
                info.budget = true;
                Ctl::Panic(info)
            }
            other => other,
        }
    }

    #[cold]
    #[inline(never)]
    fn budget_exhausted(&mut self, fiber: &mut Self::Fiber, span: Span) -> Ctl {
        self.core_mut().exhaust_budget();
        match self.panic(fiber, span, "the instruction budget is exhausted") {
            Ctl::Panic(mut info) => {
                info.budget = true;
                Ctl::Panic(info)
            }
            other => other,
        }
    }
}

/// A charge of this many steps or more is named in the error when it uses the budget up.
const BULK_NOTE: usize = 10_000;

impl<E: Engine> Protocol for E {}
