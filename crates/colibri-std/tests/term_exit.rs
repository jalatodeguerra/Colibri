//! `term` gives the terminal its mode back when the process ends, even when no guard is dropped:
//! the `atexit` hook does it. A host that leaks the machine and calls `exit` is the case (the
//! `colibri` binary has other ways to end, which `crates/colibri-cli/tests/term_pty.rs` covers).
//!
//! The test runs itself again as the host, with a pseudo-terminal as its standard streams.
//! Unix only: `openpty` and the controlling terminal are Unix facilities.
#![cfg(unix)]

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::mpsc::channel;
use std::time::Duration;

use colibri_runtime as colibri;

const CHILD: &str = "COLIBRI_TERM_EXIT_CHILD";
const WAIT: Duration = Duration::from_secs(60);

const SOURCE: &str = r#"import term

class Holder {
    me: Holder?
    g: term.Raw
}

fn main() {
    let guard = term.raw().expect("raw mode")
    // A cycle is never freed: only the end of the process can give the mode back.
    let h = Holder { me: none, g: guard }
    h.me = some(h)
    print("ready")
    let _ = term.read_event()
}
"#;

/// The host: runs the program, leaks the machine and ends the process.
fn host() -> ! {
    if std::env::var_os(CHILD).is_some_and(|v| v == "threads") {
        threads_host();
    }
    let mut vm = colibri::Vm::builder().allow(colibri::Cap::Os).build();
    colibri_std::install(&mut vm).expect("installs");
    vm.load_source("app/main.colibri", SOURCE).unwrap();
    vm.run_main().expect("the program runs");
    // The machine (and so the leaked guard) is never dropped.
    std::mem::forget(vm);
    std::process::exit(0);
}

/// Each thread's program: raw mode on and off, many times.
const CYCLES: &str = r#"import term

fn main() {
    for _ in 0..2000 {
        let g = term.raw().expect("raw mode")
        g.restore()
    }
}
"#;

/// The host of `guards_on_several_threads_give_back_the_first_mode`: machines on threads of
/// their own (an embedder's), each taking and letting go of raw mode, at the same time.
fn threads_host() -> ! {
    let start = std::sync::Arc::new(std::sync::Barrier::new(4));
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let start = std::sync::Arc::clone(&start);
            std::thread::spawn(move || {
                let mut vm = colibri::Vm::builder().allow(colibri::Cap::Os).build();
                colibri_std::install(&mut vm).expect("installs");
                vm.load_source("app/main.colibri", CYCLES).unwrap();
                start.wait();
                vm.run_main().expect("the program runs");
            })
        })
        .collect();
    for t in threads {
        t.join().expect("a thread ends");
    }
    println!("ready");
    // Waits, so that the test looks at the mode while this process still runs.
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    std::process::exit(0);
}

fn is_raw(t: &libc::termios) -> bool {
    t.c_lflag & libc::ICANON == 0 && t.c_lflag & libc::ECHO == 0
}

/// A host started on a new pseudo-terminal as its standard streams and controlling terminal.
struct Host {
    master: File,
    /// Kept open so the terminal stays open while the host is starting.
    _slave: File,
    child: std::process::Child,
    output: std::sync::mpsc::Receiver<Vec<u8>>,
    seen: String,
}

