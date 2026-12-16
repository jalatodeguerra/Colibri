//! The `colibri` command line tool.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use colibri_lang::cliargs::{
    BuildFlags, FmtArgs, NewArgs, ReplArgs, RunArgs, TestArgs, TestExtraArgs,
};
use colibri_lang::depscmd::{self, DepFlags};
use colibri_lang::on_big_stack;

mod clean;

// The system allocator is a large share of the time of the allocation-heavy programs (`objs`, `strings`,
// `map`); mimalloc is faster. Only the binary chooses: a library cannot pick an allocator for its host.
#[cfg(all(not(target_family = "wasm"), not(feature = "rtaudit")))]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

// With the `rtaudit` feature (and so with `aot`) it is wrapped by the counters of
// `colibri test --realtime`. They are a feature of their own because the wrapper is a check in
// every allocation and free of the process, which a `colibri` that never audits should not pay
// (measured: +3 to 4 instructions per allocation, 0.5% to 4% of a run, and 540 KB of code when the
// wrapper is inlined at every allocation site).
#[cfg(all(not(target_family = "wasm"), feature = "rtaudit"))]
#[global_allocator]
static ALLOC: colibri_lang::rtaudit::Audit<mimalloc::MiMalloc> =
    colibri_lang::rtaudit::Audit(mimalloc::MiMalloc);

