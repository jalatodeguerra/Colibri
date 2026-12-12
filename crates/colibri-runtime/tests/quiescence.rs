//! `Vm::quiescence()`: what ties a `Vm` to its thread or to a call that is not over, one test per
//! field. Nothing here reads a clock: operations wait on gates the test opens, and a gate that is
//! never opened gives up after half a minute so that a bug fails the test instead of hanging it.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use colibri::{Callback, Ctx, HostType, TypeBuilder, Vm};
use colibri_runtime as colibri;

fn vm() -> Vm {
    Vm::builder().stdout_null().build()
}

#[test]
fn a_vm_with_no_program_says_so_and_nothing_else() {
    let vm = vm();
    let q = vm.quiescence();
    assert!(q.not_loaded);
    assert!(!q.is_quiescent());
    // Only that: clearing it leaves a quiescent report.
    let mut cleared = q.clone();
    cleared.not_loaded = false;
    assert!(cleared.is_quiescent(), "{q:?}");
}

#[test]
fn an_idle_vm_with_a_program_is_quiescent() {
    let mut vm = vm();
    vm.load_source("a.colibri", "fn f() -> int => 1\n").unwrap();
    assert!(vm.quiescence().is_quiescent(), "{:?}", vm.quiescence());
    let f = vm.get_fn::<(), i64>("f").unwrap();
    f.call(&mut vm, ()).unwrap();
    assert!(vm.quiescence().is_quiescent());
    // After `main` too.
    let mut vm = self::vm();
    vm.load_source("a.colibri", "fn main() {\n}\n").unwrap();
    vm.run_main().unwrap();
    assert!(vm.quiescence().is_quiescent());
}

#[test]
fn coroutines_and_timers_are_counted_until_they_end() {
    let mut vm = vm();
    vm.load_source(
        "a.colibri",
        r#"
let mut flag = false
fn sleeper() {
    wait(10.0)
}
fn poller() {
    wait_until(fn() => flag)
}
fn main() {
    let _a = go sleeper()
    let _b = go sleeper()
    let _c = go poller()
}
fn raise_flag() {
    flag = true
}
"#,
    )
    .unwrap();
    vm.run_main().unwrap();
    let q = vm.quiescence();
    assert_eq!((q.coroutines, q.timers), (3, 2), "{q:?}");
    assert!(!q.is_quiescent());
    vm.tick(5.0).unwrap();
    assert_eq!(vm.quiescence().timers, 2, "not due yet");
    vm.tick(6.0).unwrap();
    let q = vm.quiescence();
    assert_eq!(
        (q.coroutines, q.timers),
        (1, 0),
        "the poller waits for the flag: {q:?}"
    );
    vm.get_fn::<(), ()>("raise_flag")
        .unwrap()
        .call(&mut vm, ())
        .unwrap();
    vm.tick(0.1).unwrap();
    assert!(vm.quiescence().is_quiescent(), "{:?}", vm.quiescence());
}

#[test]
fn a_deferred_entry_is_pending_then_running_then_over() {
    let out = colibri::SharedBuffer::new();
    let mut vm = Vm::builder().stdout(Box::new(out)).build();
    let mut fs = colibri::MemoryFs::new();
    fs.insert("main.colibri", "wait(1.0)\n");
    vm.load_from_deferred(&fs, colibri::Entry::File(Path::new("main.colibri")))
        .unwrap();
    let q = vm.quiescence();
    assert!(q.entry_pending && !q.entry_running, "{q:?}");
    vm.start_entry().unwrap();
    let q = vm.quiescence();
    assert!(q.entry_running && !q.entry_pending, "{q:?}");
    assert_eq!((q.coroutines, q.timers), (1, 1));
    vm.tick(1.0).unwrap();
    assert!(vm.entry_step().unwrap());
    assert!(vm.quiescence().is_quiescent(), "{:?}", vm.quiescence());
}

