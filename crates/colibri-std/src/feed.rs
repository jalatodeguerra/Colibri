//! A byte stream that a thread fills and coroutines read: what `process` uses for the standard
//! output and error of a child (`Child.stdout()`) and `http` for a streamed response body.
//!
//! A [`Feed`] is a buffer with an end. Some thread that owns the real pipe or socket (a read
//! blocks it, which is why it is not the interpreter's) pushes what arrives into it and marks
//! the end, with the error that ended it if there was one. A coroutine that reads takes what it
//! asks for out of the buffer, and when the buffer cannot satisfy it suspends: it leaves a
//! waker in the feed and gives the thread to the other coroutines, so nothing blocks and
//! nothing polls. The producer wakes every waiter when it pushes or ends, and each looks again.
//! The same code serves every system: it needs no help from the operating system's poller, so a
//! pipe on Windows is not different from one on Unix.
//!
//! A read takes bytes out only when it returns, so one that is cancelled while it waits has
//! taken nothing. Waiters of one feed are woken together; when several coroutines read the same
//! feed at once, which of them gets the next bytes is not specified (each read is whole: two
//! reads never share a line).
//!
//! A feed with a `cap` makes its producer wait while that many bytes are unread (so the sender
//! is held back by the operating system, as with a pipe or a socket nobody reads); one without
//! keeps everything until it is read or taken. A reader that waits for more than the cap lets in
//! (a line or a `read_exact` longer than the buffer) is "starved": the producer then goes past
//! the cap until a read returns, so the reader's own limit (`line_limit`, `n`, `max`) bounds the
//! buffer, and nothing waits for the other side for ever.
//!
//! A reader that is cancelled while it waits takes its waker out of the feed (a hook on its
//! token), so a loop that reads with a timeout by cancelling leaves nothing behind.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use colibri_runtime::{CancelToken, Completer, Ctx, Incomplete, TypedError};

type Waker = Box<dyn FnOnce() + Send>;

/// The longest line `read_line` accepts, without its end of line.
pub(crate) const MAX_LINE: usize = 1 << 20;

/// The most bytes one `read_exact` or `read_until` asks for.
pub(crate) const MAX_EXACT: usize = 1 << 30;

/// The longest delimiter `read_until` takes.
pub(crate) const MAX_DELIM: usize = 1024;

/// What cut a stream short, so that each module can give it the variant of its own `Error`. (Only
/// the `http` module reads the kind.)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(feature = "http"), allow(dead_code))]
pub(crate) enum CutKind {
    /// The connection ended before the body did (a `content-length` that was not reached, a
    /// chunked body with no last chunk).
    UnexpectedEnd,
    Timeout,
    Tls,
    Connect,
    Other,
}

/// How a stream was cut short: what kind of failure it was, and the words for it.
#[derive(Clone, Debug)]
pub(crate) struct Cut {
    #[cfg_attr(not(feature = "http"), allow(dead_code))]
    pub(crate) kind: CutKind,
    pub(crate) why: String,
}

/// What is buffered, and how the stream stands.
pub(crate) struct Inner {
    data: Vec<u8>,
    head: usize,
    /// No more bytes will come (the pipe or the body ended).
    ended: bool,
    /// What ended the stream when it was not the normal end.
    failure: Option<Cut>,
    /// The script closed its handle.
    closed: bool,
    /// Nobody reads any more: what the producer pushes is dropped.
    detached: bool,
    /// How many unread bytes make the producer wait; `None` for no limit.
    cap: Option<usize>,
    /// Remaining VM memory headroom when a memory limit is active; bounds background buffering
    /// even while a reader is starved.
    mem_cap: Option<usize>,
    /// Set by `uncap()` (e.g. `Child.join` / `Child.kill`), when no coroutine can read.
    uncapped: bool,
    /// A handle of the script reads this stream: what is unread is the handle's, and
    /// `take_all` leaves it there.
    owned: bool,
    /// A reader waits for more than `cap` lets in: the producer pushes past the cap until a
    /// read returns (or the reader gives up).
    starved: bool,
    /// A producer that works only when asked (`io`'s reader of standard input) was asked for
    /// more and has not delivered it yet: nobody asks again meanwhile.
    pulling: bool,
    /// Bumped by every change a waiter may care about, so that a waiter that looked and then
    /// registers can tell that it missed one.
    version: u64,
    /// The number the next waiter gets, so that a cancelled one can take its waker out.
    next_waiter: u64,
    wakers: Vec<(u64, Waker)>,
}

