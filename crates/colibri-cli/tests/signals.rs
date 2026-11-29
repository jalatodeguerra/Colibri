//! `os.interrupted()`: real signals sent to the real `colibri` binary running a script.
//!
//! Every test waits for a line the program prints before it sends anything (never a fixed
//! sleep), and for the program's own end. Where a test needs a second signal to come later than
//! the moment in which two signals are one Ctrl-C (see `colibri_std::signals`), the *program*
//! lets that time pass (`wait`) before it prints the line the test waits for.
#![cfg(unix)]

use std::io::{BufRead, Read};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

/// How long a test waits for the program to say something or to end.
const PATIENCE: Duration = Duration::from_secs(30);

/// The script's folder, removed when the test ends, also when it fails.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A running script: its folder, its process (killed if the test fails before it ends), the
/// lines of its output as they come, and its error output.
struct Program {
    _dir: TempDir,
    child: Child,
    lines: Receiver<String>,
    seen: Vec<String>,
    stderr: Receiver<String>,
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start(name: &str, source: &str) -> Program {
    let dir = std::env::temp_dir().join(format!("colibri-signals-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = TempDir(dir);
    let script = dir.0.join("main.colibri");
    std::fs::write(&script, source).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_colibri"))
        .arg("run")
        .arg(&script)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("colibri starts");
    let (tx, lines) = mpsc::channel();
    let out = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(out).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let (etx, stderr) = mpsc::channel();
    let mut err = child.stderr.take().unwrap();
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = err.read_to_string(&mut text);
        let _ = etx.send(text);
    });
    Program {
        _dir: dir,
        child,
        lines,
        seen: Vec::new(),
        stderr,
    }
}

impl Program {
    /// Reads output until the line `want` has come.
    fn wait_for_line(&mut self, want: &str) {
        loop {
            match self.lines.recv_timeout(PATIENCE) {
                Ok(line) => {
                    let found = line == want;
                    self.seen.push(line);
                    if found {
                        return;
                    }
                }
                Err(_) => panic!(
                    "no line {want:?} in time; output so far: {:?}; stderr: {}",
                    self.seen,
                    self.stderr_text()
                ),
            }
        }
    }

    fn stderr_text(&self) -> String {
        self.stderr
            .recv_timeout(Duration::from_secs(1))
            .unwrap_or_default()
    }

    fn send(&self, signal: i32) {
        // SAFETY: signals a child process of this test.
        let rc = unsafe { libc::kill(self.child.id() as i32, signal) };
        assert_eq!(rc, 0, "kill failed");
    }

