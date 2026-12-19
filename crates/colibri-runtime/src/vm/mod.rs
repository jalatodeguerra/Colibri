//! The virtual machine a host embeds.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use colibri_check::hir::{HostFnId, Program};
use colibri_check::package::{BuildCfg, Entry, MemoryFs};
use colibri_check::types::Ty;
use colibri_core::host::HostFault;
use colibri_core::leaks::Leak;
use colibri_core::taskrun::TaskSpawner;
use colibri_core::value::Value as InterpValue;
use colibri_syntax::{Diagnostic, SourceMap};

use crate::cap::CapSet;
use crate::ctx::{Caller, Ctx, panic_error};
use crate::engine::{HostCx, HostFnImpl, RuntimeEngine};
use crate::error::{Error, Report};
use crate::host::payload_message;
use crate::iface::{ConstEntry, HostFnEntry};
use crate::reload::ReloadState;
use crate::tasks::{
    Launch, PendingTask, PoolStats, ProgramImage, Submission, TaskDone, TaskFailure, WorkerCfg,
    WorkerLaunch, WorkerOut,
};
use crate::types::TypeRegistry;

/// The default limit on nested Colibri calls (DESIGN §10.4 leaves the number open).
pub const DEFAULT_MAX_CALL_DEPTH: usize = 10_000;

/// How many background operations (process, file, HTTP and listen calls that wait on a thread) a
/// program may have running at once, by default; see [`VmBuilder::max_background_operations`].
pub const DEFAULT_MAX_BACKGROUND_OPERATIONS: usize = 1_024;

/// What `load_entry` does after checking.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LoadMode {
    /// Initialise the module and run the top-level statements.
    Run,
    /// Check every module of a package and run nothing ([`Vm::load_tests`]).
    Tests,
    /// Initialise the modules and run nothing else: the top-level statements and `main` are
    /// started by [`Vm::start_entry`] as coroutines ([`Vm::load_from_deferred`]).
    Deferred,
    /// Check a REPL session program, with every value in dependency order (it is not one file
    /// read top to bottom); the session runs it ([`Vm::session_commit`]).
    Session,
}

#[cfg(feature = "activate")]
mod activate;
mod builder;
mod event_loop;
mod load;
mod main_loop;
mod quiescence;
mod register;
mod session;
mod testing;
mod worker;

#[cfg(feature = "activate")]
pub use activate::{
    ActivateError, ActivateReason, Activation, ActivationPlan, ActivationStats, HashMismatch,
    ParamPlan, PlanError, ProgramId, RtShim, ShimTy, SlotLatch, check_handle_param, plan_of,
    program_id,
};
#[cfg(feature = "activate")]
pub use activate::{QuiesceError, QuiesceReport};
pub use builder::VmBuilder;
pub use main_loop::{Failed, LoopWaker, MainLoop, MainLoopError, RemoteLoop, Step};
pub use quiescence::Quiescence;
pub use register::{HostModule, Module};
pub use session::{SessionCheck, SessionError};
pub use testing::TestInfo;

/// See [`Vm::on_warnings`].
pub(super) type WarningHook = Box<dyn FnMut(&Report)>;
/// Called before each test of [`Vm::run_test`] ([`Vm::on_test_start`]).
pub(super) type TestStartHook = Box<dyn FnMut(&mut Vm, &TestInfo)>;

/// A program that was read and checked, not yet loaded.
pub(super) struct Checked {
    pub(super) sources: SourceMap,
    pub(super) program: Program,
    pub(super) warnings: Vec<Diagnostic>,
    /// The interface text of each host module the program was checked against.
    pub(super) iface: Vec<(String, String)>,
    /// What a thread task's worker builds its isolate from (not for sessions and test loads).
    pub(super) image: Option<ProgramImage>,
}