#[derive(Parser)]
#[command(name = "colibri", version, about = "The Colibri programming language")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run a Colibri script, or the package in a folder (the current folder by default)
    Run {
        #[command(flatten)]
        args: colibri_lang::cliargs::RunArgs,
        #[command(flatten)]
        runner: colibri_lang::cliargs::RunnerFlag,
    },
    /// Write one executable that holds a script or package, its dependencies and the standard
    /// library, and runs it when started: `colibri build app -o app-bin`. It is a copy of this
    /// `colibri` with the program's source files appended, so it needs no `colibri` and no
    /// source files where it runs, and it runs like `colibri run` (the same output, exit
    /// codes and `os.args()`, every capability granted). Arguments given to it go to the
    /// program, never to `colibri`. The program is checked first; git dependencies are
    /// resolved as for `run`. It runs on the platform of this `colibri`, unless `--target` and
    /// `--runner` name another. A package with `[rust-dependencies]` is built with a release
    /// runner that has them built in (cargo builds it, once, then it is cached); for another
    /// platform `--runner` is a project runner built on that one. `--lib` writes a shared
    /// library instead, from a library runner. With `--web` it writes a
    /// folder for a static web server instead (`index.html`, `colibri.js`, `colibri.wasm`,
    /// `app.pack`): the program runs in the page, which shows what it prints
    Build {
        /// A script, or a package folder (the current folder by default)
        file: Option<PathBuf>,
        /// Where to write the executable (by default the name of the script, or of the
        /// package folder, in the current folder); with `--web`, the folder (`NAME-web` by
        /// default)
        #[arg(short, long, value_name = "FILE")]
        output: Option<PathBuf>,
        /// Build for a web page instead of an executable: the program is checked against the
        /// standard library a page has (`os` is `"web"`; `fs`, `os`, `io`, `process`, `net`,
        /// `http` and `task.run` are errors), and the output is a folder to serve
        #[arg(long, conflicts_with_all = ["target", "runner"])]
        web: bool,
        /// With `--web`: use this `colibri.wasm` (or its gzip) as the page's runner instead of
        /// the one inside this `colibri`; for a runner just built from `crates/colibri-web`
        #[arg(long, value_name = "FILE", requires = "web")]
        web_runner: Option<PathBuf>,
        /// Build for another platform (linux, macos or windows, then x86_64 or aarch64:
        /// `linux-aarch64`). Needs `--runner`, and `@when(os == ..)` and `@when(arch == ..)`
        /// are decided for this platform
        #[arg(long, value_name = "PLATFORM")]
        target: Option<colibri_lang::platform::Target>,
        /// A `colibri` of the target's platform and of this version, to copy as the runner
        /// (get it from the release of that version). Needs `--target`, except with `--lib`
        /// (then this platform is the default). It is never downloaded
        #[arg(long, value_name = "FILE")]
        runner: Option<PathBuf>,
        /// Write a shared library (`.so`, `.dll` or `.dylib`) instead of an executable: the
        /// program is appended to a library runner, a library built to carry one, which
        /// `--runner` names. Needs `--runner`; `--target` defaults to this platform. The output is `NAME.so` (`.dll`, `.dylib`) unless `-o`
        /// says another
        #[arg(long, conflicts_with = "web")]
        lib: bool,
        #[command(flatten)]
        build: BuildFlags,
        #[command(flatten)]
        deps: DepFlags,
    },
    /// Compile the `@realtime` code of a program to an object file for a plugin to link, with the
    /// pack that goes with it: `colibri build-rt app --fn process --object app.o --pack app.pack`.
    /// The program is checked first (nothing of it runs). The roots are functions (`--fn`) and the
    /// methods of every class that implements an interface (`--implements Iface:method`); the
    /// object holds their call graph, the program hash (of the pack, this version and every option
    /// that changes the code), a budget per entry, and passes the checks of the build: no
    /// undefined symbol, a static stack bound under the limit. A form that cannot be compiled is
    /// an error that names the function, line, pc and instruction. The same inputs give the same
    /// two files. Needs a `colibri` built with `--features aot`
    BuildRt(colibri_lang::rtbuild::BuildRtCommand),
    /// Type-check a Colibri script or package without running it
    Check {
        file: Option<PathBuf>,
        #[command(flatten)]
        deny: colibri_lang::cliargs::DenyFlag,
        /// Check for a web page, as `colibri build --web` does: `os` is `"web"` and only the
        /// standard library of a page is there
        #[arg(long)]
        web: bool,
        /// An interface file (`.cbi`) describing what the embedding program provides; may be
        /// given more than once
        #[arg(long = "interface", value_name = "FILE")]
        interfaces: Vec<PathBuf>,
        /// Print what each `@realtime` function uses, calls and is refused (to stdout, after
        /// the diagnostics); refusals are errors as without the flag
        #[arg(long)]
        realtime_report: bool,
        #[command(flatten)]
        build: BuildFlags,
        #[command(flatten)]
        deps: DepFlags,
    },
    /// Format Colibri source files in place (`-` formats stdin to stdout)
    Fmt {
        #[command(flatten)]
        args: FmtArgs,
    },
    /// Run the `test "name" { .. }` blocks of a script or package (the current folder by
    /// default); a failing test does not stop the others
    Test {
        #[command(flatten)]
        args: colibri_lang::cliargs::TestArgs,
        #[command(flatten)]
        extra: TestExtraArgs,
        /// Output test results and timings as JSON
        #[arg(long, conflicts_with = "nocapture")]
        json: bool,
        #[command(flatten)]
        runner: colibri_lang::cliargs::RunnerFlag,
    },
    /// Resolve the git dependencies of a package again (branches, tags and default branches
    /// move) and write the new commits to `colibri.lock`
    Update {
        /// Only these dependencies (by name, transitive ones too); default: all of them
        names: Vec<String>,
        /// The package folder
        #[arg(long, value_name = "DIR", default_value = ".")]
        path: PathBuf,
        #[command(flatten)]
        deps: DepFlags,
    },
    /// Create a new package in a folder named after it: a `colibri.toml`, a `main.colibri`
    /// (or `lib.colibri` with `--lib`) that prints a greeting, and a test
    New {
        #[command(flatten)]
        args: NewArgs,
    },
    /// Start an interactive session: type statements, expressions and declarations; values
    /// and declarations persist (`:help` lists the commands; input piped to stdin is read
    /// line by line without a prompt)
    Repl {
        #[command(flatten)]
        args: colibri_lang::cliargs::ReplArgs,
        #[command(flatten)]
        runner: colibri_lang::cliargs::RunnerFlag,
    },
    /// Build the project runner for the `[rust-dependencies]` of a package (once, then cached;
    /// this is the one command besides `run`, `test` and the like that calls cargo) and write
    /// each binding's interface, `<key>.cbi`, next to the `colibri.toml` that declares the key.
    /// With `--check`, write nothing and exit with 1 if an interface is out of date
    Bindings {
        /// The package folder
        path: Option<PathBuf>,
        /// Build the runner as `colibri build` does (fat LTO) instead of for `colibri run`
        #[arg(long)]
        release: bool,
        /// Also copy the runner to FILE
        #[arg(short, long, value_name = "FILE")]
        output: Option<PathBuf>,
        /// Change nothing; exit with 1 if an interface would change
        #[arg(long)]
        check: bool,
        #[command(flatten)]
        deps: DepFlags,
    },
    /// Remove cached Colibri runner build artifacts for a project
    Clean {
        /// A package folder or file inside one (the current folder by default)
        path: Option<PathBuf>,
        /// Show what would be removed and how many bytes would be freed without deleting anything
        #[arg(long)]
        dry_run: bool,
    },
    /// Run the language server (LSP) on stdin and stdout
    Lsp,
    /// Debug adapter: speaks the Debug Adapter Protocol on standard input and output, for an
    /// editor to debug a Colibri script or package (breakpoints, stepping, pause, variables).
    /// The program, its arguments and its working folder come from the editor's `launch`
    /// request
    Debug,
    /// Write the standard library reference as Markdown (one page for each module and an index),
    /// generated from the interfaces of the modules; with `--check`, only report whether the
    /// pages already in the folder are current. For the maintainers of the toolchain: the
    /// result is `guide/std` in its repository
    #[command(hide = true)]
    Doc {
        /// The folder to write the pages into
        #[arg(long, value_name = "DIR")]
        std: PathBuf,
        /// Change nothing; exit with 1 and list the pages that are out of date
        #[arg(long)]
        check: bool,
    },
}

