//! `process`: running other programs. Everything needs the `os` capability.
//!
//! `run` waits for the program and collects its output (on a background thread: inside a
//! coroutine only that coroutine waits, and cancelling it kills the program); `spawn` starts it
//! and gives back a `Child`: `join` and `wait` suspend only the calling coroutine until the
//! program ends (a thread that blocks until then wakes it), or a script can poll with `try_wait`.
//! A program that cannot be started is an `err`; one that runs and exits with a non-zero status
//! is an `Output` with that `status`.
//!
//! `spawn_with` with `Options.piped` keeps the program's three pipes open for a script to use
//! while it runs (a language server, an MCP server): `Child.stdin()` has `write`, `write_bytes`,
//! `write_line` and `close`; `Child.stdout()` and `Child.stderr()` are `Stream`s with
//! `read_line`, `read`, `read_exact`, `read_until`, `set_line_limit` and `close`. They are
//! coroutine-friendly on every system: a read suspends its coroutine until the data is there (the
//! threads that already read the pipes into buffers wake it, see `feed`), and a write suspends
//! until the thread that owns the input pipe has put the data in it. Once a `Stream` was taken,
//! that output is the handle's: the `Output` that `try_wait`, `join` and `kill` give has none of
//! it, and the program waits while 1 MiB of it is unread (`PIPE_BUFFER`), except while `join` or
//! `kill` waits. `join` closes the input before it waits, and the end of the program and `kill`
//! close it too; `kill` also ends the streams after what was written before.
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

// Unsafe by nature: process groups, signals, `waitid`, `pre_exec` and the console handler.
#![allow(unsafe_code)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child as OsChild, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use colibri_runtime::{
    Bytes, CancelToken, Cap, Ctx, Error, HostType, Incomplete, TypeBuilder, TypedError, Vm,
};

use crate::config::{EnvSource, State};
use crate::errors::error_kind;
use crate::feed::{self, Fail, Feed};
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
        /// Options that do not go together (`piped` with `input`).
        InvalidOptions,
        /// `stdin`, `stdout` or `stderr` of a `Child` that was not started with `piped`.
        NotPiped,
        /// A handle (`Stdin`, `Stream`) used after it was closed here, after the program was
        /// killed or collected (`stdin`), or after it was dropped.
        Closed,
        /// Writing to a program that no longer reads its input: it ended, or closed its
        /// standard input.
        BrokenPipe,
        /// `read_line` found no end of line in the first mebibyte (`set_line_limit` changes
        /// that), or `read_until` found no delimiter within its limit.
        LineTooLong,
        /// `read_line` got a line that is not UTF-8 text (the line is gone from the stream;
        /// read binary output with `read`).
        InvalidData,
        /// `read_exact` met the end of the stream before it had `n` bytes.
        UnexpectedEnd,
        /// A read of a `Stream` took longer than `set_timeout` allows (nothing was taken, and the
        /// stream is still usable).
        Timeout,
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
    cap: usize,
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
    pub piped: bool,
    pub terminal: bool,
}

