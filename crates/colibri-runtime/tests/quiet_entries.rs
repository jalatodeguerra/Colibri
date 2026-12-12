//! Quiet entries: an entry from the host that wrote nothing does not flush the output writer
//! (no call into it at all, so no lock and no system call), and an entry that wrote something
//! flushes it once, whichever way the text was written: the `print` operation (an `int`, a
//! `str`, anything else that is shown) or a host function's `Ctx::write_stdout`.
//!
//! Nothing here reads a clock: the writers count their calls.

use std::cell::RefCell;
use std::io::{self, Write};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use colibri::{Ctx, NullWriter, SharedBuffer, Vm};
use colibri_runtime as colibri;

/// What a writer was asked to do, and what a reader of the stream could see: text that was
/// written becomes visible only when the writer is flushed, like a buffered stream.
#[derive(Default)]
struct Counts {
    writes: usize,
    flushes: usize,
    pending: Vec<u8>,
    visible: Vec<u8>,
}

#[derive(Clone, Default)]
struct Counting(Rc<RefCell<Counts>>);

impl Counting {
    fn writes(&self) -> usize {
        self.0.borrow().writes
    }
    fn flushes(&self) -> usize {
        self.0.borrow().flushes
    }
    fn visible(&self) -> String {
        String::from_utf8_lossy(&self.0.borrow().visible).into_owned()
    }
    fn reset(&self) {
        let mut c = self.0.borrow_mut();
        c.writes = 0;
        c.flushes = 0;
    }
}

impl Write for Counting {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut c = self.0.borrow_mut();
        c.writes += 1;
        c.pending.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        let mut c = self.0.borrow_mut();
        c.flushes += 1;
        let pending = std::mem::take(&mut c.pending);
        c.visible.extend_from_slice(&pending);
        Ok(())
    }
}

const PROGRAM: &str = r#"
struct P {
    x: int
}
fn quiet(x: int) -> int => x + 1
fn say() {
    print("hi")
}
fn say_int() {
    print(7)
}
fn say_shown() {
    print(P { x: 3 })
}
fn say_host() {
    host_say("host")
}
fn say_twice() {
    print("a")
    print("b")
}
"#;

/// Registers `host_say`, loads [`PROGRAM`].
fn load_program(vm: &mut Vm) {
    vm.register_fn("host_say", |cx: &mut Ctx, text: String| {
        cx.write_stdout(&text);
        cx.write_stdout("\n");
    })
    .unwrap();
    vm.load_source("a.colibri", PROGRAM).unwrap();
}

fn counting_vm() -> (Vm, Counting) {
    let out = Counting::default();
    let mut vm = Vm::builder().stdout(Box::new(out.clone())).build();
    load_program(&mut vm);
    out.reset();
    (vm, out)
}

#[test]
fn entries_that_print_nothing_never_touch_the_writer() {
    let (mut vm, out) = counting_vm();
    let quiet = vm.get_fn::<(i64,), i64>("quiet").unwrap();
    for i in 0..1000 {
        assert_eq!(quiet.call(&mut vm, (i,)).unwrap(), i + 1);
    }
    assert_eq!((out.writes(), out.flushes()), (0, 0));
}

#[test]
fn an_entry_that_prints_flushes_once_and_the_text_is_visible_when_it_returns() {
    for (name, text) in [
        ("say", "hi\n"),
        ("say_int", "7\n"),
        ("say_shown", "P { x: 3 }\n"),
        ("say_host", "host\n"),
        ("say_twice", "a\nb\n"),
    ] {
        let (mut vm, out) = counting_vm();
        let f = vm.get_fn::<(), ()>(name).unwrap();
        f.call(&mut vm, ()).unwrap();
        assert_eq!(out.visible(), text, "{name}: the text reached the reader");
        assert_eq!(out.flushes(), 1, "{name}: one flush for the entry");
        // The next entry wrote nothing: it does not flush again.
        let quiet = vm.get_fn::<(i64,), i64>("quiet").unwrap();
        quiet.call(&mut vm, (1,)).unwrap();
        assert_eq!(out.flushes(), 1, "{name}: a quiet entry after it adds none");
        // Another print entry flushes again, once.
        f.call(&mut vm, ()).unwrap();
        assert_eq!(
            out.flushes(),
            2,
            "{name}: and the next printing entry one more"
        );
        assert_eq!(out.visible(), format!("{text}{text}"));
    }
}

