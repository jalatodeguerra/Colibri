//! `colibri build-rt`: the build step of `@realtime` code that needs no cargo project and no
//! framework (realtime design 9.4.3 a-c).
//!
//! It checks the program, takes the `@realtime` call graph of the roots it is told (functions by
//! name, and the methods of every class that implements an interface: see
//! [`colibri_vm::aot::RootSpec`]), assembles the pack in memory, computes the program hash from
//! the pack's bytes, this `colibri`'s version, every option that changes the code and the host
//! shims the code calls, compiles an object for a target with the hash recorded in it, checks the object (the zero undefined
//! symbols of 7.4.5, the static stack bound of 7.4.8) and writes the object and the pack.
//!
//! **Why a subcommand of its own and not `colibri build`.** `build` writes an executable: a copy
//! of a runner with the pack after it, for the platform of that runner, and it is the command a
//! user runs on a program. This writes two files for a *host that is not `colibri`* to link and
//! load (a plugin written in Rust, or in C): the object is for a target triple, which the runner
//! need not be, there is no runner, `-o` has no one meaning, and the options (roots, budget, the
//! hash's inputs) belong to nothing else. The code is one function, [`build`], that a later
//! `build --lib` (row 15, part 3) calls too.
//!
//! The command is behind the `aot` feature of this crate, which is off in the shipped binary: the
//! compiler (Cranelift) is a large dependency that a program runner does not need. Without it
//! the command says so and exits with 2.

use std::path::PathBuf;
use std::process::ExitCode;

use crate::depscmd::DepFlags;