/// The platform a web page is: `@when(os == "web")` and `arch == "wasm32"`.
fn web_platform(cfg: &mut colibri_runtime::BuildCfg) {
    cfg.os = colibri_runtime::WEB_OS.to_string();
    cfg.arch = "wasm32".to_string();
}

/// Serves the language server protocol on stdin and stdout.
/// A package with `[rust-dependencies]` runs in its project runner (see `colibri_lang::delegate`).
fn hand_over(file: &Path, runner: Option<&Path>, deps: DepFlags, watch: bool) -> Option<ExitCode> {
    colibri_lang::delegate::delegate(&colibri_lang::delegate::Request {
        file,
        runner,
        deps,
        watch,
    })
}

fn lsp() -> ExitCode {
    let config = colibri_lsp::Config {
        stack_budget: colibri_lang::NATIVE_STACK_BUDGET,
        ..colibri_lsp::Config::default()
    };
    match colibri_lsp::run_stdio(config) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(1)
        }
    }
}

/// `COLIBRI_ENGINE` used to choose between the VM and the tree-walking interpreter. The
/// variable is ignored now; a script that still asks for the interpreter is told once.
fn warn_if_the_removed_engine_is_asked_for() {
    if std::env::var("COLIBRI_ENGINE").is_ok_and(|v| v == "tree") {
        eprintln!(
            "warning: COLIBRI_ENGINE=tree is ignored: the tree-walking interpreter was removed, and the VM runs the program"
        );
    }
}

