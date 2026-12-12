//! [`Quiescence`]: what stands between a `Vm` and being handed to another thread.

use super::{EntryStage, Vm};

/// What a `Vm` holds that ties it to the thread it runs on or to a call that is not over: the
/// preconditions for moving it to another thread between two calls (the realtime design's
/// 8.3.3). Every field is zero or `false` for a `Vm` that has a program loaded and is idle.
///
/// This reports facts; it does not make a `Vm` movable by itself (the types still say `!Send`).
/// It is `#[non_exhaustive]`: later fields (lent slots, a poisoned flag) are added as the things
/// they describe appear.
///
/// The `Rc`-holding objects that a host keeps outside the `Vm` (`Value`, `Handle<T>`,
/// `Ref<T>`; a `Fn` handle is only ids and is fine) cannot be counted from inside it, except
/// the `Callback`s ([`Quiescence::callbacks_alive`]); a host that moves a `Vm` must not hold
/// any.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Quiescence {
    /// No program is loaded.
    pub not_loaded: bool,
    /// An entry from the host is running now (the question is asked from a hook that runs
    /// inside one, a debugger's say), or the entry that [`Vm::start_entry`] began has not
    /// ended.
    pub entry_running: bool,
    /// The program was loaded with [`Vm::load_from_deferred`] and its entry has not been
    /// started.
    pub entry_pending: bool,
    /// Coroutines alive: started and neither finished nor cancelled. Each has a suspended fiber
    /// and may be parked on a native stack.
    pub coroutines: usize,
    /// Of the coroutines, how many wait for a time (`wait`, `wait_real`).
    pub timers: usize,
    /// Host calls parked on a native stack of their own: the live stacks that hold pointers into
    /// the `Vm`.
    pub parked_host_calls: usize,
    /// Thread tasks that have a handle in the program (running, or finished and not collected).
    pub tasks: usize,
    /// Background operations started and not collected or abandoned (a task's operation is
    /// counted here too).
    pub background_ops: usize,
    /// `Callback`s alive: each holds an `Rc` into the `Vm`.
    pub callbacks_alive: usize,
    /// Host objects borrowed now (a `Ref` or `RefMut` the host holds, or a call in progress).
    pub host_borrows: usize,
    /// Native-code activations running now.
    pub native_active: u32,
}

impl Quiescence {
    /// Whether nothing holds the `Vm` to its thread: every field is zero or `false`.
    pub fn is_quiescent(&self) -> bool {
        *self == Quiescence::default()
    }
}

impl Vm {
    /// What ties this `Vm` to the thread it is on, or to a call that is not over
    /// ([`Quiescence`]). It reads counters and takes no lock; call it between entries.
    pub fn quiescence(&self) -> Quiescence {
        let core = self.engine.core();
        let (parked_host_calls, native_active) = self.engine.live_native_state();
        Quiescence {
            not_loaded: !core.is_loaded(),
            entry_running: core.entry_depth() > 0
                || self
                    .entry
                    .as_ref()
                    .is_some_and(|run| run.stage != EntryStage::Over),
            entry_pending: self.entry_pending,
            coroutines: core.sched.coroutine_count(),
            timers: core.sched.timer_count(),
            parked_host_calls,
            tasks: core.task_count(),
            background_ops: core.sched.outstanding_operations(),
            callbacks_alive: core.callbacks_alive(),
            host_borrows: core.host_borrow_count(),
            native_active,
        }
    }
}
