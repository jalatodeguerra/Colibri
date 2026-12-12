//! Shared code of the fuzz targets: what counts as a crash, and the `Vm` the `run` target uses.
//!
//! The targets read the input as UTF-8 text (a byte string that is not valid UTF-8 is not a
//! program: the CLI and the embedding API take `&str`), and skip text longer than [`MAX_LEN`].

use std::alloc::System;
use std::cell::Cell;
use std::rc::Rc;

use colibri_runtime as colibri;

pub mod probe;

/// The counting allocator that `VmBuilder::memory_limit` needs.
#[global_allocator]
pub static ALLOC: colibri::CountingAlloc<System> = colibri::CountingAlloc(System);

/// The longest program a target looks at. Deeply nested input is slow to check and can use a lot
/// of stack, and a few KiB are enough to hold any golden (the longest is under 8 KiB).
pub const MAX_LEN: usize = 16 * 1024;

/// The instruction budget of one entry of the `run` target.
pub const BUDGET: u64 = 100_000;

/// The most temporary threads a `run_tasks` input may make the pool start.
pub const EXTRA_THREADS: usize = 8;

/// The memory limit of the `run_tasks` target. Every thread task has a `Vm` of its own, and
/// the limit is each one's, so a program that starts several can hold several times this.
pub const TASK_MEMORY_LIMIT: u64 = 16 * 1024 * 1024;

/// The program of the `json_decode` and `toml_decode` targets: see the head of that file.
pub const DECODE_SOURCE: &str = include_str!("decode.colibri");

/// The module of the `httpd` target: the source of the `httpd` module with the probe appended
/// (see `httpd_probe.colibri`), as `httpd_probe`; the program only calls it.
pub const HTTPD_MODULE: &str = concat!(
    include_str!("../../crates/colibri-std/src/colibri/httpd.colibri"),
    include_str!("httpd_probe.colibri")
);

/// The program of the `httpd` target.
pub const HTTPD_SOURCE: &str =
    "import httpd_probe\n\npub fn probe_http(text: str) -> str => httpd_probe.probe_http(text)\n";

/// The instruction budget of one input of the `httpd` target. A request of 16 KiB is parsed with
/// a few regex calls for each line and a few steps for each field: a million steps is far more
/// than any input of that size should need.
pub const HTTPD_BUDGET: u64 = 1_000_000;

/// The instruction budget of one input of the decode targets. The decoders are Rust and the
/// harness makes under 30 calls; the budget is high only for the steps `==`, `encode` and the
/// decoders charge for a large value (a thousand nodes a step).
pub const DECODE_BUDGET: u64 = 5_000_000;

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

/// Whether the program can write the words of an internal error itself, so that its messages
/// say nothing about the toolchain. A string literal reaches a panic message
/// (`panic("internal error: x")`) or a diagnostic (`@deprecated("internal error")`) as it is
/// written, and libFuzzer learns the words from the comparisons in [`is_internal`] and puts them
/// into inputs. For such a program the text of the messages does not count; every other sign of
/// an internal error still does. (A program could build the words without writing "internal",
/// from escapes or pieces; the fuzzer is not expected to.)
pub fn may_say_internal(src: &str) -> bool {
    src.contains("internal")
}

