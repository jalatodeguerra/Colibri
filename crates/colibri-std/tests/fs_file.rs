//! `fs.File` through the runtime API: what the golden tests cannot reach (a file bigger than
//! its buffers, a handle that blocks, cancellation, two coroutines on one handle).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use colibri_runtime as colibri;

fn vm() -> (colibri::Vm, colibri::SharedBuffer) {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(out.clone()))
        .allow(colibri::Cap::Fs)
        .build();
    colibri_std::install(&mut vm).expect("installs");
    (vm, out)
}

fn run(vm: &mut colibri::Vm, source: &str) -> Result<(), colibri::Error> {
    vm.load_source("app/main.colibri", source)?;
    vm.run_main()
}

/// A folder of its own, removed afterwards.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("colibri-file-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn file(&self, name: &str) -> String {
        self.0.join(name).to_string_lossy().replace('\\', "/")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Windows refuses to remove a folder with a file that is still open; a handle that was
        // dropped a moment ago may still be closing on another thread. Try again briefly.
        for _ in 0..50 {
            if std::fs::remove_dir_all(&self.0).is_ok() || !self.0.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn a_file_much_bigger_than_the_buffers_is_read_line_by_line() {
    let scratch = Scratch::new("big");
    let path = scratch.file("big.log");
    // About 9 MB in 150000 lines, in the mix of endings a log has, written by Rust so that
    // the contents are known independently of the code under test.
    let mut text = String::new();
    let mut expected_len = 0i64;
    for i in 0..150_000 {
        let line = format!("{i:06} {}", "x".repeat(i % 97));
        expected_len += line.len() as i64;
        text.push_str(&line);
        text.push_str(if i % 3 == 0 { "\r\n" } else { "\n" });
    }
    assert!(text.len() > 6_000_000, "{}", text.len());
    std::fs::write(&path, &text).unwrap();
    let (mut vm, out) = vm();
    run(
        &mut vm,
        &format!(
            r#"import fs

fn main() -> Result[()] {{
    let f = fs.open("{path}")?
    defer f.close()
    let mut count = 0
    let mut total = 0
    let mut longest = 0
    while true {{
        match f.read_line()? {{
            some(line) => {{
                if line.len() < 6 || line[0..6] != "{{count:06}}" {{
                    print("line {{count}} is wrong: {{line}}")
                    return ok(())
                }}
                count += 1
                total += line.len()
                if line.len() > longest {{
                    longest = line.len()
                }}
            }}
            none => break
        }}
    }}
    print(count)
    print(total)
    print(longest)
    print(f.position()?)
    return ok(())
}}
"#
        ),
    )
    .unwrap();
    assert_eq!(
        out.contents(),
        format!("150000\n{expected_len}\n103\n{}\n", text.len())
    );
}

#[test]
fn a_file_is_written_by_one_handle_and_checked_by_rust() {
    let scratch = Scratch::new("write");
    let path = scratch.file("out.log");
    let (mut vm, _) = vm();
    run(
        &mut vm,
        &format!(
            r#"import fs

fn main() -> Result[()] {{
    let f = fs.create("{path}")?
    for i in 0..100000 {{
        f.write("entry {{i}}\n")?
    }}
    f.write_bytes("tail".to_bytes())?
    f.close()?
    return ok(())
}}
"#
        ),
    )
    .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    let mut expected = String::new();
    for i in 0..100_000 {
        expected.push_str(&format!("entry {i}\n"));
    }
    expected.push_str("tail");
    assert!(text == expected, "contents differ ({} bytes)", text.len());
}

#[test]
fn appending_line_by_line_across_two_opens() {
    let scratch = Scratch::new("append");
    let path = scratch.file("a.log");
    std::fs::write(&path, "before\n").unwrap();
    let (mut vm, out) = vm();
    run(
        &mut vm,
        &format!(
            r#"import fs

fn add(from: int, to: int) -> Result[()] {{
let f = fs.open_append("{path}")?
defer f.close()
for i in from..to {{
    f.write("line {{i}}\n")?
}}
return ok(())
}}

fn main() -> Result[()] {{
add(0, 5000)?
add(5000, 10000)?
print(fs.stat("{path}")?.size)
return ok(())
}}
"#
        ),
    )
    .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some("before"));
    for (i, line) in lines.enumerate() {
        assert_eq!(line, format!("line {i}"));
    }
    assert_eq!(text.lines().count(), 10_001);
    assert_eq!(out.contents(), format!("{}\n", text.len()));
}

