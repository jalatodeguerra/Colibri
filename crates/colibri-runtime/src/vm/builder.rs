//! Building a [`Vm`].

use std::io::Write;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use colibri_check::package::BuildCfg;
use colibri_core::clock::Clock;
#[cfg(not(target_family = "wasm"))]
use colibri_core::taskrun::TaskSpawner;
use colibri_syntax::SourceMap;

#[cfg(doc)]
use crate::NullWriter;
use crate::cap::{Cap, CapSet};
use crate::engine_vm;
#[cfg(doc)]
use crate::host::Registration;
use crate::tasks::{
    Launch, LineWriter, PoolStats, SharedOut, TaskPool, WorkerCfg, WorkerOut, WorkerSetup,
};
use crate::types::TypeRegistry;

use super::{DEFAULT_MAX_BACKGROUND_OPERATIONS, DEFAULT_MAX_CALL_DEPTH, Vm};

static NEXT_VM_ID: AtomicU64 = AtomicU64::new(0);

/// Configures a [`Vm`].
pub struct VmBuilder {
    stdout: Option<Box<dyn Write>>,
    stdout_null: bool,
    thread_free: bool,
    max_call_depth: usize,
    pub(super) native: Option<colibri_vm::NativeMode>,
    native_stack_budget: usize,
    max_background_operations: usize,
    trace_drops: bool,
    track_leaks: bool,
    pub(super) caps: CapSet,
    instruction_budget: Option<u64>,
    memory_limit: Option<u64>,
    coroutine_stack_size: Option<usize>,
    clock: Option<Box<dyn Clock>>,
    cfg: BuildCfg,
    compile_all: bool,
    rt_audit: Option<Rc<dyn colibri_vm::RtHooks>>,
    safepoint_slice: Option<u32>,
    worker_threads: Option<usize>,
    worker_extra_cap: Option<usize>,
    worker_setup: Option<WorkerSetup>,
    pub(super) shared_out: Option<SharedOut>,
}

impl VmBuilder {
    /// Turns the feature flag `name` on for the program's `@when(name)` items (DESIGN §3.6).
    /// With a `colibri.toml` the name must be declared in its `[features]` table.
    pub fn feature(mut self, name: &str) -> Self {
        self.cfg = self.cfg.with_feature(name);
        self
    }

    /// A release build: `@when(debug)` items are left out. The default is a debug build.
    pub fn release(mut self) -> Self {
        self.cfg = self.cfg.release();
        self
    }

    /// Sets every value `@when` conditions are decided with: the operating system, the
    /// architecture, `debug` and the feature flags ([`BuildCfg`]). The default is the platform
    /// the host runs on, a debug build and no flags beyond a manifest's `default` features.
    pub fn build_cfg(mut self, cfg: BuildCfg) -> Self {
        self.cfg = cfg;
        self
    }

    /// The size of the native stack of each coroutine (`go`), in bytes. The default is 16 MiB
    /// (DESIGN §14.3); the memory is reserved lazily and committed as the coroutine uses it.
    /// The evaluator panics with "stack overflow" before a coroutine uses more than three
    /// quarters of it, so deep recursion inside a coroutine needs a bigger size.
    ///
    /// On the bytecode VM a coroutine's own code lives on the heap, so this size is the one of the
    /// native stack that a host function runs on when a coroutine calls it (a function that is
    /// not marked [`Registration::no_await`]; the default is 1 MiB). A host function that needs
    /// more native stack than that, with deep recursion or large buffers on the stack, crashes
    /// the process with a stack overflow: raise the size, or call the function from the main
    /// fiber. The stacks are reserved lazily, a few are kept for reuse, and the engine measures
    /// callbacks into Colibri against three quarters of the size.
    pub fn coroutine_stack_size(mut self, bytes: usize) -> Self {
        self.coroutine_stack_size = Some(bytes);
        self
    }

