//! `io`: standard input and error, and writing to standard output without a newline. `print`
//! stays the built-in (it goes through the same writer the `Vm` was built with).
//!
//! Reading the process's standard input suspends only the coroutine that reads, as the streams
//! of `process` and `http` do. A thread blocks in the read (there is no way to wait for a pipe or
//! a console on every system without one), and a coroutine that cannot be answered from what is
//! buffered asks it for more and suspends until it delivers, see [`Pump`]. A host that gave the
//! `Vm` its own input (`StdConfig::stdin`, and the workers of a thread task when the host made
//! them one, see `WorkerStd`) is read on the spot: it is in memory or at least not the process's
//! terminal. The workers of a host that gave the main `Vm` nothing read the process's input
//! through this same pump: it is process-wide, so there is one reader of fd 0 however many
//! threads ask, and what it holds is handed out under the feed's lock (no byte twice).

use std::io::{BufRead, Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};

use colibri_runtime::{Cap, Ctx, Error, TypedError, Vm};

use crate::config::State;
use crate::errors::error_kind;
use crate::feed::{self, Fail, Feed, Step};
use crate::{needs, plain};

error_kind!(
    "io",
    /// Why reading standard input failed (`io.Error.InvalidData`).
    Kind {
        /// The input is not valid UTF-8 text.
        InvalidData,
        Other,
    }
);

/// Runs `f` on the configured input, or on the process's standard input.
fn with_input<T>(
    cx: &mut Ctx,
    f: impl FnOnce(&mut dyn BufRead) -> std::io::Result<T>,
) -> Result<T, TypedError> {
    let result = match cx.state_mut::<State>().and_then(|s| s.stdin.as_mut()) {
        Some(input) => f(input.as_mut()),
        None => f(&mut std::io::stdin().lock()),
    };
    result.map_err(|e| {
        let kind = match e.kind() {
            std::io::ErrorKind::InvalidData => Kind::InvalidData,
            _ => Kind::Other,
        };
        kind.error(format!(
            "cannot read standard input: {}",
            crate::fs::reason(&e)
        ))
    })
}

/// What the thread that reads standard input is asked for.
#[derive(Clone, Copy)]
pub(crate) enum Want {
    /// One read: whatever is there next (a line the person typed).
    Chunk,
    /// Everything up to the end of the input.
    All,
}

/// The thread that reads the process's standard input, and the [`Feed`] it fills. It reads only
/// when a coroutine that found the feed short of what it needs asks (so input that nobody has
/// asked for stays where it is, for a program that was started with this one's input), and goes
/// on being blocked in its read when the coroutine that asked has been cancelled: the bytes it
/// gets are kept for the next read. It is never joined, so a read nobody answers does not keep
/// the program from ending.
pub(crate) struct Pump {
    pub(crate) feed: Arc<Feed>,
    asks: Sender<Want>,
    /// How many `read_all`s wait: an ask for everything stops at the next chunk once none does
    /// (it was cancelled), so that the input after it stays where it is.
    reading_all: Arc<AtomicUsize>,
}

/// Counts a `read_all` in [`Pump::reading_all`] for as long as it runs, also when its
/// coroutine is cancelled (the call unwinds).
struct ReadingAll<'a>(&'a AtomicUsize);

impl<'a> ReadingAll<'a> {
    fn new(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        ReadingAll(count)
    }
}

impl Drop for ReadingAll<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The size of one read of standard input.
const CHUNK: usize = 64 * 1024;

// --- giving the terminal to a program that is started on it ------------------------------------

/// What the reader of standard input is told to do: stop reading while a program that was
/// started on this terminal owns it (`process.Options.terminal`, `term.hand_over`), or it would
/// take the first keys that the program is meant to get.
///
/// The rule: the reader thread reads only when nobody has paused the input. On Unix it waits for
/// the descriptor to be readable (`poll`, or `select` where `poll` refuses a terminal device, as
/// macOS does for `/dev/tty`) before it reads, together with a pipe that [`pause_input`]
/// writes to, so that a read that has been asked for and is still waiting for a key (a
/// cancelled `read_event`, the second half of a lone Escape) is given up at once and takes
/// nothing: `pause_input` returns when the reader is out of its wait, never in the middle of a
/// read that has data. What was typed before the program started stays in the descriptor for
/// it, and what the reader had already taken stays in the feed for the next read. A read
/// begun after the pause waits until the pause ends. On Windows a read that is blocked in the
/// console cannot be called off: only reads begun after the pause are held back, so the first
/// key typed to the program may be taken by a read that was already waiting.
struct Gate {
    state: Mutex<GateState>,
    changed: Condvar,
}