impl Inner {
    /// The unread bytes.
    pub(crate) fn available(&self) -> &[u8] {
        &self.data[self.head..]
    }

    /// Takes the first `n` unread bytes (`n` at most `available().len()`).
    pub(crate) fn take(&mut self, n: usize) -> Vec<u8> {
        if n == 0 {
            return Vec::new();
        }
        let out = self.data[self.head..self.head + n].to_vec();
        self.head += n;
        if self.head == self.data.len() {
            self.data.clear();
            self.head = 0;
        } else if self.head >= (64 << 10) && self.head * 2 >= self.data.len() {
            self.data.drain(..self.head);
            self.head = 0;
        }
        out
    }

    /// Whether the producer reached the end (or a failure) that no read has taken yet.
    pub(crate) fn is_ended(&self) -> bool {
        self.ended
    }

    /// For a producer that is asked for data (see [`Feed::deliver`]): whether the caller must
    /// ask it now. `false` when it was asked already and has not answered.
    pub(crate) fn must_ask(&mut self) -> bool {
        !std::mem::replace(&mut self.pulling, true)
    }

    /// A read took the end of the stream that a producer asked for data reached: the stream
    /// can go on after it (a terminal that gets more input after Ctrl-D). Gives the failure that
    /// ended it, if there was one.
    pub(crate) fn take_end(&mut self) -> Option<Cut> {
        self.ended = false;
        self.failure.take()
    }
}

/// The shared end of a stream: see the module's text.
pub(crate) struct Feed {
    inner: Mutex<Inner>,
    /// Signalled by every change: for the threads that wait for the end and for room.
    changed: Condvar,
    /// The most bytes `read_line` takes before its end of line.
    pub(crate) line_limit: AtomicUsize,
    /// Nanoseconds each read may take altogether; 0 means no timeout.
    timeout_ns: AtomicU64,
}

impl Feed {
    #[cfg(test)]
    pub(crate) fn new(cap: Option<usize>) -> Arc<Feed> {
        Self::new_with_mem_cap(cap, None)
    }

