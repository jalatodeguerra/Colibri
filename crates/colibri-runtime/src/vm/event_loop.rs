//! Program execution (`run_main`, `get_fn`), coroutine event loop, profiling, and debugging.

use std::rc::Rc;
use std::sync::Arc;

use colibri_check::types::{RESULT_TYPE, Ty, VARIANT_ERR};
use colibri_core::value::Value as InterpValue;
use colibri_syntax::SourceMap;

use crate::convert::{Args, FromColibri};
use crate::ctx::panic_error;
use crate::error::Error;
use crate::func::Fn;
use crate::types::TypeDesc;

#[cfg(doc)]
use super::VmBuilder;
use super::{EntryRun, EntryStage, Vm};
#[cfg(doc)]
use crate::CancelHandle;

impl Vm {
    /// `Err(Error::ThreadFree)` for `what` when this `Vm` was built with
    /// [`VmBuilder::thread_free`].
    pub(super) fn refuse_thread_free(&self, what: &'static str) -> Result<(), Error> {
        if self.engine.core().thread_free() {
            Err(Error::ThreadFree { what })
        } else {
            Ok(())
        }
    }

    /// Whether this `Vm` was built with [`VmBuilder::thread_free`]: it runs on the calling
    /// thread only, never starts another and never waits for one. A `Vm` built so is also not
    /// tied to the thread that built it by anything but the `Rc`s it holds.
    pub fn is_thread_free(&self) -> bool {
        self.engine.core().thread_free()
    }

    /// Calls `fn main()` if the program defines it. A `main` that returns `Result[()]` and
    /// ends in `err(e)` is [`Error::MainReturnedErr`] (DESIGN §10.3).
    pub fn run_main(&mut self) -> Result<(), Error> {
        let program = self.program.clone().ok_or(Error::NotLoaded)?;
        let Some(main) = program.main else {
            return Ok(());
        };
        let returns_result = matches!(
            &program.fns[main.0 as usize].sig.ret,
            Ty::Adt(RESULT_TYPE, _)
        );
        let result = self.engine.call(main, Vec::new());
        self.engine.core_mut().flush();
        let value = result.map_err(|info| panic_error(self.engine.core(), *info))?;
        if returns_result
            && let InterpValue::Enum(e) = &value
            && e.variant == VARIANT_ERR
            && let Some(payload) = e.payload.first()
        {
            let message = self.engine.error_report(payload);
            self.engine.release_in_entry(value);
            return Err(Error::MainReturnedErr { message });
        }
        self.engine.release_in_entry(value);
        Ok(())
    }

    // ---- the entry as coroutines (a host that cannot block) ----

    /// Starts the program of [`Vm::load_from_deferred`]: the top-level statements of a script
    /// as a coroutine, and `main` as one after them. A `wait` in either suspends it, as in any
    /// coroutine, so the host's loop goes on. Each runs until its first pause before this
    /// returns, and a panic before that pause is this call's error. A panic after a `wait` is
    /// reported by the [`Vm::tick`] that resumes it, like any coroutine's.
    pub fn start_entry(&mut self) -> Result<(), Error> {
        self.refuse_thread_free("Vm::start_entry")?;
        self.program.as_ref().ok_or(Error::NotLoaded)?;
        // Only the program of `load_from_deferred` has an entry that nothing has run, and only once.
        if !std::mem::take(&mut self.entry_pending) {
            return Err(Error::EntryNotPending);
        }
        let stage = if self.engine.has_script() {
            EntryStage::Script
        } else {
            EntryStage::Main
        };
        self.entry = Some(EntryRun {
            stage,
            handle: None,
        });
        self.begin_entry_stage(stage)?;
        // A part that ended before its first pause hands over to the next, and a panic of that
        // first run is this call's error.
        self.entry_step().map(|_| ())
    }

