//! A small entry for tests: check a source text the way the runtime does and run it.

use std::cell::RefCell;
use std::io::Write;
use std::path::Path;
use std::rc::Rc;

use colibri_check::hir::Program;
use colibri_check::package::{Entry, LoadOptions, MemoryFs};
use colibri_check::{CheckOptions, DEFAULT_STACK_BUDGET, HostEnv};
use colibri_core::prelude::*;
use colibri_core::value::Value;
use colibri_syntax::SourceMap;

use crate::compile::{CompileEnv, compile_body};
use crate::fiber::VmFiber;
use crate::machine::Machine;

/// What running a program produced.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Everything the program printed.
    pub stdout: String,
    /// The panic message (with the notes of later panics, one `note:` line each) when the
    /// program ended in a panic, or the compile errors when it did not compile.
    pub panic: Option<String>,
    /// The stack of the panic, innermost call first: the function and the 1-based line (0 for a
    /// frame outside the program's files).
    pub trace: Vec<(String, u32)>,
    /// The labels of the class objects destroyed, in order (when `Options::trace_drops`).
    pub drops: Vec<String>,
    /// The bits (`f64::to_bits`: sign and NaN payload included) of every float the program gave
    /// to `observe(x: float)`, in order (when `Options::observe_floats`). What `print` shows of a
    /// NaN is the same for every NaN; a host function reads the bits.
    #[doc(hidden)] // testing only, no stability promise
    pub floats: Vec<u64>,
    /// The program did not compile: `panic` holds the diagnostics.
    pub compile_error: bool,
    /// The budget steps the last entry (`main`, else the module) used, grace included.
    #[doc(hidden)] // testing only, no stability promise
    pub steps: u64,
    /// How many closure built-in calls ran in a native loop (see `Options::no_leaf`).
    #[doc(hidden)] // testing only, no stability promise
    pub leaf_runs: u64,
    /// How many safepoints ran (`Options::safepoint_slice`).
    #[doc(hidden)] // testing only, no stability promise
    pub safepoints: u64,
    /// What the native tier did (all zero without the `native` feature or in mode `Off`).
    #[doc(hidden)] // testing only, no stability promise
    pub native: crate::machine::NativeStats,
    /// The profile of the run (`Options::profile`): the stacks, their lines and weights.
    #[doc(hidden)] // testing only, no stability promise
    pub profile: Vec<(Vec<String>, u32, u64)>,
}

/// How [`run_source_with`] runs a program.
#[derive(Debug, Clone)]
pub struct Options {
    /// The call-depth limit (the runtime's default is 10,000).
    pub max_call_depth: usize,
    /// The instruction budget of the run (`None`: unlimited).
    pub instruction_budget: Option<u64>,
    pub trace_drops: bool,
    /// Give the program a host function `observe(x: float)` that logs the bits of `x` in
    /// `Outcome::floats`: the way a test of the native tier sees a float as a host (or a C
    /// function) would, which `print` hides (a NaN prints the same whatever its sign).
    #[doc(hidden)] // testing only, no stability promise
    pub observe_floats: bool,
    /// Never run a closure built-in in a native loop: the prelude's code does every call, as it
    /// did before leaf closures got their own loops (for tests that compare the two).
    #[doc(hidden)] // testing only, no stability promise
    pub no_leaf: bool,
    /// Ask for a profiler safepoint every this many steps, so the run counts them in
    /// `Outcome::safepoints` (for tests that run the same programs under slices).
    #[doc(hidden)] // testing only, no stability promise
    pub safepoint_slice: Option<u32>,
    /// Compile for a debugger (`Machine::set_debug`), with none attached.
    #[doc(hidden)] // testing only, no stability promise
    pub debug: bool,
    /// Exit stress for the native tier (`native-test-env` builds): native code leaves for the
    /// interpreter every this many instructions (0: never).
    #[doc(hidden)] // testing only, no stability promise
    pub native_stress: u32,
    /// Profile the run by steps (`Machine::start_profile`): `Outcome::profile` has the samples.
    #[doc(hidden)] // testing only, no stability promise
    pub profile: bool,
    /// Keep the cost model of the native tier's `auto` mode on (the default). Tests of the
    /// hotness path turn it off, to compile programs the model would leave to the interpreter.
    #[doc(hidden)] // testing only, no stability promise
    pub native_cost_gate: bool,
    /// Let native code read and write registers in memory itself (the default). Tests turn it
    /// off to compare it with the helpers alone.
    #[doc(hidden)] // testing only, no stability promise
    pub native_inline: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            max_call_depth: 10_000,
            instruction_budget: None,
            trace_drops: false,
            observe_floats: false,
            no_leaf: false,
            safepoint_slice: None,
            debug: false,
            native_stress: 0,
            profile: false,
            native_cost_gate: true,
            native_inline: true,
        }
    }
}

