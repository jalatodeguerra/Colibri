//! `term` in a pseudo-terminal: raw mode, keys as events, the size and a resize, and the mode
//! given back at the end of the program, after a panic and after a signal.
//!
//! A pseudo-terminal (`openpty`) is a Unix facility: the console of Windows has no equivalent a
//! test can drive, so this file is Unix only, and `term_pipes.rs` covers what a program sees
//! without a terminal on every system. The program under test is `colibri run` with the slave
//! side as its standard streams and its controlling terminal, so the kernel sends it SIGWINCH
//! when the test changes the window size, as a terminal emulator does.
//!
//! Each test waits for what the program prints, in order, and for nothing else: nothing here
//! depends on how long anything takes. (`EVENT` only bounds how long a failing test waits.)
#![cfg(unix)]

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

/// The longest a test waits for something that has to happen; only a failure waits this long.
const EVENT: Duration = Duration::from_secs(60);

/// A program and the terminal it runs in.
struct Pty {
    master: File,
    /// Kept open here, to look at the terminal's mode: the program has its own copies.
    /// Kept open so the terminal stays open while the program is starting.
    slave: File,
    child: Child,
    output: Receiver<Vec<u8>>,
    seen: String,
    /// The mode of the terminal before the program started.
    original: libc::termios,
    /// Under the shell of the job control tests: what it reports (one line each) and where
    /// commands for it go.
    status: Option<Receiver<String>>,
    control: Option<File>,
}

fn script(name: &str, source: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("colibri-term-pty-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.colibri");
    std::fs::write(&path, source).unwrap();
    path
}

fn pipe() -> (File, File) {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `pipe` fills in the two descriptors, which nothing else owns.
    unsafe {
        assert_eq!(libc::pipe(fds.as_mut_ptr()), 0);
        (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1]))
    }
}