    fn begin_entry_stage(&mut self, stage: EntryStage) -> Result<(), Error> {
        let program = self.program.clone().ok_or(Error::NotLoaded)?;
        let (stage, handle) = match stage {
            EntryStage::Script => (EntryStage::Script, self.engine.start_entry(None)),
            EntryStage::Main => match program.main {
                Some(main) => (EntryStage::Main, self.engine.start_entry(Some(main))),
                None => {
                    self.set_entry(EntryStage::Over, None);
                    return Ok(());
                }
            },
            EntryStage::Over => return Ok(()),
        };
        self.engine.core_mut().flush();
        let handle = handle.map_err(|info| panic_error(self.engine.core(), *info))?;
        self.set_entry(stage, Some(handle));
        Ok(())
    }

    fn set_entry(&mut self, stage: EntryStage, handle: Option<InterpValue>) {
        self.entry = Some(EntryRun { stage, handle });
    }

    /// Moves the entry on when a part of it has ended: after the top-level statements `main`
    /// starts. `Ok(true)` once both are over; `Ok(false)` while one is still running. A `main`
    /// that returns `Result[()]` and ends in `err(e)` is [`Error::MainReturnedErr`]; a part that
    /// panicked gives that panic if no tick has reported it. Call it after each
    /// [`Vm::tick`], and after [`Vm::start_entry`].
    pub fn entry_step(&mut self) -> Result<bool, Error> {
        use colibri_core::sched::{DONE, H_RESULT, RUNNING, handle_of, handle_status};
        loop {
            let Some(run) = self.entry.as_mut() else {
                return Ok(true);
            };
            let stage = run.stage;
            if stage == EntryStage::Over {
                return Ok(true);
            }
            let Some(handle) = run.handle.as_ref() else {
                return Ok(true);
            };
            let Some(h) = handle_of(handle) else {
                return Ok(true);
            };
            let status = handle_status(h);
            if status == RUNNING {
                return Ok(false);
            }
            let result = h.field(H_RESULT);
            let handle = run.handle.take().expect("the handle was just read");
            self.engine.release_in_entry(handle);
            if status != DONE {
                // Panicked or cancelled: the panic is a failure no tick has returned yet.
                self.set_entry(EntryStage::Over, None);
                self.collect_failure()?;
                return Ok(true);
            }
            if stage == EntryStage::Main {
                self.set_entry(EntryStage::Over, None);
                let returns_result = self.program.as_ref().is_some_and(|p| {
                    p.main.is_some_and(|m| {
                        matches!(&p.fns[m.0 as usize].sig.ret, Ty::Adt(RESULT_TYPE, _))
                    })
                });
                if let Some(value) = result {
                    if returns_result
                        && let InterpValue::Enum(e) = &value
                        && e.variant == VARIANT_ERR
                        && let Some(payload) = e.payload.first()
                    {
                        let message = self.engine.error_report(payload);
                        self.engine.release_in_entry(value);
                        return Err(Error::MainReturnedErr { message });
                    }
                    self.engine.release_in_entry(value);
                }
                return Ok(true);
            }
            if let Some(value) = result {
                self.engine.release_in_entry(value);
            }
            self.begin_entry_stage(EntryStage::Main)?;
        }
    }

    /// How many seconds until a coroutine needs a tick: `Some(0.0)` for one that is due (or
    /// polls: `poll` is how often a coroutine that waits on a condition is looked at), `None`
    /// when nothing will be due until an event happens. What [`Vm::run_event_loop`] sleeps for.
    pub fn next_wake(&mut self, poll: f64) -> Option<f64> {
        self.engine.next_wake(poll)
    }

    /// A panic of a coroutine that no tick reported (it failed while starting or while being
    /// cancelled): `Err` with it, once.
    pub fn take_coroutine_failure(&mut self) -> Result<(), Error> {
        self.collect_failure()
    }

    // ---- coroutines ----

