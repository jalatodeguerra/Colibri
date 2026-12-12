//! A host that owns the main thread's event loop: a window system, a game loop, an audio host.
//!
//! `colibri run` ends a program in [`Vm::run_event_loop`], which ticks the scheduler and sleeps
//! until the next timer. A window system cannot be run like that: it must own the main thread
//! (macOS requires it) and it sleeps in its own wait for events. So a binding hands the thread
//! over the other way round. A host function calls [`Ctx::take_main_loop`] with a *driver*;
//! when the program reaches its event loop (after `main`, and after the top-level statements),
//! the `Vm` calls the driver, with a [`MainLoop`], instead of sleeping on the clock. The driver
//! runs the window system's loop, and on each turn of it asks the `MainLoop` for one
//! [`MainLoop::step`]: the same turn the event loop makes (cancellation, reload under
//! `colibri run --watch`, one tick, the time to the next one), so that the program behaves as
//! under the normal loop. The `MainLoop` tells the driver's own loop, through the driver's
//! [`LoopWaker`], whenever something becomes due earlier than the driver's sleep: that is what
//! keeps the program from being polled.

use std::sync::Arc;
use std::time::Duration;

use crate::ctx::{Caller, Ctx};
use crate::error::Error;
use crate::main_thread::MainThread;

use super::Vm;

/// What `run_event_loop_watching` runs between ticks (the reload).
pub(super) type Between<'a> = dyn FnMut(&mut Vm) -> Result<(), Error> + 'a;

/// What a driver of the main loop is: it runs the window system's loop on the main thread and
/// returns when that loop is over. Its error is the run's error. It is not `Send`: the driver
/// runs on the thread that called [`Ctx::take_main_loop`], which is the one that has the `Vm`.
pub(crate) type Driver = Box<dyn FnOnce(&mut MainLoop<'_>) -> Result<(), Error>>;

/// What the runtime tells the driver's own loop, from any thread, when work becomes due before
/// the time the driver was told to sleep for: a background operation completed (`run_async`),
/// a socket became ready, a thread task sent on a channel, a signal arrived, a cancel was
/// requested. A binding makes it from what wakes its OS loop (for winit, a clone of the
/// `EventLoopProxy`: `LoopWaker::new(move || { let _ = proxy.send_event(Wake); })`).
///
/// A wake is only a reason to look: it may come when there is nothing to do (the work was
/// already seen), and it may come while the driver is not asleep, so the driver's loop must
/// keep one pending (an OS event queue does) and then call [`MainLoop::step`].
///
/// The function must not block, must not panic and must not touch the `Vm`. It runs on the
/// thread that posted: a pool thread, the socket poller, a thread task, a host thread that
/// cancels, and sometimes the driver's own thread, from inside a `step` or a callback (an
/// operation that could not start a thread ends there). So it must not take a lock that the
/// driver holds while it steps.
#[derive(Clone)]
pub struct LoopWaker(Arc<dyn Fn() + Send + Sync>);

impl LoopWaker {
    /// A waker that calls `wake`, on whatever thread has the news.
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> LoopWaker {
        LoopWaker(Arc::new(wake))
    }

    /// Tells the driver's loop to look.
    pub fn wake(&self) {
        (self.0)();
    }
}

impl std::fmt::Debug for LoopWaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LoopWaker")
    }
}

/// What a [`MainLoop::step`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Nothing is left that a tick could move: no coroutine is alive, or each waits for an event
    /// that only code that is not running can cause. Under the normal loop the program ends
    /// here. A headless driver returns. A driver that keeps a window open goes on with its own
    /// loop, and the [`LoopWaker`] (and its own events) tell it when to [`MainLoop::step`] again;
    /// it sleeps for at most the time given, which is `Some` under `colibri run --watch`: the
    /// files are looked at in `step`, so a window whose program only reacts to its events still
    /// sees an edit.
    Done(Option<Duration>),
    /// The program has work. The driver sleeps in its own loop for at most this long (`None`:
    /// until the waker or an event of its own: a coroutine waits for a background operation),
    /// then steps again.
    Wait(Option<Duration>),
}

/// Why [`Ctx::take_main_loop`] did not take the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MainLoopError {
    /// A driver was taken already and has not started: there is one main loop.
    Taken,
    /// A driver is running now. Under `colibri run --watch` a restart runs `main` again while the
    /// driver goes on, and the new `main` finds this: the loop is the binding's already, and it
    /// may treat the call as done.
    Running,
    /// The `Vm` is a thread task's isolate, which has no main thread of its own.
    NotMain,
    /// [`Ctx::take_main_thread_loop`]: the host did not say which thread is the process's main
    /// one ([`Vm::set_main_thread`]).
    NoMainThread,
}

