//! `io` on the real process streams: a partial line reaches a pipe at `io.flush` (and before a
//! read waits for input) while the program is still running, and reads of standard input
//! suspend only the coroutine that reads, in a thread task as in `main`. Each test controls the program's pipes and waits for
//! events in order: nothing here depends on how long anything takes.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

/// The longest a test waits for something that has to happen; only a failure waits this long.
const EVENT: Duration = Duration::from_secs(60);

fn colibri_command() -> std::process::Command {
    std::process::Command::new(env!("CARGO_BIN_EXE_colibri"))
}

fn script(name: &str, source: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("colibri-io-stdin-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.colibri");
    std::fs::write(&path, source).unwrap();
    path
}

/// A running script with its pipes: what it writes arrives, in pieces, on `output`.
struct Run {
    child: Child,
    stdin: Option<ChildStdin>,
    output: Receiver<Vec<u8>>,
    seen: Vec<u8>,
}

impl Run {
    fn start(name: &str, source: &str) -> Run {
        let path = script(name, source);
        let mut command = colibri_command();
        command.args(["run", path.to_str().unwrap()]);
        Run::spawn(command)
    }

    fn spawn(mut command: std::process::Command) -> Run {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("the colibri binary runs");
        let stdin = child.stdin.take();
        let mut out = child.stdout.take().unwrap();
        let (tx, output) = channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = out.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Run {
            child,
            stdin,
            output,
            seen: Vec::new(),
        }
    }

    /// Reads until the output has at least `want` bytes, and gives the first `want`.
    fn until_len(&mut self, want: usize) -> String {
        while self.seen.len() < want {
            match self.output.recv_timeout(EVENT) {
                Ok(piece) => self.seen.extend_from_slice(&piece),
                Err(_) => {
                    let _ = self.child.kill();
                    panic!(
                        "waiting for {want} bytes of output, got {:?}",
                        String::from_utf8_lossy(&self.seen)
                    );
                }
            }
        }
        String::from_utf8_lossy(&self.seen[..want]).into_owned()
    }

    /// Reads until the output has `text` in it, and gives everything so far.
    fn until(&mut self, text: &str) -> String {
        while !String::from_utf8_lossy(&self.seen).contains(text) {
            match self.output.recv_timeout(EVENT) {
                Ok(piece) => self.seen.extend_from_slice(&piece),
                Err(_) => {
                    let _ = self.child.kill();
                    panic!(
                        "waiting for {text:?} in the output, got {:?}",
                        String::from_utf8_lossy(&self.seen)
                    );
                }
            }
        }
        String::from_utf8_lossy(&self.seen).into_owned()
    }

