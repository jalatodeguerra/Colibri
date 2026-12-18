//! `colibri run --watch` in a package with Rust bindings: this process stays and keeps the project
//! runner running. Colibri edits are the runner's business (it watches, patches and restarts in
//! place, as `colibri run --watch` always did). Rust edits are ours: when the runner the project
//! would have now is another one (a binding crate or a crate it names by path was edited, or a
//! manifest changed), the runner is built again, and on success the running one is stopped and the
//! new one started ("cold restart"); on failure cargo's errors are printed and the running one
//! goes on, until the next edit.
//!
//! Ending: the runner's exit code is ours, unchanged (a signal is `128 + n` on Unix). Ctrl-C
//! reaches both of us, so the runner ends and so do we (it is not passed on a second time). A
//! `SIGINT` or `SIGTERM` that another process sent to this one alone (`kill`) is passed on to the runner (the runner may handle it with `os.interrupted()`
//! and shut down cleanly), and this process ends with the runner. If this process dies in some other way, the
//! runner must not live on: on Unix it holds the read end of a pipe whose write end only this
//! process has, and ends when it sees the end of the file ([`die_with_parent`]); on Windows the
//! runner is in a job object that kills it when this process goes.

// Signals, descriptors and a job object: each block says why it is sound.
#![allow(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode};
use std::time::{Duration, Instant};

use colibri_runtime::ProjectBinding;

use crate::bindings::build::{self, Env, Options};
use crate::delegate::GUARD;

/// What the supervisor needs to build the runner again.
pub struct Project {
    pub env: Env,
    /// The folder of the package (what the command was given, or the script's folder).
    pub folder: PathBuf,
    pub root: PathBuf,
    pub found: Vec<ProjectBinding>,
    pub options: Options,
}

/// How often the child is looked at.
const TICK: Duration = Duration::from_millis(100);

fn note(text: &str) {
    eprintln!("colibri: {text}");
}

/// Runs `runner` with the command line this process got, and keeps it in step with the Rust code
/// of `project`. Returns when the runner ends.
pub fn supervise(mut project: Project, runner: PathBuf) -> ExitCode {
    let guard = match Guard::new() {
        Ok(g) => g,
        Err(e) => return fail(&format!("cannot supervise the runner: {e}")),
    };
    ignore_interrupts();
    let mut current = runner;
    let mut child = match spawn(&current, &guard) {
        Ok(c) => c,
        Err(e) => {
            return fail(&format!(
                "cannot run the runner `{}`: {e}",
                current.display()
            ));
        }
    };
    let mut manifests = manifest_times(&project);
    // The runner path a failed build was for: not tried again until it changes.
    let mut failed_for: Option<PathBuf> = None;
    let mut next_look = Instant::now() + MIN_LOOK;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return exit_code(status),
            Ok(None) => {}
            Err(e) => return fail(&format!("cannot wait for the runner: {e}")),
        }
        // Ctrl-C sent to this process alone (the terminal sends it to both): the runner gets it.
        if let Some(signal) = take_interrupt() {
            interrupt(&child, signal);
        }
        std::thread::sleep(TICK);
        if Instant::now() < next_look {
            continue;
        }
        let looked = Instant::now();
        // A manifest edit may add, drop or change a binding: ask the loader again.
        let now = manifest_times(&project);
        if now != manifests {
            manifests = now;
            match build::project(&project.folder) {
                Ok((root, found)) if !found.is_empty() => {
                    project.root = root;
                    project.found = found;
                }
                Ok(_) => note(
                    "the package declares no Rust bindings any more; restart `colibri run --watch` to run it without a project runner",
                ),
                Err(e) => note(&format!("cannot read the Rust bindings: {e}")),
            }
        }
        let expected =
            build::expected_runner(&project.env, &project.root, &project.found, project.options);
        // The next look waits in proportion to what this one cost (a big crate is looked at less
        // often), so that an idle watch stays a small share of a core.
        next_look = Instant::now() + next_look_after(looked.elapsed());
        let expected = match expected {
            Ok(path) => path,
            Err(e) => {
                note(&format!("cannot tell whether the Rust code changed: {e}"));
                continue;
            }
        };
        if expected == current || failed_for.as_ref() == Some(&expected) {
            continue;
        }
        note("Rust code changed: building the runner");
        let options = Options {
            rebuilding: true,
            ..project.options
        };
        match build::ensure_runner(&project.env, &project.root, &project.found, options) {
            Ok(built) => {
                failed_for = None;
                if built.path == current {
                    continue;
                }
                // Ctrl-C in the meantime ended the runner: this is the end, not a restart.
                if let Some(status) = ended_meanwhile(&mut child, false) {
                    return exit_code(status);
                }
                crate::delegate::say_interfaces(&built);
                note("Rust code changed: rebuilt the runner and restarted");
                stop(&mut child);
                current = built.path;
                child = match spawn(&current, &guard) {
                    Ok(c) => c,
                    Err(e) => {
                        return fail(&format!(
                            "cannot run the runner `{}`: {e}",
                            current.display()
                        ));
                    }
                };
            }
            Err(e) => {
                // Ctrl-C during the build: the runner is gone, and that is all there is to say.
                if let Some(status) = ended_meanwhile(&mut child, e.contains("cargo was stopped")) {
                    return exit_code(status);
                }
                eprintln!("error: {e}");
                note("the Rust code does not build; the old runner keeps running");
                failed_for = Some(expected);
            }
        }
        // A build is not a look: the next one comes at the shortest wait.
        next_look = Instant::now() + MIN_LOOK;
    }
}

