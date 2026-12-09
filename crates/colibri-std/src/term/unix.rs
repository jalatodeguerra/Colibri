//! The terminal on Unix: `isatty`, the size, the termios mode, SIGWINCH, and job control (SIGTSTP
//! and SIGCONT).

use std::sync::atomic::{AtomicI32, AtomicU64, AtomicUsize, Ordering};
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

/// What a handler tells the thread of the pipe: a resize, a stop that is about to happen, a
/// continue.
const WINCH: u8 = b'W';
const STOP: u8 = b'T';
const CONT: u8 = b'C';

/// Tells the thread. Async-signal-safe: one `write` to a non-blocking pipe, `errno` untouched
/// by the caller's own save and restore. A full pipe (EAGAIN) drops the byte.
fn tell(byte: u8) {
    let fd = PIPE_WRITE.load(Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: `fd` is the write end of a pipe that stays open for the process's life.
        unsafe {
            libc::write(fd, (&raw const byte).cast(), 1);
        }
    }
}

extern "C" fn on_winch(signal: libc::c_int) {
    let saved = std::io::Error::last_os_error().raw_os_error();
    tell(WINCH);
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
                // The signals of job control and the size are for the handlers' sake only: this
                // thread must not run them (a handler that waits for this thread would wait for
                // itself).
                // SAFETY: a zeroed set is valid to fill; blocks signals for this thread only.
                unsafe {
                    let mut set: libc::sigset_t = std::mem::zeroed();
                    libc::sigemptyset(&raw mut set);
                    for signal in [libc::SIGWINCH, libc::SIGTSTP, libc::SIGCONT] {
                        libc::sigaddset(&raw mut set, signal);
                    }
                    libc::pthread_sigmask(libc::SIG_BLOCK, &raw const set, std::ptr::null_mut());
                }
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
                    match byte {
                        STOP => {
                            super::on_stop();
                            STOPS_DONE.fetch_add(1, Ordering::SeqCst);
                        }
                        CONT => super::on_continue(),
                        _ => super::on_resize(),
                    }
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

// --- job control ------------------------------------------------------------------------------

/// How many stops the thread has given the terminal back for.
static STOPS_DONE: AtomicU64 = AtomicU64::new(0);

/// How many users want job control, and what was there before the first.
struct Job {
    users: usize,
    previous_tstp: Option<libc::sigaction>,
    previous_cont: Option<libc::sigaction>,
}

static JOB: Mutex<Job> = Mutex::new(Job {
    users: 0,
    previous_tstp: None,
    previous_cont: None,
});

/// The SIGCONT handler that was there before, as for SIGWINCH.
static PREVIOUS_CONT: AtomicUsize = AtomicUsize::new(0);

extern "C" fn on_cont(signal: libc::c_int) {
    let saved = std::io::Error::last_os_error().raw_os_error();
    tell(CONT);
    let previous = PREVIOUS_CONT.load(Ordering::Relaxed);
    if previous != 0 {
        // SAFETY: `previous` was a plain handler when it was saved.
        let f: extern "C" fn(libc::c_int) = unsafe { std::mem::transmute(previous) };
        f(signal);
    }
    if let Some(code) = saved {
        restore_errno(code);
    }
}

fn sleep_millisecond() {
    let nap = libc::timespec {
        tv_sec: 0,
        tv_nsec: 1_000_000,
    };
    // SAFETY: `nanosleep` is async-signal-safe; an interrupted nap is just shorter.
    unsafe {
        libc::nanosleep(&nap, std::ptr::null_mut());
    }
}

/// Stops the process the way a shell expects: the terminal is given back (by the thread of the
/// pipe, which this waits for), the default action of SIGTSTP is back, the signal is sent to
/// this thread (which stops the process), and when it goes on (or the signal has no effect: a process group that no
/// shell looks after is orphaned, and the system drops a stop for it) the handler is back and
/// the thread takes the terminal again. Async-signal-safe.
fn stop_now() {
    let before = STOPS_DONE.load(Ordering::SeqCst);
    tell(STOP);
    // The thread gives the terminal back: a few milliseconds. A lock that is held for long
    // (a terminal that does not drain) is not waited for for ever.
    for _ in 0..3000 {
        if STOPS_DONE.load(Ordering::SeqCst) != before {
            break;
        }
        sleep_millisecond();
    }
    // SAFETY: only async-signal-safe calls; a zeroed `sigaction` is valid to fill.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&raw mut action.sa_mask);
        libc::sigaction(libc::SIGTSTP, &action, std::ptr::null_mut());
        // Blocked while its own handler runs.
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut set);
        libc::sigaddset(&raw mut set, libc::SIGTSTP);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const set, std::ptr::null_mut());
        // To this thread, which does not block it now: the process stops before `raise`
        // returns. (A signal to the process may go to another thread, which would act on it
        // only after the handler is back in place below, and run it again.)
        libc::raise(libc::SIGTSTP);
        // Continued.
        let mut ours: libc::sigaction = std::mem::zeroed();
        ours.sa_sigaction = on_tstp as extern "C" fn(libc::c_int) as usize;
        ours.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&raw mut ours.sa_mask);
        libc::sigaction(libc::SIGTSTP, &ours, std::ptr::null_mut());
    }
    tell(CONT);
}

