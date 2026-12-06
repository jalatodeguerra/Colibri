//! `process`: running other programs. Everything needs the `os` capability.
//!
//! `run` waits for the program and collects its output (on a background thread: inside a
//! coroutine only that coroutine waits, and cancelling it kills the program); `spawn` starts it
//! and gives back a `Child` a script can poll with `try_wait` (and `wait(0.01)` between polls, so other
//! coroutines keep running). A program that cannot be started is an `err`; one that runs and
//! exits with a non-zero status is an `Output` with that `status`.
//!
//! `shell(line)` hands the line to the system's shell: `sh -c` on Unix, `cmd /D /S /C "line"` on
//! Windows (so `%VAR%` and `&` there, `$VAR` and `;` elsewhere: a script that must run on both
//! starts its programs with `run`, whose arguments no shell reads). On Windows the line is
//! passed to `cmd` as it is, not as an ordinary argument (Rust would write a `"` in it as `\"`,
//! which `cmd` does not understand): `cmd` strips the first and the last quote of the command
//! line and runs the rest verbatim, and `/D` keeps AutoRun commands out. A `cwd` option that names
//! no folder is refused before anything starts, with the same message on every system. The
//! text a program writes is passed on unchanged, so what `cmd` writes ends its lines with
//! `\r\n`.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child as OsChild, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use colibri_runtime::{Bytes, CancelToken, Cap, Ctx, Error, HostType, TypeBuilder, TypedError, Vm};

use crate::config::{EnvSource, State};
use crate::errors::error_kind;
use crate::fs::reason;
use crate::needs;
use crate::values::value_struct;

error_kind!(
    "process",
    /// Why a program could not be run (`process.Error.NotFound`). A program that runs and
    /// exits with a non-zero status is an `Output`, except for `process.output`, which turns
    /// that into `Failed`.
    Kind {
        NotFound,
        PermissionDenied,
        Failed,
        Cancelled,
        /// The working folder (`options.cwd`) is missing or is not a folder.
        InvalidDirectory,
        Other,
    }
);

/// The variant of `process.Error` an I/O error is.
fn kind_of(e: &std::io::Error) -> Kind {
    match e.kind() {
        std::io::ErrorKind::NotFound => Kind::NotFound,
        std::io::ErrorKind::PermissionDenied => Kind::PermissionDenied,
        _ => Kind::Other,
    }
}

/// What a finished program left behind. `status` is its exit code; a program ended by a signal
/// has `-N` for signal N (Unix), and `-1` when the system says nothing more.
#[derive(Clone, Debug)]
pub(crate) struct Output {
    pub status: i64,
    pub stdout: String,
    pub stderr: String,
}

value_struct!(Output {
    status: i64,
    stdout: String,
    stderr: String,
});

/// What a finished program left behind, as the bytes it wrote (`process.run_bytes`): the
/// same as [`Output`] without the replacement of text that is not UTF-8.
#[derive(Clone, Debug)]
pub(crate) struct BytesOutput {
    pub status: i64,
    pub stdout: Bytes,
    pub stderr: Bytes,
}

value_struct!(BytesOutput {
    status: i64,
    stdout: Bytes,
    stderr: Bytes,
});

/// A finished program's output as the pipes delivered it: what `Output` and `BytesOutput` are
/// made from.
#[derive(Clone, Debug)]
struct Raw {
    status: i64,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    overflowed: bool,
}

impl Raw {
    fn text(self) -> Output {
        Output {
            status: self.status,
            stdout: text(self.stdout),
            stderr: text(self.stderr),
        }
    }

    fn bytes(self) -> BytesOutput {
        BytesOutput {
            status: self.status,
            stdout: Bytes(self.stdout),
            stderr: Bytes(self.stderr),
        }
    }
}

/// How to start a program beyond its name and arguments.
#[derive(Clone, Debug, Default)]
pub(crate) struct Options {
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub input: Option<String>,
    pub group: bool,
}

value_struct!(Options {
    cwd: Option<String>,
    env: BTreeMap<String, String>,
    input: Option<String>,
    group: bool,
});

fn status_code(status: ExitStatus) -> i64 {
    if let Some(code) = status.code() {
        return i64::from(code);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return -i64::from(signal);
        }
    }
    -1
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The command, with the environment of this program: the process's own (or the fixed one the
/// `Vm` was built with, and nothing of the host's) plus whatever
/// `os.set_env` changed, then the options' own variables on top. A fixed environment on Windows
/// still gets the few system variables from the host (see [`system_variables`]).
///
/// `raw` is text appended to the command line exactly as it is, after the arguments, with no
/// quoting; only `shell` uses it, and only on Windows (elsewhere it is always `None`).
fn command(
    cx: &mut Ctx,
    program: &str,
    args: &[String],
    raw: Option<&str>,
    opts: &Options,
    piped: bool,
) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args);
    #[cfg(windows)]
    if let Some(raw) = raw {
        use std::os::windows::process::CommandExt;
        cmd.raw_arg(raw);
    }
    #[cfg(not(windows))]
    let _ = raw;
    if let Some(cwd) = &opts.cwd {
        cmd.current_dir(cwd);
    }
    if let Some(state) = cx.state_mut::<State>() {
        // The same view of the environment as `os.env` and `os.vars`: a `Vm` built with a fixed
        // environment is hermetic, so its children must not inherit the host's variables.
        if let EnvSource::Fixed(vars) = &state.env {
            cmd.env_clear();
            #[cfg(windows)]
            cmd.envs(system_variables(vars, |name| std::env::var_os(name)));
            cmd.envs(vars);
        }
        cmd.envs(&state.env_overrides);
    }
    cmd.envs(&opts.env);
    #[cfg(unix)]
    if opts.group {
        // A session of its own (as Python's `start_new_session`): the program leads a process
        // group whose number is its own, which `kill` and a cancel then signal as a whole.
        // With no controlling terminal a program that opens `/dev/tty` fails there instead of
        // being stopped by SIGTTIN as a background group. The default keeps the program in our
        // group and session so that Ctrl-C at the terminal reaches it.
        use std::os::unix::process::CommandExt;
        // SAFETY: only `setsid`, which is async-signal-safe, runs between `fork` and `exec`.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    cmd.stdin(if opts.input.is_some() {
        Stdio::piped()
    } else {
        // Never the script's own standard input: a program that reads it would steal it.
        Stdio::null()
    });
    if piped {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    cmd
}

