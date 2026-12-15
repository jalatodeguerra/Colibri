//! Support code for the `colibri` command line tool.
#![deny(unsafe_code)]

pub mod assets;
pub mod bindings;
pub mod buildcmd;
pub mod checkcmd;
pub mod cliargs;
pub mod debugcmd;
pub mod delegate;
pub mod depscmd;
pub mod doccmd;
mod flame;
pub mod fmt;
pub mod golden;
pub mod inflate;
pub mod leakcmd;
#[doc(hidden)]
pub mod macho;
pub mod newcmd;
pub mod pack;
pub mod platform;
pub mod profilecmd;
pub mod repl;
pub mod rtaudit;
pub mod rtbuild;
pub mod runcmd;
mod runner;
pub mod supervise;
pub mod testcmd;
pub mod watch;
pub mod webbuild;

use std::path::PathBuf;
use std::thread;

#[doc(hidden)]
pub use runner::{run_built, runner_main};

/// The stack of the thread that runs Colibri code. Colibri calls keep their frames on the heap,
/// but a host function that calls back into Colibri, and the deep operations on values (`show`,
/// `==`, `clone`), recurse on the Rust stack; this is enough for the default call-depth limit
/// even in an unoptimised build, so the limit (a deterministic "stack overflow" panic) always
/// fires before the Rust stack can overflow.
pub const STACK_SIZE: usize = 256 * 1024 * 1024;

/// What the engine may use of that stack: everything but a margin for the rest of the
/// program.
pub const NATIVE_STACK_BUDGET: usize = STACK_SIZE - 16 * 1024 * 1024;

static DENY_WARNINGS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Sets whether a warning ends `check`, `run` and `test` with exit code 1 (`--deny-warnings`).
pub fn set_deny_warnings(deny: bool) {
    DENY_WARNINGS.store(deny, std::sync::atomic::Ordering::Relaxed);
}

