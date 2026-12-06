//! `time.sleep` and a host's cancellation (`Vm::cancel_handle`): a sleep ends when the run is
//! cancelled, and the run ends as it returns, so neither a long sleep nor a loop of short ones
//! keeps a cancelled run going.

use std::time::{Duration, Instant};

use colibri_runtime as colibri;

const PROMPT: Duration = Duration::from_secs(5);

fn vm(src: &str) -> (colibri::Vm, colibri::SharedBuffer) {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(out.clone()))
        .allow(colibri::Cap::Os)
        .build();
    colibri_std::install(&mut vm).expect("installs");
    vm.load_source("app/main.colibri", src).unwrap();
    (vm, out)
}

/// Cancels `handle` from another thread after `after`, once a run is in progress.
fn cancel_later(handle: &colibri::CancelHandle, after: Duration) -> std::thread::JoinHandle<()> {
    let handle = handle.clone();
    std::thread::spawn(move || {
        std::thread::sleep(after);
        let start = Instant::now();
        while !handle.cancel() && start.elapsed() < PROMPT {
            std::thread::sleep(Duration::from_millis(5));
        }
    })
}

fn cancelled_promptly(src: &str) -> String {
    let (mut vm, out) = vm(src);
    let handle = vm.cancel_handle();
    let thread = cancel_later(&handle, Duration::from_millis(100));
    let start = Instant::now();
    let err = vm.run_main().unwrap_err();
    thread.join().unwrap();
    assert!(matches!(err, colibri::Error::Cancelled { .. }), "{err:?}");
    assert!(start.elapsed() < PROMPT, "took {:?}", start.elapsed());
    out.contents()
}

#[test]
fn a_long_sleep_ends_when_the_run_is_cancelled() {
    let out = cancelled_promptly(
        "import time\nfn main() {\n    defer print(\"cleaned\")\n    time.sleep(30.0)\n    print(\"woke\")\n}\n",
    );
    assert_eq!(out, "cleaned\n");
}

#[test]
fn a_loop_of_short_sleeps_ends_when_the_run_is_cancelled() {
    let out = cancelled_promptly(
        "import time\nfn main() {\n    while true {\n        time.sleep(0.2)\n    }\n}\n",
    );
    assert_eq!(out, "");
}

#[test]
fn a_sleep_with_a_handle_and_no_cancel_sleeps_its_time() {
    let (mut vm, out) =
        vm("import time\nfn main() {\n    time.sleep(0.15)\n    print(\"woke\")\n}\n");
    let _handle = vm.cancel_handle();
    let start = Instant::now();
    vm.run_main().unwrap();
    assert!(start.elapsed() >= Duration::from_millis(150));
    assert_eq!(out.contents(), "woke\n");
}

#[test]
fn a_sleep_in_a_defer_of_the_cancel_sleeps_its_time() {
    // The `defer`s of the cancel's own unwinding run to their end, as a `wait` there does.
    let started = Instant::now();
    let out = cancelled_promptly(
        "import time\nfn main() {\n    defer {\n        time.sleep(0.3)\n        print(\"slept\")\n    }\n    let mut i = 0\n    while true {\n        i += 1\n    }\n}\n",
    );
    assert_eq!(out, "slept\n");
    assert!(started.elapsed() >= Duration::from_millis(400));
}