    pub(crate) fn new_with_mem_cap(cap: Option<usize>, mem_cap: Option<usize>) -> Arc<Feed> {
        Arc::new(Feed {
            inner: Mutex::new(Inner {
                data: Vec::new(),
                head: 0,
                ended: false,
                failure: None,
                closed: false,
                detached: false,
                cap,
                mem_cap,
                uncapped: false,
                owned: false,
                starved: false,
                pulling: false,
                version: 0,
                next_waiter: 0,
                wakers: Vec::new(),
            }),
            changed: Condvar::new(),
            line_limit: AtomicUsize::new(MAX_LINE),
            timeout_ns: AtomicU64::new(0),
        })
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sets the time each later read may take, from its call to its result; `0` for no limit.
    /// `Err` with the words for a value that is not a number of seconds.
    pub(crate) fn set_timeout(&self, seconds: f64) -> Result<(), String> {
        if !seconds.is_finite() || seconds < 0.0 {
            return Err(format!(
                "{seconds} is not a number of seconds (it must be finite and not negative; 0 means no timeout)"
            ));
        }
        let ns = Duration::try_from_secs_f64(seconds).map_or(u64::MAX, |d| {
            u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
        });
        // A timeout too small to measure would turn the limit off: round up.
        let ns = if seconds > 0.0 { ns.max(1) } else { 0 };
        self.timeout_ns.store(ns, Ordering::SeqCst);
        Ok(())
    }

    /// The limit a read called now has: how long it may take, and when that is over.
    pub(crate) fn limit(&self) -> Option<(Duration, Instant)> {
        let ns = self.timeout_ns.load(Ordering::SeqCst);
        if ns == 0 {
            return None;
        }
        let timeout = Duration::from_nanos(ns);
        Instant::now()
            .checked_add(timeout)
            .map(|deadline| (timeout, deadline))
    }

    /// Makes every waiter look again, though nothing was added to the buffer: for a reader
    /// that also waits for something that is not in it (a terminal's resize).
    pub(crate) fn nudge(&self) {
        let g = self.lock();
        self.wake(g);
    }

    /// Wakes every waiter, after the lock is released.
    fn wake(&self, mut g: MutexGuard<'_, Inner>) {
        g.version += 1;
        let wakers = std::mem::take(&mut g.wakers);
        drop(g);
        self.changed.notify_all();
        for (_, waker) in wakers {
            waker();
        }
    }

    /// Takes the waker of waiter `id` out (its read was cancelled). If a reader was starved it
    /// may have been this one: the flag is cleared and the others look again (and set it again
    /// if they need it), so the producer is held back by the cap once more.
    fn forget_waiter(&self, id: u64) {
        let mut g = self.lock();
        let Some(i) = g.wakers.iter().position(|(w, _)| *w == id) else {
            return;
        };
        // Dropped after the lock is released: dropping a completer posts to the scheduler.
        let gone = g.wakers.swap_remove(i);
        if g.starved {
            g.starved = false;
            self.wake(g);
        } else {
            drop(g);
        }
        drop(gone);
    }

    /// Adds what arrived. With a `cap` (or `mem_cap`), waits first while that much is unread
    /// (and nobody has detached). Called by the producing thread.
    pub(crate) fn push(&self, bytes: &[u8]) {
        let mut g = self.lock();
        loop {
            if g.detached {
                return;
            }
            if g.uncapped && g.mem_cap.is_some_and(|mc| g.available().len() >= mc) {
                return;
            }
            let over_cap = !g.starved && g.cap.is_some_and(|cap| g.available().len() >= cap);
            let over_mem = !g.uncapped && g.mem_cap.is_some_and(|mc| g.available().len() >= mc);
            if !over_cap && !over_mem {
                break;
            }
            g = self.changed.wait(g).unwrap_or_else(PoisonError::into_inner);
        }
        g.data.extend_from_slice(bytes);
        self.wake(g);
    }

    /// The answer of a producer that works only when asked (see [`Inner::must_ask`]): `bytes`,
    /// then the end of the stream if `ended` (`failure` says what cut it short).
    pub(crate) fn deliver(&self, bytes: &[u8], ended: bool, failure: Option<Cut>) {
        if !bytes.is_empty() {
            self.push(bytes);
        }
        let mut g = self.lock();
        g.pulling = false;
        if ended {
            g.ended = true;
            g.failure = failure;
        }
        self.wake(g);
    }

    /// Marks the end of the stream; `failure` says what cut it short, if something did.
    pub(crate) fn end(&self, failure: Option<Cut>) {
        let mut g = self.lock();
        if g.ended {
            return;
        }
        g.ended = true;
        g.failure = failure;
        self.wake(g);
    }

    /// Ends the stream whatever the producer is doing and makes it drop what it pushes later:
    /// for a program that was killed, whose pipes a survivor may still hold open.
    pub(crate) fn end_for_good(&self) {
        let mut g = self.lock();
        g.ended = true;
        g.detached = true;
        self.wake(g);
    }

    /// The script closes its handle: reading is over, and what is unread is dropped (the
    /// producer keeps emptying the pipe, or stops where it can, so the peer is never blocked by
    /// a reader that is gone).
    pub(crate) fn close(&self) {
        let mut g = self.lock();
        g.closed = true;
        g.detached = true;
        g.data.clear();
        g.head = 0;
        self.wake(g);
    }

    /// Whether nobody reads any more (the handle was closed, or the stream was ended for good):
    /// the producer can stop at its next chance.
    #[cfg_attr(not(feature = "http"), allow(dead_code))]
    pub(crate) fn is_detached(&self) -> bool {
        self.lock().detached
    }

    pub(crate) fn is_ended(&self) -> bool {
        self.lock().ended
    }

    pub(crate) fn is_owned(&self) -> bool {
        self.lock().owned
    }

    /// A handle of the script reads the stream from now on: `take_all` leaves what is unread
    /// to it, and the producer waits while `cap` bytes are unread.
    pub(crate) fn own(&self, cap: Option<usize>) {
        let mut g = self.lock();
        g.owned = true;
        g.cap = cap;
    }

    /// Lifts the cap: for a reader that cannot run any more (the interpreter thread waits for
    /// the end of the stream), so the producer must not wait for it.
    pub(crate) fn uncap(&self) {
        let mut g = self.lock();
        g.cap = None;
        g.uncapped = true;
        drop(g);
        self.changed.notify_all();
    }

    /// Drops all that is unread, and lets a producer that waits for room go on. The state of
    /// the stream (ended, asked for more) stays.
    pub(crate) fn discard_unread(&self) {
        let mut g = self.lock();
        g.data.clear();
        g.head = 0;
        drop(g);
        self.changed.notify_all();
    }

    /// Gives all that is unread, or nothing when a handle owns the stream (it reads the rest).
    pub(crate) fn take_all(&self) -> Vec<u8> {
        let mut g = self.lock();
        if g.owned {
            return Vec::new();
        }
        let n = g.available().len();
        let out = g.take(n);
        drop(g);
        self.changed.notify_all();
        out
    }

    /// Blocks until the stream has ended.
    pub(crate) fn wait_ended(&self) {
        let mut g = self.lock();
        while !g.ended {
            g = self.changed.wait(g).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Blocks until the stream has ended or `limit` has passed.
    pub(crate) fn wait_ended_for(&self, limit: Duration) {
        let g = self.lock();
        let _ = self
            .changed
            .wait_timeout_while(g, limit, |g| !g.ended)
            .unwrap_or_else(PoisonError::into_inner);
    }

    /// Blocks until the stream has ended (`true`) or `token` is cancelled (`false`).
    pub(crate) fn wait_ended_unless(&self, token: &CancelToken) -> bool {
        let mut g = self.lock();
        while !g.ended {
            if token.is_cancelled() {
                return false;
            }
            g = self
                .changed
                .wait_timeout(g, Duration::from_millis(10))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }
}

/// What a look at the buffer decided.
pub(crate) enum Step<T> {
    Done(T),
    Wait,
}

/// Why a read failed; each module gives these the variant of its own `Error`.
pub(crate) enum Fail {
    /// The handle was closed here.
    Closed,
    /// A line did not end within the limit.
    TooLong(usize),
    /// A line that is not UTF-8 text (it is taken off the stream).
    NotText,
    /// `read_exact` met the end after `have` of `want` bytes.
    Short { want: usize, have: usize },
    /// The stream was cut short by this (after all that arrived before it was read).
    Broken(Cut),
    /// The read took longer than `set_timeout` allows; nothing was taken, and the stream is
    /// still usable.
    TimedOut(Duration),
    /// The wait could not be made (the runtime refused it).
    Wait(String),
}

pub(crate) type Mapper<'a> = &'a dyn Fn(Fail) -> TypedError;

/// Wakes a waiting read at its deadline. One thread serves every feed, and starts with the first
/// read that has a timeout.
struct Timers {
    state: Mutex<TimerState>,
    changed: Condvar,
}

#[derive(Default)]
struct TimerState {
    next: u64,
    due: BTreeMap<(Instant, u64), Waker>,
}

type TimerKey = (Instant, u64);

fn timers() -> &'static Timers {
    static TIMERS: OnceLock<&'static Timers> = OnceLock::new();
    TIMERS.get_or_init(|| {
        let timers: &'static Timers = Box::leak(Box::new(Timers {
            state: Mutex::new(TimerState::default()),
            changed: Condvar::new(),
        }));
        // Never joined: it ends with the process, and holds nothing that must be released.
        let _ = std::thread::Builder::new()
            .name("colibri-feed-timers".into())
            .spawn(move || timers.run());
        timers
    })
}