/// A coroutine that calls a host function that waits for a background operation is parked on a
/// native stack of its own, which holds pointers into the `Vm`; the operation is outstanding too.
#[test]
fn a_host_call_parked_on_its_own_stack_and_its_operation_are_counted() {
    let (open, gate) = mpsc::channel::<()>();
    let gate = Arc::new(Mutex::new(gate));
    let mut vm = vm();
    vm.register_fn("block", move |cx: &mut Ctx| -> i64 {
        let gate = Arc::clone(&gate);
        cx.run_async(
            move || match gate.lock().unwrap().recv_timeout(Duration::from_secs(30)) {
                Ok(()) => 1,
                Err(_) => -1,
            },
        )
    })
    .unwrap();
    vm.load_source(
        "a.colibri",
        "fn worker() -> int => block()\nfn main() {\n    let _w = go worker()\n}\n",
    )
    .unwrap();
    vm.run_main().unwrap();
    let q = vm.quiescence();
    assert_eq!(q.coroutines, 1, "{q:?}");
    assert_eq!(q.parked_host_calls, 1, "{q:?}");
    assert_eq!(q.background_ops, 1, "{q:?}");
    open.send(()).unwrap();
    // The operation completes on its thread; ticks collect it. A wait that does not end fails
    // the test after the gate's own timeout.
    let mut ticks = 0;
    while vm.coroutine_count() > 0 {
        vm.tick(0.01).unwrap();
        ticks += 1;
        assert!(ticks < 100_000, "the operation never completed");
        std::thread::yield_now();
    }
    assert!(vm.quiescence().is_quiescent(), "{:?}", vm.quiescence());
}

#[test]
fn a_task_handle_is_counted_while_the_program_holds_it() {
    let mut vm = Vm::builder().stdout_null().worker_threads(1).build();
    // A global holds the handle for as long as the program lives.
    vm.load_source("a.colibri", "let t = task.run(fn() => 7)\n")
        .unwrap();
    let q = vm.quiescence();
    assert_eq!(q.tasks, 1, "{q:?}");
    assert!(!q.is_quiescent());

    // A handle that is joined and dropped is not.
    let mut vm = Vm::builder().stdout_null().worker_threads(1).build();
    vm.load_source(
        "a.colibri",
        "fn run() -> int {\n    let t = task.run(fn() => 7)\n    return t.join().expect(\"task\")\n}\n",
    )
    .unwrap();
    let run = vm.get_fn::<(), i64>("run").unwrap();
    assert_eq!(run.call(&mut vm, ()).unwrap(), 7);
    let q = vm.quiescence();
    assert_eq!(q.tasks, 0, "{q:?}");
}

#[test]
fn a_callback_the_host_keeps_is_counted_until_it_drops() {
    type Hook = Callback<(i64,), i64>;
    let kept: Rc<RefCell<Vec<Hook>>> = Rc::default();
    let mut vm = vm();
    let slot = Rc::clone(&kept);
    vm.register_fn("keep", move |hook: Hook| slot.borrow_mut().push(hook))
        .unwrap();
    vm.load_source(
        "a.colibri",
        "fn setup() {\n    keep(fn(n: int) => n + 1)\n    keep(fn(n: int) => n + 2)\n}\n",
    )
    .unwrap();
    assert_eq!(vm.quiescence().callbacks_alive, 0);
    vm.get_fn::<(), ()>("setup")
        .unwrap()
        .call(&mut vm, ())
        .unwrap();
    let q = vm.quiescence();
    assert_eq!(q.callbacks_alive, 2, "{q:?}");
    assert!(!q.is_quiescent());
    kept.borrow_mut().pop();
    assert_eq!(vm.quiescence().callbacks_alive, 1);
    kept.borrow_mut().clear();
    assert_eq!(vm.quiescence().callbacks_alive, 0);
}

struct Thing(i64);

impl HostType for Thing {
    const NAME: &'static str = "Thing";
    fn describe(d: &mut TypeBuilder<'_, Self>) {
        d.method("value", [], |this: &Thing| this.0);
    }
}

#[test]
fn a_host_object_the_host_borrows_is_counted_until_the_guard_drops() {
    let mut vm = vm();
    vm.register_type::<Thing>().unwrap();
    let handle = vm.insert(Thing(5));
    vm.load_source("a.colibri", "fn f() -> int => 1\n").unwrap();
    assert_eq!(vm.quiescence().host_borrows, 0);
    // The guards are not tied to the `&Vm` they came from, so the host can hold one while it asks.
    let shared = vm.get(handle).unwrap();
    assert_eq!(shared.0, 5);
    let q = vm.quiescence();
    assert_eq!(q.host_borrows, 1, "{q:?}");
    assert!(!q.is_quiescent());
    drop(shared);
    assert_eq!(vm.quiescence().host_borrows, 0);
    let exclusive = vm.get_mut(handle).unwrap();
    assert_eq!(vm.quiescence().host_borrows, 1);
    drop(exclusive);
    assert!(vm.quiescence().is_quiescent(), "{:?}", vm.quiescence());
}

#[test]
fn nothing_is_in_native_code_between_entries() {
    let mut vm = vm();
    vm.load_source("a.colibri", "fn f() -> int => 1\n").unwrap();
    assert_eq!(vm.quiescence().native_active, 0);
}
