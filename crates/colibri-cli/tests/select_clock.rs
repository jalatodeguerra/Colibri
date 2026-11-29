//! `task.select` with a timeout that really runs out, through the `colibri` binary and the real
//! clock. (A golden test has a clock that only moves when told to, and a wait on a channel does
//! not move it, so a timeout cannot run out there.)
//!
//! Each program has one right answer whatever the speed of the machine: a timeout is short and
//! nothing ever answers it, or a value is sure to come long before a long timeout.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn run(name: &str, program: &str) -> (String, String, Option<i32>) {
    let dir = std::env::temp_dir().join(format!("colibri-select-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let file: PathBuf = dir.join("main.colibri");
    fs::write(&file, program).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_colibri"))
        .arg("run")
        .arg(&file)
        .output()
        .expect("the colibri binary runs");
    let _ = fs::remove_dir_all(&dir);
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

#[test]
fn a_select_on_the_main_fiber_ends_at_its_timeout_and_leaves_nothing_behind() {
    let (out, err, code) = run(
        "main",
        r#"fn main() {
    let a = Channel[int]()
    let b = Channel[int]()
    print("{task.select([a, b], timeout: 0.05)}")
    print("{task.select([a], timeout: 0.01)}")
    // The selects are over: what is sent now stays for whoever receives.
    a.send(1)
    b.send(2)
    print("{a.try_recv()} {b.try_recv()}")
    let none_at_all: List[Channel[int]] = []
    print("{task.select(none_at_all, timeout: 0.01)}")
}
"#,
    );
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(out, "none\nnone\nsome(1) some(2)\nnone\n");
}

#[test]
fn a_select_gets_a_value_that_a_coroutine_sends_after_a_wait() {
    let (out, err, code) = run(
        "coroutine",
        r#"fn later(ch: Channel[int], v: int) {
    wait(0.05)
    ch.send(v)
}

fn main() {
    let a = Channel[int]()
    let b = Channel[int]()
    go later(b, 7)
    // The value comes long before the timeout.
    print("{task.select([a, b], timeout: 60.0)}")
    // In a coroutine: it parks, and the timeout is on the scheduler's time.
    let out = Channel[str]()
    let waiting = go fn() {
        out.send("{task.select([a, b], timeout: 0.05)}")
        go later(a, 9)
        out.send("{task.select([a, b], timeout: 60.0)}")
    }()
    print("{out.recv()}")
    print("{out.recv()}")
    waiting.join()
}
"#,
    );
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(
        out,
        "some((1, some(7)))\nsome(\"none\")\nsome(\"some((0, some(9)))\")\n"
    );
}

#[test]
fn a_select_in_a_thread_task_is_ended_by_its_timeout_or_by_a_value() {
    let (out, err, code) = run(
        "task",
        r#"fn main() -> Result[()] {
    let jobs = Channel[int]()
    let idle = task.run(fn() => task.select([jobs], timeout: 0.05))
    print("{idle.join()?}")
    let waiting = task.run(fn() => task.select([jobs], timeout: 60.0))
    wait(0.05)
    jobs.send(5)
    print("{waiting.join()?}")
    return ok(())
}
"#,
    );
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(out, "none\nsome((0, some(5)))\n");
}
