//! A thread task that is blocked in a wait does not keep the program alive: when `main` returns,
//! the pool stops the task, and the program exits at once. Each program starts a task that waits
//! for ten minutes, makes sure the task is waiting (it tells `main` through a channel), and
//! returns from `main`. The test fails if the program is still running after two minutes: the
//! limit is far from the wait, so no machine is slow enough to pass by luck or fail by chance.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("colibri-task-exit-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs `colibri run` on `source`; a program that is still running after `limit` is killed.
fn run_within(name: &str, source: &str, limit: Duration) -> (Output, Duration) {
    let dir = folder(name);
    let file = dir.join("main.colibri");
    fs::write(&file, source).unwrap();
    let start = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_colibri"))
        .args(["run", file.to_str().unwrap()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            break child.wait().unwrap();
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let elapsed = start.elapsed();
    let mut out = Output {
        status,
        stdout: Vec::new(),
        stderr: Vec::new(),
    };
    {
        use std::io::Read;
        if let Some(mut s) = child.stdout.take() {
            let _ = s.read_to_end(&mut out.stdout);
        }
        if let Some(mut s) = child.stderr.take() {
            let _ = s.read_to_end(&mut out.stderr);
        }
    }
    (out, elapsed)
}

fn assert_exits_promptly(name: &str, blocked_call: &str) {
    let source = format!(
        r#"import time

fn sleeper() {{
    wait(600.0)
}}

fn main() {{
    let started = Channel[int]()
    let _t = task.run(fn() -> int {{
        started.send(1)
        {blocked_call}
        return 1
    }})
    let _ = started.recv()
    print("main done")
}}
"#
    );
    let limit = Duration::from_secs(120);
    let (out, elapsed) = run_within(name, &source, limit);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        elapsed < limit && out.status.success(),
        "{name}: the program was still running after {elapsed:?} (status {:?})\nstdout: {stdout}\nstderr: {stderr}",
        out.status
    );
    assert_eq!(stdout, "main done\n", "{stderr}");
}

#[test]
fn a_task_in_wait_does_not_hold_up_the_exit() {
    assert_exits_promptly("wait", "wait(600.0)");
}

#[test]
fn a_task_in_time_sleep_does_not_hold_up_the_exit() {
    assert_exits_promptly("sleep", "time.sleep(600.0)");
}

#[test]
fn a_task_that_waits_for_a_coroutine_does_not_hold_up_the_exit() {
    assert_exits_promptly("join", "let h = go sleeper()\n        h.join()");
}