impl std::fmt::Display for MainLoopError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            MainLoopError::Taken => "the main loop was taken already",
            MainLoopError::Running => "the main loop is running already",
            MainLoopError::NotMain => {
                "the main loop belongs to the main thread, not to a thread task's isolate"
            }
            MainLoopError::NoMainThread => {
                "this program does not know which thread is the process's main one"
            }
        })
    }
}

impl std::error::Error for MainLoopError {}

/// Where a `Vm` keeps the main loop's driver (in the host state of its core, so that a [`Ctx`]
/// reaches it).
pub(crate) enum Slot {
    Empty,
    Taken(Driver),
    Running,
    /// A thread task's isolate.
    Worker,
}

impl Ctx<'_> {
    /// Takes the main thread's event loop for `driver`, for a window system, game loop or audio
    /// host that must run on the main thread and sleeps in its own wait. Call it from a host
    /// function (`gui.App.run()`); it returns at once, and the program goes on to its end. Then,
    /// where `colibri run` would sleep in its event loop, the `Vm` calls `driver` with a
    /// [`MainLoop`] on the same thread. See [`MainLoop`] for what a driver does with it, and
    /// the module's description for the whole shape. It works the same in `colibri run`,
    /// `--watch`, a program built by `colibri build`, and an embedding that calls
    /// [`Vm::run_event_loop`]. The driver runs once, and when it returns the run is over: the
    /// coroutines still alive are cancelled at the shutdown.
    ///
    /// A call that cannot take the loop says why ([`MainLoopError`]).
    pub fn take_main_loop(
        &mut self,
        driver: impl FnOnce(&mut MainLoop<'_>) -> Result<(), Error> + 'static,
    ) -> Result<(), MainLoopError> {
        let core = self.eng.core_mut();
        match core.state_mut::<Slot>() {
            None | Some(Slot::Empty) => {}
            Some(Slot::Taken(_)) => return Err(MainLoopError::Taken),
            Some(Slot::Running) => return Err(MainLoopError::Running),
            Some(Slot::Worker) => return Err(MainLoopError::NotMain),
        }
        core.insert_state(Slot::Taken(Box::new(driver)));
        Ok(())
    }
}

impl Ctx<'_> {
    /// [`Ctx::take_main_loop`] for a driver that must run on the **process's main thread**: a
    /// system that insists on it (macOS's AppKit, which is what `winit` and `tao` are on macOS).
    /// `colibri run` and a built program run the program on a thread of their own, with a big stack,
    /// and keep the main thread free for this. The driver runs there, with a [`RemoteLoop`]; the
    /// `Vm` stays on its thread and does what the driver asks of it (`step`, a callback), one
    /// request at a time, until the driver returns. Everything else is as for `take_main_loop`.
    ///
    /// The driver is made on the `Vm`'s thread and runs on the main one, so it is `Send`: make
    /// the window system's loop inside it, and keep script callbacks in the `Vm`'s state
    /// ([`Ctx::insert_state`]) to reach them from [`RemoteLoop::try_with`]. Taking the loop
    /// fails with [`MainLoopError::NoMainThread`] where the host did not say which thread that is
    /// ([`Vm::set_main_thread`]; the command line tool does).
    ///
    /// The driver's own error (a window system that cannot start) is the run's error, unless the
    /// program ended with one first. A `?` on a [`RemoteLoop`] call turns its [`Failed`] into an
    /// error; the run reports the program's error then, not that one.
    ///
    /// While the driver waits for a [`RemoteLoop`] call, the main thread does nothing else: it does
    /// not run the window system's own queue. Code on the `Vm`'s thread (a host function a
    /// callback calls) must not wait for the main thread then, or the two wait for each other.
    /// On macOS, `winit`'s and `tao`'s window methods called from another thread do wait for it
    /// (they run the call on the main thread and wait). So a binding sends what the script asks of
    /// a window to the driver (through its event loop's proxy) instead of calling the window from
    /// the `Vm`'s thread.
    pub fn take_main_thread_loop(
        &mut self,
        driver: impl FnOnce(&mut RemoteLoop) -> Result<(), Error> + Send + 'static,
    ) -> Result<(), MainLoopError> {
        // A thread task's isolate says so first, whether or not it knows the main thread.
        if matches!(self.eng.core_mut().state_mut::<Slot>(), Some(Slot::Worker)) {
            return Err(MainLoopError::NotMain);
        }
        let Some(main) = self.eng.core_mut().state_mut::<MainThread>().cloned() else {
            return Err(MainLoopError::NoMainThread);
        };
        self.take_main_loop(move |main_loop| serve_remote(main_loop, &main, driver))
    }
}

