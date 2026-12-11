#![no_main]
//! Compile and run a program on the bytecode VM with no capability, a budget of 100,000 steps
//! and a memory limit. Any outcome that is the program's own is fine (a compile error, a panic
//! with a location, `main` returning `err`, the budget or the memory limit); an internal error
//! is a crash, like a host panic or abort.

use colibri_fuzz::{internal_failure, program, sandbox_vm};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some(src) = program(data) else { return };
    // Thread tasks are not for this target: the budget counts the steps of each isolate, not the
    // time a hand-off between threads takes, so one program (a golden of 100,000 channel round
    // trips between two threads) outlasts any per-input timeout, and a hang that depends on the
    // scheduler cannot be reproduced from the input. The threat model of A3 covers them.
    if src.contains("task.run") {
        return;
    }
    let mut vm = sandbox_vm();
    let result = vm
        .load_source("fuzz.colibri", src)
        .and_then(|()| vm.run_main())
        .and_then(|()| vm.run_event_loop());
    if let Err(e) = result {
        if let Some(why) = internal_failure(&e) {
            panic!("{why}\n{e}");
        }
    }
});