/// Whether `--deny-warnings` was given.
pub fn deny_warnings() -> bool {
    DENY_WARNINGS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Says why a command stops for warnings it was told to deny.
pub fn say_warnings_denied(count: usize) {
    let plural = if count == 1 { "" } else { "s" };
    eprintln!("error: {count} warning{plural} (`--deny-warnings` is set)");
}

static BUILD_CFG: std::sync::OnceLock<colibri_runtime::BuildCfg> = std::sync::OnceLock::new();

/// Sets what `@when` conditions are decided with for this process (`--feature`, `--release`,
/// `--no-default-features`); `main` calls it once, before anything is loaded.
pub fn set_build_cfg(cfg: colibri_runtime::BuildCfg) {
    let _ = BUILD_CFG.set(cfg);
}

/// What `@when` conditions are decided with: the command line's flags, or the defaults (this
/// platform, a debug build, the manifest's default features).
pub fn build_cfg() -> colibri_runtime::BuildCfg {
    BUILD_CFG.get().cloned().unwrap_or_default()
}

#[doc(hidden)]
pub use colibri_runtime::{NATIVE_AVAILABLE, native_totals};

/// Whether the native tier is `auto` by default where it is built: on every system, macOS
/// included, where the tier keeps its code in `MAP_JIT` memory (a notarised app then needs the
/// `allow-jit` entitlement, and without it the tier turns itself off at its first compile). Kept as
/// a constant so that a system can opt out here, and the tests read it.
pub const NATIVE_DEFAULT_AUTO: bool = true;

static NATIVE_MODE: std::sync::OnceLock<colibri_runtime::NativeMode> = std::sync::OnceLock::new();

/// Sets the mode of the native tier for this process (`--native`); `main` calls it once, before
/// anything is run. Without the flag, the environment variable `COLIBRI_NATIVE` (`off`, `auto` or
/// `always`) decides, and without that the mode is `auto` when this `colibri` has the native tier
/// ([`NATIVE_AVAILABLE`]) and the system has it on by default ([`NATIVE_DEFAULT_AUTO`]), and `off` otherwise. Only the command line tool reads the
/// environment variable and has this default: a library user's `Vm` never does (its mode is `off`
/// unless the `VmBuilder` is asked).
pub fn set_native(mode: Option<colibri_runtime::NativeMode>) {
    if let Some(mode) = mode {
        let _ = NATIVE_MODE.set(mode);
    }
}

/// Why the mode of the native tier cannot be had.
#[derive(Debug, PartialEq, Eq)]
pub enum NativeError {
    /// `--native=auto` or `=always` in a `colibri` without the native tier.
    Unavailable,
    /// `COLIBRI_NATIVE` is none of `off`, `auto` and `always`.
    BadEnv(String),
}

/// What [`resolve_native`] decided.
#[derive(Debug, PartialEq, Eq)]
pub struct NativeChoice {
    pub mode: colibri_runtime::NativeMode,
    /// `COLIBRI_NATIVE` asked for the tier and there is none: the mode is `off` and a warning is due.
    pub env_unavailable: bool,
}

/// The mode of the native tier: the flag first, then the environment variable (`env`, the text of
/// `COLIBRI_NATIVE`), then the default, which is `auto` when the tier is built (`available`) and
/// on by default on this system (`default_auto`, [`NATIVE_DEFAULT_AUTO`]), and `off` otherwise. `--native` in a build without the tier is an error; the environment
/// variable only warns, so that it does not stop a build without the tier from running anything.
pub fn resolve_native(
    flag: Option<colibri_runtime::NativeMode>,
    env: Option<&str>,
    available: bool,
    default_auto: bool,
) -> Result<NativeChoice, NativeError> {
    use colibri_runtime::NativeMode;
    let choice = |mode| NativeChoice {
        mode,
        env_unavailable: false,
    };
    if let Some(mode) = flag {
        if mode != NativeMode::Off && !available {
            return Err(NativeError::Unavailable);
        }
        return Ok(choice(mode));
    }
    let mode = match env {
        None => {
            return Ok(choice(if available && default_auto {
                NativeMode::Auto
            } else {
                NativeMode::Off
            }));
        }
        Some("always") => NativeMode::Always,
        Some("auto") => NativeMode::Auto,
        Some("off") => NativeMode::Off,
        Some(other) => return Err(NativeError::BadEnv(other.to_string())),
    };
    if mode != NativeMode::Off && !available {
        return Ok(NativeChoice {
            mode: NativeMode::Off,
            env_unavailable: true,
        });
    }
    Ok(choice(mode))
}

/// The mode of the native tier this process runs with (see [`resolve_native`] for the order). It is
/// `None` only when neither the command line nor `COLIBRI_NATIVE` asks and a test suite has set the
/// machine's mode through `COLIBRI_TEST_NATIVE` (`native-test-env`): that hook then stays in force.
pub fn native_mode() -> Option<colibri_runtime::NativeMode> {
    let flag = NATIVE_MODE.get().copied();
    let env = std::env::var("COLIBRI_NATIVE").ok();
    if flag.is_none()
        && env.is_none()
        && cfg!(feature = "native-test-env")
        && std::env::var_os("COLIBRI_TEST_NATIVE").is_some()
    {
        return None;
    }
    match resolve_native(
        flag,
        env.as_deref(),
        colibri_runtime::NATIVE_AVAILABLE,
        NATIVE_DEFAULT_AUTO,
    ) {
        Ok(choice) => {
            if choice.env_unavailable {
                static WARNED: std::sync::Once = std::sync::Once::new();
                WARNED.call_once(|| {
                    eprintln!(
                        "warning: COLIBRI_NATIVE is set, but this `colibri` was built without the native tier"
                    );
                });
            }
            Some(choice.mode)
        }
        Err(NativeError::Unavailable) => {
            // Not only a build without the `native` feature: the tier is not built on every
            // system (macOS x86_64, Windows aarch64), and a project runner never has it.
            eprintln!(
                "error: this `colibri` has no native tier (it is not built for this system, in a project runner or without the `native` feature): `--native` can only be `off`"
            );
            std::process::exit(2);
        }
        Err(NativeError::BadEnv(other)) => {
            eprintln!("error: COLIBRI_NATIVE must be `off`, `auto` or `always`, not `{other}`");
            std::process::exit(2);
        }
    }
}

/// A `Vm` builder set up for a thread made by [`on_big_stack`].
pub fn vm_builder() -> colibri_runtime::VmBuilder {
    let mut builder = colibri_runtime::Vm::builder();
    if let Some(mode) = native_mode() {
        builder = builder.native(mode);
    }
    builder
        .build_cfg(build_cfg())
        .max_call_depth(colibri_runtime::DEFAULT_MAX_CALL_DEPTH)
        .native_stack_budget(NATIVE_STACK_BUDGET)
        // What the main thread and the workers of thread tasks print goes through one writer,
        // whole lines at a time, so that their lines never tear each other. A command that
        // collects the output replaces it with `stdout_shared` of its own.
        .stdout_shared(Box::new(std::io::stdout()))
}

/// Builds the `Vm` with the standard library installed (`import math`, `import fs`, ...).
/// `args` is what the script's `os.args()` returns.
pub fn build_vm(builder: colibri_runtime::VmBuilder, args: Vec<String>) -> colibri_runtime::Vm {
    build_vm_with_assets(builder, args, None)
}

/// [`build_vm`] for a program whose `import assets` reads from what `assets` makes (see
/// [`assets`]); the workers of thread tasks call it too, each for a source of its own.
pub fn build_vm_with_assets(
    builder: colibri_runtime::VmBuilder,
    args: Vec<String>,
    assets: Option<colibri_std::Factory<Box<dyn colibri_std::AssetSource>>>,
) -> colibri_runtime::Vm {
    build_vm_in(builder, args, assets, None)
}

/// [`build_vm_with_assets`] for a program that lives in `program_dir` (what `os.program_dir()`
/// returns; `None` for a program with no folder).
pub fn build_vm_in(
    builder: colibri_runtime::VmBuilder,
    args: Vec<String>,
    assets: Option<colibri_std::Factory<Box<dyn colibri_std::AssetSource>>>,
    program_dir: Option<PathBuf>,
) -> colibri_runtime::Vm {
    let config = colibri_std::StdConfig {
        args,
        program_dir,
        assets: assets.as_ref().map(|make| make()),
        // The command line tool is the program's process: `os.interrupted()` may take the
        // process's Ctrl-C and `SIGTERM`. (A library user's `Vm` leaves them to the host.)
        signals: colibri_std::SignalMode::Process,
        ..colibri_std::StdConfig::default()
    };
    let mut worker = colibri_std::WorkerStd::from_config(&config);
    if let Some(make) = assets {
        worker = worker.with_assets(move || make());
    }
    build_vm_with_worker_std(builder, config, worker, bindings::installed())
}

/// [`build_vm`] with the whole standard library configuration given. The workers of thread
/// tasks get the plain settings of `config` and the machine's clock (see
/// [`build_vm_with_worker_std`] for more).
pub fn build_vm_with_std(
    builder: colibri_runtime::VmBuilder,
    config: colibri_std::StdConfig,
) -> colibri_runtime::Vm {
    let worker = colibri_std::WorkerStd::from_config(&config);
    build_vm_with_worker_std(builder, config, worker, bindings::installed())
}

/// [`build_vm_with_std`] with what the workers of thread tasks see given too: a thread task's
/// isolate gets the library installed with `worker`'s settings and every capability the `Vm` was
/// given, so what it reads of the world is the main thread's. `bindings` are registered in the
/// `Vm` and in every isolate (the other functions pass what `runner_main` installed: none in a
/// plain `colibri`).
pub fn build_vm_with_worker_std(
    builder: colibri_runtime::VmBuilder,
    config: colibri_std::StdConfig,
    worker: colibri_std::WorkerStd,
    bindings: &'static [bindings::Binding],
) -> colibri_runtime::Vm {
    let mut vm = builder
        .worker_setup(move |isolate| {
            colibri_std::install_worker(isolate, &worker)
                .expect("the standard library registers into a new Vm");
            bindings::register_all(isolate, bindings).expect("a binding registers into a new Vm");
        })
        .build();
    colibri_std::install_with(&mut vm, config)
        .expect("the standard library registers into a new Vm");
    bindings::register_all(&mut vm, bindings).expect("a binding registers into a new Vm");
    // Where a binding that must run its loop on the process's main thread sends it.
    if let Some(main) = main_thread_handle() {
        vm.set_main_thread(main);
    }
    vm
}

/// The process's main thread while [`on_big_stack`], called on it, waits there (the command line
/// tool's does: its main thread serves jobs while the program runs on a thread of its own). Each
/// call puts its own handle here and takes it away when it is done, so that a second call is
/// served too.
static MAIN_THREAD: std::sync::Mutex<Option<colibri_runtime::MainThread>> =
    std::sync::Mutex::new(None);

fn main_thread_handle() -> Option<colibri_runtime::MainThread> {
    MAIN_THREAD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn offer_main_thread(main: Option<colibri_runtime::MainThread>) {
    *MAIN_THREAD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = main;
}

/// Runs `f` on a thread with a [`STACK_SIZE`] stack and returns its result.
///
/// The thread that calls it waits for `f`. When it is the process's main thread, it does the jobs
/// that the program sends it while it waits: the driver of a window system that must run there
/// (`Ctx::take_main_thread_loop`; macOS insists, and the program does not run on that thread).
pub fn on_big_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    on_big_stack_serving(thread::current().name() == Some("main"), f)
}

/// [`on_big_stack`], with the calling thread serving the main thread's jobs when `serve` is set.
fn on_big_stack_serving<T: Send + 'static>(
    serve: bool,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let serving = serve.then(|| {
        let (handle, work) = colibri_runtime::main_thread();
        offer_main_thread(Some(handle.clone()));
        (handle, work)
    });
    let stop = serving.as_ref().map(|(handle, _)| handle.clone());
    let handle = thread::Builder::new()
        .name("colibri".to_string())
        .stack_size(STACK_SIZE)
        .spawn(move || {
            // Also when `f` panics: the main thread must not wait for jobs for ever.
            struct Stop(Option<colibri_runtime::MainThread>);
            impl Drop for Stop {
                fn drop(&mut self) {
                    if let Some(main) = self.0.take() {
                        main.stop();
                    }
                }
            }
            let _stop = Stop(stop);
            f()
        })
        .expect("the operating system can start a thread");
    if let Some((_, work)) = serving {
        work.serve();
        offer_main_thread(None);
    }
    match handle.join() {
        Ok(value) => value,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

#[cfg(test)]
mod main_thread_tests {
    use super::*;

    /// Every call of `on_big_stack` on the main thread offers that thread to the program it runs,
    /// the second as well as the first (a handle kept from the first call would lead to a thread
    /// that serves nobody any more).
    #[test]
    fn each_call_on_the_main_thread_offers_it_to_its_program() {
        let here = thread::current().id();
        for call in 0..2 {
            let ran_on = on_big_stack_serving(true, move || {
                let main = main_thread_handle().expect("the main thread is offered");
                let (tx, rx) = std::sync::mpsc::channel();
                let sent = main.run(move || {
                    let _ = tx.send(thread::current().id());
                });
                assert!(sent, "call {call}: the main thread serves the job");
                rx.recv().expect("the job ran")
            });
            assert_eq!(ran_on, here, "call {call}");
        }
        assert!(main_thread_handle().is_none(), "nothing is offered after");
    }
}
