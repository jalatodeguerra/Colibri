//! The terminal on Unix: `isatty`, the size, the termios mode, and SIGWINCH.

use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

use super::Stream;

fn fd_of(stream: Stream) -> libc::c_int {
    match stream {
        Stream::Stdin => libc::STDIN_FILENO,
        Stream::Stdout => libc::STDOUT_FILENO,
        Stream::Stderr => libc::STDERR_FILENO,
    }
}

pub(super) fn is_tty(stream: Stream) -> bool {
    // SAFETY: `isatty` only looks at the descriptor number.
    unsafe { libc::isatty(fd_of(stream)) == 1 }
}

/// The columns and rows of the terminal on `fd`, if it is one and knows its size.
fn size_of(fd: libc::c_int) -> Option<(u32, u32)> {
    // SAFETY: `winsize` is plain data, and `TIOCGWINSZ` writes one into it.
    let ws = unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(fd, libc::TIOCGWINSZ, &raw mut ws) != 0 {
            return None;
        }
        ws
    };
    // A terminal that does not know (some emulators, a fresh pseudo-terminal) says 0.
    (ws.ws_col > 0 && ws.ws_row > 0).then_some((u32::from(ws.ws_col), u32::from(ws.ws_row)))
}

/// Standard output's size, else standard error's, else standard input's.
pub(super) fn size() -> Option<(u32, u32)> {
    [Stream::Stdout, Stream::Stderr, Stream::Stdin]
        .into_iter()
        .find_map(|s| size_of(fd_of(s)))
}

/// The mode the terminal had before raw mode.
pub(super) struct Saved(libc::termios);

/// Puts standard input's terminal in raw mode and gives the mode it had.
///
/// Like `cfmakeraw` but for the output: `OPOST` stays on, so that a `\n` written is still a
/// carriage return and a line feed (a program in raw mode writes lines as usual). Input: no
/// break, parity, 8th bit stripping, `\n` / `\r` translation or flow control (Ctrl-S and Ctrl-Q
/// are keys); local: no echo, no line editing, no signals from keys (Ctrl-C and Ctrl-Z are
/// keys) and no extended input processing (Ctrl-V is a key); 8 bits; a read returns with one byte.
pub(super) fn enter_raw() -> std::io::Result<Saved> {
    // SAFETY: `termios` is plain data that `tcgetattr` fills in.
    unsafe {
        let mut saved: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(libc::STDIN_FILENO, &raw mut saved) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut raw = saved;
        raw.c_iflag &= !(libc::IGNBRK
            | libc::BRKINT
            | libc::PARMRK
            | libc::ISTRIP
            | libc::INLCR
            | libc::IGNCR
            | libc::ICRNL
            | libc::IXON);
        raw.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG | libc::IEXTEN);
        raw.c_cflag &= !(libc::CSIZE | libc::PARENB);
        raw.c_cflag |= libc::CS8;
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        // After what was written has gone out, so that a prompt is not cut by the change.
        if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSADRAIN, &raw const raw) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Saved(saved))
    }
}

/// Gives the terminal its mode back. A terminal that is gone (the window closed) is not an
/// error worth anything.
pub(super) fn restore(saved: &Saved) {
    // SAFETY: `saved.0` is a `termios` that `tcgetattr` gave.
    unsafe {
        while libc::tcsetattr(libc::STDIN_FILENO, libc::TCSADRAIN, &raw const saved.0) != 0
            && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
        {}
    }
}

/// Writes control sequences to the terminal: standard output, or standard error when only that
/// one is a terminal.
pub(super) fn write_tty(bytes: &[u8]) -> std::io::Result<()> {
    let fd = if is_tty(Stream::Stdout) {
        libc::STDOUT_FILENO
    } else if is_tty(Stream::Stderr) {
        libc::STDERR_FILENO
    } else {
        return Err(std::io::ErrorKind::NotConnected.into());
    };
    let mut rest = bytes;
    while !rest.is_empty() {
        // SAFETY: writes from a live slice.
        let n = unsafe { libc::write(fd, rest.as_ptr().cast(), rest.len()) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            match e.kind() {
                std::io::ErrorKind::Interrupted => continue,
                // A terminal in non-blocking mode that is full: wait for room.
                std::io::ErrorKind::WouldBlock => {
                    std::thread::yield_now();
                    continue;
                }
                _ => return Err(e),
            }
        }
        rest = &rest[n as usize..];
    }
    Ok(())
}

/// Registers `f` to run when the process ends through `exit`.
pub(super) fn at_exit(f: extern "C" fn()) {
    // SAFETY: `f` is an `extern "C"` function that stays.
    unsafe {
        libc::atexit(f);
    }
}

