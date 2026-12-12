//! The terminal on Windows: the console's modes and size, and resizes by looking.
//!
//! Raw mode asks the console for what a Unix terminal sends: `ENABLE_VIRTUAL_TERMINAL_INPUT`
//! makes a key press arrive as the same bytes (`ESC [ A` for the Up arrow), so the one decoder
//! serves both, and the same stdin reader reads them. A window buffer size record, which
//! `ReadConsoleInput` would give, is consumed by the reader that gives bytes, so a resize is
//! found by comparing the console's window size while somebody waits for events (every
//! [`POLL`]): a resize is told that long after it happened, at most, and two sizes between two
//! looks are one resize.

// Unsafe by nature: the console API, each block says why it is sound.
#![allow(unsafe_code)]

use std::os::windows::io::AsRawHandle;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::System::Console::{
    CONSOLE_MODE, CONSOLE_SCREEN_BUFFER_INFO, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT,
    ENABLE_PROCESSED_INPUT, ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_INPUT,
    ENABLE_VIRTUAL_TERMINAL_PROCESSING, FlushConsoleInputBuffer, GetConsoleMode,
    GetConsoleScreenBufferInfo, GetStdHandle, STD_ERROR_HANDLE, STD_HANDLE, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE, SetConsoleMode,
};

use super::Stream;

/// How often the console's size is looked at while resizes are wanted.
const POLL: Duration = Duration::from_millis(100);

fn which(stream: Stream) -> STD_HANDLE {
    match stream {
        Stream::Stdin => STD_INPUT_HANDLE,
        Stream::Stdout => STD_OUTPUT_HANDLE,
        Stream::Stderr => STD_ERROR_HANDLE,
    }
}

type Handle = windows_sys::Win32::Foundation::HANDLE;

fn handle(stream: Stream) -> Option<Handle> {
    // SAFETY: `GetStdHandle` only reads the process's table of standard handles.
    let h = unsafe { GetStdHandle(which(stream)) };
    (!h.is_null() && h != INVALID_HANDLE_VALUE).then_some(h)
}

fn mode_of(h: Handle) -> Option<CONSOLE_MODE> {
    let mut mode: CONSOLE_MODE = 0;
    // SAFETY: `h` is a handle the system gave; `mode` is a local. It fails for a file or a pipe.
    (unsafe { GetConsoleMode(h, &raw mut mode) } != 0).then_some(mode)
}

pub(super) fn is_tty(stream: Stream) -> bool {
    handle(stream).is_some_and(|h| mode_of(h).is_some())
}

/// The window of the console screen buffer `h`, in columns and rows.
fn window_of(h: Handle) -> Option<(u32, u32)> {
    // SAFETY: plain data that the call fills in.
    let info = unsafe {
        let mut info: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
        if GetConsoleScreenBufferInfo(h, &raw mut info) == 0 {
            return None;
        }
        info
    };
    let w = i32::from(info.srWindow.Right) - i32::from(info.srWindow.Left) + 1;
    let r = i32::from(info.srWindow.Bottom) - i32::from(info.srWindow.Top) + 1;
    (w > 0 && r > 0).then_some((w as u32, r as u32))
}

/// Standard output's size, else standard error's, else that of the console whose input is
/// standard input (`CONOUT$`).
pub(super) fn size() -> Option<(u32, u32)> {
    for stream in [Stream::Stdout, Stream::Stderr] {
        if let Some(size) = handle(stream)
            .filter(|h| mode_of(*h).is_some())
            .and_then(window_of)
        {
            return Some(size);
        }
    }
    if is_tty(Stream::Stdin) {
        let out = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("CONOUT$")
            .ok()?;
        return window_of(out.as_raw_handle());
    }
    None
}

/// The modes the console had before raw mode: the input's, and the output's when it is a console.
pub(super) struct Saved {
    input: CONSOLE_MODE,
    output: Option<(Handle, CONSOLE_MODE)>,
}

// SAFETY: a console handle is a number the system gives to the whole process.
unsafe impl Send for Saved {}

