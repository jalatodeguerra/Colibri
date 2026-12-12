//! The context host code runs in: [`Ctx`] for host functions and conversions, and [`Caller`],
//! what `Fn::call` and `Callback::call` need to run Colibri code (EMBEDDING §0 A, §1).

use colibri_check::hir::{FnId, TypeDef};
use colibri_check::types::{Ty, TypeId};
use colibri_core::ctl::PanicInfo;
use colibri_syntax::Span;

use crate::convert::{ArgBuf, Value};
use crate::engine::HostCx;
use crate::error::{Error, Location, StackFrame};

/// What a host function (and every conversion) may use: the interpreter, the running fiber,
/// the host state. It is the same thing as [`Cx`] in the conversion traits.
///
/// A host function takes it as an optional first parameter: `|cx: &mut Ctx, x: i64| ..`.
pub struct Ctx<'a> {
    pub(crate) eng: &'a mut dyn HostCx,
    /// The host module of the function this context was made for: what a bare type name
    /// (`new_struct("Response", ..)`) means is that module's own type. `None` for the host
    /// calling into the script, where it means the default module's.
    pub(crate) module: Option<std::rc::Rc<str>>,
}

/// The payload of the Rust panic [`Ctx::raise`] starts: the trampoline turns it into a Colibri
/// panic with exactly this message.
pub(crate) struct RaisedPanic(pub String);

/// The payload of the Rust panic [`Ctx::reserve_memory`] starts when the limit would be passed.
pub(crate) struct RaisedMemory;

/// Why [`Ctx::try_await_completion`] gave no value.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incomplete {
    /// `start` returned this error: the operation never began and nothing waited. Also a wait
    /// that a thread-free `Vm` refuses (`no threads here`): `start` ran but did not complete
    /// the operation at once, and the operation was cancelled (its token's hooks ran).
    NotStarted(String),
    /// The completer was dropped without a result (the text says so).
    Dropped(String),
}

/// The payload of the Rust panic [`Ctx::run_async`] starts when its coroutine is cancelled.
pub(crate) struct RaisedCancel;

/// The payload of the Rust panic that carries another coroutine's failure out of a host
/// function whose wait on the main fiber ran the event loop (see
/// [`colibri_core::external::ExternalError::Failure`]).
pub(crate) struct RaisedFailure(pub(crate) Box<PanicInfo>);

/// The context of a conversion between Rust and Colibri values.
pub type Cx<'a> = Ctx<'a>;

/// Something that can run Colibri code: a [`crate::Vm`], or the [`Ctx`] of a host function that
/// wants to call back into the script it was called from.
pub trait Caller {
    /// The context to run in. Not for hosts to call.
    #[doc(hidden)]
    fn ctx(&mut self) -> Ctx<'_>;
}

impl Caller for Ctx<'_> {
    fn ctx(&mut self) -> Ctx<'_> {
        Ctx {
            eng: &mut *self.eng,
            module: self.module.clone(),
        }
    }
}

impl<'a> Ctx<'a> {
    pub(crate) fn new(eng: &'a mut dyn HostCx) -> Self {
        Ctx { eng, module: None }
    }

    /// The context of a function of host module `module`.
    pub(crate) fn in_module(eng: &'a mut dyn HostCx, module: std::rc::Rc<str>) -> Self {
        Ctx {
            eng,
            module: Some(module),
        }
    }

