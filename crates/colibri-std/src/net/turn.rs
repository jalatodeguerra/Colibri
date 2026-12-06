use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use colibri_runtime::{Ctx, Incomplete, TypedError};

use super::error::{Kind, closed_error, poller_error, sent_note};
use super::poll;

/// How many bytes of reads and writes a connection does on the interpreter thread without any
/// call on it having suspended, before the next call gives the thread to the other coroutines
/// once (see `Burst`). A read or write that never has to wait (a peer that is always ready, a
/// buffer that always has the bytes) would otherwise keep every other coroutine from running.
/// One mebibyte is a few copies at memory speed, well under a millisecond.
pub(super) const MAX_BURST: usize = 1 << 20;

/// How many calls on a connection may follow one another without any of them suspending before
/// the next one gives the thread to the other coroutines once. The bytes cap does not bound a
/// loop of tiny reads and writes, and a call costs a few microseconds, so sixty-four of them are
/// still far below a millisecond.
pub(super) const MAX_BURST_CALLS: usize = 64;

// ---- stopping ----

/// Why a wait ends before its operation has a result.
pub(super) enum Stop {
    /// The object was closed.
    Closed,
    /// The deadline of `set_timeout` passed.
    Timeout,
}

/// The deadline an operation has, taken on the interpreter thread when the method is called.
#[derive(Clone, Copy)]
pub(super) struct Limit {
    pub(super) deadline: Option<Instant>,
    pub(super) timeout: Duration,
}

impl Limit {
    pub(super) const NONE: Limit = Limit {
        deadline: None,
        timeout: Duration::ZERO,
    };

    /// Whether the deadline has passed.
    pub(super) fn late(&self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d)
    }
}

/// What the error of a stop is made from: the closed flag, the deadline and the name.
pub(super) struct Wait<'a> {
    pub(super) closed: &'a AtomicBool,
    pub(super) limit: Limit,
    /// What to call the thing in messages: the peer or listening address.
    pub(super) name: &'a str,
}

/// The poller of this `Vm`, started if it is not running.
pub(super) fn poller_of(
    cx: &mut Ctx,
    action: &str,
    name: &str,
    note: &str,
) -> Result<Arc<poll::Poller>, TypedError> {
    match cx.state_mut::<poll::NetState>() {
        Some(state) => state
            .poller()
            .map_err(|e| poller_error(action, name, &e, note)),
        None => Err(Kind::Other.error(format!(
            "cannot {action} `{name}`: the net module is not set up in this Vm{note}"
        ))),
    }
}

/// Suspends the calling coroutine until the wait cell that `arrange` is given is resolved, and
/// gives the reason. `arrange` registers the cell wherever it is to be resolved from (the poller,
/// a queue of turns, the object's slot); it runs before the coroutine suspends and must register
/// what it can, or resolve the cell itself. A cancel of the coroutine resolves the cell too (its
/// registrations go with it), and a cell that is registered nowhere and never resolved is
/// reported by the runtime as a wait that ended without an answer, not as a hang.
pub(super) fn suspend(
    cx: &mut Ctx,
    arrange: impl FnOnce(&Arc<poll::Cell>) -> io::Result<()>,
) -> Result<poll::Why, Incomplete> {
    cx.try_await_completion::<poll::Why>(move |completer| {
        let token = Arc::clone(completer.token());
        let cell = poll::Cell::new(move |why| completer.complete(why));
        let weak = Arc::downgrade(&cell);
        // At once if the token is cancelled already; `arrange` then finds a resolved cell and
        // registers nothing.
        token.on_cancel(move || {
            if let Some(cell) = weak.upgrade() {
                cell.fire(poll::Why::Cancelled);
            }
        });
        arrange(&cell).map_err(|e| e.to_string())
    })
}

/// Gives the interpreter thread to the other coroutines once: a call that is only a scheduling
/// point (the completion is made inside `start`). Where nothing else can run it does nothing.
pub(super) fn give_way(cx: &mut Ctx) {
    #[cfg(test)]
    give_way_probe::called();
    if cx.can_suspend() {
        let _ = cx.try_await_completion::<()>(|completer| {
            completer.complete(());
            Ok(())
        });
    }
}