    /// Advances scheduler time by `dt` seconds and resumes every coroutine that is due, once,
    /// in the order the coroutines were started (DESIGN §14.2, ARCHITECTURE §16). A coroutine
    /// started during the tick waits for the next one. `tick(0.0)` pauses time: only coroutines
    /// waiting on `wait_until` or `wait(0)` can move.
    ///
    /// A panic in a coroutine ends that coroutine only; the others still run in this tick, and
    /// the first panic is returned as [`Error::Panic`] (the rest ride along as notes). The `Vm`
    /// stays usable. Each resumption gets a fresh instruction budget.
    pub fn tick(&mut self, dt: f64) -> Result<(), Error> {
        self.refuse_thread_free("Vm::tick")?;
        let result = self.engine.tick(dt);
        self.engine.core_mut().flush();
        result.map_err(|info| panic_error(self.engine.core(), *info))
    }

    /// How many coroutines are alive: started and neither finished nor cancelled.
    pub fn coroutine_count(&self) -> usize {
        self.engine.core().sched.coroutine_count()
    }

    /// How many times a coroutine has been resumed so far (starts, ticks and cancellations).
    /// A coroutine waiting for a `Signal` is not resumed until the signal is emitted.
    pub fn coroutine_resumptions(&self) -> u64 {
        self.engine.core().sched.resumptions()
    }

    /// How many coroutines are registered as waiting for a signal, a coroutine or a group
    /// (for tests).
    #[doc(hidden)]
    pub fn coroutine_waiters(&self) -> usize {
        self.engine.core().sched.waiter_count()
    }

    /// A handle that cancels the run in progress from another thread: for a block the user
    /// cancelled, or one that runs too long. [`CancelHandle::cancel`] ends the run with
    /// [`Error::Cancelled`] (not [`Error::BudgetExhausted`], which stays for a real budget
    /// overrun), and ends a wait at once: a `wait(seconds)`, `time.sleep`, a channel receive, a
    /// `join`, a host call that waits for a background operation, and the sleep of the event
    /// loop. A cancel only counts while a run is in progress, so a late one never ends the next
    /// run. See [`CancelHandle`] for what each kind of run returns and what a cancelled run
    /// leaves behind. The same handle is given every time.
    pub fn cancel_handle(&mut self) -> crate::CancelHandle {
        if let Some(handle) = &self.cancel {
            return handle.clone();
        }
        let state = colibri_core::cancel::HostCancel::new();
        let core = self.engine.core_mut();
        core.set_host_cancel(Some(Arc::clone(&state)));
        core.sched.set_cancel_wakes(true);
        if let Some(every) = std::num::NonZeroU32::new(4096) {
            core.want_safepoints(colibri_core::safepoint::SafepointKind::Cancel, every);
        }
        let handle = crate::CancelHandle::new(state, core.sched.ext().waker());
        self.cancel = Some(handle.clone());
        handle
    }

    /// The event loop is a run of its own around its ticks, so that a cancel while it sleeps
    /// between them counts.
    pub(super) fn event_loop_run(&self) -> Option<colibri_core::cancel::RunGuard> {
        self.engine.core().host_cancel().map(|c| c.enter())
    }

    /// The error of a cancel that arrived while the event loop was not running code (asleep, or
    /// between ticks).
    pub(super) fn cancelled_between_ticks(&self) -> Result<(), Error> {
        if self.engine.core().host_cancel_requested() {
            return Err(Error::cancelled());
        }
        Ok(())
    }

    /// A flag that stops the program from another thread: once it is set, the program ends at its
    /// next safepoint, or in the `join` or channel wait it is in, with `Error::BudgetExhausted`
    /// (what an exhausted instruction budget gives). A `wait(seconds)` or `time.sleep` looks at
    /// the flag every 50 ms, so it ends within that much after the flag is set; a host function
    /// that blocks on something else ends when it returns. Under a binding's
    /// [`MainLoop`](crate::MainLoop) driver the flag does not wake the driver: it is seen at the
    /// driver's next `step`. Superseded by [`Vm::cancel_handle`], which is public, reports [`Error::Cancelled`] and wakes waits; this
    /// stays for hosts that use it, and the two work side by side (the flag is not the cancel
    /// handle's). The same flag is given every time. Call it before running.
    #[doc(hidden)]
    pub fn stop_handle(&mut self) -> Arc<std::sync::atomic::AtomicBool> {
        if let Some(flag) = &self.stop {
            return Arc::clone(flag);
        }
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let core = self.engine.core_mut();
        core.set_cancel_flag(Some(Arc::clone(&flag)));
        if let Some(every) = std::num::NonZeroU32::new(4096) {
            core.want_safepoints(colibri_core::safepoint::SafepointKind::Cancel, every);
        }
        self.stop = Some(Arc::clone(&flag));
        flag
    }