    /// The host state of type `T` (see [`crate::Vm::insert_state`]), if there is one.
    ///
    /// The borrow lasts as long as `&mut self`, so a host function cannot hold it across a call
    /// back into Colibri: the borrow checker enforces it.
    pub fn state_mut<T: 'static>(&mut self) -> Option<&mut T> {
        self.eng.core_mut().state_mut::<T>()
    }

    /// Stores host state of type `T`, returning the value it replaces.
    pub fn insert_state<T: 'static>(&mut self, value: T) -> Option<T> {
        self.eng.core_mut().insert_state(value)
    }

    /// Takes host state of type `T` out.
    pub fn remove_state<T: 'static>(&mut self) -> Option<T> {
        self.eng.core_mut().remove_state::<T>()
    }

    /// The `Vm`'s [`crate::CancelHandle`], if the host took one ([`crate::Vm::cancel_handle`]):
    /// a host function that blocks waits on [`crate::CancelHandle::wait`] instead of sleeping,
    /// so that a cancel ends the wait (and the run, when the function returns). `None` in a
    /// thread task's `Vm` and when the host took no handle.
    ///
    /// The handle is for the call in progress: called from a `defer` that the cancel's own
    /// unwinding runs, its `wait` does not end for that cancel (the `defer` runs to its end,
    /// as a `wait(seconds)` there does), only for a second one.
    pub fn cancel_handle(&mut self) -> Option<crate::CancelHandle> {
        let shielded = self.eng.cancel_shielded();
        let core = self.eng.core_mut();
        let state = std::sync::Arc::clone(core.host_cancel()?);
        Some(crate::CancelHandle::new(state, core.sched.ext().waker()).shielded(shielded))
    }

    /// Whether this `Vm` was told to stop by a flag that another thread sets: the pool of thread
    /// tasks sets it when the program ends, and a task that waits in a host function (a sleep,
    /// say) should return soon after it turns `true`, as `wait(seconds)` does. `false` in the
    /// main `Vm`, which is stopped by [`Ctx::cancel_handle`].
    pub fn stop_requested(&self) -> bool {
        self.eng.core().cancelled_flag()
    }

    /// Whether this `Vm` has such a flag at all (the `Vm` of a thread task does).
    pub fn has_stop_flag(&self) -> bool {
        self.eng.core().has_cancel_flag()
    }

    /// How many host functions are running, one inside another (at least 1 inside a host
    /// function).
    pub fn host_depth(&self) -> u32 {
        self.eng.host_depth()
    }

    /// The steps the current outermost entry has used so far (see
    /// [`crate::Vm::set_instruction_budget`]).
    pub fn steps_used(&self) -> u64 {
        self.eng.core().steps_used()
    }

    /// Writes text to the `Vm`'s standard output, where `print` writes. It adds no newline.
    pub fn write_stdout(&mut self, text: &str) {
        self.eng.core_mut().write_stdout(text);
    }

    /// Writes what the `Vm`'s standard output holds back through to where it goes (a partial
    /// line, say). `print` and the end of the program do this on their own.
    pub fn flush_stdout(&mut self) {
        self.eng.core_mut().flush();
    }

    /// Ends the running program with a Colibri panic whose message is exactly `message`, from
    /// anywhere in a host function: the script's `defer`s and `Drop` hooks run as for any panic
    /// and the host sees [`Error::Panic`]. The Rust stack unwinds to the `Vm` (no panic message
    /// is printed), so state the host function needs afterwards must be set first.
    pub fn raise(&mut self, message: impl Into<String>) -> ! {
        let raised = RaisedPanic(message.into());
        // Where nothing can unwind (the web: the module is built with `panic=abort`) the raise
        // goes through the panic hook, so the host can say why the program stopped.
        if cfg!(target_family = "wasm") {
            std::panic::panic_any(raised)
        }
        std::panic::resume_unwind(Box::new(raised))
    }

    /// Asks whether `bytes` more fit under the `Vm`'s memory limit
    /// ([`crate::Vm::set_memory_limit`]); when they do not, the program ends with the limit's
    /// panic ([`Error::MemoryLimit`] reaches the host) and this does not return. Call it before
    /// allocating in proportion to an argument (a repeat count, the size of a file), so that one
    /// call cannot allocate gigabytes between two checks of the limit. With no limit it costs a
    /// comparison. `bytes` is an estimate of the whole allocation.
    pub fn reserve_memory(&mut self, bytes: usize) {
        if !self.eng.core().mem_reserve(bytes) {
            if cfg!(target_family = "wasm") {
                std::panic::panic_any(RaisedMemory)
            }
            std::panic::resume_unwind(Box::new(RaisedMemory))
        }
    }

    /// Charges `steps` to the `Vm`'s instruction budget ([`crate::Vm::set_instruction_budget`])
    /// and lets it see a cancel ([`crate::Vm::cancel_handle`]): the same accounting as a loop
    /// of the script, which a host function that works through a large input does not get on
    /// its own (a call costs one step, however long it runs). When the budget is used up or
    /// the run is cancelled this does not return: the program ends with the error the host
    /// sees ([`Error::BudgetExhausted`], [`Error::Cancelled`]), as for [`Ctx::reserve_memory`].
    /// The safepoint it runs when a window of steps ends also checks the memory limit, so it
    /// may end the program with [`Error::MemoryLimit`] too.
    ///
    /// Call it as the work proceeds, in blocks (a thousand elements, say), not once before it:
    /// a walk of a value that shares its parts can visit far more than the value holds. It
    /// costs a subtraction and a comparison until the window of steps ends. With no budget and
    /// no cancel, nothing happens.
    pub fn charge_steps(&mut self, steps: usize) {
        match self.eng.charge_steps(steps) {
            Ok(()) => {}
            Err(colibri_core::ctl::Ctl::Panic(info)) => {
                let raised = RaisedFailure(info);
                if cfg!(target_family = "wasm") {
                    std::panic::panic_any(raised)
                }
                std::panic::resume_unwind(Box::new(raised))
            }
            Err(colibri_core::ctl::Ctl::Cancel) => {
                if cfg!(target_family = "wasm") {
                    std::panic::panic_any(RaisedCancel)
                }
                std::panic::resume_unwind(Box::new(RaisedCancel))
            }
        }
    }

    /// Remaining bytes available under the `Vm`'s memory limit, or `None` when no limit is set.
    /// Useful for bounding allocations or reads performed on a background thread before calling
    /// [`Ctx::reserve_memory`].
    pub fn memory_headroom(&self) -> Option<usize> {
        self.eng.core().mem_headroom()
    }

    /// Runs `work` on a background thread and returns its result, **without blocking the
    /// other coroutines**: inside a coroutine, the coroutine is suspended until the thread has
    /// finished and the scheduler resumes it on a later tick (the event loop sleeps until a
    /// timer or a completion, it does not poll). On the main fiber the call runs the event
    /// loop while it waits, so coroutines keep running. Inside a callback or a `Drop` hook it
    /// blocks the calling thread.
    ///
    /// Use it for blocking work (network, disk, a subprocess) in a host function; `work` must
    /// not touch the `Vm` or any Colibri value (it is `Send + 'static`). Other coroutines run
    /// while this call waits, so the host function must not hold a borrow of host state or
    /// host objects across it (the borrow checker enforces it for [`Ctx::state_mut`]).
    ///
    /// `work` runs on an idle thread of the `Vm`'s pool, or on a new one. An operation never
    /// waits behind another (one may wait for a later one to be started), so the only limit is
    /// a budget of operations running at once, shared by the whole program
    /// ([`crate::VmBuilder::max_background_operations`], 1,024 by default): past it the call
    /// fails at once, as a Colibri panic that names the limit, and none of `work` runs.
    /// Idle threads are reused; those beyond a few end after some seconds.
    /// Work that blocks for a long time (a child process) holds its thread meanwhile.
    ///
    /// If the calling coroutine is cancelled meanwhile, the host function is unwound (its
    /// destructors run) and the result is discarded; `work` that already started runs to the
    /// end, one whose thread has not begun it never runs. A panic of `work` becomes a Colibri panic of the caller.
    pub fn run_async<R: Send + 'static>(&mut self, work: impl FnOnce() -> R + Send + 'static) -> R {
        match self.eng.await_external_with(move |_| work()) {
            Ok(r) => r,
            Err(colibri_core::external::ExternalError::Cancelled) => {
                std::panic::resume_unwind(Box::new(RaisedCancel))
            }
            Err(colibri_core::external::ExternalError::Failure(info)) => {
                std::panic::resume_unwind(Box::new(RaisedFailure(info)))
            }
            Err(
                colibri_core::external::ExternalError::Failed(message)
                | colibri_core::external::ExternalError::CannotStart(message),
            ) => self.raise(message),
        }
    }

    /// [`Ctx::run_async`] for a wait that is not work of the program: a coroutine blocked in it
    /// does **not** keep the program alive. When `main` has returned and every other coroutine
    /// has finished or waits like this, the event loop ends, the coroutine is cancelled (the
    /// host function unwinds, its destructors run) and `work` is left behind: its thread is
    /// abandoned, and the program does not wait for it. Use it for what only the user or the
    /// outside world ends and that the program does not need once it is done, such as a native
    /// folder dialog or a connection that waits for the next event.
    ///
    /// It does not change how the program behaves otherwise: until then the coroutine is
    /// suspended and the others run, a cancel of it is handled as for `run_async`, and a `main`
    /// that joins it, or that itself waits in this call, still waits for the work (the run is
    /// not over while `main` runs). Once `main` has returned, a coroutine that joins it waits
    /// the same way and does not keep the program alive either: when nothing else is left, both
    /// are cancelled. It does not help a thread task: a pool shutdown waits for its
    /// workers. For a result that arrives on its own, a [`crate::StrChannel`] that the host
    /// feeds is the other way: a coroutine that only receives from it does not keep the program
    /// alive either.
    pub fn run_async_background<R: Send + 'static>(
        &mut self,
        work: impl FnOnce() -> R + Send + 'static,
    ) -> R {
        match self.eng.await_external_in_background(move |_| work()) {
            Ok(r) => r,
            Err(colibri_core::external::ExternalError::Cancelled) => {
                std::panic::resume_unwind(Box::new(RaisedCancel))
            }
            Err(colibri_core::external::ExternalError::Failure(info)) => {
                std::panic::resume_unwind(Box::new(RaisedFailure(info)))
            }
            Err(
                colibri_core::external::ExternalError::Failed(message)
                | colibri_core::external::ExternalError::CannotStart(message),
            ) => self.raise(message),
        }
    }

    /// Whether other coroutines keep running while [`Ctx::run_async`] (or
    /// [`Ctx::run_async_cancellable`]) waits: `true` in a coroutine and on the main fiber where
    /// it may run the event loop, `false` inside a `Drop` hook, a host function's callback, or a `Show`, `Eq`,
    /// `Ord`, `Hash`, `Clone` or `next` that a built-in operation calls, where the call blocks the interpreter thread. A host function whose work waits for
    /// something that only another coroutine can do (a turn that a suspended coroutine still
    /// holds) must not start that work when this is `false`: nothing could ever finish it.
    pub fn can_suspend(&self) -> bool {
        self.eng.external_wait_runs_others()
    }

    /// [`Ctx::run_async`] for work that can stop early: `work` is given a [`CancelToken`]
    /// that is cancelled when the waiting coroutine is cancelled, or when the `Vm` ends while
    /// the operation runs. The token's hooks run on the cancelling side before it goes on: an
    /// operation that holds a child process registers a hook that kills it (`process.run`
    /// does), so nothing is left running and no pool thread waits for a result nobody wants.
    pub fn run_async_cancellable<R: Send + 'static>(
        &mut self,
        work: impl FnOnce(&colibri_core::external::CancelToken) -> R + Send + 'static,
    ) -> R {
        match self.eng.await_external_with(work) {
            Ok(r) => r,
            Err(colibri_core::external::ExternalError::Cancelled) => {
                std::panic::resume_unwind(Box::new(RaisedCancel))
            }
            Err(colibri_core::external::ExternalError::Failure(info)) => {
                std::panic::resume_unwind(Box::new(RaisedFailure(info)))
            }
            Err(
                colibri_core::external::ExternalError::Failed(message)
                | colibri_core::external::ExternalError::CannotStart(message),
            ) => self.raise(message),
        }
    }

    /// [`Ctx::run_async_cancellable`] for a host function that wants to report a thread that
    /// cannot be started (the system is out of threads or memory) as an error of its own
    /// instead of a panic: the `Err` is the system's reason, and none of `work` has run. A
    /// panic of `work`, and a cancel of the caller, are handled as for `run_async_cancellable`.
    pub fn try_run_async_cancellable<R: Send + 'static>(
        &mut self,
        work: impl FnOnce(&colibri_core::external::CancelToken) -> R + Send + 'static,
    ) -> Result<R, String> {
        match self.eng.await_external_with(work) {
            Ok(r) => Ok(r),
            Err(colibri_core::external::ExternalError::Cancelled) => {
                std::panic::resume_unwind(Box::new(RaisedCancel))
            }
            Err(colibri_core::external::ExternalError::CannotStart(message)) => Err(message),
            Err(colibri_core::external::ExternalError::Failure(info)) => {
                std::panic::resume_unwind(Box::new(RaisedFailure(info)))
            }
            Err(colibri_core::external::ExternalError::Failed(message)) => self.raise(message),
        }
    }

    /// As [`Ctx::try_run_async_cancellable`], for an operation that some other thread
    /// completes (a thread that watches for events, say) instead of a job on the pool. `start`
    /// runs at once on this thread and gives the [`colibri_core::external::Completer`] to whoever will
    /// complete it, from any thread, once; the call then waits as `run_async` does (other
    /// coroutines run meanwhile, the main fiber runs the event loop, and where neither is
    /// possible the thread blocks).
    ///
    /// The two ways it can fail are different results: [`Incomplete::NotStarted`] when `start`
    /// returned an error (nothing waited), and [`Incomplete::Dropped`] when the completer was
    /// dropped without a result, which is a bug of whoever held it or a holder that went away
    /// (a poller that stopped), never a text to show a program. A cancel of the caller unwinds
    /// the host function as for the other waits, after the hooks of the completer's token have
    /// run on the cancelling thread; a `complete` after that is dropped. If `start` panics the
    /// operation leaves nothing behind and the panic goes on. Not part of the embedding API yet.
    #[doc(hidden)]
    pub fn try_await_completion<R: Send + 'static>(
        &mut self,
        start: impl FnOnce(colibri_core::external::Completer<R>) -> Result<(), String>,
    ) -> Result<R, Incomplete> {
        match self.eng.await_completion(start) {
            Ok(r) => Ok(r),
            Err(colibri_core::external::ExternalError::Cancelled) => {
                std::panic::resume_unwind(Box::new(RaisedCancel))
            }
            Err(colibri_core::external::ExternalError::CannotStart(message)) => {
                Err(Incomplete::NotStarted(message))
            }
            Err(colibri_core::external::ExternalError::Failure(info)) => {
                std::panic::resume_unwind(Box::new(RaisedFailure(info)))
            }
            Err(colibri_core::external::ExternalError::Failed(message)) => {
                Err(Incomplete::Dropped(message))
            }
        }
    }

    /// The type arguments of the call this host function is running for, in the order of the
    /// function's type parameters (`fn decode[T](..)` gets one). Empty for a function that is
    /// not generic. Only a function registered with [`crate::Registration::typed`] can count
    /// on them being concrete types.
    pub fn type_args(&self) -> &[Ty] {
        self.eng.core().host_type_args()
    }

    /// Every struct, enum and class of the loaded program, indexed by [`TypeId`]: the type
    /// descriptors a serializer reads (DESIGN §7.5).
    pub fn type_defs(&self) -> &[TypeDef] {
        self.eng.core().type_defs()
    }

    /// [`Ctx::type_defs`], shared, so a serializer can read them while it calls
    /// [`Ctx::call_field_default`].
    pub fn type_defs_shared(&self) -> std::rc::Rc<[TypeDef]> {
        self.eng.core().type_defs_shared()
    }

    /// Computes the default value of a struct field: `f` is [`FieldDef::default`]
    /// (`reflect::FieldDef`). A panic in the default expression comes back as an error, and
    /// so does a `f` that is not a function of the loaded program or takes parameters (a
    /// default never does).
    pub fn call_field_default(&mut self, f: FnId) -> Result<Value, Error> {
        match self.eng.fn_param_count(f) {
            Some(0) => {}
            Some(n) => {
                return Err(Error::Convert(format!(
                    "function {} is not a field default: it takes {n} parameter(s)",
                    f.0
                )));
            }
            None => {
                return Err(Error::Convert(format!(
                    "function {} is not a function of the loaded program",
                    f.0
                )));
            }
        }
        let result = self.eng.call(f, Vec::new());
        self.eng.core_mut().flush();
        match result {
            Ok(v) => Ok(Value(v)),
            Err(info) => Err(panic_error(self.eng.core(), *info)),
        }
    }

    /// The type id of a struct or enum the host declared, by the bare name a host function
    /// uses: its own module's type of that name, else the default module's.
    pub(crate) fn host_type(&self, name: &str) -> TypeId {
        match self.eng.core().host_type_here(self.module.as_deref(), name) {
            Ok(id) => id,
            Err(message) => panic!("{message}"),
        }
    }

    /// The type id of the host class that the Rust type `T` implements.
    pub(crate) fn host_class<T: crate::HostType>(&self) -> TypeId {
        match self.eng.core().host_class(std::any::TypeId::of::<T>()) {
            Some(id) => id,
            None => panic!(
                "the host class `{}` is not part of the loaded host interface (register it with `Vm::register_type` before loading)",
                T::NAME
            ),
        }
    }

    /// The type id and variant index of the module enum variant a [`crate::TypedError`] names.
    ///
    /// # Panics
    /// With a message that names the host's mistake, when the module has no such enum, the type
    /// is not a module enum, or it has no such variant.
    pub(crate) fn module_enum_variant(
        &self,
        module: &str,
        enum_name: &str,
        variant: &str,
    ) -> (TypeId, u32) {
        match self
            .eng
            .core()
            .module_enum_variant(module, enum_name, variant)
        {
            Ok(found) => found,
            Err(message) => panic!("{message}"),
        }
    }

    /// A struct value of the host type `name`, with its fields in declaration order. A bare
    /// name means the type of the module whose host function is running (`Response` inside
    /// `http` is `http.Response`), else the default module's; [`Ctx::new_struct_in`] names the
    /// module.
    ///
    /// # Panics
    /// If `name` is not a type declared through the `TypeRegistry` (a bug in the
    /// `IntoColibri` implementation).
    pub fn new_struct(&self, name: &str, fields: Vec<Value>) -> Value {
        let ty = self.host_type(name);
        Value(colibri_core::value::Value::strukt(
            ty,
            colibri_core::value::exact(fields.into_iter().map(|v| v.0)),
        ))
    }

    /// [`Ctx::new_struct`] for the struct that the Rust type `rust` converts to
    /// (`#[colibri::export(value)]`): found by the Rust type, so it does not depend on which
    /// module's function is running; `name` is used when the Rust type is not registered.
    pub fn new_struct_of(&self, rust: std::any::TypeId, name: &str, fields: Vec<Value>) -> Value {
        let ty = match self.eng.core().host_class(rust) {
            Some(id) => id,
            None => self.host_type(name),
        };
        Value(colibri_core::value::Value::strukt(
            ty,
            colibri_core::value::exact(fields.into_iter().map(|v| v.0)),
        ))
    }

    /// [`Ctx::new_variant`] for the enum that the Rust type `rust` converts to.
    pub fn new_variant_of(&self, rust: std::any::TypeId, name: &str, variant: u32) -> Value {
        let ty = match self.eng.core().host_class(rust) {
            Some(id) => id,
            None => self.host_type(name),
        };
        Value(colibri_core::value::Value::variant(ty, variant, Vec::new()))
    }

    /// [`Ctx::new_variant_of`] with payload values in declaration order.
    pub fn new_variant_payload_of(
        &self,
        rust: std::any::TypeId,
        name: &str,
        variant: u32,
        payload: Vec<Value>,
    ) -> Value {
        let ty = match self.eng.core().host_class(rust) {
            Some(id) => id,
            None => self.host_type(name),
        };
        Value(colibri_core::value::Value::variant(
            ty,
            variant,
            colibri_core::value::exact(payload.into_iter().map(|v| v.0)),
        ))
    }

    /// A struct value of the type `name` that the host module `module` (`std.http`, `jobs`;
    /// `host` is the default one) declares.
    ///
    /// # Panics
    /// As [`Ctx::new_struct`].
    pub fn new_struct_in(&self, module: &str, name: &str, fields: Vec<Value>) -> Value {
        let ty = match self.eng.core().host_type_in(module, name) {
            Some(id) => id,
            None => panic!(
                "the type `{name}` of the module `{module}` is not part of the loaded host interface (register it before loading)"
            ),
        };
        Value(colibri_core::value::Value::strukt(
            ty,
            colibri_core::value::exact(fields.into_iter().map(|v| v.0)),
        ))
    }

    /// A value of the payload-free enum `name`: its `variant`th variant.
    ///
    /// # Panics
    /// As [`Ctx::new_struct`].
    pub fn new_variant(&self, name: &str, variant: u32) -> Value {
        let ty = self.host_type(name);
        Value(colibri_core::value::Value::variant(ty, variant, Vec::new()))
    }

    /// A value of the enum `name`: its `variant`th variant with payload values in declaration order.
    ///
    /// # Panics
    /// As [`Ctx::new_struct`].
    pub fn new_variant_payload(&self, name: &str, variant: u32, payload: Vec<Value>) -> Value {
        let ty = self.host_type(name);
        Value(colibri_core::value::Value::variant(
            ty,
            variant,
            colibri_core::value::exact(payload.into_iter().map(|v| v.0)),
        ))
    }

    /// Lets go of a value the host owns, so a `Drop` hook it was the last owner of can run.
    pub(crate) fn release(&mut self, value: Value) {
        self.eng.release(value.0);
    }

    /// An empty buffer for the arguments of a call.
    pub(crate) fn arg_buf(&mut self) -> ArgBuf {
        ArgBuf(self.eng.take_arg_buf())
    }

    /// Calls a function of the loaded program. `owner` is what the function handle says it
    /// belongs to.
    pub(crate) fn call_fn(
        &mut self,
        id: FnId,
        owner: (u64, u32),
        args: ArgBuf,
    ) -> Result<Value, Error> {
        if self.eng.core().owner() != owner {
            return Err(Error::StaleHandle);
        }
        if !self.eng.core().is_loaded() {
            return Err(Error::NotLoaded);
        }
        let result = self.eng.call(id, args.0);
        self.eng.core_mut().flush();
        match result {
            Ok(v) => Ok(Value(v)),
            Err(info) => Err(panic_error(self.eng.core(), *info)),
        }
    }

    /// Calls a function or closure value.
    pub(crate) fn call_value(&mut self, f: &Value, args: ArgBuf) -> Result<Value, Error> {
        let result = self.eng.call_function(&f.0, args.0);
        self.eng.core_mut().flush();
        match result {
            Ok(v) => Ok(Value(v)),
            Err(info) => Err(panic_error(self.eng.core(), *info)),
        }
    }
}

