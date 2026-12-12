#![no_main]
//! Programs that start thread tasks (`task.run`), with channels, `join`, `select` and mutexes,
//! on a `Vm` with no capability, a budget, a memory limit and a pool of one worker thread (and a
//! few temporary ones): no host crash, no internal error, and no hang. The `run` target leaves
//! these programs out, because what they do depends on how the threads are scheduled.
//!
//! A program that waits for ever (`recv` on a channel that nobody closes, a `join` on a task
//! that waits for the main fiber) is the program's own doing: a watchdog thread cancels the run
//! after a deadline (and again after a grace, which ends even a `defer` that never ends), as
//! an embedder who runs untrusted code does. A run that does not end after that, or a `shutdown`
//! that does not return, is a hang that libFuzzer's `-timeout` reports.

use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

use colibri_fuzz::{internal_failure, program, starts_thread_tasks, task_vm};
use libfuzzer_sys::fuzz_target;

/// How long a run may take before the watchdog cancels it, and the grace before it cancels again.
/// Well under libFuzzer's `-timeout=10`, over what a run that ends by itself takes.
const DEADLINE: Duration = Duration::from_secs(2);
const GRACE: Duration = Duration::from_secs(2);

fuzz_target!(|data: &[u8]| {
    let Some(src) = program(data) else { return };
    // The other targets look at every program that starts no thread task.
    if !starts_thread_tasks(src) {
        return;
    }
    let mut vm = task_vm();
    let cancel = vm.cancel_handle();
    let (done, finished) = channel::<()>();
    let watchdog = std::thread::spawn(move || {
        for wait in [DEADLINE, GRACE] {
            // The sender is dropped when the run ends: a disconnect is the normal end.
            if matches!(
                finished.recv_timeout(wait),
                Err(RecvTimeoutError::Disconnected)
            ) {
                return;
            }
            cancel.cancel();
        }
    });
    let result = vm
        .load_source("fuzz.colibri", src)
        .and_then(|()| vm.run_main())
        .and_then(|()| vm.run_event_loop());
    drop(done);
    watchdog.join().expect("the watchdog thread does not panic");
    // Stops the pool: what still runs on a worker is cancelled and joined.
    vm.shutdown();
    if let Err(e) = result
        && let Some(why) = internal_failure(&e, src)
    {
        panic!("{why}\n{e}");
    }
});
