//! Cancelling a run from another thread (EMBEDDING §5).

use std::sync::Arc;
use std::time::Duration;

use colibri_core::cancel::HostCancel;
use colibri_core::external::Waker;

/// Ends the run of a [`Vm`](crate::Vm) that is in progress, from any thread, from
/// [`Vm::cancel_handle`](crate::Vm::cancel_handle).
///
/// [`CancelHandle::cancel`] makes the run end with [`Error::Cancelled`](crate::Error::Cancelled),
/// distinct from [`Error::BudgetExhausted`](crate::Error::BudgetExhausted):
///
/// - Code that is running stops at its next safepoint (within a few thousand steps), or when the
///   host function it is in returns: a blocking host function is not interrupted, but the run
///   ends as soon as it returns. `time.sleep` ends at once (it waits with
///   [`CancelHandle::wait`]).
/// - A program that waits does not wait out its time: `wait(seconds)` on the main fiber or in a
///   coroutine, `join`, a channel receive or send, `select`, a `Mutex` lock, a host call that
///   waits for a background operation ([`Ctx::run_async`](crate::Ctx::run_async); the operation
///   is given up), and the sleep of [`Vm::run_event_loop`](crate::Vm::run_event_loop).
/// - The program unwinds as after a panic that it cannot catch: its `defer` statements and
///   `Drop` hooks run, and they run to their end (a `defer` that waits or works a while is not
///   cut short by the same cancel). A second [`CancelHandle::cancel`] of the same run stops
///   them too, so that a `defer` that never ends cannot keep a cancelled run going. Only the
///   cancel's own unwinding is shielded: the `defer`s of a panic, or of a coroutine that
///   [`Vm::cancel_coroutines`](crate::Vm::cancel_coroutines) ends, stop at the first cancel.
/// - A cancel inside a callback (a host function calling back into the script) ends the whole
///   run, not only the callback: the callback returns `Err(Error::Cancelled)` to the host
///   function, and the script that called the host function stops as the host function
///   returns, whatever it returned.
///
/// A cancel is for the run in progress: the outermost entry from the host (`run_main`, a
/// `call`, `tick`, `load_source`, ...) or a [`Vm::run_event_loop`](crate::Vm::run_event_loop)
/// with its ticks. One made while nothing runs, or one that arrives after the run is over (it
/// lost the race with the run's end), does nothing: it never ends a later run. The `Vm` stays
/// usable after a cancelled run.
///
/// What a cancelled run leaves behind:
///
/// - Coroutines that the run started and that were waiting stay alive (as after a panic):
///   another `run_event_loop` or `tick` would resume them. [`Vm::cancel_coroutines`](crate::Vm::cancel_coroutines)
///   ends them, running their `defer`s.
/// - Thread tasks (`task.run`) that the run started are not stopped: a `join` on them is
///   cancelled, but a task on a worker thread runs until it ends, or until
///   [`Vm::shutdown`](crate::Vm::shutdown) (or dropping the `Vm`) stops the pool.
///
/// A real budget overrun is still [`Error::BudgetExhausted`](crate::Error::BudgetExhausted).
#[derive(Clone)]
pub struct CancelHandle {
    state: Arc<HostCancel>,
    waker: Waker,
    /// Given by `Ctx::cancel_handle` in a `defer` of the cancel's own unwinding: `wait` ends
    /// only for a second cancel.
    shielded: bool,
}

impl CancelHandle {
    pub(crate) fn new(state: Arc<HostCancel>, waker: Waker) -> Self {
        CancelHandle {
            state,
            waker,
            shielded: false,
        }
    }

    pub(crate) fn shielded(mut self, shielded: bool) -> Self {
        self.shielded = shielded;
        self
    }

    /// Cancels the run in progress: whether there was one (an already cancelled run counts).
    /// It does not wait for the run to end, and it may be called more than once and from any
    /// thread. With no run in progress it does nothing.
    ///
    /// The first cancel of a run lets the `defer`s it unwinds through run to their end; a
    /// second cancel of the same run stops those too, at their next safepoint, wait or host
    /// return (a watchdog that cancels again after a grace of its own choosing ends even a
    /// `defer` that never ends).
    ///
    /// `true` says that a run was in progress, not that it will return `Cancelled`: a run that
    /// ends before its next safepoint, wait or host return ends as it would have.
    pub fn cancel(&self) -> bool {
        let cancelled = self.state.request();
        if cancelled {
            self.waker.wake();
        }
        cancelled
    }

    /// Whether the run in progress was cancelled (and has not ended yet).
    pub fn is_cancelled(&self) -> bool {
        self.state.requested()
    }

    /// Whether a run of the `Vm` is in progress.
    pub fn is_running(&self) -> bool {
        self.state.running()
    }

    /// Blocks the calling thread until the run is cancelled or `timeout` passes, and says
    /// whether it was cancelled. For a host function that blocks: it waits on this (in slices,
    /// or for its whole timeout) instead of sleeping, and the run then ends when it returns.
    /// [`Ctx::cancel_handle`](crate::Ctx::cancel_handle) gives the handle inside a host function.
    pub fn wait(&self, timeout: Duration) -> bool {
        self.state.wait_due(timeout, self.shielded)
    }
}

impl std::fmt::Debug for CancelHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelHandle")
            .field("running", &self.is_running())
            .field("cancelled", &self.is_cancelled())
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