    /// Cancels every live coroutine, newest first, running their `defer`s and drops. Done
    /// automatically by [`Vm::shutdown`] and when the `Vm` is dropped.
    pub fn cancel_coroutines(&mut self) {
        self.engine.cancel_all_coroutines();
        self.engine.core_mut().flush();
    }

    /// The time on the [`VmBuilder::clock`], which works on the web too (`Instant` does not).
    pub(crate) fn clock_now(&mut self) -> f64 {
        self.engine.core_mut().sched.clock_now()
    }

    /// Runs the event loop until no coroutine is alive, or until every live one waits for an
    /// event that nothing in the loop can cause: what `colibri run` does after `main`. In the
    /// second case (every live coroutine waits for a signal nobody emits, or in `join`,
    /// `join_result` or `join_all` for a coroutine or group that cannot end) it returns `Ok`
    /// with those coroutines still alive; they are cancelled at shutdown. Such waiters are
    /// never polled.
    /// It ticks the scheduler with the time elapsed on the [`VmBuilder::clock`], then sleeps on
    /// that clock until the next timed wake (`wait`, `wait_real`); coroutines that poll at
    /// every tick (`wait_until`) are checked every `poll` seconds (coroutines waiting for a
    /// signal, a `join` or a `join_all` are woken by the event and not polled),
    /// 1 ms by default ([`Vm::run_event_loop_polling`]). A panic in a coroutine ends the loop
    /// with that error; the remaining coroutines stay alive (and are cancelled at shutdown).
    ///
    /// A [`CancelHandle::cancel`] ends the loop at once, even in a sleep, with
    /// [`Error::Cancelled`]; the coroutines that were waiting stay alive as after a panic
    /// ([`Vm::cancel_coroutines`] ends them).
    pub fn run_event_loop(&mut self) -> Result<(), Error> {
        self.run_event_loop_polling(0.001)
    }

    /// [`Vm::run_event_loop`] with a chosen polling interval in seconds. Not for the web build:
    /// there the clock cannot sleep (see `colibri_core::clock::SourceClock`), so this would spin
    /// until the next timer is due; a web host calls [`Vm::tick`] from its own timers.
    pub fn run_event_loop_polling(&mut self, poll: f64) -> Result<(), Error> {
        self.refuse_thread_free("Vm::run_event_loop")?;
        if poll <= 0.0 || poll.is_nan() {
            return Err(Error::Internal(format!(
                "event loop polling interval must be positive, got {poll}"
            )));
        }
        if let Some(driver) = self.start_main_loop() {
            return self.run_taken(driver, poll, None, None);
        }
        let _run = self.event_loop_run();
        let mut last = self.engine.core_mut().sched.clock_now();
        loop {
            if self.engine.core().sched.coroutine_count() == 0 {
                return self.collect_failure();
            }
            self.cancelled_between_ticks()?;
            let now = self.engine.core_mut().sched.clock_now();
            let dt = (now - last).max(0.0);
            last = now;
            self.tick(dt)?;
            let Some(delay) = self.engine.next_wake(poll) else {
                return self.collect_failure();
            };
            // Again before the sleep: the tick may have drained the cancel's wake (a coroutine
            // that polled a task), and a cancel after this check posts a wake of its own.
            self.cancelled_between_ticks()?;
            self.engine.core_mut().sched.clock_sleep(delay);
        }
    }