impl Timers {
    fn lock(&self) -> MutexGuard<'_, TimerState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn add(&self, at: Instant, waker: Waker) -> TimerKey {
        let mut g = self.lock();
        let key = (at, g.next);
        g.next += 1;
        g.due.insert(key, waker);
        drop(g);
        self.changed.notify_all();
        key
    }

    fn cancel(&self, key: TimerKey) {
        // Dropped after the lock is released (a waker holds a completer).
        let gone = self.lock().due.remove(&key);
        drop(gone);
    }

    fn run(&self) {
        let mut g = self.lock();
        loop {
            let now = Instant::now();
            match g.due.first_key_value().map(|(k, _)| *k) {
                Some(key) if key.0 <= now => {
                    let waker = g.due.remove(&key);
                    drop(g);
                    if let Some(waker) = waker {
                        waker();
                    }
                    g = self.lock();
                }
                Some(key) => {
                    g = self
                        .changed
                        .wait_timeout(g, key.0 - now)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
                None => {
                    g = self.changed.wait(g).unwrap_or_else(PoisonError::into_inner);
                }
            }
        }
    }
}

/// A completer that the feed's waker and the deadline's timer share: whichever comes first
/// completes the wait.
type Shared = Arc<Mutex<Option<Completer<()>>>>;