/// Why a [`RemoteLoop`] call gave no value: the run ended. Either the program failed (a panic,
/// a cancel, an exhausted budget: the `Vm` thread holds the error and reports it as the run's)
/// or the `Vm` is gone. The driver leaves its loop and returns it (`?` makes it an [`Error`],
/// and the run reports the program's own).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Failed;

impl From<Failed> for Error {
    fn from(_: Failed) -> Error {
        Error::Internal("the run ended (the program reports why)".to_string())
    }
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the run ended (the program reports why)")
    }
}

impl std::error::Error for Failed {}

type Request = Box<dyn FnOnce(&mut MainLoop<'_>, &mut Option<Error>) + Send>;

enum Msg {
    Request(Request),
    /// The driver returned: its error, or its panic as one.
    Done(Option<Error>),
}

/// The main loop as the driver of [`Ctx::take_main_thread_loop`] sees it, from the process's main
/// thread. The `Vm` is on another thread, so each call is a request the `Vm`'s thread answers;
/// what a request returns crosses back, and a closure that runs on the `Vm`'s side is `Send`.
pub struct RemoteLoop {
    requests: std::sync::mpsc::Sender<Msg>,
}

impl RemoteLoop {
    /// Runs `f` with the [`MainLoop`] on the `Vm`'s thread and gives its result back: for
    /// anything the driver does with the program (the pieces of a step, a callback: reach the
    /// [`Callback`](crate::Callback) from the `Vm`'s state, `main_loop.vm().state_mut::<..>()`, and
    /// call it with `main_loop` as the caller). `Err(Failed)` when the run has ended.
    pub fn with<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut MainLoop<'_>) -> R + Send + 'static,
    ) -> Result<R, Failed> {
        let (tx, rx) = std::sync::mpsc::channel();
        let request: Request = Box::new(move |main_loop, _| {
            let _ = tx.send(f(main_loop));
        });
        self.requests
            .send(Msg::Request(request))
            .map_err(|_| Failed)?;
        rx.recv().map_err(|_| Failed)
    }

    /// [`RemoteLoop::with`] for a closure that can fail with the program's error: the `Vm`'s
    /// thread keeps the error, to report it as the run's, and the driver gets `Err(Failed)`.
    pub fn try_with<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut MainLoop<'_>) -> Result<R, Error> + Send + 'static,
    ) -> Result<R, Failed> {
        let (tx, rx) = std::sync::mpsc::channel();
        let request: Request = Box::new(move |main_loop, held| match f(main_loop) {
            Ok(value) => {
                let _ = tx.send(Ok(value));
            }
            Err(e) => {
                held.get_or_insert(e);
                let _ = tx.send(Err(Failed));
            }
        });
        self.requests
            .send(Msg::Request(request))
            .map_err(|_| Failed)?;
        rx.recv().map_err(|_| Failed)?
    }

    /// [`MainLoop::step`].
    pub fn step(&self) -> Result<Step, Failed> {
        self.try_with(|main_loop| main_loop.step())
    }

    /// [`MainLoop::set_waker`].
    pub fn set_waker(&self, waker: LoopWaker) -> Result<(), Failed> {
        self.with(move |main_loop| main_loop.set_waker(waker))
    }
}