    /// The clock behind `wait_real` and the event loop ([`Vm::run_event_loop`]). The default
    /// is the wall clock; tests inject a fake one to be deterministic.
    pub fn clock(mut self, clock: impl Clock + 'static) -> Self {
        self.clock = Some(Box::new(clock));
        self
    }

    /// Records the label of every class object as it is destroyed, for tests of drop order
    /// (see [`Vm::take_drop_trace`]). Off by default.
    #[doc(hidden)]
    pub fn trace_drops(mut self, on: bool) -> Self {
        self.trace_drops = on;
        self
    }

    /// Turns on the leak detector's registry: every class object and closure made from now on
    /// is recorded (weakly, with where it was made) so that [`Vm::find_leaks`] can find
    /// reference cycles that nothing reaches. Off by default; a `Vm` that does not track pays
    /// one `Option` test per object made. See ARCHITECTURE §18.
    pub fn track_leaks(mut self, on: bool) -> Self {
        self.track_leaks = on;
        self
    }

    /// Where `print` writes. The default is the process's standard output. On the web build
    /// (`wasm32-unknown-unknown`) standard output goes nowhere, so a host must set a writer.
    pub fn stdout(mut self, writer: Box<dyn Write>) -> Self {
        self.stdout = Some(writer);
        self.stdout_null = false;
        self
    }

    /// `print` writes nowhere, here and in thread tasks: the output is dropped (what the
    /// program prints is still formatted; only the write is left out). An entry costs no system
    /// call and takes no lock for output. Replaces an earlier [`VmBuilder::stdout`] or
    /// [`VmBuilder::stdout_shared`]; a later one replaces this. The writer is [`NullWriter`].
    pub fn stdout_null(mut self) -> Self {
        self.stdout = Some(Box::new(crate::NullWriter));
        self.stdout_null = true;
        self.shared_out = None;
        self
    }

    /// Builds a thread-free `Vm`: one that runs only on the thread that calls it, never starts
    /// a thread and never blocks that thread waiting for another or for the clock. It is the
    /// configuration of the web build (`wasm32-unknown-unknown`), chosen at run time, and the
    /// foundation of a `Vm` that may be moved between threads between calls.
    ///
    /// What a thread-free `Vm` refuses, each as a Colibri panic whose message says the `Vm` is
    /// thread-free (the program can go on afterwards, and `defer`s run as for any panic):
    ///
    /// * thread tasks (`task.run`), and everything that needs the worker pool;
    /// * coroutines: `go`, `CoGroup.go` and the waits and joins that need one;
    /// * `wait` on the main fiber, which would run the event loop and block the thread;
    /// * `Channel`, `Shared` and `Mutex` values, however they are made: by the program, or by a
    ///   host function that returns a [`crate::StrChannel`];
    /// * background operations (`Ctx::run_async` and its variants, and so the std functions
    ///   that wait on files, processes and sockets): they fail with `no threads here`. So does
    ///   a host function's wait for an operation that another thread completes, unless it was
    ///   complete at once; the operation is cancelled.
    ///
    /// On the host side, [`Vm::tick`], [`Vm::start_entry`], [`Vm::load_from_deferred`],
    /// [`Vm::run_main_loop`] and the event loop methods return [`crate::Error::ThreadFree`]:
    /// there is nothing to tick. `Atomic`, `Ring` and the like (which share only atomics) are
    /// not refused.
    ///
    /// What it does not cover: threads that a host function or a standard module starts on its
    /// own (`colibri_std`'s `net`, `process`, `signals`, `http` and standard input each may
    /// start one). A host that needs a thread-free `Vm` installs only what it has audited.
    /// [`VmBuilder::worker_threads`], [`VmBuilder::worker_setup`] and
    /// [`VmBuilder::worker_extra_cap`] have no effect. Compatible with every other setting,
    /// including [`VmBuilder::max_background_operations`] (which then bounds nothing: no
    /// operation starts).
    pub fn thread_free(mut self) -> Self {
        self.thread_free = true;
        self
    }