fn fire(shared: &Shared) {
    let completer = shared.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(completer) = completer {
        completer.complete(());
    }
}

/// Runs `step` on the buffer until it is done, suspending the coroutine whenever it says to
/// wait. The look and the registration of the waker are not one step, so a version number
/// tells a registration that something changed since the look, and it then resumes at once.
/// With a timeout set (`Feed::set_timeout`) the wait ends at the deadline, counted from the
/// call, after one more look.
pub(crate) fn read_with<T>(
    cx: &mut Ctx,
    feed: &Arc<Feed>,
    err: Mapper<'_>,
    step: impl FnMut(&mut Inner) -> Result<Step<T>, Fail>,
) -> Result<T, TypedError> {
    read_with_limit(cx, feed, err, feed.limit(), step)
}

/// [`read_with`] with a limit of its own instead of the feed's: how long this wait may take,
/// and when that is over (`None` for no limit).
pub(crate) fn read_with_limit<T>(
    cx: &mut Ctx,
    feed: &Arc<Feed>,
    err: Mapper<'_>,
    limit: Option<(Duration, Instant)>,
    mut step: impl FnMut(&mut Inner) -> Result<Step<T>, Fail>,
) -> Result<T, TypedError> {
    // This call raised `starved`, and must lower it when it gives up.
    let mut starving = false;
    loop {
        let headroom = cx.memory_headroom();
        let seen_or_exceeded = {
            let mut g = feed.lock();
            if g.closed {
                return Err(err(Fail::Closed));
            }
            g.mem_cap = headroom;
            match step(&mut g) {
                Ok(Step::Wait) => {
                    if let Some(mc) = headroom
                        && g.available().len() >= mc
                    {
                        let need = g.available().len().saturating_add(1);
                        if starving {
                            g.starved = false;
                        }
                        feed.wake(g);
                        Err(need)
                    } else if let Some((timeout, deadline)) = limit
                        && Instant::now() >= deadline
                    {
                        // Nothing was taken. Others may be starved by what this one asked.
                        if starving {
                            g.starved = false;
                        }
                        feed.wake(g);
                        return Err(err(Fail::TimedOut(timeout)));
                    } else if !g.starved && g.cap.is_some_and(|cap| g.available().len() >= cap) {
                        // The buffer is as full as the cap lets it be and this is not enough: the
                        // producer must go on, or both sides wait for each other.
                        g.starved = true;
                        starving = true;
                        g.version += 1;
                        let seen = g.version;
                        drop(g);
                        feed.changed.notify_all();
                        Ok(seen)
                    } else {
                        Ok(g.version)
                    }
                }
                looked => {
                    // Whatever the outcome, bytes may have been taken (a line that is not text
                    // is): room for a producer that waited. A starved reader is one no more,
                    // and the other waiters look again in case they are.
                    g.starved = false;
                    feed.wake(g);
                    return match looked {
                        Ok(Step::Done(value)) => Ok(value),
                        Ok(Step::Wait) => unreachable!("handled above"),
                        Err(fail) => Err(err(fail)),
                    };
                }
            }
        };
        let seen = match seen_or_exceeded {
            Ok(seen) => seen,
            Err(need) => {
                cx.reserve_memory(need);
                continue;
            }
        };
        let mut timer = None;
        let mut waiter = None;
        let waiting = cx.try_await_completion::<()>(|completer| {
            let token = Arc::clone(completer.token());
            let mut g = feed.lock();
            if g.version != seen {
                drop(g);
                completer.complete(());
                return Ok(());
            }
            let shared: Shared = Arc::new(Mutex::new(Some(completer)));
            let id = g.next_waiter;
            g.next_waiter += 1;
            waiter = Some(id);
            let on_data = Arc::clone(&shared);
            g.wakers.push((id, Box::new(move || fire(&on_data))));
            drop(g);
            if let Some((_, deadline)) = limit {
                timer = Some(timers().add(deadline, Box::new(move || fire(&shared))));
            }
            // A cancel takes the waker (and the timer) out at once (it runs now if the token is
            // cancelled already); a waker that was called meanwhile is simply not found.
            let weak = Arc::downgrade(feed);
            token.on_cancel(move || {
                if let Some(feed) = weak.upgrade() {
                    feed.forget_waiter(id);
                }
                if let Some(key) = timer {
                    timers().cancel(key);
                }
            });
            Ok(())
        });
        if let Some(key) = timer {
            timers().cancel(key);
            // Woken by the deadline: the waker is still in the feed.
            if let Some(id) = waiter {
                feed.forget_waiter(id);
            }
        }
        match waiting {
            Ok(()) => {}
            Err(Incomplete::NotStarted(m) | Incomplete::Dropped(m)) => {
                return Err(err(Fail::Wait(m)));
            }
        }
    }
}