/// What the unit tests see of `give_way`: how many times this thread has called it, and a hook
/// that runs at the moment it is called (before the coroutine gives the thread away).
#[cfg(test)]
pub(super) mod give_way_probe {
    use std::cell::{Cell, RefCell};

    thread_local! {
        static CALLS: Cell<usize> = const { Cell::new(0) };
        static HOOK: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
    }

    pub(in crate::net) fn called() {
        CALLS.with(|c| c.set(c.get() + 1));
        // Taken out while it runs, so that a hook may itself call things that give way.
        if let Some(mut hook) = HOOK.with(|h| h.borrow_mut().take()) {
            hook();
            HOOK.with(|h| *h.borrow_mut() = Some(hook));
        }
    }

    pub(in crate::net) fn calls() -> usize {
        CALLS.with(Cell::get)
    }

    pub(in crate::net) fn set_hook(hook: impl FnMut() + 'static) {
        HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
    }

    pub(in crate::net) fn clear_hook() {
        HOOK.with(|h| *h.borrow_mut() = None);
    }
}

/// A test-build hook that runs once in `wait_ready`, on the interpreter thread, right after the
/// wait was armed with the poller and before the coroutine suspends: the other side of a test
/// does what it needs to there (and waits for the cell to be resolved, with a ceiling).
#[cfg(test)]
pub(super) mod arm_probe {
    use std::cell::RefCell;
    use std::sync::Arc;

    use super::super::poll::Cell;

    type Hook = Box<dyn FnMut(&Arc<Cell>)>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(in crate::net) fn armed(cell: &Arc<Cell>) {
        // Taken out while it runs, and put back unless it set another meanwhile.
        if let Some(mut hook) = HOOK.with(|h| h.borrow_mut().take()) {
            hook(cell);
            HOOK.with(|h| {
                let mut slot = h.borrow_mut();
                if slot.is_none() {
                    *slot = Some(hook);
                }
            });
        }
    }

    /// A hook for the next arm only.
    pub(in crate::net) fn set_hook(hook: impl FnOnce(&Arc<Cell>) + 'static) {
        let mut hook = Some(hook);
        set_hook_for_every_arm(move |cell| {
            if let Some(hook) = hook.take() {
                hook(cell);
            }
        });
    }

    /// A hook for every arm, until the thread's next `set_hook*` replaces it.
    pub(in crate::net) fn set_hook_for_every_arm(hook: impl FnMut(&Arc<Cell>) + 'static) {
        HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
    }
}

impl Wait<'_> {
    fn closed_error(&self, action: &str) -> TypedError {
        closed_error(self.name, action)
    }

    pub(super) fn check_open(&self, action: &str) -> Result<(), TypedError> {
        if self.closed.load(Ordering::SeqCst) {
            Err(self.closed_error(action))
        } else {
            Ok(())
        }
    }

    /// The error of a stop. `sent` is `(done, total)` for a write.
    pub(super) fn stop_error(
        &self,
        stop: Stop,
        action: &str,
        sent: Option<(usize, usize)>,
    ) -> TypedError {
        let note = sent_note(sent);
        match stop {
            Stop::Closed => Kind::Closed.error(format!(
                "cannot {action} `{}`: it was closed (do not use a connection or listener after `close()`){note}",
                self.name
            )),
            Stop::Timeout if note.is_empty() => Kind::Timeout.error(format!(
                "cannot {action} `{}`: did not finish within {} seconds (see `set_timeout`; the connection is still usable)",
                self.name,
                self.limit.timeout.as_secs_f64()
            )),
            Stop::Timeout => Kind::Timeout.error(format!(
                "cannot {action} `{}`: did not finish within {} seconds (see `set_timeout`){note}",
                self.name,
                self.limit.timeout.as_secs_f64()
            )),
        }
    }
}

/// The order in which operations of one kind (reads, writes, accepts) on one object are served:
/// the order their calls were made. A ticket is taken on the interpreter thread when the method
/// is called, and the operation waits (suspended) for its turn, so which
/// thread happens to start first decides nothing. A ticket that is dropped without having had its turn (the
/// coroutine was cancelled, the operation stopped while it waited, its job never started) is
/// skipped, so it neither runs later nor holds up the ones behind it.
pub(super) struct Turns {
    state: Mutex<TurnState>,
}