value_struct!(Options {
    cwd: Option<String>,
    env: BTreeMap<String, String>,
    input: Option<String>,
    group: bool,
    piped: bool,
    terminal: bool,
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
/// `os.set_env` and `os.unset_env` changed, then the options' own variables on top. A fixed environment on Windows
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
        for (name, value) in &state.env_overrides {
            match value {
                Some(v) => cmd.env(name, v),
                None => cmd.env_remove(name),
            };
        }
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
    if opts.terminal {
        // The terminal is the program's: its own three streams, and the foreground. The caller
        // holds the terminal hold (`TerminalHold`) for as long as it runs.
        cmd.stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        terminal_hold::prepare_child(&mut cmd);
        return cmd;
    }
    cmd.stdin(if opts.input.is_some() || opts.piped {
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

/// `terminal` is the program's own use of the terminal, so it excludes what would take a stream
/// of the program or move it out of the foreground, and it is for the calls that wait for the
/// program (`run`, `run_with`, ...): the hold on the terminal lasts as long as they do.
fn check_terminal(program: &str, opts: &Options, waits: bool) -> Result<(), TypedError> {
    if !opts.terminal {
        return Ok(());
    }
    let clash = if opts.piped {
        Some("`piped`")
    } else if opts.input.is_some() {
        Some("`input`")
    } else if opts.group {
        Some("`group`")
    } else {
        None
    };
    if let Some(clash) = clash {
        return Err(Kind::InvalidOptions.error(format!(
            "cannot run `{program}`: `terminal` and {clash} do not go together (`terminal` gives the program this program's own standard streams and its place in the foreground)"
        )));
    }
    if !waits {
        return Err(Kind::InvalidOptions.error(format!(
            "cannot run `{program}`: `terminal` is for `run_with` and `run_bytes_with`, which wait for the program: the terminal is the program's only while this one waits"
        )));
    }
    Ok(())
}

fn start_error(program: &str, e: &std::io::Error) -> TypedError {
    kind_of(e).error(format!("cannot run `{program}`: {}", reason(e)))
}

/// Writes the input on its own thread (a program may write a lot before it reads) and closes
/// the pipe.
fn feed_input(
    stdin: Option<std::process::ChildStdin>,
    input: Option<String>,
) -> Option<JoinHandle<()>> {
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
        // Collected already (by `try_wait`): its number may belong to someone else now, so no
        // wait for it; the status was kept.
        if self.reaped {
            return self.child.wait();
        }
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

fn capture_cap(cx: &mut Ctx) -> usize {
    cx.memory_headroom()
        .map_or(MAX_OUTPUT, |h| MAX_OUTPUT.min((h / 2).saturating_add(1)))
}

fn check_output(cx: &mut Ctx, program: &str, raw: &Raw) -> Result<(), TypedError> {
    cx.reserve_memory(
        raw.stdout
            .len()
            .saturating_add(raw.stderr.len())
            .saturating_mul(2),
    );
    if raw.overflowed {
        if raw.cap == MAX_OUTPUT {
            return Err(Kind::Other.error(format!(
                "`{program}` wrote more than {} MiB of output",
                MAX_OUTPUT >> 20
            )));
        }
        cx.reserve_memory(usize::MAX);
        return Err(Kind::Other.error(format!(
            "`{program}` wrote more than {} bytes of output",
            raw.cap
        )));
    }
    Ok(())
}
/// How long `Pipes::stop` waits for a reader that has no way to be woken (Windows): it gets
/// this long to hand over what is already in the pipe.
#[cfg(not(unix))]
const STOP_GRACE: Duration = Duration::from_millis(200);

/// At most this much is read from a pipe after `stop`, so a grandchild that writes without
/// end cannot keep `kill` from returning.
#[cfg(unix)]
const STOP_BUDGET: usize = 1 << 20;

fn push_capped(
    feed: &Feed,
    chunk: &[u8],
    cap: Option<usize>,
    unowned_cap: Option<usize>,
    total: &AtomicUsize,
    overflowed: &AtomicBool,
) -> bool {
    let effective_cap = cap.or_else(|| if feed.is_owned() { None } else { unowned_cap });
    let Some(cap) = effective_cap else {
        feed.push(chunk);
        return true;
    };
    let mut take = 0usize;
    let _ = total.try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
        let room = cap.saturating_sub(cur);
        take = chunk.len().min(room);
        Some(cur + take)
    });
    if take > 0 {
        feed.push(&chunk[..take]);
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
    feed: &Feed,
    cap: Option<usize>,
    unowned_cap: Option<usize>,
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
                    if !push_capped(feed, &chunk[..n], cap, unowned_cap, total, overflowed) {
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
    feed: &Feed,
    cap: Option<usize>,
    unowned_cap: Option<usize>,
    total: &AtomicUsize,
    overflowed: &AtomicBool,
) {
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                if !push_capped(feed, &chunk[..n], cap, unowned_cap, total, overflowed) {
                    return;
                }
            }
        }
    }
}

/// How much of the output of a `piped` program a `Stream` handle leaves unread before the
/// program waits for it (as it would on a pipe nobody reads). `join`, `kill` and dropping the
/// `Child` lift it, since nothing can read meanwhile.
const PIPE_BUFFER: usize = 1 << 20;

/// The standard output and error of a program, read on two threads that fill [`Feed`]s.
///
/// Normally the readers end when the pipes reach their end, which is when the last process
/// that holds the write end (the program and everything it started that kept it) is gone:
/// `finish` waits for that. `stop` is for a program that was killed: it takes what the readers
/// have, and on Unix first lets them take what is in the pipes at that moment and end, so
/// that a grandchild that keeps a pipe open neither delays the caller nor keeps a thread and
/// a descriptor of ours. Dropping `Pipes` ends the readers the same way, without waiting.
///
/// The feeds are what the handles of a `piped` child (`Child.stdout()`) read from. A feed that
/// a handle was given for is the handle's: `take`, `finish` and `stop` give nothing of it, and
/// the handle reads it to its end.
struct Pipes {
    out: Arc<Feed>,
    err: Arc<Feed>,
    overflowed: Arc<AtomicBool>,
    cap: usize,
    /// The write end of the readers' wake pipe: closing it wakes them.
    #[cfg(unix)]
    wake: Option<std::io::PipeWriter>,
}

impl Pipes {
    fn start(
        stdout: Option<std::process::ChildStdout>,
        stderr: Option<std::process::ChildStderr>,
        cap: Option<usize>,
        mem_cap: Option<usize>,
    ) -> Pipes {
        let total = Arc::new(AtomicUsize::new(0));
        let overflowed = Arc::new(AtomicBool::new(false));
        let unowned_cap = mem_cap.map(|h| (h / 2).saturating_add(1));
        let reported_cap = cap.or(unowned_cap).unwrap_or(MAX_OUTPUT);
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
                unowned_cap,
                mem_cap,
                Arc::clone(&total),
                Arc::clone(&overflowed),
            ),
            spawn_reader(
                stderr,
                wake_reader,
                cap,
                unowned_cap,
                mem_cap,
                total,
                Arc::clone(&overflowed),
            ),
        );
        #[cfg(not(unix))]
        let (out, err) = (
            spawn_reader(
                stdout,
                cap,
                unowned_cap,
                mem_cap,
                Arc::clone(&total),
                Arc::clone(&overflowed),
            ),
            spawn_reader(
                stderr,
                cap,
                unowned_cap,
                mem_cap,
                total,
                Arc::clone(&overflowed),
            ),
        );
        Pipes {
            out,
            err,
            overflowed,
            cap: reported_cap,
            #[cfg(unix)]
            wake,
        }
    }

    /// Whether both pipes have reached their end (nobody holds them any more); never waits.
    fn all_ended(&self) -> bool {
        self.out.is_ended() && self.err.is_ended()
    }

    /// Waits until both pipes have ended, or `token` is cancelled (then gives `false`).
    fn wait_ended_unless(&self, token: &CancelToken) -> bool {
        self.out.wait_ended_unless(token) && self.err.wait_ended_unless(token)
    }

    fn take(&self) -> (Vec<u8>, Vec<u8>, bool, usize) {
        (
            self.out.take_all(),
            self.err.take_all(),
            self.overflowed.load(Ordering::Relaxed),
            self.cap,
        )
    }

    /// Waits until both pipes have ended and gives what they carried.
    fn finish(self) -> (Vec<u8>, Vec<u8>, bool, usize) {
        self.out.wait_ended();
        self.err.wait_ended();
        self.take()
    }

    /// Gives what the pipes carried so far, for a program that is dead whose pipes may still
    /// be held by others, and lets the readers go. Whatever a handle was waiting for is
    /// answered with the end of the stream.
    #[cfg_attr(not(unix), allow(unused_mut))]
    fn stop(mut self) -> (Vec<u8>, Vec<u8>, bool, usize) {
        #[cfg(unix)]
        {
            self.wake = None;
            // The readers end at once, whether or not the pipes are held; the limit is only
            // for a reader that could not get a wake pipe.
            let limit = Duration::from_secs(5);
            for feed in [&self.out, &self.err] {
                feed.wait_ended_for(limit);
            }
        }
        #[cfg(not(unix))]
        for feed in [&self.out, &self.err] {
            feed.wait_ended_for(STOP_GRACE);
        }
        let taken = self.take();
        // A reader that could not be woken (Windows, a survivor holding the pipe) never marks
        // the end: do it, so that nobody waits for it.
        self.out.end_for_good();
        self.err.end_for_good();
        taken
    }
}

#[cfg(unix)]
fn spawn_reader<R: Read + std::os::fd::AsRawFd + Send + 'static>(
    pipe: Option<R>,
    wake: Option<Arc<std::io::PipeReader>>,
    cap: Option<usize>,
    unowned_cap: Option<usize>,
    mem_cap: Option<usize>,
    total: Arc<AtomicUsize>,
    overflowed: Arc<AtomicBool>,
) -> Arc<Feed> {
    let feed = Feed::new_with_mem_cap(None, mem_cap);
    match pipe {
        None => feed.end(None),
        Some(pipe) => {
            let f = Arc::clone(&feed);
            std::thread::spawn(move || {
                read_loop(pipe, wake, &f, cap, unowned_cap, &total, &overflowed);
                f.end(None);
            });
        }
    }
    feed
}