/// Suspends the calling coroutine until `feed` has ended (it need not be read: a stream whose
/// producer ends it, as the pipes of a program do when nothing holds them any more). `Err` with
/// the words for a wait the runtime refused. A cancel of the coroutine takes its waker out and
/// unwinds the call, as for a read.
pub(crate) fn await_end(cx: &mut Ctx, feed: &Arc<Feed>) -> Result<(), String> {
    loop {
        let seen = {
            let g = feed.lock();
            if g.ended {
                return Ok(());
            }
            g.version
        };
        let waiting = cx.try_await_completion::<()>(|completer| {
            let token = Arc::clone(completer.token());
            let mut g = feed.lock();
            if g.version != seen {
                drop(g);
                completer.complete(());
                return Ok(());
            }
            let id = g.next_waiter;
            g.next_waiter += 1;
            let shared: Shared = Arc::new(Mutex::new(Some(completer)));
            g.wakers.push((id, Box::new(move || fire(&shared))));
            drop(g);
            let weak = Arc::downgrade(feed);
            token.on_cancel(move || {
                if let Some(feed) = weak.upgrade() {
                    feed.forget_waiter(id);
                }
            });
            Ok(())
        });
        match waiting {
            Ok(()) => {}
            Err(Incomplete::NotStarted(m) | Incomplete::Dropped(m)) => return Err(m),
        }
    }
}

/// The end of the stream, or the error that cut it short.
fn at_end<T>(g: &Inner, end: T) -> Result<Step<T>, Fail> {
    match &g.failure {
        Some(failure) => Err(Fail::Broken(failure.clone())),
        None => Ok(Step::Done(end)),
    }
}