/// Raw mode: no echo, no line editing, no processing of Ctrl-C (it is a key; Ctrl-Break still
/// is the console's event), and the keys sent as the terminal's own sequences. The output keeps
/// processing `\n` and gets escape sequences (virtual terminal processing).
pub(super) fn enter_raw() -> std::io::Result<Saved> {
    let input = handle(Stream::Stdin).ok_or_else(std::io::Error::last_os_error)?;
    let before = mode_of(input).ok_or_else(std::io::Error::last_os_error)?;
    let raw = (before & !(ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT))
        | ENABLE_VIRTUAL_TERMINAL_INPUT;
    // SAFETY: `input` is the console's input handle.
    if unsafe { SetConsoleMode(input, raw) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut output = None;
    if let Some(h) = handle(Stream::Stdout)
        && let Some(mode) = mode_of(h)
    {
        // Best effort: an old console that cannot do it is left as it is.
        // SAFETY: `h` is the console's output handle.
        unsafe {
            SetConsoleMode(
                h,
                mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING,
            );
        }
        output = Some((h, mode));
    }
    Ok(Saved {
        input: before,
        output,
    })
}

pub(super) fn restore(saved: &Saved) {
    if let Some(input) = handle(Stream::Stdin) {
        // SAFETY: `input` is the console's input handle; the mode is one it had.
        unsafe {
            SetConsoleMode(input, saved.input);
        }
    }
    if let Some((h, mode)) = saved.output {
        // SAFETY: as above, for the output.
        unsafe {
            SetConsoleMode(h, mode);
        }
    }
}

/// Writes control sequences to the console: standard output, or standard error when only that
/// one is a console.
pub(super) fn write_tty(bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if is_tty(Stream::Stdout) {
        let mut out = std::io::stdout().lock();
        out.write_all(bytes)?;
        out.flush()
    } else if is_tty(Stream::Stderr) {
        let mut out = std::io::stderr().lock();
        out.write_all(bytes)?;
        out.flush()
    } else {
        Err(std::io::ErrorKind::NotConnected.into())
    }
}

unsafe extern "C" {
    fn atexit(f: extern "C" fn()) -> i32;
}

/// Registers `f` to run when the process ends through `exit`.
pub(super) fn at_exit(f: extern "C" fn()) {
    // SAFETY: the C runtime's `atexit`, with a function that stays.
    unsafe {
        atexit(f);
    }
}

// --- resizes ----------------------------------------------------------------------------------

struct Watch {
    users: usize,
    /// Bumped each time the thread must start afresh (a new first user).
    running: bool,
}

static WATCH: Mutex<Watch> = Mutex::new(Watch {
    users: 0,
    running: false,
});
static CHANGED: Condvar = Condvar::new();

/// Someone wants resizes: a thread looks at the console's size until the last one lets go.
pub(super) fn watch_resizes() -> bool {
    let mut w = WATCH.lock().unwrap_or_else(PoisonError::into_inner);
    w.users += 1;
    if !w.running {
        let started = std::thread::Builder::new()
            .name("colibri-term-resize".to_string())
            .spawn(poll)
            .is_ok();
        if !started {
            w.users -= 1;
            return false;
        }
        w.running = true;
    }
    true
}

pub(super) fn unwatch_resizes() {
    let mut w = WATCH.lock().unwrap_or_else(PoisonError::into_inner);
    w.users = w.users.saturating_sub(1);
    drop(w);
    CHANGED.notify_all();
}

fn poll() {
    let mut last = size();
    let mut w = WATCH.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        if w.users == 0 {
            w.running = false;
            return;
        }
        let (guard, _) = CHANGED
            .wait_timeout(w, POLL)
            .unwrap_or_else(PoisonError::into_inner);
        w = guard;
        if w.users == 0 {
            continue;
        }
        let now = size();
        if now != last {
            last = now;
            if now.is_some() {
                drop(w);
                super::on_resize();
                w = WATCH.lock().unwrap_or_else(PoisonError::into_inner);
            }
        }
    }
}

/// Drops the input that is pending in the console's input buffer (typed and not read yet).
pub(super) fn flush_input() {
    if let Some(h) = handle(Stream::Stdin) {
        // SAFETY: `h` is the standard input handle; it fails (and does nothing) for a pipe.
        unsafe {
            FlushConsoleInputBuffer(h);
        }
    }
}

// --- job control ------------------------------------------------------------------------------

/// Windows has no job control: nothing to watch.
pub(super) fn watch_job_control() -> bool {
    false
}

pub(super) fn unwatch_job_control() {}

/// Nothing to hold back: no job control.
pub(super) struct StopsHeldBack;

pub(super) fn hold_back_stops() -> StopsHeldBack {
    StopsHeldBack
}
