//! Cancelling a run from another thread with `Vm::cancel_handle` (EMBEDDING §5): a cancel ends
//! the run with `Error::Cancelled`, promptly, whatever the program is waiting for, and a real
//! budget overrun is still `BudgetExhausted`.

use std::time::{Duration, Instant};

use colibri_runtime as colibri;

/// Cancels `handle` from another thread after `after`.
fn cancel_later(handle: &colibri::CancelHandle, after: Duration) -> std::thread::JoinHandle<()> {
    let handle = handle.clone();
    std::thread::spawn(move || {
        std::thread::sleep(after);
        handle.cancel();
    })
}

fn vm(src: &str) -> colibri::Vm {
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(colibri::SharedBuffer::new()))
        .build();
    vm.load_source("a.colibri", src).unwrap();
    vm
}

/// Far longer than any test may take: a run that is not cancelled would not end within it.
const LONG: &str = "30";
const PROMPT: Duration = Duration::from_secs(5);

#[test]
fn the_handle_is_send_sync_and_clone() {
    fn check<T: Send + Sync + Clone>() {}
    check::<colibri::CancelHandle>();
}

#[test]
fn cancel_ends_a_long_loop_in_main() {
    let mut vm = vm("fn main() {\n    let mut i = 0\n    while true {\n        i += 1\n    }\n}\n");
    let handle = vm.cancel_handle();
    let thread = cancel_later(&handle, Duration::from_millis(100));
    let start = Instant::now();
    let err = vm.run_main().unwrap_err();
    assert!(matches!(err, colibri::Error::Cancelled { .. }), "{err:?}");
    assert!(start.elapsed() < PROMPT, "took {:?}", start.elapsed());
    assert!(
        err.render(false).contains("cancelled"),
        "{}",
        err.render(false)
    );
    thread.join().unwrap();
}

#[test]
fn cancel_wakes_a_coroutine_waiting_in_wait_and_the_event_loop_ends() {
    let src = format!(
        "fn sleeper() {{\n    wait({LONG})\n    print(\"late\")\n}}\nfn main() {{\n    go sleeper()\n}}\n"
    );
    let mut vm = vm(&src);
    let handle = vm.cancel_handle();
    vm.run_main().unwrap();
    let thread = cancel_later(&handle, Duration::from_millis(100));
    let start = Instant::now();
    let err = vm.run_event_loop().unwrap_err();
    assert!(matches!(err, colibri::Error::Cancelled { .. }), "{err:?}");
    assert!(start.elapsed() < PROMPT, "took {:?}", start.elapsed());
    thread.join().unwrap();
    // The coroutine is still alive until the host ends it; the Vm is usable.
    assert_eq!(vm.coroutine_count(), 1);
    vm.cancel_coroutines();
    assert_eq!(vm.coroutine_count(), 0);
}

#[test]
fn cancel_wakes_main_waiting_on_a_channel() {
    let src = format!(
        "fn sleeper() {{\n    wait({LONG})\n}}\nfn main() {{\n    let ch = Channel[int](capacity: 1)\n    go sleeper()\n    print(ch.recv())\n}}\n"
    );
    let mut vm = vm(&src);
    let handle = vm.cancel_handle();
    let thread = cancel_later(&handle, Duration::from_millis(100));
    let start = Instant::now();
    let err = vm.run_main().unwrap_err();
    assert!(matches!(err, colibri::Error::Cancelled { .. }), "{err:?}");
    assert!(start.elapsed() < PROMPT, "took {:?}", start.elapsed());
    thread.join().unwrap();
}

#[test]
fn cancel_wakes_main_waiting_in_wait() {
    let src = format!("fn main() {{\n    wait({LONG})\n}}\n");
    let mut vm = vm(&src);
    let handle = vm.cancel_handle();
    let thread = cancel_later(&handle, Duration::from_millis(100));
    let start = Instant::now();
    let err = vm.run_main().unwrap_err();
    assert!(matches!(err, colibri::Error::Cancelled { .. }), "{err:?}");
    assert!(start.elapsed() < PROMPT, "took {:?}", start.elapsed());
    thread.join().unwrap();
}