/// The variables Windows programs cannot start or find each other without, which a fixed
/// environment gets from the host anyway: `SystemRoot` (Winsock and many programs fail to
/// initialise without it), `windir`, `ComSpec`, and `PATH` and `PATHEXT` (Windows has no default
/// search path, so `cmd` would find not even `findstr`; on Unix the C library's default path
/// covers that). A variable the fixed environment sets itself wins (names compare without
/// regard to case on Windows). `host` reads the host's environment.
#[cfg(any(windows, test))]
fn system_variables(
    fixed: &BTreeMap<String, String>,
    host: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<(&'static str, std::ffi::OsString)> {
    ["SystemRoot", "windir", "ComSpec", "PATH", "PATHEXT"]
        .into_iter()
        .filter(|name| !fixed.keys().any(|k| k.eq_ignore_ascii_case(name)))
        .filter_map(|name| host(name).map(|value| (name, value)))
        .collect()
}

/// Looks at the folder the program is to run in before starting it, so the message is the
/// same on every system (Unix says the program is missing, Windows says "not a directory").
fn check_folder(program: &str, opts: &Options) -> Result<(), TypedError> {
    let Some(cwd) = &opts.cwd else {
        return Ok(());
    };
    let path = Path::new(cwd);
    if path.is_dir() {
        Ok(())
    } else if path.exists() {
        Err(Kind::InvalidDirectory
            .error(format!("cannot run `{program}`: `{cwd}` is not a folder")))
    } else {
        Err(Kind::InvalidDirectory.error(format!(
            "cannot run `{program}`: the folder `{cwd}` does not exist"
        )))
    }
}

fn start_error(program: &str, e: &std::io::Error) -> TypedError {
    kind_of(e).error(format!("cannot run `{program}`: {}", reason(e)))
}

/// Writes the input on its own thread (a program may write a lot before it reads) and closes
/// the pipe.
fn feed(stdin: Option<std::process::ChildStdin>, input: Option<String>) -> Option<JoinHandle<()>> {
    let (mut stdin, input) = (stdin?, input?);
    Some(std::thread::spawn(move || {
        // A program that stops reading early is not an error.
        let _ = stdin.write_all(input.as_bytes());
    }))
}

/// The process groups of the live `group` children (Unix): what a SIGINT or SIGTERM that ends
/// this program kills, since those children do not get the terminal's Ctrl-C.
#[cfg(unix)]
static GROUPS: Mutex<Vec<libc::pid_t>> = Mutex::new(Vec::new());

/// Kills every registered group. Called by the signal thread (see `signals`) just before the
/// process ends because of SIGINT or SIGTERM.
#[cfg(unix)]
pub(crate) fn kill_groups() {
    let groups = GROUPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for pgid in groups.iter() {
        // SAFETY: plain system call; a registered group's leader has not been collected, so
        // the number is not reused.
        unsafe {
            libc::kill(-*pgid, libc::SIGKILL);
        }
    }
}

/// A program we started, and what it takes to end it.
struct Proc {
    child: OsChild,
    /// Started in a session and process group of its own, so that ending it ends the group.
    group: bool,
    /// Its status was collected (so its process number may be reused and must not be signalled).
    /// With `group` the leader is kept uncollected while members may still hold its pipes, so
    /// that its number stays reserved for the group and a late kill cannot reach a stranger.
    reaped: bool,
}

impl Proc {
    fn new(child: OsChild, group: bool) -> Proc {
        #[cfg(unix)]
        if group {
            GROUPS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(child.id() as libc::pid_t);
            // Ctrl-C does not reach a group of its own: where this process hands its signals
            // to the program (`colibri run`), a handler ends the group with us. A host that
            // embeds the language keeps its signals and handles its children itself.
            if crate::signals::owned() {
                crate::signals::ensure_installed();
            }
        }
        Proc {
            child,
            group,
            reaped: false,
        }
    }

    /// Kills the program, and its whole group when it has one, and collects it. Safe to call
    /// again and after the program ended on its own. The group is signalled before the program
    /// is collected, while its number cannot belong to anyone else; after it was collected
    /// nothing of its group is touched.
    fn kill_tree(&mut self) -> std::io::Result<ExitStatus> {
        if !self.reaped {
            #[cfg(unix)]
            if self.group {
                // SAFETY: plain system call; the group number is the number of our own child,
                // which has not been collected, so it is not reused.
                unsafe {
                    libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL);
                }
            }
            #[cfg(not(unix))]
            let _ = self.group;
            // Fails when it has already ended, which is fine.
            let _ = self.child.kill();
        }
        self.unregister();
        let status = self.child.wait();
        self.reaped = true;
        status
    }

    /// Takes the group out of `GROUPS`, before the leader is collected, so that a signal can
    /// never be sent to a number that has just been released.
    fn unregister(&self) {
        #[cfg(unix)]
        if self.group {
            let id = self.child.id() as libc::pid_t;
            GROUPS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|g| *g != id);
        }
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        // With the list locked, so that a signal cannot send to the group between the leader
        // being collected and the group leaving the list.
        #[cfg(unix)]
        let mut groups = self.group.then(|| {
            GROUPS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        let status = self.child.try_wait()?;
        if status.is_some() {
            self.reaped = true;
            #[cfg(unix)]
            if let Some(groups) = groups.as_mut() {
                let id = self.child.id() as libc::pid_t;
                groups.retain(|g| *g != id);
            }
        }
        Ok(status)
    }

    fn wait(&mut self) -> std::io::Result<ExitStatus> {
        // Waits without collecting first (where the system can), so that the group stays
        // registered, and signalled, while this blocks.
        block_until_ended(self.child.id());
        self.unregister();
        let status = self.child.wait();
        self.reaped = true;
        status
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if !self.reaped {
            self.unregister();
        }
    }
}

/// Maximum combined stdout + stderr captured from one child process by default.
const MAX_OUTPUT: usize = 64 << 20;

fn can_reserve(cx: &mut Ctx, bytes: usize) -> bool {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        cx.reserve_memory(bytes);
    }))
    .is_ok()
}