/// Whether the program calls `task.run`, which starts a thread task. Read from the tokens, so
/// that `task .run(..)`, `task./* c */run(..)`, a line break between the two, and a call in an
/// interpolation hole count too: the checker takes a thread task only as `task.run(..)`, the
/// name `task` and then the field `run`.
pub fn starts_thread_tasks(src: &str) -> bool {
    use colibri_syntax::{FileId, StrPart, Token, TokenKind, lex, tokenize_range};

    fn scan(src: &str, tokens: &[Token]) -> bool {
        let words: Vec<&TokenKind> = tokens
            .iter()
            .map(|t| &t.kind)
            .filter(|k| {
                !matches!(
                    k,
                    TokenKind::Newline | TokenKind::DocComment(_) | TokenKind::Semi
                )
            })
            .collect();
        let call = words.windows(3).any(|w| {
            matches!(w, [TokenKind::Ident(a), TokenKind::Dot, TokenKind::Ident(b)]
                if a == "task" && b == "run")
        });
        call || tokens.iter().any(|t| match &t.kind {
            TokenKind::Str(lit) => lit.parts.iter().any(|part| match part {
                StrPart::Interp { expr, .. } => scan(src, &tokenize_range(FileId(0), src, *expr).0),
                StrPart::Lit(_) => false,
            }),
            _ => false,
        })
    }
    scan(src, &lex(FileId(0), src).0)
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

/// Every field is named (no `..StdConfig::default()`, whose defaults are the real world: the
/// system clock, the process's environment and standard input), so that a field added later
/// breaks this build and is chosen here, not taken from the machine.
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
/// whose output (standard output and `io.eprint`) goes nowhere.
pub fn sandbox_vm() -> colibri::Vm {
    build_vm(None, MEMORY_LIMIT, BUDGET, &[])
}

/// [`sandbox_vm`] with the budget of a probe: a fixed program of ours (`decode.colibri`, the
/// `httpd` harness) that the input is handed to as an argument and not as source text. A probe
/// that runs out of budget on 8 KiB of input is doing more work than that input is worth.
///
/// `modules` are further modules written in Colibri, declared the way the library declares
/// `httpd`. `caps` is what the probe's code needs to be accepted by the checker, which asks for
/// the capabilities of every function a program can reach (`httpd` calls `net.listen` and
/// `time.unix`, so a program that imports it needs `net` and `clock`, as the golden tests of
/// `httpd` say in their `caps:` line). The probe never calls those functions: the input is
/// data, handed to a function that parses it, and no input can choose what code runs. A probe
/// that needs none is given none.
pub fn probe_vm(
    budget: u64,
    modules: &[(&'static str, &'static str)],
    caps: &[colibri::Cap],
) -> colibri::Vm {
    let mut vm = build_vm(None, MEMORY_LIMIT, budget, caps);
    for (name, text) in modules {
        vm.std_source_module(name, text);
    }
    vm
}

/// [`sandbox_vm`] for programs that start thread tasks: the pool lends at most [`EXTRA_THREADS`]
/// temporary threads to tasks that wait (256 by default; each is a real thread, and a fuzzer
/// that finds `task.run` in a loop would otherwise start them in every input).
pub fn task_vm() -> colibri::Vm {
    build_vm(Some(EXTRA_THREADS), TASK_MEMORY_LIMIT, BUDGET, &[])
}

fn build_vm(
    extra_threads: Option<usize>,
    memory_limit: u64,
    budget: u64,
    caps: &[colibri::Cap],
) -> colibri::Vm {
    // The hash of `Map` and `Set` takes a random seed per process; a fixed one makes a crash that
    // depends on where entries land replay in another process. (It takes only before the first
    // table, and keeps its value after.)
    colibri::set_table_seed(0x5eed);
    let worker = colibri_std::WorkerStd::from_config(&std_config())
        .with_clock(|| Box::new(colibri_std::ManualClock::new(1_700_000_000.0)))
        .with_stderr(|| Box::new(std::io::sink()));
    let mut builder = colibri::Vm::builder();
    if let Some(extra) = extra_threads {
        builder = builder.worker_extra_cap(extra);
    }
    for cap in caps {
        builder = builder.allow(*cap);
    }
    let mut vm = builder
        // Compile every function at load, not at its first call: a function the checker accepts
        // and the bytecode compiler cannot compile is a bug even where the run never calls it
        // (the compiler then panics, which libFuzzer reports).
        .compile_all_at_load(true)
        .instruction_budget(budget)
        .memory_limit(memory_limit)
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
    // `io.eprint` and `log` need no capability and write to the process's standard error, which
    // is libFuzzer's log.
    colibri_std::set_stderr(&mut vm, Box::new(std::io::sink()));
    vm
}

/// What a run of `src` that ended in `error` says about the toolchain: `Some(why)` for an
/// internal error (the embedding layer's `Error::Internal`, a panic with no source location,
/// which only an internal error is, or a panic or a diagnostic that says "internal error", as
/// the VM's and the checker's own checks do, also behind a prefix such as "host function `f`: "),
/// `None` for every outcome that is the program's own (a compile error, a panic, an exhausted
/// budget, the memory limit, a cancelled run). The words count only if the program cannot have
/// written them itself ([`may_say_internal`]).
///
/// A Rust panic is not here: libFuzzer's panic hook aborts the process at the panic, even one
/// that the runtime would catch and turn into a Colibri panic (a host function's).
pub fn internal_failure(error: &colibri::Error, src: &str) -> Option<String> {
    let says_internal = |message: &str| is_internal(message) && !may_say_internal(src);
    match error {
        colibri::Error::Internal(m) => Some(format!("Error::Internal: {m}")),
        colibri::Error::Panic {
            message, location, ..
        } if location.is_none() || says_internal(message) => {
            Some(format!("internal panic: {message}"))
        }
        colibri::Error::Compile(report) => report
            .diagnostics
            .iter()
            .find(|d| says_internal(&d.message))
            .map(|d| format!("internal diagnostic: {}", d.message)),
        _ => None,
    }
}
