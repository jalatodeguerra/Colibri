//! `runner_main`: the command line of a project runner (phase 4). A generated runner is a binary
//! that calls it with the project's binding table; it takes the commands that run a program
//! (`run`, with `--leaks` and `--profile`, `test`, `repl`, `debug`) with the flags `colibri`
//! gives them (keep them in step with `main.rs`), and each `Vm` it builds has the bindings
//! registered. It has no `check`, `fmt`, `build` or language server: `colibri` does those.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::bindings::{self, Binding};
use crate::cliargs::{ReplArgs, RunArgs, RunnerFlag, TestArgs, TestExtraArgs};
use crate::on_big_stack;

#[derive(Parser)]
#[command(
    name = "colibri-project-runner",
    version,
    about = "A Colibri project runner"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run a script, or the package in a folder (the current folder by default)
    Run {
        #[command(flatten)]
        args: RunArgs,
        #[command(flatten)]
        runner: RunnerFlag,
    },
    /// Run the `test "name" { .. }` blocks of a script or package
    Test {
        #[command(flatten)]
        args: TestArgs,
        #[command(flatten)]
        extra: TestExtraArgs,
        /// Output test results and timings as JSON
        #[arg(long, conflicts_with = "nocapture")]
        json: bool,
        #[command(flatten)]
        runner: RunnerFlag,
    },
    /// Start an interactive session
    Repl {
        #[command(flatten)]
        args: ReplArgs,
        #[command(flatten)]
        runner: RunnerFlag,
    },
    /// Debug adapter on standard input and output
    Debug,
    /// Writes `<key>.cbi` for each binding into DIR (`colibri bindings` calls this)
    #[command(name = "__write-interfaces", hide = true)]
    WriteInterfaces { dir: PathBuf },
}

/// Whether the words before the first `--` name no FILE (see `cliargs::file_after_dashes`).
fn no_file_before(argv: &[std::ffi::OsString]) -> bool {
    matches!(
        Cli::try_parse_from(argv),
        Ok(Cli {
            command: Command::Run {
                args: RunArgs { file: None, .. },
                ..
            },
        })
    )
}

/// An executable made by `colibri build` is a program, not the tool: it runs what it holds and
/// every argument is the program's.
pub fn run_built(pack: crate::pack::Pack, file: std::fs::File) -> ExitCode {
    crate::set_build_cfg(pack.cfg.clone());
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    on_big_stack(move || crate::runcmd::run_pack(pack, file, args))
}