struct GateState {
    /// How many pauses are in force.
    paused: usize,
    /// The reader is waiting for the descriptor to be readable, or reading it.
    reading: bool,
}

static GATE: Gate = Gate {
    state: Mutex::new(GateState {
        paused: 0,
        reading: false,
    }),
    changed: Condvar::new(),
};

/// How long [`pause_input`] waits for a read that does not end by itself.
#[cfg(unix)]
const PAUSE_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

impl Gate {
    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Called by the reader before each read: waits while the input is paused, then until the
    /// descriptor can be read. The returned scope is held for the read and the delivery of what
    /// it gave.
    fn begin_read(&self) -> ReadScope<'_> {
        let mut state = self.lock();
        loop {
            while state.paused > 0 {
                state.reading = false;
                self.changed.notify_all();
                state = self
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            state.reading = true;
            drop(state);
            let ready = sys::wait_readable();
            state = self.lock();
            if state.paused == 0 && ready {
                return ReadScope(self);
            }
        }
    }

    fn pause(&self) {
        let mut state = self.lock();
        state.paused += 1;
        if state.reading {
            sys::wake_reader();
        }
        #[cfg(unix)]
        {
            let start = std::time::Instant::now();
            while state.reading {
                let Some(left) = PAUSE_WAIT.checked_sub(start.elapsed()) else {
                    break;
                };
                state = self
                    .changed
                    .wait_timeout(state, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
        }
    }

    fn resume(&self) {
        let mut state = self.lock();
        state.paused = state.paused.saturating_sub(1);
        if state.paused == 0 {
            self.changed.notify_all();
        }
    }
}

/// Held while the reader reads: [`pause_input`] waits for it.
struct ReadScope<'a>(&'a Gate);

impl Drop for ReadScope<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.reading = false;
        self.0.changed.notify_all();
    }
}

/// Standard input is not read while this lives (see [`Gate`]). Returns after a read that was
/// waiting has been given up.
pub(crate) struct InputPause(());

pub(crate) fn pause_input() -> InputPause {
    GATE.pause();
    InputPause(())
}

impl Drop for InputPause {
    fn drop(&mut self) {
        GATE.resume();
    }
}

#[cfg(unix)]
#[allow(unsafe_code)] // `poll`, `select`, `read` and `write` on standard input and the wake pipe
mod sys {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// The pipe that wakes the reader out of its wait, as `(read end, write end)`.
    fn wake_pipe() -> Option<(libc::c_int, libc::c_int)> {
        static PIPE: OnceLock<Option<(libc::c_int, libc::c_int)>> = OnceLock::new();
        *PIPE.get_or_init(|| {
            // Both ends non-blocking: the reader drains what is there, a wake-up never waits. Neither
            // goes to a program that this process starts.
            let fds = crate::fdutil::cloexec_pipe().ok()?;
            for fd in fds {
                if crate::fdutil::set_nonblocking(fd).is_err() {
                    // SAFETY: both descriptors are this function's and are not used again.
                    unsafe {
                        libc::close(fds[0]);
                        libc::close(fds[1]);
                    }
                    return None;
                }
            }
            Some((fds[0], fds[1]))
        })
    }

    /// Set when `poll` showed that it cannot be used on standard input: macOS refuses it
    /// (`POLLNVAL`) for some terminal devices (`/dev/tty`), where `select` works. The reader
    /// then waits in `select`.
    static POLL_REFUSED: AtomicBool = AtomicBool::new(false);