/// The next line without its `\n` or `\r\n`; `None` at the end of the stream. A last line with
/// no end of line is a line.
pub(crate) fn read_line(
    cx: &mut Ctx,
    feed: &Arc<Feed>,
    err: Mapper<'_>,
) -> Result<Option<String>, TypedError> {
    read_with(cx, feed, err, |g| {
        let limit = feed.line_limit.load(Ordering::SeqCst);
        let found = memchr::memchr(b'\n', g.available());
        let have = g.available().len();
        match found {
            Some(i) if i <= limit => {
                let mut line = g.take(i + 1);
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                String::from_utf8(line)
                    .map(|s| Step::Done(Some(s)))
                    .map_err(|_| Fail::NotText)
            }
            Some(_) => Err(Fail::TooLong(limit)),
            None if have > limit => Err(Fail::TooLong(limit)),
            None if g.ended => {
                if have == 0 {
                    return at_end(g, None);
                }
                if let Some(failure) = &g.failure {
                    return Err(Fail::Broken(failure.clone()));
                }
                let line = g.take(have);
                String::from_utf8(line)
                    .map(|s| Step::Done(Some(s)))
                    .map_err(|_| Fail::NotText)
            }
            None => Ok(Step::Wait),
        }
    })
}

/// Up to `max` bytes, as soon as there is at least one; `None` at the end of the stream.
pub(crate) fn read_some(
    cx: &mut Ctx,
    feed: &Arc<Feed>,
    max: usize,
    err: Mapper<'_>,
) -> Result<Option<Vec<u8>>, TypedError> {
    read_with(cx, feed, err, |g| {
        if max == 0 {
            return Ok(Step::Done(Some(Vec::new())));
        }
        let have = g.available().len();
        if have > 0 {
            return Ok(Step::Done(Some(g.take(have.min(max)))));
        }
        if g.ended {
            return at_end(g, None);
        }
        Ok(Step::Wait)
    })
}

/// Exactly `n` bytes, or `Short` if the stream ends first (what is there stays readable).
pub(crate) fn read_exact(
    cx: &mut Ctx,
    feed: &Arc<Feed>,
    n: usize,
    err: Mapper<'_>,
) -> Result<Vec<u8>, TypedError> {
    cx.reserve_memory(n);
    read_with(cx, feed, err, |g| {
        let have = g.available().len();
        if have >= n {
            Ok(Step::Done(g.take(n)))
        } else if g.ended {
            match &g.failure {
                Some(failure) => Err(Fail::Broken(failure.clone())),
                None => Err(Fail::Short { want: n, have }),
            }
        } else {
            Ok(Step::Wait)
        }
    })
}