fn window(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

impl Drop for Pty {
    /// A test that fails must not leave its program behind.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Pty {
    /// Starts `source` in a terminal of 80 columns and 24 rows.
    fn start(name: &str, source: &str) -> Pty {
        Pty::launch(name, source, false)
    }

    /// Starts `source` as a job of the shell of the job control tests (see `shell_main`): in a
    /// process group of its own, in the foreground, with a parent in the session that looks
    /// after it, as a job of a real shell is. A process group that has no such parent is
    /// orphaned, and the system drops the stop signals that are sent to it.
    fn start_under_shell(name: &str, source: &str) -> Pty {
        Pty::launch(name, source, true)
    }

    fn launch(name: &str, source: &str, under_shell: bool) -> Pty {
        let path = script(name, source);
        let (mut master, mut slave) = (0, 0);
        let mut size = window(80, 24);
        // SAFETY: `openpty` fills in the two descriptors; the others are null (no name, and the
        // terminal's default mode, which is what a new terminal starts with) or a live local.
        // (The mode and size are `*const` on Linux and `*mut` on macOS: `*mut` fits both.)
        let made = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut size,
            )
        };
        assert_eq!(made, 0, "openpty: {}", std::io::Error::last_os_error());
        // SAFETY: descriptors that `openpty` just made, owned by nothing else.
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        // The mode a new terminal has, taken before the program can change it.
        // SAFETY: `termios` is plain data that `tcgetattr` fills in.
        let original = unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(slave.as_raw_fd(), &mut t), 0);
            t
        };
        let dup = |file: &File| -> OwnedFd { file.try_clone().unwrap().into() };
        let mut command;
        let (mut status, mut control) = (None, None);
        if under_shell {
            command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", SHELL_TEST, "--nocapture", "--test-threads=1"])
                .env(SHELL, &path);
            // Descriptor 3 is where the shell reports, 4 where it is told what to do.
            let (report_read, report_write) = pipe();
            let (told_read, told_write) = pipe();
            // SAFETY: only `dup2` runs between `fork` and `exec`, on descriptors that are open.
            unsafe {
                let (w, r) = (report_write.as_raw_fd(), told_read.as_raw_fd());
                command.pre_exec(move || {
                    libc::dup2(w, 3);
                    libc::dup2(r, 4);
                    Ok(())
                });
            }
            let (tx, rx) = channel();
            let mut reading = std::io::BufReader::new(report_read);
            std::thread::spawn(move || {
                let mut line = String::new();
                while std::io::BufRead::read_line(&mut reading, &mut line).is_ok_and(|n| n > 0) {
                    if tx.send(line.trim_end().to_string()).is_err() {
                        break;
                    }
                    line.clear();
                }
            });
            status = Some(rx);
            control = Some(told_write);
            // The shell has its ends; these are closed here with the command.
            std::mem::forget(report_write);
            std::mem::forget(told_read);
        } else {
            command = Command::new(env!("CARGO_BIN_EXE_colibri"));
            command.args(["run", path.to_str().unwrap()]);
        }
        command
            .stdin(dup(&slave))
            .stdout(dup(&slave))
            .stderr(dup(&slave));
        // SAFETY: only calls `setsid` and `ioctl`, which are fine after a fork. The program
        // becomes the leader of a session whose controlling terminal is the slave, as a shell's
        // child does.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                Ok(())
            });
        }
        let child = command.spawn().expect("the colibri binary runs");
        let (tx, output) = channel();
        let mut reading = master.try_clone().unwrap();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reading.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Pty {
            master,
            slave,
            child,
            output,
            seen: String::new(),
            original,
            status,
            control,
        }
    }

    /// Waits for the shell to report a line that starts with `prefix`; gives the line.
    fn status_until(&mut self, prefix: &str) -> String {
        let status = self.status.as_ref().expect("a shell");
        let limit = Instant::now() + EVENT;
        loop {
            match status.recv_timeout(limit.saturating_duration_since(Instant::now())) {
                Ok(line) if line.starts_with(prefix) => return line,
                Ok(_) => {}
                Err(_) => {
                    let _ = self.child.kill();
                    panic!("waiting for the shell to report {prefix:?}");
                }
            }
        }
    }

    /// What the shell has reported that has not been looked at.
    fn status_pending(&self) -> Vec<String> {
        self.status.as_ref().expect("a shell").try_iter().collect()
    }

    /// Tells the shell what to do with its job.
    fn tell_shell(&mut self, command: &str) {
        let control = self.control.as_mut().expect("a shell");
        control
            .write_all(format!("{command}\n").as_bytes())
            .unwrap();
        control.flush().unwrap();
    }

    /// Reads what the program wrote until `text` is in it (lines end with `\r\n` on a terminal;
    /// they are `\n` here), and gives everything so far.
    fn until(&mut self, text: &str) -> String {
        // One limit for the whole wait: a program that keeps writing (a heartbeat) must not
        // keep a test waiting for what never comes.
        let limit = Instant::now() + EVENT;
        while !self.seen.contains(text) {
            match self
                .output
                .recv_timeout(limit.saturating_duration_since(Instant::now()))
            {
                Ok(piece) => self
                    .seen
                    .push_str(&String::from_utf8_lossy(&piece).replace("\r\n", "\n")),
                Err(_) => {
                    let _ = self.child.kill();
                    panic!("waiting for {text:?} in the output, got {:?}", self.seen);
                }
            }
        }
        self.seen.clone()
    }

    /// Reads what the program wrote until `text` is in it `n` times.
    fn until_count(&mut self, text: &str, n: usize) -> String {
        let limit = Instant::now() + EVENT;
        while self.seen.matches(text).count() < n {
            match self
                .output
                .recv_timeout(limit.saturating_duration_since(Instant::now()))
            {
                Ok(piece) => self
                    .seen
                    .push_str(&String::from_utf8_lossy(&piece).replace("\r\n", "\n")),
                Err(_) => {
                    let _ = self.child.kill();
                    panic!(
                        "waiting for {n} of {text:?} in the output, got {:?}",
                        self.seen
                    );
                }
            }
        }
        self.seen.clone()
    }

    /// What came after the last `until`: a test of what must not appear looks here, after it
    /// has waited for a later marker.
    fn send(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).unwrap();
        self.master.flush().unwrap();
    }

    fn resize(&self, cols: u16, rows: u16) {
        let size = window(cols, rows);
        // SAFETY: sets the window size of the terminal the master descriptor is the end of.
        let done = unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &size) };
        assert_eq!(done, 0, "TIOCSWINSZ: {}", std::io::Error::last_os_error());
    }

    /// How many bytes wait in the terminal's input queue, typed and not read by the program.
    fn queued(&self) -> usize {
        let mut n: libc::c_int = 0;
        // SAFETY: `FIONREAD` writes one int.
        let done = unsafe { libc::ioctl(self.slave.as_raw_fd(), libc::FIONREAD as _, &mut n) };
        assert_eq!(done, 0, "FIONREAD: {}", std::io::Error::last_os_error());
        usize::try_from(n).unwrap()
    }

    /// Waits until `n` bytes wait in the terminal's input queue: what was sent has arrived (a
    /// write to the master reaches the slave a moment later).
    fn queued_until(&self, n: usize) {
        let limit = Instant::now() + EVENT;
        while self.queued() != n {
            assert!(
                Instant::now() < limit,
                "{} bytes queued, not {n}",
                self.queued()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The terminal's mode now. It is read through the master: on macOS the slave descriptors
    /// are revoked once the program, the leader of the terminal's session, has ended.
    fn mode(&self) -> libc::termios {
        // SAFETY: `termios` is plain data that `tcgetattr` fills in.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            let done = libc::tcgetattr(self.master.as_raw_fd(), &mut t);
            assert_eq!(done, 0, "tcgetattr: {}", std::io::Error::last_os_error());
            t
        }
    }

    /// Waits for the program to end; one that does not is killed and fails the test.
    fn wait(&mut self) -> ExitStatus {
        let (tx, rx) = channel();
        let id = self.child.id() as libc::pid_t;
        let watchdog = std::thread::spawn(move || {
            if rx.recv_timeout(EVENT).is_err() {
                // SAFETY: ends a process that does not end by itself.
                unsafe { libc::kill(id, libc::SIGKILL) };
            }
        });
        let status = self.child.wait().unwrap();
        let _ = tx.send(());
        let _ = watchdog.join();
        status
    }

    fn signal(&self, signal: libc::c_int) {
        // SAFETY: sends a signal to the program.
        unsafe { libc::kill(self.child.id() as libc::pid_t, signal) };
    }
}

/// The flags of a mode that raw mode changes, as one comparable value.
#[derive(Debug, PartialEq)]
struct Flags {
    canonical: bool,
    echo: bool,
    signals: bool,
    extended: bool,
    crnl: bool,
    flow: bool,
    output: bool,
    min: u8,
}

fn flags(t: &libc::termios) -> Flags {
    Flags {
        canonical: t.c_lflag & libc::ICANON != 0,
        echo: t.c_lflag & libc::ECHO != 0,
        signals: t.c_lflag & libc::ISIG != 0,
        extended: t.c_lflag & libc::IEXTEN != 0,
        crnl: t.c_iflag & libc::ICRNL != 0,
        flow: t.c_iflag & libc::IXON != 0,
        output: t.c_oflag & libc::OPOST != 0,
        min: t.c_cc[libc::VMIN],
    }
}

/// What differs between two modes, as text; empty when they are the same in every flag and
/// control character.
// `tcflag_t` is `u32` on Linux and `u64` on macOS, so the casts below are needed on one of them.
#[allow(clippy::unnecessary_cast)]
fn mode_diff(a: &libc::termios, b: &libc::termios) -> String {
    let mut diff = String::new();
    for (name, x, y) in [
        ("iflag", a.c_iflag as u64, b.c_iflag as u64),
        ("oflag", a.c_oflag as u64, b.c_oflag as u64),
        ("cflag", a.c_cflag as u64, b.c_cflag as u64),
        // `PENDIN` is the kernel's own note that typed input is to be reprinted (macOS sets it
        // when canonical mode comes back), not part of the mode a program sets.
        (
            "lflag",
            (a.c_lflag & !libc::PENDIN) as u64,
            (b.c_lflag & !libc::PENDIN) as u64,
        ),
    ] {
        if x != y {
            diff.push_str(&format!("{name}: {x:#x} against {y:#x}; "));
        }
    }
    if a.c_cc != b.c_cc {
        diff.push_str(&format!("cc: {:?} against {:?}", a.c_cc, b.c_cc));
    }
    diff
}

const COOKED: Flags = Flags {
    canonical: true,
    echo: true,
    signals: true,
    extended: true,
    crnl: true,
    flow: true,
    output: true,
    min: 1,
};

const RAW: Flags = Flags {
    canonical: false,
    echo: false,
    signals: false,
    extended: false,
    crnl: false,
    flow: false,
    output: true,
    min: 1,
};

/// Shows an event on one line; the programs below share it.
const SHOW: &str = r#"import term

fn show(ev: term.Event) -> str {
    return match ev {
        .Key(k) => "key {k.code} c={k.ctrl} a={k.alt} s={k.shift}"
        .Paste(t) => "paste {t.len()} {t.replace("\u{1b}", "ESC")}"
        .Resize(c, r) => "resize {c}x{r}"
        .Focus(f) => "focus {f}"
        .Reply(r) => "reply {r}"
        .Resumed => "resumed"
    }
}

fn is_char(ev: term.Event, c: char) -> bool {
    return match ev {
        .Key(k) => match k.code {
            .Char(x) => x == c
            _ => false
        }
        _ => false
    }
}
"#;

fn with_show(main: &str) -> String {
    format!("{SHOW}\n{main}")
}

#[test]
fn raw_mode_turns_echo_and_line_editing_off_and_keys_arrive_as_events_until_the_guard_is_restored()
{
    let mut pty = Pty::start(
        "keys",
        &with_show(
            r#"import io

fn main() {
    let guard = term.raw().expect("raw mode")
    print("ready")
    while true {
        let ev = term.read_event().expect("an event")
        print(show(ev))
        if is_char(ev, 'q') {
            break
        }
    }
    guard.restore()
    print("restored")
    // Standard input is a terminal again: a line is read as usual. Waiting for it keeps the
    // program alive while the test looks at the mode.
    let line = io.read_line().expect("a line")
    print("end {line}")
}
"#,
        ),
    );
    assert_eq!(flags(&pty.original), COOKED, "a new terminal is cooked");
    pty.until("ready\n");
    assert_eq!(flags(&pty.mode()), RAW);
    // Keys: a letter, the Up arrow, Ctrl-C (a key, not a signal), Alt-x, an arrow with Shift,
    // a character of several bytes, and two letters that a terminal in line mode would echo.
    pty.send(b"a\x1b[A\x03\x1bx\x1b[1;2C\xe2\x82\xacZZ");
    let seen = pty.until("key Char('Z') c=false a=false s=false\nkey Char('Z')");
    let keys: Vec<&str> = seen
        .lines()
        .skip_while(|l| *l != "ready")
        .skip(1)
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(
        keys,
        [
            "key Char('a') c=false a=false s=false",
            "key Up c=false a=false s=false",
            "key Char('c') c=true a=false s=false",
            "key Char('x') c=false a=true s=false",
            "key Right c=false a=false s=true",
            "key Char('\u{20ac}') c=false a=false s=false",
            "key Char('Z') c=false a=false s=false",
            "key Char('Z') c=false a=false s=false",
        ]
    );
    // Nothing was echoed: a terminal in line mode writes the keys back as they come.
    assert!(!seen.contains("ZZ"), "{seen:?}");
    pty.send(b"q");
    pty.until("restored\n");
    assert_eq!(flags(&pty.mode()), COOKED);
    assert_eq!(
        mode_diff(&pty.mode(), &pty.original),
        "",
        "the mode is the one it was"
    );
    pty.send(b"hi\n");
    pty.until("end some(\"hi\")\n");
    assert!(pty.wait().success());
}

#[test]
fn size_follows_the_terminal_and_a_resize_arrives_as_an_event() {
    let mut pty = Pty::start(
        "size",
        &with_show(
            r#"fn main() {
    let guard = term.raw().expect("raw mode")
    let (c, r) = term.size().expect("a size")
    print("size {c}x{r}")
    print("ready")
    print(show(term.read_event().expect("an event")))
    let (c, r) = term.size().expect("a size")
    print("size {c}x{r}")
    guard.restore()
}
"#,
        ),
    );
    pty.until("size 80x24\nready\n");
    // The kernel sends SIGWINCH to the program, as it does when a window is resized.
    pty.resize(120, 40);
    pty.until("resize 120x40\nsize 120x40\n");
    assert!(pty.wait().success());
}