/// The flags of `colibri build-rt`.
#[derive(clap::Args, Clone, Debug)]
pub struct RtArgs {
    /// The script, or the package folder (the current folder by default)
    pub file: Option<PathBuf>,
    /// Where to write the object file (ELF or COFF for the target)
    #[arg(long, value_name = "FILE")]
    pub object: PathBuf,
    /// Where to write the pack: the program's sources and settings, which the host reads to
    /// load the program and to compute the same program hash. An object is only ever activated
    /// against the program it was built from
    #[arg(long, value_name = "FILE")]
    pub pack: PathBuf,
    /// The target triple of the object: `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`
    /// or `x86_64-pc-windows-msvc`. By default the system this `colibri` runs on, when that is
    /// one of them. `@when(os == ..)` and `@when(arch == ..)` are decided for the target
    #[arg(long, value_name = "TRIPLE")]
    pub target: Option<String>,
    /// A function to compile with everything it calls, by the name the program gives it. May be
    /// given more than once; each is an entry with key 0 and the role 1, 2, .. in the order given
    #[arg(long = "fn", value_name = "NAME")]
    pub functions: Vec<String>,
    /// For every class that implements the interface, these methods of it, as
    /// `INTERFACE:method,method` (a method is the class's own or the interface's default). An interface of an imported module is
    /// `module.Iface` by the module's import path, not an alias (or bare when only one has the
    /// name; the entry file's own wins a bare name). An
    /// entry's key is the class's type number and its role the position of the method in the list
    /// (1, 2, ..). May be given more than once
    #[arg(long, value_name = "INTERFACE:METHODS")]
    pub implements: Vec<String>,
    /// An interface file (`.cbi`) describing the host's functions the program calls; may be given
    /// more than once
    #[arg(long = "interface", value_name = "FILE")]
    pub interfaces: Vec<PathBuf>,
    /// Do not charge loops against the call's budget (design 7.4.4). The object records that
    /// it has no budget, and its program hash differs from one with
    #[arg(long)]
    pub no_budget: bool,
    /// Do not vectorize loops (the scalar code is the reference). The hash differs
    #[arg(long)]
    pub no_vectorize: bool,
    /// Do not inline small functions into their callers (the calls are the reference). The hash
    /// differs
    #[arg(long)]
    pub no_inline: bool,
    /// Do not promote loop-carried class fields to registers (the loads and stores of the source
    /// are the reference). The hash differs
    #[arg(long)]
    pub no_promote: bool,
    /// ThreadSanitizer hook mode: a test configuration, never for a production runner, which
    /// refuses the object (the hash differs)
    #[arg(long)]
    pub tsan: bool,
    /// The object is for a plugin built with the debug audit of the allocator (design 6.4): the
    /// code is the same and the hash differs, so the two builds are never mistaken
    #[arg(long)]
    pub rt_audit: bool,
    /// The most stack bytes an entry may use (design 7.4.8); the build fails over it
    #[arg(long, value_name = "BYTES")]
    pub stack_limit: Option<u64>,
    /// Put the object's four symbols in the dynamic symbol table of a shared library (for
    /// `dlsym`: a test or a C host) and not only for the linker
    #[arg(long)]
    pub dynamic_exports: bool,
    /// Host functions (`module.name`) whose result is the number of frames of a call: the budget
    /// of a loop up to it grows with the frames. May be given more than once
    #[arg(long = "budget-frames-fn", value_name = "NAME")]
    pub frames_fns: Vec<String>,
    /// Host functions whose result is the number of events of a call
    #[arg(long = "budget-events-fn", value_name = "NAME")]
    pub events_fns: Vec<String>,
    /// What the length of a `Buffer` is proportional to: `frames` or `events`
    #[arg(long = "budget-buffer-len", value_name = "SCALE")]
    pub buffer_len: Option<String>,
    /// The multiple applied to the estimate of the budget (default 4)
    #[arg(long = "budget-safety", value_name = "N")]
    pub budget_safety: Option<u64>,
    /// How many iterations a loop whose count is not known is taken to run (default 1048576)
    #[arg(long = "budget-unknown-trip", value_name = "N")]
    pub budget_unknown_trip: Option<u64>,
    /// The most frames a call has, for a loop over the frames inside a loop over the events
    /// (default 8192)
    #[arg(long = "budget-max-frames", value_name = "N")]
    pub budget_max_frames: Option<u64>,
    /// The most events a call has (default 1024)
    #[arg(long = "budget-max-events", value_name = "N")]
    pub budget_max_events: Option<u64>,
    /// Replace the derived base of the budget of every entry
    #[arg(long = "budget-base", value_name = "N")]
    pub budget_base: Option<u64>,
    /// Replace the derived per-frame part of the budget of every entry
    #[arg(long = "budget-per-frame", value_name = "N")]
    pub budget_per_frame: Option<u64>,
    /// Replace the derived per-event part of the budget of every entry
    #[arg(long = "budget-per-event", value_name = "N")]
    pub budget_per_event: Option<u64>,
    /// The most steps any call of an entry is given, whatever its estimate (default 4294967296,
    /// about two seconds of the tightest loop): a runaway loop faults within it. The build warns
    /// about an entry whose estimate for its largest call is over it
    #[arg(long = "budget-max", value_name = "N")]
    pub budget_max: Option<u64>,
}

/// The command line of `colibri build-rt`. Without the `aot` feature its flags are not parsed at
/// all: their definitions would only make the shipped binary larger (it is size-gated) to say that
/// the command is not there.
#[cfg(feature = "aot")]
#[derive(clap::Args, Clone, Debug)]
pub struct BuildRtCommand {
    #[command(flatten)]
    pub args: Box<RtArgs>,
    #[command(flatten)]
    pub build: crate::cliargs::BuildFlags,
    #[command(flatten)]
    pub deps: DepFlags,
}

/// The command line of `colibri build-rt` in a `colibri` built without the compiler: anything,
/// and the answer is that the command needs the `aot` feature.
#[cfg(not(feature = "aot"))]
#[derive(clap::Args, Clone, Debug)]
#[command(disable_help_flag = true)]
pub struct BuildRtCommand {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true)]
    rest: Vec<std::ffi::OsString>,
}

