//! The termination signals of the process (`os.interrupted`).
//!
//! Nothing is installed until a program asks (`os.interrupted()` in a `colibri run`): then the
//! operating system's handler for `SIGINT` and `SIGTERM` (Windows: the console's Ctrl-C, Ctrl-Break
//! and close events) is installed once for the process, and each signal is sent as a string
//! (`"interrupt"` or `"terminate"`) into every channel that `os.interrupted()` handed out and that
//! the program still holds. The handler itself does nothing but note the signal: on Unix it writes
//! one byte to a pipe, and a thread of ours reads it and does the rest, so no allocation, lock or
//! channel is touched where only async-signal-safe calls are allowed.
//!
//! What happens to a signal is decided by [`Policy`], which has no operating system in it:
//!
//! - the first signal is delivered;
//! - another signal within [`COALESCE`] of it is the same Ctrl-C arriving twice (the terminal and
//!   a supervisor both pass it on, a process group is signalled, `kill` of a pair of processes)
//!   and is dropped;
//! - a signal after that, while the program is still running, is the user insisting: the process
//!   ends at once with exit code 130, without running `defer`s;
//! - when no channel is held any more (the program let go of them all), a signal does what it
//!   would have done without a handler.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use colibri_runtime::{SendOutcome, StrChannel, WeakStrChannel};

/// A second signal this soon after the first is the first one again.
pub(crate) const COALESCE: Duration = Duration::from_millis(300);

/// How many signals a channel holds that the program has not taken yet.
const CHANNEL_CAPACITY: usize = 4;

/// The value delivered for a signal.
pub(crate) const INTERRUPT: &str = "interrupt";
pub(crate) const TERMINATE: &str = "terminate";

/// What to do with one signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Send it to the program.
    Deliver,
    /// It is the one that was delivered, arriving again: ignore it.
    Duplicate,
    /// End the process now with exit code 130.
    Force,
}

/// The rule that turns a stream of signals into verdicts.
#[derive(Debug, Default)]
pub(crate) struct Policy {
    first: Option<Instant>,
}

impl Policy {
    pub(crate) const fn new() -> Policy {
        Policy { first: None }
    }

    pub(crate) fn on_signal(&mut self, now: Instant) -> Verdict {
        match self.first {
            None => {
                self.first = Some(now);
                Verdict::Deliver
            }
            Some(first) if now.saturating_duration_since(first) < COALESCE => Verdict::Duplicate,
            Some(_) => Verdict::Force,
        }
    }
}

/// What the handler's thread must do after [`Hub::deliver`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// Nothing more: the signal went to the program, or was a duplicate.
    Handled,
    /// End the process with exit code 130.
    Exit,
    /// Nobody holds a channel: let the signal do what it does without a handler.
    Default,
}

/// The channels that `os.interrupted()` handed out, and the policy.
pub(crate) struct Hub {
    inner: Mutex<HubState>,
}

struct HubState {
    subscribers: Vec<WeakStrChannel>,
    policy: Policy,
}