/// What the `Vm`'s thread does for [`Ctx::take_main_thread_loop`]: sends the driver to the main
/// thread and answers its requests until it is done.
fn serve_remote(
    main_loop: &mut MainLoop<'_>,
    main: &MainThread,
    driver: impl FnOnce(&mut RemoteLoop) -> Result<(), Error> + Send + 'static,
) -> Result<(), Error> {
    let (tx, rx) = std::sync::mpsc::channel::<Msg>();
    let done = tx.clone();
    let mut remote = RemoteLoop { requests: tx };
    let sent = main.run(move || {
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| driver(&mut remote)));
        // Before the end is said, so that a request that is still in flight finds nobody.
        drop(remote);
        let failed = match outcome {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e),
            Err(payload) => Some(Error::Internal(format!(
                "the driver of the main loop panicked: {}",
                colibri_core::external::panic_message(&*payload)
            ))),
        };
        let _ = done.send(Msg::Done(failed));
    });
    if !sent {
        return Err(Error::Internal(
            "the process's main thread is not serving jobs any more".to_string(),
        ));
    }
    let mut held: Option<Error> = None;
    let mut failed = None;
    while let Ok(msg) = rx.recv() {
        match msg {
            Msg::Request(request) => request(main_loop, &mut held),
            Msg::Done(error) => {
                failed = error;
                break;
            }
        }
    }
    // The program's error first: a driver that left on `Failed` returns a stand-in for it.
    match held.or(failed) {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// The scheduler as a driver sees it, from inside its own event loop. The driver gets one in
/// [`Ctx::take_main_loop`]'s closure (or [`Vm::run_main_loop`]'s).
///
/// A turn of the driver's loop is [`MainLoop::step`]. [`MainLoop::tick`],
/// [`MainLoop::next_wake`] and [`MainLoop::coroutine_count`] are the pieces it is made of, for a
/// driver that keeps its own time (a fixed frame rate); a driver uses one way or the other, since
/// `step` measures the time since its own last call. Colibri code is run only from these
/// calls and from a [`Callback`](crate::Callback) or [`Fn`](crate::Fn) called with the `MainLoop`
/// as its [`Caller`] (a window event that calls a script's handler).
///
/// What ends the run is returned, not handled: a panic of a coroutine or of a callback (`os.exit`
/// among them), an exhausted budget, a cancel from [`Vm::cancel_handle`]. The driver leaves its
/// loop with that error, and the `Vm` reports it as it does for the normal loop.
pub struct MainLoop<'a> {
    vm: &'a mut Vm,
    poll: f64,
    max_sleep: Option<f64>,
    between: Option<&'a mut Between<'a>>,
    last: f64,
    waker_set: bool,
    _run: Option<colibri_core::cancel::RunGuard>,
}

impl MainLoop<'_> {
    /// Tells the scheduler that `dt` seconds have passed and resumes every coroutine that is due,
    /// once ([`Vm::tick`]). Time is the driver's here: a coroutine's `wait` ends when the sum of
    /// the `dt`s reaches it.
    pub fn tick(&mut self, dt: f64) -> Result<(), Error> {
        self.vm.tick(dt)
    }

    /// Seconds until a coroutine needs a tick ([`Vm::next_wake`]): `Some(0.0)` for one that is
    /// due or polls (`poll` is how often one that waits on a condition is looked at), `None` when
    /// nothing will be due until an event happens.
    pub fn next_wake(&mut self, poll: f64) -> Option<f64> {
        self.vm.next_wake(poll)
    }

    /// How many coroutines are alive ([`Vm::coroutine_count`]).
    pub fn coroutine_count(&self) -> usize {
        self.vm.coroutine_count()
    }

    /// One turn of the event loop `colibri run` would make: it ends at once with the error of
    /// a cancel; under `--watch` it first reloads the program if its files changed; it ticks with
    /// the time since the last `step`; and it says how long the driver may sleep
    /// ([`Step`]). A panic of a coroutine is the error. Call it whenever the driver's loop
    /// wakes up, whether the [`LoopWaker`], the timeout or an event of its own woke it, and again
    /// after running Colibri code of its own (a callback may start a coroutine or a timer).
    pub fn step(&mut self) -> Result<Step, Error> {
        let vm = &mut *self.vm;
        // First: a window that stays open with nothing to run steps when the cancel wakes it,
        // and the cancel must end it.
        vm.cancelled_between_ticks()?;
        let done = Step::Done(self.max_sleep.map(Duration::from_secs_f64));
        if self.between.is_none() && vm.coroutine_count() == 0 {
            vm.collect_failure()?;
            return Ok(done);
        }
        if let Some(between) = self.between.as_mut() {
            between(vm)?;
            if vm.coroutine_count() == 0 {
                vm.collect_failure()?;
                return Ok(done);
            }
        }
        let now = vm.clock_now();
        let dt = (now - self.last).max(0.0);
        self.last = now;
        vm.tick(dt)?;
        let delay = match (vm.next_wake(self.poll), self.max_sleep) {
            (Some(d), Some(max)) => d.min(max),
            (Some(d), None) => d,
            (None, Some(_)) if vm.coroutine_count() == 0 => {
                vm.collect_failure()?;
                return Ok(done);
            }
            (None, Some(max)) => max,
            (None, None) => {
                vm.collect_failure()?;
                return Ok(done);
            }
        };
        vm.cancelled_between_ticks()?;
        Ok(Step::Wait(delay.is_finite().then(|| {
            Duration::from_secs_f64(delay.clamp(0.0, 86_400.0))
        })))
    }

    /// Gives the runtime the [`LoopWaker`] to trigger. From now on, whichever thread has news for the
    /// scheduler (see [`LoopWaker`]) calls it right after. Set it before the first `step`, and
    /// before sleeping: a wake that arrives earlier is not lost, since `step` looks at
    /// everything, but the driver does not hear of it. It is removed when the driver returns.
    pub fn set_waker(&mut self, waker: LoopWaker) {
        self.waker_set = true;
        self.vm
            .engine
            .core_mut()
            .sched
            .ext()
            .set_wake_hook(Some(Arc::new(move || waker.wake())));
    }

    /// The `Vm` the loop belongs to, for what the driver needs of it besides the loop (its host
    /// state, say).
    pub fn vm(&mut self) -> &mut Vm {
        self.vm
    }
}