impl BuildRtCommand {
    /// Runs the command (`main` calls it).
    #[cfg(feature = "aot")]
    pub fn run(self) -> ExitCode {
        let BuildRtCommand {
            args,
            build: flags,
            deps,
        } = self;
        let mut cfg = flags.cfg();
        // The files a program reads are chosen by `@when(os == ..)` for the target.
        match chosen_triple(&args) {
            Ok(triple) => {
                if let Some((os, arch)) = platform_of(triple) {
                    cfg.os = os.to_string();
                    cfg.arch = arch.to_string();
                }
            }
            Err(message) => {
                eprintln!("error: {message}");
                return ExitCode::from(1);
            }
        }
        crate::set_build_cfg(cfg);
        build(&Options { args: &args, deps })
    }

    /// Runs the command (`main` calls it): says that it needs the `aot` feature, exit 2.
    #[cfg(not(feature = "aot"))]
    pub fn run(self) -> ExitCode {
        let _ = self.rest;
        eprintln!(
            "error: this `colibri` was built without the `aot` feature, which `build-rt` needs \
             (build it with `cargo build --features aot`)"
        );
        ExitCode::from(2)
    }
}

/// The options of the command, with the paths borrowed.
pub struct Options<'a> {
    pub args: &'a RtArgs,
    pub deps: DepFlags,
}

/// Runs the command (the platform of `@when` already set for the target).
#[cfg(feature = "aot")]
pub fn build(options: &Options<'_>) -> ExitCode {
    match imp::try_build(options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(code) => code,
    }
}

/// The `@when` platform of an object for `triple`, or `None` for a triple that is not a target.
pub fn platform_of(triple: &str) -> Option<(&'static str, &'static str)> {
    match triple {
        "x86_64-unknown-linux-gnu" => Some(("linux", "x86_64")),
        "aarch64-unknown-linux-gnu" => Some(("linux", "aarch64")),
        "x86_64-pc-windows-msvc" => Some(("windows", "x86_64")),
        _ => None,
    }
}

/// The triple of the system this `colibri` runs on, when it is a target of an object.
pub fn host_triple() -> Option<&'static str> {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("x86_64-unknown-linux-gnu")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("aarch64-unknown-linux-gnu")
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some("x86_64-pc-windows-msvc")
    } else {
        None
    }
}

/// The triple the command builds for: the flag, or the host's.
pub fn chosen_triple(args: &RtArgs) -> Result<&'static str, String> {
    const LIST: &str =
        "x86_64-unknown-linux-gnu, aarch64-unknown-linux-gnu, x86_64-pc-windows-msvc";
    match &args.target {
        Some(t) => [
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-gnu",
            "x86_64-pc-windows-msvc",
        ]
        .into_iter()
        .find(|k| k == t)
        .ok_or_else(|| format!("`{t}` is not a target of an object; they are {LIST}")),
        None => host_triple().ok_or_else(|| {
            format!("this system is not a target of an object: choose one with `--target` ({LIST})")
        }),
    }
}

#[cfg(feature = "aot")]
mod imp {
    use std::fs;
    use std::io::{IsTerminal, Write};
    use std::path::Path;

    use colibri_runtime::{self as colibri, RecordingFs};
    use colibri_vm::aot::{
        self, BudgetPolicy, EntrySpec, Exports, ObjectSpec, RootSpec, Scale, Target,
    };

    use super::*;
    use crate::buildcmd::{self, fail};
    use crate::pack::PackDisk;

