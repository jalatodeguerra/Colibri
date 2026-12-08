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