/// Never runs on a thread that holds the lock of the mode (see [`hold_back_stops`]), nor on the
/// thread of the pipe, which blocks the signal.
extern "C" fn on_tstp(_signal: libc::c_int) {
    let saved = std::io::Error::last_os_error().raw_os_error();
    stop_now();
    if let Some(code) = saved {
        restore_errno(code);
    }
}

/// SIGTSTP blocked on this thread while it lives, as it was before after.
pub(super) struct StopsHeldBack(libc::sigset_t);

/// Holds SIGTSTP back on the calling thread: the lock of the mode is held with it, so that the
/// handler, which waits for the thread of the pipe to take that lock, never runs on the thread
/// that holds it. A SIGTSTP sent to the process meanwhile goes to another thread, or stays
/// pending until this ends.
pub(super) fn hold_back_stops() -> StopsHeldBack {
    // SAFETY: zeroed sets are valid to fill; changes the mask of this thread only.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut set);
        libc::sigaddset(&raw mut set, libc::SIGTSTP);
        let mut old: libc::sigset_t = std::mem::zeroed();
        libc::pthread_sigmask(libc::SIG_BLOCK, &raw const set, &raw mut old);
        StopsHeldBack(old)
    }
}

impl Drop for StopsHeldBack {
    fn drop(&mut self) {
        // SAFETY: puts back the mask that `pthread_sigmask` gave.
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &raw const self.0, std::ptr::null_mut());
        }
    }
}

/// Someone wants Ctrl-Z (SIGTSTP, from the shell or `kill -TSTP`) to give the terminal back
/// before the process stops, and SIGCONT to take it again. `false` when the process ignores
/// SIGTSTP (a job that was started in the background of a script): it is not stopped, so there
/// is nothing to do.
pub(super) fn watch_job_control() -> bool {
    if !start_thread() {
        return false;
    }
    let mut j = JOB.lock().unwrap_or_else(PoisonError::into_inner);
    if j.users == 0 {
        // SAFETY: zeroed `sigaction`s are valid to fill; the handlers are async-signal-safe
        // (`write`, `nanosleep`, `sigaction`, `pthread_sigmask`, `raise` and a previous plain handler).
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(libc::SIGTSTP, std::ptr::null(), &raw mut old) != 0
                || old.sa_sigaction == libc::SIG_IGN
            {
                return false;
            }
            let mut tstp: libc::sigaction = std::mem::zeroed();
            tstp.sa_sigaction = on_tstp as extern "C" fn(libc::c_int) as usize;
            tstp.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&raw mut tstp.sa_mask);
            let mut previous_tstp: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(libc::SIGTSTP, &tstp, &raw mut previous_tstp) != 0 {
                return false;
            }
            let mut cont: libc::sigaction = std::mem::zeroed();
            cont.sa_sigaction = on_cont as extern "C" fn(libc::c_int) as usize;
            cont.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&raw mut cont.sa_mask);
            let mut previous_cont: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGCONT, &cont, &raw mut previous_cont);
            let plain = previous_cont.sa_flags & libc::SA_SIGINFO == 0
                && previous_cont.sa_sigaction != libc::SIG_DFL
                && previous_cont.sa_sigaction != libc::SIG_IGN;
            PREVIOUS_CONT.store(
                if plain { previous_cont.sa_sigaction } else { 0 },
                Ordering::Relaxed,
            );
            j.previous_cont = Some(previous_cont);
            // What was there for SIGTSTP is the default action, or a handler of a host's own,
            // which is not called meanwhile (the terminal must be given back first) and is
            // put back at the end.
            j.previous_tstp = Some(previous_tstp);
        }
    }
    j.users += 1;
    true
}

/// The counterpart of a `watch_job_control` that returned `true`.
pub(super) fn unwatch_job_control() {
    let mut j = JOB.lock().unwrap_or_else(PoisonError::into_inner);
    j.users = j.users.saturating_sub(1);
    if j.users == 0 {
        // SAFETY: puts back what was there for SIGTSTP and SIGCONT.
        unsafe {
            if let Some(old) = j.previous_tstp.take() {
                libc::sigaction(libc::SIGTSTP, &old, std::ptr::null_mut());
            }
            if let Some(old) = j.previous_cont.take() {
                libc::sigaction(libc::SIGCONT, &old, std::ptr::null_mut());
            }
        }
        PREVIOUS_CONT.store(0, Ordering::Relaxed);
    }
}