    /// When hot code is compiled to machine code: [`NativeMode::Off`] (the default),
    /// [`NativeMode::Auto`] (after about a thousand calls or loop trips) or
    /// [`NativeMode::Always`] (the first time it runs, for tests). Without the `native` feature
    /// of `colibri-vm` the mode has no effect ([`NATIVE_AVAILABLE`]). The code is compiled in
    /// each isolate that runs it, and its memory is not counted against a memory limit.
    pub fn native(mut self, mode: colibri_vm::NativeMode) -> Self {
        self.native = Some(mode);
        self
    }

    /// How many Colibri calls may be active at once before a "stack overflow" panic. Colibri
    /// calls live in a heap frame stack and use no Rust stack.
    pub fn max_call_depth(mut self, depth: usize) -> Self {
        self.max_call_depth = depth.max(1);
        self
    }

    /// How many bytes of Rust stack the engine may use below the point where the host calls
    /// in (mostly host calls that call back into Colibri), before a deep recursion panics with
    /// "stack overflow" instead of crashing the host. The default is 1 MiB, which fits a default test thread; on a thread with a
    /// bigger stack raise it to a little below that stack's size, together with
    /// [`VmBuilder::max_call_depth`].
    pub fn native_stack_budget(mut self, bytes: usize) -> Self {
        self.native_stack_budget = bytes;
        self
    }

    /// How many background operations the program may have running at once, counting every
    /// isolate of it (the main `Vm` and its task workers). Such an operation is a call that waits
    /// on a thread of its own: a child process, a file operation, an HTTP request, a listener.
    /// One past the limit fails at once with a panic that names the limit, and none of it runs;
    /// nothing ever waits for a slot. The default is [`DEFAULT_MAX_BACKGROUND_OPERATIONS`]; the
    /// least is 1 (a `count` of 0 is raised to 1).
    pub fn max_background_operations(mut self, count: usize) -> Self {
        self.max_background_operations = count.max(1);
        self
    }

    /// Lets scripts use host items that need this capability (and `extern` blocks, for
    /// [`Cap::Ffi`]). The default is none (EMBEDDING §5).
    pub fn allow(mut self, cap: Cap) -> Self {
        self.caps.insert(cap);
        self
    }

    /// Grants every capability: for trusted scripts, and the `colibri` tool.
    pub fn allow_all(mut self) -> Self {
        self.caps = CapSet::all();
        self
    }

    /// A limit on the work one entry from the host may do: `call`, `load` and `run_main` each
    /// get this many steps. A step is a statement, a call, a loop iteration, or an element
    /// visited by a looping built-in; the count is approximate and engine-specific, and the
    /// only guarantee is that unbounded work runs out. See [`Vm::set_instruction_budget`].
    pub fn instruction_budget(mut self, steps: u64) -> Self {
        self.instruction_budget = Some(steps);
        self
    }

    /// Makes the bytecode VM compile every function when a program is loaded, patched or
    /// extended, instead of at its first call, and panic on a function that does not compile
    /// (a bug: the checker accepted the program). For test suites, so that such a bug surfaces
    /// at once and not in the one run that reaches the function. A body over the VM's own
    /// limits (registers, call sites) is the program's size, not a bug: it is left to its first
    /// call, which panics plainly.
    #[doc(hidden)]
    pub fn compile_all_at_load(mut self, on: bool) -> Self {
        self.compile_all = on;
        self
    }

    /// Audits the calls into `@realtime` functions that code which is not `@realtime` makes (real-time
    /// design 6.4; `colibri test --realtime`): `hooks` runs at the two ends of each such call, with
    /// nothing added to any other call. The program is loaded after this, and the `Vm` should run
    /// the interpreter ([`colibri_vm::NativeMode::Off`]): native code is not a run of the
    /// reference. Thread tasks are not audited.
    pub fn realtime_audit(mut self, hooks: Rc<dyn colibri_vm::RtHooks>) -> Self {
        self.rt_audit = Some(hooks);
        self
    }

