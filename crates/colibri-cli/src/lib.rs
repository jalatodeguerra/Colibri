//! Support code for the `colibri` command line tool.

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
mod repl_input;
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

static NATIVE_MODE: std::sync::OnceLock<colibri_runtime::NativeMode> = std::sync::OnceLock::new();

/// Sets the mode of the native tier for this process (`--native`); `main` calls it once, before
/// anything is run. Without the flag, the environment variable `COLIBRI_NATIVE` (`off`, `auto` or
/// `always`) decides: only the command line tool reads it, a library user's `Vm` never does.
pub fn set_native(mode: Option<colibri_runtime::NativeMode>) {
    if let Some(mode) = mode {
        let _ = NATIVE_MODE.set(mode);
    }
}

/// The mode the command line or the environment asks for, `None` when neither does (the machine
/// then keeps its own default, which the test suites set through `COLIBRI_TEST_NATIVE`). `--native`
/// in a build without the native tier is an error; the environment variable only warns, so that
/// it does not stop a default build from running anything.
pub fn native_mode() -> Option<colibri_runtime::NativeMode> {
    use colibri_runtime::NativeMode;
    if let Some(mode) = NATIVE_MODE.get() {
        if *mode != NativeMode::Off && !colibri_runtime::NATIVE_AVAILABLE {
            eprintln!(
                "error: this `colibri` was built without the native tier (the `native` feature)"
            );
            std::process::exit(2);
        }
        return Some(*mode);
    }
    let mode = match std::env::var("COLIBRI_NATIVE").as_deref() {
        Ok("always") => NativeMode::Always,
        Ok("auto") => NativeMode::Auto,
        Ok("off") => NativeMode::Off,
        Err(_) => return None,
        Ok(other) => {
            eprintln!("error: COLIBRI_NATIVE must be `off`, `auto` or `always`, not `{other}`");
            std::process::exit(2);
        }
    };
    if mode != NativeMode::Off && !colibri_runtime::NATIVE_AVAILABLE {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            eprintln!(
                "warning: COLIBRI_NATIVE is set, but this `colibri` was built without the native tier"
            );
        });
        return Some(NativeMode::Off);
    }
    Some(mode)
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
    vm
}

/// Runs `f` on a thread with a [`STACK_SIZE`] stack and returns its result.
pub fn on_big_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let handle = thread::Builder::new()
        .name("colibri".to_string())
        .stack_size(STACK_SIZE)
        .spawn(f)
        .expect("the operating system can start a thread");
    match handle.join() {
        Ok(value) => value,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}
