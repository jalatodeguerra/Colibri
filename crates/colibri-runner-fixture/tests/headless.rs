//! A binding that owns the main thread's event loop (`Ctx::take_main_loop`), in the real program:
//! `colibri run` of a project runner, `run --watch`, and the executable `colibri build` makes. The
//! runner is `src/bin/headless.rs`, whose "window system" is a queue and a condvar.
//!
//! Every wait is for something that has to happen, with a generous limit; no result is timed by a
//! sleep. The numbers the idle test needs are in its failure message, which is written to the
//! assertion (standard error), not to a file.

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use common::*;

const HEADLESS: &str = env!("CARGO_BIN_EXE_colibri-runner-headless");
const PATIENCE: Duration = Duration::from_secs(60);

const MANIFEST: &str = "[package]\nname = \"app\"\n\n[rust-dependencies]\nheadless = { binding = \"colibri-headless\", version = \"0.1\" }\n";

/// A package whose only dependency is the headless binding, with `main` as its program.
fn package(w: &World, main: &str) -> PathBuf {
    let dir = w.root.join("app");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("colibri.toml"), MANIFEST).unwrap();
    fs::write(dir.join("main.colibri"), main).unwrap();
    let out = Command::new(HEADLESS)
        .arg("__write-interfaces")
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    dir
}

/// A running program: its output as lines, as they come, and its error output.
struct Proc {
    child: Child,
    lines: Receiver<String>,
    err: Receiver<String>,
    seen: Vec<String>,
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start(mut command: Command) -> Proc {
    let mut child = command
        .env_remove("COLIBRI_PROJECT_RUNNER")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the program starts");
    let (tx, lines) = mpsc::channel();
    let out = child.stdout.take().unwrap();
    thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let (etx, err) = mpsc::channel();
    let mut stderr = child.stderr.take().unwrap();
    thread::spawn(move || {
        // All of it, when the program has closed it.
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        let _ = etx.send(text);
    });
    Proc {
        child,
        lines,
        err,
        seen: Vec::new(),
    }
}

impl Proc {
    fn stderr_text(&self) -> String {
        self.err
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_default()
    }

    /// Reads output until a line that `want` accepts has come.
    fn until(&mut self, what: &str, mut want: impl FnMut(&str) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => {
                    let found = want(&line);
                    self.seen.push(line);
                    if found {
                        return;
                    }
                }
                Err(_) => panic!(
                    "no {what} in time; output so far: {:?}; stderr: {}",
                    self.seen,
                    self.stderr_text()
                ),
            }
        }
    }

    fn line(&mut self, want: &str) {
        self.until(&format!("line {want:?}"), |l| l == want);
    }

    /// The end of the program: its output, its error output and its exit code.
    fn end(mut self) -> (Vec<String>, String, i32) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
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
        let stderr = self.stderr_text();
        (
            std::mem::take(&mut self.seen),
            stderr,
            status.code().unwrap_or(-1),
        )
    }
}

fn run_command(dir: &Path) -> Command {
    let mut c = Command::new(HEADLESS);
    c.args(["run", "main.colibri"]).current_dir(dir);
    c
}

/// The program every shape of run is shown with: a ticker (`wait(0.5)`) that keeps printing while
/// the binding owns the loop, and a task and a socket that make progress too.
const TICKER: &str = r#"import headless

fn ticker() {
    for i in 1..=3 {
        wait(0.5)
        print("tick {i}")
    }
    headless.quit()
}

fn main() {
    go ticker()
    headless.run(true, fn(k: str) {})
    print("main is over")
}
"#;

const TICKER_OUT: [&str; 4] = ["main is over", "tick 1", "tick 2", "tick 3"];

#[test]
fn a_ticker_keeps_printing_while_a_binding_owns_the_loop_under_run() {
    let w = World::new("hl-run");
    let dir = package(&w, TICKER);
    let began = Instant::now();
    let (lines, stderr, code) = start(run_command(&dir)).end();
    assert_eq!(lines, TICKER_OUT, "stderr: {stderr}");
    assert_eq!(code, 0, "stderr: {stderr}");
    // The three half-seconds were real time.
    assert!(began.elapsed() >= Duration::from_millis(1400));
}

/// A driver that must run on the process's main thread (macOS): it does, while the program runs
/// on the `colibri` thread, and the ticker, the key handler and the end of the program work.
const ON_MAIN: &str = r#"import headless

fn ticker() {
    wait(0.05)
    print("driver on {headless.driver_thread()}")
    print("program on {headless.thread_name()}")
    headless.key_later("a", 10)
    wait(0.2)
    print("tick")
    headless.quit()
}

fn main() {
    go ticker()
    headless.run_on_main(true, fn(k: str) { print("key {k} on {headless.thread_name()}") })
}
"#;