fn reserve_headroom(cx: &mut Ctx, max_cap: usize) -> Option<usize> {
    if can_reserve(cx, max_cap) {
        return None;
    }
    let mut lo = 0usize;
    let mut hi = max_cap;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if can_reserve(cx, mid) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    Some(lo)
}

fn capture_cap(cx: &mut Ctx) -> usize {
    reserve_headroom(cx, MAX_OUTPUT.saturating_mul(2))
        .map_or(MAX_OUTPUT, |h| MAX_OUTPUT.min((h / 2).saturating_add(1)))
}

fn check_output(cx: &mut Ctx, program: &str, raw: &Raw) -> Result<(), TypedError> {
    cx.reserve_memory(raw.stdout.len().saturating_add(raw.stderr.len()).saturating_mul(2));
    if raw.overflowed {
        return Err(Kind::Other.error(format!(
            "`{program}` wrote more than {} MiB of output",
            MAX_OUTPUT >> 20
        )));
    }
    Ok(())
}

/// One of a program's output pipes, read by a thread of its own into a buffer.
struct Reader {
    buf: Arc<Mutex<Vec<u8>>>,
    ended: Arc<(Mutex<bool>, Condvar)>,
}

fn set_ended(ended: &(Mutex<bool>, Condvar)) {
    *ended
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
    ended.1.notify_all();
}

/// How long `Pipes::stop` waits for a reader that has no way to be woken (Windows): it gets
/// this long to hand over what is already in the pipe.
#[cfg(not(unix))]
const STOP_GRACE: Duration = Duration::from_millis(200);

/// At most this much is read from a pipe after `stop`, so a grandchild that writes without
/// end cannot keep `kill` from returning.
#[cfg(unix)]
const STOP_BUDGET: usize = 1 << 20;

fn append_capped(
    buf: &Mutex<Vec<u8>>,
    chunk: &[u8],
    cap: usize,
    total: &AtomicUsize,
    overflowed: &AtomicBool,
) -> bool {
    let mut take = 0usize;
    let _ = total.try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
        let room = cap.saturating_sub(cur);
        take = chunk.len().min(room);
        Some(cur + take)
    });
    if take > 0 {
        buf.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(&chunk[..take]);
    }
    if take < chunk.len() {
        overflowed.store(true, Ordering::Relaxed);
        return false;
    }
    true
}