// --- SIGWINCH ---------------------------------------------------------------------------------

/// The write end of the pipe the handler writes to, and the handler that was there before.
static PIPE_WRITE: AtomicI32 = AtomicI32::new(-1);
static PREVIOUS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn on_winch(signal: libc::c_int) {
    let saved = std::io::Error::last_os_error().raw_os_error();
    let fd = PIPE_WRITE.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = 1u8;
        // SAFETY: `fd` is the write end of a pipe that stays open for the process's life; a
        // full pipe (EAGAIN) drops the byte, and one already waits to be read.
        unsafe {
            libc::write(fd, (&raw const byte).cast(), 1);
        }
    }
    // The handler the program or the host had: it is called too.
    let previous = PREVIOUS.load(Ordering::Relaxed);
    if previous != 0 {
        // SAFETY: `previous` was a plain handler (not `SA_SIGINFO`, not `SIG_DFL`, not
        // `SIG_IGN`) when it was saved.
        let f: extern "C" fn(libc::c_int) = unsafe { std::mem::transmute(previous) };
        f(signal);
    }
    if let Some(code) = saved {
        restore_errno(code);
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn restore_errno(code: i32) {
    // SAFETY: the thread's own `errno`.
    unsafe { *libc::__errno_location() = code };
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
fn restore_errno(code: i32) {
    // SAFETY: the thread's own `errno`.
    unsafe { *libc::__error() = code };
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd"
)))]
fn restore_errno(_code: i32) {}

/// How many users want to hear about resizes, and the action that was there before the first.
struct Watch {
    users: usize,
    previous: Option<libc::sigaction>,
}

static WATCH: Mutex<Watch> = Mutex::new(Watch {
    users: 0,
    previous: None,
});

/// Starts the thread that turns the handler's bytes into calls of `on_resize`, once.
fn start_thread() -> bool {
    static STARTED: OnceLock<bool> = OnceLock::new();
    *STARTED.get_or_init(|| {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` has room for the two descriptors `pipe` writes.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return false;
        }
        let [read_fd, write_fd] = fds;
        // SAFETY: both are descriptors this function just made.
        unsafe {
            for fd in fds {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            // A full pipe must not block the handler.
            let flags = libc::fcntl(write_fd, libc::F_GETFL);
            libc::fcntl(write_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        PIPE_WRITE.store(write_fd, Ordering::Relaxed);
        std::thread::Builder::new()
            .name("colibri-term-resize".to_string())
            .spawn(move || {
                loop {
                    let mut byte = 0u8;
                    // SAFETY: reads one byte into a local from a descriptor that stays open.
                    let n = unsafe { libc::read(read_fd, (&raw mut byte).cast(), 1) };
                    if n == 0 {
                        return;
                    }
                    if n < 0 {
                        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                        {
                            continue;
                        }
                        return;
                    }
                    super::on_resize();
                }
            })
            .is_ok()
    })
}

/// Someone wants resizes: the handler is in place from the first until the last lets go.
/// Returns whether it is (the terminal may be unable to tell, and the thread may not start).
pub(super) fn watch_resizes() -> bool {
    let mut w = WATCH.lock().unwrap_or_else(PoisonError::into_inner);
    if w.users == 0 {
        if !start_thread() {
            return false;
        }
        // SAFETY: a zeroed `sigaction` is valid to fill; the handler is async-signal-safe
        // (a `write`, and the previous handler, which was installed as one).
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_winch as extern "C" fn(libc::c_int) as usize;
            // Calls interrupted in other threads go on (`read` of standard input).
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&raw mut action.sa_mask);
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(libc::SIGWINCH, &action, &raw mut old) != 0 {
                return false;
            }
            let plain = old.sa_flags & libc::SA_SIGINFO == 0
                && old.sa_sigaction != libc::SIG_DFL
                && old.sa_sigaction != libc::SIG_IGN;
            PREVIOUS.store(if plain { old.sa_sigaction } else { 0 }, Ordering::Relaxed);
            w.previous = Some(old);
        }
    }
    w.users += 1;
    true
}

/// The counterpart of a `watch_resizes` that returned `true`.
pub(super) fn unwatch_resizes() {
    let mut w = WATCH.lock().unwrap_or_else(PoisonError::into_inner);
    w.users = w.users.saturating_sub(1);
    if w.users == 0
        && let Some(old) = w.previous.take()
    {
        // SAFETY: puts back what `sigaction` gave.
        unsafe {
            libc::sigaction(libc::SIGWINCH, &old, std::ptr::null_mut());
        }
        PREVIOUS.store(0, Ordering::Relaxed);
    }
}
