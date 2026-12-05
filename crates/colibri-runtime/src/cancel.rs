//! Cancelling a run from another thread (EMBEDDING §5).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use colibri_core::external::Waker;

/// Ends the run of a [`Vm`](crate::Vm) from any thread, from [`Vm::cancel_handle`](crate::Vm::cancel_handle).
///
/// [`CancelHandle::cancel`] makes whatever the `Vm` is doing end with [`Error::Cancelled`](crate::Error::Cancelled):
/// code that is running stops at its next safepoint (within a few thousand steps), and a program
/// that is waiting does not wait out its time: a `wait(seconds)` on the main fiber or in a
/// coroutine, a `join`, a channel receive or send, a `select`, and a host call that waits for a
/// background operation. The event loop ([`Vm::run_event_loop`](crate::Vm::run_event_loop)) is
/// woken from its sleep at once.
///
/// What a cancel returns:
///
/// - during [`Vm::run_main`](crate::Vm::run_main), [`Vm::call`](crate::Vm::call), [`Vm::tick`](crate::Vm::tick)
///   or a callback: that call returns `Err(Error::Cancelled)`, with the location and stack where the
///   script stopped, after its `defer` statements and `Drop` hooks ran;
/// - during [`Vm::run_event_loop`](crate::Vm::run_event_loop) (or its variants): the loop returns
///   `Err(Error::Cancelled)`. It carries a location when a coroutine was running and none when
///   the loop was asleep. The coroutines that are still alive stay alive (as after a panic in
///   the loop): [`Vm::cancel_coroutines`](crate::Vm::cancel_coroutines) or [`Vm::shutdown`](crate::Vm::shutdown) ends them.
///
/// A cancel is consumed by the run it ends, and the `Vm` stays usable: the next run is not
/// cancelled. A cancel that arrives while nothing runs is kept and ends the next run at once;
/// [`CancelHandle::reset`] takes it back. A real budget overrun is still
/// [`Error::BudgetExhausted`](crate::Error::BudgetExhausted).
///
/// A blocking host function, or `time.sleep`, is not interrupted: it ends when it ends, and the
/// cancel takes effect after it.
#[derive(Clone)]
pub struct CancelHandle {
    flag: Arc<AtomicBool>,
    waker: Waker,
}

impl CancelHandle {
    pub(crate) fn new(flag: Arc<AtomicBool>, waker: Waker) -> Self {
        CancelHandle { flag, waker }
    }

    /// Cancels the run of the `Vm` this handle belongs to. It does not wait for the run to
    /// end, and it may be called more than once and from any thread.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
        self.waker.wake();
    }

    /// Whether a cancel is pending: made, and not yet delivered to a run.
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    /// Takes back a cancel that no run has taken yet.
    pub fn reset(&self) {
        self.flag.store(false, Ordering::Release);
    }
}

impl std::fmt::Debug for CancelHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelHandle")
            .field("pending", &self.is_cancelled())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_handle_can_be_shared_between_threads() {
        fn is_send_sync<T: Send + Sync + Clone>() {}
        is_send_sync::<CancelHandle>();
    }
}