/// A Colibri virtual machine: one loaded program, its module-level state and an output writer.
pub struct Vm {
    pub(super) sources: Rc<SourceMap>,
    pub(super) engine: Box<dyn RuntimeEngine>,
    pub(super) program: Option<Rc<Program>>,
    pub(super) warnings: Vec<Diagnostic>,
    /// Called by a load with the warnings of a program that checked, before any of its code runs.
    pub(super) warning_hook: Option<WarningHook>,
    /// Called before each test, so the host can reset what it keeps in the `Vm`.
    pub(super) test_start_hook: Option<TestStartHook>,
    /// Distinguishes this `Vm` from every other, so a handle cannot be used on the wrong one.
    pub(super) id: u64,
    /// Bumped whenever the loaded program changes, which invalidates function handles.
    pub(super) epoch: u32,
    pub(super) native_stack_budget: usize,
    /// What `@when` conditions are decided with.
    pub(super) cfg: BuildCfg,
    pub(super) caps: CapSet,
    /// The structs and enums the host's functions mention.
    pub(super) registry: TypeRegistry,
    /// The registered host functions, in the order of their `HostFnId`s.
    pub(super) host_fns: Vec<HostFnEntry>,
    /// Standard modules whose functions never wait on anything outside the program, with the
    /// names (`f`, or `Class.*`) of the ones that may (see `Vm::no_await_module`).
    pub(super) no_await: Vec<(String, Vec<String>)>,
    /// The constants of named modules (`math.PI`).
    pub(super) host_consts: Vec<ConstEntry>,
    /// The names that `#[colibri::module]` bindings registered under (`__private::bind_module`),
    /// so the same binding cannot register twice, whatever it registers.
    pub(super) bound: Vec<String>,
    /// The named host modules (`vm.module("physics")`) that have something registered, in the
    /// order they got it. The default `host` module always exists and is not listed.
    pub(super) modules: Vec<String>,
    /// Standard modules declared with [`Vm::lazy_std_module`] and not registered yet, by their
    /// interface name (`std.fs`). They are in `modules` already, so the order of the modules
    /// does not depend on what a program imports.
    pub(super) pending: Vec<(String, LazyModule)>,
    /// Standard modules written in Colibri, by interface name (`std.vec`) and text.
    pub(super) source_modules: Vec<(String, &'static str)>,
    /// A module is being registered in one go: each registration skips the interface check,
    /// and the whole module is checked once at the end.
    pub(super) bulk: bool,
    /// Lazy modules whose registration failed (or is running), with the reason.
    pub(super) failed: Vec<(String, String)>,
    /// The lazy modules being registered right now, outermost first: a module that asks for
    /// one of them (through `uses`) is a cycle.
    pub(super) registering: Vec<String>,
    /// Where the program came from and which files it was built from, for
    /// [`Vm::reload_changed`]. Kept when a load fails, so that fixing the file loads it.
    pub(super) reload: Option<ReloadState>,
    /// The program's entry, when a host runs it as coroutines ([`Vm::start_entry`]).
    pub(super) entry: Option<EntryRun>,
    /// A program was loaded by [`Vm::load_from_deferred`] and its entry is not started yet.
    pub(super) entry_pending: bool,
    /// What the pool counts. Kept here as well so that it can be read after the pool is gone.
    pub(super) stats: Arc<PoolStats>,
    /// On a worker's `Vm`: where the tasks it starts are queued.
    pub(super) worker_launch: Option<Rc<WorkerLaunch>>,
    /// The handle [`Vm::cancel_handle`] gave out (there is one per `Vm`).
    pub(super) cancel: Option<crate::CancelHandle>,
    /// The flag [`Vm::stop_handle`] gave out (there is one per `Vm`).
    pub(super) stop: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Whether the leak detector is on (the builder's `track_leaks`).
    pub(super) track_leaks: bool,
    /// What the workers' isolates leaked, reported when the pool shut down at [`Vm::shutdown`].
    pub(super) worker_leaks: Vec<Leak>,
    /// The worker threads, which start with the first task, and what the workers build their
    /// isolates from. The engine holds the other end of it, to submit through. Last, so that
    /// it drops last: the threads are joined after everything else of the `Vm` is gone (see
    /// `Drop for Vm`).
    pub(super) launch: Rc<Launch>,
}

/// Where the entry of a program started by [`Vm::start_entry`] is.
pub(super) struct EntryRun {
    pub(super) stage: EntryStage,
    /// The handle of the coroutine of this stage.
    pub(super) handle: Option<InterpValue>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum EntryStage {
    /// The top-level statements of a script are running.
    Script,
    /// `main` is running.
    Main,
    /// Both are over.
    Over,
}

/// Registers a module that was declared lazily.
pub(super) type LazyModule = fn(&mut Vm) -> Result<(), Error>;

impl Drop for Vm {
    fn drop(&mut self) {
        // The engine goes after this, and shuts the program down: the handle must be let go
        // of before.
        self.release_entry();
        // Tasks that have not started never will. The pool, the last field, joins the threads
        // once the rest of the `Vm` is gone.
        self.launch.pool().close();
    }
}

impl Default for Vm {
    fn default() -> Self {
        Vm::new()
    }
}

impl Caller for Vm {
    fn ctx(&mut self) -> Ctx<'_> {
        Ctx::new(&mut *self.engine)
    }
}

impl Vm {
    pub(crate) fn eng(&self) -> &dyn HostCx {
        &*self.engine
    }

    pub(crate) fn eng_mut(&mut self) -> &mut dyn HostCx {
        &mut *self.engine
    }

    /// Sets what runs around every thread task of this isolate, so that the task sees the same
    /// world whichever thread runs it and whatever that thread ran before. `enter` is given the
    /// host state of type `T`, and the task's serial number (the same on every run of the
    /// program: the main program's tasks are numbered in the order they start, and the tasks a
    /// task starts from where they start), and returns what puts the state back when the task
    /// ends. The standard library seeds its random generator from it. Call it from
    /// [`VmBuilder::worker_setup`], on the worker's `Vm`.
    pub fn task_scope<T: 'static>(
        &mut self,
        enter: impl std::ops::Fn(&mut T, u64) -> Box<dyn FnOnce(&mut T)> + 'static,
    ) {
        self.engine
            .core_mut()
            .set_task_scope(Some(Rc::new(move |core, serial| {
                let Some(state) = core.state_mut::<T>() else {
                    return Box::new(|_| {});
                };
                let restore = enter(state, serial);
                Box::new(move |core| {
                    if let Some(state) = core.state_mut::<T>() {
                        restore(state);
                    }
                })
            })));
    }

    /// Stores host state of type `T`, which host functions reach through `cx.state_mut::<T>()`
    /// and the host between calls through [`Vm::state_mut`]. Returns the state it replaces.
    pub fn insert_state<T: 'static>(&mut self, value: T) -> Option<T> {
        self.engine.core_mut().insert_state(value)
    }

