//! `colibri test`: finds the `test "name" { .. }` blocks of a script or package and runs each
//! one from a fresh state (ARCHITECTURE §15).

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use colibri_runtime as colibri;

use crate::leakcmd::{self, LeakMode};

/// The instruction budget of one test when `--budget` is not given.
pub const DEFAULT_BUDGET: u64 = 100_000_000;

/// What `colibri test` was asked to do.
pub struct Options {
    /// A script file, or a package folder (the current folder by default).
    pub path: PathBuf,
    /// Run only the tests whose `module::name` contains this text.
    pub filter: Option<String>,
    /// Steps one test may take; 0 is unlimited.
    pub budget: u64,
    /// Let a test's `print` output through at once instead of keeping it for failures.
    pub nocapture: bool,
    /// Report the cycles each test leaks (`--leaks`); `Error` fails the test.
    pub leaks: Option<crate::leakcmd::LeakMode>,
    /// `--locked` and `--offline` for git dependencies.
    pub deps: crate::depscmd::DepFlags,
    /// Profile the tests (`--profile`): one profile for the whole run.
    pub profile: Option<crate::profilecmd::Options>,
    /// Count reference-count traffic by line (`--profile-rc`): one report for the whole run.
    pub profile_rc: bool,
}

/// Additional options for `colibri test` (`--fail-fast`, `--list`, `--exact`, `--json`).
#[derive(Clone, Copy, Debug, Default)]
pub struct ExtraOptions {
    /// Stop running remaining tests after the first failure.
    pub fail_fast: bool,
    /// Print matching test names (one per line) and exit without running any test.
    pub list: bool,
    /// Match `filter` against the exact `module::name` instead of substring.
    pub exact: bool,
    /// Emit test results and timings as JSON instead of human-readable text.
    pub json: bool,
    /// The debug audit of `@realtime` code (`--realtime`, design 6.4): see [`crate::rtaudit`].
    pub realtime: bool,
}

/// The `Vm` of `colibri test`: what the tests print (and what the workers of their thread tasks
/// print) is collected in `captured`, unless `--nocapture` lets it through to the terminal. What
/// they write with `io.eprint` and `io.eprintln` is collected there too, so that a passing test
/// stays quiet on standard error as well and a failing one shows both.
#[doc(hidden)]
pub fn build_test_vm(options: &Options, captured: &colibri::SyncBuffer) -> colibri::Vm {
    build_test_vm_with(options, captured, None)
}

/// [`build_test_vm`] with the calls into `@realtime` functions audited by `audit` (the VM then
/// runs the interpreter, compiling everything at load so that no compile happens inside a call,
/// except of a body over the VM's limits, whose call then panics).
#[doc(hidden)]
pub fn build_test_vm_with(
    options: &Options,
    captured: &colibri::SyncBuffer,
    audit: Option<std::rc::Rc<crate::rtaudit::Auditor>>,
) -> colibri::Vm {
    let mut builder = crate::vm_builder()
        .allow_all()
        .track_leaks(options.leaks.is_some());
    if let Some(audit) = audit {
        builder = builder
            .native(colibri::NativeMode::Off)
            .compile_all_at_load(true)
            .realtime_audit(audit);
    }
    if !options.nocapture {
        builder = builder.stdout_shared(Box::new(captured.clone()));
    }
    let assets = crate::assets::factory_for_entry(&options.path);
    let config = colibri_std::StdConfig {
        assets: Some(assets()),
        program_dir: crate::assets::program_dir(&options.path),
        ..colibri_std::StdConfig::default()
    };
    let mut worker = colibri_std::WorkerStd::from_config(&config).with_assets(move || assets());
    if !options.nocapture {
        let captured = captured.clone();
        worker = worker.with_stderr(move || Box::new(captured.clone()));
    }
    let mut vm =
        crate::build_vm_with_worker_std(builder, config, worker, crate::bindings::installed());
    if !options.nocapture {
        colibri_std::set_stderr(&mut vm, Box::new(captured.clone()));
    }
    vm
}

/// Runs the tests and prints the report to stdout; the exit code is 1 if the program does not
/// compile or any test fails.
pub fn run(options: &Options) -> ExitCode {
    run_with(options, ExtraOptions::default())
}

