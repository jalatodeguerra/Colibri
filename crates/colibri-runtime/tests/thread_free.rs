//! `VmBuilder::thread_free()`: a `Vm` that runs on the calling thread only. Everything that needs
//! another thread, or would block this one, is refused with a Colibri panic that says the `Vm` is
//! thread-free; the `Vm` stays usable, and a plain `Vm` runs the same programs.
//!
//! No test waits on a clock: a refusal that did not happen would show as a hang only for `wait`
//! (a tenth of a second at most) and as a different message everywhere else.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use colibri::{Ctx, Error, Incomplete, SharedBuffer, StrChannel, Vm};
use colibri_runtime as colibri;

const MARK: &str = "this `Vm` is thread-free";

fn thread_free_vm() -> (Vm, SharedBuffer) {
    let out = SharedBuffer::new();
    let mut vm = Vm::builder()
        .thread_free()
        .stdout(Box::new(out.clone()))
        .build();
    register(&mut vm);
    (vm, out)
}

fn plain_vm() -> (Vm, SharedBuffer) {
    let out = SharedBuffer::new();
    let mut vm = Vm::builder().stdout(Box::new(out.clone())).build();
    register(&mut vm);
    (vm, out)
}

fn register(vm: &mut Vm) {
    // A channel made by the host and handed to the program.
    vm.register_fn("host_channel", || -> StrChannel { StrChannel::new(1) })
        .unwrap();
    // Work on another thread, as `process` and `fs` do it.
    vm.register_fn("host_async", |cx: &mut Ctx| -> i64 {
        cx.run_async(|| 41 + 1)
    })
    .unwrap();
    vm.register_fn("host_async_background", |cx: &mut Ctx| -> i64 {
        cx.run_async_background(|| 7)
    })
    .unwrap();
    vm.register_fn("host_async_cancellable", |cx: &mut Ctx| -> i64 {
        cx.run_async_cancellable(|_| 9)
    })
    .unwrap();
}

const PROGRAM: &str = r#"
fn work() -> int => 5
fn fine() -> int => 1
fn use_go() -> int {
    let c = go work()
    return c.join()
}
fn use_task() -> int {
    let t = task.run(fn() => 3)
    return t.join().expect("task")
}
fn use_wait() -> int {
    wait(0.05)
    return 0
}
fn use_wait_until() -> int {
    wait_until(fn() => true)
    return 0
}
fn use_channel() -> int {
    let c = Channel[int](capacity: 1)
    c.send(4)
    return c.recv() or 0
}
fn use_shared() -> int {
    let s = Shared([1, 2, 3])
    return s.get().len()
}
fn use_mutex() -> int {
    let m = Mutex(0)
    m.with(fn(x: int) => x + 1)
    return 1
}
fn use_host_channel() -> int {
    let _c = host_channel()
    print("got a channel")
    return 0
}
fn use_host_async() -> int => host_async()
fn use_host_async_background() -> int => host_async_background()
fn use_host_async_cancellable() -> int => host_async_cancellable()
"#;

fn call_err(vm: &mut Vm, name: &str) -> String {
    let f = vm.get_fn::<(), i64>(name).unwrap();
    f.call(vm, ()).expect_err(name).render(false)
}

fn load(vm: &mut Vm) {
    vm.load_source("a.colibri", PROGRAM).unwrap();
}

/// Every refusal names what was refused and says the `Vm` is thread-free.
#[test]
fn what_needs_a_thread_is_refused_with_a_message_that_says_so() {
    let (mut vm, _) = thread_free_vm();
    load(&mut vm);
    for (name, what) in [
        ("use_go", "`go`"),
        ("use_task", "`task.run`"),
        ("use_wait", "`wait`"),
        ("use_wait_until", "`wait_until`"),
        ("use_channel", "`Channel`"),
        ("use_shared", "`Shared`"),
        ("use_mutex", "`Mutex`"),
        ("use_host_channel", "`Channel`"),
    ] {
        let text = call_err(&mut vm, name);
        assert!(text.contains(what), "{name}: {text}");
        assert!(text.contains(MARK), "{name}: {text}");
    }
}

