//! Live pipes on `process.Child` (`Options.piped`), checked on every system with the same program
//! on both sides: the `colibri` binary under test is the child. A script starts
//! `colibri run child` with `spawn_with`, talks to it in line-delimited JSON like an LSP or MCP
//! client, and reads its output and error from separate coroutines while it writes.

use std::fs;
use std::path::{Path, PathBuf};

/// The contents of a Colibri string literal for a path (see `process_options.rs`).
fn string_contents(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('{', "\\{")
        .replace('}', "\\}")
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "colibri-process-pipes-{}-{name}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// The server: reads a JSON request per line, answers each on standard output and logs it on
/// standard error, and ends at `quit` or at the end of its input.
const SERVER: &str = r#"import io
import json

struct Request {
    id: int
    method: str
}

struct Reply {
    id: int
    result: str
}

fn main() {
    while true {
        let line = io.read_line() or |e| { panic(e.message()) }
        let text = line or { break }
        if text == "quit" {
            break
        }
        let request = json.decode[Request](text) or |e| { panic(e.message()) }
        io.eprintln("handled {request.id}")
        let reply = json.encode(Reply { id: request.id, result: "echo:{request.method}" }) or |e| { panic(e.message()) }
        print(reply)
    }
    io.eprintln("bye")
}
"#;

/// Runs `parent` with `colibri run` (after writing the server next to it) and gives its
/// standard output with line ends normalised.
fn run_script(dir: &Path, parent: &str) -> String {
    let server = dir.join("server.colibri");
    fs::write(&server, SERVER).unwrap();
    let parent = parent
        .replace(
            "EXE",
            &string_contents(Path::new(env!("CARGO_BIN_EXE_colibri"))),
        )
        .replace("SERVER", &string_contents(&server));
    let file = dir.join("parent.colibri");
    fs::write(&file, parent).unwrap();
    let out = colibri_command()
        .args(["run", file.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n")
}

/// The binary under test.
fn colibri_command() -> std::process::Command {
    std::process::Command::new(env!("CARGO_BIN_EXE_colibri"))
}

#[test]
fn a_json_request_and_reply_round_trip_while_the_child_lives() {
    let dir = folder("rpc");
    let got = run_script(
        &dir,
        r#"import process
import json

struct Reply {
    id: int
    result: str
}

fn main() -> Result[()] {
    let mut o = process.options()
    o.piped = true
    let child = process.spawn_with("EXE", ["run", "SERVER"], o)?
    let stdin = child.stdin()?
    let stdout = child.stdout()?
    for i in 1..=3 {
        stdin.write_line("{{\"id\": {i}, \"method\": \"ping{i}\"}}")?
        let line = stdout.read_line()? or { panic("the server ended") }
        let reply = json.decode[Reply](line)?
        print("{reply.id} {reply.result}")
        // The child is still alive between requests.
        print(child.try_wait()? == none)
    }
    stdin.write_line("quit")?
    // The end of the stream is `none`, after the child has gone.
    print(stdout.read_line()?)
    let out = child.join()?
    print(out.status)
    // All of it was read through the handle, none of it comes back; the error output was not
    // read, so it is in the result.
    print(out.stdout.len())
    print(out.stderr.replace("\r\n", "\n"))
    return ok(())
}
"#,
    );
    assert_eq!(
        got,
        "1 echo:ping1\ntrue\n2 echo:ping2\ntrue\n3 echo:ping3\ntrue\nnone\n0\n0\nhandled 1\nhandled 2\nhandled 3\nbye\n\n",
        "{got}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn three_coroutines_read_the_output_and_the_error_while_a_third_writes_the_input() {
    let dir = folder("three");
    let got = run_script(
        &dir,
        r#"import process
import json

struct Reply {
    id: int
    result: str
}

fn writer(stdin: process.Stdin) -> Result[int] {
    for i in 1..=20 {
        stdin.write_line("{{\"id\": {i}, \"method\": \"m\"}}")?
        // Other coroutines run between the writes.
        wait(0.001)
    }
    stdin.close()
    return ok(20)
}

fn out_reader(stdout: process.Stream) -> Result[int] {
    let mut sum = 0
    while true {
        let line = stdout.read_line()? or { break }
        let reply = json.decode[Reply](line)?
        sum += reply.id
    }
    return ok(sum)
}

fn err_reader(stderr: process.Stream) -> Result[List[str]] {
    let mut lines: List[str] = []
    while true {
        let line = stderr.read_line()? or { break }
        lines.push(line)
    }
    return ok(lines)
}

fn main() -> Result[()] {
    let mut o = process.options()
    o.piped = true
    let child = process.spawn_with("EXE", ["run", "SERVER"], o)?
    let w = go writer(child.stdin()?)
    let r = go out_reader(child.stdout()?)
    let e = go err_reader(child.stderr()?)
    print(w.join()?)
    print(r.join()?)
    let lines = e.join()?
    print(lines.len())
    print(lines[0])
    print(lines[20])
    let out = child.join()?
    print(out.status)
    print(out.stdout.len() + out.stderr.len())
    return ok(())
}
"#,
    );
    // 1 + 2 + ... + 20 = 210; twenty "handled" lines and "bye".
    assert_eq!(got, "20\n210\n21\nhandled 1\nbye\n0\n0\n", "{got}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn killing_ends_the_handles_and_a_missing_pipe_is_an_error() {
    let dir = folder("kill");
    let got = run_script(
        &dir,
        r#"import process

fn reader(s: process.Stream) -> str {
    // Waits for a line that never comes, until the kill ends the stream.
    match s.read_line() {
        ok(line) => return "line {line}"
        err(e) => return "error {e.message()}"
    }
}

fn main() -> Result[()] {
    let mut o = process.options()
    o.piped = true
    let child = process.spawn_with("EXE", ["run", "SERVER"], o)?
    let waiting = go reader(child.stdout()?)
    wait(0.05)
    print(waiting.done())
    child.kill()?
    print(waiting.join())
    // Writing to a child that was killed.
    match child.stdin()?.write_line("late") {
        ok(_) => print("written?")
        err(e) => print(e.is[process.Error]() && e.message().contains("closed"))
    }
    // Not started with `piped`.
    let plain = process.spawn("EXE", ["run", "SERVER"])?
    match plain.stdout() {
        ok(_) => print("stream?")
        err(e) => print(e.message().contains("Options.piped"))
    }
    plain.kill()?
    // Both ways of giving it input are one too many.
    let mut both = process.options()
    both.piped = true
    both.input = some("x")
    match process.spawn_with("EXE", ["run", "SERVER"], both) {
        ok(_) => print("started?")
        err(e) => print(e.message().contains("piped"))
    }
    return ok(())
}
"#,
    );
    assert_eq!(got, "false\nline none\ntrue\ntrue\ntrue\n", "{got}");
    let _ = fs::remove_dir_all(&dir);
}