    /// [`Vm::run_event_loop_polling`] for a program that is being reloaded: before every tick
    /// `between_ticks` runs (the one safe point for [`Vm::reload_changed`]; it may also call
    /// `main` again after a restart), and the loop never sleeps longer than `max_sleep`
    /// seconds, so the hook is called often enough to notice an edit. The loop ends when no
    /// coroutine is alive after the hook, or with the error of the hook or of a tick.
    pub fn run_event_loop_watching(
        &mut self,
        poll: f64,
        max_sleep: f64,
        mut between_ticks: impl FnMut(&mut Vm) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.refuse_thread_free("Vm::run_event_loop_watching")?;
        if poll <= 0.0 || poll.is_nan() {
            return Err(Error::Internal(format!(
                "event loop polling interval must be positive, got {poll}"
            )));
        }
        if max_sleep <= 0.0 || max_sleep.is_nan() {
            return Err(Error::Internal(format!(
                "event loop max_sleep must be positive, got {max_sleep}"
            )));
        }
        if let Some(driver) = self.start_main_loop() {
            return self.run_taken(driver, poll, Some(max_sleep), Some(&mut between_ticks));
        }
        let _run = self.event_loop_run();
        let mut last = self.engine.core_mut().sched.clock_now();
        loop {
            // Before the hook, so that a cancel that came during the sleep is not delivered
            // inside a reload or a restarted `main`.
            self.cancelled_between_ticks()?;
            between_ticks(self)?;
            if self.engine.core().sched.coroutine_count() == 0 {
                return self.collect_failure();
            }
            let now = self.engine.core_mut().sched.clock_now();
            let dt = (now - last).max(0.0);
            last = now;
            self.tick(dt)?;
            let delay = match self.engine.next_wake(poll) {
                Some(delay) => delay.min(max_sleep),
                None if self.engine.core().sched.coroutine_count() == 0 => {
                    return self.collect_failure();
                }
                None => max_sleep,
            };
            // As in `run_event_loop_polling`: the tick may have drained the cancel's wake.
            self.cancelled_between_ticks()?;
            self.engine.core_mut().sched.clock_sleep(delay);
        }
    }

    /// A panic of a coroutine that no tick reported (it failed while starting or while being
    /// cancelled).
    pub(super) fn collect_failure(&mut self) -> Result<(), Error> {
        match self.engine.take_coroutine_failure() {
            Some(info) => Err(panic_error(self.engine.core(), *info)),
            None => Ok(()),
        }
    }

    /// A handle to the function `name`, if its Colibri signature matches `A -> R`.
    pub fn get_fn<A: Args, R: FromColibri>(&self, name: &str) -> Result<Fn<A, R>, Error> {
        let program = self.program.as_ref().ok_or(Error::NotLoaded)?;
        let id = program.fn_by_name(name).ok_or_else(|| Error::FnNotFound {
            name: name.to_string(),
        })?;
        let sig = &program.fns[id.0 as usize].sig;
        if program.fns[id.0 as usize].body.param_count as usize != sig.params.len() {
            // Hidden parameters carry the types its callers chose (`tydesc`): a host call has
            // no way to say them.
            return Err(Error::Registration {
                name: name.to_string(),
                message: format!(
                    "`{name}` is generic code that needs to know its type arguments at run time (it reads them with a `@typed` function such as `json.decode[T]`), so only Colibri code that names the types can call it; call it from a function that does"
                ),
            });
        }
        // The host's own types are known, so a class of a module is named as the program does.
        let mut registry = self.registry.clone();
        registry.host_side = true;
        let params: Vec<Option<TypeDesc>> = sig
            .params
            .iter()
            .map(|p| TypeDesc::of(p, program))
            .collect();
        let wanted: Vec<TypeDesc> = A::tys(&mut registry);
        let ret = TypeDesc::of(&sig.ret, program);
        let want_ret = R::ty(&mut registry);
        if let Some(conflict) = registry.conflicts.first() {
            return Err(Error::Registration {
                name: name.to_string(),
                message: conflict.clone(),
            });
        }
        let matches = params.len() == wanted.len()
            && params
                .iter()
                .zip(&wanted)
                .all(|(a, b)| a.as_ref() == Some(b))
            && (ret.as_ref() == Some(&want_ret)
                // A class or an interface value comes out as a `Value`: the host only keeps it
                // (and hands it to what takes one, such as `activate`). Not an argument: a `Value`
                // of another type would break what the script's code relies on.
                || (ret.is_none()
                    && want_ret == TypeDesc::Param("T".to_string())
                    && is_object(&sig.ret, program)));
        if !matches {
            let list: Vec<String> = wanted.iter().map(TypeDesc::to_string).collect();
            let mut rust = format!("fn({})", list.join(", "));
            if want_ret != TypeDesc::Unit {
                rust.push_str(&format!(" -> {want_ret}"));
            }
            return Err(Error::SignatureMismatch {
                name: name.to_string(),
                colibri: sig.render(&program.types),
                rust,
            });
        }
        Ok(Fn::new(id, self.id, self.epoch))
    }