#[test]
fn nested_guards_give_the_mode_back_only_when_the_outermost_is_let_go() {
    // The program waits for a key after each step, so the test looks at the terminal while the
    // program is at rest.
    let mut pty = Pty::start(
        "nested",
        r#"import term

fn step(name: str) {
    print(name)
    let _ = term.read_event()
}

fn inner() {
    let g = term.raw().expect("raw mode")
    step("inner on")
    g.restore()
    // Doing it twice is fine.
    g.restore()
    step("inner off")
}

fn main() {
    let outer = term.raw().expect("raw mode")
    inner()
    {
        let _scoped = term.raw().expect("raw mode")
        step("scoped on")
    }
    step("scope left")
    outer.restore()
    step("outer off")
}
"#,
    );
    for (marker, mode) in [
        ("inner on\n", RAW),
        ("inner off\n", RAW),
        ("scoped on\n", RAW),
        ("scope left\n", RAW),
        ("outer off\n", COOKED),
    ] {
        pty.until(marker);
        assert_eq!(flags(&pty.mode()), mode, "at {marker:?}");
        // A terminal in line mode hands the program a key when the line ends.
        pty.send(if mode == COOKED { b"x\n" } else { b"x" });
    }
    assert!(pty.wait().success());
    assert_eq!(mode_diff(&pty.mode(), &pty.original), "");
}

#[test]
fn the_mode_is_given_back_when_the_program_ends_in_any_way() {
    for (name, ending, code) in [
        ("return", "", Some(0)),
        ("panic", "panic(\"boom\")", Some(101)),
        ("exit", "os.exit(3)", Some(3)),
        // The guard is in a cycle that the program never lets go of. (The end-of-process hook
        // alone is covered by `crates/colibri-std/tests/term_exit.rs`.)
        (
            "leak",
            "let h = Holder { me: none, g: guard }\n    h.me = some(h)\n    os.exit(4)",
            Some(4),
        ),
    ] {
        let mut pty = Pty::start(
            &format!("end-{name}"),
            &format!(
                r#"import term
import os

class Holder {{
    me: Holder?
    g: term.Raw
}}

fn main() {{
    let guard = term.raw().expect("raw mode")
    print("ready")
    let _ = term.read_event()
    {ending}
}}
"#
            ),
        );
        pty.until("ready\n");
        assert_eq!(flags(&pty.mode()), RAW, "{name}");
        pty.send(b"x");
        let status = pty.wait();
        if name == "leak" {
            assert_eq!(status.code(), Some(4).or(code), "{name}");
        } else {
            assert_eq!(status.code(), code, "{name}");
        }
        assert_eq!(
            mode_diff(&pty.mode(), &pty.original),
            "",
            "{name}: the mode is back"
        );
    }
}

#[test]
fn a_signal_that_ends_the_program_gives_the_mode_back_first() {
    for (name, signal) in [
        ("term", libc::SIGTERM),
        ("hup", libc::SIGHUP),
        ("int", libc::SIGINT),
    ] {
        let mut pty = Pty::start(
            &format!("signal-{name}"),
            r#"import term

fn main() {
    let guard = term.raw().expect("raw mode")
    print("ready")
    // Waits for ever: only the signal ends it.
    let _ = term.read_event()
    print("not reached")
}
"#,
        );
        pty.until("ready\n");
        assert_eq!(flags(&pty.mode()), RAW, "{name}");
        pty.signal(signal);
        let status = pty.wait();
        assert_eq!(status.signal(), Some(signal), "{name}: ended by the signal");
        assert_eq!(
            mode_diff(&pty.mode(), &pty.original),
            "",
            "{name}: the mode is back"
        );
    }
}

#[test]
fn what_was_switched_on_is_switched_off_with_raw_mode() {
    let mut pty = Pty::start(
        "toggles",
        r#"import term

fn main() {
    // Not in raw mode yet: nothing to switch on.
    match term.enable_paste() {
        ok(_) => print("unexpected")
        err(e) => print("refused: {e.is[term.Error]()}")
    }
    let guard = term.raw().expect("raw mode")
    term.enable_paste().expect("paste")
    term.enable_paste().expect("paste twice is fine")
    term.enable_focus().expect("focus")
    term.enable_kitty_keys().expect("kitty")
    print("on")
    let _ = term.read_event()
    term.disable_focus().expect("focus off")
    print("focus off")
    let _ = term.read_event()
    // The rest (paste and the keys) goes with the guard.
    guard.restore()
    print("restored")
    let _again = term.raw().expect("raw mode")
    term.enable_focus().expect("focus")
    print("again")
    // Left on at the end of the program.
}
"#,
    );
    pty.until("on\n");
    assert!(pty.seen.contains("refused: true\n"), "{:?}", pty.seen);
    let seen = pty.seen.clone();
    for on in ["\x1b[?2004h", "\x1b[?1004h", "\x1b[>1u"] {
        assert!(seen.contains(on), "{on:?} in {seen:?}");
    }
    assert!(!seen.contains("\x1b[?2004l"), "still on: {seen:?}");
    pty.send(b"x");
    pty.until("focus off\n");
    let seen = pty.seen.clone();
    assert!(seen.contains("\x1b[?1004l"), "focus off in {seen:?}");
    assert!(!seen.contains("\x1b[?2004l"), "paste still on: {seen:?}");
    pty.send(b"x");
    pty.until("restored\n");
    let seen = pty.seen.clone();
    assert!(seen.contains("\x1b[?2004l"), "paste off in {seen:?}");
    assert!(seen.contains("\x1b[<u"), "keys back in {seen:?}");
    // The focus switch of the second guard is off at the end of the program.
    pty.until("again\n");
    assert!(pty.wait().success());
    pty.until_after("again\n", "\x1b[?1004l");
}

impl Pty {
    /// Reads until `text` has come after the first `marker`.
    fn until_after(&mut self, marker: &str, text: &str) {
        let limit = Instant::now() + EVENT;
        loop {
            if let Some(at) = self.seen.find(marker)
                && self.seen[at..].contains(text)
            {
                return;
            }
            match self
                .output
                .recv_timeout(limit.saturating_duration_since(Instant::now()))
            {
                Ok(piece) => self
                    .seen
                    .push_str(&String::from_utf8_lossy(&piece).replace("\r\n", "\n")),
                Err(_) => panic!("{text:?} after {marker:?} never came, got {:?}", self.seen),
            }
        }
    }
}

#[test]
fn pastes_focus_changes_and_kitty_keys_arrive_as_events() {
    let mut pty = Pty::start(
        "events",
        &with_show(
            r#"fn main() {
    let guard = term.raw().expect("raw mode")
    print("ready")
    while true {
        let ev = term.read_event().expect("an event")
        print(show(ev))
        if is_char(ev, 'q') {
            break
        }
    }
    guard.restore()
}
"#,
        ),
    );
    pty.until("ready\n");
    // A paste with an escape sequence and a line break in it, focus out and in, Kitty's Ctrl-C and
    // a shifted letter, and a stop.
    pty.send(b"\x1b[200~one\x1b[A\rtwo\x1b[201~\x1b[O\x1b[I\x1b[99;5u\x1b[97:65;2uq");
    let seen = pty.until("key Char('q')");
    let events: Vec<&str> = seen.lines().skip_while(|l| *l != "ready").skip(1).collect();
    assert_eq!(
        events,
        [
            "paste 10 oneESC[A\rtwo",
            "focus false",
            "focus true",
            "key Char('c') c=true a=false s=false",
            "key Char('A') c=false a=false s=true",
            "key Char('q') c=false a=false s=false",
        ],
        "{seen:?}"
    );
    assert!(pty.wait().success());
}

#[test]
fn a_character_and_a_paste_split_across_writes_arrive_whole_and_a_lone_escape_is_a_key() {
    let mut pty = Pty::start(
        "split",
        &with_show(
            r#"fn main() {
    let guard = term.raw().expect("raw mode")
    print("ready")
    while true {
        let ev = term.read_event().expect("an event")
        print(show(ev))
        if is_char(ev, 'q') {
            break
        }
    }
    guard.restore()
}
"#,
        ),
    );
    pty.until("ready\n");
    // Half a character, and half a paste: the rest comes in later writes. However long they take,
    // the events are whole (there is no time limit on what is not a lone Esc).
    let euro = "\u{20ac}".as_bytes();
    pty.send(&euro[..1]);
    pty.send(&euro[1..2]);
    pty.send(&euro[2..]);
    pty.send(b"\x1b[200~ab");
    pty.send(b"c\x1b[2");
    pty.send(b"01~");
    // A lone Esc: nothing follows, and it is a key of its own once the wait for more is over.
    pty.send(b"\x1b");
    pty.until("key Esc c=false a=false s=false\n");
    // An Esc and a letter that come together are Alt and the letter.
    pty.send(b"\x1bxq");
    let seen = pty.until("key Char('q') c=false a=false s=false\n");
    let events: Vec<&str> = seen.lines().skip_while(|l| *l != "ready").skip(1).collect();
    assert_eq!(
        events,
        [
            "key Char('\u{20ac}') c=false a=false s=false",
            "paste 3 abc",
            "key Esc c=false a=false s=false",
            "key Char('x') c=false a=true s=false",
            "key Char('q') c=false a=false s=false",
        ]
    );
    assert!(pty.wait().success());
}