pub(super) struct TurnState {
    next: u64,
    serving: u64,
    skipped: BTreeSet<u64>,
    /// The wait cells of tickets that wait for their turn (see `Ticket::park`), by ticket.
    pub(super) parked: BTreeMap<u64, Arc<poll::Cell>>,
}

pub(super) struct Ticket {
    turns: Arc<Turns>,
    pub(super) id: u64,
}

impl Turns {
    pub(super) fn new() -> Arc<Turns> {
        Arc::new(Turns {
            state: Mutex::new(TurnState {
                next: 0,
                serving: 0,
                skipped: BTreeSet::new(),
                parked: BTreeMap::new(),
            }),
        })
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, TurnState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The next ticket, behind every one issued before.
    pub(super) fn ticket(self: &Arc<Self>) -> Ticket {
        let mut st = self.lock();
        let id = st.next;
        st.next += 1;
        Ticket {
            turns: Arc::clone(self),
            id,
        }
    }

    /// Wakes every operation that waits for its turn, so that it looks at its stop conditions
    /// now. Whoever cancels or closes calls this after it has set the condition: taking the
    /// lock first means a waiter either has seen the condition already or is waiting and gets
    /// the notification.
    ///
    /// The parked cells are resolved with `Why::Closed` (each looks at the flag and at its
    /// deadline to find out whether that is what happened). Every cell is resolved even if the
    /// callback of one of them panics; the first such panic is then passed on to the caller.
    pub(super) fn wake(&self) {
        let parked = std::mem::take(&mut self.lock().parked);
        let cells = parked
            .into_values()
            .map(|cell| (cell, poll::Why::Closed))
            .collect();
        if let Some(panic) = poll::fire_all(cells) {
            std::panic::resume_unwind(panic);
        }
    }

    /// Whether an operation holds the queue or waits in it.
    pub(super) fn busy(&self) -> bool {
        let st = self.lock();
        st.next != st.serving
    }

    /// A ticket that has its turn already, if nobody is ahead of it.
    pub(super) fn immediate(self: &Arc<Self>) -> Option<Ticket> {
        let ready = {
            let st = self.lock();
            st.next == st.serving
        };
        ready.then(|| self.ticket())
    }
}

impl Ticket {
    /// Whether it is this ticket's turn now.
    pub(super) fn has_turn(&self) -> bool {
        self.turns.lock().serving == self.id
    }

    /// Waits for this ticket's turn without a thread: `cell` is resolved with `Why::Turn` when
    /// the turn comes (at once if it is here), or with whatever else ends the wait first (a
    /// close through `Turns::wake`, a deadline given to the poller with the same cell, a cancel).
    /// A cell that ends another way is taken out of the queue. Does nothing if the cell is
    /// resolved already.
    pub(super) fn park(&self, cell: &Arc<poll::Cell>) {
        self.turns.park_at(self.id, cell);
    }
}

impl Turns {
    /// `Ticket::park` for the ticket `id`, which a callback of `cell` may own (see
    /// `Shared::schedule_shutdown`): only the queue and the id are used here.
    pub(super) fn park_at(self: &Arc<Self>, id: u64, cell: &Arc<poll::Cell>) {
        let mut st = self.lock();
        if st.serving == id {
            drop(st);
            cell.fire(poll::Why::Turn);
            return;
        }
        let turns = Arc::downgrade(self);
        let leave = move || {
            if let Some(turns) = turns.upgrade() {
                turns.lock().parked.remove(&id);
            }
        };
        // The cell takes only its own lock here; `fire` never holds it while it runs `leave`.
        if cell.on_resolve(leave) {
            st.parked.insert(id, Arc::clone(cell));
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut st = self.turns.lock();
        if st.serving == self.id {
            st.serving += 1;
            loop {
                let at = st.serving;
                if !st.skipped.remove(&at) {
                    break;
                }
                st.serving += 1;
            }
            let serving = st.serving;
            let next = st.parked.remove(&serving);
            drop(st);
            if let Some(cell) = next {
                // A callback that panics is the dropper's panic, unless the dropper is already
                // unwinding: a second panic then would abort the process.
                let fired = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    cell.fire(poll::Why::Turn)
                }));
                if let Err(panic) = fired
                    && !std::thread::panicking()
                {
                    std::panic::resume_unwind(panic);
                }
            }
        } else {
            st.skipped.insert(self.id);
            // A ticket that is dropped while its cell is parked never has its turn.
            st.parked.remove(&self.id);
        }
    }
}

