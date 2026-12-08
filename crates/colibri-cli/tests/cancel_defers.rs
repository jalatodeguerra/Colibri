//! The `defer`s of a cancelled coroutine run to their end, also when they wait for a subprocess
//! (a host function's pause), and a second `cancel()` cuts the wait of a deferred block. The
//! child is `colibri run` on a script that waits for a flag file the parent makes, so every test
//! says what happens in the order of events and never in seconds.

use std::fs;
use std::path::{Path, PathBuf};

/// The contents of a Colibri string literal for a path.
fn string_contents(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('{', "\\{")
        .replace('}', "\\}")
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "colibri-cancel-defers-{}-{name}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn colibri_command() -> std::process::Command {
    std::process::Command::new(env!("CARGO_BIN_EXE_colibri"))
}

/// The program the parents start: waits for the flag file (and gives up after 30 s, so that a
/// test that fails does not wait for ever), says so, and exits with `EXIT`.
const WAITER: &str = r#"import fs
import os

fn main() {
    let mut tries = 0
    while !fs.exists("FLAG") && tries < 3000 {
        wait(0.01)
        tries += 1
    }
    print("waited")
    os.exit(EXIT)
}
"#;

/// Runs `parent` (with `EXE`, `WAITER` and `FLAG` filled in) and gives its standard output.
fn run_parent(dir: &Path, exit: i32, parent: &str) -> String {
    let flag = dir.join("flag");
    let waiter = dir.join("waiter.colibri");
    fs::write(
        &waiter,
        WAITER
            .replace("FLAG", &string_contents(&flag))
            .replace("EXIT", &exit.to_string()),
    )
    .unwrap();
    let parent = parent
        .replace(
            "EXE",
            &string_contents(Path::new(env!("CARGO_BIN_EXE_colibri"))),
        )
        .replace("WAITER", &string_contents(&waiter))
        .replace("FLAG", &string_contents(&flag));
    let file = dir.join("parent.colibri");
    fs::write(&file, parent).unwrap();
    let out = output_within(
        colibri_command().args(["run", file.to_str().unwrap()]),
        std::time::Duration::from_secs(120),
    );
    let _ = fs::remove_dir_all(dir);
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n")
}

/// Runs `command` and gives what it wrote; a program that is still running after `limit` (a
/// wait that never ended) is killed and fails the test, whose assertions then show its output.
fn output_within(
    command: &mut std::process::Command,
    limit: std::time::Duration,
) -> std::process::Output {
    use std::io::Read;
    let mut child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let out = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = out.read_to_end(&mut bytes);
        bytes
    });
    let err = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = err.read_to_end(&mut bytes);
        bytes
    });
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            break child.wait().unwrap();
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    std::process::Output {
        status,
        stdout: out.join().unwrap(),
        stderr: err.join().unwrap(),
    }
}

#[test]
fn a_defer_that_waits_for_a_subprocess_runs_to_its_end_after_a_cancel() {
    let dir = folder("wait");
    let got = run_parent(
        &dir,
        0,
        r#"import process
import fs

fn work() {
    defer {
        print("defer start")
        let out = process.output("EXE", ["run", "WAITER"])
        print("defer end: {out}")
    }
    wait(1000.0)
}

fn main() {
    let h = go work()
    wait(0.0)
    h.cancel()
    print("cancelled: done {h.done()}")
    // The child waits for this; the defer cannot end before it.
    let _ = fs.write("FLAG", "go")
    print("{h.join_result()}")
}
"#,
    );
    assert_eq!(
        got,
        "defer start\ncancelled: done false\ndefer end: ok(\"waited\\n\")\nerr(the coroutine `work` was cancelled)\n"
    );
}

#[test]
fn a_second_cancel_stops_a_defer_that_waits_for_a_subprocess_that_does_not_end() {
    let dir = folder("second");
    let got = run_parent(
        &dir,
        0,
        r#"import process

fn work() {
    defer print("last defer")
    defer {
        print("defer start")
        let out = process.output("EXE", ["run", "WAITER"])
        print("defer end: {out}")
    }
    wait(1000.0)
}

fn main() {
    let h = go work()
    wait(0.0)
    h.cancel()
    print("first cancel: done {h.done()}")
    // The flag is never made: only the second cancel can end the defer.
    h.cancel()
    print("{h.join_result()}")
}
"#,
    );
    assert_eq!(
        got,
        "defer start\nfirst cancel: done false\nlast defer\nerr(the coroutine `work` was cancelled)\n"
    );
}

#[test]
fn the_program_lasts_until_the_defer_of_a_cancelled_coroutine_ends() {
    let dir = folder("exit");
    let got = run_parent(
        &dir,
        0,
        r#"import process
import fs

fn work() {
    defer {
        print("defer start")
        let out = process.output("EXE", ["run", "WAITER"])
        print("defer end: {out}")
    }
    wait(1000.0)
}

fn release() {
    let _ = fs.write("FLAG", "go")
}

fn main() {
    let h = go work()
    wait(0.0)
    h.cancel()
    go release()
    print("main returns")
}
"#,
    );
    assert_eq!(
        got,
        "defer start\nmain returns\ndefer end: ok(\"waited\\n\")\n"
    );
}

#[test]
fn a_cancel_does_not_cut_the_defer_of_a_coroutine_that_returned_and_waits_for_a_subprocess() {
    let dir = folder("returned");
    let got = run_parent(
        &dir,
        0,
        r#"import process
import fs

fn work() {
    defer {
        print("defer start")
        let out = process.output("EXE", ["run", "WAITER"])
        print("defer end: {out}")
    }
    print("work done")
}

fn main() {
    let h = go work()
    wait(0.0)
    h.cancel()
    print("cancelled: done {h.done()}")
    // The child waits for this; the defer cannot end before it.
    let _ = fs.write("FLAG", "go")
    print("{h.join_result()}")
}
"#,
    );
    assert_eq!(
        got,
        "work done\ndefer start\ncancelled: done false\ndefer end: ok(\"waited\\n\")\nok(())\n"
    );
}

#[test]
fn a_second_cancel_cuts_the_defer_of_a_coroutine_that_returned_and_waits_for_a_subprocess() {
    let dir = folder("returned-second");
    let got = run_parent(
        &dir,
        0,
        r#"import process

fn work() {
    defer {
        print("defer start")
        let out = process.output("EXE", ["run", "WAITER"])
        print("defer end: {out}")
    }
    print("work done")
}

fn main() {
    let h = go work()
    wait(0.0)
    h.cancel()
    print("first cancel: done {h.done()}")
    // The flag is never made: only the second cancel can end the defer.
    h.cancel()
    print("{h.join_result()}")
}
"#,
    );
    assert_eq!(
        got,
        "work done\ndefer start\nfirst cancel: done false\nerr(the coroutine `work` was cancelled)\n"
    );
}
