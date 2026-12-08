//! `Child.join` and `Child.wait`: they suspend only the coroutine that calls them, a cancel of
//! that coroutine leaves the program running, and another coroutine may kill the program while
//! one waits. The program is `colibri run` on a script that waits for a flag file the parent
//! makes, so every test says what happens before and after in the order of events and never in
//! seconds.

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
        "colibri-process-join-{}-{name}",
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
fn join_lets_other_coroutines_run_while_the_program_works() {
    let dir = folder("join");
    let got = run_parent(
        &dir,
        0,
        r#"import process
import fs

// The program ends only when this has made the flag, after three ticks: they can only come
// while the main coroutine waits in `join`.
fn ticker() {
    for i in 0..3 {
        print("tick {i}")
        wait(0.01)
    }
    let _ = fs.write("FLAG", "go")
}

fn main() -> Result[()] {
    let child = process.spawn("EXE", ["run", "WAITER"])?
    let t = go ticker()
    let out = child.join()?
    print("joined {out.status} {out.stdout.trim()}")
    t.join()
    return ok(())
}
"#,
    );
    assert_eq!(got, "tick 0\ntick 1\ntick 2\njoined 0 waited\n", "{got}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wait_gives_the_exit_status_lets_others_run_and_takes_nothing_else() {
    let dir = folder("wait");
    let got = run_parent(
        &dir,
        7,
        r#"import process
import fs

fn ticker() {
    for i in 0..3 {
        print("tick {i}")
        wait(0.01)
    }
    let _ = fs.write("FLAG", "go")
}

fn main() -> Result[()] {
    let mut o = process.options()
    o.piped = true
    let child = process.spawn_with("EXE", ["run", "WAITER"], o)?
    let stdout = child.stdout()?
    let t = go ticker()
    let status = child.wait()?
    print("status {status}")
    // The pipe was not touched: its line is still there, and the end after it.
    print(stdout.read_line()?)
    print(stdout.read_line()?)
    // Waiting again, and joining, give the same status.
    print(child.wait()?)
    print(child.join()?.status)
    t.join()
    return ok(())
}
"#,
    );
    assert_eq!(
        got, "tick 0\ntick 1\ntick 2\nstatus 7\nsome(\"waited\")\nnone\n7\n7\n",
        "{got}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cancelling_the_coroutine_that_joins_leaves_the_program_running() {
    let dir = folder("cancel");
    let got = run_parent(
        &dir,
        0,
        r#"import process
import fs

fn joiner(child: process.Child) {
    let out = child.join()
    print("the joiner went on {out.is_ok()}")
}

fn main() -> Result[()] {
    let child = process.spawn("EXE", ["run", "WAITER"])?
    let j = go joiner(child)
    // The joiner runs until it waits, and then this goes on.
    wait(0.05)
    j.cancel()
    print("cancelled")
    // The program was not touched: it still runs, and can be waited for again.
    print(child.try_wait()? == none)
    fs.write("FLAG", "go")?
    let out = child.join()?
    print("joined {out.status} {out.stdout.trim()}")
    return ok(())
}
"#,
    );
    assert_eq!(got, "cancelled\ntrue\njoined 0 waited\n", "{got}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_timeout_is_a_select_on_the_join_and_the_wait_ends_when_the_program_is_killed() {
    let dir = folder("timeout");
    let got = run_parent(
        &dir,
        0,
        r#"import process

fn joiner(child: process.Child, done: Channel[int]) {
    let out = child.join().expect("join")
    done.send(out.status)
}

fn main() -> Result[()] {
    let child = process.spawn("EXE", ["run", "WAITER"])?
    let done = Channel[int]()
    let _j = go joiner(child, done)
    // Nothing makes the flag: only the timeout ends this wait.
    match task.select([done], timeout: 0.2) {
        some(_) => print("finished?")
        none => print("timed out")
    }
    // Another coroutine ends the program, and the joiner wakes with its status.
    let killed = child.kill()?
    match task.select([done], timeout: 30.0) {
        some((_, some(status))) => print("the joiner woke: {status == killed.status}")
        _ => print("the joiner did not wake")
    }
    print(killed.status != 0)
    return ok(())
}
"#,
    );
    assert_eq!(got, "timed out\nthe joiner woke: true\ntrue\n", "{got}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn several_coroutines_join_the_same_program() {
    let dir = folder("many");
    let got = run_parent(
        &dir,
        0,
        r#"import process
import fs

fn joiner(child: process.Child, done: Channel[str]) {
    let out = child.join().expect("join")
    done.send("{out.status} {out.stdout.trim()}")
}

fn main() -> Result[()] {
    let child = process.spawn("EXE", ["run", "WAITER"])?
    let done = Channel[str]()
    let _a = go joiner(child, done)
    let _b = go joiner(child, done)
    wait(0.05)
    fs.write("FLAG", "go")?
    print(done.recv())
    print(done.recv())
    return ok(())
}
"#,
    );
    assert_eq!(got, "some(\"0 waited\")\nsome(\"0 waited\")\n", "{got}");
    let _ = fs::remove_dir_all(&dir);
}

/// `wait` is the program's end, not its pipes': one it started that keeps them open does not hold
/// it up (`join` does wait for them), and the program stays uncollected so that `kill` still ends
/// its group: the `sleep` the shell left behind is gone once `kill` returns.
#[cfg(unix)]
#[test]
fn wait_does_not_wait_for_what_holds_the_pipes_and_kill_still_ends_the_group() {
    let dir = folder("group");
    let got = run_parent(
        &dir,
        0,
        r#"import process

fn main() -> Result[()] {
    let mut o = process.options()
    o.group = true
    // The shell ends at once, with status 3; the `sleep` it started keeps its pipes, and would
    // live for minutes if nothing ended it.
    let child = process.spawn_with("sh", ["-c", "sleep 300 & echo $!; exit 3"], o)?
    let status = child.wait()?
    print("status {status}")
    print(child.try_wait()? == none)
    let out = child.kill()?
    print("sleep {out.stdout.trim()}")
    print(child.try_wait()? != none)
    return ok(())
}
"#,
    );
    let sleep = got
        .lines()
        .find_map(|l| l.strip_prefix("sleep "))
        .unwrap_or_else(|| panic!("no pid in {got:?}"))
        .to_string();
    assert_eq!(
        got,
        format!("status 3\ntrue\nsleep {sleep}\ntrue\n"),
        "{got}"
    );
    // Killed with its group: it is gone (or a zombie nobody collected yet) within moments, long
    // before its 300 s are over.
    let gone = (0..600).any(|_| {
        let out = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &sleep])
            .output()
            .expect("ps runs");
        let state = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if state.is_empty() || state.starts_with('Z') {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        false
    });
    if !gone {
        let _ = std::process::Command::new("kill")
            .args(["-9", &sleep])
            .status();
    }
    assert!(gone, "the `sleep` of the group outlived `kill`");
    let _ = fs::remove_dir_all(&dir);
}