#[cfg(not(unix))]
fn spawn_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
    cap: Option<usize>,
    unowned_cap: Option<usize>,
    mem_cap: Option<usize>,
    total: Arc<AtomicUsize>,
    overflowed: Arc<AtomicBool>,
) -> Arc<Feed> {
    let feed = Feed::new_with_mem_cap(None, mem_cap);
    match pipe {
        None => feed.end(None),
        Some(pipe) => {
            let f = Arc::clone(&feed);
            std::thread::spawn(move || {
                read_loop(pipe, &f, cap, unowned_cap, &total, &overflowed);
                f.end(None);
            });
        }
    }
    feed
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
    let feeder = feed_input(stdin, opts.input.clone());
    // Dropped (and the readers with it) when the wait is cancelled.
    let pipes = Pipes::start(stdout, stderr, Some(cap), None);
    let status = wait_for(&child, program, Some(&pipes), token)?;
    if let Some(feeder) = feeder {
        let _ = feeder.join();
    }
    let (stdout, stderr, overflowed, cap) = pipes.finish();
    Ok(Raw {
        status: status_code(status),
        stdout,
        stderr,
        overflowed,
        cap,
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
    check_terminal(program, opts, true)?;
    // Held until the program has ended (also when this is cancelled and unwinds): nothing here
    // reads the keys that are meant for it, and Ctrl-C does not end this program too.
    let _hold = opts.terminal.then(|| {
        cx.flush_stdout();
        terminal_hold::TerminalHold::new()
    });
    let cap = capture_cap(cx);
    let cmd = command(cx, program, args, raw, opts, true);
    let (program_owned, opts) = (program.to_string(), opts.clone());
    let out =
        cx.run_async_cancellable(move |token| run_to_end(cmd, &program_owned, &opts, cap, token))?;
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
///
/// Every method takes the handle shared and locks `state` only for as long as it looks or
/// changes something, never while a coroutine waits: `join` and `wait` suspend their caller
/// (the thread that watches the program end wakes it, see [`Child::watch`]), and meanwhile
/// another coroutine may `kill` the program, read its pipes or `join` as well.
pub(crate) struct Child {
    program: String,
    /// The operating system's process number.
    pid: u32,
    state: Arc<Mutex<ChildState>>,
    /// Ended by the watcher thread when the program has ended (not collected: see
    /// [`block_until_ended`]).
    exit: Arc<Feed>,
    /// The watcher thread was started.
    watching: AtomicBool,
    /// The two pipes' feeds, which end when nothing holds the pipes any more.
    pipe_feeds: [Arc<Feed>; 2],
}

/// What a [`Child`] changes.
struct ChildState {
    program: String,
    proc: Proc,
    feeder: Option<JoinHandle<()>>,
    pipes: Option<Pipes>,
    done: Option<Raw>,
    /// The handles of a program started with `Options.piped`.
    piped: Option<Piped>,
    mem_cap: Option<usize>,
}

/// The live ends of a `piped` program: what `stdin()`, `stdout()` and `stderr()` hand out.
struct Piped {
    stdin: Arc<StdinPipe>,
    out: Arc<Feed>,
    err: Arc<Feed>,
}

impl Piped {
    /// Lets the readers of the output go past `PIPE_BUFFER`.
    fn uncap(&self) {
        self.out.uncap();
        self.err.uncap();
    }
}

/// What a write to the standard input of a program is told by the thread that owns the pipe.
enum WriteFail {
    /// The program does not read any more.
    Broken(String),
    Other(String),
}

enum Job {
    /// Writes all of the data and tells the caller how it went.
    Write(Vec<u8>, Box<dyn FnOnce(Result<(), WriteFail>) + Send>),
    /// Closes the pipe (after every write that was called before).
    Close,
}

/// The standard input of a `piped` program. A thread owns the pipe and does the blocking
/// writes, in the order they were called; a coroutine that writes suspends until its data is
/// in the pipe, which is when the program has read enough of what came before (a pipe takes
/// some tens of kibibytes before a write waits for the reader).
struct StdinPipe {
    program: String,
    /// `None` once closed, with the reason (`close()`, the program ended, it was killed).
    jobs: Mutex<Result<std::sync::mpsc::Sender<Job>, &'static str>>,
}

impl StdinPipe {
    fn start(program: &str, stdin: std::process::ChildStdin) -> Arc<StdinPipe> {
        let (tx, rx) = std::sync::mpsc::channel::<Job>();
        let started = std::thread::Builder::new()
            .name("colibri-child-stdin".into())
            .spawn(move || {
                let mut stdin = stdin;
                let mut broken: Option<String> = None;
                for job in rx {
                    match job {
                        Job::Close => break,
                        Job::Write(data, done) => {
                            if let Some(why) = &broken {
                                done(Err(WriteFail::Broken(why.clone())));
                                continue;
                            }
                            match stdin.write_all(&data).and_then(|()| stdin.flush()) {
                                Ok(()) => done(Ok(())),
                                Err(e) => {
                                    let why = reason(&e);
                                    let fail = if e.kind() == std::io::ErrorKind::BrokenPipe {
                                        broken = Some(why.clone());
                                        WriteFail::Broken(why)
                                    } else {
                                        WriteFail::Other(why)
                                    };
                                    done(Err(fail));
                                }
                            }
                        }
                    }
                }
            });
        let jobs = match started {
            Ok(_) => Ok(tx),
            Err(_) => Err("no thread could be started for it"),
        };
        Arc::new(StdinPipe {
            program: program.to_string(),
            jobs: Mutex::new(jobs),
        })
    }

    fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, Result<std::sync::mpsc::Sender<Job>, &'static str>> {
        self.jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Ends the input after the writes already called; the first reason stays. Never waits.
    fn close(&self, why: &'static str) {
        let mut jobs = self.lock();
        if let Ok(tx) = &*jobs {
            let _ = tx.send(Job::Close);
            *jobs = Err(why);
        }
    }

    fn closed_error(&self, why: &str, action: &str) -> TypedError {
        Kind::Closed.error(format!(
            "cannot {action} the standard input of `{}`: it was closed ({why})",
            self.program
        ))
    }

    fn write(&self, cx: &mut Ctx, data: Vec<u8>) -> Result<(), TypedError> {
        let tx = match &*self.lock() {
            Ok(tx) => tx.clone(),
            Err(why) => return Err(self.closed_error(why, "write to")),
        };
        if data.is_empty() {
            return Ok(());
        }
        let outcome = cx.try_await_completion::<Result<(), WriteFail>>(move |completer| {
            tx.send(Job::Write(data, Box::new(move |r| completer.complete(r))))
                .map_err(|_| "the writer of the input ended".to_string())
        });
        let broken = |why: &str| {
            Kind::BrokenPipe.error(format!(
                "cannot write to the standard input of `{}`: the program does not read it any more ({why})",
                self.program
            ))
        };
        match outcome {
            Ok(Ok(())) => Ok(()),
            Ok(Err(WriteFail::Broken(why))) => Err(broken(&why)),
            Ok(Err(WriteFail::Other(why))) => Err(Kind::Other.error(format!(
                "cannot write to the standard input of `{}`: {why}",
                self.program
            ))),
            Err(Incomplete::NotStarted(why)) => Err(broken(&why)),
            Err(Incomplete::Dropped(why)) => Err(Kind::Other.error(format!(
                "cannot write to the standard input of `{}`: {why}",
                self.program
            ))),
        }
    }
}

/// The standard input of a program started with `Options.piped`: `Child.stdin()`.
pub(crate) struct Stdin {
    pipe: Arc<StdinPipe>,
}

/// The standard output or error of a program started with `Options.piped`:
/// `Child.stdout()` and `Child.stderr()`.
pub(crate) struct Stream {
    program: String,
    which: &'static str,
    feed: Arc<Feed>,
}

impl Stream {
    /// The error a failed read of this stream is.
    fn error(&self, action: &str, fail: Fail) -> TypedError {
        let what = format!("{} of `{}`", self.which, self.program);
        match fail {
            Fail::Closed => Kind::Closed.error(format!(
                "cannot {action} the {what}: it was closed (do not use a stream after `close()`)"
            )),
            Fail::TooLong(limit) => Kind::LineTooLong.error(format!(
                "cannot {action} the {what}: no end within {limit} bytes (see `set_line_limit`)"
            )),
            Fail::NotText => Kind::InvalidData.error(format!(
                "cannot {action} the {what}: the line is not UTF-8 text (read binary output with `read`)"
            )),
            Fail::Short { want, have } => Kind::UnexpectedEnd.error(format!(
                "cannot {action} the {what}: wanted {want} bytes, the stream ended after {have} (they stay readable with `read`)"
            )),
            Fail::Broken(cut) => {
                Kind::Other.error(format!("cannot {action} the {what}: {}", cut.why))
            }
            Fail::Wait(why) => Kind::Other.error(format!("cannot {action} the {what}: {why}")),
            Fail::TimedOut(limit) => Kind::Timeout.error(format!(
                "cannot {action} the {what}: did not finish within {} seconds (see `set_timeout`; the stream is still usable)",
                limit.as_secs_f64()
            )),
        }
    }
}

impl ChildState {
    /// The program ended on its own with `status`: waits for its pipes to end, which is when
    /// everything that held them is gone too.
    fn finish(&mut self, status: ExitStatus) -> Raw {
        if let Some(feeder) = self.feeder.take() {
            let _ = feeder.join();
        }
        let (stdout, stderr, overflowed, cap) =
            self.pipes.take().map(Pipes::finish).unwrap_or_default();
        self.record(status, stdout, stderr, overflowed, cap)
    }

    fn record(
        &mut self,
        status: ExitStatus,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        overflowed: bool,
        cap: usize,
    ) -> Raw {
        let output = Raw {
            status: status_code(status),
            stdout,
            stderr,
            overflowed,
            cap,
        };
        self.done = Some(output.clone());
        // The program is over: nothing reads its input any more.
        if let Some(piped) = &self.piped {
            piped.stdin.close("the program ended");
        }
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

    /// What `join` does before it waits: a program that waits for the end of its input would
    /// never end, so (as in Python's `communicate`) the input is closed first, after the
    /// writes already called; and no coroutine reads the output while the caller waits, so the
    /// program must not wait for one.
    fn prepare_join(&mut self) {
        if let Some(piped) = &self.piped {
            piped
                .stdin
                .close("the program is being waited for with `join`");
            piped.uncap();
        }
    }

    /// Collects the program, waiting (on this thread) for it to end if it has not. `join` calls
    /// it once the program and its pipes have ended, so that it returns at once.
    fn wait(&mut self) -> Result<Raw, TypedError> {
        if let Some(done) = &self.done {
            return Ok(done.clone());
        }
        self.prepare_join();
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
        if let Some(piped) = &self.piped {
            piped.stdin.close("the program was killed");
            piped.uncap();
        }
        match self.proc.kill_tree() {
            Ok(status) => {
                // The input thread may be stuck on a pipe a survivor holds open: let it go.
                self.feeder = None;
                let (stdout, stderr, overflowed, cap) =
                    self.pipes.take().map(Pipes::stop).unwrap_or_default();
                Ok(self.record(status, stdout, stderr, overflowed, cap))
            }
            Err(e) => Err(self.wait_error(&e)),
        }
    }
}

impl Drop for ChildState {
    fn drop(&mut self) {
        if self.done.is_none() {
            if let Some(piped) = &self.piped {
                piped.stdin.close("the Child was dropped");
                piped.uncap();
            }
            let _ = self.proc.kill_tree();
        }
    }
}

impl ChildState {
    fn handles(&self, what: &str) -> Result<&Piped, TypedError> {
        self.piped.as_ref().ok_or_else(|| {
            Kind::NotPiped.error(format!(
                "cannot get the {what} of `{}`: it was not started with `Options.piped` (set `piped` on the options of `spawn_with`)",
                self.program
            ))
        })
    }

    /// A handle for `which`: from now on what is unread is the handle's (not the `Output`'s),
    /// and the program waits while `PIPE_BUFFER` bytes of it are unread, unless the program is
    /// over or being joined or killed.
    fn stream(&self, which: &'static str) -> Result<Stream, TypedError> {
        let piped = self.handles(which)?;
        let feed = Arc::clone(if which == "stdout" {
            &piped.out
        } else {
            &piped.err
        });
        let cap = if self.done.is_some() {
            None
        } else {
            Some(
                self.mem_cap
                    .map_or(PIPE_BUFFER, |h| PIPE_BUFFER.min(h.max(1))),
            )
        };
        feed.own(cap);
        Ok(Stream {
            program: self.program.clone(),
            which,
            feed,
        })
    }
}

impl Child {
    fn lock(&self) -> std::sync::MutexGuard<'_, ChildState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Starts the thread that blocks until the program has ended and then ends `exit`, which
    /// wakes whoever waits for it. It starts at the first wait, once; `false` if there is no
    /// thread to be had (the wait then blocks this one). The thread does not collect the
    /// program, so a `kill` at that moment still signals its own number and group.
    fn watch(&self) -> bool {
        if self.watching.swap(true, Ordering::SeqCst) {
            return true;
        }
        let target = {
            let st = self.lock();
            if st.done.is_some() || st.proc.reaped {
                // Nothing to wait for: it was collected already.
                self.exit.end(None);
                return true;
            }
            watch_target(&st.proc)
        };
        let exit = Arc::clone(&self.exit);
        let state = Arc::downgrade(&self.state);
        let spawned = std::thread::Builder::new()
            .name("colibri-child-wait".into())
            .spawn(move || {
                wait_for_exit(target, &state);
                exit.end(None);
            });
        if spawned.is_err() {
            self.watching.store(false, Ordering::SeqCst);
        }
        spawned.is_ok()
    }

    /// Suspends the calling coroutine until `feed` has ended. A cancel of the coroutine ends the
    /// wait and unwinds the call, leaving the program as it is.
    fn await_end(&self, cx: &mut Ctx, feed: &Arc<Feed>) -> Result<(), TypedError> {
        feed::await_end(cx, feed)
            .map_err(|why| Kind::Other.error(format!("cannot wait for `{}`: {why}", self.program)))
    }

    /// `join`: waits for the program and for its pipes to end, and gives what it wrote. Only the
    /// calling coroutine waits.
    fn join(&self, cx: &mut Ctx) -> Result<Raw, TypedError> {
        {
            let mut st = self.lock();
            if let Some(done) = &st.done {
                return Ok(done.clone());
            }
            st.prepare_join();
        }
        if self.watch() {
            self.await_end(cx, &self.exit)?;
            for feed in &self.pipe_feeds {
                self.await_end(cx, feed)?;
            }
        }
        self.lock().wait()
    }

    /// `wait`: waits for the program to end and gives its status, taking nothing else: the
    /// pipes stay readable and `join` and `try_wait` still give the output.
    fn exit_status(&self, cx: &mut Ctx) -> Result<i64, TypedError> {
        if let Some(done) = &self.lock().done {
            return Ok(done.status);
        }
        if self.watch() {
            self.await_end(cx, &self.exit)?;
        }
        let mut st = self.lock();
        if let Some(done) = &st.done {
            return Ok(done.status);
        }
        // Something still holds its pipes (a program it started): it stays uncollected, as for
        // `try_wait`, so that `kill` can still end its group; its status is read without it.
        if st.pipes.as_ref().is_some_and(|p| !p.all_ended())
            && let Some(code) = peek_status(st.proc.child.id())
        {
            return Ok(code);
        }
        let status = match st.proc.try_wait() {
            Ok(Some(status)) => Ok(status),
            // Not over (the watcher is gone, or its number was another program's): wait here.
            Ok(None) => st.proc.wait(),
            Err(e) => Err(e),
        };
        match status {
            Ok(status) => Ok(status_code(status)),
            Err(e) => Err(st.wait_error(&e)),
        }
    }
}

/// The status of a program that has ended and not been collected, left uncollected.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn peek_status(pid: u32) -> Option<i64> {
    // SAFETY: `info` is a plain out-parameter that is only written; `pid` is our child, which
    // has not been collected (so the number is still ours). It is zeroed first on purpose: with
    // `WNOHANG` and nothing to report `waitid` returns 0 and may leave it as it was, and a zero
    // `si_code` is the `_ => None` below.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let r = libc::waitid(
            libc::P_PID,
            libc::id_t::from(pid),
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        );
        if r != 0 {
            return None;
        }
        #[cfg(target_os = "linux")]
        let code = info.si_status();
        #[cfg(target_os = "macos")]
        let code = info.si_status;
        match info.si_code {
            libc::CLD_EXITED => Some(i64::from(code)),
            libc::CLD_KILLED | libc::CLD_DUMPED => Some(-i64::from(code)),
            _ => None,
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn peek_status(_pid: u32) -> Option<i64> {
    None
}

/// What the thread that watches a program needs to know when it has ended.
#[cfg(any(target_os = "linux", target_os = "macos"))]
type WatchTarget = u32;

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn watch_target(proc: &Proc) -> WatchTarget {
    proc.child.id()
}

/// Blocks until the program has ended, without collecting it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn wait_for_exit(pid: WatchTarget, _state: &std::sync::Weak<Mutex<ChildState>>) {
    block_until_ended(pid);
}

/// A handle of its own to the process, so that waiting for it does not depend on the `Child`
/// being alive (the handle closes when the thread is done).
#[cfg(windows)]
type WatchTarget = Option<std::os::windows::io::OwnedHandle>;

#[cfg(windows)]
fn watch_target(proc: &Proc) -> WatchTarget {
    use std::os::windows::io::AsHandle;
    proc.child.as_handle().try_clone_to_owned().ok()
}

#[cfg(windows)]
fn wait_for_exit(target: WatchTarget, state: &std::sync::Weak<Mutex<ChildState>>) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};
    if let Some(handle) = target {
        // SAFETY: the handle is a process handle that this thread owns until it returns.
        unsafe {
            WaitForSingleObject(handle.as_raw_handle(), INFINITE);
        }
    } else {
        poll_for_exit(state);
    }
}

/// Where no call blocks until a program ends without collecting it: looks every few
/// milliseconds, on the watcher thread (never on the interpreter's).
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
type WatchTarget = ();

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn watch_target(_proc: &Proc) -> WatchTarget {}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn wait_for_exit(_target: WatchTarget, state: &std::sync::Weak<Mutex<ChildState>>) {
    poll_for_exit(state);
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn poll_for_exit(state: &std::sync::Weak<Mutex<ChildState>>) {
    let mut nap = Duration::from_micros(200);
    loop {
        let Some(state) = state.upgrade() else {
            return;
        };
        let over = !matches!(
            state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .proc
                .try_wait(),
            Ok(None)
        );
        drop(state);
        if over {
            return;
        }
        std::thread::sleep(nap);
        nap = (nap * 2).min(Duration::from_millis(10));
    }
}

impl HostType for Child {
    const NAME: &'static str = "Child";

    fn describe(d: &mut TypeBuilder<Self>) {
        // The operating system's process number.
        d.method("id", [], |this: &Child| i64::from(this.pid));
        // `none` while it still runs; its output (the same every time) once it ended.
        d.method(
            "try_wait",
            [],
            |cx: &mut Ctx, this: &Child| -> Result<Option<Output>, TypedError> {
                let Some(raw) = this.lock().try_wait()? else {
                    return Ok(None);
                };
                check_output(cx, &this.program, &raw)?;
                Ok(Some(raw.text()))
            },
        );
        d.method(
            "try_wait_bytes",
            [],
            |cx: &mut Ctx, this: &Child| -> Result<Option<BytesOutput>, TypedError> {
                let Some(raw) = this.lock().try_wait()? else {
                    return Ok(None);
                };
                check_output(cx, &this.program, &raw)?;
                Ok(Some(raw.bytes()))
            },
        );
        // Waits until it ends, and then until its pipes end, and gives its output. Only the
        // calling coroutine waits; a cancel of it ends the wait and leaves the program running.
        d.method(
            "join",
            [],
            |cx: &mut Ctx, this: &Child| -> Result<Output, TypedError> {
                let raw = this.join(cx)?;
                check_output(cx, &this.program, &raw)?;
                Ok(raw.text())
            },
        );
        d.method(
            "join_bytes",
            [],
            |cx: &mut Ctx, this: &Child| -> Result<BytesOutput, TypedError> {
                let raw = this.join(cx)?;
                check_output(cx, &this.program, &raw)?;
                Ok(raw.bytes())
            },
        );
        // Waits until it ends and gives its exit status, and nothing else.
        d.method(
            "wait",
            [],
            |cx: &mut Ctx, this: &Child| -> Result<i64, TypedError> { this.exit_status(cx) },
        );
        // The ends of the pipes of a program started with `Options.piped`.
        d.method("stdin", [], |this: &Child| -> Result<Stdin, TypedError> {
            let st = this.lock();
            let piped = st.handles("stdin")?;
            Ok(Stdin {
                pipe: Arc::clone(&piped.stdin),
            })
        });
        d.method("stdout", [], |this: &Child| this.lock().stream("stdout"));
        d.method("stderr", [], |this: &Child| this.lock().stream("stderr"));
        // Ends it now (fine if it already ended) and gives its output so far.
        d.method(
            "kill",
            [],
            |cx: &mut Ctx, this: &Child| -> Result<Output, TypedError> {
                let raw = this.lock().kill()?;
                check_output(cx, &this.program, &raw)?;
                Ok(raw.text())
            },
        );
        d.method(
            "kill_bytes",
            [],
            |cx: &mut Ctx, this: &Child| -> Result<BytesOutput, TypedError> {
                let raw = this.lock().kill()?;
                check_output(cx, &this.program, &raw)?;
                Ok(raw.bytes())
            },
        );
    }
}

impl HostType for Stdin {
    const NAME: &'static str = "Stdin";

    fn describe(d: &mut TypeBuilder<Self>) {
        d.show(|s| format!("<Stdin of {}>", s.pipe.program));
        // Writes all of `text` and returns when the program has taken it (it waits for the
        // program to read when the pipe is full; other coroutines run meanwhile).
        d.method(
            "write",
            ["text"],
            |cx: &mut Ctx, this: &Stdin, text: String| this.pipe.write(cx, text.into_bytes()),
        );
        d.method(
            "write_bytes",
            ["data"],
            |cx: &mut Ctx, this: &Stdin, data: Bytes| this.pipe.write(cx, data.0),
        );
        // `text` and a `\n`, in one write, so that lines of two coroutines do not mix.
        d.method(
            "write_line",
            ["text"],
            |cx: &mut Ctx, this: &Stdin, text: String| {
                let mut line = text.into_bytes();
                line.push(b'\n');
                this.pipe.write(cx, line)
            },
        );
        // The program reads the end of its input after the writes called before. Never waits;
        // closing twice is fine.
        d.method("close", [], |this: &Stdin| {
            this.pipe.close("`close()` was called")
        });
    }
}

impl HostType for Stream {
    const NAME: &'static str = "Stream";

    fn describe(d: &mut TypeBuilder<Self>) {
        d.show(|s| format!("<Stream {} of {}>", s.which, s.program));
        // The next line without its `\n` or `\r\n`, or `none` at the end of the stream.
        d.method("read_line", [], |cx: &mut Ctx, this: &Stream| {
            let res = feed::read_line(cx, &this.feed, &|f| this.error("read from", f));
            if let Ok(Some(ref line)) = res {
                cx.reserve_memory(line.len());
            }
            res
        });
        // Up to `n` bytes: waits until at least one is there, and gives empty bytes at the end
        // of the stream.
        d.method(
            "read",
            ["n"],
            |cx: &mut Ctx, this: &Stream, n: i64| -> Result<Bytes, TypedError> {
                let n = count(this, n)?;
                let bytes = feed::read_some(cx, &this.feed, n, &|f| this.error("read from", f))?
                    .unwrap_or_default();
                cx.reserve_memory(bytes.len());
                Ok(Bytes(bytes))
            },
        );
        // Exactly `n` bytes, or `UnexpectedEnd` when the stream ends first.
        d.method("read_exact", ["n"], |cx: &mut Ctx, this: &Stream, n: i64| {
            let n = count(this, n)?;
            if n > feed::MAX_EXACT {
                return Err(Kind::Other.error(format!(
                    "cannot read from the {} of `{}`: {n} bytes at once is too many (read in pieces of at most {})",
                    this.which, this.program, feed::MAX_EXACT
                )));
            }
            let bytes = feed::read_exact(cx, &this.feed, n, &|f| this.error("read from", f))?;
            cx.reserve_memory(bytes.len());
            Ok(Bytes(bytes))
        });
        // The bytes before the next `delim`, which is taken off the stream with them; `none`
        // at the end of the stream with nothing pending.
        d.method(
            "read_until",
            ["delim", "max"],
            |cx: &mut Ctx, this: &Stream, delim: Bytes, max: i64| {
                if delim.0.is_empty() || delim.0.len() > feed::MAX_DELIM {
                    return Err(Kind::Other.error(format!(
                        "cannot read from the {} of `{}`: the delimiter has {} bytes (use 1 to {})",
                        this.which,
                        this.program,
                        delim.0.len(),
                        feed::MAX_DELIM
                    )));
                }
                let max = match usize::try_from(max) {
                    Ok(m) if m <= feed::MAX_EXACT => m,
                    _ => {
                        return Err(Kind::Other.error(format!(
                            "cannot read from the {} of `{}`: {max} is not a limit for the bytes before the delimiter (use 0 to {})",
                            this.which, this.program, feed::MAX_EXACT
                        )));
                    }
                };
                let res = feed::read_until(cx, &this.feed, &delim.0, max, &|f| {
                    this.error("read from", f)
                })?;
                if let Some(ref bytes) = res {
                    cx.reserve_memory(bytes.len());
                }
                Ok(res.map(Bytes))
            },
        );
        // The most bytes `read_line` takes before its end of line.
        d.method(
            "set_line_limit",
            ["bytes"],
            |cx: &mut Ctx, this: &Stream, bytes: i64| match usize::try_from(bytes) {
                Ok(n) if (1..=feed::MAX_EXACT).contains(&n) => {
                    this.feed
                        .line_limit
                        .store(n, std::sync::atomic::Ordering::SeqCst);
                }
                _ => cx.raise(format!(
                    "process.Stream.set_line_limit: {bytes} is not a line limit (use 1 to {} bytes)",
                    feed::MAX_EXACT
                )),
            },
        );
        // Seconds each later read may take altogether, counted from the call; `0` for no limit.
        // A read that runs out ends with `Timeout` and takes nothing; the stream stays usable.
        d.method(
            "set_timeout",
            ["seconds"],
            |cx: &mut Ctx, this: &Stream, seconds: f64| {
                if let Err(why) = this.feed.set_timeout(seconds) {
                    cx.raise(format!("process.Stream.set_timeout: {why}"));
                }
            },
        );
        // Gives up reading: what is unread is dropped, and what the program writes from now on
        // is read and thrown away, so it is never held up. Reads that wait end with `Closed`.
        // Never waits; closing twice is fine.
        d.method("close", [], |this: &Stream| this.feed.close());
    }
}

fn count(this: &Stream, n: i64) -> Result<usize, TypedError> {
    usize::try_from(n).map_err(|_| {
        Kind::Other.error(format!(
            "cannot read from the {} of `{}`: {n} is not a number of bytes",
            this.which, this.program
        ))
    })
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

fn is_windows_absolute(s: &str) -> bool {
    if cfg!(windows) {
        Path::new(s).is_absolute()
    } else {
        let b = s.as_bytes();
        (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/'))
            || s.starts_with(r"\\")
            || s.starts_with("//")
    }
}

fn windows_shell_program(comspec: Option<&std::ffi::OsStr>) -> String {
    if let Some(path) = comspec
        .filter(|v| !v.is_empty())
        .map(|v| v.to_string_lossy())
        .filter(|s| is_windows_absolute(s))
    {
        return path.into_owned();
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

fn lookup_comspec_from_state(state: &State) -> Option<std::ffi::OsString> {
    let mut found_override = false;
    let mut override_val: Option<&str> = None;
    for (k, v) in &state.env_overrides {
        if k.eq_ignore_ascii_case("ComSpec") {
            found_override = true;
            if let Some(s) = v.as_deref() {
                override_val = Some(s);
            }
        }
    }
    if found_override {
        return override_val.map(std::ffi::OsString::from);
    }
    match &state.env {
        EnvSource::Process => std::env::var_os("ComSpec"),
        EnvSource::Fixed(vars) => vars
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("ComSpec"))
            .map(|(_, v)| std::ffi::OsString::from(v)),
    }
}

fn shell_command(cx: &mut Ctx, line: &str, windows: bool) -> ShellCommand {
    let comspec = if windows {
        cx.state_mut::<State>()
            .and_then(|s| lookup_comspec_from_state(s))
    } else {
        None
    };
    shell_command_with(line, windows, comspec.as_deref())
}

pub(crate) fn register(vm: &mut Vm) -> Result<(), Error> {
    Kind::declare(vm)?;
    let mut m = vm.std_module("process");
    m.register_type::<Child>()?;
    m.register_type::<Stdin>()?;
    m.register_type::<Stream>()?;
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
            let (program, args, raw) = shell_command(cx, &line, cfg!(windows));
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
    check_terminal(&program, opts, false)?;
    if opts.piped && opts.input.is_some() {
        return Err(Kind::InvalidOptions.error(format!(
            "cannot run `{program}`: `piped` and `input` both want its standard input (write the input with `Child.stdin()` instead)"
        )));
    }
    let mem_cap = cx.memory_headroom();
    let cap = if opts.piped {
        None
    } else {
        Some(capture_cap(cx))
    };
    let mut child = command(cx, &program, args, None, opts, true)
        .spawn()
        .map_err(|e| start_error(&program, &e))?;
    let stdin = child.stdin.take();
    let (feeder, stdin) = if opts.piped {
        (None, stdin)
    } else {
        (feed_input(stdin, opts.input.clone()), None)
    };
    let pipes = Pipes::start(child.stdout.take(), child.stderr.take(), cap, mem_cap);
    let piped = stdin.map(|stdin| Piped {
        stdin: StdinPipe::start(&program, stdin),
        out: Arc::clone(&pipes.out),
        err: Arc::clone(&pipes.err),
    });
    let pid = child.id();
    let pipe_feeds = [Arc::clone(&pipes.out), Arc::clone(&pipes.err)];
    Ok(Child {
        program: program.clone(),
        pid,
        state: Arc::new(Mutex::new(ChildState {
            program,
            proc: Proc::new(child, opts.group),
            feeder,
            pipes: Some(pipes),
            done: None,
            piped,
            mem_cap,
        })),
        exit: Feed::new_with_mem_cap(None, None),
        watching: AtomicBool::new(false),
        pipe_feeds,
    })
}

/// What it takes to give the terminal to a program for as long as this program waits for it:
/// this program does not read standard input, and does not end on the Ctrl-C that is meant for
/// the program (as `system()` of the C library does).
mod terminal_hold {
    use std::process::Command;

    use crate::io::{InputPause, pause_input};

    pub(super) struct TerminalHold {
        _input: InputPause,
        _interrupts: sys::Interrupts,
    }

    impl TerminalHold {
        pub(super) fn new() -> TerminalHold {
            // Where this process hands its signals to the program (`colibri run`), the handler
            // of `os.interrupted()` is in place before the first hold, so that it is what the
            // hold saves and puts back. Installed while a hold is up (another thread's), it would
            // see the hold's `SIG_IGN`, take it for a signal ignored from the start and install
            // nothing, and the program's channel would never get a signal.
            if crate::signals::owned() {
                crate::signals::ensure_installed();
            }
            // The input is paused before the program starts, and the interrupts are ignored
            // before it, so that no Ctrl-C comes between the start and the hold.
            TerminalHold {
                _interrupts: sys::Interrupts::ignore(),
                _input: pause_input(),
            }
        }
    }

    /// What the child must do for the terminal to be its own: not ignore what this program
    /// ignores meanwhile.
    pub(super) fn prepare_child(cmd: &mut Command) {
        sys::prepare_child(cmd);
    }

    #[cfg(unix)]
    mod sys {
        use std::process::Command;
        use std::sync::{Mutex, PoisonError};

        /// How many holds there are, and the actions that the first one replaced.
        struct Ignored {
            holds: usize,
            saved: Option<[libc::sigaction; 2]>,
        }

        static IGNORED: Mutex<Ignored> = Mutex::new(Ignored {
            holds: 0,
            saved: None,
        });

        const SIGNALS: [libc::c_int; 2] = [libc::SIGINT, libc::SIGQUIT];

        pub(super) struct Interrupts(());

        impl Interrupts {
            /// SIGINT and SIGQUIT are ignored until the last hold is let go of.
            pub(super) fn ignore() -> Interrupts {
                let mut g = IGNORED.lock().unwrap_or_else(PoisonError::into_inner);
                if g.holds == 0 {
                    // SAFETY: a zeroed `sigaction` is valid to fill; `SIG_IGN` is a valid action;
                    // the old actions are written into locals.
                    unsafe {
                        let mut ignore: libc::sigaction = std::mem::zeroed();
                        ignore.sa_sigaction = libc::SIG_IGN;
                        libc::sigemptyset(&raw mut ignore.sa_mask);
                        let mut old: [libc::sigaction; 2] = std::mem::zeroed();
                        for (signal, old) in SIGNALS.into_iter().zip(old.iter_mut()) {
                            libc::sigaction(signal, &ignore, old);
                        }
                        g.saved = Some(old);
                    }
                }
                g.holds += 1;
                Interrupts(())
            }
        }

        impl Drop for Interrupts {
            fn drop(&mut self) {
                let mut g = IGNORED.lock().unwrap_or_else(PoisonError::into_inner);
                g.holds = g.holds.saturating_sub(1);
                if g.holds == 0
                    && let Some(old) = g.saved.take()
                {
                    // SAFETY: puts back the actions `sigaction` gave.
                    unsafe {
                        for (signal, old) in SIGNALS.into_iter().zip(old.iter()) {
                            libc::sigaction(signal, old, std::ptr::null_mut());
                        }
                    }
                }
            }
        }

        /// A signal that is ignored stays ignored over `exec`: the program gets the default
        /// action back, so that Ctrl-C ends it.
        pub(super) fn prepare_child(cmd: &mut Command) {
            use std::os::unix::process::CommandExt;
            // SAFETY: only `sigaction` and `sigemptyset` run between `fork` and `exec`, and both
            // are async-signal-safe.
            unsafe {
                cmd.pre_exec(|| {
                    let mut default: libc::sigaction = std::mem::zeroed();
                    default.sa_sigaction = libc::SIG_DFL;
                    libc::sigemptyset(&raw mut default.sa_mask);
                    for signal in SIGNALS {
                        libc::sigaction(signal, &default, std::ptr::null_mut());
                    }
                    Ok(())
                });
            }
        }
    }

    #[cfg(windows)]
    mod sys {
        use std::process::Command;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use windows_sys::Win32::System::Console::{
            CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler,
        };

        static HOLDS: AtomicUsize = AtomicUsize::new(0);

        /// Handled before the handlers that were there (the last to be added is called first):
        /// the console sends Ctrl-C to the program too, and this one does not end.
        unsafe extern "system" fn swallow(event: u32) -> i32 {
            i32::from(event == CTRL_C_EVENT || event == CTRL_BREAK_EVENT)
        }

        pub(super) struct Interrupts(());

        impl Interrupts {
            pub(super) fn ignore() -> Interrupts {
                if HOLDS.fetch_add(1, Ordering::SeqCst) == 0 {
                    // SAFETY: adds a routine that only reads its argument.
                    unsafe {
                        SetConsoleCtrlHandler(Some(swallow), 1);
                    }
                }
                Interrupts(())
            }
        }

        impl Drop for Interrupts {
            fn drop(&mut self) {
                if HOLDS.fetch_sub(1, Ordering::SeqCst) == 1 {
                    // SAFETY: removes the routine that `ignore` added.
                    unsafe {
                        SetConsoleCtrlHandler(Some(swallow), 0);
                    }
                }
            }
        }

        /// A routine that handles Ctrl-C is not inherited: nothing to undo.
        pub(super) fn prepare_child(_cmd: &mut Command) {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program that asks for its signals (`os.interrupted()`) while another thread holds the
    /// terminal for a program still gets them after the hold: the hold puts back the handler,
    /// which is installed before it (it took the hold's `SIG_IGN` for a signal ignored from the
    /// start, installed nothing, and the hold put back the default action). The signal state is
    /// the process's, so the test runs in a process of its own; no signal is sent.
    #[cfg(unix)]
    #[test]
    fn a_hold_does_not_hide_the_signal_handler_from_a_program_that_asks_meanwhile() {
        const CHILD: &str = "COLIBRI_TEST_HOLD_CHILD";
        const NAME: &str = "process::tests::a_hold_does_not_hide_the_signal_handler_from_a_program_that_asks_meanwhile";
        if std::env::var_os(CHILD).is_none() {
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .stdin(Stdio::null())
                .output()
                .expect("the test binary runs");
            let text = String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{text}");
            assert!(text.contains("1 passed"), "the test did not run: {text}");
            return;
        }
        fn sigint_action() -> libc::sighandler_t {
            // SAFETY: only reads the action into a zeroed `sigaction`.
            unsafe {
                let mut now: libc::sigaction = std::mem::zeroed();
                assert_eq!(libc::sigaction(libc::SIGINT, std::ptr::null(), &mut now), 0);
                now.sa_sigaction
            }
        }
        // As a program started from a shell: a test run as a background job starts with SIGINT
        // ignored, which is the case `signals` leaves alone on purpose.
        // SAFETY: the default action, in this process of its own, before any handler.
        unsafe { libc::signal(libc::SIGINT, libc::SIG_DFL) };
        crate::signals::claim_process_signals();
        let hold = terminal_hold::TerminalHold::new();
        assert_eq!(sigint_action(), libc::SIG_IGN, "the hold ignores Ctrl-C");
        let channel = crate::signals::subscribe().expect("the signals are handled");
        drop(hold);
        let after = sigint_action();
        assert!(
            after != libc::SIG_DFL && after != libc::SIG_IGN,
            "after the hold, SIGINT has no handler: the program's channel would never get one"
        );
        drop(channel);
    }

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
        // Relative ComSpec is ignored and falls back safely.
        assert_eq!(
            shell_command_with("echo hi", true, Some(std::ffi::OsStr::new(r"sub\cmd.exe")),),
            (
                r"C:\Windows\System32\cmd.exe".to_string(),
                Vec::new(),
                Some("/D /S /C \"echo hi\"".to_string())
            )
        );
        assert_eq!(windows_shell_tail(""), "/D /S /C \"\"");
    }

    #[test]
    fn comspec_is_read_from_vm_state_not_host() {
        let mut state = State::new(crate::StdConfig {
            env: EnvSource::Fixed(BTreeMap::from([(
                "COMSPEC".to_string(),
                r"D:\VM\cmd.exe".to_string(),
            )])),
            ..Default::default()
        });
        assert_eq!(
            lookup_comspec_from_state(&state),
            Some(std::ffi::OsString::from(r"D:\VM\cmd.exe"))
        );
        state.env_overrides.insert("ComSpec".to_string(), None);
        assert_eq!(lookup_comspec_from_state(&state), None);
        state.env_overrides.insert(
            "comspec".to_string(),
            Some(r"E:\Override\cmd.exe".to_string()),
        );
        assert_eq!(
            lookup_comspec_from_state(&state),
            Some(std::ffi::OsString::from(r"E:\Override\cmd.exe"))
        );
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
