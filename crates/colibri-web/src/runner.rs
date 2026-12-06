//! The program of a pack, run by a host that ticks it (the page). Nothing here depends on the
//! web, so it is tested natively; `ffi` (wasm only) is the C ABI around it.
//!
//! **How it runs.** A page has one thread and must never block it, so the program does not run
//! to its end. The script's top-level statements and `main` start as coroutines (`Vm::start_entry`)
//! and run until their first `wait`; after that the host calls [`Runner::tick`] with the time that
//! has passed, and each tick resumes the coroutines that are due. [`Runner::next_deadline`] says
//! how long the host may sleep until the next one. The program is over when `main` has returned
//! and no coroutine is left that a timer could wake (the loop of `colibri run`).

use std::io::Write;
use std::rc::Rc;

use colibri_pack::{Pack, Start};
use colibri_runtime::{Cap, Entry, Error, Vm};

/// The size of the wasm stack, which `build.rs` asks the linker for.
pub const STACK_SIZE: usize = 8 * 1024 * 1024;

/// What the engine may use of the stack: a margin is left for the rest of the program. The engine
/// turns what would be a stack overflow into a Colibri panic before it reaches the end.
pub const NATIVE_STACK_BUDGET: usize = STACK_SIZE - 2 * 1024 * 1024;

/// Exit code of a program that panicked (what `colibri run` gives).
pub const EXIT_PANIC: i32 = 101;

/// Instruction budget per host entry (`start_entry` / `tick`), so an infinite loop cannot
/// freeze the page forever.
pub const INSTRUCTION_BUDGET: u64 = 10_000_000;

/// Where a run stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Coroutines are alive; tick again.
    Running,
    /// The program ended normally.
    Done,
    /// The program failed (a compile error, a panic, `main` returning `err`): the reason was
    /// written to the error stream, and [`Runner::exit_code`] says which kind.
    Failed,
}

/// Where the output goes: standard output and the error stream, which the page shows apart
/// (the second goes to the console as well).
pub trait Sink {
    fn stdout(&mut self, text: &[u8]);
    fn stderr(&mut self, text: &[u8]);
}

/// `print` writes here, a piece at a time.
struct OutWriter(Rc<std::cell::RefCell<Box<dyn Sink>>>);

