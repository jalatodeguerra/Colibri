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

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use colibri_runtime::{CancelToken, Ctx, Incomplete, TypedError};

type Waker = Box<dyn FnOnce() + Send>;

/// The longest line `read_line` accepts, without its end of line.
pub(crate) const MAX_LINE: usize = 1 << 20;

/// The most bytes one `read_exact` or `read_until` asks for.
pub(crate) const MAX_EXACT: usize = 1 << 30;

/// The longest delimiter `read_until` takes.
pub(crate) const MAX_DELIM: usize = 1024;

/// What is buffered, and how the stream stands.
pub(crate) struct Inner {
    data: Vec<u8>,
    head: usize,
    /// No more bytes will come (the pipe or the body ended).
    ended: bool,
    /// What ended the stream when it was not the normal end.
    failure: Option<String>,
    /// The script closed its handle.
    closed: bool,
    /// Nobody reads any more: what the producer pushes is dropped.
    detached: bool,
    /// How many unread bytes make the producer wait; `None` for no limit.
    cap: Option<usize>,
    /// A handle of the script reads this stream: what is unread is the handle's, and
    /// `take_all` leaves it there.
    owned: bool,
    /// A reader waits for more than `cap` lets in: the producer pushes past the cap until a
    /// read returns (or the reader gives up).
    starved: bool,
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
}

/// The shared end of a stream: see the module's text.
pub(crate) struct Feed {
    inner: Mutex<Inner>,
    /// Signalled by every change: for the threads that wait for the end and for room.
    changed: Condvar,
    /// The most bytes `read_line` takes before its end of line.
    pub(crate) line_limit: AtomicUsize,
}

impl Feed {
    pub(crate) fn new(cap: Option<usize>) -> Arc<Feed> {
        Arc::new(Feed {
            inner: Mutex::new(Inner {
                data: Vec::new(),
                head: 0,
                ended: false,
                failure: None,
                closed: false,
                detached: false,
                cap,
                owned: false,
                starved: false,
                version: 0,
                next_waiter: 0,
                wakers: Vec::new(),
            }),
            changed: Condvar::new(),
            line_limit: AtomicUsize::new(MAX_LINE),
        })
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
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

    /// Adds what arrived. With a `cap`, waits first while that much is unread (and nobody has
    /// detached). Called by the producing thread.
    pub(crate) fn push(&self, bytes: &[u8]) {
        let mut g = self.lock();
        while !g.detached && !g.starved && g.cap.is_some_and(|cap| g.available().len() >= cap) {
            g = self.changed.wait(g).unwrap_or_else(PoisonError::into_inner);
        }
        if g.detached {
            return;
        }
        g.data.extend_from_slice(bytes);
        self.wake(g);
    }

    /// Marks the end of the stream; `failure` says what cut it short, if something did.
    pub(crate) fn end(&self, failure: Option<String>) {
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
    pub(crate) fn is_detached(&self) -> bool {
        self.lock().detached
    }

    pub(crate) fn is_ended(&self) -> bool {
        self.lock().ended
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
    /// The stream was cut short by this error (after all that arrived before it was read).
    Broken(String),
    /// The wait could not be made (the runtime refused it).
    Wait(String),
}

pub(crate) type Mapper<'a> = &'a dyn Fn(Fail) -> TypedError;

/// Runs `step` on the buffer until it is done, suspending the coroutine whenever it says to
/// wait. The look and the registration of the waker are not one step, so a version number
/// tells a registration that something changed since the look, and it then resumes at once.
pub(crate) fn read_with<T>(
    cx: &mut Ctx,
    feed: &Arc<Feed>,
    err: Mapper<'_>,
    mut step: impl FnMut(&mut Inner) -> Result<Step<T>, Fail>,
) -> Result<T, TypedError> {
    loop {
        let seen = {
            let mut g = feed.lock();
            if g.closed {
                return Err(err(Fail::Closed));
            }
            match step(&mut g) {
                Ok(Step::Wait) => {
                    // The buffer is as full as the cap lets it be and this is not enough: the
                    // producer must go on, or both sides wait for each other.
                    if !g.starved && g.cap.is_some_and(|cap| g.available().len() >= cap) {
                        g.starved = true;
                        g.version += 1;
                        let seen = g.version;
                        drop(g);
                        feed.changed.notify_all();
                        seen
                    } else {
                        g.version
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
            g.wakers
                .push((id, Box::new(move || completer.complete(()))));
            drop(g);
            // A cancel takes the waker out at once (it runs now if the token is cancelled
            // already); a waker that was called meanwhile is simply not found.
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
            Err(Incomplete::NotStarted(m) | Incomplete::Dropped(m)) => {
                return Err(err(Fail::Wait(m)));
            }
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