/// Stops the process group, as a program that suspends itself does (`kill(0, SIGTSTP)`): its
/// children in the group stop with it. With the handler of `watch_job_control` (`watched`) the
/// terminal is given back first; the signal is the process's, and any thread that does not
/// block it may take it (Linux and macOS aim it at the main thread), so this may return before
/// the process stops: the caller waits for the continue by itself.
///
/// Without that handler (outside raw mode) this returns after the process was continued (or at
/// once, when the system drops the stop: in an orphaned group), so that what the caller looks at
/// next is how things are after the continue: see [`stop_with_this_thread`].
pub(super) fn stop_process_group(watched: bool) {
    if !watched && stop_with_this_thread() {
        return;
    }
    // SAFETY: plain system call.
    unsafe {
        libc::kill(0, libc::SIGTSTP);
    }
}

/// The stop of [`stop_process_group`] when SIGTSTP has its default action, taken by the calling
/// thread itself: `false`, with nothing done, when it has another action (a host's own handler,
/// or ignored) or this thread blocks it.
///
/// A signal to the process is taken by another thread (Linux wakes the main thread), and the
/// caller runs on until that one has stopped the process: a `suspend` would return, and say
/// whether the program is in the foreground, before the stop. No change of the caller's mask
/// makes it wait for that: Linux lets go of the signal lock between taking a SIGTSTP off the
/// queue and starting the stop (to look whether the group is orphaned), and a caller that looks
/// at its signals then finds neither the signal nor a stop. So the rest of the group is sent the
/// signal while this process ignores it (an ignored signal is dropped when it is sent), and this
/// thread then sends it to itself, as `stop_now` does: the process stops before `raise`
/// returns, and only once.
fn stop_with_this_thread() -> bool {
    // SAFETY: zeroed `sigaction`s and sets are valid to fill; plain system calls.
    unsafe {
        let mut now: libc::sigaction = std::mem::zeroed();
        let mut mask: libc::sigset_t = std::mem::zeroed();
        if libc::sigaction(libc::SIGTSTP, std::ptr::null(), &raw mut now) != 0
            || now.sa_sigaction != libc::SIG_DFL
            || libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &raw mut mask) != 0
            || libc::sigismember(&raw const mask, libc::SIGTSTP) == 1
        {
            return false;
        }
        let mut ignore: libc::sigaction = std::mem::zeroed();
        ignore.sa_sigaction = libc::SIG_IGN;
        libc::sigemptyset(&raw mut ignore.sa_mask);
        libc::sigaction(libc::SIGTSTP, &ignore, std::ptr::null_mut());
        libc::kill(0, libc::SIGTSTP);
        // Linux queues it all the same when the main thread blocks it (a host's), and another
        // thread would take it once the default is back and stop the process a second time:
        // setting SIG_IGN drops what is pending.
        libc::sigaction(libc::SIGTSTP, &ignore, std::ptr::null_mut());
        libc::sigaction(libc::SIGTSTP, &now, std::ptr::null_mut());
        libc::raise(libc::SIGTSTP);
    }
    true
}

/// Whether this process's group is the foreground group of the terminal on standard input:
/// `None` when that cannot be told (standard input is not a terminal, or not this process's
/// controlling one).
pub(super) fn foreground() -> Option<bool> {
    // SAFETY: plain system calls on descriptor 0.
    unsafe {
        let group = libc::tcgetpgrp(libc::STDIN_FILENO);
        (group >= 0).then(|| group == libc::getpgrp())
    }
}

/// [`foreground`], `true` when that cannot be told: nothing is then known to be in the way.
pub(super) fn in_foreground() -> bool {
    foreground().unwrap_or(true)
}

/// Drops the input that is pending in the kernel for standard input's terminal (`tcflush`),
/// typed and not read yet. Nothing for what is not a terminal.
pub(super) fn flush_input() {
    // SAFETY: plain system call on descriptor 0.
    unsafe {
        libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    extern "C" fn hosts_own(_signal: libc::c_int) {}

    /// The action for SIGTSTP now.
    fn tstp_now() -> usize {
        // SAFETY: a zeroed `sigaction` is valid to fill; only reads the action.
        unsafe {
            let mut now: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGTSTP, std::ptr::null(), &raw mut now);
            now.sa_sigaction
        }
    }

    #[test]
    fn the_handler_of_sigtstp_that_was_there_is_put_back_when_job_control_is_not_watched() {
        let mine = hosts_own as extern "C" fn(libc::c_int) as usize;
        // SAFETY: a zeroed `sigaction` is valid to fill; the handler does nothing.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = mine;
            libc::sigemptyset(&raw mut action.sa_mask);
            libc::sigaction(libc::SIGTSTP, &action, std::ptr::null_mut());
        }
        assert!(watch_job_control());
        assert_eq!(tstp_now(), on_tstp as extern "C" fn(libc::c_int) as usize);
        unwatch_job_control();
        assert_eq!(tstp_now(), mine);
        // SAFETY: back to the default action.
        unsafe {
            libc::signal(libc::SIGTSTP, libc::SIG_DFL);
        }
    }
}