/// Runs the tests with additional CLI options (`--fail-fast`, `--list`, `--exact`).
pub fn run_with(options: &Options, extra: ExtraOptions) -> ExitCode {
    let stderr_color = io::stderr().is_terminal();
    if let Err(code) = crate::depscmd::prepare(&options.path, options.deps) {
        return code;
    }
    let captured = colibri::SyncBuffer::new();
    let audit = match audit_for(extra) {
        Ok(audit) => audit,
        Err(code) => return code,
    };
    let mut vm = build_test_vm_with(options, &captured, audit.clone());
    if !extra.list && options.profile_rc {
        // Before the load: the counting is part of the code that gets compiled.
        crate::profilecmd::start_rc(&mut vm);
    }
    if let Err(e) = vm.load_tests(&options.path) {
        eprint!("{}", e.render(stderr_color));
        return ExitCode::from(1);
    }
    if let (Some(audit), Some(program)) = (&audit, vm.program_shared()) {
        audit.attach(program, vm.sources_shared());
    }
    // After loading: checking the program is not the tests' time.
    if !extra.list
        && let Some(profile) = &options.profile
    {
        crate::profilecmd::start(&mut vm, profile);
    }
    let warnings = vm.render_warnings(stderr_color);
    if !warnings.is_empty() {
        eprint!("{warnings}");
        if crate::deny_warnings() {
            crate::say_warnings_denied(vm.warnings().len());
            return ExitCode::from(1);
        }
    }
    vm.set_instruction_budget((options.budget > 0).then_some(options.budget));

    // A script's tests are not run by a folder: its initialisers would run.
    let mut skipped: Vec<(String, usize)> = Vec::new();
    for t in vm.skipped_tests().into_iter().filter(|t| t.root) {
        match skipped.iter_mut().find(|(f, _)| *f == t.file) {
            Some((_, n)) => *n += 1,
            None => skipped.push((t.file, 1)),
        }
    }
    for (file, n) in &skipped {
        eprintln!(
            "skipped {n} test{} in {file}: a script's tests run with `colibri test {file}`",
            if *n == 1 { "" } else { "s" }
        );
    }

    let all: Vec<colibri::TestInfo> = vm.tests().into_iter().filter(|t| t.root).collect();
    let selected: Vec<&colibri::TestInfo> = all
        .iter()
        .filter(|t| match options.filter.as_deref() {
            None => true,
            Some(f) if extra.exact => full_name(t) == f,
            Some(f) => full_name(t).contains(f),
        })
        .collect();
    let filtered_out = all.len() - selected.len();

    if extra.list {
        let mut out = io::stdout();
        if extra.json {
            let tests: Vec<serde_json::Value> = selected
                .iter()
                .map(|test| {
                    serde_json::json!({
                        "name": full_name(test),
                        "file": test.file,
                    })
                })
                .collect();
            let payload = serde_json::json!({
                "tests": tests,
                "filtered_out": filtered_out,
            });
            let _ = writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(&payload).unwrap_or_default()
            );
        } else {
            for test in &selected {
                let _ = writeln!(out, "{}", full_name(test));
            }
        }
        let _ = out.flush();
        drop(vm);
        return ExitCode::SUCCESS;
    }

    let color = io::stdout().is_terminal();
    let mut out = io::stdout();
    if !extra.json {
        let _ = writeln!(
            out,
            "running {} test{}",
            selected.len(),
            if selected.len() == 1 { "" } else { "s" }
        );
    }
    let suite_start = std::time::Instant::now();
    let mut seen = leakcmd::Seen::default();
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut failures: Vec<(String, String, String)> = Vec::new();
    let mut json_tests: Vec<serde_json::Value> = Vec::new();
    for test in selected {
        let name = full_name(test);
        let test_start = std::time::Instant::now();
        let result = vm.run_test(test.id);
        let duration_ms = round_ms(test_start.elapsed());
        let output = captured.take();
        // A cycle a test leaks stays leaked, so only the ones it added are its own.
        let leaked = options
            .leaks
            .map(|mode| (mode, seen.new_leaks(&vm)))
            .filter(|(_, found)| !found.is_empty());
        if let Some((LeakMode::Warn, found)) = &leaked {
            eprint!("{}", leakcmd::render(found, LeakMode::Warn, stderr_color));
        }
        match result {
            Ok(()) if matches!(&leaked, Some((LeakMode::Error, _))) => {
                failed += 1;
                let found = leaked.map(|(_, f)| f).unwrap_or_default();
                let details = leakcmd::render(&found, LeakMode::Error, false);
                if extra.json {
                    json_tests.push(json_test_entry(
                        &name,
                        &test.file,
                        "failed",
                        duration_ms,
                        Some(&details),
                        &output,
                    ));
                } else {
                    let _ = writeln!(out, "test {name} ... {}", paint("FAILED", "31", color));
                    failures.push((name, output, details));
                }
            }
            Ok(()) => {
                passed += 1;
                if extra.json {
                    json_tests.push(json_test_entry(
                        &name,
                        &test.file,
                        "ok",
                        duration_ms,
                        None,
                        &output,
                    ));
                } else {
                    let _ = writeln!(out, "test {name} ... {}", paint("ok", "32", color));
                }
            }
            Err(e) => {
                failed += 1;
                if extra.json {
                    let details = describe(&e, false);
                    json_tests.push(json_test_entry(
                        &name,
                        &test.file,
                        "failed",
                        duration_ms,
                        Some(&details),
                        &output,
                    ));
                } else {
                    let _ = writeln!(out, "test {name} ... {}", paint("FAILED", "31", color));
                    failures.push((name, output, describe(&e, color)));
                }
            }
        }
        if !extra.json {
            let _ = out.flush();
        }
        if extra.fail_fast && failed > 0 {
            break;
        }
    }
    if !extra.json && !failures.is_empty() {
        let _ = writeln!(out, "\nfailures:");
        for (name, output, details) in &failures {
            let _ = writeln!(out, "\n---- {name} ----");
            if !output.is_empty() {
                let _ = write!(out, "{output}");
                if !output.ends_with('\n') {
                    let _ = writeln!(out);
                }
            }
            let _ = write!(out, "{details}");
        }
    }
    if let Some(profile) = &options.profile {
        crate::profilecmd::finish(&mut vm, profile);
    }
    if options.profile_rc {
        crate::profilecmd::finish_rc(&mut vm);
    }
    if extra.json {
        let duration_ms = round_ms(suite_start.elapsed());
        let payload = serde_json::json!({
            "tests": json_tests,
            "summary": {
                "passed": passed,
                "failed": failed,
                "total": passed + failed,
                "filtered_out": filtered_out,
                "duration_ms": duration_ms,
            }
        });
        let _ = writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_default()
        );
    } else {
        let mut summary = format!("\n{passed} passed, {failed} failed");
        if filtered_out > 0 {
            summary.push_str(&format!(" ({filtered_out} filtered out)"));
        }
        let _ = writeln!(out, "{summary}");
    }
    let _ = out.flush();
    if let Some(audit) = &audit {
        // On stderr, so that stdout (and `--json`) is the same shape as without `--realtime`.
        for line in audit.report() {
            eprintln!("{line}");
        }
    }
    drop(vm);
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