/// After a build: did the runner end while it ran (Ctrl-C)? If this process was interrupted, the
/// runner is given the signal and a moment to end, so that the answer does not depend on which of
/// the two processes the system got to first.
fn ended_meanwhile(child: &mut Child, stopped: bool) -> Option<std::process::ExitStatus> {
    // (`stopped`: cargo itself was ended by a signal, which may reach this process a moment later.)
    let signal = take_interrupt();
    // A Ctrl-C of the terminal reached the runner on its own: nothing is passed on for it, but
    // the runner is given time to end.
    if signal.is_some() || take_from_terminal() || stopped {
        if let Some(signal) = signal {
            interrupt(child, signal);
        }
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until {
            if let Ok(Some(status)) = child.try_wait() {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    child.try_wait().ok().flatten()
}

/// The least time between two looks at the Rust code.
const MIN_LOOK: Duration = Duration::from_millis(500);

/// When the next look is, given what the last one took: never sooner than [`MIN_LOOK`], and not
/// before 20 times the cost of a look, which keeps the watch under about 5% of a core.
pub fn next_look_after(last: Duration) -> Duration {
    MIN_LOOK.max(last * 20)
}

/// Stops a runner to start another: it is asked to end (so that it, and what it started, can
/// clean up) and killed if it has not ended after a short while.
fn stop(child: &mut Child) {
    #[cfg(unix)]
    {
        // SAFETY: sending a signal to a child of this process.
        unsafe {
            libc::kill(child.id() as i32, libc::SIGTERM);
        }
        let until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < until {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// The signal the handler caught and nobody has taken yet (0 for none): this process was
/// interrupted (`SIGINT`) or asked to end (`SIGTERM`).
#[cfg(unix)]
static INTERRUPTED: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// Set when the signal came from the terminal or the system and not from another process: the
/// runner got it too, through the process group, so nothing is passed on.
#[cfg(unix)]
static FROM_TERMINAL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
fn take_from_terminal() -> bool {
    FROM_TERMINAL.swap(false, std::sync::atomic::Ordering::SeqCst)
}

/// Whether a signal was sent to this process by another one (`kill`, `sigqueue`), and so to it
/// alone: a signal of the terminal, or of the system for the whole process group, has no sender
/// (`si_pid` 0, `si_code` of the kernel) and reaches the runner by itself.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn sent_by_a_process(code: i32, pid: i32) -> bool {
    (code == libc::SI_USER || code == libc::SI_QUEUE) && pid != 0
}

/// (macOS leaves `si_code` 0 for a signal of `kill`, so there the sender is what tells.)
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn sent_by_a_process(_code: i32, pid: i32) -> bool {
    pid != 0
}

#[cfg(unix)]
fn take_interrupt() -> Option<i32> {
    match INTERRUPTED.swap(0, std::sync::atomic::Ordering::SeqCst) {
        0 => None,
        signal => Some(signal),
    }
}

/// Passes `signal` on to the runner.
#[cfg(unix)]
fn interrupt(child: &Child, signal: i32) {
    // SAFETY: sending a signal to a child of this process; if the terminal sent it already,
    // a second one is harmless (a runner that handles it takes two in a moment for one).
    unsafe {
        libc::kill(child.id() as i32, signal);
    }
}

// (On Windows the console sends the event to every process on it.)
#[cfg(windows)]
fn take_interrupt() -> Option<i32> {
    None
}

#[cfg(windows)]
fn take_from_terminal() -> bool {
    false
}

#[cfg(windows)]
fn interrupt(_child: &Child, _signal: i32) {}

fn fail(message: &str) -> ExitCode {
    eprintln!("error: {message}");
    ExitCode::from(1)
}

/// The modification times of the manifests that name Rust bindings (and the root's).
fn manifest_times(project: &Project) -> Vec<(PathBuf, Option<std::time::SystemTime>)> {
    let mut paths = vec![project.root.join(colibri_runtime::MANIFEST_FILE)];
    for b in &project.found {
        let p = b.dir.join(colibri_runtime::MANIFEST_FILE);
        if !paths.contains(&p) {
            paths.push(p);
        }
    }
    paths
        .into_iter()
        .map(|p| {
            let t = std::fs::metadata(&p).and_then(|m| m.modified()).ok();
            (p, t)
        })
        .collect()
}

fn spawn(runner: &Path, guard: &Guard) -> std::io::Result<Child> {
    let mut command = Command::new(runner);
    command.args(std::env::args_os().skip(1)).env(GUARD, "1");
    guard.prepare(&mut command);
    let child = command.spawn()?;
    guard.adopt(&child);
    Ok(child)
}

#[cfg(unix)]
fn exit_code(status: std::process::ExitStatus) -> ExitCode {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => ExitCode::from(code as u8),
        (None, Some(signal)) => ExitCode::from((128 + signal) as u8),
        _ => ExitCode::from(1),
    }
}

#[cfg(windows)]
fn exit_code(status: std::process::ExitStatus) -> ExitCode {
    // The code as the system has it (a 32 bit number); `ExitCode` has 8 bits, so the process
    // leaves with `exit` instead.
    std::process::exit(status.code().unwrap_or(1))
}

/// This process passes a `SIGINT` or `SIGTERM` that another process sent to it on to the runner:
/// the runner ends, then so does this process, with the runner's status. A Ctrl-C of the terminal
/// reaches the runner by itself (same process group) and is not passed on: a second copy would
/// make a runner that handles signals end at once. (A handler that records the signal, not
/// `SIG_IGN`: an ignored signal stays ignored in what is started, cargo and the runner, and a
/// handler does not. A signal that was ignored when this process started stays ignored.)
#[cfg(unix)]
fn ignore_interrupts() {
    extern "C" fn interrupted(
        signal: i32,
        info: *mut libc::siginfo_t,
        _context: *mut libc::c_void,
    ) {
        // SAFETY: the system passes a valid `siginfo_t` to a handler installed with `SA_SIGINFO`.
        let (code, pid) = unsafe { ((*info).si_code, sender_pid(&*info)) };
        if sent_by_a_process(code, pid) {
            INTERRUPTED.store(signal, std::sync::atomic::Ordering::SeqCst);
        } else {
            FROM_TERMINAL.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn sender_pid(info: &libc::siginfo_t) -> i32 {
        // SAFETY: the union is plain integers and a `siginfo_t` that is borrowed is initialised
        // (the kernel fills the whole one it gives a handler of `SA_SIGINFO`), so reading the
        // field as the sender's pid is defined; it is that pid for `kill` and `sigqueue` and 0
        // for a signal of the kernel (and `sent_by_a_process` looks at `si_code` first, so it is
        // only believed for those).
        unsafe { info.si_pid() }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn sender_pid(info: &libc::siginfo_t) -> i32 {
        info.si_pid
    }
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: a zeroed `sigaction` is valid to fill; the handler only stores to atomics.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(signal, std::ptr::null(), &mut old) == 0
                && old.sa_sigaction == libc::SIG_IGN
            {
                continue;
            }
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction =
                interrupted as extern "C" fn(i32, *mut libc::siginfo_t, *mut libc::c_void) as usize;
            action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
            libc::sigemptyset(&raw mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

#[cfg(windows)]
fn ignore_interrupts() {
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler,
    };
    unsafe extern "system" fn ignore(kind: u32) -> i32 {
        i32::from(kind == CTRL_C_EVENT || kind == CTRL_BREAK_EVENT)
    }
    // SAFETY: the routine only reads its argument.
    unsafe {
        SetConsoleCtrlHandler(Some(ignore), 1);
    }
}

/// The variable that names the pipe a runner under a supervisor watches (Unix).
#[cfg(unix)]
pub const PARENT_FD: &str = "COLIBRI_SUPERVISOR_FD";

/// In a runner: ends the process when the supervisor that started it is gone. The runner holds the
/// read end of a pipe of which the supervisor holds the only write end; the read ends with the end
/// of the file when the supervisor's process ends, however it ends.
pub fn die_with_parent() {
    #[cfg(unix)]
    {
        use std::io::Read;
        let Some(value) = std::env::var(PARENT_FD).ok() else {
            return;
        };
        // Not for the programs this runner runs: the variable that names the descriptor is gone
        // (and the descriptor is closed on exec, in `parent_pipe`).
        // SAFETY: the start of `runner_main`, before any thread of ours exists (the one below is
        // started after this).
        unsafe {
            std::env::remove_var(PARENT_FD);
        }
        let Some(mut pipe) = parent_pipe(&value) else {
            return;
        };
        let _ = std::thread::Builder::new()
            .name("colibri-supervisor".into())
            .spawn(move || {
                let mut byte = [0u8; 1];
                // Nothing is ever written: a read returns when the other end is gone.
                loop {
                    match pipe.read(&mut byte) {
                        Ok(n) if n > 0 => {}
                        // A signal interrupted the read: not the end of the file.
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        _ => std::process::exit(1),
                    }
                }
            });
    }
}

/// The pipe a supervisor named in `value` (the text of [`PARENT_FD`]), made ours to read; `None`
/// when `value` is not what a supervisor gives: the read end of a pipe, open, above the three
/// standard descriptors. The variable is the supervisor's to set, but a value left over in some
/// other shell would otherwise make this process read, and own, a descriptor that is not a
/// pipe's end (standard input, a file): `File::from_raw_fd` is for descriptors that are open
/// and nobody else owns. This runs before the runner opens anything (`runner_main`'s start), so
/// a descriptor above 2 is one the process was started with, which nothing in it owns.
#[cfg(unix)]
fn parent_pipe(value: &str) -> Option<std::fs::File> {
    use std::os::fd::FromRawFd;
    let fd = value.parse::<i32>().ok().filter(|fd| *fd > 2)?;
    // SAFETY: `fcntl` and `fstat` on any number are defined; they fail (`EBADF`) when the
    // descriptor is not open, and then nothing is taken. `stat` is plain data that `fstat` fills.
    let pipe_read_end = unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        let mut stat: libc::stat = std::mem::zeroed();
        flags >= 0
            && flags & libc::O_ACCMODE == libc::O_RDONLY
            && libc::fstat(fd, &mut stat) == 0
            && stat.st_mode & libc::S_IFMT == libc::S_IFIFO
    };
    // SAFETY: as above. Closed on exec: not for the programs this runner runs.
    if !pipe_read_end || unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
        return None;
    }
    // SAFETY: an open read end of a pipe (checked above) that the process was started with and
    // nothing in it owns (see above): the supervisor passed it for this process alone.
    Some(unsafe { std::fs::File::from_raw_fd(fd) })
}

/// What ties the runners to this process.
#[cfg(unix)]
struct Guard {
    read: i32,
    /// Kept open for as long as this process lives: its end is the signal.
    _write: std::fs::File,
}

#[cfg(unix)]
impl Guard {
    fn new() -> std::io::Result<Guard> {
        use std::os::fd::FromRawFd;
        let mut fds = [0i32; 2];
        // SAFETY: `fds` has room for the two descriptors.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // The write end must not be inherited (or the end of the file would never come); the read
        // end must.
        // SAFETY: both descriptors are ours.
        unsafe {
            libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(fds[0], libc::F_SETFD, 0);
        }
        // SAFETY: `fds[1]` is a descriptor just made and owned here.
        let write = unsafe { std::fs::File::from_raw_fd(fds[1]) };
        Ok(Guard {
            read: fds[0],
            _write: write,
        })
    }

    fn prepare(&self, command: &mut Command) {
        command.env(PARENT_FD, self.read.to_string());
    }

    fn adopt(&self, _child: &Child) {}
}

#[cfg(unix)]
impl Drop for Guard {
    fn drop(&mut self) {
        // SAFETY: `self.read` is an open file descriptor owned by this `Guard`.
        unsafe {
            libc::close(self.read);
        }
    }
}

#[cfg(windows)]
struct Guard {
    job: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl Guard {
    fn new() -> std::io::Result<Guard> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        // SAFETY: plain system calls with valid arguments.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                let err = std::io::Error::last_os_error();
                CloseHandle(job);
                return Err(err);
            }
            Ok(Guard { job })
        }
    }

    fn prepare(&self, _command: &mut Command) {}

    /// The runner joins the job: when this process ends, the system kills what is in it.
    fn adopt(&self, child: &Child) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        // SAFETY: both handles are valid; a failure leaves the runner outside the job.
        unsafe {
            AssignProcessToJobObject(self.job, child.as_raw_handle());
        }
    }
}

#[cfg(windows)]
impl Drop for Guard {
    fn drop(&mut self) {
        // SAFETY: `self.job` is a valid job handle owned by this `Guard`.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.job);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_next_look_waits_in_proportion_to_the_last() {
        // A cheap look: the least time.
        assert_eq!(next_look_after(Duration::from_millis(1)), MIN_LOOK);
        assert_eq!(next_look_after(Duration::ZERO), MIN_LOOK);
        // A look of 43 ms (20,000 files): 20 times that, so the watch is at most 5% busy.
        assert_eq!(
            next_look_after(Duration::from_millis(43)),
            Duration::from_millis(860)
        );
        // The boundary: 25 ms is exactly the least time.
        assert_eq!(next_look_after(Duration::from_millis(25)), MIN_LOOK);
        assert!(next_look_after(Duration::from_millis(26)) > MIN_LOOK);
    }

    /// A `SIGTERM` that reaches the supervisor alone is passed to the runner (it used to end the
    /// supervisor, and the runner with it, with no chance to clean up), and so is `SIGINT`.
    #[cfg(unix)]
    #[test]
    fn a_signal_sent_to_the_supervisor_is_passed_on_to_the_runner() {
        use std::os::unix::process::ExitStatusExt;
        // The test process may have been started with `SIGINT` ignored (a non-interactive shell
        // does that to a command it runs with `&`), and `ignore_interrupts` leaves a signal that
        // was ignored at start alone, as it must. Start from the default, as under a test runner
        // in the foreground, so that the test does not depend on how it was launched, and put
        // back what the process had when the test ends, passed or failed. (No other test of this
        // binary touches these two signals or `INTERRUPTED`, so running in parallel is no race.)
        struct Restore([(libc::c_int, libc::sigaction); 2]);
        impl Drop for Restore {
            fn drop(&mut self) {
                for (signal, old) in &self.0 {
                    // SAFETY: puts back an action that `sigaction` gave.
                    unsafe {
                        libc::sigaction(*signal, old, std::ptr::null_mut());
                    }
                }
            }
        }
        // SAFETY: a zeroed `sigaction` is valid to fill, and `SIG_DFL` is a valid action; the
        // old actions are written into the array.
        let _restore = unsafe {
            let mut default: libc::sigaction = std::mem::zeroed();
            default.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&raw mut default.sa_mask);
            let mut saved = [
                (libc::SIGINT, std::mem::zeroed::<libc::sigaction>()),
                (libc::SIGTERM, std::mem::zeroed::<libc::sigaction>()),
            ];
            for (signal, old) in &mut saved {
                libc::sigaction(*signal, &default, old);
            }
            Restore(saved)
        };
        ignore_interrupts();
        for signal in [libc::SIGTERM, libc::SIGINT] {
            assert_eq!(take_interrupt(), None);
            let mut child = Command::new("sleep")
                .arg("60")
                .spawn()
                .expect("`sleep` starts");
            // SAFETY: signals this very process, whose handler was installed above. `kill` to
            // our own pid is a signal sent by a process (`raise` is too, on most systems, but
            // `kill` states it).
            unsafe {
                libc::kill(libc::getpid(), signal);
            }
            // `kill` aims at the process: any of its threads may run the handler, a moment later.
            let until = Instant::now() + Duration::from_secs(20);
            let mut caught = take_interrupt();
            while caught.is_none() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
                caught = take_interrupt();
            }
            assert_eq!(caught, Some(signal));
            assert!(!take_from_terminal());
            interrupt(&child, caught.unwrap_or_default());
            let status = child.wait().expect("the child ends");
            assert_eq!(status.signal(), Some(signal));
        }
    }

    /// A value in the variable that is not the read end of a pipe this process was given is not
    /// taken: it would make the runner read, and close, some other file (or, if it names a
    /// descriptor that is closed, end the process by the I/O-safety check of a debug build).
    #[cfg(unix)]
    #[test]
    fn a_supervisor_pipe_is_taken_only_when_it_is_a_pipe_s_read_end_above_the_standard_ones() {
        use std::os::fd::AsRawFd;
        for bad in ["", "x", "-1", "0", "1", "2", "2147483647"] {
            let got = parent_pipe(bad);
            let refused = got.is_none();
            // Whatever it was, it is not closed by this test (a mutant that takes it would).
            std::mem::forget(got);
            assert!(refused, "`{bad}` was taken as the supervisor's pipe");
        }
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` has room for the two descriptors.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // Open, but not a pipe's read end: the write end, and a file open for reading.
        let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
        for fd in [fds[1], file.as_raw_fd()] {
            let got = parent_pipe(&fd.to_string());
            let refused = got.is_none();
            std::mem::forget(got);
            assert!(
                refused,
                "descriptor {fd} was taken as the supervisor's pipe"
            );
        }
        let taken = parent_pipe(&fds[0].to_string()).expect("an open descriptor is taken");
        assert_eq!(taken.as_raw_fd(), fds[0]);
        // SAFETY: `fcntl` on an open descriptor.
        let flags = unsafe { libc::fcntl(fds[0], libc::F_GETFD) };
        assert!(flags & libc::FD_CLOEXEC != 0, "it must not reach a program");
        drop(taken);
        // SAFETY: the other end of the pipe above, still ours.
        unsafe { libc::close(fds[1]) };
    }

    /// Only a signal that a process sent is passed on; the terminal's reaches the runner by
    /// itself, and a second copy would end a runner that handles signals before it can clean up.
    #[cfg(unix)]
    #[test]
    fn only_a_signal_sent_by_a_process_is_passed_on() {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            assert!(sent_by_a_process(libc::SI_USER, 4242));
            assert!(sent_by_a_process(libc::SI_QUEUE, 4242));
            // no sender: the kernel (the terminal's Ctrl-C), or a signal of the system
            assert!(!sent_by_a_process(libc::SI_USER, 0));
            assert!(!sent_by_a_process(libc::SI_KERNEL, 0));
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            assert!(sent_by_a_process(0, 4242));
            assert!(!sent_by_a_process(0, 0));
        }
    }
}