/// A refusal is a Colibri panic: the `Vm` goes on, and what is allowed still works.
#[test]
fn the_vm_stays_usable_after_every_refusal() {
    let (mut vm, out) = thread_free_vm();
    load(&mut vm);
    for name in [
        "use_go",
        "use_task",
        "use_wait",
        "use_wait_until",
        "use_channel",
        "use_shared",
        "use_mutex",
        "use_host_channel",
    ] {
        call_err(&mut vm, name);
        let ok = vm.get_fn::<(), i64>("fine").unwrap();
        assert_eq!(ok.call(&mut vm, ()).unwrap(), 1, "after {name}");
    }
    assert_eq!(out.contents(), "");
}

/// Background operations: the pool starts no thread, and says so.
#[test]
fn background_operations_are_refused_without_starting_a_thread() {
    let (mut vm, _) = thread_free_vm();
    load(&mut vm);
    for name in [
        "use_host_async",
        "use_host_async_background",
        "use_host_async_cancellable",
    ] {
        let text = call_err(&mut vm, name);
        assert!(text.contains("no threads here"), "{name}: {text}");
    }
}

/// The same program is fine in a plain `Vm`: only the mode refuses.
#[test]
fn a_plain_vm_runs_the_same_calls() {
    let (mut vm, _) = plain_vm();
    load(&mut vm);
    for (name, want) in [
        ("use_go", 5),
        ("use_task", 3),
        ("use_channel", 4),
        ("use_shared", 3),
        ("use_mutex", 1),
        ("use_host_async", 42),
        ("use_host_async_background", 7),
        ("use_host_async_cancellable", 9),
    ] {
        let f = vm.get_fn::<(), i64>(name).unwrap();
        assert_eq!(f.call(&mut vm, ()).unwrap(), want, "{name}");
    }
    assert!(!vm.is_thread_free());
}

/// `go` at the top level of the program stops its load, as in any program that runs it.
#[test]
fn a_top_level_go_fails_the_load_with_the_refusal() {
    let (mut vm, _) = thread_free_vm();
    let err = vm
        .load_source("a.colibri", "fn work() {\n}\nlet c = go work()\n")
        .expect_err("`go` in a thread-free Vm");
    let text = err.render(false);
    assert!(text.contains("`go`") && text.contains(MARK), "{text}");
}

/// The host-side entry points of the scheduler are refused with their own error.
#[test]
fn the_host_methods_that_run_the_scheduler_are_refused() {
    let (mut vm, _) = thread_free_vm();
    vm.load_source("a.colibri", "fn main() {\n}\n").unwrap();
    assert!(vm.is_thread_free());
    vm.run_main().unwrap();
    let mut fs = colibri::MemoryFs::new();
    fs.insert("main.colibri", "print(1)\n");
    for (result, what) in [
        (vm.tick(0.1), "Vm::tick"),
        (vm.start_entry(), "Vm::start_entry"),
        (vm.run_event_loop(), "Vm::run_event_loop"),
        (vm.run_event_loop_polling(0.01), "Vm::run_event_loop"),
        (
            vm.run_event_loop_watching(0.01, 0.1, |_| Ok(())),
            "Vm::run_event_loop_watching",
        ),
        (
            vm.run_main_loop(|_| panic!("the driver of a thread-free Vm ran")),
            "Vm::run_main_loop",
        ),
        // A deferred entry could only be started by `start_entry`: refused before the load.
        (
            vm.load_from_deferred(&fs, colibri::Entry::File(Path::new("main.colibri"))),
            "Vm::load_from_deferred",
        ),
    ] {
        match result {
            Err(Error::ThreadFree { what: got }) => assert_eq!(got, what),
            other => panic!("{what}: {other:?}"),
        }
    }
    // The message of the error names the method.
    let text = vm.tick(0.1).unwrap_err().to_string();
    assert!(
        text.contains("Vm::tick") && text.contains("thread-free"),
        "{text}"
    );
    // The same calls are fine on a plain Vm.
    let (mut plain, _) = plain_vm();
    plain.load_source("a.colibri", "fn main() {\n}\n").unwrap();
    plain.run_main().unwrap();
    plain.tick(0.1).unwrap();
    plain.run_event_loop().unwrap();
    plain.run_main_loop(|_| Ok(())).unwrap();
    // The refused deferred load left the program that was there.
    assert!(vm.quiescence().is_quiescent(), "{:?}", vm.quiescence());
}