#[test]
fn a_handle_that_is_still_open_when_the_program_ends_is_flushed() {
    let scratch = Scratch::new("exit");
    let path = scratch.file("kept.txt");
    let (mut vm, _) = vm();
    run(
        &mut vm,
        &format!(
            "import fs\nlet f = fs.create(\"{path}\").expect(\"created\")\nfn main() {{\n    f.write(\"still here\").expect(\"written\")\n}}\n"
        ),
    )
    .unwrap();
    drop(vm);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "still here");
}

#[test]
fn two_coroutines_writing_one_handle_never_mix_their_lines() {
    let scratch = Scratch::new("two-writers");
    let path = scratch.file("both.log");
    let dashes = "-".repeat(300);
    let (mut vm, out) = vm();
    run(
        &mut vm,
        &format!(
            r#"import fs

fn writer(f: fs.File, name: str, n: int) -> int {{
let dashes = "{dashes}"
for i in 0..n {{
    let _ = f.write("{{name}} {{i}} {{dashes}}\n")
    if i % 500 == 0 {{
        let _ = f.flush()
    }}
}}
return n
}}

fn main() -> Result[()] {{
let f = fs.create("{path}")?
let a = go writer(f, "A", 4000)
let b = go writer(f, "B", 4000)
print(a.join() + b.join())
f.close()?
return ok(())
}}
"#
        ),
    )
    .unwrap_or_else(|e| panic!("{}", e.render(false)));
    assert_eq!(out.contents(), "8000\n");
    let text = std::fs::read_to_string(&path).unwrap();
    let (mut a, mut b) = (0, 0);
    for line in text.lines() {
        let mut parts = line.split(' ');
        match parts.next() {
            Some("A") => {
                assert_eq!(parts.next(), Some(a.to_string().as_str()));
                a += 1;
            }
            Some("B") => {
                assert_eq!(parts.next(), Some(b.to_string().as_str()));
                b += 1;
            }
            other => panic!("a mixed line: {other:?}"),
        }
        assert_eq!(parts.next().map(str::len), Some(300), "{line}");
        assert_eq!(parts.next(), None);
    }
    assert_eq!((a, b), (4000, 4000));
}

// ---- a handle that blocks, and cancellation ----
//
// A read that has to wait is held pending by a pipe that the test writes to later: a FIFO on
// Unix, a named pipe on Windows. Opening one end of a FIFO blocks until the other end is open,
// a named pipe opens at once: only the test of a stuck `fs.open` is for Unix alone.

mod pipe {
    use super::Scratch;
    use std::io::Write;
    use std::thread::JoinHandle;

    /// The end of the pipe the test writes to. Dropping it ends the pipe: a reader that waits
    /// gets the end of the file.
    #[cfg(unix)]
    pub struct End(std::fs::File);