#[derive(Clone, Default)]
struct Shared(Rc<RefCell<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Reads and checks one source text, as the runtime's `load_source` does for a program with
/// no host modules. `Err` holds the error diagnostics, one per line.
///
/// Under Miri the checker's stack budget is lifted: its stack addresses are not a stack, so the
/// default budget reports every expression as nested too deeply.
pub(crate) fn check_source(src: &str) -> Result<(Program, SourceMap), String> {
    let budget = if cfg!(miri) {
        usize::MAX / 4
    } else {
        DEFAULT_STACK_BUDGET
    };
    check_source_with_stack_budget(src, budget)
}

/// [`check_source`] with another budget of native stack for the checker: Miri's stack addresses
/// are not a stack, so the driver tests of the native tier lift it.
pub(crate) fn check_source_with_stack_budget(
    src: &str,
    stack_budget: usize,
) -> Result<(Program, SourceMap), String> {
    check_source_against(src, stack_budget, &HostEnv::new())
}

/// [`check_source_with_stack_budget`] against the interfaces of a host (the tests of the
/// ahead-of-time compiler, whose host functions are written in the test).
#[cfg(all(any(test, feature = "aot-fuzz", feature = "aot-run"), aot_tier))]
pub(crate) fn check_source_with_host(
    src: &str,
    host: &HostEnv,
) -> Result<(Program, SourceMap), String> {
    check_source_against(src, DEFAULT_STACK_BUDGET, host)
}

fn check_source_against(
    src: &str,
    stack_budget: usize,
    host: &HostEnv,
) -> Result<(Program, SourceMap), String> {
    check_files_against(&[("main.colibri", src)], stack_budget, host)
}

/// Checks a program of several files held in memory; the first is the entry file.
#[cfg(all(test, feature = "aot"))]
pub(crate) fn check_files(files: &[(&str, &str)]) -> Result<(Program, SourceMap), String> {
    check_files_against(files, DEFAULT_STACK_BUDGET, &HostEnv::new())
}

fn check_files_against(
    files: &[(&str, &str)],
    stack_budget: usize,
    host: &HostEnv,
) -> Result<(Program, SourceMap), String> {
    let mut fs = MemoryFs::new();
    for (name, text) in files {
        fs.insert(name, *text);
    }
    let mut sources = SourceMap::new();
    let loaded = colibri_check::package::load_with(
        &fs,
        &mut sources,
        Entry::File(Path::new(files[0].0)),
        &host.named_modules(),
        LoadOptions::default(),
    )
    .map_err(|e| format!("{}: {}", e.path, e.message))?;
    let mut diagnostics = loaded.diagnostics.clone();
    let mut program = None;
    if !loaded.has_errors() {
        let checked = colibri_check::check_modules_with(
            &loaded.inputs(),
            &loaded.packages,
            host,
            stack_budget,
            CheckOptions::default(),
        );
        diagnostics.extend(checked.diagnostics);
        program = checked.program;
    }
    match program {
        Some(p) => Ok((p, sources)),
        None => Err(diagnostics
            .iter()
            .filter(|d| d.is_error())
            .map(|d| match line_of(&sources, d.span) {
                Some(line) => format!("line {line}: {}", d.message),
                None if colibri_check::is_prelude_span(d.span) => {
                    format!("in the prelude: {}", d.message)
                }
                None => format!("outside the program's files: {}", d.message),
            })
            .collect::<Vec<_>>()
            .join("\n")),
    }
}

/// The 1-based line of `span`, or `None` when its file is not one of the map's: the spans of the
/// prelude and of host interfaces point at files the map does not have, and
/// [`SourceMap::line_col`] indexes its files (it would panic on those).
fn line_of(sources: &SourceMap, span: colibri_syntax::Span) -> Option<u32> {
    sources
        .contains(span.file)
        .then(|| sources.line_col(span.file, span.start).0)
}

/// Compiles every function of `src` (and the script) and returns `(name, disassembly)` in
/// program order. For tests of the compiler.
pub fn compile_source(src: &str) -> Result<Vec<(String, String)>, String> {
    let (program, _) = check_source(src)?;
    let env = CompileEnv::for_program(&program);
    let mut out = Vec::new();
    for (i, f) in program.fns.iter().enumerate() {
        let id = colibri_check::hir::FnId(i as u32);
        let chunk = compile_body(&f.body, Some(id), &env).map_err(|e| e.to_string())?;
        out.push((f.name.clone(), chunk.disassemble()));
    }
    let chunk = compile_body(&program.script, None, &env).map_err(|e| e.to_string())?;
    out.push(("<script>".to_string(), chunk.disassemble()));
    Ok(out)
}

/// Runs a program: the module-level values and top-level statements, then `main` if there is
/// one.
pub fn run_source(src: &str) -> Outcome {
    run_source_with(src, &Options::default())
}

pub fn run_source_with(src: &str, options: &Options) -> Outcome {
    run_source_native(src, options, None)
}

/// [`run_source_with`] under a given native-tier mode (`None`: the machine's default), with the
/// counters of the native tier in `Outcome::native`. For tests that compare the tiers.
#[doc(hidden)] // testing only, no stability promise
pub fn run_source_native(
    src: &str,
    options: &Options,
    mode: Option<crate::machine::NativeMode>,
) -> Outcome {
    let floats: Rc<RefCell<Vec<u64>>> = Rc::default();
    let checked = if options.observe_floats {
        let body = "fn observe(x: float)\n";
        let text = format!(
            "{}\n{body}",
            colibri_check::host::header_line("host", &colibri_check::host::body_hash(body), &[])
        );
        let env = HostEnv::from_text(&text).expect("the interface of `observe` parses");
        check_source_against(src, DEFAULT_STACK_BUDGET, &env)
    } else {
        check_source(src)
    };
    let (program, sources) = match checked {
        Ok(ok) => ok,
        Err(errors) => {
            let o = Outcome {
                panic: Some(errors),
                compile_error: true,
                ..Outcome::default()
            };
            return o;
        }
    };
    let out = Shared::default();
    let mut machine = Machine::new(Box::new(out.clone()), options.max_call_depth);
    machine
        .core_mut()
        .set_instruction_budget(options.instruction_budget);
    if options.trace_drops {
        machine.core_mut().set_trace_drops(true);
    }
    if let Some(mode) = mode {
        machine.set_native(mode);
    }
    #[cfg(native_tier)]
    machine.set_native_cost_gate(options.native_cost_gate);
    #[cfg(native_tier)]
    machine.set_native_inline(options.native_inline);
    #[cfg(all(native_tier, feature = "native-test-env"))]
    {
        machine.set_native_instrument(true);
        if options.native_stress > 0 {
            machine.set_native_stress(options.native_stress);
        }
    }
    machine.leaf_off = options.no_leaf;
    machine.set_debug(options.debug);
    if let Some(every) = options.safepoint_slice.and_then(std::num::NonZeroU32::new) {
        machine
            .core_mut()
            .want_safepoints(colibri_core::safepoint::SafepointKind::Profiler, every);
    }
    machine.load(&program);
    if options.observe_floats {
        let id = program
            .host_fns
            .iter()
            .position(|h| h.name == "observe" || h.name.ends_with(".observe"))
            .expect("the program has `observe`");
        let log = Rc::clone(&floats);
        machine.set_host_fn(
            colibri_check::hir::HostFnId(id as u32),
            Rc::new(move |_m, _f, args| {
                let Value::Float(x) = &args[0] else {
                    unreachable!("`observe` takes a float")
                };
                log.borrow_mut().push(x.to_bits());
                Ok(Value::Unit)
            }),
        );
    }
    if options.profile {
        machine.start_profile(crate::profile::ProfileWeight::Steps);
    }
    let mut fiber = VmFiber::new();
    let mut failure = machine.run_module(&mut fiber).err();
    if failure.is_none()
        && let Some(main) = program.main
    {
        match machine.call(&mut fiber, main, Vec::new()) {
            Ok(value) => machine.release_in_entry(value),
            Err(info) => failure = Some(info),
        }
    }
    machine.core_mut().flush();
    let steps = machine.core().steps_used();
    let leaf_runs = machine.leaf_runs;
    let safepoints = machine
        .core()
        .safepoint_hits(colibri_core::safepoint::SafepointKind::Profiler);
    let native = machine.native_stats();
    let profile = machine
        .finish_profile(&|span| Some((String::new(), line_of(&sources, span).unwrap_or(0))))
        .map_or_else(Vec::new, |p| {
            p.samples
                .into_iter()
                .map(|s| (s.stack, s.line, s.weight))
                .collect()
        });
    machine.shutdown();
    let drops = machine.core_mut().take_trace();
    let (panic, trace) = match failure {
        Some(info) => {
            let message = info
                .notes
                .iter()
                .fold(info.message.clone(), |m, n| format!("{m}\nnote: {n}"));
            let trace = info
                .stack
                .iter()
                .map(|t| (t.function.clone(), line_of(&sources, t.span).unwrap_or(0)))
                .collect();
            (Some(message), trace)
        }
        None => (None, Vec::new()),
    };
    let stdout = String::from_utf8_lossy(&out.0.borrow()).into_owned();
    Outcome {
        stdout,
        panic,
        trace,
        drops,
        floats: floats.take(),
        compile_error: false,
        steps,
        leaf_runs,
        safepoints,
        native,
        profile,
    }
}