    /// The host state of type `T`.
    pub fn state_mut<T: 'static>(&mut self) -> Option<&mut T> {
        self.engine.core_mut().state_mut::<T>()
    }

    /// Takes host state of type `T` out of the `Vm`.
    pub fn remove_state<T: 'static>(&mut self) -> Option<T> {
        self.engine.core_mut().remove_state::<T>()
    }

    // ---- budget ----

    /// Sets the instruction budget: each outermost entry from the host (`call`, `load`,
    /// `run_main`) may take this many steps; `None` is unlimited. Calls a host function makes
    /// back into Colibri share the entry's budget. When it runs out, evaluation unwinds like a
    /// panic (so `defer` statements and `Drop` hooks run, for a grace of 10 000 more steps) and
    /// the call returns [`Error::BudgetExhausted`]; the `Vm` stays usable.
    pub fn set_instruction_budget(&mut self, steps: Option<u64>) {
        self.engine.core_mut().set_instruction_budget(steps);
    }

    /// How many safepoints ran (see [`VmBuilder::safepoint_slice`]).
    #[doc(hidden)]
    pub fn safepoints_run(&self) -> u64 {
        colibri_core::safepoint::SafepointKind::ALL
            .iter()
            .map(|k| self.engine.core().safepoint_hits(*k))
            .sum()
    }

    /// The steps the latest entry from the host used (including the grace after running out).
    pub fn steps_used(&self) -> u64 {
        self.engine.core().steps_used()
    }

    /// What the native tier has done on this `Vm` so far: all zero when the tier is off or not
    /// built ([`crate::NATIVE_AVAILABLE`]). For tests and tools, not part of the stable API.
    #[doc(hidden)]
    pub fn native_stats(&self) -> crate::NativeStats {
        self.engine.native_stats()
    }

    /// The bytes this `Vm`'s entries hold: what scripts and the host functions they call
    /// allocated during an entry and has not been freed yet, with a 16-byte prefix for each
    /// allocation. `None` unless the program installed [`crate::CountingAlloc`] as its global
    /// allocator, which is what makes the count possible.
    ///
    /// A value counts against the `Vm` that made it, wherever and whenever it is dropped, so the
    /// figure falls when the value dies even outside an entry. What the host allocated outside an
    /// entry is not counted, and neither is the `Vm`'s own bookkeeping made before its first entry.
    pub fn memory_used(&self) -> Option<u64> {
        self.engine.core().memory_used()
    }

    /// Sets the memory limit in bytes (`None` lifts it). Each isolate is limited separately. The
    /// main `Vm`'s entries may hold up to the limit themselves, not counting what its thread-pool
    /// workers hold, so a worker's memory never fails the main thread. A task in a worker fails
    /// with `TaskFailure::MemoryLimit` when the `Vm` and all its workers together
    /// ([`Vm::memory_used`]) hold more than the limit. So with workers, [`Vm::memory_used`] can
    /// reach about twice the limit: the workers up to the limit, then the main thread up to the
    /// limit on its own, each plus the overshoot described below; set the limit to about half
    /// of a hard cap. It is **approximate, with a bounded overshoot**, like
    /// the instruction budget: the program is checked every 4,096 steps, and the built-ins that
    /// allocate in proportion to an argument (`str.repeat`, `pad_left`, `join`, `fs.read`, an
    /// HTTP body, `json.decode`, concatenation) check before they allocate, so between two checks
    /// a program can pass the limit by what 4,096 steps allocate without such a built-in.
    ///
    /// When the limit is passed, evaluation unwinds like a panic: `defer` statements and `Drop`
    /// hooks run, with 1 MiB more than the failing isolate held when it was stopped (or than the limit, if
    /// that is more), measured the way its limit is, for
    /// them; past that they are skipped (plain releases still happen). The entry returns
    /// [`Error::MemoryLimit`] and the `Vm` stays usable. A coroutine that passes it ends the same
    /// way: [`Error::MemoryLimit`] reaches the host, a `join_result` never receives it and a
    /// joiner never takes it over. What a host function allocates during an entry counts.
    ///
    /// # Panics
    /// With `Some`, when the program has not installed the counting allocator
    /// ([`crate::CountingAlloc`]); the message says how. Call it between entries.
    pub fn set_memory_limit(&mut self, limit: Option<u64>) {
        if limit.is_some() {
            colibri_core::mem::require_installed("a memory limit");
        }
        self.engine.core_mut().set_memory_limit(limit);
    }

    /// Sets a function that each load, and each reload that restarts the program (not one that
    /// only patches function bodies), calls with the warnings of a program that checked, when
    /// there are any: after the check and before any code of the program runs (initialisers,
    /// an entry script's statements, `main`).
    pub fn on_warnings(&mut self, hook: impl FnMut(&Report) + 'static) {
        self.warning_hook = Some(Box::new(hook));
    }

    /// Warnings from the last successful load.
    pub fn warnings(&self) -> &[Diagnostic] {
        &self.warnings
    }

    /// The last warnings rendered with source snippets.
    pub fn render_warnings(&self, color: bool) -> String {
        Report {
            sources: (*self.sources).clone(),
            diagnostics: self.warnings.clone(),
            realtime: None,
        }
        .render(color)
    }

    /// The checked program that is loaded, for the tests of the ahead-of-time compiler
    /// (`colibri_vm::aot`), which compile from it. Not part of the embedding interface.
    #[doc(hidden)]
    pub fn program(&self) -> Option<&Program> {
        self.program.as_deref()
    }

    /// The checked program that is loaded, shared: what the hooks of
    /// [`VmBuilder::realtime_audit`] keep to name functions and compile them.
    #[doc(hidden)]
    pub fn program_shared(&self) -> Option<Rc<Program>> {
        self.program.clone()
    }

    /// The sources of the loaded program, shared (see [`Vm::program_shared`]).
    #[doc(hidden)]
    pub fn sources_shared(&self) -> Rc<SourceMap> {
        Rc::clone(&self.sources)
    }

    /// The sources of the loaded program.
    pub fn sources(&self) -> &SourceMap {
        &self.sources
    }

    /// The labels of the class objects destroyed so far, in order, when the `Vm` was built
    /// with [`VmBuilder::trace_drops`]; the trace is emptied. Test support.
    #[doc(hidden)]
    pub fn take_drop_trace(&mut self) -> Vec<String> {
        self.engine.core_mut().take_trace()
    }
}