    /// Like [`Vm::get_fn`] for an optional hook: `Ok(None)` when the script does not define
    /// `name`. A function that exists with another signature is still an error.
    pub fn find_fn<A: Args, R: FromColibri>(&self, name: &str) -> Result<Option<Fn<A, R>>, Error> {
        match self.get_fn(name) {
            Ok(f) => Ok(Some(f)),
            Err(Error::FnNotFound { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Starts the sampling profiler: about every 1,024 steps it records the stack that runs.
    /// Starting again begins a new profile. Not part of the stable interface yet: the format
    /// may change until it has settled.
    #[doc(hidden)]
    pub fn start_profile(&mut self, weight: crate::ProfileWeight) {
        self.engine.start_profile(weight);
    }

    /// Stops the profiler and returns what it found (`None` if none was started). The steps
    /// or time since the last sample are a final sample.
    #[doc(hidden)]
    pub fn finish_profile(&mut self) -> Option<crate::Profile> {
        let locate = self.locator();
        self.engine.finish_profile(&locate)
    }

    /// Makes the code that is loaded from now on count its reference-count traffic by line
    /// (copies, clones and releases of values that have a reference count). Call it before
    /// loading the program: starting after a load counts only the code compiled later, and
    /// [`Vm::finish_rc_profile`] does not take the `Count` instructions out of code that is
    /// already compiled (each stays a cheap call that does nothing). Not part of the
    /// stable interface yet. See [`Vm::finish_rc_profile`].
    #[doc(hidden)]
    pub fn start_rc_profile(&mut self) {
        self.engine.start_rc_profile();
    }

    /// Stops counting and returns the lines (`None` if counting was not started). The `Count`
    /// instructions that were compiled stay in the code after this call; they make a cheap call
    /// that does nothing. Counted: the
    /// register copies, clones and releases the program's own code makes, the values a
    /// constructor keeps and a list's `push`. Not counted: what built-ins written in Rust do
    /// inside (a `sort` copying its list, `join`, `map` lookups), host functions, field and
    /// element writes, the cleanup a panic runs, and values moved rather than copied.
    #[doc(hidden)]
    pub fn finish_rc_profile(&mut self) -> Option<crate::RcProfile> {
        let locate = self.locator();
        self.engine.finish_rc_profile(&locate)
    }

    /// Attaches a debugger (hidden: the interface is not settled; see `crate::debug`). Debug mode
    /// applies to the code loaded from now on, so call it before loading the program: the
    /// compiler then emits a step per statement and keeps what a debugger needs, and nothing
    /// runs as a leaf. The debugger is called when the program stops (a breakpoint, a step, a
    /// pause, an uncaught panic when [`Vm::debug_break_on_panic`] is on) and every 1,024
    /// steps while it runs; it must not run program code. Output and results are the same as
    /// without it.
    #[doc(hidden)]
    pub fn set_debugger(&mut self, debugger: Box<dyn crate::debug::Debugger>) {
        let locator = self.debug_locator();
        self.engine.set_debugger(debugger, locator);
    }

    /// Detaches the debugger; its breakpoints go out of the code.
    #[doc(hidden)]
    pub fn clear_debugger(&mut self) {
        self.engine.clear_debugger();
    }

    /// Replaces the breakpoints of the source file `file` (its name as `sources()` has it). One
    /// result per breakpoint; a breakpoint in a function that is not compiled yet is not
    /// verified until it is. `None` when the program has no such file.
    #[doc(hidden)]
    pub fn debug_set_breakpoints(
        &mut self,
        file: &str,
        specs: &[crate::debug::BreakpointSpec],
    ) -> Option<Vec<crate::debug::BreakpointInfo>> {
        let id = self.debug_file(file)?;
        Some(self.engine.debug_set_breakpoints(id, specs))
    }

    /// The id of the loaded source file called `name`.
    #[doc(hidden)]
    pub fn debug_file(&self, name: &str) -> Option<crate::debug::FileId> {
        (0..self.sources.next_file_id().0)
            .map(crate::debug::FileId)
            .find(|f| self.sources.name(*f) == name)
    }

    /// Stop at a panic that nothing handles, before anything unwinds.
    #[doc(hidden)]
    pub fn debug_break_on_panic(&mut self, on: bool) {
        self.engine.debug_break_on_panic(on);
    }

    /// Stops the program at its first statement, as a step (the stop on entry of a debug
    /// session). Call it before running the program.
    #[doc(hidden)]
    pub fn debug_stop_on_entry(&mut self) {
        self.engine.debug_stop_on_entry();
    }

    /// The handle that pauses the running program at its next safepoint, from any thread.
    #[doc(hidden)]
    pub fn debug_pause_handle(&self) -> crate::debug::PauseHandle {
        self.engine.debug_pause_handle()
    }

    fn debug_locator(&self) -> Rc<dyn colibri_vm::debug::Locator> {
        Rc::new(SourceLines(Rc::clone(&self.sources)))
    }

    /// A program was loaded or patched: the debugger reads its lines from the new sources.
    pub(super) fn sync_debug_locator(&mut self) {
        let locator = self.debug_locator();
        self.engine.set_debug_locator(locator);
    }

    /// Turns a span into a file name and a 1-based line, for the profilers.
    fn locator(&self) -> impl std::ops::Fn(colibri_syntax::Span) -> Option<(String, u32)> + use<> {
        let sources = Rc::clone(&self.sources);
        move |span: colibri_syntax::Span| {
            let known = (span.file.0 < sources.next_file_id().0).then_some(span.file)?;
            // A span of the prelude or of a file the program no longer has has no line.
            if colibri_check::is_prelude_span(span) {
                return None;
            }
            let (line, _) = sources.line_col(known, span.start);
            Some((sources.name(known).to_string(), line))
        }
    }
}

/// What the debugger reads lines and file names from.
struct SourceLines(Rc<SourceMap>);

impl colibri_vm::debug::Locator for SourceLines {
    fn line(&self, span: colibri_syntax::Span) -> Option<u32> {
        // A span of the prelude or of a file the program no longer has has no line.
        if !self.0.contains(span.file) || colibri_check::is_prelude_span(span) {
            return None;
        }
        Some(self.0.line_col(span.file, span.start).0)
    }

    fn file(&self, span: colibri_syntax::Span) -> Option<String> {
        if !self.0.contains(span.file) || colibri_check::is_prelude_span(span) {
            return None;
        }
        Some(self.0.name(span.file).to_string())
    }

    fn file_name(&self, id: crate::debug::FileId) -> Option<String> {
        self.0.contains(id).then(|| self.0.name(id).to_string())
    }

    fn file_id(&self, name: &str) -> Option<crate::debug::FileId> {
        (0..self.0.next_file_id().0)
            .map(crate::debug::FileId)
            .find(|f| self.0.name(*f) == name)
    }
}

/// Whether `ty` is a class or an interface of the program (a type the host has no description of:
/// [`TypeDesc::of`] gives `None`), whose value a [`crate::Value`] result can hold.
fn is_object(ty: &colibri_check::types::Ty, program: &colibri_check::hir::Program) -> bool {
    use colibri_check::hir::TypeDefKind;
    use colibri_check::types::Ty;
    match ty {
        Ty::Dyn(..) => true,
        Ty::Adt(id, _) => matches!(program.types[id.0 as usize].kind, TypeDefKind::Class { .. }),
        _ => false,
    }
}
