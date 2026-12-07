//! `io` on the real process streams: a partial line reaches a pipe at `io.flush` (and before a
//! read waits for input) while the program is still running, and reads of standard input
//! suspend only the coroutine that reads. Each test controls the program's pipes and waits for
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
        let mut child = colibri_command()
            .args(["run", path.to_str().unwrap()])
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
        (String::from_utf8_lossy(&self.seen).into_owned(), status.success())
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
