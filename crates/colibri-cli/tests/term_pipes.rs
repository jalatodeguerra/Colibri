//! `term` where there is no terminal: all three standard streams are pipes. Runs on every
//! system (the console of Windows cannot be driven by a test, so this is what `term` is checked
//! for there): `is_tty` is false, the functions that need a terminal fail with
//! `term.Error.NotATerminal`, and the events of a stream of bytes are decoded as they are from a
//! terminal, since the reader of standard input and the decoder do not care what is behind it.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

/// The longest a test waits for the program; only a failure waits this long.
const EVENT: Duration = Duration::from_secs(60);

fn script(name: &str, source: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("colibri-term-pipes-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.colibri");
    std::fs::write(&path, source).unwrap();
    path
}

/// Runs `source` with `input` on its standard input and returns its standard output and
/// whether it succeeded.
fn run(name: &str, source: &str, input: &[u8]) -> (String, bool) {
    let path = script(name, source);
    let mut child = Command::new(env!("CARGO_BIN_EXE_colibri"))
        .args(["run", path.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the colibri binary runs");
    let mut stdin = child.stdin.take().unwrap();
    let input = input.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let out = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        text
    });
    let err = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });
    let (tx, rx) = std::sync::mpsc::channel();
    let id = child.id();
    let watchdog = std::thread::spawn(move || {
        if rx.recv_timeout(EVENT).is_err() {
            kill(id);
        }
    });
    let status = child.wait().unwrap();
    let _ = tx.send(());
    let _ = watchdog.join();
    let _ = writer.join();
    let text = out.join().unwrap();
    let errors = err.join().unwrap();
    if !status.success() {
        eprintln!("{name}: stderr: {errors}");
    }
    (text.replace("\r\n", "\n"), status.success())
}

fn kill(id: u32) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill").args(["-9", &id.to_string()]).status();
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/PID", &id.to_string()])
            .status();
    }
}

#[test]
fn nothing_is_a_terminal_and_what_needs_one_says_so() {
    let (out, ok) = run(
        "none",
        r#"import term

fn kind(e: Error) -> str {
    return if e.is[term.Error]() {
        match e.as[term.Error]() {
            some(term.Error.NotATerminal) => "NotATerminal"
            some(term.Error.NotRaw) => "NotRaw"
            some(term.Error.EndOfInput) => "EndOfInput"
            _ => "other"
        }
    } else {
        "not a term error"
    }
}

fn main() {
    print(term.is_tty(term.Stream.Stdin))
    print(term.is_tty(term.Stream.Stdout))
    print(term.is_tty(term.Stream.Stderr))
    match term.size() {
        ok(_) => print("size: unexpected")
        err(e) => print("size: {kind(e)}")
    }
    match term.raw() {
        ok(_) => print("raw: unexpected")
        err(e) => print("raw: {kind(e)}")
    }
    match term.enable_paste() {
        ok(_) => print("paste: unexpected")
        err(e) => print("paste: {kind(e)}")
    }
}
"#,
        b"",
    );
    assert!(ok);
    assert_eq!(
        out,
        "false\nfalse\nfalse\nsize: NotATerminal\nraw: NotATerminal\npaste: NotRaw\n"
    );
}

#[test]
fn events_are_decoded_from_any_input_and_the_end_of_it_is_an_error() {
    let (out, ok) = run(
        "events",
        r#"import term

fn show(ev: term.Event) -> str {
    return match ev {
        .Key(k) => "key {k.code} c={k.ctrl} a={k.alt} s={k.shift}"
        .Paste(t) => "paste {t.len()}"
        .Resize(c, r) => "resize {c}x{r}"
        .Focus(f) => "focus {f}"
        .Reply(r) => "reply {r}"
        .Resumed => "resumed"
    }
}

fn main() {
    while true {
        match term.read_event() {
            ok(ev) => print(show(ev))
            err(e) => {
                print("end: {e.is[term.Error]()}")
                break
            }
        }
    }
}
"#,
        b"x\x1b[1;5A\x1b[200~p\x1b[201~\x1b[I\xe2\x82\xac\x1bOP\x1b",
    );
    assert!(ok);
    assert_eq!(
        out,
        "key Char('x') c=false a=false s=false\n\
         key Up c=true a=false s=false\n\
         paste 1\n\
         focus true\n\
         key Char('\u{20ac}') c=false a=false s=false\n\
         key F(1) c=false a=false s=false\n\
         key Esc c=false a=false s=false\n\
         end: true\n"
    );
}