impl Hub {
    pub(crate) const fn new() -> Hub {
        Hub {
            inner: Mutex::new(HubState {
                subscribers: Vec::new(),
                policy: Policy::new(),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HubState> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A new channel that receives every signal from now on, for as long as it is held.
    pub(crate) fn subscribe(&self) -> StrChannel {
        let channel = StrChannel::new(CHANNEL_CAPACITY);
        let mut state = self.lock();
        state.subscribers.retain(WeakStrChannel::is_alive);
        if state.subscribers.is_empty() {
            // A program that begins again (`colibri run --watch` after an edit) starts from
            // its first Ctrl-C, not from the last run's.
            state.policy = Policy::new();
        }
        state.subscribers.push(channel.downgrade());
        channel
    }

    /// A signal arrived at `now`: sends it to the channels if the policy says so.
    pub(crate) fn deliver(&self, name: &str, now: Instant) -> Action {
        let mut state = self.lock();
        state.subscribers.retain(WeakStrChannel::is_alive);
        if state.subscribers.is_empty() {
            return Action::Default;
        }
        match state.policy.on_signal(now) {
            Verdict::Duplicate => Action::Handled,
            Verdict::Force => Action::Exit,
            Verdict::Deliver => {
                state
                    .subscribers
                    .retain(|s| s.try_send(name) != SendOutcome::Gone);
                Action::Handled
            }
        }
    }
}

static HUB: Hub = Hub::new();

/// A channel for the signals of this process; installs the operating system's handler the first
/// time. `Err` if the system refuses.
pub(crate) fn subscribe() -> Result<StrChannel, String> {
    install()?;
    Ok(HUB.subscribe())
}

/// A signal has arrived: acts on the hub's answer. `default` does what the signal would have done
/// without a handler (it differs by platform).
fn arrived(name: &str, default: impl FnOnce()) {
    match HUB.deliver(name, Instant::now()) {
        Action::Handled => {}
        Action::Exit => end_process(130),
        Action::Default => default(),
    }
}

#[cfg(unix)]
mod sys {
    use super::{INTERRUPT, TERMINATE, arrived};
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicI32, Ordering};

    /// The write end of the pipe the handler uses.
    static PIPE_WRITE: AtomicI32 = AtomicI32::new(-1);

    extern "C" fn handler(signal: libc::c_int) {
        // Only async-signal-safe calls: `write` of one byte, with `errno` kept.
        let saved = std::io::Error::last_os_error().raw_os_error();
        let fd = PIPE_WRITE.load(Ordering::Relaxed);
        if fd >= 0 {
            let byte = signal as u8;
            // SAFETY: `fd` is the write end of a pipe that stays open for the process's life;
            // the buffer is one byte on the stack. A full pipe (EAGAIN) drops the byte: the
            // signals before it are waiting to be read already.
            unsafe {
                libc::write(fd, (&raw const byte).cast(), 1);
            }
        }
        if let Some(code) = saved {
            set_errno(code);
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn set_errno(code: i32) {
        // SAFETY: the thread's own `errno`.
        unsafe { *libc::__errno_location() = code };
    }

    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    fn set_errno(code: i32) {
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
    fn set_errno(_code: i32) {}

    fn name_of(signal: i32) -> Option<&'static str> {
        match signal {
            libc::SIGINT => Some(INTERRUPT),
            libc::SIGTERM => Some(TERMINATE),
            _ => None,
        }
    }

    fn setup() -> Result<(), String> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` has room for the two descriptors `pipe` writes.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(format!(
                "cannot make the signal pipe: {}",
                std::io::Error::last_os_error()
            ));
        }
        let [read_fd, write_fd] = fds;
        // SAFETY: both are descriptors this function just made.
        unsafe {
            for fd in [read_fd, write_fd] {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            // A full pipe must not block the handler.
            let flags = libc::fcntl(write_fd, libc::F_GETFL);
            libc::fcntl(write_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        PIPE_WRITE.store(write_fd, Ordering::Relaxed);
        std::thread::Builder::new()
            .name("colibri-signals".to_string())
            .spawn(move || reader(read_fd))
            .map_err(|e| format!("cannot start the signal thread: {e}"))?;
        for signal in [libc::SIGINT, libc::SIGTERM] {
            // SAFETY: a zeroed `sigaction` is valid to fill; the handler is async-signal-safe.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = handler as extern "C" fn(libc::c_int) as usize;
                // Interrupted calls in other threads go on (`read` of standard input and so on).
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&raw mut action.sa_mask);
                if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                    return Err(format!(
                        "cannot handle signal {signal}: {}",
                        std::io::Error::last_os_error()
                    ));
                }
            }
        }
        Ok(())
    }

    fn reader(fd: libc::c_int) {
        loop {
            let mut byte = 0u8;
            // SAFETY: reads one byte into a local from a descriptor that stays open.
            let n = unsafe { libc::read(fd, (&raw mut byte).cast(), 1) };
            if n == 0 {
                return;
            }
            if n < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return;
            }
            let signal = i32::from(byte);
            let Some(name) = name_of(signal) else {
                continue;
            };
            arrived(name, || {
                // SAFETY: back to the default action and send the signal to ourselves: the
                // process ends the way it would have without a handler.
                unsafe {
                    libc::signal(signal, libc::SIG_DFL);
                    libc::raise(signal);
                }
            });
        }
    }

    pub(super) fn install() -> Result<(), String> {
        static DONE: OnceLock<Result<(), String>> = OnceLock::new();
        DONE.get_or_init(setup).clone()
    }

    pub(super) fn end_process(code: i32) -> ! {
        // SAFETY: ends the process at once, without running anything of ours.
        unsafe { libc::_exit(code) }
    }
}

#[cfg(windows)]
mod sys {
    use super::{INTERRUPT, TERMINATE, arrived};
    use std::sync::OnceLock;
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
        SetConsoleCtrlHandler,
    };

    /// The value for a console event, and whether the system ends the process soon after the
    /// handler returns (close, logoff and shutdown: so the handler must not return until the
    /// program is done).
    pub(super) fn name_of(event: u32) -> Option<(&'static str, bool)> {
        match event {
            CTRL_C_EVENT | CTRL_BREAK_EVENT => Some((INTERRUPT, false)),
            CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => Some((TERMINATE, true)),
            _ => None,
        }
    }

    unsafe extern "system" fn handler(event: u32) -> i32 {
        let Some((name, ends)) = name_of(event) else {
            return 0;
        };
        let mut unhandled = false;
        arrived(name, || unhandled = true);
        if unhandled {
            // Not handled: the next handler (the system's, which ends the process) runs.
            return 0;
        }
        if ends {
            // The system ends the process when this returns, or after a few seconds: wait for
            // the program to end by itself (the process exits under this thread).
            loop {
                std::thread::sleep(std::time::Duration::from_secs(60));
            }
        }
        1
    }

    pub(super) fn install() -> Result<(), String> {
        static DONE: OnceLock<Result<(), String>> = OnceLock::new();
        DONE.get_or_init(|| {
            // SAFETY: registers a routine that only reads its argument and calls into Rust code
            // that is safe to call from any thread.
            if unsafe { SetConsoleCtrlHandler(Some(handler), 1) } == 0 {
                Err(format!(
                    "cannot handle console events: {}",
                    std::io::Error::last_os_error()
                ))
            } else {
                Ok(())
            }
        })
        .clone()
    }

    pub(super) fn end_process(code: i32) -> ! {
        std::process::exit(code)
    }
}

use sys::{end_process, install};

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ms: u64, base: Instant) -> Instant {
        base + Duration::from_millis(ms)
    }

    #[test]
    fn the_first_signal_is_delivered_and_one_right_after_it_is_the_same_ctrl_c() {
        let base = Instant::now();
        let mut p = Policy::new();
        assert_eq!(p.on_signal(base), Verdict::Deliver);
        assert_eq!(p.on_signal(at(1, base)), Verdict::Duplicate);
        assert_eq!(p.on_signal(at(299, base)), Verdict::Duplicate);
    }

    #[test]
    fn a_signal_after_the_window_ends_the_process() {
        let base = Instant::now();
        let mut p = Policy::new();
        assert_eq!(p.on_signal(base), Verdict::Deliver);
        assert_eq!(p.on_signal(at(300, base)), Verdict::Force);
        // and it stays so: a third one is as urgent as the second
        assert_eq!(p.on_signal(at(5000, base)), Verdict::Force);
    }

    #[test]
    fn a_hub_sends_to_held_channels_and_falls_back_to_the_default_when_none_is_held() {
        let base = Instant::now();
        let hub = Hub::new();
        // no channel was ever made: the signal keeps its default meaning
        assert_eq!(hub.deliver(INTERRUPT, base), Action::Default);
        let a = hub.subscribe();
        let b = hub.subscribe();
        assert_eq!(hub.deliver(INTERRUPT, base), Action::Handled);
        assert_eq!(hub.deliver(TERMINATE, at(10, base)), Action::Handled);
        assert_eq!(hub.deliver(INTERRUPT, at(500, base)), Action::Exit);
        drop((a, b));
        // the program let go of every channel: the default again, even after a first signal
        assert_eq!(hub.deliver(INTERRUPT, at(900, base)), Action::Default);
        // a new run of the program starts with its own first Ctrl-C
        let _c = hub.subscribe();
        assert_eq!(hub.deliver(INTERRUPT, at(901, base)), Action::Handled);
    }

    #[cfg(windows)]
    #[test]
    fn console_events_are_named() {
        use windows_sys::Win32::System::Console::*;
        assert_eq!(sys::name_of(CTRL_C_EVENT), Some((INTERRUPT, false)));
        assert_eq!(sys::name_of(CTRL_BREAK_EVENT), Some((INTERRUPT, false)));
        assert_eq!(sys::name_of(CTRL_CLOSE_EVENT), Some((TERMINATE, true)));
        assert_eq!(sys::name_of(CTRL_LOGOFF_EVENT), Some((TERMINATE, true)));
        assert_eq!(sys::name_of(CTRL_SHUTDOWN_EVENT), Some((TERMINATE, true)));
        assert_eq!(sys::name_of(99), None);
    }
}