    pub(super) fn try_build(options: &Options<'_>) -> Result<(), ExitCode> {
        let args = options.args;
        let triple = chosen_triple(args).map_err(fail)?;
        let target = Target::from_triple(triple).expect("a target of an object");
        let roots = roots_of(args).map_err(fail)?;
        let policy = policy_of(args).map_err(fail)?;
        let path = args.file.clone().unwrap_or_else(|| PathBuf::from("."));
        crate::depscmd::prepare(&path, options.deps)?;
        for (what, out) in [("object", &args.object), ("pack", &args.pack)] {
            if out.is_dir() {
                return Err(fail(format!(
                    "the {what} output `{}` is a folder: give a file",
                    out.display()
                )));
            }
        }
        if same_file(&args.object, &args.pack) {
            return Err(fail("`--object` and `--pack` are the same file"));
        }

        // Check the program (nothing of it runs), and keep the files it read.
        let color = std::io::stderr().is_terminal();
        let mut interfaces = Vec::new();
        for file in &args.interfaces {
            match colibri::Interface::read(file) {
                Ok(i) => interfaces.push(i),
                Err(e) => {
                    eprint!("{}", e.render(color));
                    return Err(ExitCode::from(1));
                }
            }
        }
        let config = colibri::CheckConfig {
            stack_budget: crate::NATIVE_STACK_BUDGET,
            interfaces,
            caps: crate::checkcmd::granted(),
            cfg: crate::build_cfg(),
            sources: colibri_std::sources(),
        };
        let names: Vec<String> = colibri_std::MODULES
            .iter()
            .map(|m| format!("std.{m}"))
            .collect();
        let recorder = RecordingFs::new(&colibri::DiskFs);
        let (report, program) = match colibri::check_program_lazy_on(
            &recorder,
            &path,
            &config,
            &names,
            &mut colibri_std::interface,
        ) {
            Ok(r) => r,
            Err(e) => {
                eprint!("{}", e.render(color));
                return Err(ExitCode::from(1));
            }
        };
        eprint!("{}", report.render(color));
        let warnings = report.diagnostics.iter().filter(|d| !d.is_error()).count();
        let Some(program) = program.filter(|_| !report.has_errors()) else {
            return Err(ExitCode::from(1));
        };
        if crate::deny_warnings() && warnings > 0 {
            crate::say_warnings_denied(warnings);
            return Err(ExitCode::from(1));
        }

        // The pack, in memory, and the hash of it.
        let reads = recorder.into_files();
        let pack = buildcmd::make_pack(&path, reads, &args.pack)?;
        if let Some(name) = buildcmd::clobbers(&args.object, &pack, &path)
            .or_else(|| buildcmd::clobbers(&args.pack, &pack, &path))
        {
            return Err(fail(format!("an output is the source file `{name}`")));
        }
        // The pack's own output is refused as an asset by `make_pack`; the object is refused
        // here, or each build would pack the one before it (and the hash would never repeat).
        if let Ok(object) = fs::canonicalize(&args.object) {
            let root = crate::assets::package_root(&path);
            if let Some(asset) = pack
                .assets
                .iter()
                .find(|a| fs::canonicalize(root.join(&a.path)).is_ok_and(|p| p == object))
            {
                return Err(fail(format!(
                    "the object output is the asset `{}`: write it outside the assets",
                    asset.path
                )));
            }
        }
        let head = pack
            .program_bytes()
            .map_err(|e| fail(format!("cannot make the pack: {e}")))?;
        let mut compiler = aot::Options {
            budget: !args.no_budget,
            vectorize: !args.no_vectorize,
            inline: if args.no_inline {
                0
            } else {
                aot::Options::default().inline
            },
            promote: !args.no_promote,
            tsan: args.tsan,
            rt_audit: args.rt_audit,
            budget_policy: policy,
            ..aot::Options::default()
        };
        if let Some(limit) = args.stack_limit {
            compiler.stack_limit = limit;
        }

        // The roots, then the object, whose program hash covers the pack, this version, the
        // options and the host shims the code calls.
        let entries: Vec<EntrySpec> = aot::resolve_roots(&program, &roots).map_err(fail)?;
        let mut spec = ObjectSpec::new(target, &head, &entries);
        spec.options = compiler;
        spec.exports = if args.dynamic_exports {
            Exports::Dynamic
        } else {
            Exports::Hidden
        };
        let sources = report.sources;
        let line_of = |span: colibri_syntax::Span| {
            if sources.contains(span.file) {
                sources.line_col(span.file, span.start).0
            } else {
                0
            }
        };
        let emitted = aot::emit_object(&program, &spec, &line_of).map_err(|e| {
            // A form with no compiled form is a build error that says where; the others say
            // what the compiler found.
            fail(match e {
                aot::Error::Refused(r) => format!("not compilable: {r}"),
                other => other.to_string(),
            })
        })?;

        // An entry whose budget the cap cut: say which loop asks for so much.
        let mut capped = 0;
        for e in &entries {
            if let Some(note) = emitted.compiled.budget_capped.get(&e.root) {
                let name = &program.fns[e.root.0 as usize].name;
                eprintln!("warning: {}", cap_warning(name, e, note, &spec.options));
                capped += 1;
            }
        }
        if crate::deny_warnings() && capped > 0 {
            crate::say_warnings_denied(capped);
            return Err(ExitCode::from(1));
        }

        // Both files are written in full under other names before either is moved into place,
        // so that a failure does not leave a new object beside an old pack.
        let object_tmp = stage(&args.object, |f| f.write_all(&emitted.bytes))?;
        let pack_tmp = stage(&args.pack, |f| {
            let mut out = std::io::BufWriter::new(f);
            pack.write_to(&mut out, 0).map_err(std::io::Error::other)?;
            out.flush()
        })
        .inspect_err(|_| {
            let _ = fs::remove_file(&object_tmp);
        })?;
        commit(&[(&object_tmp, &args.object), (&pack_tmp, &args.pack)])?;

        let c = &emitted.compiled;
        eprintln!(
            "built {} ({} bytes, {triple}) and {}",
            args.object.display(),
            emitted.bytes.len(),
            args.pack.display()
        );
        eprintln!("  program hash {}", hex(&emitted.program_hash));
        eprintln!(
            "  {} entr{}, {} function{} compiled; stack bound {} bytes (limit {})",
            entries.len(),
            if entries.len() == 1 { "y" } else { "ies" },
            c.functions.len(),
            if c.functions.len() == 1 { "" } else { "s" },
            c.stack.bound,
            spec.options.stack_limit,
        );
        if !c.inlined.is_empty() {
            eprintln!(
                "  {} call{} inlined (callees of at most {} instructions)",
                c.inlined.len(),
                if c.inlined.len() == 1 { "" } else { "s" },
                spec.options.inline,
            );
        }
        if !c.promoted.is_empty() {
            let fields: u32 = c.promoted.values().map(|s| s.fields).sum();
            eprintln!(
                "  {fields} class field{} promoted to registers in {} function{}",
                if fields == 1 { "" } else { "s" },
                c.promoted.len(),
                if c.promoted.len() == 1 { "" } else { "s" },
            );
        }
        // The host slots of the table, which a host that is not `colibri` fills by name (the
        // record holds the same table).
        for (i, s) in c.shims.iter().enumerate() {
            let params: Vec<String> = s.params.iter().map(|p| format!("{p:?}")).collect();
            eprintln!(
                "  host shim {i} (slot {}): {} fn({}) -> {:?}",
                s.slot,
                s.name,
                params.join(", "),
                s.ret
            );
        }
        for e in &entries {
            let name = &program.fns[e.root.0 as usize].name;
            let hint = c.budget.get(&e.root).copied().unwrap_or_default();
            if args.no_budget {
                eprintln!("  entry {name} (key {}, role {}): no budget", e.key, e.role);
            } else {
                eprintln!(
                    "  entry {name} (key {}, role {}): budget {} + {}/frame + {}/event, at most {}",
                    e.key, e.role, hint.base, hint.per_frame, hint.per_event, hint.max
                );
            }
        }
        Ok(())
    }