    /// Waits until standard input can be read (or ended), or the reader is woken. `true`: read.
    pub(super) fn wait_readable() -> bool {
        let Some((wake_read, _)) = wake_pipe() else {
            return true;
        };
        wait(libc::STDIN_FILENO, wake_read)
    }

    /// Waits until `input` can be read (or ended), or `wake` is written to (what was written is
    /// taken). `true`: `input` is to be read.
    fn wait(input: libc::c_int, wake: libc::c_int) -> bool {
        let woken = if POLL_REFUSED.load(Ordering::Relaxed) {
            None
        } else {
            poll_both(input, wake)
        };
        let (readable, woken) = match woken {
            Some(both) => both,
            None => {
                POLL_REFUSED.store(true, Ordering::Relaxed);
                match select_both(input, wake) {
                    Some(both) => both,
                    // Neither works: read at once (a pause then waits for the read, for a
                    // while).
                    None => return true,
                }
            }
        };
        if woken {
            let mut sink = [0u8; 64];
            // SAFETY: reads into a local buffer from a non-blocking descriptor.
            while unsafe { libc::read(wake, sink.as_mut_ptr().cast(), sink.len()) } > 0 {}
        }
        readable
    }

    /// `poll` of the two: whether `input` is readable and whether `wake` is; `None` when
    /// `poll` refuses `input`.
    pub(super) fn poll_both(input: libc::c_int, wake: libc::c_int) -> Option<(bool, bool)> {
        let mut fds = [
            libc::pollfd {
                fd: input,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        loop {
            // SAFETY: `fds` is a live array of two `pollfd`.
            let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            if n >= 0 {
                break;
            }
            if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                return Some((true, false));
            }
        }
        if fds[0].revents & libc::POLLNVAL != 0 {
            return None;
        }
        Some((fds[0].revents != 0, fds[1].revents != 0))
    }

    /// `select` of the two, as [`poll_both`]; `None` when it cannot be used (a descriptor past
    /// what an `fd_set` holds, or `select` refuses).
    pub(super) fn select_both(input: libc::c_int, wake: libc::c_int) -> Option<(bool, bool)> {
        let top = input.max(wake);
        if input < 0 || wake < 0 || usize::try_from(top).map_or(true, |t| t >= libc::FD_SETSIZE) {
            return None;
        }
        loop {
            // SAFETY: a zeroed `fd_set` is valid to fill, and both descriptors are below
            // `FD_SETSIZE`.
            unsafe {
                let mut set: libc::fd_set = std::mem::zeroed();
                libc::FD_ZERO(&raw mut set);
                libc::FD_SET(input, &raw mut set);
                libc::FD_SET(wake, &raw mut set);
                let n = libc::select(
                    top + 1,
                    &raw mut set,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
                if n >= 0 {
                    return Some((
                        libc::FD_ISSET(input, &raw const set),
                        libc::FD_ISSET(wake, &raw const set),
                    ));
                }
                if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                    return None;
                }
            }
        }
    }

    /// Makes a reader that waits in [`wait_readable`] look at the pauses.
    pub(super) fn wake_reader() {
        if let Some((_, wake_write)) = wake_pipe() {
            let byte = 1u8;
            // SAFETY: writes one byte from a local to a non-blocking descriptor; a full pipe
            // means a wake-up is there already.
            unsafe {
                libc::write(wake_write, (&raw const byte).cast(), 1);
            }
        }
    }
}

#[cfg(not(unix))]
mod sys {
    pub(super) fn wait_readable() -> bool {
        true
    }

    pub(super) fn wake_reader() {}
}

static PUMP: OnceLock<Option<Pump>> = OnceLock::new();

/// The reader of standard input if one was started (it is when something has read).
pub(crate) fn started_pump() -> Option<&'static Pump> {
    PUMP.get().and_then(Option::as_ref)
}