/// The read loop of a pipe. On Unix it waits with `poll` for the pipe and for `wake`, a pipe
/// of ours whose write end is closed by `Pipes::stop` (or by dropping the `Pipes`): the reader
/// then takes what is in the pipe now and ends, closing its end, even when a grandchild still
/// holds the other. Writes by that grandchild after this fail with `EPIPE`.
#[cfg(unix)]
fn read_loop<R: Read + std::os::fd::AsRawFd>(
    mut pipe: R,
    wake: Option<Arc<std::io::PipeReader>>,
    buf: &Mutex<Vec<u8>>,
    cap: usize,
    total: &AtomicUsize,
    overflowed: &AtomicBool,
) {
    use std::os::fd::AsRawFd;
    let mut chunk = vec![0u8; 64 * 1024];
    let mut stopping = false;
    let mut budget = STOP_BUDGET;
    loop {
        let mut fds = [
            libc::pollfd {
                fd: pipe.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                // A negative number is ignored by `poll`.
                fd: wake.as_ref().map_or(-1, |w| w.as_raw_fd()),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let timeout = if stopping { 0 } else { -1 };
        // SAFETY: `fds` is a valid array of two `pollfd`s.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
        if r < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if fds[1].revents != 0 {
            stopping = true;
        }
        if fds[0].revents != 0 {
            // Data, or the end of the data (or an error): `read` does not block now.
            match pipe.read(&mut chunk) {
                Ok(0) => return,
                Ok(n) => {
                    if !append_capped(buf, &chunk[..n], cap, total, overflowed) {
                        return;
                    }
                    if stopping {
                        budget = budget.saturating_sub(n);
                        if budget == 0 {
                            return;
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        } else if stopping {
            return;
        }
    }
}

#[cfg(not(unix))]
fn read_loop<R: Read>(
    mut pipe: R,
    buf: &Mutex<Vec<u8>>,
    cap: usize,
    total: &AtomicUsize,
    overflowed: &AtomicBool,
) {
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                if !append_capped(buf, &chunk[..n], cap, total, overflowed) {
                    return;
                }
            }
        }
    }
}

/// The standard output and error of a program, read on two threads that fill buffers.
///
/// Normally the readers end when the pipes reach their end, which is when the last process
/// that holds the write end (the program and everything it started that kept it) is gone:
/// `finish` waits for that. `stop` is for a program that was killed: it takes what the readers
/// have, and on Unix first lets them take what is in the pipes at that moment and end, so
/// that a grandchild that keeps a pipe open neither delays the caller nor keeps a thread and
/// a descriptor of ours. Dropping `Pipes` ends the readers the same way, without waiting.
struct Pipes {
    out: Reader,
    err: Reader,
    overflowed: Arc<AtomicBool>,
    /// The write end of the readers' wake pipe: closing it wakes them.
    #[cfg(unix)]
    wake: Option<std::io::PipeWriter>,
}

impl Pipes {
    fn start(
        stdout: Option<std::process::ChildStdout>,
        stderr: Option<std::process::ChildStderr>,
        cap: usize,
    ) -> Pipes {
        let total = Arc::new(AtomicUsize::new(0));
        let overflowed = Arc::new(AtomicBool::new(false));
        #[cfg(unix)]
        let (wake_reader, wake) = match std::io::pipe() {
            Ok((r, w)) => (Some(Arc::new(r)), Some(w)),
            Err(_) => (None, None),
        };
        #[cfg(unix)]
        let (out, err) = (
            spawn_reader(
                stdout,
                wake_reader.clone(),
                cap,
                Arc::clone(&total),
                Arc::clone(&overflowed),
            ),
            spawn_reader(
                stderr,
                wake_reader,
                cap,
                total,
                Arc::clone(&overflowed),
            ),
        );
        #[cfg(not(unix))]
        let (out, err) = (
            spawn_reader(stdout, cap, Arc::clone(&total), Arc::clone(&overflowed)),
            spawn_reader(stderr, cap, total, Arc::clone(&overflowed)),
        );
        Pipes {
            out,
            err,
            overflowed,
            #[cfg(unix)]
            wake,
        }
    }

    /// Whether both pipes have reached their end (nobody holds them any more); never waits.
    fn all_ended(&self) -> bool {
        [&self.out, &self.err].iter().all(|r| {
            *r.ended
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        })
    }

    /// Waits until both pipes have ended, or `token` is cancelled (then gives `false`).
    fn wait_ended_unless(&self, token: &CancelToken) -> bool {
        for r in [&self.out, &self.err] {
            let mut ended = r
                .ended
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !*ended {
                if token.is_cancelled() {
                    return false;
                }
                ended = r
                    .ended
                    .1
                    .wait_timeout(ended, Duration::from_millis(10))
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .0;
            }
        }
        true
    }

    fn take(&self) -> (Vec<u8>, Vec<u8>, bool) {
        let take = |r: &Reader| {
            std::mem::take(
                &mut *r
                    .buf
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
        };
        (
            take(&self.out),
            take(&self.err),
            self.overflowed.load(Ordering::Relaxed),
        )
    }

    /// Waits until both pipes have ended and gives what they carried.
    fn finish(self) -> (Vec<u8>, Vec<u8>, bool) {
        for r in [&self.out, &self.err] {
            let mut ended = r
                .ended
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !*ended {
                ended = r
                    .ended
                    .1
                    .wait(ended)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
        self.take()
    }

    /// Gives what the pipes carried so far, for a program that is dead whose pipes may still
    /// be held by others, and lets the readers go.
    #[cfg_attr(not(unix), allow(unused_mut))]
    fn stop(mut self) -> (Vec<u8>, Vec<u8>, bool) {
        #[cfg(unix)]
        {
            self.wake = None;
            // The readers end at once, whether or not the pipes are held; the limit is only
            // for a reader that could not get a wake pipe.
            let limit = Duration::from_secs(5);
            for r in [&self.out, &self.err] {
                wait_ended(r, limit);
            }
        }
        #[cfg(not(unix))]
        for r in [&self.out, &self.err] {
            wait_ended(r, STOP_GRACE);
        }
        self.take()
    }
}

fn wait_ended(r: &Reader, limit: Duration) {
    let ended = r
        .ended
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _ = r
        .ended
        .1
        .wait_timeout_while(ended, limit, |ended| !*ended)
        .unwrap_or_else(std::sync::PoisonError::into_inner);
}

#[cfg(unix)]
fn spawn_reader<R: Read + std::os::fd::AsRawFd + Send + 'static>(
    pipe: Option<R>,
    wake: Option<Arc<std::io::PipeReader>>,
    cap: usize,
    total: Arc<AtomicUsize>,
    overflowed: Arc<AtomicBool>,
) -> Reader {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let ended = Arc::new((Mutex::new(false), Condvar::new()));
    match pipe {
        None => set_ended(&ended),
        Some(pipe) => {
            let (b, e) = (Arc::clone(&buf), Arc::clone(&ended));
            std::thread::spawn(move || {
                read_loop(pipe, wake, &b, cap, &total, &overflowed);
                set_ended(&e);
            });
        }
    }
    Reader { buf, ended }
}

#[cfg(not(unix))]
fn spawn_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
    cap: usize,
    total: Arc<AtomicUsize>,
    overflowed: Arc<AtomicBool>,
) -> Reader {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let ended = Arc::new((Mutex::new(false), Condvar::new()));
    match pipe {
        None => set_ended(&ended),
        Some(pipe) => {
            let (b, e) = (Arc::clone(&buf), Arc::clone(&ended));
            std::thread::spawn(move || {
                read_loop(pipe, &b, cap, &total, &overflowed);
                set_ended(&e);
            });
        }
    }
    Reader { buf, ended }
}

/// A program a background operation waits for. The operation and whoever cancels it (the
/// waiting coroutine, or the `Vm` ending) share it, so the canceller can kill the program
/// itself instead of leaving it to the worker, which may not look for a while (or ever, when
/// the process is about to exit).
type Shared = Arc<Mutex<Proc>>;

fn lock(child: &Shared) -> std::sync::MutexGuard<'_, Proc> {
    child
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Starts the program as a shared child that `token` kills, and reaps, when it is cancelled.
/// This is the same for `run`, `run_with`, `shell` and `status`: the kill reaches the program
/// we started and, with `group` (`Options.group`, Unix), its whole process group; without it
/// nothing the program started in turn (as in Python and Go). The default is not a process
/// group, because Ctrl-C from the terminal must still reach the children. So
/// `shell("sleep 30")` kills `/bin/sh`, and where `sh` forks (dash does) the `sleep` lives
/// on; a program that starts helpers has to stop them itself, or be started with `group`.
/// The threads that read the killed program's output end at once (see [`Pipes`]), even when
/// a survivor still holds the pipes.
///
/// The spawn and the registration of the kill hook are one step as far as `cancel` is
/// concerned ([`CancelToken::start`]): a `Vm` that ends (and so cancels) at any moment either
/// stops the program from starting or finds the hook, never leaves it running unnoticed.
fn spawn_shared(
    cmd: &mut Command,
    program: &str,
    group: bool,
    token: &CancelToken,
) -> Result<Shared, TypedError> {
    let started = token.start(|| {
        let child = cmd.spawn()?;
        let child = Arc::new(Mutex::new(Proc::new(child, group)));
        let victim = Arc::clone(&child);
        let hook: Box<dyn FnOnce() + Send> = Box::new(move || {
            let _ = lock(&victim).kill_tree();
        });
        Ok::<_, std::io::Error>((child, hook))
    });
    match started {
        Ok(Some(child)) => Ok(child),
        Ok(None) => Err(Kind::Cancelled.error(format!(
            "`{program}` was not started: its caller was cancelled"
        ))),
        Err(e) => Err(start_error(program, &e)),
    }
}

/// Blocks until the process has ended, without collecting its status (so a kill by the other
/// side stays safe: the process number is not reused while it is not collected). Where this
/// is not available the caller polls.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn block_until_ended(pid: u32) {
    // SAFETY: `info` is a plain out-parameter that is only written; `pid` is our child.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        loop {
            let r = libc::waitid(
                libc::P_PID,
                libc::id_t::from(pid),
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            );
            // Interrupted: again. Anything else (it was collected by the canceller already):
            // the caller finds out with `try_wait`.
            if r == 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                return;
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn block_until_ended(_pid: u32) {}

/// Waits for `child`, and for the end of its `pipes` if there are any; the program is collected
/// last, so that until its pipes are closed (a program it started may hold them) a cancel can
/// still signal its group. If `token` is cancelled the child has been killed (by its hook) and
/// this gives up.
fn wait_for(
    child: &Shared,
    program: &str,
    pipes: Option<&Pipes>,
    token: &CancelToken,
) -> Result<ExitStatus, TypedError> {
    let pid = lock(child).child.id();
    // Cancelled before the kill hook was registered: the hook ran at once and has collected
    // the child, so its pid may be reused and must not be waited for.
    if token.is_cancelled() {
        return Err(
            Kind::Cancelled.error(format!("`{program}` was stopped: its caller was cancelled"))
        );
    }
    block_until_ended(pid);
    if pipes.is_some_and(|p| !p.wait_ended_unless(token)) {
        return Err(
            Kind::Cancelled.error(format!("`{program}` was stopped: its caller was cancelled"))
        );
    }
    // Where `block_until_ended` does nothing, short naps at first so that a quick program
    // costs almost nothing, then longer ones.
    let mut nap = Duration::from_micros(100);
    loop {
        if token.is_cancelled() {
            return Err(
                Kind::Cancelled.error(format!("`{program}` was stopped: its caller was cancelled"))
            );
        }
        match lock(child).try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {}
            Err(e) => {
                return Err(
                    Kind::Other.error(format!("cannot wait for `{program}`: {}", reason(&e)))
                );
            }
        }
        std::thread::sleep(nap);
        nap = (nap * 2).min(Duration::from_millis(5));
    }
}

/// Starts the program and collects what it writes until it ends. Runs on a background thread.
fn run_to_end(
    mut cmd: Command,
    program: &str,
    opts: &Options,
    cap: usize,
    token: &CancelToken,
) -> Result<Raw, TypedError> {
    let child = spawn_shared(&mut cmd, program, opts.group, token)?;
    // The threads start after the spawn, outside the critical section of `start`.
    let (stdin, stdout, stderr) = {
        let mut guard = lock(&child);
        (
            guard.child.stdin.take(),
            guard.child.stdout.take(),
            guard.child.stderr.take(),
        )
    };
    let feeder = feed(stdin, opts.input.clone());
    // Dropped (and the readers with it) when the wait is cancelled.
    let pipes = Pipes::start(stdout, stderr, cap);
    let status = wait_for(&child, program, Some(&pipes), token)?;
    if let Some(feeder) = feeder {
        let _ = feeder.join();
    }
    let (stdout, stderr, overflowed) = pipes.finish();
    Ok(Raw {
        status: status_code(status),
        stdout,
        stderr,
        overflowed,
    })
}

/// Waits for the program and collects its output. The waiting happens on a background thread
/// (`Ctx::run_async_cancellable`): inside a coroutine only that coroutine waits, the others keep
/// running, and cancelling it (or ending the `Vm`) kills the program before it goes on.
fn run(
    cx: &mut Ctx,
    program: &str,
    args: &[String],
    raw: Option<&str>,
    opts: &Options,
) -> Result<Raw, TypedError> {
    check_folder(program, opts)?;
    let cap = capture_cap(cx);
    let cmd = command(cx, program, args, raw, opts, true);
    let (program_owned, opts) = (program.to_string(), opts.clone());
    let out = cx.run_async_cancellable(move |token| {
        run_to_end(cmd, &program_owned, &opts, cap, token)
    })?;
    check_output(cx, program, &out)?;
    Ok(out)
}

/// `run` without capturing: the program shares this one's standard output and error.
fn run_inheriting(cx: &mut Ctx, program: &str, args: &[String]) -> Result<i64, TypedError> {
    let opts = Options::default();
    let mut cmd = command(cx, program, args, None, &opts, false);
    let program = program.to_string();
    cx.run_async_cancellable(move |token| {
        let child = spawn_shared(&mut cmd, &program, false, token)?;
        wait_for(&child, &program, None, token).map(status_code)
    })
}

/// A running program, from `process.spawn`. Dropping one that has not finished kills it (its
/// process group too, with `Options.group`).
pub(crate) struct Child {
    program: String,
    proc: Proc,
    feeder: Option<JoinHandle<()>>,
    pipes: Option<Pipes>,
    done: Option<Raw>,
}

impl Child {
    /// The program ended on its own with `status`: waits for its pipes to end, which is when
    /// everything that held them is gone too.
    fn finish(&mut self, status: ExitStatus) -> Raw {
        if let Some(feeder) = self.feeder.take() {
            let _ = feeder.join();
        }
        let (stdout, stderr, overflowed) = self.pipes.take().map(Pipes::finish).unwrap_or_default();
        self.record(status, stdout, stderr, overflowed)
    }

    fn record(
        &mut self,
        status: ExitStatus,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        overflowed: bool,
    ) -> Raw {
        let output = Raw {
            status: status_code(status),
            stdout,
            stderr,
            overflowed,
        };
        self.done = Some(output.clone());
        output
    }

    fn try_wait(&mut self) -> Result<Option<Raw>, TypedError> {
        if let Some(done) = &self.done {
            return Ok(Some(done.clone()));
        }
        // Not over while something still holds its pipes (a program it started): the answer
        // is `none`, without waiting, and the program stays uncollected so that `kill` can
        // still end its group.
        if self.pipes.as_ref().is_some_and(|p| !p.all_ended()) {
            return Ok(None);
        }
        match self.proc.try_wait() {
            Ok(Some(status)) => Ok(Some(self.finish(status))),
            Ok(None) => Ok(None),
            Err(e) => Err(self.wait_error(&e)),
        }
    }

    fn wait(&mut self) -> Result<Raw, TypedError> {
        if let Some(done) = &self.done {
            return Ok(done.clone());
        }
        match self.proc.wait() {
            Ok(status) => Ok(self.finish(status)),
            Err(e) => Err(self.wait_error(&e)),
        }
    }

    fn wait_error(&self, e: &std::io::Error) -> TypedError {
        Kind::Other.error(format!("cannot wait for `{}`: {}", self.program, reason(e)))
    }

    /// Ends the program (and its group) and gives what it wrote so far, without waiting for
    /// anything that still holds its pipes.
    fn kill(&mut self) -> Result<Raw, TypedError> {
        if let Some(done) = &self.done {
            return Ok(done.clone());
        }
        match self.proc.kill_tree() {
            Ok(status) => {
                // The input thread may be stuck on a pipe a survivor holds open: let it go.
                self.feeder = None;
                let (stdout, stderr, overflowed) =
                    self.pipes.take().map(Pipes::stop).unwrap_or_default();
                Ok(self.record(status, stdout, stderr, overflowed))
            }
            Err(e) => Err(self.wait_error(&e)),
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if self.done.is_none() {
            let _ = self.proc.kill_tree();
        }
    }
}

impl HostType for Child {
    const NAME: &'static str = "Child";

    fn describe(d: &mut TypeBuilder<Self>) {
        // The operating system's process number.
        d.method("id", [], |this: &Child| i64::from(this.proc.child.id()));
        // `none` while it still runs; its output (the same every time) once it ended.
        d.method_mut(
            "try_wait",
            [],
            |cx: &mut Ctx, this: &mut Child| -> Result<Option<Output>, TypedError> {
                let Some(raw) = this.try_wait()? else {
                    return Ok(None);
                };
                check_output(cx, &this.program, &raw)?;
                Ok(Some(raw.text()))
            },
        );
        d.method_mut(
            "try_wait_bytes",
            [],
            |cx: &mut Ctx, this: &mut Child| -> Result<Option<BytesOutput>, TypedError> {
                let Some(raw) = this.try_wait()? else {
                    return Ok(None);
                };
                check_output(cx, &this.program, &raw)?;
                Ok(Some(raw.bytes()))
            },
        );
        // Blocks until it ends. Other coroutines do not run meanwhile (a host object stays
        // borrowed while it waits): poll `try_wait` with `wait(0.01)` between calls to let
        // them, or use `run`.
        d.method_mut(
            "join",
            [],
            |cx: &mut Ctx, this: &mut Child| -> Result<Output, TypedError> {
                let raw = this.wait()?;
                check_output(cx, &this.program, &raw)?;
                Ok(raw.text())
            },
        );
        d.method_mut(
            "join_bytes",
            [],
            |cx: &mut Ctx, this: &mut Child| -> Result<BytesOutput, TypedError> {
                let raw = this.wait()?;
                check_output(cx, &this.program, &raw)?;
                Ok(raw.bytes())
            },
        );
        // Ends it now (fine if it already ended) and gives its output so far.
        d.method_mut(
            "kill",
            [],
            |cx: &mut Ctx, this: &mut Child| -> Result<Output, TypedError> {
                let raw = this.kill()?;
                check_output(cx, &this.program, &raw)?;
                Ok(raw.text())
            },
        );
        d.method_mut(
            "kill_bytes",
            [],
            |cx: &mut Ctx, this: &mut Child| -> Result<BytesOutput, TypedError> {
                let raw = this.kill()?;
                check_output(cx, &this.program, &raw)?;
                Ok(raw.bytes())
            },
        );
    }
}

/// What `shell` starts: the program, its ordinary arguments and the raw tail of the command
/// line (see `command`).
type ShellCommand = (String, Vec<String>, Option<String>);

/// The raw argument that makes `cmd` run `line` as typed: `/D /S /C "line"`. With `/S`, `cmd`
/// removes exactly the first and the last quote of what follows `/C` and runs the rest
/// verbatim, so quotes inside the line mean what they mean at a prompt. (A pure function, so
/// that the other systems' tests can look at it.)
fn windows_shell_tail(line: &str) -> String {
    format!("/D /S /C \"{line}\"")
}

fn windows_shell_program(comspec: Option<&std::ffi::OsStr>) -> String {
    if let Some(path) = comspec.filter(|v| !v.is_empty()) {
        return path.to_string_lossy().into_owned();
    }
    let default = r"C:\Windows\System32\cmd.exe";
    if !cfg!(windows) || std::path::Path::new(default).exists() {
        default.to_string()
    } else {
        "cmd.exe".to_string()
    }
}

fn shell_command_with(
    line: &str,
    windows: bool,
    comspec: Option<&std::ffi::OsStr>,
) -> ShellCommand {
    if windows {
        (
            windows_shell_program(comspec),
            Vec::new(),
            Some(windows_shell_tail(line)),
        )
    } else {
        (
            "/bin/sh".to_string(),
            vec!["-c".to_string(), line.to_string()],
            None,
        )
    }
}

fn shell_command(line: &str, windows: bool) -> ShellCommand {
    let comspec = if windows {
        std::env::var_os("ComSpec")
    } else {
        None
    };
    shell_command_with(line, windows, comspec.as_deref())
}

pub(crate) fn register(vm: &mut Vm) -> Result<(), Error> {
    Kind::declare(vm)?;
    let mut m = vm.std_module("process");
    m.register_type::<Child>()?;
    // An empty `Options`: set the fields you need (`let mut o = process.options()`).
    needs(
        Cap::Os,
        m.register_fn_named("options", [], Options::default),
    )?;
    needs(
        Cap::Os,
        m.register_fn_named(
            "run",
            ["program", "args"],
            |cx: &mut Ctx, program: String, args: Vec<String>| {
                run(cx, &program, &args, None, &Options::default()).map(Raw::text)
            },
        ),
    )?;
    needs(
        Cap::Os,
        m.register_fn_named(
            "run_with",
            ["program", "args", "options"],
            |cx: &mut Ctx, program: String, args: Vec<String>, options: Options| {
                run(cx, &program, &args, None, &options).map(Raw::text)
            },
        ),
    )?;
    // The same with the bytes the program wrote, as `fs.read_bytes` is to `fs.read`.
    needs(
        Cap::Os,
        m.register_fn_named(
            "run_bytes",
            ["program", "args"],
            |cx: &mut Ctx, program: String, args: Vec<String>| {
                run(cx, &program, &args, None, &Options::default()).map(Raw::bytes)
            },
        ),
    )?;
    needs(
        Cap::Os,
        m.register_fn_named(
            "run_bytes_with",
            ["program", "args", "options"],
            |cx: &mut Ctx, program: String, args: Vec<String>, options: Options| {
                run(cx, &program, &args, None, &options).map(Raw::bytes)
            },
        ),
    )?;
    // The standard output of a program that succeeded; a failing one is an `err` with its
    // status and standard error.
    needs(
        Cap::Os,
        m.register_fn_named(
            "output",
            ["program", "args"],
            |cx: &mut Ctx, program: String, args: Vec<String>| {
                let out = run(cx, &program, &args, None, &Options::default())?.text();
                if out.status == 0 {
                    return Ok(out.stdout);
                }
                let detail = out.stderr.trim();
                Err(Kind::Failed.error(format!(
                    "`{program}` failed with status {}{}{detail}",
                    out.status,
                    if detail.is_empty() { "" } else { ": " }
                )))
            },
        ),
    )?;
    // The program shares this one's standard output and error, which the `Vm`'s own output
    // buffer never sees; use `run` to capture it.
    needs(
        Cap::Os,
        m.register_fn_named(
            "status",
            ["program", "args"],
            |cx: &mut Ctx, program: String, args: Vec<String>| run_inheriting(cx, &program, &args),
        ),
    )?;
    // `run` through the system shell (`sh -c`, `cmd /D /S /C "line"` on Windows): pipes, globs and quoting
    // are the shell's, and so are its portability problems.
    needs(
        Cap::Os,
        m.register_fn_named("shell", ["line"], |cx: &mut Ctx, line: String| {
            let (program, args, raw) = shell_command(&line, cfg!(windows));
            run(cx, &program, &args, raw.as_deref(), &Options::default()).map(Raw::text)
        }),
    )?;
    needs(
        Cap::Os,
        m.register_fn_named(
            "spawn",
            ["program", "args"],
            |cx: &mut Ctx, program: String, args: Vec<String>| {
                spawn(cx, program, &args, &Options::default())
            },
        ),
    )?;
    needs(
        Cap::Os,
        m.register_fn_named(
            "spawn_with",
            ["program", "args", "options"],
            |cx: &mut Ctx, program: String, args: Vec<String>, options: Options| {
                spawn(cx, program, &args, &options)
            },
        ),
    )?;
    Ok(())
}

fn spawn(
    cx: &mut Ctx,
    program: String,
    args: &[String],
    opts: &Options,
) -> Result<Child, TypedError> {
    check_folder(&program, opts)?;
    let cap = capture_cap(cx);
    let mut child = command(cx, &program, args, None, opts, true)
        .spawn()
        .map_err(|e| start_error(&program, &e))?;
    let feeder = feed(child.stdin.take(), opts.input.clone());
    let pipes = Pipes::start(child.stdout.take(), child.stderr.take(), cap);
    Ok(Child {
        program,
        proc: Proc::new(child, opts.group),
        feeder,
        pipes: Some(pipes),
        done: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fixed_environment_keeps_system_root_unless_it_sets_it() {
        let host = |name: &str| Some(std::ffi::OsString::from(format!("host-{name}")));
        let fixed = BTreeMap::from([("K".to_string(), "v".to_string())]);
        assert_eq!(
            system_variables(&fixed, host),
            [
                ("SystemRoot", "host-SystemRoot".into()),
                ("windir", "host-windir".into()),
                ("ComSpec", "host-ComSpec".into()),
                ("PATH", "host-PATH".into()),
                ("PATHEXT", "host-PATHEXT".into())
            ]
        );
        // Set by the fixed environment (in any case), so the host's is not passed on.
        let fixed = BTreeMap::from([
            ("SYSTEMROOT".to_string(), "mine".to_string()),
            ("Path".to_string(), "mine".to_string()),
        ]);
        assert_eq!(
            system_variables(&fixed, host),
            [
                ("windir", "host-windir".into()),
                ("ComSpec", "host-ComSpec".into()),
                ("PATHEXT", "host-PATHEXT".into())
            ]
        );
        // Not in the host's environment either: nothing to pass.
        assert!(system_variables(&BTreeMap::new(), |_| None).is_empty());
    }

    #[test]
    fn the_shell_line_is_unchanged_on_unix_and_one_raw_argument_on_windows() {
        assert_eq!(
            shell_command_with("echo \"a b\" & x", false, None),
            (
                "/bin/sh".to_string(),
                vec!["-c".to_string(), "echo \"a b\" & x".to_string()],
                None
            )
        );
        assert_eq!(
            shell_command_with("echo \"a b\" & x", true, None),
            (
                r"C:\Windows\System32\cmd.exe".to_string(),
                Vec::new(),
                Some("/D /S /C \"echo \"a b\" & x\"".to_string())
            )
        );
        assert_eq!(
            shell_command_with(
                "echo \"a b\" & x",
                true,
                Some(std::ffi::OsStr::new(r"D:\Win\System32\cmd.exe")),
            ),
            (
                r"D:\Win\System32\cmd.exe".to_string(),
                Vec::new(),
                Some("/D /S /C \"echo \"a b\" & x\"".to_string())
            )
        );
        assert_eq!(
            shell_command_with("echo \"a b\" & x", true, Some(std::ffi::OsStr::new(""))),
            (
                r"C:\Windows\System32\cmd.exe".to_string(),
                Vec::new(),
                Some("/D /S /C \"echo \"a b\" & x\"".to_string())
            )
        );
        assert_eq!(windows_shell_tail(""), "/D /S /C \"\"");
    }

    #[test]
    fn a_token_cancelled_before_the_wait_gives_up_without_waiting_for_the_pid() {
        let child = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep starts");
        let child: Shared = Arc::new(Mutex::new(Proc::new(child, false)));
        let token = CancelToken::cancelled();
        // The hook runs at once on a cancelled token: the child is killed and collected, so
        // its pid may be reused and must not be waited for.
        let victim = Arc::clone(&child);
        token.on_cancel(move || {
            let _ = lock(&victim).kill_tree();
        });
        let started = std::time::Instant::now();
        let result = wait_for(&child, "sleep", None, &token);
        assert!(result.is_err_and(|e| e.message().contains("was stopped")));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_token_cancelled_before_the_spawn_starts_no_program() {
        let marker = std::env::temp_dir().join(format!("colibri-never-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        // A program that would create the marker: `touch` on Unix, `cmd` on Windows.
        #[cfg(unix)]
        let (mut cmd, program) = {
            let mut cmd = Command::new("touch");
            cmd.arg(&marker);
            (cmd, "touch")
        };
        #[cfg(windows)]
        let (mut cmd, program) = {
            let mut cmd = Command::new("cmd");
            cmd.args(["/C", "type nul >"]).arg(&marker);
            (cmd, "cmd")
        };
        let token = CancelToken::cancelled();
        let result = spawn_shared(&mut cmd, program, false, &token);
        assert!(result.is_err_and(|e| e.message().contains("was not started")));
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !marker.exists(),
            "the program ran although it was cancelled"
        );
    }
}