    /// The end of the program: all its output (including what was read already), its status and
    /// its error output.
    fn end(mut self) -> (Vec<String>, ExitStatus, String) {
        loop {
            match self.lines.recv_timeout(PATIENCE) {
                Ok(line) => self.seen.push(line),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => panic!(
                    "the program did not end; output so far: {:?}; stderr: {}",
                    self.seen,
                    self.stderr_text()
                ),
            }
        }
        let status = self.child.wait().expect("the program ends");
        let stderr = self.stderr.recv_timeout(PATIENCE).unwrap_or_default();
        (std::mem::take(&mut self.seen), status, stderr)
    }
}

/// A program that waits for a signal, then ends by returning from `main`: its `defer` runs and
/// its object is dropped, in that order.
const WAITS: &str = r#"import os

class Guard {
    name: str
}

impl Drop for Guard {
    fn drop(self) {
        print("dropped {self.name}")
    }
}

fn main() {
    let guard = Guard { name: "main" }
    let signals = os.interrupted()
    defer print("deferred")
    print("ready")
    if let some(name) = signals.recv() {
        print("got {name}")
    }
}
"#;

fn delivered(signal: i32, name: &str) {
    let mut p = start(&format!("delivered-{signal}"), WAITS);
    p.wait_for_line("ready");
    p.send(signal);
    let (lines, status, stderr) = p.end();
    assert_eq!(
        lines,
        ["ready", &format!("got {name}"), "deferred", "dropped main"],
        "stderr: {stderr}"
    );
    assert_eq!(status.code(), Some(0), "stderr: {stderr}");
}

#[test]
fn sigint_reaches_the_program_which_cleans_up_and_ends_normally() {
    delivered(libc::SIGINT, "interrupt");
}

#[test]
fn sigterm_reaches_the_program_which_cleans_up_and_ends_normally() {
    delivered(libc::SIGTERM, "terminate");
}

/// A program that takes its first signal through `task.select`, then takes its time to shut
/// down (longer than the moment in which a second signal is the same Ctrl-C), and says so.
const SHUTS_DOWN_SLOWLY: &str = r#"import os

fn main() {
    let signals = os.interrupted()
    let other = Channel[str]()
    defer print("deferred")
    print("ready")
    let picked = task.select([other, signals])
    if let some((index, _)) = picked {
        print("selected {index}")
    }
    wait(0.8)
    print("shutting down")
    wait(60.0)
    print("not reached")
}
"#;

#[test]
fn a_second_signal_during_a_slow_shutdown_ends_the_process_with_130() {
    let mut p = start("second", SHUTS_DOWN_SLOWLY);
    p.wait_for_line("ready");
    p.send(libc::SIGINT);
    p.wait_for_line("shutting down");
    p.send(libc::SIGINT);
    let (lines, status, stderr) = p.end();
    // `task.select` served the channel that is second in the list, and the process ended at
    // the second signal without running the `defer`.
    assert_eq!(
        lines,
        ["ready", "selected 1", "shutting down"],
        "stderr: {stderr}"
    );
    assert_eq!(status.code(), Some(130), "stderr: {stderr}");
}

#[test]
fn without_a_call_ctrl_c_ends_the_process_as_before() {
    use std::os::unix::process::ExitStatusExt;
    let mut p = start(
        "no-call",
        "fn main() {\n    defer print(\"deferred\")\n    print(\"ready\")\n    wait(60.0)\n}\n",
    );
    p.wait_for_line("ready");
    p.send(libc::SIGINT);
    let (lines, status, _) = p.end();
    assert_eq!(lines, ["ready"]);
    assert_eq!(status.signal(), Some(libc::SIGINT));
}

#[test]
fn a_program_that_let_go_of_its_channels_is_ended_by_the_signal_as_before() {
    use std::os::unix::process::ExitStatusExt;
    let mut p = start(
        "let-go",
        r#"import os

fn ask() {
    let _signals = os.interrupted()
}

fn main() {
    ask()
    print("ready")
    wait(60.0)
}
"#,
    );
    p.wait_for_line("ready");
    p.send(libc::SIGTERM);
    let (lines, status, _) = p.end();
    assert_eq!(lines, ["ready"]);
    assert_eq!(status.signal(), Some(libc::SIGTERM));
}

#[test]
fn a_coroutine_that_only_waits_for_a_signal_does_not_keep_the_program_alive() {
    // `main` returns and nothing can ever send: the program must end by itself, and cancel the
    // coroutine (its `defer` runs).
    let p = start(
        "background",
        r#"import os

fn main() {
    go fn() {
        defer print("coroutine cancelled")
        let signals = os.interrupted()
        let _ = signals.recv()
        print("never")
    }()
    print("main ends")
}
"#,
    );
    let (lines, status, stderr) = p.end();
    assert_eq!(
        lines,
        ["main ends", "coroutine cancelled"],
        "stderr: {stderr}"
    );
    assert_eq!(status.code(), Some(0), "stderr: {stderr}");
}

#[test]
fn a_thread_task_cannot_ask_for_signals() {
    let p = start(
        "task",
        r#"import os

fn ask() -> int {
    let _signals = os.interrupted()
    return 1
}

fn main() {
    let t = task.run(ask)
    match t.join() {
        ok(n) => print("joined {n}")
        err(e) => print("failed: {e}")
    }
}
"#,
    );
    let (lines, status, stderr) = p.end();
    // The task's failure is the error of `join`, and it says why.
    assert!(
        lines[0].starts_with("failed: ")
            && lines.iter().any(|l| l.contains("only the main program")),
        "{lines:?}; stderr: {stderr}"
    );
    assert_eq!(status.code(), Some(0));
}

#[test]
fn a_service_stops_on_sigterm_and_the_program_ends_normally() {
    let mut p = start(
        "service",
        r#"import httpd
import os

fn main() -> Result[()] {
    let server = httpd.listen("127.0.0.1:0")?
    defer print("deferred")
    let signals = os.interrupted()
    go fn() {
        if let some(name) = signals.recv() {
            print("stopping on {name}")
        }
        server.stop(5.0)
    }()
    print("ready")
    server.serve(fn(r: httpd.Request) => ok(httpd.text(200, "hello\n")))?
    print("served")
    return ok(())
}
"#,
    );
    p.wait_for_line("ready");
    p.send(libc::SIGTERM);
    let (lines, status, stderr) = p.end();
    assert_eq!(
        lines,
        ["ready", "stopping on terminate", "served", "deferred"],
        "stderr: {stderr}"
    );
    assert_eq!(status.code(), Some(0), "stderr: {stderr}");
}