impl Drop for Host {
    /// A test that fails must not leave its host behind.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Host {
    /// Runs this test binary again as the host `kind` (the test `test`).
    fn start(test: &str, kind: &str) -> Host {
        let (mut master, mut slave) = (0, 0);
        // SAFETY: `openpty` fills in the two descriptors; the others are null (defaults).
        // (`null_mut` coerces to the `*const` that Linux has and is the `*mut` that macOS has.)
        let made = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(made, 0, "openpty: {}", std::io::Error::last_os_error());
        // SAFETY: descriptors that `openpty` just made, owned by nothing else.
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        let dup = || -> OwnedFd { slave.try_clone().unwrap().into() };
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", test, "--nocapture", "--test-threads=1"])
            .env(CHILD, kind)
            .stdin(dup())
            .stdout(dup())
            .stderr(dup());
        // SAFETY: only calls `setsid` and `ioctl`, which are fine after a fork.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                Ok(())
            });
        }
        let child = command.spawn().expect("the test binary runs");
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
        Host {
            master,
            _slave: slave,
            child,
            output,
            seen: String::new(),
        }
    }

    /// The terminal's mode now, read through the master: on macOS the slave descriptors are
    /// revoked once the host, the leader of the terminal's session, has ended.
    fn mode(&self) -> libc::termios {
        // SAFETY: `termios` is plain data that `tcgetattr` fills in.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            let done = libc::tcgetattr(self.master.as_raw_fd(), &mut t);
            assert_eq!(done, 0, "tcgetattr: {}", std::io::Error::last_os_error());
            t
        }
    }

    fn until(&mut self, text: &str) {
        while !self.seen.contains(text) {
            match self.output.recv_timeout(WAIT) {
                Ok(piece) => self.seen.push_str(&String::from_utf8_lossy(&piece)),
                Err(_) => {
                    let _ = self.child.kill();
                    panic!("waiting for {text:?}, got {:?}", self.seen);
                }
            }
        }
    }

    /// Sends `bytes` and waits for the host to end; one that does not is killed.
    fn finish(&mut self, bytes: &[u8]) -> std::process::ExitStatus {
        self.master.write_all(bytes).unwrap();
        let (done, finished) = channel();
        let id = self.child.id() as libc::pid_t;
        let watchdog = std::thread::spawn(move || {
            if finished.recv_timeout(WAIT).is_err() {
                // SAFETY: ends a process that does not end by itself.
                unsafe { libc::kill(id, libc::SIGKILL) };
            }
        });
        let status = self.child.wait().unwrap();
        let _ = done.send(());
        watchdog.join().unwrap();
        status
    }
}

#[test]
fn the_mode_is_given_back_by_the_end_of_the_process() {
    if std::env::var_os(CHILD).is_some() {
        host();
    }
    let mut host = Host::start("the_mode_is_given_back_by_the_end_of_the_process", "exit");
    let original = host.mode();
    assert!(!is_raw(&original), "a new terminal is cooked");
    host.until("ready");
    assert!(is_raw(&host.mode()), "the program is in raw mode");
    let status = host.finish(b"x");
    assert!(status.success(), "the host ended: {status:?}");
    let back = host.mode();
    // `PENDIN` is the kernel's own note that typed input is to be reprinted (macOS sets it when
    // canonical mode comes back), not part of the mode.
    assert_eq!(
        back.c_lflag & !libc::PENDIN,
        original.c_lflag & !libc::PENDIN,
        "local flags are back"
    );
    assert_eq!(back.c_iflag, original.c_iflag, "input flags are back");
    assert_eq!(back.c_cc, original.c_cc, "control characters are back");
}

/// Raw mode is the process's: guards that machines on several threads take at the same time
/// nest, and only the mode from before the first is ever saved, so the terminal has it back
/// when the last is let go of.
#[test]
fn guards_on_several_threads_give_back_the_first_mode() {
    if std::env::var_os(CHILD).is_some() {
        host();
    }
    let mut host = Host::start(
        "guards_on_several_threads_give_back_the_first_mode",
        "threads",
    );
    let original = host.mode();
    assert!(!is_raw(&original), "a new terminal is cooked");
    host.until("ready");
    let back = host.mode();
    // `PENDIN` is the kernel's own note that typed input is to be reprinted (macOS sets it when
    // canonical mode comes back), not part of the mode.
    assert_eq!(
        back.c_lflag & !libc::PENDIN,
        original.c_lflag & !libc::PENDIN,
        "local flags are back"
    );
    assert_eq!(back.c_iflag, original.c_iflag, "input flags are back");
    assert_eq!(back.c_cc, original.c_cc, "control characters are back");
    let status = host.finish(b"x\n");
    assert!(status.success(), "the host ended: {status:?}");
}