/// The reader of standard input; `None` where no thread can be started (the reads then block).
fn pump() -> Option<&'static Pump> {
    PUMP.get_or_init(|| {
        let feed = Feed::new_with_mem_cap(None, None);
        // The line a script reads has no limit of its own (the memory limit is the bound).
        feed.line_limit
            .store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
        let (asks, wanted) = channel::<Want>();
        let theirs = Arc::clone(&feed);
        let reading_all = Arc::new(AtomicUsize::new(0));
        let all = Arc::clone(&reading_all);
        std::thread::Builder::new()
            .name("colibri-stdin".into())
            .spawn(move || {
                let mut buf = vec![0u8; CHUNK];
                let mut input = std::io::stdin();
                while let Ok(want) = wanted.recv() {
                    answer(&theirs, want, &mut buf, &mut input, &all, Some(&GATE));
                }
            })
            .ok()?;
        Some(Pump {
            feed,
            asks,
            reading_all,
        })
    })
    .as_ref()
}

/// Reads `input` for one ask, and tells the feed. An ask for everything goes on only while a
/// `read_all` waits (`reading_all`).
fn answer(
    feed: &Feed,
    want: Want,
    buf: &mut [u8],
    input: &mut impl Read,
    reading_all: &AtomicUsize,
    gate: Option<&Gate>,
) {
    loop {
        // Held for the read and until what it gave is in the feed: a pause of the input waits
        // for it (see [`Gate`]), so that `term.discard_input`, which pauses and then empties
        // the feed, never finds bytes on their way to it.
        let scope = gate.map(Gate::begin_read);
        let read = input.read(buf);
        let answered = match (read, want) {
            (Ok(0), _) => {
                feed.deliver(&[], true, None);
                true
            }
            (Ok(n), Want::Chunk) => {
                feed.deliver(&buf[..n], false, None);
                true
            }
            (Ok(n), Want::All) if reading_all.load(Ordering::SeqCst) == 0 => {
                feed.deliver(&buf[..n], false, None);
                true
            }
            (Ok(n), Want::All) => {
                feed.push(&buf[..n]);
                false
            }
            (Err(e), _) if e.kind() == std::io::ErrorKind::Interrupted => false,
            (Err(e), _) => {
                let why = e.to_string();
                let why = why
                    .split(" (os error")
                    .next()
                    .unwrap_or(&why)
                    .to_lowercase();
                let kind = feed::CutKind::Other;
                feed.deliver(&[], true, Some(feed::Cut { kind, why }));
                true
            }
        };
        drop(scope);
        if answered {
            return;
        }
    }
}

impl Pump {
    /// Asks for more, unless that was done already and has not been answered.
    pub(crate) fn ask(&self, g: &mut feed::Inner, want: Want) {
        if g.must_ask() {
            let _ = self.asks.send(want);
        }
    }
}

/// The error a failed read of standard input is.
fn read_error(fail: Fail) -> TypedError {
    match fail {
        Fail::NotText => Kind::InvalidData.error(format!(
            "cannot read standard input: {}",
            crate::fs::reason(&std::io::ErrorKind::InvalidData.into())
        )),
        Fail::Broken(cut) => Kind::Other.error(format!("cannot read standard input: {}", cut.why)),
        Fail::Wait(why) => Kind::Other.error(format!("cannot read standard input: {why}")),
        _ => Kind::Other.error("cannot read standard input"),
    }
}

/// The next line, without its line ending. Standard input is the process's: only this
/// coroutine waits for it.
fn pumped_line(cx: &mut Ctx, pump: &Pump) -> Result<Option<String>, TypedError> {
    feed::read_with(cx, &pump.feed, &read_error, |g| {
        if let Some(i) = memchr::memchr(b'\n', g.available()) {
            let mut line = g.take(i + 1);
            line.pop();
            // Exactly one line ending: "\n" or "\r\n".
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return String::from_utf8(line)
                .map(|l| Step::Done(Some(l)))
                .map_err(|_| Fail::NotText);
        }
        if g.is_ended() {
            // A last line has no ending, and a "\r" at the end of the input belongs to it.
            if let Some(cut) = g.take_end() {
                return Err(Fail::Broken(cut));
            }
            let rest = g.available().len();
            if rest == 0 {
                return Ok(Step::Done(None));
            }
            return String::from_utf8(g.take(rest))
                .map(|l| Step::Done(Some(l)))
                .map_err(|_| Fail::NotText);
        }
        pump.ask(g, Want::Chunk);
        Ok(Step::Wait)
    })
}