#[test]
fn read_event_and_read_line_read_the_same_input_in_order() {
    let mut pty = Pty::start(
        "shared",
        &with_show(
            r#"import io

fn main() {
    let guard = term.raw().expect("raw mode")
    print("ready")
    // Raw mode has no line editing, but a line still ends at "\n": what follows stays for the
    // next read, whichever it is.
    let line = io.read_line().expect("a line")
    print("line {line}")
    print(show(term.read_event().expect("an event")))
    print(io.read_line().expect("a line"))
    print(show(term.read_event().expect("an event")))
    guard.restore()
}
"#,
        ),
    );
    pty.until("ready\n");
    // One write: the reader of the terminal gets it in one piece, and it is dealt out in turn.
    pty.send(b"ab\nxfirst\ny");
    let seen = pty.until("key Char('y')");
    let rest: Vec<&str> = seen.lines().skip_while(|l| *l != "ready").skip(1).collect();
    assert_eq!(
        rest,
        [
            "line some(\"ab\")",
            "key Char('x') c=false a=false s=false",
            "some(\"first\")",
            "key Char('y') c=false a=false s=false",
        ]
    );
    assert!(pty.wait().success());
}

#[test]
fn a_cancelled_read_event_takes_no_input_with_it() {
    let mut pty = Pty::start(
        "cancel",
        &with_show(
            r#"fn reader() {
    let ev = term.read_event()
    print("the reader got something")
}

fn main() {
    let guard = term.raw().expect("raw mode")
    let r = go reader()
    // The reader runs until it waits for input, then this goes on.
    wait(0.05)
    r.cancel()
    print("cancelled")
    print(show(term.read_event().expect("an event")))
}
"#,
        ),
    );
    pty.until("cancelled\n");
    // The cancelled reader asked for input first, and must not have it.
    pty.send(b"k");
    let seen = pty.until("key Char('k') c=false a=false s=false\n");
    assert!(!seen.contains("the reader got"), "{seen:?}");
    assert!(pty.wait().success());
}

// --- replies to queries ------------------------------------------------------------------------

/// What `term.query` writes after the program's own query: the device attributes query, which
/// every terminal answers, and in order.
const DA1_QUERY: &str = "\u{1b}[c";

#[test]
fn query_gives_the_replies_before_the_device_attributes_and_keeps_the_keys_typed_meanwhile() {
    let mut pty = Pty::start(
        "query",
        &with_show(
            r#"fn main() {
    let guard = term.raw().expect("raw mode")
    print("ready")
    let replies = term.query("\u{1b}[?2026$p\u{1b}[?u", 30.0).expect("a query")
    print("replies {replies}")
    // What was typed while the query waited is not lost, and comes in order, before what
    // is typed later.
    print(show(term.read_event().expect("an event")))
    print(show(term.read_event().expect("an event")))
    print(show(term.read_event().expect("an event")))
    guard.restore()
}
"#,
        ),
    );
    pty.until("ready\n");
    // The terminal sees the query and then DA1, and answers; the person typed `x` first, then
    // `\x1b[A` (Up) and an unrelated paste-less letter between the replies.
    pty.until(&format!("\u{1b}[?2026$p\u{1b}[?u{DA1_QUERY}"));
    pty.send(b"x\x1b[?2026;1$y\x1b[A\x1b[?1u\x1b[?62;22c");
    pty.until("replies [Mode(2026, 1), KittyFlags(1)]\n");
    // A key typed after the query came back is read after the ones that were kept.
    pty.send(b"z");
    let seen = pty.until("key Char('z')");
    // (The query's own bytes come before the first line of the reply, with no line end.)
    let (_, after) = seen
        .split_once("replies [Mode(2026, 1), KittyFlags(1)]\n")
        .unwrap();
    let keys: Vec<&str> = after.lines().collect();
    assert_eq!(
        keys,
        [
            "key Char('x') c=false a=false s=false",
            "key Up c=false a=false s=false",
            "key Char('z') c=false a=false s=false",
        ]
    );
    assert!(pty.wait().success());
}

#[test]
fn a_terminal_that_answers_only_the_device_attributes_gives_an_empty_list() {
    let mut pty = Pty::start(
        "query_empty",
        r#"import term

fn main() {
    let guard = term.raw().expect("raw mode")
    print("ready")
    let replies = term.query("\u{1b}[?2026$p", 30.0).expect("a query")
    print("replies {replies.len()}")
    guard.restore()
}
"#,
    );
    pty.until("ready\n");
    pty.until(&format!("\u{1b}[?2026$p{DA1_QUERY}"));
    pty.send(b"\x1b[?1;2c");
    pty.until("replies 0\n");
    assert!(pty.wait().success());
}

#[test]
fn a_query_that_gets_no_answer_ends_at_the_timeout_with_what_came_and_keeps_the_keys() {
    let mut pty = Pty::start(
        "query_timeout",
        &with_show(
            r#"fn main() {
    let guard = term.raw().expect("raw mode")
    print("ready")
    let replies = term.query("\u{1b}]11;?\u{7}", 0.2).expect("a query")
    print("replies {replies}")
    print(show(term.read_event().expect("an event")))
    guard.restore()
}
"#,
        ),
    );
    pty.until("ready\n");
    // The OSC reply comes, a key too, and DA1 never does: the wait is the program's timeout.
    // They are sent before the query is written (nothing reads them before it): they are
    // there for it however short its timeout and however slow this test.
    pty.send(b"k\x1b]11;rgb:1e1e/1e1e/2e2e\x07");
    pty.until("\u{1b}]11;?\u{7}\u{1b}[c");
    pty.until("replies [Osc(11, \"rgb:1e1e/1e1e/2e2e\")]\n");
    pty.until("key Char('k') c=false a=false s=false\n");
    assert!(pty.wait().success());
}

#[test]
fn query_needs_raw_mode_and_one_query_waits_at_a_time() {
    let mut pty = Pty::start(
        "query_misuse",
        r#"import term

fn kind(e: Error) -> str {
    return match e.as[term.Error]() {
        some(term.Error.NotRaw) => "NotRaw"
        some(_) => "another term error"
        none => "not a term.Error"
    }
}

fn first() {
    match term.query("", 30.0) {
        ok(r) => print("first: ok {r.len()}")
        err(e) => print("first: {kind(e)}")
    }
}

fn main() {
    match term.query("\u{1b}[?u", 0.1) {
        ok(_) => print("cooked: unexpected")
        err(e) => print("cooked: {kind(e)}")
    }
    let guard = term.raw().expect("raw mode")
    // The first query runs until it waits for its replies.
    let waiting = go first()
    // Coroutines take turns: this one gives it its first turn, which ends in its wait.
    wait(0.05)
    match term.query("", 30.0) {
        ok(_) => print("second: unexpected")
        err(e) => print("second: {kind(e)}")
    }
    waiting.join()
    print("done")
    guard.restore()
}
"#,
    );
    // (The first query's own bytes are on the line between.)
    pty.until(&format!(
        "cooked: NotRaw\n{DA1_QUERY}second: another term error\n"
    ));
    // Only now does the first query get its answer: it was waiting all along.
    pty.send(b"\x1b[?62c");
    pty.until("first: ok 0\ndone\n");
    assert!(pty.wait().success());
}

#[test]
fn a_cursor_position_report_is_f3_with_modifiers_unless_a_query_for_it_waits() {
    let mut pty = Pty::start(
        "query_cpr",
        &with_show(
            r#"fn main() {
    let guard = term.raw().expect("raw mode")
    print("ready")
    // Nothing asked: row 1 and column 5 is Ctrl-F3, as it is for a keyboard. Another row is a report.
    print(show(term.read_event().expect("an event")))
    print(show(term.read_event().expect("an event")))
    let replies = term.query("\u{1b}[6n", 30.0).expect("a query")
    print("replies {replies}")
    guard.restore()
}
"#,
        ),
    );
    pty.until("ready\n");
    pty.send(b"\x1b[1;5R\x1b[12;40R");
    pty.until("key F(3) c=true a=false s=false\nreply CursorPosition(12, 40)\n");
    pty.until(&format!("\u{1b}[6n{DA1_QUERY}"));
    pty.send(b"\x1b[1;5R\x1b[?62c");
    pty.until("replies [CursorPosition(1, 5)]\n");
    assert!(pty.wait().success());
}