/// `Shared(x)` and `Mutex(x)` are refused before their value is copied: the copy runs on a walk
/// stack that the thread keeps in a thread-local with a destructor, which a thread-free `Vm`
/// must never take. Each half runs on a fresh thread, whose pool starts empty.
#[test]
fn a_refused_shared_or_mutex_takes_no_walk_stack() {
    std::thread::spawn(|| {
        let (mut vm, _) = thread_free_vm();
        load(&mut vm);
        for name in ["use_shared", "use_mutex"] {
            let text = call_err(&mut vm, name);
            assert!(text.contains(MARK), "{name}: {text}");
            assert_eq!(
                colibri_vm::walk_stacks_pooled(),
                0,
                "{name}: the refusal came after a walk"
            );
        }
    })
    .join()
    .unwrap();
    // The probe sees a walk where a used walk stack is kept for the next one (Unix; Windows
    // keeps only small stacks).
    #[cfg(unix)]
    std::thread::spawn(|| {
        let (mut vm, _) = plain_vm();
        load(&mut vm);
        let f = vm.get_fn::<(), i64>("use_shared").unwrap();
        assert_eq!(f.call(&mut vm, ()).unwrap(), 3);
        assert!(colibri_vm::walk_stacks_pooled() > 0);
    })
    .join()
    .unwrap();
}

/// A host function that waits for an operation another thread completes (as the feeds and the
/// poller of `colibri_std` do) does not wait in a thread-free `Vm`: the wait is refused with
/// `no threads here` and the operation is cancelled, so its hooks run. An operation that `start`
/// completed at once is no wait, and gives its value.
#[test]
fn a_wait_for_another_thread_is_refused_and_the_operation_cancelled() {
    let (open, gate) = mpsc::channel::<()>();
    let gate = Arc::new(Mutex::new(gate));
    let cancelled = Arc::new(AtomicBool::new(false));
    let (done, finished) = mpsc::channel::<()>();
    let (mut vm, _) = thread_free_vm();
    {
        let cancelled = Arc::clone(&cancelled);
        vm.register_fn("host_completion", move |cx: &mut Ctx, now: bool| -> i64 {
            let gate = Arc::clone(&gate);
            let cancelled = Arc::clone(&cancelled);
            let done = done.clone();
            let outcome = cx.try_await_completion::<i64>(move |completer| {
                if now {
                    completer.complete(6);
                    return Ok(());
                }
                completer
                    .token()
                    .on_cancel(move || cancelled.store(true, Ordering::SeqCst));
                std::thread::spawn(move || {
                    // The test opens the gate after the call. A wait that was not refused
                    // would block the call until the gate gives up, and then see 5.
                    let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(30));
                    completer.complete(5);
                    let _ = done.send(());
                });
                Ok(())
            });
            match outcome {
                Ok(n) => n,
                Err(Incomplete::NotStarted(m) | Incomplete::Dropped(m)) => cx.raise(m),
            }
        })
        .unwrap();
    }
    vm.load_source(
        "a.colibri",
        "fn held() -> int => host_completion(false)\nfn now() -> int => host_completion(true)\n",
    )
    .unwrap();
    let text = call_err(&mut vm, "held");
    assert!(text.contains("no threads here"), "{text}");
    assert!(
        cancelled.load(Ordering::SeqCst),
        "the refused operation was cancelled"
    );
    assert!(vm.quiescence().is_quiescent(), "{:?}", vm.quiescence());
    let now = vm.get_fn::<(), i64>("now").unwrap();
    assert_eq!(now.call(&mut vm, ()).unwrap(), 6);
    // The other thread completes into the cancelled operation: nothing reaches the `Vm`.
    open.send(()).unwrap();
    finished.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(now.call(&mut vm, ()).unwrap(), 6);
    assert!(vm.quiescence().is_quiescent(), "{:?}", vm.quiescence());
}

/// What the mode leaves alone: ordinary programs, output, classes, maps, closures, `defer`.
#[test]
fn ordinary_programs_run_as_always() {
    let (mut vm, out) = thread_free_vm();
    vm.load_source(
        "a.colibri",
        r#"
class Counter {
    n: int
}
fn run() -> int {
    let mut m: Map[str, int] = {:}
    m["a"] = 1
    let c = Counter { n: 2 }
    defer print("deferred")
    let add = fn(x: int) => x + c.n + m["a"]
    print("sum {add(3)}")
    return add(4)
}
"#,
    )
    .unwrap();
    let f = vm.get_fn::<(), i64>("run").unwrap();
    assert_eq!(f.call(&mut vm, ()).unwrap(), 7);
    assert_eq!(out.contents(), "sum 6\ndeferred\n");
}