    /// The roots the flags name.
    pub(super) fn roots_of(args: &RtArgs) -> Result<Vec<RootSpec>, String> {
        let mut roots: Vec<RootSpec> = args
            .functions
            .iter()
            .map(|f| RootSpec::Function(f.clone()))
            .collect();
        for text in &args.implements {
            let Some((interface, methods)) = text.split_once(':') else {
                return Err(format!(
                    "`--implements {text}`: write it as `INTERFACE:method,method`"
                ));
            };
            let methods: Vec<String> = methods
                .split(',')
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty())
                .collect();
            if interface.is_empty() || methods.is_empty() {
                return Err(format!(
                    "`--implements {text}`: write it as `INTERFACE:method,method`"
                ));
            }
            roots.push(RootSpec::Implementors {
                interface: interface.to_string(),
                methods,
            });
        }
        if roots.is_empty() {
            return Err("no root: name what to compile with `--fn` or `--implements`".to_string());
        }
        Ok(roots)
    }

    /// The budget policy the flags make.
    pub(super) fn policy_of(args: &RtArgs) -> Result<BudgetPolicy, String> {
        let mut p = BudgetPolicy::default();
        if let Some(n) = args.budget_safety {
            if n == 0 {
                return Err("`--budget-safety` must be at least 1".to_string());
            }
            p.safety = n;
        }
        p.unknown_trip = args.budget_unknown_trip.unwrap_or(p.unknown_trip);
        p.max_frames = args.budget_max_frames.unwrap_or(p.max_frames);
        p.max_events = args.budget_max_events.unwrap_or(p.max_events);
        p.frames_fns = args.frames_fns.clone();
        p.events_fns = args.events_fns.clone();
        p.buffer_len = match args.buffer_len.as_deref() {
            None => None,
            Some("frames") => Some(Scale::Frames),
            Some("events") => Some(Scale::Events),
            Some(other) => {
                return Err(format!(
                    "`--budget-buffer-len {other}`: it is `frames` or `events`"
                ));
            }
        };
        p.overrides = [
            args.budget_base,
            args.budget_per_frame,
            args.budget_per_event,
        ];
        if let Some(n) = args.budget_max {
            if n == 0 || n >= i64::MAX as u64 {
                return Err(format!(
                    "`--budget-max` must be at least 1 and below {}: the cap is never \"no \
                     limit\" (`--no-budget` builds without the budget)",
                    i64::MAX
                ));
            }
            p.max_budget = n;
        }
        Ok(p)
    }

    /// The warning for an entry whose budget is at the cap.
    pub(super) fn cap_warning(
        name: &str,
        e: &EntrySpec,
        note: &aot::CapNote,
        options: &aot::Options,
    ) -> String {
        let p = &options.budget_policy;
        let wanted = if note.wanted == u64::MAX {
            "too large to count".to_string()
        } else {
            format!("{} steps", note.wanted)
        };
        let mut w = format!(
            "the budget of entry {name} (key {}, role {}) is capped at {} steps \
             (`--budget-max`): its estimate for a call of {} frames and {} events is {wanted}",
            e.key, e.role, note.cap, p.max_frames, p.max_events
        );
        match &note.largest {
            Some(l) if l.unknown => w.push_str(&format!(
                "; the most of it is the loop at line {} of `{}`, whose count the build cannot \
                 read (it is taken to run {} times, inside the loops around it); the cap still \
                 faults a runaway loop, `--budget-base` and the other overrides set the numbers",
                l.line, l.function, p.unknown_trip
            )),
            Some(l) => w.push_str(&format!(
                "; the most of it is the loop at line {} of `{}`",
                l.line, l.function
            )),
            None => {}
        }
        w
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn same_file(a: &Path, b: &Path) -> bool {
        a == b
            || fs::canonicalize(a)
                .ok()
                .zip(fs::canonicalize(b).ok())
                .is_some_and(|(a, b)| a == b)
    }

    /// Writes a file made new beside `out` (nothing is written into `out` itself, which may be
    /// open), and gives its name; on a failure it is removed.
    fn stage(
        out: &Path,
        write: impl FnOnce(&mut fs::File) -> std::io::Result<()>,
    ) -> Result<PathBuf, ExitCode> {
        let cannot = |e: std::io::Error| fail(format!("cannot write `{}`: {e}", out.display()));
        let (mut file, tmp) = buildcmd::create_temp(out).map_err(cannot)?;
        let result = write(&mut file)
            .and_then(|()| file.sync_all())
            .map_err(cannot);
        drop(file);
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result.map(|()| tmp)
    }

    /// Moves each staged file into place; on a failure the ones not moved yet are removed.
    fn commit(files: &[(&Path, &Path)]) -> Result<(), ExitCode> {
        for (i, (tmp, out)) in files.iter().enumerate() {
            if let Err(e) = fs::rename(tmp, out) {
                for (rest, _) in &files[i..] {
                    let _ = fs::remove_file(rest);
                }
                return Err(fail(format!("cannot write `{}`: {e}", out.display())));
            }
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "aot"))]
mod tests {
    use super::*;

