//! Shared code of the fuzz targets: what counts as a crash, and the `Vm` the `run` target uses.
//!
//! The targets read the input as UTF-8 text (a byte string that is not valid UTF-8 is not a
//! program: the CLI and the embedding API take `&str`), and skip text longer than [`MAX_LEN`].

use std::alloc::System;
use std::cell::Cell;
use std::rc::Rc;

use colibri_runtime as colibri;

/// The counting allocator that `VmBuilder::memory_limit` needs.
#[global_allocator]
pub static ALLOC: colibri::CountingAlloc<System> = colibri::CountingAlloc(System);

/// The longest program a target looks at. Deeply nested input is slow to check and can use a lot
/// of stack, and a few KiB are enough to hold any golden (the longest is under 8 KiB).
pub const MAX_LEN: usize = 16 * 1024;

/// The instruction budget of one entry of the `run` target.
pub const BUDGET: u64 = 100_000;

/// The memory limit of the `run` target.
pub const MEMORY_LIMIT: u64 = 32 * 1024 * 1024;

/// The input as a program, or `None` if it is not one the targets look at.
pub fn program(data: &[u8]) -> Option<&str> {
    if data.len() > MAX_LEN {
        return None;
    }
    std::str::from_utf8(data).ok()
}

/// Whether a diagnostic message reports a bug of the toolchain and not a fault of the program.
/// The checker and the compiler say "internal error: ..." for such a case.
pub fn is_internal(message: &str) -> bool {
    message.contains("internal error") || message.contains("internal formatter error")
}

/// A virtual clock for the event loop: it never waits for real, and it moves on its own.
///
/// A clock that moves only when told to (the golden tests') leaves a `task.select(chs, timeout:
/// 5)` waiting for ever, because a wait on a channel does not move it (see the head of
/// `crates/colibri-cli/tests/select_clock.rs`). Here every reading moves time on by a thousandth
/// of a second and a sixteenth of what has passed, so any deadline, even `1e9` seconds, comes in
/// a few hundred readings, and a sleep jumps to its end.
#[derive(Clone, Default)]
struct FakeClock(Rc<Cell<f64>>);

impl FakeClock {
    fn advance(&self, seconds: f64) {
        if seconds.is_finite() && seconds > 0.0 {
            self.0.set(self.0.get() + seconds);
        }
    }
}

impl colibri::Clock for FakeClock {
    fn now(&mut self) -> f64 {
        self.advance(0.001 + self.0.get() / 16.0);
        self.0.get()
    }
    fn sleep(&mut self, seconds: f64) {
        self.advance(seconds);
    }
    // The default of a fake clock waits for real time for a background operation; with no
    // capability there is none in the background, so moving on is the whole wait.
    fn sleep_interruptible(
        &mut self,
        seconds: f64,
        _wake: &mut dyn FnMut(std::time::Duration) -> bool,
    ) {
        self.advance(seconds);
    }
}

fn std_config() -> colibri_std::StdConfig {
    colibri_std::StdConfig {
        clock: Box::new(colibri_std::ManualClock::new(1_700_000_000.0)),
        args: Vec::new(),
        env: colibri_std::EnvSource::Fixed(Default::default()),
        temp_dir: None,
        program_dir: None,
        seed: Some(1),
        stdin: Some(Box::new(std::io::empty())),
        local_offset: Some(0),
        assets: None,
        web: false,
        signals: colibri_std::SignalMode::Host,
    }
}

/// A `Vm` with the standard library and no capability, under the budget and the memory limit,
/// whose output goes nowhere.
pub fn sandbox_vm() -> colibri::Vm {
    let worker = colibri_std::WorkerStd::from_config(&std_config())
        .with_clock(|| Box::new(colibri_std::ManualClock::new(1_700_000_000.0)));
    let mut vm = colibri::Vm::builder()
        .instruction_budget(BUDGET)
        .memory_limit(MEMORY_LIMIT)
        .stdout_shared(Box::new(std::io::sink()))
        .worker_threads(1)
        .worker_setup(move |w| {
            colibri_std::install_worker(w, &worker)
                .expect("the standard library registers into a new Vm");
        })
        .clock(FakeClock::default())
        .build();
    colibri_std::install_with(&mut vm, std_config())
        .expect("the standard library registers into a new Vm");
    vm
}

/// What a run that ended in `error` says about the toolchain: `Some(why)` for an internal error
/// (the embedding layer's `Error::Internal`, a panic with no source location, which only an
/// internal error is, or a panic whose message starts "internal error"), `None` for every
/// outcome that is the program's own (a compile error, a panic, an exhausted budget, the memory
/// limit, a cancelled run).
pub fn internal_failure(error: &colibri::Error) -> Option<String> {
    match error {
        colibri::Error::Internal(m) => Some(format!("Error::Internal: {m}")),
        colibri::Error::Panic {
            message, location, ..
        } if location.is_none() || message.starts_with("internal error") => {
            Some(format!("internal panic: {message}"))
        }
        colibri::Error::Compile(report) => report
            .diagnostics
            .iter()
            .find(|d| is_internal(&d.message))
            .map(|d| format!("internal diagnostic: {}", d.message)),
        _ => None,
    }
}
