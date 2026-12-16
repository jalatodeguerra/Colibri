//! `colibri check`: type-check a script or package without running it.

use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use colibri_runtime as colibri;

use crate::depscmd::{self, DepFlags};

/// Checks `file`, printing every diagnostic to stderr. `Err` is the exit code to stop with.
/// With `all_modules`, a package's modules that its entry does not import are checked too
/// (`colibri check`). With `realtime_report`, the `@realtime` report (what each such function
/// uses, calls and is refused) is printed to stdout after the diagnostics.
pub fn check(
    file: &Path,
    interface_files: &[PathBuf],
    all_modules: bool,
    deps: DepFlags,
    realtime_report: bool,
) -> Result<(), ExitCode> {
    if is_web() {
        check_with(
            file,
            interface_files,
            all_modules,
            deps,
            realtime_report,
            &mut colibri_std::web_interface,
        )
    } else {
        check_with(
            file,
            interface_files,
            all_modules,
            deps,
            realtime_report,
            &mut colibri_std::interface,
        )
    }
}

/// Whether the program is checked for a page (`--web`): the standard library is the web's.
fn is_web() -> bool {
    crate::build_cfg().os == colibri::WEB_OS
}

/// What a program for this platform may use. The tool trusts what it checks (EMBEDDING §5), so
/// everything is granted; a page has no files, network or foreign functions to grant, so it gets
/// `os` (which implies `clock`, for its clocks).
pub(crate) fn granted() -> colibri::CapSet {
    if is_web() {
        std::iter::once(colibri::Cap::Os).collect()
    } else {
        colibri::CapSet::all()
    }
}

/// [`check`] with the source of the standard library's interfaces: it is asked for the
/// `std.*` modules the program imports, and only those.
pub fn check_with(
    file: &Path,
    interface_files: &[PathBuf],
    all_modules: bool,
    deps: DepFlags,
    realtime_report: bool,
    std_interface: &mut dyn FnMut(&str) -> Option<colibri::Interface>,
) -> Result<(), ExitCode> {
    // Git dependencies are fetched and locked here, and nowhere else (the loader only reads).
    depscmd::prepare(file, deps)?;
    check_on(
        &colibri::DiskFs,
        file,
        interface_files,
        all_modules,
        realtime_report,
        std_interface,
    )
}

/// [`check_with`] without the dependency step, reading through `fs` (`colibri build` checks
/// through a recording file system to learn which files the program is made of).
pub fn check_on(
    fs: &dyn colibri::SourceFs,
    file: &Path,
    interface_files: &[PathBuf],
    all_modules: bool,
    realtime_report: bool,
    std_interface: &mut dyn FnMut(&str) -> Option<colibri::Interface>,
) -> Result<(), ExitCode> {
    let color = io::stderr().is_terminal();
    let mut interfaces = Vec::new();
    for path in interface_files {
        match colibri::Interface::read(path) {
            Ok(interface) => interfaces.push(interface),
            Err(e) => {
                eprint!("{}", e.render(color));
                return Err(ExitCode::from(1));
            }
        }
    }
    let config = colibri::CheckConfig {
        stack_budget: crate::NATIVE_STACK_BUDGET,
        interfaces,
        caps: granted(),
        cfg: crate::build_cfg(),
        sources: colibri_std::sources(),
    };
    // The loader needs the names of the standard modules; their interfaces are built for the
    // ones the program imports.
    let names: Vec<String> = colibri_std::MODULES
        .iter()
        .map(|m| format!("std.{m}"))
        .collect();
    match colibri::check_path_lazy_on(fs, file, &config, all_modules, &names, std_interface) {
        Ok(report) => {
            eprint!("{}", report.render(color));
            if realtime_report {
                print!("{}", realtime_text(&report));
            }
            let warnings = report.diagnostics.iter().filter(|d| !d.is_error()).count();
            if report.has_errors() {
                Err(ExitCode::from(1))
            } else if crate::deny_warnings() && warnings > 0 {
                crate::say_warnings_denied(warnings);
                Err(ExitCode::from(1))
            } else {
                Ok(())
            }
        }
        Err(e) => {
            eprint!("{}", e.render(color));
            if realtime_report {
                print!("{NO_REPORT}");
            }
            Err(ExitCode::from(1))
        }
    }
}

/// What `--realtime-report` prints for a program that does not check, or cannot be read.
const NO_REPORT: &str = "@realtime report: none, the program has errors that stop the pass\n";

/// What `--realtime-report` prints for a checked program: the report of the `@realtime` pass, or
/// one line that says why there is none.
fn realtime_text(report: &colibri::Report) -> String {
    match &report.realtime {
        Some(realtime) => realtime.render(&report.sources),
        None if report.has_errors() => NO_REPORT.to_string(),
        None => "@realtime report: no `@realtime` functions in this program\n".to_string(),
    }
}