#[test]
fn a_reply_that_nobody_asked_for_is_an_event() {
    let mut pty = Pty::start(
        "reply_event",
        &with_show(
            r#"fn main() {
    let guard = term.raw().expect("raw mode")
    print("ready")
    for _ in 0..4 {
        print(show(term.read_event().expect("an event")))
    }
    guard.restore()
}
"#,
        ),
    );
    pty.until("ready\n");
    // A reply in two writes, a string ended by ST, one ended by BEL, and a key between.
    pty.send(b"\x1b[?2026;");
    pty.send(b"1$y\x1b]11;rgb:0000/0000/0000\x1b\\a\x1b]10;rgb:ffff/ffff/ffff\x07");
    let seen = pty.until("reply Osc(10, \"rgb:ffff/ffff/ffff\")\n");
    let events: Vec<&str> = seen.lines().skip_while(|l| *l != "ready").skip(1).collect();
    assert_eq!(
        events,
        [
            "reply Mode(2026, 1)",
            "reply Osc(11, \"rgb:0000/0000/0000\")",
            "key Char('a') c=false a=false s=false",
            "reply Osc(10, \"rgb:ffff/ffff/ffff\")",
        ]
    );
    assert!(pty.wait().success());
}

#[test]
fn a_read_in_another_coroutine_leaves_the_replies_to_the_query_that_waits() {
    let mut pty = Pty::start(
        "query_reader",
        &with_show(
            r#"fn reader() {
    print("reader: " + show(term.read_event().expect("an event")))
}

fn main() {
    let guard = term.raw().expect("raw mode")
    let r = go reader()
    // The reader runs until it waits for input.
    wait(0.05)
    print("ready")
    let replies = term.query("\u{1b}[?u", 30.0).expect("a query")
    print("replies {replies}")
    r.join()
    guard.restore()
}
"#,
        ),
    );
    pty.until("ready\n");
    pty.until(&format!("\u{1b}[?u{DA1_QUERY}"));
    // The reader was waiting first: the replies are the query's all the same, and the key that
    // comes after them is the reader's.
    pty.send(b"\x1b[?1u\x1b[?62c");
    pty.until("replies [KittyFlags(1)]\n");
    pty.send(b"z");
    let seen = pty.until("reader: key Char('z') c=false a=false s=false\n");
    assert!(!seen.contains("reader: reply"), "{seen:?}");
    assert!(pty.wait().success());
}

#[test]
fn the_late_replies_to_a_query_that_timed_out_are_not_the_next_query_s() {
    let mut pty = Pty::start(
        "query_late",
        &with_show(
            r#"fn main() {
    let guard = term.raw().expect("raw mode")
    print("ready")
    let first = term.query("\u{1b}[?2026$p", 0.2).expect("a query")
    print("first {first}")
    let second = term.query("\u{1b}[?u", 30.0).expect("a query")
    print("second {second}")
    // The first query's replies came after it gave up: they are events.
    print(show(term.read_event().expect("an event")))
    print(show(term.read_event().expect("an event")))
    guard.restore()
}
"#,
        ),
    );
    pty.until("ready\n");
    pty.until("first []\n");
    pty.until(&format!("\u{1b}[?u{DA1_QUERY}"));
    // A slow terminal (or a slow line) answers both queries now, in order.
    pty.send(b"\x1b[?2026;2$y\x1b[?62c\x1b[?1u\x1b[?62c");
    pty.until("second [KittyFlags(1)]\n");
    pty.until("reply Mode(2026, 2)\nreply DeviceAttributes([62])\n");
    assert!(pty.wait().success());
}

#[test]
fn the_late_replies_that_a_query_kept_for_the_program_are_not_the_next_query_s_either() {
    let mut pty = Pty::start(
        "query_late_kept",
        &with_show(
            r#"fn main() {
    let guard = term.raw().expect("raw mode")
    print("ready")
    let first = term.query("\u{1b}[?2026$p", 0.2).expect("a query")
    print("first {first}")
    let second = term.query("\u{1b}[?u", 30.0).expect("a query")
    print("second {second}")
    // The program has not read the first query's late replies yet: they wait for it, and the
    // third query does not take them. A key typed during the third comes after them.
    let third = term.query("\u{1b}[?2004$p", 30.0).expect("a query")
    print("third {third}")
    print(show(term.read_event().expect("an event")))
    print(show(term.read_event().expect("an event")))
    print(show(term.read_event().expect("an event")))
    guard.restore()
}
"#,
        ),
    );
    pty.until("ready\n");
    pty.until("first []\n");
    pty.until(&format!("\u{1b}[?u{DA1_QUERY}"));
    pty.send(b"\x1b[?2026;2$y\x1b[?62c\x1b[?1u\x1b[?62c");
    pty.until("second [KittyFlags(1)]\n");
    pty.until(&format!("\u{1b}[?2004$p{DA1_QUERY}"));
    pty.send(b"k\x1b[?2004;2$y\x1b[?62c");
    pty.until("third [Mode(2004, 2)]\n");
    pty.until(
        "reply Mode(2026, 2)\nreply DeviceAttributes([62])\nkey Char('k') c=false a=false s=false\n",
    );
    assert!(pty.wait().success());
}

#[test]
fn a_late_reply_that_never_comes_costs_the_next_query_its_timeout_once_and_no_more() {
    let mut pty = Pty::start(
        "query_lost",
        &with_show(
            r#"fn main() {
    let guard = term.raw().expect("raw mode")
    print("ready")
    let first = term.query("\u{1b}[?2026$p", 0.2).expect("a query")
    print("first {first}")
    // The test types a key with the next query's replies right behind it: they are there
    // before that query is written, however slow this is.
    print(show(term.read_event().expect("an event")))
    let second = term.query("\u{1b}[?u", 1.0).expect("a query")
    print("second {second}")
    print(show(term.read_event().expect("an event")))
    let third = term.query("\u{1b}[?2004$p", 30.0).expect("a query")
    print("third {third}")
    guard.restore()
}
"#,
        ),
    );
    pty.until("ready\n");
    // The first query's replies never come (a program that `hand_over` ran read them, say).
    pty.until("first []\n");
    pty.send(b"g\x1b[?1u\x1b[?62c");
    pty.until("key Char('g') c=false a=false s=false\n");
    // The second query takes the device attributes reply for the first one's, waits for its
    // own until its timeout, and then knows that it was its own.
    pty.until("second [KittyFlags(1)]\n");
    // And the third is not taken for anybody else's.
    pty.send(b"h\x1b[?2004;2$y\x1b[?62c");
    pty.until("key Char('h') c=false a=false s=false\n");
    pty.until("third [Mode(2004, 2)]\n");
    assert!(pty.wait().success());
}

// --- handing the terminal to a program -----------------------------------------------------------

/// What the program of the tests below runs on the terminal: it says what it sees (the mode,
/// by `stty`), asks for a line and says what it got. No braces: Colibri would take them for an
/// interpolation.
const CHILD: &str = r#"case \"$(stty -a)\" in *\" -icanon \"*) echo MODE-raw;; *) echo MODE-cooked;; esac; echo child-ready; read x; echo got-$x"#;

fn with_child(main: &str) -> String {
    with_show(&main.replace("CHILD", CHILD))
}

/// `CHILD`, but it is not reading yet when it says it is ready: what is typed then waits in the
/// terminal until it reads, unless a reader of this program takes it first.
const CHILD_LATE: &str = r#"echo child-ready; sleep 1; read x; echo got-$x"#;

#[test]
fn hand_over_gives_a_program_the_cooked_terminal_and_the_keys_and_takes_raw_mode_back() {
    let mut pty = Pty::start(
        "hand_over",
        &with_child(
            r#"import process

fn edit() -> int {
    print("handing")
    let mut o = process.options()
    o.terminal = true
    return process.run_with("sh", ["-c", "CHILD"], o).expect("runs").status
}

fn main() {
    let guard = term.raw().expect("raw mode")
    term.enable_paste().expect("paste")
    print("ready")
    // A lone Escape: this read has asked the reader of the terminal for more, and it waits
    // for it when the program starts.
    print(show(term.read_event().expect("an event")))
    let status = term.hand_over(edit)
    print("status {status}")
    print("back")
    print(show(term.read_event().expect("an event")))
    guard.restore()
}
"#,
        ),
    );
    pty.until("ready\n");
    pty.send(b"\x1b");
    pty.until("key Esc c=false a=false s=false\n");
    pty.until("child-ready\n");
    // The program saw the terminal as it was before raw mode, and so does the test.
    let seen = pty.until("MODE-cooked\n");
    assert!(!seen.contains("MODE-raw"), "{seen:?}");
    assert_eq!(mode_diff(&pty.mode(), &pty.original), "");
    // The keys typed now are the program's: this one's reader does not take the first of them.
    pty.send(b"hello\n");
    pty.until("got-hello\n");
    pty.until("status 0\nback\n");
    assert_eq!(flags(&pty.mode()), RAW);
    pty.send(b"z");
    let seen = pty.until("key Char('z') c=false a=false s=false\n");
    for key in ["h", "e", "l", "o"] {
        assert!(!seen.contains(&format!("key Char('{key}')")), "{seen:?}");
    }
    // What was switched on was switched off for the program and on again: in this order.
    let off = "\u{1b}[?2004l";
    let on = "\u{1b}[?2004h";
    let at = |needle: &str, from: usize| seen[from..].find(needle).map(|i| i + from);
    let first_on = at(on, 0).expect("paste on");
    let handed = at(off, first_on).expect("paste off for the program");
    let child = seen.find("MODE-cooked").unwrap();
    let again = at(on, handed).expect("paste on again");
    assert!(handed < child && child < again, "{seen:?}");
    assert!(pty.wait().success());
}