const ON_MAIN_OUT: [&str; 4] = [
    "driver on main",
    "program on colibri",
    "key a on colibri",
    "tick",
];

#[test]
fn a_driver_for_the_main_thread_runs_there_under_run() {
    let w = World::new("hl-main-run");
    let dir = package(&w, ON_MAIN);
    let (lines, stderr, code) = start(run_command(&dir)).end();
    assert_eq!(lines, ON_MAIN_OUT, "stderr: {stderr}");
    assert_eq!(code, 0, "stderr: {stderr}");
}

#[test]
fn a_driver_for_the_main_thread_runs_there_in_a_built_program() {
    let w = World::new("hl-main-build");
    let dir = package(&w, ON_MAIN);
    let host = colibri_lang::platform::Target::host()
        .expect("a tested platform")
        .name();
    let exe = w
        .root
        .join(format!("app-main{}", std::env::consts::EXE_SUFFIX));
    let built = w.colibri(
        &dir,
        &[
            "build",
            "--target",
            &host,
            "--runner",
            HEADLESS,
            "-o",
            &exe.display().to_string(),
        ],
        "",
    );
    assert_eq!(built.code, 0, "{}", built.stderr);
    let (lines, stderr, code) = start(Command::new(&exe)).end();
    assert_eq!(lines, ON_MAIN_OUT, "stderr: {stderr}");
    assert_eq!(code, 0, "stderr: {stderr}");
}

#[test]
fn a_driver_for_the_main_thread_ends_the_program_as_the_normal_loop_does() {
    let w = World::new("hl-main-exit");
    let dir = package(
        &w,
        r#"import headless
import os

fn leave() {
    wait(0.05)
    os.exit(4)
}

fn main() {
    go leave()
    headless.run_on_main(true, fn(k: str) {})
}
"#,
    );
    let (_, stderr, code) = start(run_command(&dir)).end();
    assert_eq!(code, 4, "stderr: {stderr}");
    fs::write(
        dir.join("main.colibri"),
        r#"import headless

fn boom() {
    wait(0.05)
    let xs = [1]
    print(xs[7])
}

fn main() {
    go boom()
    headless.run_on_main(true, fn(k: str) {})
}
"#,
    )
    .unwrap();
    let (_, stderr, code) = start(run_command(&dir)).end();
    assert_eq!(code, 101, "stderr: {stderr}");
    assert!(stderr.contains("out of bounds"), "stderr: {stderr}");
}

#[test]
fn a_built_program_gives_the_loop_to_the_binding_as_run_does() {
    let w = World::new("hl-build");
    let dir = package(&w, TICKER);
    let (marker, keys) = {
        let (_, found) = colibri_lang::bindings::build::project(&dir).unwrap();
        colibri_lang::bindings::build::expected_marker(&found).unwrap()
    };
    assert_eq!(keys, ["headless"]);
    let bytes = fs::read(HEADLESS).unwrap();
    assert!(
        bytes.windows(marker.len()).any(|b| b == marker.as_bytes()),
        "the headless runner should hold {marker:?}: put it in BINDINGS_MARKER of src/bin/headless.rs"
    );
    let host = colibri_lang::platform::Target::host()
        .expect("a tested platform")
        .name();
    let exe = w
        .root
        .join(format!("app-built{}", std::env::consts::EXE_SUFFIX));
    let built = w.colibri(
        &dir,
        &[
            "build",
            "--target",
            &host,
            "--runner",
            HEADLESS,
            "-o",
            &exe.display().to_string(),
        ],
        "",
    );
    assert_eq!(built.code, 0, "{}", built.stderr);
    // Run somewhere else, with no cargo to be found: a built program is a program.
    let elsewhere = w.root.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    let mut command = Command::new(&exe);
    command
        .current_dir(&elsewhere)
        .env("CARGO", "colibri-no-such-cargo")
        .env("COLIBRI_HOME", w.root.join("no-home"));
    let (lines, stderr, code) = start(command).end();
    assert_eq!(lines, TICKER_OUT, "stderr: {stderr}");
    assert_eq!(code, 0, "stderr: {stderr}");
}

#[test]
fn a_task_result_arrives_while_the_loop_sleeps_in_the_binding() {
    let w = World::new("hl-task");
    let dir = package(
        &w,
        r#"import headless

fn worker() {
    let t = task.run(fn() => headless.hold())
    print("task started")
    print("task gave {t.join().expect("the task ends")}")
    headless.quit()
}

fn main() {
    go worker()
    headless.run(true, fn(k: str) {
        // The "window" got a key: let the task end. Nothing but the task's completion can
        // wake the loop after this.
        headless.release()
    })
    headless.key_later("go", 100)
}
"#,
    );
    let (lines, stderr, code) = start(run_command(&dir)).end();
    assert_eq!(lines, ["task started", "task gave 42"], "stderr: {stderr}");
    assert_eq!(code, 0, "stderr: {stderr}");
}