fn main() -> ExitCode {
    // One seek and one read of 32 bytes tell whether this executable holds a program.
    match colibri_lang::pack::read_own() {
        Ok(None) => {}
        Ok(Some((pack, file))) => return colibri_lang::run_built(pack, file),
        Err(message) => {
            eprintln!("error: {message}");
            return ExitCode::from(1);
        }
    }
    let cli = Cli::parse();
    warn_if_the_removed_engine_is_asked_for();
    // Every command but `new` runs on the big stack: parsing and checking recurse on the Rust
    // stack for deeply nested code, and `update` walks the dependency graph recursively (one
    // level per dependency in a chain, which a git dependency someone else controls can make
    // long). `new` only checks a name and writes a template.
    let command = match cli.command {
        Command::New { args } => return colibri_lang::newcmd::run(&args.name, args.lib),
        other => other,
    };
    on_big_stack(move || match command {
        Command::Check {
            file,
            deny,
            web,
            interfaces,
            realtime_report,
            build,
            deps,
        } => {
            let mut cfg = build.cfg();
            if web {
                web_platform(&mut cfg);
            }
            colibri_lang::set_build_cfg(cfg);
            colibri_lang::set_deny_warnings(deny.deny_warnings);
            match colibri_lang::checkcmd::check(
                &file.unwrap_or_else(|| PathBuf::from(".")),
                &interfaces,
                true,
                deps,
                realtime_report,
            ) {
                Ok(()) => ExitCode::SUCCESS,
                Err(code) => code,
            }
        }
        Command::Build {
            file,
            output,
            web,
            web_runner,
            target,
            runner,
            lib,
            build,
            deps,
        } => {
            let mut cfg = build.cfg();
            if web {
                web_platform(&mut cfg);
                colibri_lang::set_build_cfg(cfg);
                return colibri_lang::webbuild::build(&colibri_lang::webbuild::Options {
                    path: &file.unwrap_or_else(|| PathBuf::from(".")),
                    out: output.as_deref(),
                    deps,
                    runner: web_runner.as_deref(),
                });
            }
            // The files a program reads are chosen by `@when(os == ..)` while it is checked.
            if let Some(target) = target {
                cfg.os = target.os_name().to_string();
                cfg.arch = target.arch_name().to_string();
            }
            colibri_lang::set_build_cfg(cfg);
            let file = file.unwrap_or_else(|| PathBuf::from("."));
            colibri_lang::buildcmd::build(&colibri_lang::buildcmd::Options {
                path: &file,
                out: output.as_deref(),
                deps,
                target,
                runner: runner.as_deref(),
                lib,
            })
        }
        Command::BuildRt(command) => command.run(),
        Command::Run {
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
            runner,
        } => {
            let (file, args) = colibri_lang::cliargs::file_after_dashes(file, args, no_file_before);
            let file = file.unwrap_or_else(|| PathBuf::from("."));
            // Before a runner is built for it: a library has no program to run.
            if let Err(code) = colibri_lang::buildcmd::refuse_library(&file, "run") {
                return code;
            }
            // Watch mode reloads code into a running program, so there is no point before the
            // program starts where a warning could stop it: refuse the pair instead of ignoring
            // the flag.
            if watch && deny.deny_warnings {
                eprintln!("error: `--deny-warnings` cannot be used with `--watch`");
                return ExitCode::from(2);
            }
            if let Some(code) = hand_over(&file, runner.runner.as_deref(), deps, watch) {
                return code;
            }
            colibri_lang::set_build_cfg(build.cfg());
            colibri_lang::set_native(build.native_mode());
            colibri_lang::set_deny_warnings(deny.deny_warnings);
            if watch {
                match depscmd::prepare(&file, deps) {
                    Ok(()) => colibri_lang::watch::run(&file, args),
                    Err(code) => code,
                }
            } else {
                let profile =
                    profile.map(|f| colibri_lang::profilecmd::Options::new(&f, profile_weight));
                colibri_lang::runcmd::run(&file, args, leaks, deps, profile.as_ref(), profile_rc)
            }
        }
        Command::Test {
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
            runner,
        } => {
            let file = file.unwrap_or_else(|| PathBuf::from("."));
            if let Some(code) = hand_over(&file, runner.runner.as_deref(), deps, false) {
                return code;
            }
            colibri_lang::set_build_cfg(build.cfg());
            colibri_lang::set_native(build.native_mode());
            colibri_lang::set_deny_warnings(deny.deny_warnings);
            colibri_lang::testcmd::run_with(
                &colibri_lang::testcmd::Options {
                    path: file,
                    filter,
                    budget,
                    nocapture,
                    leaks,
                    deps,
                    profile: profile
                        .map(|f| colibri_lang::profilecmd::Options::new(&f, profile_weight)),
                    profile_rc,
                },
                colibri_lang::testcmd::ExtraOptions {
                    fail_fast,
                    list,
                    exact,
                    json,
                    realtime,
                },
            )
        }
        Command::Update { names, path, deps } => depscmd::update(&path, names, deps),
        Command::New { .. } => unreachable!("`new` runs before the big stack is made"),
        Command::Fmt { args } => colibri_lang::fmt::run(&args.paths, args.check, args.diff),
        Command::Repl {
            args: ReplArgs { build },
            runner,
        } => {
            if let Some(code) = hand_over(
                Path::new("."),
                runner.runner.as_deref(),
                DepFlags::default(),
                false,
            ) {
                return code;
            }
            colibri_lang::set_build_cfg(build.cfg());
            colibri_lang::set_native(build.native_mode());
            colibri_lang::repl::run()
        }
        Command::Bindings {
            path,
            release,
            output,
            check,
            deps,
        } => colibri_lang::bindings::command::run(&colibri_lang::bindings::command::Args {
            path: &path.unwrap_or_else(|| PathBuf::from(".")),
            release,
            output: output.as_deref(),
            check,
            deps,
        }),
        Command::Clean { path, dry_run } => clean::run(path.as_deref(), dry_run),
        Command::Lsp => lsp(),
        Command::Debug => colibri_lang::debugcmd::run(),
        Command::Doc { std, check } => colibri_lang::doccmd::run(&std, check),
    })
}

/// Whether the words before the first `--` name no FILE (a value of an option, such as
/// `--feature x`, is not one); see [`colibri_lang::cliargs::file_after_dashes`].
fn no_file_before(argv: &[std::ffi::OsString]) -> bool {
    matches!(
        Cli::try_parse_from(argv),
        Ok(Cli {
            command: Command::Run {
                args: RunArgs { file: None, .. },
                ..
            },
            ..
        })
    )
}
