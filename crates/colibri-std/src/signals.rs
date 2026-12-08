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
//! - a signal is delivered to every channel held;
//! - another signal within [`COALESCE`] of the last one delivered is taken for the same Ctrl-C
//!   arriving twice (a cgroup kill, a process group) and is dropped;
//! - a later signal while a channel still holds one the program has not taken is the user
//!   insisting on a program that does not listen: the process ends at once, with exit code 130
//!   for `SIGINT` and 143 for `SIGTERM`, without running `defer`s. When the program took the
//!   earlier one (it is shutting down), the next signal is delivered like the first, so a
//!   program may use Ctrl-C more than once (cancel a job, stop a loop); only a signal the
//!   program leaves lying in its channel ends it;
//! - when no channel is held any more (the program let go of them all), a signal does what it
//!   would have done without a handler.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use colibri_runtime::{SendOutcome, StrChannel, WeakStrChannel};

/// A signal this soon after the last one delivered is the last one again.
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
    /// End the process now (the program left the last signal untaken).
    Force,
}

/// The rule that turns a stream of signals into verdicts.
#[derive(Debug, Default)]
pub(crate) struct Policy {
    last: Option<Instant>,
}

impl Policy {
    pub(crate) const fn new() -> Policy {
        Policy { last: None }
    }

    /// `unreceived`: a channel still holds a signal that the program has not taken.
    pub(crate) fn on_signal(&mut self, now: Instant, unreceived: bool) -> Verdict {
        match self.last {
            Some(last) if now.saturating_duration_since(last) < COALESCE => Verdict::Duplicate,
            Some(_) if unreceived => Verdict::Force,
            _ => {
                self.last = Some(now);
                Verdict::Deliver
            }
        }
    }
}