#[test]
fn ctrl_c_while_a_program_runs_on_the_terminal_ends_it_and_not_this_one() {
    let mut pty = Pty::start(
        "hand_over_ctrl_c",
        &with_child(
            r#"import process

fn run() -> int {
    let mut o = process.options()
    o.terminal = true
    return process.run_with("sh", ["-c", "echo child-ready; exec sleep 600"], o).expect("runs").status
}

fn main() {
    let guard = term.raw().expect("raw mode")
    print("ready")
    let status = term.hand_over(run)
    print("status {status}")
    print("survived")
    print(show(term.read_event().expect("an event")))
    guard.restore()
}
"#,
        ),
    );
    pty.until("child-ready\n");
    // The program has the terminal as it was before raw mode: Ctrl-C is a signal to the
    // foreground group, which holds both programs.
    pty.send(b"\x03");
    // Killed by SIGINT: minus its number.
    pty.until(&format!("status -{}\nsurvived\n", libc::SIGINT));
    pty.send(b"q");
    pty.until("key Char('q') c=false a=false s=false\n");
    assert!(pty.wait().success());
}

#[test]
fn what_hand_over_gave_back_is_taken_again_when_the_function_panics() {
    let mut pty = Pty::start(
        "hand_over_panic",
        &with_show(
            r#"fn main() {
    let guard = term.raw().expect("raw mode")
    term.enable_paste().expect("paste")
    print("ready")
    term.hand_over(fn() {
        print("handed over")
        panic("the editor failed")
    })
    print("not reached")
    guard.restore()
}
"#,
        ),
    );
    pty.until("handed over\n");
    // The panic ends the program, and the guard gives the terminal back: before that,
    // `hand_over` took raw mode and the switch again, so that the sequences are: on (the
    // program), off (for the function), on (the function is over), off (the guard).
    let seen = pty.until("the editor failed");
    let status = pty.wait();
    assert!(!status.success());
    let order: Vec<&str> = seen
        .match_indices("\u{1b}[?2004")
        .map(|(i, _)| &seen[i + 7..i + 8])
        .collect();
    assert_eq!(order, ["h", "l", "h", "l"], "{seen:?}");
    assert!(!seen.contains("not reached"));
    assert_eq!(mode_diff(&pty.mode(), &pty.original), "");
}

#[test]
fn a_read_in_another_coroutine_waits_for_the_end_of_the_hand_over_and_does_not_take_the_keys() {
    // The program reads a moment after it is ready: the keys wait for it in the terminal, where
    // the reader of this one, which a read in another coroutine has asked for input, could take
    // them if the hand-over did not hold it back.
    let mut pty = Pty::start(
        "hand_over_reader",
        &with_show(
            &r#"import process

fn reader() {
    print("reader: " + show(term.read_event().expect("an event")))
}

fn edit() -> int {
    let mut o = process.options()
    o.terminal = true
    return process.run_with("sh", ["-c", "CHILD"], o).expect("runs").status
}

fn main() {
    let guard = term.raw().expect("raw mode")
    let r = go reader()
    // The reader runs until it waits for a key.
    wait(0.05)
    print("ready")
    let status = term.hand_over(edit)
    print("status {status}")
    r.join()
    guard.restore()
}
"#
            .replace("CHILD", CHILD_LATE),
        ),
    );
    pty.until("child-ready\n");
    pty.send(b"hello\n");
    pty.until("got-hello\nstatus 0\n");
    pty.send(b"z");
    let seen = pty.until("reader: key Char('z') c=false a=false s=false\n");
    assert!(!seen.contains("reader: key Char('h')"), "{seen:?}");
    assert!(pty.wait().success());
}

// --- discarding the input typed ahead --------------------------------------------------------------

#[test]
fn discard_input_drops_the_keys_typed_before_a_hand_over_and_the_program_does_not_see_them() {
    // The keys are in the terminal's queue, unread (the program reads none until the size
    // changes, which the test does once they have arrived), when the program discards them and
    // starts a program on the terminal. In cooked mode what is queued is the child's line.
    let mut pty = Pty::start(
        "discard_kernel",
        &with_child(
            r#"import process

fn edit() -> int {
    let mut o = process.options()
    o.terminal = true
    return process.run_with("sh", ["-c", "CHILD"], o).expect("runs").status
}

fn main() {
    let guard = term.raw().expect("raw mode")
    let before = term.size().expect("size")
    print("ready")
    while term.size().expect("size") == before {
        wait(0.01)
    }
    term.discard_input()
    print("discarded")
    let status = term.hand_over(edit)
    print("status {status}")
    print("back")
    while true {
        let ev = term.read_event().expect("an event")
        print(show(ev))
        if is_char(ev, 'q') {
            break
        }
    }
    guard.restore()
}
"#,
        ),
    );
    pty.until("ready\n");
    pty.send(b"abc");
    pty.queued_until(3);
    pty.resize(100, 30);
    pty.until("discarded\n");
    pty.until("child-ready\n");
    pty.send(b"z\n");
    pty.until("got-z\n");
    pty.until("status 0\nback\n");
    pty.send(b"q");
    let seen = pty.until("key Char('q') c=false a=false s=false\n");
    for key in ["a", "b", "c"] {
        assert!(!seen.contains(&format!("key Char('{key}')")), "{seen:?}");
    }
    assert!(pty.wait().success());
}

#[test]
fn discard_input_drops_what_the_reader_has_taken_and_not_delivered() {
    // One write of four keys: the read that gives the first takes them all, and the decoder's
    // input holds the rest when the first is an event.
    let mut pty = Pty::start(
        "discard_buffered",
        &with_show(
            r#"fn main() {
    let guard = term.raw().expect("raw mode")
    print("ready")
    print(show(term.read_event().expect("an event")))
    term.discard_input()
    print("discarded")
    while true {
        let ev = term.read_event().expect("an event")
        print(show(ev))
        if is_char(ev, 'q') {
            break
        }
    }
    guard.restore()
}
"#,
        ),
    );
    pty.until("ready\n");
    pty.send(b"gbcd");
    pty.until("key Char('g') c=false a=false s=false\n");
    pty.until("discarded\n");
    pty.send(b"q");
    let seen = pty.until("key Char('q') c=false a=false s=false\n");
    for key in ["b", "c", "d"] {
        assert!(!seen.contains(&format!("key Char('{key}')")), "{seen:?}");
    }
    assert!(pty.wait().success());
}

#[test]
fn discard_input_drops_the_keys_that_a_query_read_ahead_and_keeps_the_ones_typed_after() {
    let mut pty = Pty::start(
        "discard_queried",
        &with_show(
            r#"fn main() {
    let guard = term.raw().expect("raw mode")
    print("ready")
    let replies = term.query("\u{1b}[?2026$p", 30.0).expect("a query")
    print("replies {replies}")
    term.discard_input()
    print("discarded")
    print(show(term.read_event().expect("an event")))
    guard.restore()
}
"#,
        ),
    );
    pty.until("ready\n");
    pty.until(&format!("\u{1b}[?2026$p{DA1_QUERY}"));
    // The key typed while the query waits is read ahead, and kept for the program.
    pty.send(b"k\x1b[?2026;1$y\x1b[?62c");
    pty.until("replies [Mode(2026, 1)]\n");
    pty.until("discarded\n");
    pty.send(b"z");
    let seen = pty.until("key Char('z') c=false a=false s=false\n");
    assert!(!seen.contains("key Char('k')"), "{seen:?}");
    assert!(pty.wait().success());
}

// --- stopping and continuing ---------------------------------------------------------------------

const SHELL: &str = "COLIBRI_TERM_JOB_SHELL";
/// The test that is the shell when `SHELL` is set, and does nothing when it is not.
const SHELL_TEST: &str = "the_shell_of_the_job_control_tests";