#[test]
fn cancel_wakes_main_waiting_for_an_external_operation() {
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(colibri::SharedBuffer::new()))
        .build();
    vm.register_fn("slow", |cx: &mut colibri::Ctx, ms: i64| {
        cx.run_async(move || {
            std::thread::sleep(Duration::from_millis(ms as u64));
            ms
        })
    })
    .unwrap();
    vm.load_source("a.colibri", "fn main() {\n    print(slow(3000))\n}\n")
        .unwrap();
    let handle = vm.cancel_handle();
    let thread = cancel_later(&handle, Duration::from_millis(100));
    let start = Instant::now();
    let err = vm.run_main().unwrap_err();
    assert!(matches!(err, colibri::Error::Cancelled { .. }), "{err:?}");
    assert!(
        start.elapsed() < Duration::from_millis(2000),
        "took {:?}",
        start.elapsed()
    );
    thread.join().unwrap();
}

#[test]
fn a_coroutine_waiting_for_an_external_operation_ends_the_event_loop() {
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(colibri::SharedBuffer::new()))
        .build();
    vm.register_fn("slow", |cx: &mut colibri::Ctx, ms: i64| {
        cx.run_async(move || {
            std::thread::sleep(Duration::from_millis(ms as u64));
            ms
        })
    })
    .unwrap();
    vm.load_source(
        "a.colibri",
        "fn job() {\n    print(slow(3000))\n}\nfn main() {\n    go job()\n}\n",
    )
    .unwrap();
    let handle = vm.cancel_handle();
    vm.run_main().unwrap();
    let thread = cancel_later(&handle, Duration::from_millis(100));
    let start = Instant::now();
    let err = vm.run_event_loop().unwrap_err();
    assert!(matches!(err, colibri::Error::Cancelled { .. }), "{err:?}");
    assert!(
        start.elapsed() < Duration::from_millis(2000),
        "took {:?}",
        start.elapsed()
    );
    thread.join().unwrap();
}

#[test]
fn a_cancel_ends_one_run_and_the_vm_stays_usable() {
    let mut vm = vm("fn main() {\n    wait(30)\n}\nfn quick() -> int => 7\n");
    let handle = vm.cancel_handle();
    let thread = cancel_later(&handle, Duration::from_millis(100));
    assert!(matches!(
        vm.run_main().unwrap_err(),
        colibri::Error::Cancelled { .. }
    ));
    thread.join().unwrap();
    assert!(!handle.is_cancelled(), "the cancel was taken by the run");
    let quick = vm.get_fn::<(), i64>("quick").unwrap();
    assert_eq!(quick.call(&mut vm, ()).unwrap(), 7);
}

#[test]
fn a_cancel_before_the_run_ends_it_at_once_unless_reset() {
    let mut vm = vm("fn main() {\n    wait(30)\n}\n");
    let handle = vm.cancel_handle();
    handle.cancel();
    handle.reset();
    assert!(!handle.is_cancelled());
    handle.cancel();
    let start = Instant::now();
    assert!(matches!(
        vm.run_main().unwrap_err(),
        colibri::Error::Cancelled { .. }
    ));
    assert!(start.elapsed() < PROMPT);
}

#[test]
fn a_real_budget_overrun_is_still_budget_exhausted() {
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(colibri::SharedBuffer::new()))
        .instruction_budget(10_000)
        .build();
    vm.load_source(
        "a.colibri",
        "fn main() {\n    let mut i = 0\n    while true {\n        i += 1\n    }\n}\n",
    )
    .unwrap();
    // A handle exists, and nobody cancels.
    let _handle = vm.cancel_handle();
    let err = vm.run_main().unwrap_err();
    assert!(
        matches!(err, colibri::Error::BudgetExhausted { .. }),
        "{err:?}"
    );
}