impl Write for OutWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().stdout(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A program that is running.
pub struct Runner {
    vm: Option<Vm>,
    sink: Rc<std::cell::RefCell<Box<dyn Sink>>>,
    state: State,
    code: i32,
}

impl Runner {
    /// Loads the pack in `bytes` and starts the program, which runs until its first pause. A pack
    /// that cannot be read, or a program that does not compile, gives a runner that has
    /// [`State::Failed`] (the reason is already on the error stream); this never fails otherwise.
    pub fn start(bytes: &[u8], sink: Box<dyn Sink>) -> Runner {
        let sink = Rc::new(std::cell::RefCell::new(sink));
        let pack = match Pack::from_bytes(bytes) {
            Ok(pack) => pack,
            Err(message) => {
                sink.borrow_mut()
                    .stderr(format!("error: {message}\n").as_bytes());
                return Runner {
                    vm: None,
                    sink,
                    state: State::Failed,
                    code: 1,
                };
            }
        };
        let mut runner = Runner {
            vm: Some(Runner::build_vm(&pack, bytes, &sink)),
            sink: Rc::clone(&sink),
            state: State::Running,
            code: 0,
        };
        let (fs, start) = pack.file_system();
        let report = Rc::clone(&sink);
        if let Some(vm) = runner.vm.as_mut() {
            vm.on_warnings(move |warnings| {
                report
                    .borrow_mut()
                    .stderr(warnings.render(false).as_bytes());
            });
        }
        let loaded = {
            let Some(vm) = runner.vm.as_mut() else {
                return runner;
            };
            match &start {
                Start::File(path) => {
                    vm.load_from_deferred(&fs, Entry::File(std::path::Path::new(path)))
                }
                Start::Package(dir) => {
                    vm.load_from_deferred(&fs, Entry::Package(std::path::Path::new(dir)))
                }
            }
            .and_then(|()| vm.start_entry())
        };
        match loaded {
            Ok(()) => runner.settle(),
            Err(error) => runner.fail(&error),
        }
        runner
    }

    /// The `Vm` of a pack: the `os` capability only (the clocks and the time zone come from the
    /// page; there is no `os` module, and `time.sleep` is not there), the pack's build configuration,
    /// the standard modules that exist on the web, and the pack's assets, read from its bytes.
    fn build_vm(pack: &Pack, bytes: &[u8], sink: &Rc<std::cell::RefCell<Box<dyn Sink>>>) -> Vm {
        let mut vm = Vm::builder()
            .stdout(Box::new(OutWriter(Rc::clone(sink))))
            .build_cfg(pack.cfg.clone())
            .native_stack_budget(NATIVE_STACK_BUDGET)
            .instruction_budget(INSTRUCTION_BUDGET)
            .allow(Cap::Os)
            .build();
        // The assets stay in a copy of the pack's bytes, as natively they stay in the file.
        let assets = colibri_std::for_pack(pack, std::io::Cursor::new(bytes.to_vec()));
        let config = colibri_std::StdConfig {
            assets: Some(assets),
            web: true,
            ..colibri_std::StdConfig::default()
        };
        colibri_std::install_with(&mut vm, config)
            .expect("the standard library registers into an empty Vm");
        vm
    }

    /// Advances the program's time by `dt` seconds and resumes the coroutines that are due.
    /// A runner that is not [`State::Running`] does nothing.
    pub fn tick(&mut self, dt: f64) -> State {
        if self.state != State::Running {
            return self.state;
        }
        let Some(vm) = self.vm.as_mut() else {
            return self.state;
        };
        // A negative or NaN `dt` (a host clock that stepped back) moves no time: `Vm::tick` ignores it.
        match vm.tick(dt) {
            Ok(()) => self.settle(),
            Err(error) => self.fail(&error),
        }
        self.state
    }

    /// How many milliseconds until the next coroutine needs a tick: `0` for one that is due or
    /// polls (at each frame), `-1` when nothing is due until something happens.
    pub fn next_deadline(&mut self) -> f64 {
        if self.state != State::Running {
            return -1.0;
        }
        let Some(vm) = self.vm.as_mut() else {
            return -1.0;
        };
        vm.next_wake(0.0).map_or(-1.0, |seconds| {
            // Never a negative number or a NaN: `-1` means "nothing".
            if seconds.is_nan() || seconds < 0.0 {
                0.0
            } else {
                seconds * 1000.0
            }
        })
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// `0` for a program that ended normally, `101` for a panic, `1` for any other failure.
    pub fn exit_code(&self) -> i32 {
        self.code
    }

    /// Stops a running program early, cancelling its coroutines and shutting down its VM.
    pub fn stop(&mut self) {
        if self.state == State::Running {
            self.state = State::Failed;
            self.code = 1;
            self.finish();
        }
    }

    /// After a start or a tick: moves the entry on, notes a failure, decides whether the program
    /// is over.
    fn settle(&mut self) {
        let entry_over = {
            let Some(vm) = self.vm.as_mut() else {
                return;
            };
            vm.entry_step()
        };
        let entry_over = match entry_over {
            Ok(over) => over,
            Err(error) => return self.fail(&error),
        };
        let failure = self.vm.as_mut().map(|vm| vm.take_coroutine_failure());
        if let Some(Err(error)) = failure {
            return self.fail(&error);
        }
        // Over: `main` has returned and nothing is left that a timer could wake (a coroutine that
        // waits for a signal nobody can emit is cancelled at the end, as in `colibri run`).
        let (nothing_due, coroutine_count) = match self.vm.as_mut() {
            Some(vm) => (vm.next_wake(0.0).is_none(), vm.coroutine_count()),
            None => return,
        };
        if entry_over && (coroutine_count == 0 || nothing_due) {
            self.state = State::Done;
            self.finish();
        } else if nothing_due {
            // `main` waits for an event (a signal, a join) that nothing can cause: there is no
            // other thread, and no input, to cause one. `colibri run` panics here ("would wait
            // forever"), so this is a panic's exit code.
            self.fail_text(
                "panic: the program waits for something that cannot happen (a signal nobody emits, or a coroutine that cannot end)\n",
                EXIT_PANIC,
            );
        }
    }

    fn fail(&mut self, error: &Error) {
        let code = match error {
            Error::Panic { .. } => EXIT_PANIC,
            _ => 1,
        };
        self.fail_text(&error.render(false), code);
    }

    fn fail_text(&mut self, text: &str, code: i32) {
        self.sink.borrow_mut().stderr(text.as_bytes());
        self.state = State::Failed;
        self.code = code;
        self.finish();
    }

    /// The end of the program: the coroutines are cancelled and the module-level values die, so
    /// that their `Drop` hooks print what they print.
    fn finish(&mut self) {
        if let Some(mut vm) = self.vm.take() {
            vm.shutdown();
        }
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Lines(Rc<RefCell<String>>);

    impl Sink for Lines {
        fn stdout(&mut self, _: &[u8]) {}
        fn stderr(&mut self, text: &[u8]) {
            self.0.borrow_mut().push_str(&String::from_utf8_lossy(text));
        }
    }

    #[test]
    fn the_linker_is_asked_for_the_stack_the_engine_budget_assumes() {
        let build = include_str!("../build.rs");
        assert!(
            build.contains(&format!("-zstack-size={STACK_SIZE}")),
            "build.rs and runner::STACK_SIZE disagree"
        );
        const { assert!(NATIVE_STACK_BUDGET < STACK_SIZE) };
    }

    #[test]
    fn bytes_that_are_not_a_pack_fail_the_run_with_a_message_and_do_nothing_after() {
        let err = Rc::new(RefCell::new(String::new()));
        let mut runner = Runner::start(b"definitely not a pack", Box::new(Lines(Rc::clone(&err))));
        assert_eq!(runner.state(), State::Failed);
        assert_eq!(runner.exit_code(), 1);
        assert!(
            err.borrow().contains("not a Colibri pack"),
            "{}",
            err.borrow()
        );
        assert_eq!(runner.tick(1.0), State::Failed);
        assert_eq!(runner.next_deadline(), -1.0);
    }

    #[test]
    fn a_host_clock_that_steps_back_or_is_not_a_number_moves_no_time() {
        // `tick` takes seconds from the page's clock: a step back must not run timers early.
        let pack = colibri_pack::Pack {
            name: "t".to_string(),
            start: Start::File("main.colibri".to_string()),
            cfg: colibri_runtime::BuildCfg::default(),
            files: vec![colibri_pack::PackFile {
                kind: colibri_pack::Kind::Source,
                path: "main.colibri".to_string(),
                name: "main.colibri".to_string(),
                data: b"fn main() {\n    wait(1.0)\n    print(\"late\")\n}\n".to_vec(),
            }],
            assets: Vec::new(),
            assets_at: 0,
        };
        let bytes = pack.append_held(0).unwrap();
        let err = Rc::new(RefCell::new(String::new()));
        let mut runner = Runner::start(&bytes, Box::new(Lines(err)));
        assert_eq!(runner.state(), State::Running);
        for dt in [-5.0, f64::NAN, f64::NEG_INFINITY, 0.5] {
            assert_eq!(runner.tick(dt), State::Running, "dt = {dt}");
        }
        let left = runner.next_deadline();
        assert!((left - 500.0).abs() < 1e-6, "{left}");
        assert_eq!(runner.tick(0.5), State::Done);
    }

    fn source_pack(source: &str) -> Vec<u8> {
        colibri_pack::Pack {
            name: "t".to_string(),
            start: Start::File("main.colibri".to_string()),
            cfg: colibri_runtime::BuildCfg::default(),
            files: vec![colibri_pack::PackFile {
                kind: colibri_pack::Kind::Source,
                path: "main.colibri".to_string(),
                name: "main.colibri".to_string(),
                data: source.as_bytes().to_vec(),
            }],
            assets: Vec::new(),
            assets_at: 0,
        }
        .append_held(0)
        .unwrap()
    }

    struct Capture(Rc<RefCell<String>>, Rc<RefCell<String>>);

    impl Sink for Capture {
        fn stdout(&mut self, text: &[u8]) {
            self.0.borrow_mut().push_str(&String::from_utf8_lossy(text));
        }
        fn stderr(&mut self, text: &[u8]) {
            self.1.borrow_mut().push_str(&String::from_utf8_lossy(text));
        }
    }

    #[test]
    fn an_infinite_loop_stops_when_the_instruction_budget_runs_out() {
        let bytes = source_pack("fn main() {\n    while true {}\n}\n");
        let err = Rc::new(RefCell::new(String::new()));
        let runner = Runner::start(&bytes, Box::new(Lines(Rc::clone(&err))));
        assert_eq!(runner.state(), State::Failed);
        assert_eq!(runner.exit_code(), 1);
        assert!(
            err.borrow().contains("instruction budget"),
            "{}",
            err.borrow()
        );
    }

    #[test]
    fn a_finite_loop_finishes_within_the_instruction_budget() {
        let bytes = source_pack(
            "fn main() {\n    let mut sum = 0\n    for i in 0..10000 {\n        sum += i\n    }\n    print(sum)\n}\n",
        );
        let out = Rc::new(RefCell::new(String::new()));
        let err = Rc::new(RefCell::new(String::new()));
        let runner = Runner::start(&bytes, Box::new(Capture(Rc::clone(&out), Rc::clone(&err))));
        assert_eq!(runner.state(), State::Done, "{}", err.borrow());
        assert_eq!(runner.exit_code(), 0);
        assert_eq!(&*out.borrow(), "49995000\n");
    }

    #[test]
    fn stop_shuts_down_a_running_program_and_runs_defers() {
        let bytes = source_pack(
            "fn main() {\n    defer print(\"bye\")\n    wait(10.0)\n}\n",
        );
        let out = Rc::new(RefCell::new(String::new()));
        let err = Rc::new(RefCell::new(String::new()));
        let mut runner = Runner::start(&bytes, Box::new(Capture(Rc::clone(&out), Rc::clone(&err))));
        assert_eq!(runner.state(), State::Running);
        runner.stop();
        assert_eq!(runner.state(), State::Failed);
        assert_eq!(runner.exit_code(), 1);
        assert_eq!(runner.next_deadline(), -1.0);
        assert_eq!(&*out.borrow(), "bye\n");
    }
}