/// Writes a line to the test (descriptor 3).
fn report(line: &str) {
    let text = format!("{line}\n");
    // SAFETY: writes from a live buffer to a descriptor the test gave this process.
    unsafe {
        libc::write(3, text.as_ptr().cast(), text.len());
    }
}

/// A job control shell, as small as it can be: it runs `colibri run script` as a job of its own
/// (a process group of its own that has the terminal), reports when the job starts (with its
/// process number), stops, continues and ends, takes the terminal back for itself when the job stops, and does what the test tells
/// it on descriptor 4: `cont` (`fg`: the job gets the terminal and SIGCONT), `bg` (SIGCONT only),
/// `tstp` (what Ctrl-Z does: SIGTSTP to the job's group).
///
/// "continued" is reported when the shell continues a job that it saw stop, not from `waitpid`'s
/// `WCONTINUED`: macOS does not report continued children through it (CI saw the stops and never
/// a continue), and a shell knows anyway when it has sent SIGCONT.
fn shell_main(script: std::ffi::OsString) -> ! {
    // SAFETY: plain signal dispositions; a shell ignores the signals of job control, which it
    // gives the job back as they were (the default) before it starts it.
    unsafe {
        for signal in [libc::SIGTTOU, libc::SIGTTIN, libc::SIGTSTP] {
            libc::signal(signal, libc::SIG_IGN);
        }
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_colibri"));
    command.arg("run").arg(script);
    // SAFETY: only async-signal-safe calls run between `fork` and `exec`.
    unsafe {
        command.pre_exec(|| {
            libc::setpgid(0, 0);
            libc::tcsetpgrp(0, libc::getpid());
            for signal in [libc::SIGTTOU, libc::SIGTTIN, libc::SIGTSTP] {
                libc::signal(signal, libc::SIG_DFL);
            }
            Ok(())
        });
    }
    // The job is waited for below with `waitpid` (for stops and continues too), which `Child`
    // cannot do.
    #[allow(clippy::zombie_processes)]
    let child = command.spawn().expect("the colibri binary runs");
    let job = child.id() as libc::pid_t;
    // SAFETY: both the shell and the job do this, so that it is done before either goes on.
    unsafe {
        libc::setpgid(job, job);
        libc::tcsetpgrp(0, job);
    }
    report(&format!("started {job}"));
    // Whether the job is stopped: set by the loop below when `waitpid` reports a stop, taken by
    // `cont` and `bg`, which then report the continue.
    static STOPPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let continued = || {
        if STOPPED.swap(false, std::sync::atomic::Ordering::SeqCst) {
            report("continued");
        }
    };
    std::thread::spawn(move || {
        // SAFETY: descriptor 4 is the pipe the test gave this process, which nothing else uses.
        let told = unsafe { File::from_raw_fd(4) };
        for line in std::io::BufRead::lines(std::io::BufReader::new(told)).map_while(Result::ok) {
            // SAFETY: plain system calls on the job's group.
            unsafe {
                match line.as_str() {
                    "cont" => {
                        libc::tcsetpgrp(0, job);
                        libc::kill(-job, libc::SIGCONT);
                        continued();
                    }
                    "bg" => {
                        libc::kill(-job, libc::SIGCONT);
                        continued();
                    }
                    "tstp" => {
                        libc::kill(-job, libc::SIGTSTP);
                    }
                    _ => {}
                }
            }
        }
    });
    loop {
        let mut status = 0;
        // SAFETY: waits for the job; `status` is a local.
        let done = unsafe { libc::waitpid(job, &mut status, libc::WUNTRACED) };
        if done < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            std::process::exit(1);
        }
        if libc::WIFSTOPPED(status) {
            // The shell has the terminal while the job is stopped.
            // SAFETY: plain system call.
            unsafe { libc::tcsetpgrp(0, libc::getpgrp()) };
            STOPPED.store(true, std::sync::atomic::Ordering::SeqCst);
            report(&format!("stopped {}", libc::WSTOPSIG(status)));
        } else if libc::WIFEXITED(status) {
            report(&format!("exited {}", libc::WEXITSTATUS(status)));
            std::process::exit(0);
        } else if libc::WIFSIGNALED(status) {
            report(&format!("killed {}", libc::WTERMSIG(status)));
            std::process::exit(0);
        }
    }
}

/// Not a test: the process that `Pty::start_under_shell` starts is this one, running this
/// function with `SHELL` set. Without it there is nothing to do.
#[test]
fn the_shell_of_the_job_control_tests() {
    if let Some(script) = std::env::var_os(SHELL) {
        shell_main(script);
    }
}

/// The program of the stop tests: raw mode with the switch for pastes, a heartbeat, and the
/// events it gets, one line each; `s` suspends it.
const STOPPABLE: &str = r#"fn ticker() {
    let mut n = 0
    while true {
        wait(0.05)
        n += 1
        print("tick {n}")
    }
}

fn main() {
    let guard = term.raw().expect("raw mode")
    term.enable_paste().expect("paste")
    print("ready")
    let beat = go ticker()
    while true {
        let ev = term.read_event().expect("an event")
        print(show(ev))
        if is_char(ev, 's') {
            term.suspend().expect("suspend")
            print("continued")
        }
        if is_char(ev, 'q') {
            break
        }
    }
    beat.cancel()
    guard.restore()
}
"#;

#[test]
fn suspend_stops_the_program_with_the_terminal_given_back_and_goes_on_with_raw_mode() {
    let mut pty = Pty::start_under_shell("suspend", &with_show(STOPPABLE));
    pty.status_until("started");
    pty.until("ready\n");
    assert_eq!(flags(&pty.mode()), RAW);
    pty.send(b"s");
    pty.until("key Char('s') c=false a=false s=false\n");
    // The switch is off before the stop (the program wrote it, then stopped itself).
    pty.until("\u{1b}[?2004l");
    // The shell sees the job stopped by SIGTSTP, and the terminal is as it was before raw mode.
    assert_eq!(
        pty.status_until("stopped"),
        format!("stopped {}", libc::SIGTSTP)
    );
    assert_eq!(flags(&pty.mode()), COOKED);
    assert_eq!(mode_diff(&pty.mode(), &pty.original), "");
    pty.tell_shell("cont");
    pty.status_until("continued");
    pty.until("continued\n");
    assert_eq!(flags(&pty.mode()), RAW);
    // The switch is on again, after the one that took it off; and `suspend` told no event.
    let seen = pty.until("tick ");
    let off = seen.rfind("\u{1b}[?2004l").unwrap();
    assert!(seen[off..].contains("\u{1b}[?2004h"), "{seen:?}");
    assert!(!seen.contains("resumed"), "{seen:?}");
    pty.send(b"q");
    pty.until("key Char('q') c=false a=false s=false\n");
    pty.status_until("exited 0");
}

#[test]
fn a_stop_that_comes_from_outside_gives_the_terminal_back_and_the_continue_is_an_event() {
    let mut pty = Pty::start_under_shell("stop_outside", &with_show(STOPPABLE));
    pty.status_until("started");
    pty.until("ready\n");
    // As Ctrl-Z of a shell, or `kill -TSTP`: the program did not ask for it.
    pty.tell_shell("tstp");
    assert_eq!(
        pty.status_until("stopped"),
        format!("stopped {}", libc::SIGTSTP)
    );
    assert_eq!(mode_diff(&pty.mode(), &pty.original), "");
    // The terminal is resized while the program is stopped.
    pty.resize(100, 30);
    pty.tell_shell("cont");
    pty.status_until("continued");
    // The event is told, then the size that changed.
    pty.until("resumed\nresize 100x30\n");
    assert_eq!(flags(&pty.mode()), RAW);
    pty.send(b"q");
    pty.until("key Char('q') c=false a=false s=false\n");
    pty.status_until("exited 0");
}

#[test]
fn a_program_that_ends_in_the_background_after_a_stop_does_not_stop_again_on_its_way_out() {
    let mut pty = Pty::start_under_shell("stop_background_end", &with_show(STOPPABLE));
    let started = pty.status_until("started");
    let job: libc::pid_t = started
        .strip_prefix("started ")
        .and_then(|n| n.parse().ok())
        .expect("the job's number");
    pty.until("ready\n");
    pty.tell_shell("tstp");
    pty.status_until("stopped");
    pty.tell_shell("bg");
    pty.status_until("continued");
    // `kill %1`: SIGTERM ends the program as it runs in the background. The terminal was given
    // back at the stop and is the shell's: the program must not set its mode again, which from
    // the background would stop it (SIGTTOU) instead of letting it end.
    // SAFETY: sends a signal to the job.
    unsafe { libc::kill(job, libc::SIGTERM) };
    assert_eq!(pty.status_until(""), format!("killed {}", libc::SIGTERM));
    assert_eq!(mode_diff(&pty.mode(), &pty.original), "");
}