/// The bytes before the next `delim`, which is taken off the stream with them; `None` at the
/// end of the stream with nothing pending, and `TooLong` when `max` bytes pass without it.
pub(crate) fn read_until(
    cx: &mut Ctx,
    feed: &Arc<Feed>,
    delim: &[u8],
    max: usize,
    err: Mapper<'_>,
) -> Result<Option<Vec<u8>>, TypedError> {
    read_with(cx, feed, err, |g| {
        if let Some(i) = memchr::memmem::find(g.available(), delim) {
            if i > max {
                return Err(Fail::TooLong(max));
            }
            let mut out = g.take(i + delim.len());
            out.truncate(i);
            return Ok(Step::Done(Some(out)));
        }
        let have = g.available().len();
        // Bytes that could still be the start of the delimiter do not count yet.
        if have.saturating_sub(delim.len() - 1) > max {
            return Err(Fail::TooLong(max));
        }
        if g.ended {
            if have == 0 {
                return at_end(g, None);
            }
            if let Some(failure) = &g.failure {
                return Err(Fail::Broken(failure.clone()));
            }
            if have > max {
                return Err(Fail::TooLong(max));
            }
            return Ok(Step::Done(Some(g.take(have))));
        }
        Ok(Step::Wait)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taking_compacts_and_keeps_the_rest() {
        let feed = Feed::new(None);
        feed.push(&vec![b'a'; 200_000]);
        feed.push(b"end");
        let mut g = feed.lock();
        assert_eq!(g.take(150_000).len(), 150_000);
        assert_eq!(g.available().len(), 50_003);
        assert!(g.available().ends_with(b"end"));
        let n = g.available().len();
        assert_eq!(g.take(n).len(), 50_003);
        assert!(g.available().is_empty());
    }

    #[test]
    fn discarding_drops_what_is_unread_and_nothing_of_the_state_of_the_stream() {
        let feed = Feed::new(Some(10));
        feed.push(b"abcdef");
        assert_eq!(feed.lock().take(2), b"ab");
        assert!(feed.lock().must_ask());
        feed.discard_unread();
        assert!(feed.lock().available().is_empty());
        assert!(!feed.lock().must_ask(), "the ask is still open");
        // What comes after is kept, and a producer that waited for room goes on.
        feed.push(&[0; 10]);
        let producer = {
            let feed = Arc::clone(&feed);
            std::thread::spawn(move || feed.push(b"xy"))
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(!producer.is_finished(), "no room: it waits");
        feed.discard_unread();
        let limit = std::time::Instant::now() + Duration::from_secs(20);
        while !producer.is_finished() && std::time::Instant::now() < limit {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(producer.is_finished(), "the room made wakes the producer");
        producer.join().unwrap();
        assert_eq!(feed.take_all(), b"xy");
    }

    #[test]
    fn a_producer_with_a_cap_waits_for_the_reader() {
        let feed = Feed::new(Some(10));
        feed.push(&[0; 10]);
        let producer = {
            let feed = Arc::clone(&feed);
            std::thread::spawn(move || feed.push(&[1; 5]))
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(!producer.is_finished());
        assert_eq!(feed.take_all().len(), 10);
        producer.join().unwrap();
        assert_eq!(feed.take_all(), vec![1; 5]);
    }

    #[test]
    fn what_a_producer_delivers_stays_for_the_next_read_when_nobody_waits() {
        let feed = Feed::new(None);
        // The reader asked, and was cancelled: nobody waits when the answer comes.
        assert!(feed.lock().must_ask());
        assert!(!feed.lock().must_ask(), "asked once, until it answers");
        feed.deliver(b"late\n", false, None);
        assert_eq!(feed.lock().available(), b"late\n");
        assert!(
            feed.lock().must_ask(),
            "the answer came: asking is open again"
        );
        // The end of the input is kept for the read that comes, and taken by it only.
        feed.deliver(&[], true, None);
        assert!(feed.lock().is_ended());
        assert!(feed.lock().take_end().is_none());
        assert!(!feed.lock().is_ended());
    }

    #[test]
    fn a_starved_reader_lets_the_producer_past_the_cap() {
        let feed = Feed::new(Some(10));
        feed.push(&[0; 10]);
        // What `read_with` does when a read needs more than the cap lets in.
        feed.lock().starved = true;
        feed.changed.notify_all();
        let producer = {
            let feed = Arc::clone(&feed);
            std::thread::spawn(move || feed.push(&[1; 5]))
        };
        producer.join().unwrap();
        assert_eq!(feed.lock().available().len(), 15);
    }

    #[test]
    fn a_forgotten_waiter_is_gone_and_unstarves_the_feed() {
        let feed = Feed::new(Some(1));
        let called = Arc::new(AtomicUsize::new(0));
        {
            let mut g = feed.lock();
            g.starved = true;
            for id in 0..3 {
                let called = Arc::clone(&called);
                g.wakers.push((
                    id,
                    Box::new(move || {
                        called.fetch_add(1, Ordering::SeqCst);
                    }),
                ));
            }
        }
        feed.forget_waiter(1);
        // The others were woken to look again; the forgotten one was not called.
        assert_eq!(called.load(Ordering::SeqCst), 2);
        let g = feed.lock();
        assert!(!g.starved);
        assert!(g.wakers.is_empty());
    }

    #[test]
    fn closing_releases_a_producer_and_drops_what_it_sends() {
        let feed = Feed::new(Some(1));
        feed.push(&[0]);
        let producer = {
            let feed = Arc::clone(&feed);
            std::thread::spawn(move || feed.push(&[1; 5]))
        };
        std::thread::sleep(Duration::from_millis(20));
        feed.close();
        producer.join().unwrap();
        assert!(feed.take_all().is_empty());
    }
}