impl Caller for MainLoop<'_> {
    fn ctx(&mut self) -> Ctx<'_> {
        self.vm.ctx()
    }
}

impl Drop for MainLoop<'_> {
    fn drop(&mut self) {
        if self.waker_set {
            self.vm.engine.core_mut().sched.ext().set_wake_hook(None);
        }
    }
}

impl Vm {
    /// Whether a host function took the main loop ([`Ctx::take_main_loop`]) and the driver has
    /// not started yet: [`Vm::run_event_loop`] (and the other event loops) will hand the thread
    /// to it.
    pub fn main_loop_taken(&mut self) -> bool {
        matches!(self.main_slot(), Some(Slot::Taken(_)))
    }

    fn main_slot(&mut self) -> Option<&mut Slot> {
        self.engine.core_mut().state_mut::<Slot>()
    }

    /// Takes the driver of the main loop out and marks the loop as running, if one was taken.
    pub(super) fn start_main_loop(&mut self) -> Option<Driver> {
        let slot = self.main_slot()?;
        match std::mem::replace(slot, Slot::Running) {
            Slot::Taken(driver) => Some(driver),
            other => {
                *slot = other;
                None
            }
        }
    }

    /// A driver that never started goes with the program it belongs to (its captures may hold
    /// handles of it).
    pub(super) fn drop_main_loop(&mut self) {
        if let Some(slot) = self.main_slot()
            && matches!(slot, Slot::Taken(_))
        {
            *slot = Slot::Empty;
        }
    }

    /// Says which thread is the process's main one: where [`Ctx::take_main_thread_loop`] sends
    /// its driver. The host makes the handle with [`crate::main_thread`] and serves its work on
    /// that thread.
    pub fn set_main_thread(&mut self, main: MainThread) {
        self.engine.core_mut().insert_state(main);
    }

    /// Runs `driver` as the main loop: the call an embedder that owns the thread makes in place
    /// of [`Vm::run_event_loop`], without a binding. The `MainLoop` is the one a driver taken by
    /// [`Ctx::take_main_loop`] gets. Returns what the driver returns. A thread-free `Vm` has no
    /// loop to hand over: [`Error::ThreadFree`], and the driver does not run.
    pub fn run_main_loop(
        &mut self,
        driver: impl FnOnce(&mut MainLoop<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.refuse_thread_free("Vm::run_main_loop")?;
        self.hand_over(driver, 0.001, None, None)
    }

    /// Hands the thread to `driver`, with the settings of the event loop that was asked for.
    pub(super) fn hand_over(
        &mut self,
        driver: impl FnOnce(&mut MainLoop<'_>) -> Result<(), Error>,
        poll: f64,
        max_sleep: Option<f64>,
        between: Option<&mut Between<'_>>,
    ) -> Result<(), Error> {
        if poll <= 0.0 || poll.is_nan() {
            return Err(Error::Internal(format!(
                "event loop polling interval must be positive, got {poll}"
            )));
        }
        let run = self.event_loop_run();
        let last = self.clock_now();
        let mut main_loop = MainLoop {
            vm: self,
            poll,
            max_sleep,
            between: between.map(|b| -> &mut Between<'_> { b }),
            last,
            waker_set: false,
            _run: run,
        };
        let result = driver(&mut main_loop);
        drop(main_loop);
        result
    }

    /// [`Vm::hand_over`] for the driver a host function took: the loop is free again once it
    /// returns.
    pub(super) fn run_taken(
        &mut self,
        driver: Driver,
        poll: f64,
        max_sleep: Option<f64>,
        between: Option<&mut Between<'_>>,
    ) -> Result<(), Error> {
        // Also when the driver panics: a host that catches the panic and goes on with the `Vm`
        // must be able to take the loop again.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.hand_over(driver, poll, max_sleep, between)
        }));
        if let Some(slot) = self.main_slot() {
            *slot = Slot::Empty;
        }
        result.unwrap_or_else(|payload| std::panic::resume_unwind(payload))
    }
}