/// The socket of a connection or listener, shared by reference counting: every operation takes
/// its own reference while it works, and `close` takes the one the object holds. The descriptor
/// is released when the last of them is gone, so a readiness wait never sees a descriptor that
/// is closed (or has been given to another socket), and `close` never has to wait for one.
pub(super) struct Handle<T>(Mutex<Option<Arc<T>>>);

impl<T> Handle<T> {
    pub(super) fn new(sock: T) -> Handle<T> {
        Handle(Mutex::new(Some(Arc::new(sock))))
    }

    /// A reference for one operation; `None` once the object is closed.
    pub(super) fn get(&self) -> Option<Arc<T>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Takes the object's own reference away (what `close` does).
    pub(super) fn take(&self) -> Option<Arc<T>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

// ---- the waits of an object ----

/// The wait cells that are armed with the poller for an object: at most one per direction, as
/// the queues of turns allow one read and one write at a time. `close` resolves them.
#[derive(Default)]
pub(super) struct Slots {
    pub(super) read: Option<Arc<poll::Cell>>,
    pub(super) write: Option<Arc<poll::Cell>>,
}

impl Slots {
    fn of(&mut self, dir: poll::Dir) -> &mut Option<Arc<poll::Cell>> {
        match dir {
            poll::Dir::Read => &mut self.read,
            poll::Dir::Write => &mut self.write,
        }
    }
}

pub(super) fn lock_slots(slots: &Mutex<Slots>) -> MutexGuard<'_, Slots> {
    slots.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How much a connection has done on the interpreter thread since one of its calls last
/// suspended. A call that never has to wait does not suspend, so a coroutine in a loop of reads
/// and writes against a peer that is always ready would never give the thread back: when the
/// bytes (`MAX_BURST`) or the calls (`MAX_BURST_CALLS`) are used up, the next call gives the
/// thread to the others once (`give_way`). Anything that really suspends starts the count over.
#[derive(Default)]
pub(super) struct Burst {
    bytes: AtomicUsize,
    calls: AtomicUsize,
}

impl Burst {
    pub(super) fn reset(&self) {
        self.bytes.store(0, Ordering::Relaxed);
        self.calls.store(0, Ordering::Relaxed);
    }

    /// A call begins: `true` (and the count starts over) when the calls of the budget are used up.
    pub(super) fn begin_call(&self) -> bool {
        let before = self.calls.fetch_add(1, Ordering::Relaxed);
        if before >= MAX_BURST_CALLS {
            self.reset();
            return true;
        }
        false
    }

    /// `n` bytes were read or written: `true` (and the count starts over) when that used the
    /// bytes up.
    pub(super) fn spend(&self, n: usize) -> bool {
        if self.bytes.fetch_add(n, Ordering::Relaxed).saturating_add(n) >= MAX_BURST {
            self.reset();
            return true;
        }
        false
    }
}

/// How a suspension of a call ended, as the call sees it.
pub(super) enum Ended {
    Ready,
    TimedOut,
    Closed,
}

/// What a call that suspends needs of the object it is on, which a connection and a listener
/// both have: the closed flag, the name for messages, the slots that `close` resolves, and the
/// burst budget that a suspension starts over. The suspensions themselves are the same.
pub(super) trait Waits {
    fn flag(&self) -> &AtomicBool;
    fn label(&self) -> &str;
    fn slot_table(&self) -> &Arc<Mutex<Slots>>;
    fn budget(&self) -> &Burst;

    fn wait_of(&self, limit: Limit) -> Wait<'_> {
        Wait {
            closed: self.flag(),
            limit,
            name: self.label(),
        }
    }