#[test]
fn a_socket_makes_progress_while_the_loop_sleeps_in_the_binding() {
    let w = World::new("hl-net");
    let dir = package(
        &w,
        r#"import headless
import net

fn serve(l: net.Listener) {
    let c = l.accept().expect("accepted")
    defer c.close()
    let line = c.read_line().expect("read").expect("a line")
    c.write("echo {line}\n").expect("written")
}

fn client(addr: str) {
    let c = net.connect(addr).expect("connected")
    defer c.close()
    c.write("hello\n").expect("written")
    print("client got {c.read_line().expect("read").expect("a line")}")
    headless.quit()
}

fn main() {
    let l = net.listen("127.0.0.1:0").expect("listens")
    go serve(l)
    go client(l.addr())
    headless.run(true, fn(k: str) {})
}
"#,
    );
    let (lines, stderr, code) = start(run_command(&dir)).end();
    assert_eq!(lines, ["client got echo hello"], "stderr: {stderr}");
    assert_eq!(code, 0, "stderr: {stderr}");
}

#[test]
fn an_idle_loop_does_not_spin() {
    let w = World::new("hl-idle");
    let dir = package(
        &w,
        r#"import headless

fn far() {
    wait(3600.0)
}

fn watcher() {
    let before = headless.turns()
    // The one thing due in this stretch is this timer.
    wait(0.5)
    let after = headless.turns()
    print("turns {after - before}")
    headless.quit()
}

fn main() {
    go far()
    go watcher()
    headless.run(true, fn(k: str) {})
}
"#,
    );
    let (lines, stderr, code) = start(run_command(&dir)).end();
    assert_eq!(code, 0, "stderr: {stderr}");
    let turns: i64 = lines
        .iter()
        .find_map(|l| l.strip_prefix("turns "))
        .unwrap_or_else(|| panic!("no count in {lines:?}"))
        .parse()
        .unwrap();
    // A turn for the timer, and one or two for the start; a loop that polled would count
    // hundreds in half a second (the scheduler's own polling interval is a millisecond).
    assert!(turns <= 3, "{turns} turns in half a second");
}

#[test]
fn what_ends_a_program_ends_it_under_the_binding_too() {
    let w = World::new("hl-exit");
    // `os.exit` from a coroutine: its code is the program's.
    let dir = package(
        &w,
        r#"import headless
import os

fn leave() {
    wait(0.05)
    print("leaving")
    os.exit(3)
}

fn main() {
    go leave()
    headless.run(true, fn(k: str) {})
}
"#,
    );
    let (lines, stderr, code) = start(run_command(&dir)).end();
    assert_eq!(lines, ["leaving"], "stderr: {stderr}");
    assert_eq!(code, 3, "stderr: {stderr}");
    // A panic of a coroutine: the message on stderr and 101.
    fs::write(
        dir.join("main.colibri"),
        r#"import headless

fn boom() {
    wait(0.05)
    let xs = [1]
    print(xs[7])
}

fn main() {
    go boom()
    headless.run(true, fn(k: str) {})
}
"#,
    )
    .unwrap();
    let (_, stderr, code) = start(run_command(&dir)).end();
    assert_eq!(code, 101, "stderr: {stderr}");
    assert!(stderr.contains("out of bounds"), "stderr: {stderr}");
    // A panic in the script's key handler, called by the driver.
    fs::write(
        dir.join("main.colibri"),
        r#"import headless

fn main() {
    headless.run(true, fn(k: str) {
        let xs = [1]
        print(xs[9])
    })
    headless.key_later("x", 10)
}
"#,
    )
    .unwrap();
    let (_, stderr, code) = start(run_command(&dir)).end();
    assert_eq!(code, 101, "stderr: {stderr}");
    assert!(stderr.contains("out of bounds"), "stderr: {stderr}");
    // `main` returning an error ends before the loop, as it always does.
    fs::write(
        dir.join("main.colibri"),
        r#"import headless

fn main() -> Result[()] {
    headless.run(true, fn(k: str) {})
    return err("main failed")
}
"#,
    )
    .unwrap();
    let (_, stderr, code) = start(run_command(&dir)).end();
    assert_eq!(code, 1, "stderr: {stderr}");
    assert!(stderr.contains("main failed"), "stderr: {stderr}");
}