/// Everything up to the end of the input.
fn pumped_all(cx: &mut Ctx, pump: &Pump) -> Result<Vec<u8>, TypedError> {
    let _reading = ReadingAll::new(&pump.reading_all);
    feed::read_with(cx, &pump.feed, &read_error, |g| {
        if g.is_ended() {
            if let Some(cut) = g.take_end() {
                return Err(Fail::Broken(cut));
            }
            let all = g.available().len();
            return Ok(Step::Done(g.take(all)));
        }
        pump.ask(g, Want::All);
        Ok(Step::Wait)
    })
}

/// The pump to read the process's input with, when the `Vm` has no input of its own.
pub(crate) fn process_input(cx: &mut Ctx) -> Option<&'static Pump> {
    if cx.state_mut::<State>().is_some_and(|s| s.stdin.is_some()) {
        return None;
    }
    pump()
}

/// Writes to the configured standard error, or the process's.
pub(crate) fn write_stderr(cx: &mut Ctx, text: &str) {
    match cx.state_mut::<State>().and_then(|s| s.stderr.as_mut()) {
        Some(out) => {
            let _ = out.write_all(text.as_bytes());
        }
        None => {
            let _ = std::io::stderr().write_all(text.as_bytes());
        }
    }
}

/// Writes out what standard output and error hold back.
fn flush_all(cx: &mut Ctx) {
    cx.flush_stdout();
    match cx.state_mut::<State>().and_then(|s| s.stderr.as_mut()) {
        Some(out) => {
            let _ = out.flush();
        }
        None => {
            let _ = std::io::stderr().flush();
        }
    }
}

pub(crate) fn register(vm: &mut Vm) -> Result<(), Error> {
    Kind::declare(vm)?;
    let mut m = vm.std_module("io");
    // Where `print` writes, but with no newline added.
    plain(
        m.register_fn_named("write", ["text"], |cx: &mut Ctx, text: String| {
            cx.write_stdout(&text);
        }),
    )?;
    // Standard output keeps a partial line back until a newline, the end of the program or this
    // call; standard error is not buffered, but a configured writer may be.
    plain(m.register_fn_named("flush", [], |cx: &mut Ctx| {
        flush_all(cx);
    }))?;
    plain(
        m.register_fn_named("eprint", ["text"], |cx: &mut Ctx, text: String| {
            write_stderr(cx, &text);
        }),
    )?;
    plain(
        m.register_fn_named("eprintln", ["text"], |cx: &mut Ctx, text: String| {
            write_stderr(cx, &format!("{text}\n"));
        }),
    )?;
    // The next line without its line ending (one "\n" or "\r\n"), or `none` at the end of the input.
    needs(
        Cap::Os,
        m.register_fn_named("read_line", [], |cx: &mut Ctx| {
            // A prompt written without a newline must be on the screen before the program waits.
            cx.flush_stdout();
            if let Some(pump) = process_input(cx) {
                return pumped_line(cx, pump);
            }
            with_input(cx, |input| {
                let mut line = String::new();
                if input.read_line(&mut line)? == 0 {
                    return Ok(None);
                }
                // Exactly one line ending: "\n" or "\r\n". A "\r" that is not part of one (an
                // extra one before it, or one at the end of the input) belongs to the line.
                if line.ends_with('\n') {
                    line.pop();
                    if line.ends_with('\r') {
                        line.pop();
                    }
                }
                Ok(Some(line))
            })
        }),
    )?;
    needs(
        Cap::Os,
        m.register_fn_named("read_all", [], |cx: &mut Ctx| {
            cx.flush_stdout();
            if let Some(pump) = process_input(cx) {
                let bytes = pumped_all(cx, pump)?;
                return String::from_utf8(bytes).map_err(|_| read_error(Fail::NotText));
            }
            with_input(cx, |input| {
                let mut text = String::new();
                std::io::Read::read_to_string(input, &mut text)?;
                Ok(text)
            })
        }),
    )?;
    // The rest of standard input as bytes, whatever they hold (gzip data, an image).
    needs(
        Cap::Os,
        m.register_fn_named("read_all_bytes", [], |cx: &mut Ctx| {
            cx.flush_stdout();
            if let Some(pump) = process_input(cx) {
                return Ok(colibri_runtime::Bytes(pumped_all(cx, pump)?));
            }
            with_input(cx, |input| {
                let mut data = Vec::new();
                std::io::Read::read_to_end(input, &mut data)?;
                Ok(colibri_runtime::Bytes(data))
            })
        }),
    )?;
    Ok(())
}