    /// What the end of a suspension means for the call that suspended.
    fn ended(
        &self,
        end: Result<poll::Why, Incomplete>,
        action: &str,
        sent: Option<(usize, usize)>,
    ) -> Result<Ended, TypedError> {
        self.budget().reset();
        let note = sent_note(sent);
        let other = |what: &str| {
            Kind::Other.error(format!("cannot {action} `{}`: {what}{note}", self.label()))
        };
        match end {
            Ok(poll::Why::Ready | poll::Why::Turn) => Ok(Ended::Ready),
            Ok(poll::Why::TimedOut) => Ok(Ended::TimedOut),
            Ok(poll::Why::Closed) => Ok(Ended::Closed),
            Ok(poll::Why::Cancelled) => Err(other("its caller was cancelled")),
            Ok(poll::Why::Failed) => Err(other(
                "the thread that waits for sockets has stopped, so the wait cannot go on",
            )),
            Err(Incomplete::NotStarted(why)) => {
                Err(other(&format!("cannot wait for the socket: {why}")))
            }
            Err(Incomplete::Dropped(_)) => Err(other(
                "the wait for the socket ended without an answer (the thread that waits for sockets is gone)",
            )),
        }
    }

    /// Waits for the turn of `ticket` without a thread: the coroutine suspends, and the queue, a
    /// close or the deadline resumes it. Does not suspend when the turn is here.
    fn await_turn(
        &self,
        cx: &mut Ctx,
        ticket: &Ticket,
        limit: Limit,
        action: &str,
    ) -> Result<(), TypedError> {
        self.wait_of(limit).check_open(action)?;
        if ticket.has_turn() {
            return Ok(());
        }
        let poller = poller_of(cx, action, self.label(), "")?;
        let end = suspend(cx, |cell| {
            ticket.park(cell);
            if let Some(deadline) = limit.deadline {
                poller.timer(deadline, cell)?;
            }
            // Stored, then looked at: a close that came before the cell was parked has woken
            // nobody (`Turns::wake` took an empty queue).
            if self.flag().load(Ordering::SeqCst) {
                cell.fire(poll::Why::Closed);
            }
            Ok(())
        });
        match self.ended(end, action, None)? {
            Ended::Ready => Ok(()),
            Ended::TimedOut => Err(self.wait_of(limit).stop_error(Stop::Timeout, action, None)),
            Ended::Closed => Err(self
                .wait_of(Limit::NONE)
                .stop_error(Stop::Closed, action, None)),
        }
    }

    /// Suspends until `sock` is ready in direction `dir` (spuriously too), the deadline of `limit`
    /// comes, or the connection is closed. `sock` is a reference of this call's own and is given
    /// to the poller: nothing of it is held here while the coroutine is suspended.
    fn wait_ready<S: poll::Source>(
        &self,
        cx: &mut Ctx,
        sock: Arc<S>,
        dir: poll::Dir,
        limit: Limit,
        action: &str,
        sent: Option<(usize, usize)>,
    ) -> Result<Ended, TypedError> {
        let poller = poller_of(cx, action, self.label(), &sent_note(sent))?;
        let end = suspend(cx, move |cell| {
            // So that a close finds the wait: stored, then the flag is looked at.
            let leave = {
                let slots = Arc::downgrade(self.slot_table());
                let me = Arc::downgrade(cell);
                move || {
                    if let Some(slots) = slots.upgrade() {
                        let mut slots = lock_slots(&slots);
                        let slot = slots.of(dir);
                        if slot
                            .as_ref()
                            .is_some_and(|c| std::ptr::eq(Arc::as_ptr(c), me.as_ptr()))
                        {
                            *slot = None;
                        }
                    }
                }
            };
            if !cell.on_resolve(leave) {
                return Ok(());
            }
            *lock_slots(self.slot_table()).of(dir) = Some(Arc::clone(cell));
            if cell.is_resolved() {
                // Resolved between the two lines above: the clean-up ran before the store.
                *lock_slots(self.slot_table()).of(dir) = None;
                return Ok(());
            }
            if self.flag().load(Ordering::SeqCst) {
                cell.fire(poll::Why::Closed);
                return Ok(());
            }
            let armed = poller.arm(&sock, dir, limit.deadline, cell);
            #[cfg(test)]
            arm_probe::armed(cell);
            armed
        });
        self.ended(end, action, sent)
    }
}