    fn send(&mut self, text: &str) {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        stdin.write_all(text.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }

    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    /// Everything the program wrote, once it has ended.
    fn finish(mut self) -> (String, bool) {
        self.stdin = None;
        while let Ok(piece) = self.output.recv_timeout(EVENT) {
            self.seen.extend_from_slice(&piece);
        }
        let status = self.child.wait().unwrap();
        (
            String::from_utf8_lossy(&self.seen).into_owned(),
            status.success(),
        )
    }
}

#[test]
fn a_partial_line_reaches_the_pipe_at_io_flush_while_the_program_waits() {
    let mut run = Run::start(
        "flush",
        "import io\n\nfn main() {\n    io.write(\"partial \")\n    io.flush()\n    let line = io.read_line().expect(\"read\") or \"\"\n    print(\"got {line}\")\n}\n",
    );
    // The program is blocked in its read: the 8 bytes can only be there because of the flush.
    assert_eq!(run.until_len(8), "partial ");
    run.send("x\n");
    let (all, ok) = run.finish();
    assert!(ok);
    assert_eq!(all, "partial got x\n");
}

#[test]
fn a_prompt_written_without_a_newline_shows_before_the_read_waits() {
    let mut run = Run::start(
        "prompt",
        "import io\n\nfn main() {\n    io.write(\"> \")\n    let line = io.read_line().expect(\"read\") or \"\"\n    print(\"got {line}\")\n}\n",
    );
    assert_eq!(run.until_len(2), "> ");
    run.send("hi\n");
    let (all, ok) = run.finish();
    assert!(ok);
    assert_eq!(all, "> got hi\n");
}

#[test]
fn other_coroutines_keep_running_while_a_read_of_standard_input_waits() {
    let mut run = Run::start(
        "ticks",
        r#"import io

fn ticker() {
    for i in 0..3 {
        print("tick {i}")
        wait(0.01)
    }
}

fn main() {
    let h = go ticker()
    let line = io.read_line()
    print("got {line}")
    h.join()
}
"#,
    );
    // Standard input stays empty until all the ticks are out: they can only come while the
    // main coroutine waits in `read_line`.
    let seen = run.until("tick 2\n");
    assert_eq!(seen, "tick 0\ntick 1\ntick 2\n");
    run.send("hello\n");
    let (all, ok) = run.finish();
    assert!(ok);
    assert_eq!(all, "tick 0\ntick 1\ntick 2\ngot ok(some(\"hello\"))\n");
}

#[test]
fn read_all_also_lets_other_coroutines_run() {
    let mut run = Run::start(
        "all",
        r#"import io

fn ticker() {
    for i in 0..2 {
        print("tick {i}")
        wait(0.01)
    }
}

fn main() {
    let h = go ticker()
    let text = io.read_all().expect("read")
    print("got {text.len()}")
    h.join()
}
"#,
    );
    run.until("tick 1\n");
    run.send("abc");
    run.send("def\n");
    run.close_stdin();
    let (all, ok) = run.finish();
    assert!(ok);
    assert_eq!(all, "tick 0\ntick 1\ngot 7\n");
}

#[test]
fn a_program_with_no_other_coroutine_reads_as_before() {
    let mut run = Run::start(
        "plain",
        r#"import io

fn main() {
    // Lines end with "\n" or "\r\n"; an extra "\r" and one at the end of the input stay.
    for _ in 0..4 {
        print(io.read_line())
    }
    print(io.read_all())
    print(io.read_line())
    print(io.read_line())
}
"#,
    );
    run.send("a\r\nb\r\r\n\nlast\r");
    run.close_stdin();
    let (all, ok) = run.finish();
    assert!(ok);
    assert_eq!(
        all,
        "ok(some(\"a\"))\nok(some(\"b\\r\"))\nok(some(\"\"))\nok(some(\"last\\r\"))\nok(\"\")\nok(none)\nok(none)\n"
    );
}

#[test]
fn a_line_arrives_in_pieces_and_what_follows_it_stays_for_the_next_read() {
    let mut run = Run::start(
        "pieces",
        r#"import io

fn main() {
    print(io.read_line())
    print(io.read_line())
    print(io.read_all())
}
"#,
    );
    // Not a line yet: the read goes on waiting, and takes the rest when it comes.
    run.send("par");
    run.send("tial\nsecond");
    run.send(" line\nthe rest\n");
    run.close_stdin();
    let (all, ok) = run.finish();
    assert!(ok);
    assert_eq!(
        all,
        "ok(some(\"partial\"))\nok(some(\"second line\"))\nok(\"the rest\\n\")\n"
    );
}

#[test]
fn input_that_is_not_text_is_an_error_and_the_bytes_read_all_bytes_gives_are_whole() {
    let mut run = Run::start(
        "binary",
        r#"import io

fn main() {
    let e = io.read_line().err().expect("not text")
    print(e.message())
    let rest = io.read_all_bytes().expect("bytes")
    print(rest.len())
}
"#,
    );
    run.stdin
        .as_mut()
        .unwrap()
        .write_all(&[0xff, 0xfe, b'\n', 1, 2, 3])
        .unwrap();
    run.close_stdin();
    let (all, ok) = run.finish();
    assert!(ok);
    assert_eq!(
        all,
        "cannot read standard input: the data is not valid UTF-8 text\n3\n"
    );
}

#[test]
fn a_cancelled_read_takes_no_input_with_it() {
    let mut run = Run::start(
        "cancel",
        r#"import io

fn reader() {
    let line = io.read_line()
    print("the reader got {line}")
}

fn main() {
    let r = go reader()
    // The reader runs until it waits for input, then this goes on.
    wait(0.05)
    r.cancel()
    print("cancelled")
    print("main got {io.read_line()}")
}
"#,
    );
    run.until("cancelled\n");
    // Only now does input come: the cancelled reader had asked for it first, and must not have it.
    run.send("late\n");
    let (all, ok) = run.finish();
    assert!(ok);
    assert_eq!(all, "cancelled\nmain got ok(some(\"late\"))\n");
}

#[test]
fn a_read_nobody_waits_for_any_more_does_not_keep_the_program_alive() {
    let mut run = Run::start(
        "exit",
        r#"import io

fn reader() {
    let line = io.read_line()
    print("the reader got {line}")
}

fn main() {
    let r = go reader()
    wait(0.05)
    r.cancel()
    print("done")
}
"#,
    );
    run.until("done\n");
    // Standard input is still open, and something is still blocked in a read of it.
    let status = wait_for_exit(&mut run.child);
    assert!(status.success());
    drop(run.stdin.take());
}

/// Waits for the program to end by itself; a program that does not is killed and fails the test.
fn wait_for_exit(child: &mut Child) -> std::process::ExitStatus {
    let (tx, rx) = channel();
    let id = child.id();
    let waiter = std::thread::spawn(move || {
        if rx.recv_timeout(EVENT).is_err() {
            kill_by_id(id);
        }
    });
    let status = child.wait().unwrap();
    let _ = tx.send(());
    let _ = waiter.join();
    status
}

fn kill_by_id(id: u32) {
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .args(["-9", &id.to_string()])
            .status();
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/PID", &id.to_string()])
            .status();
    }
}

