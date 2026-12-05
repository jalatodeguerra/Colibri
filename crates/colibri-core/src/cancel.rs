//! A host's cancellation of the run in progress (`Vm::cancel_handle` in the runtime).
//!
//! The state is one atomic, so that a cancel from another thread and the end of the run cannot
//! race: a cancel only takes effect while a run is in progress (`Running` becomes `Requested` by
//! compare-and-exchange), and the end of the run puts the state back to `Idle` whatever it was.
//! A cancel made while nothing runs, or one that arrives after the run's last look at it, does
//! nothing, and in particular never ends a later run.

use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const IDLE: u8 = 0;
const RUNNING: u8 = 1;
const REQUESTED: u8 = 2;

/// The message of the panic a host's cancellation unwinds with. Together with
/// [`PanicInfo::budget`](crate::ctl::PanicInfo::budget) (the panic cannot be caught) it is how
/// the runtime tells a cancellation from an exhausted budget.
pub const CANCELLED_MESSAGE: &str = "the run was cancelled";

/// Whether the host cancelled the run of an engine, shared between the engine (which marks
/// when a run is in progress) and the host's handles (which request the cancel).
#[derive(Debug, Default)]
pub struct HostCancel {
    state: AtomicU8,
    /// How many runs are in progress on the engine's thread (an entry, and the host's event
    /// loop around its ticks); the outermost one sets and resets the state.
    depth: AtomicU32,
    lock: Mutex<()>,
    woken: Condvar,
}

impl HostCancel {
    pub fn new() -> Arc<Self> {
        Arc::new(HostCancel::default())
    }

    /// A run begins (or a nested one: only the outermost changes the state). The run ends when
    /// the guard is dropped, also by an unwind.
    pub fn enter(self: &Arc<Self>) -> RunGuard {
        if self.depth.fetch_add(1, Ordering::AcqRel) == 0 {
            self.state.store(RUNNING, Ordering::Release);
        }
        RunGuard(Arc::clone(self))
    }

    /// Cancels the run in progress: whether there was one to cancel (one that is cancelled
    /// already counts). Wakes [`HostCancel::wait`].
    pub fn request(&self) -> bool {
        match self
            .state
            .compare_exchange(RUNNING, REQUESTED, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => {
                let _held = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                self.woken.notify_all();
                true
            }
            Err(state) => state == REQUESTED,
        }
    }

    /// Whether the run in progress was cancelled.
    pub fn requested(&self) -> bool {
        self.state.load(Ordering::Acquire) == REQUESTED
    }

    /// Whether a run is in progress (cancelled or not).
    pub fn running(&self) -> bool {
        self.state.load(Ordering::Acquire) != IDLE
    }

    /// Blocks the calling thread until the run is cancelled or `timeout` passes: whether it was
    /// cancelled. For a host function that blocks (`time.sleep`).
    pub fn wait(&self, timeout: Duration) -> bool {
        let held = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let _held = self
            .woken
            .wait_timeout_while(held, timeout, |_| !self.requested())
            .unwrap_or_else(|e| e.into_inner());
        self.requested()
    }
}

/// A run in progress (see [`HostCancel::enter`]).
#[derive(Debug)]
pub struct RunGuard(Arc<HostCancel>);

impl Drop for RunGuard {
    fn drop(&mut self) {
        if self.0.depth.fetch_sub(1, Ordering::AcqRel) == 1 {
            // Whatever it was: a cancel that the run did not see is dropped with it.
            self.0.state.store(IDLE, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancel_counts_only_while_a_run_is_in_progress() {
        let c = HostCancel::new();
        assert!(!c.request(), "nothing runs");
        assert!(!c.requested());
        {
            let _run = c.enter();
            {
                let _nested = c.enter();
            }
            assert!(c.running(), "the nested end is not the run's end");
            assert!(c.request());
            assert!(c.requested());
            assert!(
                c.wait(Duration::from_secs(5)),
                "a cancelled run does not wait"
            );
        }
        assert!(!c.requested(), "the end of the run drops the cancel");
        let _next = c.enter();
        assert!(!c.requested(), "and the next run starts clean");
        assert!(!c.wait(Duration::from_millis(1)));
    }
}