/// A panic of the engine as the error a host sees, with the locations looked up in the
/// program's sources.
pub(crate) fn panic_error(core: &colibri_core::Core, info: PanicInfo) -> Error {
    let sources = core.sources();
    let locate = |span: Span| {
        if !sources.contains(span.file) {
            return Location {
                file: "<host>".to_string(),
                line: 0,
                column: 0,
            };
        }
        let (line, column) = sources.line_col(span.file, span.start);
        Location {
            file: sources.name(span.file).to_string(),
            line,
            column,
        }
    };
    let located = !info.stack.is_empty() || info.span.start > 0;
    let location = located.then(|| locate(info.span));
    let stack = info
        .stack
        .iter()
        .map(|entry| StackFrame {
            function: entry.function.clone(),
            location: locate(entry.span),
        })
        .collect();
    if info.budget {
        // The host's cancellation unwinds as a panic of its own that the program cannot catch.
        if info.memory.is_none() && info.message == colibri_core::cancel::CANCELLED_MESSAGE {
            return Error::Cancelled {
                location,
                stack,
                notes: info.notes,
            };
        }
        if let Some(limit) = info.memory {
            return Error::MemoryLimit {
                limit,
                location,
                stack,
            };
        }
        return Error::BudgetExhausted {
            location,
            stack,
            notes: info.notes,
        };
    }
    Error::Panic {
        message: info.message,
        location,
        stack,
        notes: info.notes,
    }
}

/// The message of a panic payload that [`Ctx::raise`] made, for a panic hook (the web runner's
/// says why the page stopped).
pub fn raised_message(payload: &(dyn std::any::Any + Send)) -> Option<&str> {
    payload.downcast_ref::<RaisedPanic>().map(|r| r.0.as_str())
}