    fn args() -> RtArgs {
        RtArgs {
            file: None,
            object: PathBuf::from("o"),
            pack: PathBuf::from("p"),
            target: None,
            functions: Vec::new(),
            implements: Vec::new(),
            interfaces: Vec::new(),
            no_budget: false,
            no_vectorize: false,
            no_inline: false,
            no_promote: false,
            tsan: false,
            rt_audit: false,
            stack_limit: None,
            dynamic_exports: false,
            frames_fns: Vec::new(),
            events_fns: Vec::new(),
            buffer_len: None,
            budget_safety: None,
            budget_unknown_trip: None,
            budget_max_frames: None,
            budget_max_events: None,
            budget_base: None,
            budget_per_frame: None,
            budget_per_event: None,
            budget_max: None,
        }
    }

    #[test]
    fn the_roots_are_read_from_the_flags_and_a_bad_one_says_how_to_write_it() {
        let mut a = args();
        assert!(imp::roots_of(&a).unwrap_err().contains("no root"));
        a.functions = vec!["f".into()];
        a.implements = vec!["Block:process, reset".into()];
        let roots = imp::roots_of(&a).unwrap();
        assert_eq!(roots.len(), 2);
        for bad in ["Block", "Block:", ":m", ""] {
            a.implements = vec![bad.into()];
            assert!(
                imp::roots_of(&a).unwrap_err().contains("INTERFACE:method"),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_policy_flags_reach_the_policy() {
        let mut a = args();
        a.budget_safety = Some(0);
        assert!(imp::policy_of(&a).is_err());
        a.budget_safety = Some(8);
        a.budget_base = Some(5);
        a.frames_fns = vec!["host.frames".into()];
        a.buffer_len = Some("frames".into());
        let p = imp::policy_of(&a).unwrap();
        assert_eq!(p.safety, 8);
        assert_eq!(p.overrides, [Some(5), None, None]);
        assert_eq!(p.frames_fns, ["host.frames"]);
        assert_eq!(p.buffer_len, Some(colibri_vm::aot::Scale::Frames));
        a.buffer_len = Some("bytes".into());
        assert!(imp::policy_of(&a).unwrap_err().contains("frames"));
        a.buffer_len = None;
        assert_eq!(
            imp::policy_of(&a).unwrap().max_budget,
            colibri_vm::aot::BUDGET_MAX
        );
        a.budget_max = Some(1000);
        assert_eq!(imp::policy_of(&a).unwrap().max_budget, 1000);
        for bad in [0, i64::MAX as u64, u64::MAX] {
            a.budget_max = Some(bad);
            assert!(
                imp::policy_of(&a).unwrap_err().contains("--budget-max"),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_target_is_the_flag_or_the_host_and_nothing_else() {
        let mut a = args();
        a.target = Some("riscv64-unknown-linux-gnu".into());
        assert!(chosen_triple(&a).unwrap_err().contains("not a target"));
        a.target = Some("aarch64-unknown-linux-gnu".into());
        assert_eq!(chosen_triple(&a).unwrap(), "aarch64-unknown-linux-gnu");
        assert_eq!(
            platform_of("x86_64-pc-windows-msvc"),
            Some(("windows", "x86_64"))
        );
        assert_eq!(platform_of("aarch64-apple-darwin"), None);
    }
}