/// What reads standard input after the script, in a shell on Unix: input that nothing asked the
/// script for stays where it is, for the next program of the pipeline.
#[cfg(unix)]
#[test]
fn input_nobody_asked_for_stays_for_the_program_that_runs_next() {
    let path = script(
        "next",
        "import io\n\nfn main() {\n    print(\"got {io.read_line()}\")\n}\n",
    );
    let mut command = std::process::Command::new("sh");
    command
        .args(["-c", "\"$0\" run \"$1\"; cat"])
        .arg(env!("CARGO_BIN_EXE_colibri"))
        .arg(&path);
    let mut run = Run::spawn(command);
    run.send("one\n");
    // The script has its line and nothing waits for more of the input any more: the next line
    // belongs to whoever reads it next.
    run.until("got ok(some(\"one\"))\n");
    run.send("two\n");
    let (all, ok) = run.finish();
    assert!(ok);
    assert_eq!(all, "got ok(some(\"one\"))\ntwo\n");
}

#[test]
fn a_thread_task_reads_the_standard_input_of_the_process() {
    let mut run = Run::start(
        "task-read",
        r#"import io

fn main() {
    let h = task.run(fn() => io.read_line())
    print("started")
    print("got {h.join()}")
}
"#,
    );
    // Nothing is sent before the program says it waits: the answer cannot be "end of input".
    run.until("started\n");
    run.send("hello\n");
    let (all, ok) = run.finish();
    assert!(ok);
    assert_eq!(all, "started\ngot ok(ok(some(\"hello\")))\n");
}

#[test]
fn a_thread_task_sees_the_end_of_the_input_only_when_it_ends() {
    let mut run = Run::start(
        "task-eof",
        r#"import io

fn main() {
    let h = task.run(fn() => io.read_line().expect("read") or "end")
    let all = task.run(fn() => io.read_all().expect("read"))
    print("started")
    print("{h.join().expect("task")} / {all.join().expect("task").len()}")
}
"#,
    );
    run.until("started\n");
    run.send("one\nrest");
    run.close_stdin();
    let (out, ok) = run.finish();
    assert!(ok);
    // One line, then the other task takes what is left to the end: neither sees a byte twice.
    // (Which task asks first is not fixed: either the line or the rest comes first.)
    assert!(
        out == "started\none / 4\n" || out == "started\nend / 8\n",
        "{out:?}"
    );
}

#[test]
fn threads_and_main_reading_at_once_get_whole_lines_and_no_byte_twice() {
    let mut run = Run::start(
        "task-many",
        r#"import io

fn take(n: int) -> List[str] {
    let lines: List[str] = []
    for _ in 0..n {
        lines.push(io.read_line().expect("read") or "end")
    }
    return lines
}

fn main() {
    let a = task.run(fn() => take(3))
    let b = task.run(fn() => take(3))
    let c = task.run(fn() => take(3))
    print("started")
    let all = take(3)
    all.extend(a.join().expect("a"))
    all.extend(b.join().expect("b"))
    all.extend(c.join().expect("c"))
    all.sort()
    print(all.join(","))
}
"#,
    );
    run.until("started\n");
    // The lines arrive cut anywhere: a read waits for a whole one.
    for piece in [
        "l0\nl",
        "1\nl2\n",
        "l3\nl4",
        "\nl5\nl6\nl",
        "7\n",
        "l8\nl",
        "9\nl10\nl11\n",
    ] {
        run.send(piece);
    }
    let (all, ok) = run.finish();
    assert!(ok);
    assert_eq!(all, "started\nl0,l1,l10,l11,l2,l3,l4,l5,l6,l7,l8,l9\n");
}

#[test]
fn a_read_in_a_thread_task_suspends_only_its_own_coroutine() {
    let mut run = Run::start(
        "task-ticks",
        r#"import io

fn ticker() {
    for i in 0..3 {
        print("tick {i}")
        wait(0.01)
    }
}

fn work() -> str {
    let t = go ticker()
    let line = io.read_line().expect("read") or "end"
    t.join()
    return line
}

fn main() {
    print("got {task.run(work).join()}")
}
"#,
    );
    // The ticks come from the task's own thread while its main coroutine waits for input.
    let seen = run.until("tick 2\n");
    assert_eq!(seen, "tick 0\ntick 1\ntick 2\n");
    run.send("hello\n");
    let (all, ok) = run.finish();
    assert!(ok);
    assert_eq!(all, "tick 0\ntick 1\ntick 2\ngot ok(\"hello\")\n");
}