    /// Limits the memory this `Vm`'s entries may hold to `bytes` (approximately: see
    /// [`Vm::set_memory_limit`]). **The program must have installed the counting allocator**
    /// ([`crate::CountingAlloc`]) as its global allocator, or [`VmBuilder::build`] panics, with a
    /// message that says how.
    pub fn memory_limit(mut self, bytes: u64) -> Self {
        self.memory_limit = Some(bytes);
        self
    }

    /// Counts the budget in slices of `steps` and runs a (test-only) safepoint at each end, so
    /// that tests can check that nothing observable depends on the slice. See
    /// [`Vm::safepoints_run`].
    #[doc(hidden)]
    pub fn safepoint_slice(mut self, steps: u32) -> Self {
        self.safepoint_slice = Some(steps);
        self
    }

    /// How many threads run thread tasks (DESIGN §14.1): the default is the number of cores
    /// (`std::thread::available_parallelism`). The threads are not started until the first task
    /// runs, and each builds its own `Vm` of the program on its first task and keeps it.
    /// There are no thread tasks on the web.
    pub fn worker_threads(mut self, threads: usize) -> Self {
        self.worker_threads = Some(threads.max(1));
        self
    }

    /// Lowers the most temporary threads the pool lends to waiting tasks at a time (256 by
    /// default), so that a test reaches the limit without starting 256 threads.
    #[doc(hidden)]
    pub fn worker_extra_cap(mut self, threads: usize) -> Self {
        self.worker_extra_cap = Some(threads);
        self
    }

    /// Registers what thread tasks may call. `setup` runs on the fresh `Vm` of every worker, on
    /// the worker's thread, before the program is loaded into it: it registers host functions,
    /// types and state like the host does for its main `Vm` (the CLI passes
    /// `colibri_std::install` with every capability). A host function that the main `Vm` has and
    /// `setup` does not register is still declared in a worker, so programs check the same
    /// there, but calling it panics: `` `f` is not available in a thread task (the host did not
    /// register it for workers) ``. What `setup` registers must be declared identically on the
    /// main `Vm`, or the worker refuses to start. The capabilities of the main `Vm` apply.
    pub fn worker_setup(
        mut self,
        setup: impl std::ops::Fn(&mut Vm) + Send + Sync + 'static,
    ) -> Self {
        self.worker_setup = Some(Arc::new(setup));
        self
    }

    /// Like [`VmBuilder::stdout`] for a writer that threads may share: `print` in thread tasks
    /// writes to it too, whole lines at a time under a lock. [`VmBuilder::stdout`] takes any
    /// writer, but a writer that is not `Send` cannot be reached from a worker, so thread
    /// tasks write to the process's standard output instead.
    pub fn stdout_shared(mut self, writer: Box<dyn Write + Send>) -> Self {
        self.shared_out = Some(Arc::new(std::sync::Mutex::new(writer)));
        self.stdout_null = false;
        self
    }