#[test]
fn hand_over_runs_the_function_and_gives_its_value_with_no_terminal_too() {
    let (out, ok) = run(
        "hand_over",
        r#"import term

fn main() {
    let n = term.hand_over(fn() => 40 + 2)
    print("value {n}")
    let s = term.hand_over(fn() => "text")
    print("value {s}")
    // Nested, and with the terminal not held: the function just runs.
    let m = term.hand_over(fn() => term.hand_over(fn() => 7) + 1)
    print("value {m}")
}
"#,
        b"",
    );
    assert!(ok);
    assert_eq!(out, "value 42\nvalue text\nvalue 8\n");
}

#[test]
fn a_panic_in_the_function_of_hand_over_is_the_panic_of_hand_over() {
    let path = script(
        "hand_over_panic",
        r#"import term

fn main() {
    let n: int = term.hand_over(fn() => panic("the editor failed"))
    print("not reached {n}")
}
"#,
    );
    let out = Command::new(env!("CARGO_BIN_EXE_colibri"))
        .args(["run", path.to_str().unwrap()])
        .stdin(Stdio::null())
        .output()
        .expect("the colibri binary runs");
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("the editor failed"), "{err}");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("not reached"));
}

#[test]
fn terminal_does_not_go_with_the_options_that_take_a_stream_of_the_program() {
    let (out, ok) = run(
        "terminal_options",
        r#"import process

fn kind(e: Error) -> str {
    return match e.as[process.Error]() {
        some(process.Error.InvalidOptions) => "InvalidOptions"
        some(_) => "another process error"
        none => "not a process error"
    }
}

fn clash(name: str, o: process.Options) {
    match process.run_with("colibri-no-such-program", [], o) {
        ok(_) => print("{name}: ran")
        err(e) => print("{name}: {kind(e)}")
    }
}

fn main() {
    let mut piped = process.options()
    piped.terminal = true
    piped.piped = true
    clash("piped", piped)
    let mut input = process.options()
    input.terminal = true
    input.input = some("x")
    clash("input", input)
    let mut group = process.options()
    group.terminal = true
    group.group = true
    clash("group", group)
    // Only the calls that wait for the program: its hold on the terminal lasts as long as they.
    let mut spawned = process.options()
    spawned.terminal = true
    match process.spawn_with("colibri-no-such-program", [], spawned) {
        ok(_) => print("spawn: ran")
        err(e) => print("spawn: {kind(e)}")
    }
    // Alone it is fine: the program does not exist, which is another error.
    let mut alone = process.options()
    alone.terminal = true
    clash("alone", alone)
}
"#,
        b"",
    );
    assert!(ok);
    assert_eq!(
        out,
        "piped: InvalidOptions\ninput: InvalidOptions\ngroup: InvalidOptions\nspawn: InvalidOptions\nalone: another process error\n"
    );
}

/// What the program sees of its standard input when it is another one's: the program that runs
/// with `terminal` has it as its own, whatever it is (here a pipe), and this one does not read
/// it meanwhile. `sh` is Unix.
#[cfg(unix)]
#[test]
fn a_program_run_with_terminal_gets_the_standard_input_of_this_one() {
    let (out, ok) = run(
        "terminal_pipe",
        r#"import process

fn main() {
    let mut o = process.options()
    o.terminal = true
    let r = process.run_with("sh", ["-c", "read x; echo got-$x"], o).expect("runs")
    print("status {r.status}")
    print("captured [{r.stdout}]")
}
"#,
        b"line\nrest\n",
    );
    assert!(ok);
    // The program's output went to this one's standard output, and nothing was captured.
    assert_eq!(out, "got-line\nstatus 0\ncaptured []\n");
}
