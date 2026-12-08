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
use std::sync::{Arc, OnceLock};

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
                    answer(&theirs, want, &mut buf, &mut input, &all);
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
) {
    loop {
        let read = input.read(buf);
        match (read, want) {
            (Ok(0), _) => return feed.deliver(&[], true, None),
            (Ok(n), Want::Chunk) => return feed.deliver(&buf[..n], false, None),
            (Ok(n), Want::All) if reading_all.load(Ordering::SeqCst) == 0 => {
                return feed.deliver(&buf[..n], false, None);
            }
            (Ok(n), Want::All) => feed.push(&buf[..n]),
            (Err(e), _) if e.kind() == std::io::ErrorKind::Interrupted => {}
            (Err(e), _) => {
                let why = e.to_string();
                let why = why
                    .split(" (os error")
                    .next()
                    .unwrap_or(&why)
                    .to_lowercase();
                let kind = feed::CutKind::Other;
                return feed.deliver(&[], true, Some(feed::Cut { kind, why }));
            }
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
        answer(&feed, Want::All, &mut buf, &mut input, &waiting);
        assert_eq!(input.1, 4);
        assert_eq!(feed.lock().available(), b"abc");
        assert!(feed.lock().is_ended());
        // It was cancelled: the read under way is kept, and the rest of the input is not read.
        let feed = Feed::new(None);
        let gone = AtomicUsize::new(0);
        let mut input = Pieces(vec![b"a", b"b", b"c"], 0);
        assert!(feed.lock().must_ask());
        answer(&feed, Want::All, &mut buf, &mut input, &gone);
        assert_eq!(input.1, 1, "one read, not the whole input");
        assert_eq!(feed.lock().available(), b"a");
        assert!(!feed.lock().is_ended());
        assert!(feed.lock().must_ask(), "the ask was answered");
    }
}