    #[cfg(unix)]
    impl Write for End {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.0.flush()
        }
    }

    /// A file system object that a script opens with `fs.open` and whose reads wait for the
    /// test.
    pub struct Pipe {
        /// The path as a script writes it: `/` separated, valid inside a Colibri string.
        pub path: String,
        #[cfg(windows)]
        server: isize,
        /// Whether `serve` took the server end (which then closes it).
        #[cfg(windows)]
        served: std::cell::Cell<bool>,
    }

    #[cfg(unix)]
    impl Pipe {
        pub fn new(scratch: &Scratch, name: &str) -> Pipe {
            let path = scratch.file(name);
            let c = std::ffi::CString::new(path.clone()).unwrap();
            // SAFETY: `c` is a valid NUL-terminated path.
            let rc = unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
            assert_eq!(rc, 0, "mkfifo: {}", std::io::Error::last_os_error());
            Pipe { path }
        }

        /// Opens the writing end on a thread of its own (this waits until the script has opened
        /// the pipe), runs `body` with it, and ends the pipe.
        pub fn serve(&self, body: impl FnOnce(&mut End) + Send + 'static) -> JoinHandle<()> {
            let path = self.path.clone();
            std::thread::spawn(move || {
                let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
                body(&mut End(file));
            })
        }
    }

    #[cfg(windows)]
    mod sys {
        use std::ffi::c_void;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            pub fn CreateNamedPipeW(
                name: *const u16,
                open_mode: u32,
                pipe_mode: u32,
                max_instances: u32,
                out_buffer: u32,
                in_buffer: u32,
                default_timeout: u32,
                security: *const c_void,
            ) -> isize;
            pub fn ConnectNamedPipe(pipe: isize, overlapped: *mut c_void) -> i32;
            pub fn WriteFile(
                file: isize,
                buffer: *const u8,
                len: u32,
                written: *mut u32,
                overlapped: *mut c_void,
            ) -> i32;
            pub fn FlushFileBuffers(file: isize) -> i32;
            pub fn CloseHandle(handle: isize) -> i32;
        }

        pub const PIPE_ACCESS_OUTBOUND: u32 = 2;
        pub const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
        pub const INVALID_HANDLE_VALUE: isize = -1;
    }

    /// The server end of a named pipe that only the test writes to.
    #[cfg(windows)]
    pub struct End {
        handle: isize,
        wrote: bool,
    }

    #[cfg(windows)]
    impl Write for End {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let len = u32::try_from(buf.len().min(1 << 20)).unwrap();
            let mut written = 0u32;
            // SAFETY: `buf` is valid for `len` bytes and `written` for one `u32`; the handle is
            // the open server end of a pipe, not overlapped.
            let ok = unsafe {
                sys::WriteFile(
                    self.handle,
                    buf.as_ptr(),
                    len,
                    &mut written,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            self.wrote = true;
            Ok(written as usize)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[cfg(windows)]
    impl Drop for End {
        fn drop(&mut self) {
            // SAFETY: the handle is ours and is closed once. Closing the server end can drop
            // what the reader has not read yet, so wait until it has (`FlushFileBuffers` on a
            // pipe returns when the client has read everything; the tests that write read it
            // all).
            unsafe {
                if self.wrote {
                    sys::FlushFileBuffers(self.handle);
                }
                sys::CloseHandle(self.handle);
            }
        }
    }

    #[cfg(windows)]
    impl Drop for Pipe {
        fn drop(&mut self) {
            if !self.served.get() {
                // SAFETY: the handle is ours; nobody took it, so it is closed once, here.
                unsafe { sys::CloseHandle(self.server) };
            }
        }
    }

    #[cfg(windows)]
    impl Pipe {
        pub fn new(scratch: &Scratch, name: &str) -> Pipe {
            // The tests of one process run in parallel and a pipe name is global to the
            // machine: the scratch folder's name is already unique to the test and the process.
            let unique = scratch
                .0
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let name = format!("{unique}-{name}");
            let wide: Vec<u16> = format!(r"\\.\pipe\{name}")
                .encode_utf16()
                .chain(Some(0))
                .collect();
            // SAFETY: `wide` is a NUL-terminated name; the other arguments are plain values.
            let server = unsafe {
                sys::CreateNamedPipeW(
                    wide.as_ptr(),
                    // The name must be new: a clash is a loud failure, not a shared pipe.
                    sys::PIPE_ACCESS_OUTBOUND | sys::FILE_FLAG_FIRST_PIPE_INSTANCE,
                    0, // a byte pipe that waits
                    1,
                    64 * 1024,
                    64 * 1024,
                    0,
                    std::ptr::null(),
                )
            };
            assert_ne!(
                server,
                sys::INVALID_HANDLE_VALUE,
                "CreateNamedPipeW: {}",
                std::io::Error::last_os_error()
            );
            Pipe {
                path: format!("//./pipe/{name}"),
                server,
                served: std::cell::Cell::new(false),
            }
        }

        /// Waits on a thread of its own for the script to open the pipe, runs `body` with the
        /// server end, and ends the pipe.
        pub fn serve(&self, body: impl FnOnce(&mut End) + Send + 'static) -> JoinHandle<()> {
            let server = self.server;
            self.served.set(true);
            std::thread::spawn(move || {
                // Fails with "already connected" when the client was first: also fine.
                // SAFETY: the handle is the server end made by `new`, not overlapped.
                unsafe { sys::ConnectNamedPipe(server, std::ptr::null_mut()) };
                body(&mut End {
                    handle: server,
                    wrote: false,
                });
            })
        }
    }
}

mod blocking {
    use super::pipe::Pipe;
    use super::*;
    use std::io::Write;

    /// Cancelling the coroutine that waits for `fs.open` of a pipe nobody writes to ends the
    /// wait at once; the program goes on and ends while the background thread is still stuck.
    /// Unix only: opening a FIFO waits for the other end, opening a Windows named pipe does
    /// not wait for anything (the stuck reads below are the Windows counterpart).
    #[cfg(unix)]
    #[test]
    fn cancelling_a_coroutine_stuck_in_open_returns_at_once() {
        let scratch = Scratch::new("cancel-open");
        let pipe = Pipe::new(&scratch, "pipe").path;
        let (mut vm, out) = vm();
        let started = Instant::now();
        run(
            &mut vm,
            &format!(
                r#"import fs

fn stuck() {{
let _ = fs.open("{pipe}")
print("never")
}}

fn main() {{
let c = go stuck()
wait(0.1)
c.cancel()
print("cancelled {{c.done()}}")
}}
"#
            ),
        )
        .unwrap();
        assert_eq!(out.contents(), "cancelled true\n");
        assert!(started.elapsed() < Duration::from_secs(5));
        // Let the stuck thread go: a writer opens the other end.
        drop(std::fs::OpenOptions::new().write(true).open(&pipe).unwrap());
    }

    /// A read that blocks does not stop the other coroutines, and cancelling it unwinds the
    /// coroutine (its `defer` runs) without waiting for the read.
    #[test]
    fn a_blocked_read_lets_other_coroutines_run_and_can_be_cancelled() {
        let scratch = Scratch::new("cancel-read");
        let pipe = Pipe::new(&scratch, "pipe");
        let (mut vm, out) = vm();
        // Keeps the write end open (so the read blocks instead of ending), until told.
        let (release, hold) = std::sync::mpsc::channel::<()>();
        let writer = pipe.serve(move |_end| {
            let _ = hold.recv();
        });
        let pipe = pipe.path.clone();
        let started = Instant::now();
        run(
            &mut vm,
            &format!(
                r#"import fs

fn reader(f: fs.File) {{
defer print("reader unwound")
let _ = f.read_line()
print("never")
}}

fn ticker() -> int {{
let mut n = 0
while n < 20 {{
    wait(0.01)
    n += 1
}}
return n
}}

fn main() -> Result[()] {{
let f = fs.open("{pipe}")?
let r = go reader(f)
let t = go ticker()
print("ticks {{t.join()}}")
r.cancel()
print("cancelled {{r.done()}}")
return ok(())
}}
"#
            ),
        )
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
        assert_eq!(out.contents(), "ticks 20\nreader unwound\ncancelled true\n");
        assert!(started.elapsed() < Duration::from_secs(5));
        release.send(()).unwrap();
        writer.join().unwrap();
    }

    /// While one coroutine is stuck inside a read of a handle, another that uses the same
    /// handle waits its turn (its own coroutine waits, nobody else), and gets its answer once
    /// the first read is over.
    #[test]
    fn a_second_coroutine_on_a_busy_handle_waits_its_turn() {
        let scratch = Scratch::new("turns");
        let pipe = Pipe::new(&scratch, "pipe");
        let (mut vm, out) = vm();
        let writer = pipe.serve(|end| {
            std::thread::sleep(Duration::from_millis(300));
            end.write_all(b"first\nsecond\n").unwrap();
        });
        let pipe = pipe.path.clone();
        run(
            &mut vm,
            &format!(
                r#"import fs

fn next(f: fs.File, name: str) -> str {{
match f.read_line() {{
    ok(some(line)) => return "{{name}} got {{line}}"
    ok(none) => return "{{name}} got the end"
    err(e) => return e.message()
}}
}}

fn ticker() -> int {{
let mut n = 0
while n < 10 {{
    wait(0.01)
    n += 1
}}
return n
}}

fn main() -> Result[()] {{
let f = fs.open("{pipe}")?
let a = go next(f, "a")
let b = go next(f, "b")
let t = go ticker()
print("ticks {{t.join()}}")
let first = a.join()
let second = b.join()
print(first)
print(second)
return ok(())
}}
"#
            ),
        )
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
        writer.join().unwrap();
        assert_eq!(out.contents(), "ticks 10\na got first\nb got second\n");
    }

    /// A coroutine cancelled while its read waits for the turn never reads: the line that
    /// would have been its goes to the coroutine behind it.
    #[test]
    fn a_cancelled_queued_read_never_runs_and_the_ones_behind_it_do() {
        let scratch = Scratch::new("cancel-queued");
        let pipe = Pipe::new(&scratch, "pipe");
        let (mut vm, out) = vm();
        // The data is written only after the program says it has cancelled `x`, so the result
        // does not depend on how fast the program gets there. (A read that has had its turn
        // before the cancel takes its line, and the cancel comes too late for it.)
        let marker = scratch.file("cancelled");
        let marker_path = std::path::PathBuf::from(&marker);
        let writer = pipe.serve(move |end| {
            let waited = Instant::now();
            while !marker_path.exists() {
                assert!(
                    waited.elapsed() < Duration::from_secs(60),
                    "the program never cancelled x"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            end.write_all(b"first\nsecond\nthird\n").unwrap();
        });
        let pipe = pipe.path.clone();
        run(
            &mut vm,
            &format!(
                r#"import fs

fn next(f: fs.File, name: str) -> str {{
match f.read_line() {{
    ok(some(line)) => return "{{name}} got {{line}}"
    ok(none) => return "{{name}} got the end"
    err(e) => return e.message()
}}
}}

fn main() -> Result[()] {{
let f = fs.open("{pipe}")?
// `wait` yields, so each coroutine starts and takes its place in the queue of the handle
// before the next one is made: the queue is a, x, y whatever the time each wait takes.
let a = go next(f, "a")
wait(0.01)
let x = go next(f, "x")
wait(0.01)
let y = go next(f, "y")
wait(0.01)
x.cancel()
fs.write("{marker}", "done")?
print(a.join())
print(y.join())
print("main got {{f.read_line()?}}")
return ok(())
}}
"#
            ),
        )
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
        writer.join().unwrap();
        assert_eq!(
            out.contents(),
            "a got first\ny got second\nmain got some(\"third\")\n"
        );
    }

    /// The program ends while a read is stuck and other operations wait behind it: nothing
    /// hangs on the way out.
    #[test]
    fn ending_the_program_with_queued_operations_does_not_hang() {
        let scratch = Scratch::new("end-queued");
        let pipe = Pipe::new(&scratch, "pipe");
        // Keeps the write end open, so the reads block instead of ending, until told.
        let (release, hold) = std::sync::mpsc::channel::<()>();
        let writer = pipe.serve(move |_end| {
            let _ = hold.recv();
        });
        let pipe = pipe.path.clone();
        let started = Instant::now();
        {
            let (mut vm, out) = vm();
            run(
                &mut vm,
                &format!(
                    r#"import fs

fn next(f: fs.File) {{
let _ = f.read_line()
}}

fn main() -> Result[()] {{
let f = fs.open("{pipe}")?
let a = go next(f)
let b = go next(f)
let c = go next(f)
wait(0.1)
print("leaving")
return ok(())
}}
"#
                ),
            )
            .unwrap_or_else(|e| panic!("{}", e.render(false)));
            assert_eq!(out.contents(), "leaving\n");
        }
        assert!(started.elapsed() < Duration::from_secs(5));
        release.send(()).unwrap();
        writer.join().unwrap();
    }
}

/// Operations on one handle are served in the order the script issued them, whatever their size
/// and however the threads are scheduled.
mod order {
    use super::*;

    /// A big write issued first and a small one issued second: the small one never lands first.
    /// Repeated, because the old failure depended on thread timing.
    #[test]
    fn a_small_write_never_overtakes_a_big_one_issued_before_it() {
        let scratch = Scratch::new("order-two");
        let file = scratch.file("order.txt");
        let (mut vm, out) = vm();
        run(
            &mut vm,
            &format!(
                r#"import fs

fn big(f: fs.File, data: Bytes) {{
f.write_bytes(data).expect("big")
}}

fn small(f: fs.File) {{
f.write("B").expect("small")
}}

fn main() -> Result[()] {{
let builder = BytesBuilder()
for _ in 0..70000 {{ builder.push(65) }}
let data = builder.to_bytes()
let mut wrong = 0
for _ in 0..200 {{
    let f = fs.create("{file}")?
    let a = go big(f, data)
    let b = go small(f)
    a.join()
    b.join()
    f.close()?
    let back = fs.read_bytes("{file}")?
    if back.len() != 70001 || back[0] != 65 || back[70000] != 66 {{
        wrong += 1
    }}
}}
print("out of order: {{wrong}}")
return ok(())
}}
"#
            ),
        )
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
        assert_eq!(out.contents(), "out of order: 0\n");
    }

    /// Three coroutines and the main fiber write pieces of different sizes: the file holds them
    /// in the order of the calls.
    #[test]
    fn writes_of_different_sizes_land_in_the_order_they_were_issued() {
        let scratch = Scratch::new("order-many");
        let file = scratch.file("many.txt");
        let (mut vm, out) = vm();
        run(
            &mut vm,
            &format!(
                r#"import fs

fn piece(byte: u8, n: int) -> Bytes {{
let builder = BytesBuilder()
for _ in 0..n {{ builder.push(byte) }}
return builder.to_bytes()
}}

fn put(f: fs.File, data: Bytes) {{
f.write_bytes(data).expect("put")
}}

fn main() -> Result[()] {{
let a = piece(65, 150000)
let b = piece(66, 3)
let c = piece(67, 90000)
let mut wrong = 0
for _ in 0..40 {{
    let f = fs.create("{file}")?
    let x = go put(f, a)
    let y = go put(f, b)
    let z = go put(f, c)
    f.write("D")?
    x.join()
    y.join()
    z.join()
    f.close()?
    let back = fs.read_bytes("{file}")?
    if back != a + b + c + "D".to_bytes() {{
        wrong += 1
    }}
}}
print("wrong files: {{wrong}}")
return ok(())
}}
"#
            ),
        )
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
        assert_eq!(out.contents(), "wrong files: 0\n");
    }

    /// `close()` issued behind a big write takes its turn: the write is in the file, and a
    /// later use of the handle says it is closed.
    #[test]
    fn close_waits_for_the_writes_issued_before_it() {
        let scratch = Scratch::new("order-close");
        let file = scratch.file("close.txt");
        let (mut vm, out) = vm();
        run(
            &mut vm,
            &format!(
                r#"import fs

fn put(f: fs.File, data: Bytes) {{
f.write_bytes(data).expect("put")
}}

fn main() -> Result[()] {{
let builder = BytesBuilder()
for _ in 0..200000 {{ builder.push(65) }}
let f = fs.create("{file}")?
let w = go put(f, builder.to_bytes())
f.close()?
print("size {{fs.stat("{file}")?.size}}")
w.join()
print(f.write("x"))
return ok(())
}}
"#
            ),
        )
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
        assert!(
            out.contents().starts_with("size 200000\nerr("),
            "{}",
            out.contents()
        );
    }

    /// `flush` on a handle opened for reading has nothing to push and is fine.
    #[test]
    fn flush_on_a_handle_opened_for_reading_does_nothing() {
        let scratch = Scratch::new("flush-reader");
        let file = scratch.file("r.txt");
        std::fs::write(&file, "one\ntwo\n").unwrap();
        let (mut vm, out) = vm();
        run(
            &mut vm,
            &format!(
                r#"import fs

fn main() -> Result[()] {{
let f = fs.open("{file}")?
f.flush()?
print(f.read_line()?)
return ok(())
}}
"#
            ),
        )
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
        assert_eq!(out.contents(), "some(\"one\")\n");
    }
}

/// A `Drop` hook cannot suspend, so its call blocks the interpreter thread, which is the shape
/// that deadlocks a `net.Conn` read behind a coroutine's read (see `tests/net.rs`). A file does
/// not: the ticket of an operation is dropped on its background thread, so the hook's read
/// waits for the coroutine's one to finish there, and does not need the coroutine to resume.
/// The program runs on a thread with a time bound, so a hang fails the test.
///
/// The coroutine's read is held pending by a pipe, and the data is written only after the hook
/// has said (through a marker file, written by the hook itself, where the script cannot yield)
/// that it is running. So the coroutine's read is in flight when the hook reads, and cannot
/// finish and resume before the hook has printed: the order of the lines is fixed.
#[test]
fn a_drop_hook_reads_a_handle_while_a_coroutine_reads_it_without_a_hang() {
    let scratch = Scratch::new("drophook");
    let pipe = pipe::Pipe::new(&scratch, "pipe");
    let marker = scratch.file("hook-running");
    let marker_path = std::path::PathBuf::from(&marker);
    let writer = pipe.serve(move |end| {
        use std::io::Write;
        let waited = Instant::now();
        while !marker_path.exists() {
            assert!(
                waited.elapsed() < Duration::from_secs(20),
                "the drop hook never ran"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        end.write_all(b"one\ntwo\n").unwrap();
    });
    let path = pipe.path.clone();
    let source = format!(
        r#"import fs

class Guard {{ file: fs.File }}

impl Drop for Guard {{
fn drop(self) {{
    let _ = fs.write("{marker}", "running")
    print("drop hook reads: {{self.file.read_line()}}")
}}
}}

fn reader(f: fs.File) {{
print("coroutine reads: {{f.read_line()}}")
}}

fn main() -> Result[()] {{
let f = fs.open("{path}")?
let r = go reader(f)
// `wait` yields, so the coroutine has started its read, which cannot finish yet.
wait(0.01)
let mut g: Option[Guard] = some(Guard {{ file: f }})
g = none
r.join()
print("done")
return ok(())
}}
"#
    );
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (mut vm, out) = vm();
        let result = run(&mut vm, &source).map(|()| out.contents());
        let _ = tx.send(result.map_err(|e| e.to_string()));
    });
    let out = match rx.recv_timeout(Duration::from_secs(30)) {
        Ok(Ok(text)) => text,
        Ok(Err(e)) => panic!("{e}"),
        Err(_) => panic!("the program did not finish within 30 s: it hangs"),
    };
    writer.join().unwrap();
    // The coroutine's read was called first, so it has the first line; the hook has the second,
    // and prints first because the coroutine cannot resume while the hook blocks the thread.
    assert_eq!(
        out,
        "drop hook reads: ok(some(\"two\"))\ncoroutine reads: ok(some(\"one\"))\ndone\n"
    );
}

/// The program's budget of background operations (`max_background_operations`) and the line of
/// a handle: an operation that is refused releases its place, so the ones after it run.
mod budget {
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::{Arc, Condvar, Mutex};

    use super::*;

    /// Registers `bg_wait()` (a background operation that holds its slot until `bg_open()`, or
    /// half a minute), `bg_started()` and `bg_open()`.
    fn register_gate(vm: &mut colibri::Vm) {
        let open = Arc::new((Mutex::new(false), Condvar::new()));
        let started = Arc::new(AtomicI64::new(0));
        let (o, s) = (Arc::clone(&open), Arc::clone(&started));
        vm.register_fn("bg_wait", move |cx: &mut colibri::Ctx| -> i64 {
            let (o, s) = (Arc::clone(&o), Arc::clone(&s));
            cx.run_async(move || {
                s.fetch_add(1, Ordering::SeqCst);
                let guard = o.0.lock().unwrap();
                let (guard, _) =
                    o.1.wait_timeout_while(guard, Duration::from_secs(30), |open| !*open)
                        .unwrap();
                if *guard { 1 } else { -1 }
            })
        })
        .unwrap();
        vm.register_fn("bg_started", move || started.load(Ordering::SeqCst))
            .unwrap();
        vm.register_fn("bg_open", move || {
            *open.0.lock().unwrap() = true;
            open.1.notify_all();
        })
        .unwrap();
    }

    #[test]
    fn a_refused_file_operation_does_not_stall_the_handle() {
        let scratch = Scratch::new("budget");
        let path = scratch.file("data.txt");
        std::fs::write(&path, "one\ntwo\n").unwrap();
        let source = format!(
            r#"import fs

fn hold() -> int => bg_wait()
fn ask(f: fs.File) -> Result[int] => f.position()

fn main() -> Result[()] {{
    let f = fs.open("{path}")?
    let h = go hold()
    while bg_started() < 1 {{
        wait(0.001)
    }}
    let c = go ask(f)
    match c.join_result() {{
        ok(_) => print("not refused"),
        err(e) => print("refused: {{e.message()}}"),
    }}
    bg_open()
    h.join()
    // The refused call had the first place in the handle's line: this one is behind it.
    print("position {{f.position()?}}")
    print("line {{f.read_line()?}}")
    return ok(())
}}
"#
        );
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let out = colibri::SharedBuffer::new();
            let mut vm = colibri::Vm::builder()
                .stdout(Box::new(out.clone()))
                .allow(colibri::Cap::Fs)
                .max_background_operations(1)
                .build();
            colibri_std::install(&mut vm).expect("installs");
            register_gate(&mut vm);
            let result = run(&mut vm, &source).map(|()| out.contents());
            let _ = tx.send(result.map_err(|e| e.to_string()));
        });
        let out = match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(Ok(text)) => text,
            Ok(Err(e)) => panic!("{e}"),
            Err(_) => panic!("the program did not finish within 60 s: the handle is stalled"),
        };
        let mut lines = out.lines();
        let refused = lines.next().unwrap_or("");
        assert!(
            refused.starts_with("refused: ") && refused.contains("1 background operation"),
            "{out}"
        );
        assert_eq!(
            lines.collect::<Vec<_>>(),
            ["position 0", "line some(\"one\")"],
            "{out}"
        );
    }
}

#[test]
fn file_len_and_seek_end_work_on_open_handles() {
    let scratch = Scratch::new("len-seek-end");
    let path = scratch.file("data.bin");
    let append_path = scratch.file("append.bin");
    let (mut vm, out) = vm();
    run(
        &mut vm,
        &format!(
            r#"import fs

fn main() -> Result[()] {{
    let w = fs.create("{path}")?
    w.write("hello world")?
    // Buffered write is reflected in len() before close.
    print("writer len: {{w.len()?}}")
    let end_pos = w.seek_end(-5)?
    print("writer seek_end(-5): {{end_pos}}")
    w.write("COLIB")?
    print("writer len after: {{w.len()?}}")
    w.close()?

    let r = fs.open("{path}")?
    print("reader len: {{r.len()?}}")
    let p1 = r.seek_end(-5)?
    print("reader seek_end(-5): {{p1}}")
    print("tail: {{r.read_all()?.to_str()?}}")
    let p2 = r.seek_end(0)?
    print("reader seek_end(0): {{p2}}")
    print("seek_end before start err: {{r.seek_end(-100).is_err()}}")
    r.close()?

    let closed_len = r.len().err().expect("closed")
    print("closed len: {{closed_len.as[fs.Error]().expect(\"fs\") == fs.Error.Closed}}")
    let closed_seek = r.seek_end(0).err().expect("closed")
    print("closed seek_end: {{closed_seek.as[fs.Error]().expect(\"fs\") == fs.Error.Closed}}")

    let a = fs.open_append("{append_path}")?
    defer a.close()
    a.write("abc")?
    print("append len: {{a.len()?}}")
    let app_seek = a.seek_end(0).err().expect("wrong mode")
    print("append seek_end: {{app_seek.as[fs.Error]().expect(\"fs\") == fs.Error.WrongMode}}")
    return ok(())
}}
"#
        ),
    )
    .unwrap_or_else(|e| panic!("{}", e.render(false)));
    assert_eq!(
        out.contents(),
        "writer len: 11\n\
         writer seek_end(-5): 6\n\
         writer len after: 11\n\
         reader len: 11\n\
         reader seek_end(-5): 6\n\
         tail: COLIB\n\
         reader seek_end(0): 11\n\
         seek_end before start err: true\n\
         closed len: true\n\
         closed seek_end: true\n\
         append len: 3\n\
         append seek_end: true\n"
    );
}