#[cfg(test)]
#[allow(unsafe_code)] // `pipe`, `read`, `write` and `close` on the wake pipe
mod tests {
    use super::*;

    /// Gives one of its pieces per read, and counts the reads.
    struct Pieces(Vec<&'static [u8]>, usize);

    impl Read for Pieces {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.1 += 1;
            if self.0.is_empty() {
                return Ok(0);
            }
            let piece = self.0.remove(0);
            buf[..piece.len()].copy_from_slice(piece);
            Ok(piece.len())
        }
    }

    #[test]
    fn an_ask_for_everything_stops_at_the_next_chunk_once_no_read_all_waits() {
        let mut buf = vec![0u8; 16];
        // A `read_all` waits: everything, to the end.
        let feed = Feed::new(None);
        let waiting = AtomicUsize::new(1);
        let mut input = Pieces(vec![b"a", b"b", b"c"], 0);
        assert!(feed.lock().must_ask());
        answer(&feed, Want::All, &mut buf, &mut input, &waiting, None);
        assert_eq!(input.1, 4);
        assert_eq!(feed.lock().available(), b"abc");
        assert!(feed.lock().is_ended());
        // It was cancelled: the read under way is kept, and the rest of the input is not read.
        let feed = Feed::new(None);
        let gone = AtomicUsize::new(0);
        let mut input = Pieces(vec![b"a", b"b", b"c"], 0);
        assert!(feed.lock().must_ask());
        answer(&feed, Want::All, &mut buf, &mut input, &gone, None);
        assert_eq!(input.1, 1, "one read, not the whole input");
        assert_eq!(feed.lock().available(), b"a");
        assert!(!feed.lock().is_ended());
        assert!(feed.lock().must_ask(), "the ask was answered");
    }

    /// The two waits of the reader of standard input (`poll`, and `select` where `poll` is
    /// refused) tell input from a wake-up, each on its own.
    #[cfg(unix)]
    #[test]
    fn the_reader_s_waits_tell_input_from_a_wake_up() {
        fn pipe() -> (libc::c_int, libc::c_int) {
            let mut fds = [0 as libc::c_int; 2];
            // SAFETY: `fds` has room for the two descriptors `pipe` writes.
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            (fds[0], fds[1])
        }
        fn put(fd: libc::c_int) {
            let byte = 1u8;
            // SAFETY: writes one byte from a local.
            assert_eq!(unsafe { libc::write(fd, (&raw const byte).cast(), 1) }, 1);
        }
        fn take(fd: libc::c_int) {
            let mut byte = 0u8;
            // SAFETY: reads one byte into a local; the byte is there.
            assert_eq!(unsafe { libc::read(fd, (&raw mut byte).cast(), 1) }, 1);
        }
        type Wait = fn(libc::c_int, libc::c_int) -> Option<(bool, bool)>;
        for (name, wait) in [
            ("poll", sys::poll_both as Wait),
            ("select", sys::select_both as Wait),
        ] {
            let (input, input_w) = pipe();
            let (wake, wake_w) = pipe();
            put(input_w);
            assert_eq!(wait(input, wake), Some((true, false)), "{name}: input");
            take(input);
            put(wake_w);
            assert_eq!(wait(input, wake), Some((false, true)), "{name}: woken");
            take(wake);
            // A wait with nothing there yet ends when the input comes.
            let late = std::thread::spawn(move || put(input_w));
            assert_eq!(wait(input, wake), Some((true, false)), "{name}: later");
            late.join().unwrap();
            for fd in [input, input_w, wake, wake_w] {
                // SAFETY: descriptors this test made.
                unsafe { libc::close(fd) };
            }
        }
    }
}