/// The auditor of `--realtime`, or `None` without it; `Err` when this binary cannot count.
fn audit_for(
    extra: ExtraOptions,
) -> Result<Option<std::rc::Rc<crate::rtaudit::Auditor>>, ExitCode> {
    if !extra.realtime {
        return Ok(None);
    }
    if !crate::rtaudit::installed() {
        eprintln!(
            "error: `--realtime` needs the allocation counter, which this `colibri` was built without: build it with `--features rtaudit` (the counter and the interpreter) or `--features aot` (and the comparison with compiled code)"
        );
        return Err(ExitCode::from(2));
    }
    if !cfg!(feature = "aot") {
        eprintln!(
            "realtime: the comparison with compiled code is unavailable (this `colibri` was built without the `aot` feature); the interpreter runs with the allocation counter"
        );
    }
    Ok(Some(crate::rtaudit::Auditor::new()))
}

fn round_ms(elapsed: std::time::Duration) -> f64 {
    (elapsed.as_secs_f64() * 1_000_000.0).round() / 1_000.0
}

fn json_test_entry(
    name: &str,
    file: &str,
    status: &str,
    duration_ms: f64,
    error: Option<&str>,
    output: &str,
) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    map.insert("name".to_string(), serde_json::Value::from(name));
    map.insert("file".to_string(), serde_json::Value::from(file));
    map.insert("status".to_string(), serde_json::Value::from(status));
    map.insert(
        "duration_ms".to_string(),
        serde_json::Value::from(duration_ms),
    );
    map.insert(
        "error".to_string(),
        error.map_or(serde_json::Value::Null, serde_json::Value::from),
    );
    if !output.is_empty() {
        map.insert("output".to_string(), serde_json::Value::from(output));
    }
    serde_json::Value::Object(map)
}

/// `module::name`, what the report shows and `--filter` matches.
fn full_name(test: &colibri::TestInfo) -> String {
    format!("{}::{}", test.module, test.name)
}

/// The failure as the report prints it: the panic message with its location and stack, the
/// error a test returned, or the exhausted budget.
fn describe(error: &colibri::Error, color: bool) -> String {
    let mut text = error.render(color);
    match error {
        colibri::Error::TestReturnedErr { .. } => {
            text = format!("the test returned an error\n{text}");
        }
        colibri::Error::BudgetExhausted { notes, .. } if !notes.is_empty() => {
            // The call that used the budget up was one large call, not a loop.
            text.push_str(
                "hint: that is one large call, not necessarily a loop; raise the limit with `--budget <steps>` (0 is unlimited)\n",
            );
        }
        colibri::Error::BudgetExhausted { .. } => {
            text.push_str(
                "hint: an endless loop? raise the limit with `--budget <steps>` (0 is unlimited)\n",
            );
        }
        _ => {}
    }
    text
}

fn paint(text: &str, code: &str, color: bool) -> String {
    if color {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}