#[test]
fn a_program_that_is_continued_in_the_background_leaves_the_terminal_alone_until_it_is_in_front() {
    let mut pty = Pty::start_under_shell("stop_background", &with_show(STOPPABLE));
    pty.status_until("started");
    pty.until("ready\n");
    pty.tell_shell("tstp");
    pty.status_until("stopped");
    // `bg`: SIGCONT, and the terminal stays the shell's. The program goes on (its heartbeat is
    // the proof); a change of the terminal's modes from the background would stop it with
    // SIGTTOU, and it would not.
    let seen_before = pty.seen.matches("tick ").count();
    pty.tell_shell("bg");
    pty.status_until("continued");
    pty.until_count("tick ", seen_before + 3);
    assert_eq!(mode_diff(&pty.mode(), &pty.original), "");
    assert!(
        pty.status_pending()
            .iter()
            .all(|l| !l.starts_with("stopped"))
    );
    // `fg`: the terminal is the program's, and SIGCONT comes again.
    // (A job that is not stopped has no "continued" for the shell to see.)
    pty.tell_shell("cont");
    pty.until("resumed\n");
    assert_eq!(flags(&pty.mode()), RAW);
    pty.send(b"q");
    pty.until("key Char('q') c=false a=false s=false\n");
    pty.status_until("exited 0");
}

/// `STOPPABLE` with the answer of `suspend` shown, `is_foreground` on every tick and on the key
/// `f`.
const STOPPABLE_FRONT: &str = r#"fn ticker() {
    let mut n = 0
    while true {
        wait(0.05)
        n += 1
        print("tick {n} fg={term.is_foreground()}")
    }
}

fn main() {
    let guard = term.raw().expect("raw mode")
    print("ready")
    let beat = go ticker()
    while true {
        let ev = term.read_event().expect("an event")
        print(show(ev))
        if is_char(ev, 's') {
            let front = term.suspend().expect("suspend")
            print("continued front={front} now={term.is_foreground()}")
        }
        if is_char(ev, 'q') {
            break
        }
    }
    beat.cancel()
    guard.restore()
}
"#;

#[test]
fn suspend_says_true_when_the_program_is_continued_in_the_foreground() {
    let mut pty = Pty::start_under_shell("suspend_front", &with_show(STOPPABLE_FRONT));
    pty.status_until("started");
    pty.until("ready\n");
    pty.send(b"s");
    pty.status_until("stopped");
    pty.tell_shell("cont");
    pty.status_until("continued");
    pty.until("continued front=true now=true\n");
    assert_eq!(flags(&pty.mode()), RAW);
    pty.send(b"q");
    pty.until("key Char('q') c=false a=false s=false\n");
    pty.status_until("exited 0");
}

#[test]
fn suspend_says_false_when_the_program_is_continued_in_the_background_and_resumed_comes_at_fg() {
    let mut pty = Pty::start_under_shell("suspend_back", &with_show(STOPPABLE_FRONT));
    pty.status_until("started");
    pty.until("ready\n");
    pty.send(b"s");
    pty.status_until("stopped");
    pty.tell_shell("bg");
    pty.status_until("continued");
    // The terminal is the shell's: the program is told so, and has not touched it.
    pty.until("continued front=false now=false\n");
    assert_eq!(mode_diff(&pty.mode(), &pty.original), "");
    // `fg`: the terminal is the program's, the event says so, and the answer of `is_foreground`
    // follows it.
    pty.tell_shell("cont");
    pty.until("resumed\n");
    assert_eq!(flags(&pty.mode()), RAW);
    pty.until_after("resumed\n", "fg=true");
    pty.send(b"q");
    pty.until("key Char('q') c=false a=false s=false\n");
    pty.status_until("exited 0");
}

#[test]
fn is_foreground_follows_the_job_control_of_the_shell() {
    let mut pty = Pty::start_under_shell("is_foreground", &with_show(STOPPABLE_FRONT));
    pty.status_until("started");
    pty.until("ready\n");
    pty.until("fg=true");
    pty.tell_shell("tstp");
    pty.status_until("stopped");
    // Continued in the background, the ticks go on, and say so.
    pty.tell_shell("bg");
    pty.status_until("continued");
    pty.until("fg=false");
    pty.tell_shell("cont");
    pty.until("resumed\n");
    // (Not `until`: the ticks before the stop said so too.)
    pty.until_after("resumed\n", "fg=true");
    pty.send(b"q");
    pty.until("key Char('q') c=false a=false s=false\n");
    pty.status_until("exited 0");
}

#[test]
fn suspend_outside_raw_mode_returns_after_the_continue_and_says_where_the_program_is() {
    // No raw mode: the default action of SIGTSTP stops the program. `suspend` must not return
    // (and look at the terminal) before the stop: what it prints comes after the continue.
    let mut pty = Pty::start_under_shell(
        "suspend_cooked",
        r#"import term

fn main() {
    print("ready")
    let front = term.suspend().expect("suspend")
    print("continued front={front} now={term.is_foreground()}")
    // Not stopped again before `fg`: the shell of the tests tells the stops of a job that
    // stops again at once in an order of its own.
    while !term.is_foreground() {
        wait(0.01)
    }
    let again = term.suspend().expect("suspend")
    print("again front={again}")
}
"#,
    );
    pty.status_until("started");
    pty.until("ready\n");
    pty.status_until("stopped");
    pty.tell_shell("bg");
    pty.until("continued front=false now=false\n");
    pty.tell_shell("cont");
    pty.status_until("stopped");
    pty.tell_shell("cont");
    pty.until("again front=true\n");
    pty.status_until("exited 0");
}

#[test]
fn discard_input_in_the_background_leaves_the_terminal_alone_and_does_not_stop_the_program() {
    // Flushing the terminal's queue is a change of the terminal: from the background the system
    // would stop the program for it (SIGTTOU), and the keys there are the shell's.
    let mut pty = Pty::start_under_shell(
        "discard_background",
        &with_show(
            r#"fn main() {
    let guard = term.raw().expect("raw mode")
    print("ready")
    print(show(term.read_event().expect("an event")))
    let front = term.suspend().expect("suspend")
    term.discard_input()
    print("discarded front={front}")
    print(show(term.read_event().expect("an event")))
    guard.restore()
}
"#,
        ),
    );
    pty.status_until("started");
    pty.until("ready\n");
    pty.send(b"s");
    pty.status_until("stopped");
    pty.tell_shell("bg");
    pty.status_until("continued");
    pty.until("discarded front=false\n");
    assert!(
        pty.status_pending()
            .iter()
            .all(|l| !l.starts_with("stopped")),
        "stopped again in the background"
    );
    pty.tell_shell("cont");
    pty.until("resumed\n");
    pty.status_until("exited 0");
}

#[test]
fn discard_input_keeps_a_resize_that_a_query_read_ahead() {
    // Only input is dropped: a resize that came while a query waited, and that the query kept
    // for the program, is still told.
    let mut pty = Pty::start(
        "discard_keeps_resize",
        &with_show(
            r#"fn main() {
    let guard = term.raw().expect("raw mode")
    print("ready")
    let replies = term.query("\u{1b}[?2026$p", 30.0).expect("a query")
    print("replies {replies}")
    term.discard_input()
    print("discarded")
    print(show(term.read_event().expect("an event")))
    guard.restore()
}
"#,
        ),
    );
    pty.until("ready\n");
    pty.until(&format!("\u{1b}[?2026$p{DA1_QUERY}"));
    pty.resize(100, 30);
    // Not needed for the test to pass: it gives the program's watcher time to see the resize
    // before the replies end the query, so that the resize is in what the query read ahead
    // (otherwise it is told later anyway, and this test checks less).
    std::thread::sleep(Duration::from_millis(200));
    pty.send(b"k\x1b[?2026;1$y\x1b[?62c");
    pty.until("replies [Mode(2026, 1)]\n");
    let seen = pty.until("discarded\n");
    let lines = seen[..seen.find("discarded\n").unwrap()]
        .matches('\n')
        .count()
        + 1;
    pty.send(b"z");
    // The first event after the discard.
    let seen = pty.until_count("\n", lines + 1);
    let after: String = seen[seen.find("discarded\n").unwrap()..]
        .split_inclusive('\n')
        .take(2)
        .collect();
    assert_eq!(after, "discarded\nresize 100x30\n");
    assert!(!seen.contains("key Char('k')"), "{seen:?}");
    assert!(pty.wait().success());
}