/// A signal that arrives while the loop sleeps in the binding reaches the program: the signal
/// thread sends into a channel, and that wakes the loop.
#[cfg(unix)]
#[test]
fn a_signal_wakes_the_loop_that_sleeps_in_the_binding() {
    let w = World::new("hl-signal");
    let dir = package(
        &w,
        r#"import headless
import os

fn listen(signals: Channel[str]) {
    print("ready")
    if let some(name) = signals.recv() {
        print("got {name}")
    }
    headless.quit()
}

fn main() {
    go listen(os.interrupted())
    headless.run(true, fn(k: str) {})
}
"#,
    );
    let mut p = start(run_command(&dir));
    p.line("ready");
    // SAFETY: signals a child process of this test.
    let rc = unsafe { libc::kill(p.child.id() as i32, libc::SIGINT) };
    assert_eq!(rc, 0);
    let (lines, stderr, code) = p.end();
    assert_eq!(lines, ["ready", "got interrupt"], "stderr: {stderr}");
    assert_eq!(code, 0, "stderr: {stderr}");
}

/// `run --watch`: an edit to a function body is patched in at the driver's tick, and the program
/// goes on in the binding's loop (the counter is not reset); an edit that changes what the program
/// is restarts it, the new `main` calls `run` again and finds the loop running.
#[test]
fn a_reload_happens_at_the_drivers_tick() {
    reload_under("run");
}

#[test]
fn a_reload_happens_at_the_tick_of_a_driver_on_the_main_thread() {
    reload_under("run_on_main");
}

fn reload_under(call: &str) {
    let w = World::new(&format!("hl-watch-{call}"));
    let program = |tag: &str, extra: &str| {
        format!(
            "import headless\n\nlet mut n = 0\n\nfn tag() -> str => \"{tag}\"\n\nfn ticker() {{\n    while true {{\n        n = n + 1\n        print(\"{{tag()}} {{n}}\")\n        wait_real(0.05)\n    }}\n}}\n{extra}\nfn check() {{\n    wait_real(0.2)\n    print(\"driver {{headless.sleeps() > 0}}\")\n}}\n\nfn main() {{\n    go ticker()\n    go check()\n    headless.{call}(true, fn(k: str) {{}})\n}}\n"
        )
    };
    let dir = package(&w, &program("one", ""));
    let mut command = Command::new(HEADLESS);
    command
        .args(["run", "--watch", "main.colibri"])
        .current_dir(&dir);
    let mut p = start(command);
    let number = |line: &str, tag: &str| -> Option<u32> {
        line.strip_prefix(&format!("{tag} "))?.parse().ok()
    };
    p.until("the first ticks", |l| number(l, "one") == Some(2));
    // The loop is the binding's: its OS loop went to sleep (the normal loop never does).
    p.line("driver true");
    // A body edit: patched into the running program while the binding's loop runs.
    let edit = |text: String| {
        let tmp = dir.join("main.saving");
        fs::write(&tmp, text).unwrap();
        fs::rename(&tmp, dir.join("main.colibri")).unwrap();
    };
    edit(program("two", ""));
    let mut after = None;
    p.until("the patched tag", |l| {
        after = number(l, "two");
        after.is_some()
    });
    assert!(after.unwrap() >= 3, "the counter went on: {after:?}");
    // An edit that adds a function: a restart (the state is built again), and `main` runs again.
    edit(program("three", "\nfn extra() -> int => 1\n"));
    p.until("the restarted program", |l| number(l, "three") == Some(1));
    // It still ticks in the binding's loop afterwards.
    p.until("a tick after the restart", |l| {
        number(l, "three") == Some(3)
    });
}

/// `run --watch` of a program that only reacts to its window: no coroutine is alive, so the
/// driver hears `Done` and keeps the window open. The files are looked at in `step`, so the
/// window must still step within the watch interval; an edit must not wait for the next event.
#[test]
fn a_window_with_nothing_to_run_still_sees_an_edit_under_watch() {
    let w = World::new("hl-watch-idle");
    let program = |tag: &str, extra: &str| {
        format!(
            "import headless\n\nfn tag() -> str => \"{tag}\"\n{extra}\nfn main() {{\n    headless.run(true, fn(k: str) {{\n        print(\"{{tag()}} {{k}}\")\n    }})\n    headless.key_later(\"key\", 10)\n}}\n"
        )
    };
    let dir = package(&w, &program("one", ""));
    let mut command = Command::new(HEADLESS);
    command
        .args(["run", "--watch", "main.colibri"])
        .current_dir(&dir);
    let mut p = start(command);
    p.line("one key");
    // An edit that restarts the program: its `main` sends one more key, which the new handler
    // prints. Nothing else happens in the window, so only a `step` within the interval sees it.
    let tmp = dir.join("main.saving");
    fs::write(&tmp, program("two", "\nfn extra() -> int => 1\n")).unwrap();
    fs::rename(&tmp, dir.join("main.colibri")).unwrap();
    p.line("two key");
}