/// What the handler's thread must do after [`Hub::deliver`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// Nothing more: the signal went to the program, or was a duplicate.
    Handled,
    /// End the process with this exit code (128 + the signal's number).
    Exit(i32),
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
        let unreceived = state.subscribers.iter().any(|s| s.queued() > 0);
        match state.policy.on_signal(now, unreceived) {
            Verdict::Duplicate => Action::Handled,
            Verdict::Force => Action::Exit(if name == TERMINATE { 143 } else { 130 }),
            Verdict::Deliver => {
                state
                    .subscribers
                    .retain(|s| s.try_send(name) != SendOutcome::Gone);
                // The last channel went away while the signal was on its way: nobody can take
                // it, so it is as if there had been none.
                if state.subscribers.is_empty() {
                    state.policy = Policy::new();
                    return Action::Default;
                }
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

/// Whether this process hands its termination signals to a program (`SignalMode::Process`, the
/// `colibri` tool): set once by the `install` of such a `Vm`. A host that embeds the language
/// keeps its signals, so nothing of ours is installed for it.
static OWNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn claim_process_signals() {
    OWNED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Whether this process hands its termination signals to the program (the `colibri` tool).
pub(crate) fn owned() -> bool {
    OWNED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Installs the operating system's handler without subscribing a channel, so that a signal
/// that would end the process first kills the process groups of `process` children. Without a
/// channel held, the signal then does what it would have done without a handler. Errors are
/// ignored: the handler is a courtesy and the children still die with their `Child` (and a
/// terminal in raw mode is given back before the process ends, see `term`).
pub(crate) fn ensure_installed() {
    let _ = install();
}

/// A signal has arrived: acts on the hub's answer. `default` does what the signal would have done
/// without a handler (it differs by platform).
fn arrived(name: &str, default: impl FnOnce()) {
    match HUB.deliver(name, Instant::now()) {
        Action::Handled => {}
        Action::Exit(code) => {
            #[cfg(unix)]
            crate::process::kill_groups();
            crate::term::restore_terminal();
            end_process(code);
        }
        Action::Default => {
            #[cfg(unix)]
            crate::process::kill_groups();
            // The process ends after this: a terminal in raw mode must not stay so.
            crate::term::restore_terminal();
            default();
        }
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

    /// Has `signal` written to the pipe (see `handler`), unless the process was started
    /// ignoring it.
    fn handle(signal: libc::c_int) -> Result<(), String> {
        // SAFETY: a zeroed `sigaction` is valid to fill; the handler is async-signal-safe.
        unsafe {
            // A signal the process was started ignoring (`nohup`, a background job of a
            // script) stays ignored: the program never asked to be woken by it.
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(signal, std::ptr::null(), &mut old) == 0
                && old.sa_sigaction == libc::SIG_IGN
            {
                return Ok(());
            }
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
        Ok(())
    }

    /// Also handles SIGHUP (the terminal went away) the way the others are when no program
    /// listens: what must be undone is, and then the signal does what it does by default.
    pub(super) fn install_hangup() {
        static DONE: OnceLock<()> = OnceLock::new();
        DONE.get_or_init(|| {
            if install().is_ok() {
                let _ = handle(libc::SIGHUP);
            }
        });
    }

    fn setup() -> Result<(), String> {
        let mut fds = [0 as libc::c_int; 2];
        #[cfg(target_os = "linux")]
        {
            // SAFETY: `fds` has room for the two descriptors `pipe2` writes.
            if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
                return Err(format!(
                    "cannot make the signal pipe: {}",
                    std::io::Error::last_os_error()
                ));
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            // SAFETY: `fds` has room for the two descriptors `pipe` writes.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(format!(
                    "cannot make the signal pipe: {}",
                    std::io::Error::last_os_error()
                ));
            }
            // SAFETY: both are descriptors this function just made.
            unsafe {
                for fd in fds {
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                }
            }
        }
        let [read_fd, write_fd] = fds;
        // SAFETY: `write_fd` is a descriptor this function just made.
        unsafe {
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
            handle(signal)?;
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
            if signal == libc::SIGHUP {
                crate::process::kill_groups();
                crate::term::restore_terminal();
                // SAFETY: back to the default action and send the signal to ourselves.
                unsafe {
                    libc::signal(signal, libc::SIG_DFL);
                    libc::raise(signal);
                }
                continue;
            }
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

/// Also handles SIGHUP, so that a closed terminal ends the program the way a SIGTERM does when no
/// program listens (not on Windows, whose console events are all handled already).
pub(crate) fn ensure_hangup() {
    #[cfg(unix)]
    sys::install_hangup();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ms: u64, base: Instant) -> Instant {
        base + Duration::from_millis(ms)
    }

    #[test]
    fn a_signal_right_after_the_last_one_is_the_same_ctrl_c() {
        let base = Instant::now();
        let mut p = Policy::new();
        assert_eq!(p.on_signal(base, false), Verdict::Deliver);
        // even when the program has not taken the first yet
        assert_eq!(p.on_signal(at(1, base), true), Verdict::Duplicate);
        assert_eq!(p.on_signal(at(299, base), true), Verdict::Duplicate);
    }

    #[test]
    fn a_signal_is_forced_only_when_the_last_one_still_lies_untaken() {
        let base = Instant::now();
        let mut p = Policy::new();
        assert_eq!(p.on_signal(base, false), Verdict::Deliver);
        assert_eq!(p.on_signal(at(300, base), true), Verdict::Force);
        // the program took it (it listens): the next one is delivered like the first, and the
        // window counts from it
        let mut q = Policy::new();
        assert_eq!(q.on_signal(base, false), Verdict::Deliver);
        assert_eq!(q.on_signal(at(500, base), false), Verdict::Deliver);
        assert_eq!(q.on_signal(at(600, base), true), Verdict::Duplicate);
        assert_eq!(q.on_signal(at(900, base), true), Verdict::Force);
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
        // nothing took the signal from the channels: the next one ends the process, with the
        // code of its own signal
        assert_eq!(hub.deliver(INTERRUPT, at(500, base)), Action::Exit(130));
        assert_eq!(hub.deliver(TERMINATE, at(501, base)), Action::Exit(143));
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