#[test]
fn output_and_flushes_stay_in_order_between_quiet_and_printing_entries() {
    let (mut vm, out) = counting_vm();
    let say = vm.get_fn::<(), ()>("say").unwrap();
    let quiet = vm.get_fn::<(i64,), i64>("quiet").unwrap();
    let say_int = vm.get_fn::<(), ()>("say_int").unwrap();
    quiet.call(&mut vm, (1,)).unwrap();
    say.call(&mut vm, ()).unwrap();
    quiet.call(&mut vm, (1,)).unwrap();
    say_int.call(&mut vm, ()).unwrap();
    quiet.call(&mut vm, (1,)).unwrap();
    assert_eq!(out.visible(), "hi\n7\n");
    assert_eq!(out.flushes(), 2);
}

#[test]
fn a_flush_a_host_function_asks_for_goes_through_and_is_not_repeated() {
    let out = Counting::default();
    let mut vm = Vm::builder().stdout(Box::new(out.clone())).build();
    vm.register_fn("held", |cx: &mut Ctx| {
        cx.write_stdout("partial");
        cx.flush_stdout();
    })
    .unwrap();
    vm.load_source("a.colibri", "fn go_held() {\n    held()\n}\n")
        .unwrap();
    out.reset();
    let f = vm.get_fn::<(), ()>("go_held").unwrap();
    f.call(&mut vm, ()).unwrap();
    assert_eq!(out.visible(), "partial");
    // The flush inside the call, and none at the end of the entry: nothing was written since.
    assert_eq!(out.flushes(), 1);
}

/// The writer of `stdout_shared` is locked and flushed by every flush of a `LineWriter`: a quiet
/// entry must not reach it, and a printing one flushes it once.
#[test]
fn a_shared_writer_is_not_locked_or_flushed_by_quiet_entries() {
    #[derive(Default)]
    struct Inner {
        flushes: usize,
        bytes: Vec<u8>,
    }
    struct Shared(Arc<Mutex<Inner>>);
    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().bytes.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            self.0.lock().unwrap().flushes += 1;
            Ok(())
        }
    }
    let inner = Arc::new(Mutex::new(Inner::default()));
    let mut vm = Vm::builder()
        .stdout_shared(Box::new(Shared(Arc::clone(&inner))))
        .build();
    load_program(&mut vm);
    let flushes = || inner.lock().unwrap().flushes;
    let base = flushes();
    let quiet = vm.get_fn::<(i64,), i64>("quiet").unwrap();
    for i in 0..100 {
        quiet.call(&mut vm, (i,)).unwrap();
    }
    assert_eq!(
        flushes(),
        base,
        "quiet entries do not reach the shared writer"
    );
    let say = vm.get_fn::<(), ()>("say").unwrap();
    say.call(&mut vm, ()).unwrap();
    assert_eq!(flushes(), base + 1);
    assert_eq!(inner.lock().unwrap().bytes, b"hi\n");
}

#[test]
fn the_null_writer_takes_everything_and_the_program_runs_on() {
    let mut vm = Vm::builder().stdout_null().build();
    load_program(&mut vm);
    let say = vm.get_fn::<(), ()>("say").unwrap();
    for _ in 0..10 {
        say.call(&mut vm, ()).unwrap();
    }
    let mut w = NullWriter;
    assert_eq!(w.write(b"abc").unwrap(), 3);
    w.write_all(b"abc").unwrap();
    w.flush().unwrap();
}

#[test]
fn the_last_output_setting_wins() {
    let buf = SharedBuffer::new();
    let mut vm = Vm::builder()
        .stdout_null()
        .stdout(Box::new(buf.clone()))
        .build();
    vm.load_source("a.colibri", "print(\"to the buffer\")")
        .unwrap();
    assert_eq!(buf.contents(), "to the buffer\n");

    let buf = SharedBuffer::new();
    let mut vm = Vm::builder()
        .stdout(Box::new(buf.clone()))
        .stdout_null()
        .build();
    vm.load_source("a.colibri", "print(\"nowhere\")").unwrap();
    assert_eq!(buf.contents(), "");
}
