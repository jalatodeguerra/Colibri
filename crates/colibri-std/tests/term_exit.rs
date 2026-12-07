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
    let mut vm = colibri::Vm::builder().allow(colibri::Cap::Os).build();
    colibri_std::install(&mut vm).expect("installs");
    vm.load_source("app/main.colibri", SOURCE).unwrap();
    vm.run_main().expect("the program runs");
    // The machine (and so the leaked guard) is never dropped.
    std::mem::forget(vm);
    std::process::exit(0);
}

fn is_raw(t: &libc::termios) -> bool {
    t.c_lflag & libc::ICANON == 0 && t.c_lflag & libc::ECHO == 0
}

#[test]
fn the_mode_is_given_back_by_the_end_of_the_process() {
    if std::env::var_os(CHILD).is_some() {
        host();
    }
    let (mut master, mut slave) = (0, 0);
    // SAFETY: `openpty` fills in the two descriptors; the others are null (defaults).
    let made = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(made, 0, "openpty: {}", std::io::Error::last_os_error());
    // SAFETY: descriptors that `openpty` just made, owned by nothing else.
    let (mut master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    let mode = || {
        // SAFETY: `termios` is plain data that `tcgetattr` fills in.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(slave.as_raw_fd(), &mut t), 0);
            t
        }
    };
    let original = mode();
    assert!(!is_raw(&original), "a new terminal is cooked");
    let dup = || -> OwnedFd { slave.try_clone().unwrap().into() };
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "the_mode_is_given_back_by_the_end_of_the_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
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
    let mut child = command.spawn().expect("the test binary runs");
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
    let mut seen = String::new();
    while !seen.contains("ready") {
        match output.recv_timeout(WAIT) {
            Ok(piece) => seen.push_str(&String::from_utf8_lossy(&piece)),
            Err(_) => {
                let _ = child.kill();
                panic!("waiting for the program, got {seen:?}");
            }
        }
    }
    assert!(is_raw(&mode()), "the program is in raw mode");
    master.write_all(b"x").unwrap();
    let (done, finished) = channel();
    let id = child.id() as libc::pid_t;
    let watchdog = std::thread::spawn(move || {
        if finished.recv_timeout(WAIT).is_err() {
            // SAFETY: ends a process that does not end by itself.
            unsafe { libc::kill(id, libc::SIGKILL) };
        }
    });
    let status = child.wait().unwrap();
    let _ = done.send(());
    watchdog.join().unwrap();
    assert!(status.success(), "the host ended: {status:?}");
    let back = mode();
    assert_eq!(back.c_lflag, original.c_lflag, "local flags are back");
    assert_eq!(back.c_iflag, original.c_iflag, "input flags are back");
    assert_eq!(back.c_cc, original.c_cc, "control characters are back");
}