/// The `main` of a project runner: parses the command line and runs it with `table` registered
/// in every `Vm`, the main one and the isolates of thread tasks.
///
/// It must be the first thing `main` does, before any thread starts: it removes two variables of
/// the process's environment (`std::env::remove_var`), which is sound only while no other thread
/// can read the environment. The `main` that `colibri` generates calls nothing before it.
#[allow(unsafe_code)] // `remove_var`, before any thread of ours
pub fn runner_main(table: &'static [Binding]) -> ExitCode {
    // Keeps the version marker `colibri build --runner` looks for in the binary.
    std::hint::black_box(crate::platform::own_version());
    bindings::install(table);
    // What this runner was started with is not for the programs it runs: a program that starts
    // `colibri run` of another package with bindings must see a `colibri` that delegates.
    // SAFETY: nothing else runs yet (the big stack and the workers start later).
    unsafe {
        std::env::remove_var(crate::delegate::GUARD);
    }
    // Under `run --watch` of a supervisor: end with it.
    crate::supervise::die_with_parent();
    // A program made by `colibri build` with this runner holds its pack: it runs it, and every
    // argument is the program's (as in `colibri`).
    match crate::pack::read_own() {
        Ok(None) => {}
        Ok(Some((pack, file))) => return run_built(pack, file),
        Err(message) => {
            eprintln!("error: {message}");
            return ExitCode::from(1);
        }
    }
    let cli = Cli::parse();
    // A binding that cannot register (a clash, a panic) is said once, here, instead of being
    // found by whichever `Vm` is built first.
    if let Err(e) = bindings::register_all(&mut std_vm(), table) {
        eprintln!("error: {e}");
        return ExitCode::from(1);
    }
    on_big_stack(move || match cli.command {
        Command::Run {
            runner: _,
            args:
                RunArgs {
                    file,
                    watch,
                    args,
                    leaks,
                    profile,
                    profile_weight,
                    profile_rc,
                    deny,
                    build,
                    deps,
                },
        } => {
            crate::set_build_cfg(build.cfg());
            crate::set_native(build.native_mode());
            crate::set_deny_warnings(deny.deny_warnings);
            // As in `colibri`: `run -- build` passes `build` to the program.
            let (file, args) = crate::cliargs::file_after_dashes(file, args, no_file_before);
            let file = file.unwrap_or_else(|| PathBuf::from("."));
            if watch {
                match crate::depscmd::prepare(&file, deps) {
                    Ok(()) => crate::watch::run(&file, args),
                    Err(code) => code,
                }
            } else {
                let profile = profile.map(|f| crate::profilecmd::Options::new(&f, profile_weight));
                crate::runcmd::run(&file, args, leaks, deps, profile.as_ref(), profile_rc)
            }
        }
        Command::Test {
            runner: _,
            args:
                TestArgs {
                    file,
                    filter,
                    budget,
                    nocapture,
                    leaks,
                    profile,
                    profile_weight,
                    profile_rc,
                    deny,
                    build,
                    deps,
                },
            extra:
                TestExtraArgs {
                    fail_fast,
                    list,
                    exact,
                    realtime,
                },
            json,
        } => {
            crate::set_build_cfg(build.cfg());
            crate::set_native(build.native_mode());
            crate::set_deny_warnings(deny.deny_warnings);
            crate::testcmd::run_with(
                &crate::testcmd::Options {
                    path: file.unwrap_or_else(|| PathBuf::from(".")),
                    filter,
                    budget,
                    nocapture,
                    leaks,
                    deps,
                    profile: profile.map(|f| crate::profilecmd::Options::new(&f, profile_weight)),
                    profile_rc,
                },
                crate::testcmd::ExtraOptions {
                    fail_fast,
                    list,
                    exact,
                    json,
                    realtime,
                },
            )
        }
        Command::Repl {
            args: ReplArgs { build },
            runner: _,
        } => {
            crate::set_build_cfg(build.cfg());
            crate::set_native(build.native_mode());
            crate::repl::run()
        }
        Command::Debug => crate::debugcmd::run_local(),
        Command::WriteInterfaces { dir } => write_interfaces(&dir, table),
    })
}

/// A `Vm` with the standard library, like the real ones: a binding may use its types.
fn std_vm() -> colibri_runtime::Vm {
    let mut vm = colibri_runtime::Vm::builder().build();
    colibri_std::install(&mut vm).expect("the standard library registers into a new Vm");
    vm
}

/// Registers each binding into a `Vm` with the standard library and writes its module's interface to `dir/<name>.cbi`.
fn write_interfaces(dir: &std::path::Path, table: &[Binding]) -> ExitCode {
    let mut vm = std_vm();
    if let Err(e) = bindings::register_all(&mut vm, table) {
        eprintln!("error: {e}");
        return ExitCode::from(1);
    }
    if let Err(e) = std::fs::create_dir_all(dir) {
        eprintln!("error: cannot create `{}`: {e}", dir.display());
        return ExitCode::from(1);
    }
    for binding in table {
        let path = dir.join(format!("{}.cbi", binding.name));
        if let Err(e) = vm.module(binding.name).write_interface(&path) {
            eprintln!("error: cannot write `{}`: {e}", path.display());
            return ExitCode::from(1);
        }
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cliargs::NativeArg;

    #[test]
    fn runner_cli_parses_test_extra_flags_json_and_native() {
        let cli = Cli::try_parse_from([
            "colibri-project-runner",
            "test",
            "--json",
            "--list",
            "--exact",
            "-x",
            "--native=off",
        ])
        .expect("runner test flags should parse");
        match cli.command {
            Command::Test {
                args, extra, json, ..
            } => {
                assert!(json);
                assert!(extra.list);
                assert!(extra.exact);
                assert!(extra.fail_fast);
                assert_eq!(args.build.native, Some(NativeArg::Off));
                assert_eq!(
                    args.build.native_mode(),
                    Some(colibri_runtime::NativeMode::Off)
                );
            }
            _ => panic!("expected Command::Test"),
        }

        // `--json` conflicts with `--nocapture`, matching `colibri test`.
        assert!(
            Cli::try_parse_from(["colibri-project-runner", "test", "--json", "--nocapture"])
                .is_err()
        );

        let repl = Cli::try_parse_from(["colibri-project-runner", "repl", "--native=off"])
            .expect("runner repl --native=off should parse");
        match repl.command {
            Command::Repl { args, .. } => {
                assert_eq!(args.build.native, Some(NativeArg::Off));
            }
            _ => panic!("expected Command::Repl"),
        }
    }
}
