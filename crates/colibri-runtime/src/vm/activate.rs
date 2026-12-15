//! Handing an object graph to compiled code, and taking it back (the realtime design's 8.3).
//!
//! [`Vm::quiesce`] is always there. [`Vm::activate`] and [`Vm::deactivate`] need the `aot`
//! feature (and a target that supports it): the walk, the private frozen copies and the guard
//! restore are `colibri_vm::activate`'s, this is only the embedding-side door. (The walk itself
//! needs no Cranelift: the gate is the API's, until the runner uses it, row 12 part 2.)

pub use colibri_vm::{QuiesceError, QuiesceReport};

use super::Vm;

impl Vm {
    /// Drops what finished calls left in the main fiber's registers, so that nothing but the
    /// graph handed to compiled code refers to its objects (design 8.3). Call it between
    /// entries, from the thread that owns the `Vm`, after the host has dropped its own `Value`s
    /// of the graph.
    ///
    /// # Errors
    ///
    /// [`QuiesceError::EntryRunning`] when an entry is running or was started and has not ended
    /// ([`Vm::quiescence`]); [`QuiesceError::FramesLive`] when the main fiber has frames.
    pub fn quiesce(&mut self) -> Result<QuiesceReport, QuiesceError> {
        if self.quiescence().entry_running {
            return Err(QuiesceError::EntryRunning);
        }
        self.engine.quiesce()
    }
}

#[cfg(aot_tier)]
pub use self::token::{ActivateError, Activation, ActivationStats};

#[cfg(aot_tier)]
mod token {
    use colibri_vm::activate as vm;

    use super::Vm;
    use crate::Value;

    pub use vm::{ActivateError, ActivationStats};

    /// A graph that compiled code may run on: what [`Vm::activate`] returns and
    /// [`Vm::deactivate`] takes back. Dropping it without `deactivate` leaks the graph (it is
    /// never freed on a thread that does not own it).
    pub struct Activation(vm::Activation);

    impl Activation {
        /// The root object's address, for the compiled entry; `None` after a fault.
        pub fn root_addr(&self) -> Option<usize> {
            self.0.root_addr()
        }

        /// What the walk visited and copied.
        pub fn stats(&self) -> ActivationStats {
            self.0.stats()
        }

        /// Records that compiled code faulted: the graph may be half-written, so
        /// [`Activation::root_addr`] stops handing it out.
        pub fn mark_faulted(&mut self) {
            self.0.mark_faulted();
        }

        /// Whether [`Activation::mark_faulted`] was called.
        pub fn is_faulted(&self) -> bool {
            self.0.is_faulted()
        }

        /// Puts the guard words back as they were at activation (after a fault).
        pub fn restore_guards(&self) {
            self.0.restore_guards();
        }
    }

    impl Vm {
        /// Checks that `root` (an object, or an interface value over one) and everything it
        /// reaches is what compiled code expects, and makes the private frozen copies. `root`
        /// is consumed; on `Err` the graph is unchanged and released.
        ///
        /// # Errors
        ///
        /// [`ActivateError`] names the path to the first thing refused and why; while an entry is
        /// running ([`Vm::quiescence`]) the reason is that the machine is not idle.
        ///
        /// # Panics
        ///
        /// If no program is loaded.
        pub fn activate(&mut self, root: Value) -> Result<Activation, ActivateError> {
            let program = self.program.clone().expect("activate: no program loaded");
            if self.quiescence().entry_running {
                // As `Vm::quiesce`: an error, not the machine's debug-build panic on a live frame.
                self.engine.release_in_entry(root.0);
                return Err(ActivateError {
                    path: "root".to_string(),
                    reason: vm::Reason::Quiesce(colibri_vm::QuiesceError::EntryRunning),
                });
            }
            self.engine.activate(&program, root.0).map(Activation)
        }

        /// Takes the graph back: restores the guard words and frees everything the token owns,
        /// here, on the main thread.
        pub fn deactivate(&mut self, activation: Activation) {
            self.engine.deactivate(activation.0);
        }
    }
}