    pub fn build(self) -> Vm {
        let (out, worker_out): (Box<dyn Write>, WorkerOut) = match (self.shared_out, self.stdout) {
            (Some(shared), _) => (
                Box::new(LineWriter::new(Arc::clone(&shared))),
                WorkerOut::Shared(shared),
            ),
            (None, Some(writer)) if self.stdout_null => (writer, WorkerOut::Null),
            (None, Some(writer)) => (writer, WorkerOut::Process),
            (None, None) => (Box::new(std::io::stdout()), WorkerOut::Process),
        };
        let mut engine = engine_vm::new_engine(out, self.max_call_depth, self.native_stack_budget);
        engine.set_compile_all(self.compile_all);
        engine.set_rt_guard(self.rt_audit.clone());
        if let Some(mode) = self.native {
            engine.set_native(mode);
        }
        engine.core_mut().set_trace_drops(self.trace_drops);
        engine.core_mut().set_track_leaks(self.track_leaks);
        engine
            .core_mut()
            .set_instruction_budget(self.instruction_budget);
        if let Some(bytes) = self.memory_limit {
            colibri_core::mem::require_installed("a memory limit");
            engine.core_mut().set_memory_limit(Some(bytes));
        }
        if let Some(every) = self.safepoint_slice.and_then(std::num::NonZeroU32::new) {
            engine
                .core_mut()
                .want_safepoints(colibri_core::safepoint::SafepointKind::Debugger, every);
        }
        if let Some(size) = self.coroutine_stack_size {
            engine.core_mut().sched.set_stack_size(size);
            engine.set_host_stack_size(size);
        }
        if let Some(clock) = self.clock {
            engine.core_mut().sched.set_clock(clock);
        }
        let id = NEXT_VM_ID.fetch_add(1, Ordering::Relaxed);
        engine.core_mut().set_vm_id(id);
        let op_budget = colibri_core::external::OpBudget::new(self.max_background_operations);
        let threads = !cfg!(target_family = "wasm") && !self.thread_free;
        engine.core_mut().set_thread_free(self.thread_free);
        *engine.core_mut().sched.ext() = colibri_core::external::Externals::with_budget_and_threads(
            Arc::clone(&op_budget),
            threads,
        );
        let stats = Arc::new(PoolStats::default());
        let workers = WorkerCfg {
            op_budget,
            threads: self.worker_threads,
            threads_supported: threads,
            setup: self.worker_setup,
            out: worker_out,
            caps: self.caps,
            max_call_depth: self.max_call_depth,
            native: self.native,
            track_leaks: self.track_leaks,
            max_extra: self
                .worker_extra_cap
                .unwrap_or(crate::tasks::MAX_EXTRA_THREADS),
        };
        let launch = Rc::new(Launch::new(TaskPool::new(workers, Arc::clone(&stats))));
        // On the web there is no pool to hand tasks to: without the coercion to the trait object
        // the pool's code is unreachable, and the linker leaves it out.
        #[cfg(not(target_family = "wasm"))]
        if !self.thread_free {
            engine
                .core_mut()
                .set_task_spawner(Some(Rc::clone(&launch) as Rc<dyn TaskSpawner>));
        }
        Vm {
            sources: Rc::new(SourceMap::new()),
            engine,
            program: None,
            warnings: Vec::new(),
            warning_hook: None,
            test_start_hook: None,
            id,
            epoch: 0,
            native_stack_budget: self.native_stack_budget,
            caps: self.caps,
            registry: TypeRegistry::new(),
            host_fns: Vec::new(),
            no_await: Vec::new(),
            host_consts: Vec::new(),
            bound: Vec::new(),
            modules: Vec::new(),
            pending: Vec::new(),
            source_modules: Vec::new(),
            bulk: false,
            failed: Vec::new(),
            registering: Vec::new(),
            reload: None,
            entry: None,
            entry_pending: false,
            cfg: self.cfg,
            stats: Arc::clone(&stats),
            worker_launch: None,
            cancel: None,
            stop: None,
            track_leaks: self.track_leaks,
            worker_leaks: Vec::new(),
            launch,
        }
    }
}

impl Vm {
    pub fn builder() -> VmBuilder {
        VmBuilder {
            stdout: None,
            stdout_null: false,
            thread_free: false,
            max_call_depth: DEFAULT_MAX_CALL_DEPTH,
            native: None,
            native_stack_budget: colibri_vm::DEFAULT_NATIVE_STACK_BUDGET,
            max_background_operations: DEFAULT_MAX_BACKGROUND_OPERATIONS,
            trace_drops: false,
            track_leaks: false,
            caps: CapSet::none(),
            instruction_budget: None,
            memory_limit: None,
            coroutine_stack_size: None,
            clock: None,
            cfg: BuildCfg::default(),
            compile_all: false,
            rt_audit: None,
            safepoint_slice: None,
            worker_threads: None,
            worker_extra_cap: None,
            worker_setup: None,
            shared_out: None,
        }
    }

    /// A `Vm` printing to the process's standard output.
    pub fn new() -> Vm {
        Vm::builder().build()
    }
}
