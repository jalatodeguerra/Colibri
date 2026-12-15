//! `colibri build`: write one executable that holds a program.
//!
//! The executable is a copy of the running `colibri` (the runner) with the program after its
//! code (see [`crate::pack`]). The program is checked first, through a recording file system:
//! the files the check reads are the program, dependencies included.
//!
//! `--target T --runner PATH` writes for another platform: the runner is then a `colibri` of that
//! platform, which this build never runs. It is refused unless it is the right kind of file
//! (ELF, PE or Mach-O, and the processor of `T`), has the version of this `colibri` (a marker
//! string in its data, see [`crate::platform`]) and holds no program already. The target also
//! decides `@when(os == ..)` and `@when(arch == ..)` while the program is checked, since that
//! is when the files to read are chosen. No runner is ever downloaded.
//!
//! A package with `[rust-dependencies]` is shipped with its project runner instead of `colibri`:
//! the release runner of [`crate::bindings::build`] (built once and cached, like the runner `run`
//! uses), or the one `--runner` names, which must hold exactly the package's bindings (its
//! bindings marker is compared; a plain `colibri` or the runner of another project is refused).
//! Another platform needs `--runner`, a project runner built there: nothing is cross-compiled.
//!
//! `--lib --runner PATH` writes a shared library instead (`.so`, `.dll`, `.dylib`): the runner is
//! then a library built by whoever embeds the engine (a plugin, say), which holds the same
//! version marker (and bindings marker) and which finds its program at run time with
//! `colibri-pack`, from the path its host gives it or from where it was loaded. The checks are
//! the executable's, with the header of a shared library instead of an executable's.
//!
//! The runner may also be named by the manifest: `[build] runner = "path"` in the `colibri.toml`
//! of the package or of a dependency (see [`manifest_runner`]).
//!
//! A program for macOS has its `__LINKEDIT` segment extended over the pack ([`crate::macho`]), so
//! that `codesign -s -` accepts it: this build does that itself on a Mac, and elsewhere warns
//! that it must be done there.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use colibri_runtime::{self as colibri, Recorded, RecordingFs};

use crate::assets;
use crate::depscmd::{self, DepFlags};
use crate::macho;
use crate::pack::{self, Kind, Pack, PackDisk, PackFile, Start};
use crate::platform::{self, RunnerKind, Target};

/// What `colibri build` was asked for.
pub struct Options<'a> {
    /// A script, or a package folder.
    pub path: &'a Path,
    /// Where to write the executable; by default the name of the program in the current
    /// folder.
    pub out: Option<&'a Path>,
    pub deps: DepFlags,
    /// The platform to build for; `runner` is then needed unless it is this one.
    pub target: Option<Target>,
    /// A `colibri` of the target's platform, to copy instead of this one.
    pub runner: Option<&'a Path>,
    /// Write a shared library, copied from a library runner (`runner`, or `[build] runner` of
    /// the manifest), instead of an executable.
    pub lib: bool,
}

impl Options<'_> {
    fn kind(&self) -> RunnerKind {
        if self.lib {
            RunnerKind::Library
        } else {
            RunnerKind::Executable
        }
    }
}

/// Builds the executable, printing problems to stderr.
pub fn build(options: &Options<'_>) -> ExitCode {
    match try_build(options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(code) => code,
    }
}

pub(crate) fn fail(message: impl std::fmt::Display) -> ExitCode {
    eprintln!("error: {message}");
    ExitCode::from(1)
}

/// A library package (a `lib.colibri` and no `main.colibri`) is checked and tested, but there is
/// no program in it to build or run.
pub fn refuse_library(path: &Path, verb: &str) -> Result<(), ExitCode> {
    match library_refusal(path, verb) {
        Some(message) => Err(fail(message)),
        None => Ok(()),
    }
}

/// What to say when `path` is a library package and `verb` (`build`, `run`) needs a program.
pub(crate) fn library_refusal(path: &Path, verb: &str) -> Option<String> {
    (path.is_dir() && !path.join("main.colibri").is_file() && path.join("lib.colibri").is_file())
        .then(|| {
            format!(
                "`{}`: a library package has no main.colibri to {verb}",
                path.display()
            )
        })
}

fn try_build(options: &Options<'_>) -> Result<(), ExitCode> {
    let path = options.path;
    refuse_library(path, "build")?;
    // A package with `[rust-dependencies]` is shipped with a runner that has them built in.
    let project = project_of(options)?;
    let declared = manifest_runner(options)?;
    let runner = choose_runner(options, project.as_ref(), declared.as_ref()).map_err(fail)?;
    // As `colibri run` does: the dependencies are fetched and locked before anything is read.
    depscmd::prepare(path, options.deps)?;
    let substituted = Substituted {
        inner: &colibri::DiskFs,
        files: &runner.interfaces,
    };
    let recorder = RecordingFs::new(&substituted);
    crate::checkcmd::check_on(
        &recorder,
        path,
        &[],
        false,
        false,
        &mut colibri_std::interface,
    )?;
    let reads = recorder.into_files();
    let out = match options.out {
        Some(out) => out.to_path_buf(),
        None => default_out(path, options.target, options.lib),
    };
    let pack = make_pack(path, reads, &out)?;
    if out.is_dir() {
        return Err(fail(format!(
            "the output `{}` is a folder: choose a file with `-o`",
            out.display()
        )));
    }
    if let Some(name) = clobbers(&out, &pack, path) {
        return Err(fail(format!(
            "the output `{}` is the source file `{name}`: choose another with `-o`",
            out.display()
        )));
    }
    if fs::canonicalize(&out).is_ok_and(|o| fs::canonicalize(&runner.path).is_ok_and(|r| r == o)) {
        return Err(fail(format!(
            "the output `{}` is {}: choose another with `-o`",
            out.display(),
            if options.runner.is_some() || declared.is_some() {
                "the runner itself"
            } else {
                "the running `colibri` itself"
            }
        )));
    }
    let mac = crate::build_cfg().os == "macos";
    let thin = mac && is_thin_file(&runner.path);
    // On a Mac the program is signed before it is moved into place, so a failure leaves any
    // earlier program of that name as it was.
    let sign = |tmp: &Path| codesign(tmp, &out);
    let signer: Option<&Signer<'_>> = (thin && cfg!(target_os = "macos")).then_some(&sign);
    write_executable(&runner.path, &out, &pack, mac, signer).map_err(fail)?;
    if mac {
        warn_unsigned(&out, thin);
    }
    let sources = pack
        .files
        .iter()
        .filter(|f| f.path.ends_with(".colibri"))
        .count();
    let size = fs::metadata(&out).map_or(0, |m| m.len());
    if let Some(declared) = &declared {
        eprintln!(
            "  runner {} (`[build] runner` of {})",
            runner.path.display(),
            declared.whose()
        );
    }
    if let Some(project) = &project {
        let runner_size = fs::metadata(&runner.path).map_or(0, |m| m.len());
        eprintln!(
            "  runner {} ({runner_size} bytes, with the Rust bindings of {})",
            runner.path.display(),
            project.names()
        );
    }
    let assets = &pack.assets;
    for asset in assets.iter().take(MAX_LISTED_ASSETS) {
        eprintln!("  asset {} ({} bytes)", asset.path, asset.len);
    }
    if assets.len() > MAX_LISTED_ASSETS {
        eprintln!("  ... and {} more assets", assets.len() - MAX_LISTED_ASSETS);
    }
    let with_assets = match assets.len() {
        0 => String::new(),
        1 => ", 1 asset".to_string(),
        n => format!(", {n} assets"),
    };
    eprintln!(
        "built {} ({sources} source file{}{with_assets}, {size} bytes)",
        out.display(),
        if sources == 1 { "" } else { "s" }
    );
    Ok(())
}

/// How many assets the build lists one by one; a package with more gets the rest as a count.
const MAX_LISTED_ASSETS: usize = 50;

/// The pack of the program at `path`, from the files its check read and the assets its manifest
/// lists. `out` is the file the executable will be written to.
pub(crate) fn make_pack(path: &Path, reads: Vec<Recorded>, out: &Path) -> Result<Pack, ExitCode> {
    let cache = colibri::cache_root().ok();
    let mut files = Vec::new();
    let mut checkouts: Vec<String> = Vec::new();
    for read in reads {
        // A file of a git dependency is kept below the cache folder: where that is differs
        // from one machine to the next.
        let below_cache = cache
            .as_ref()
            .and_then(|c| read.path.strip_prefix(c).ok().map(Path::to_path_buf));
        let (kind, shown) = match &below_cache {
            Some(rel) => (Kind::Dependency, rel.as_path()),
            None => (Kind::Source, read.path.as_path()),
        };
        let Some(text_path) = pack::portable(shown) else {
            return Err(fail(format!(
                "the path `{}` is not text, and cannot be packed",
                read.path.display()
            )));
        };
        if kind == Kind::Dependency
            && let Some(dir) = checkout_of(&text_path)
            && !checkouts.contains(&dir)
        {
            checkouts.push(dir);
        }
        files.push(PackFile {
            kind,
            path: text_path,
            name: read.name,
            data: read.text.into_bytes(),
        });
    }
    // The loader takes a checkout for complete when it has this file, which it looks up and
    // never reads.
    for dir in checkouts {
        files.push(PackFile {
            kind: Kind::Dependency,
            path: format!("{dir}/{}", colibri::COMPLETE_MARKER),
            name: format!("{dir}/{}", colibri::COMPLETE_MARKER),
            data: Vec::new(),
        });
    }
    let root = assets::package_root(path);
    let patterns = assets::declared(&root).map_err(fail)?;
    let assets = assets::collect(&root, &patterns, out).map_err(fail)?;
    let Some(start) = pack::portable(path) else {
        return Err(fail(format!(
            "the path `{}` is not text, and cannot be packed",
            path.display()
        )));
    };
    Ok(Pack {
        name: program_name(path),
        start: if path.is_dir() {
            Start::Package(start)
        } else {
            Start::File(start)
        },
        cfg: crate::build_cfg(),
        files,
        assets,
        assets_at: 0,
    })
}

/// `git/checkouts/<repository>/<commit>`, the folder a file of a dependency is in.
fn checkout_of(rel: &str) -> Option<String> {
    let pieces: Vec<&str> = rel.split('/').collect();
    (pieces.len() > 4 && pieces[0] == "git" && pieces[1] == "checkouts")
        .then(|| pieces[..4].join("/"))
}

/// What the program is called: the folder of a package, the file name of a script without its
/// extension.
pub(crate) fn program_name(path: &Path) -> String {
    let named = if path.is_dir() {
        fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    let name = if path.is_dir() {
        named.file_name()
    } else {
        named.file_stem()
    };
    name.map_or_else(
        || "program".to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

fn default_out(path: &Path, target: Option<Target>, lib: bool) -> PathBuf {
    let target = target.or_else(Target::host);
    let suffix = if lib {
        target.map_or("", RunnerKind::library_suffix)
    } else {
        target.map_or(std::env::consts::EXE_SUFFIX, Target::exe_suffix)
    };
    PathBuf::from(format!("{}{suffix}", program_name(path)))
}

/// The Rust bindings of the package being built.
struct Project {
    root: PathBuf,
    found: Vec<colibri_runtime::ProjectBinding>,
}

impl Project {
    fn names(&self) -> String {
        self.found
            .iter()
            .map(|b| format!("`{}`", b.dep.name))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The runner to copy, and where it came from.
struct Chosen {
    path: PathBuf,
    /// The interface files of git dependencies that differ from the runner's own: the program is
    /// checked (and packed) with the runner's text in their place, since that is what it will run
    /// against. The file itself is never written.
    interfaces: Vec<(PathBuf, String)>,
}

/// A file system where some files read as other text: the interface files of git dependencies
/// that the runner contradicts (see [`Chosen::interfaces`]).
struct Substituted<'a> {
    inner: &'a dyn colibri::SourceFs,
    files: &'a [(PathBuf, String)],
}

impl Substituted<'_> {
    fn text(&self, path: &Path) -> Option<&str> {
        self.files
            .iter()
            .find(|(p, _)| p == path)
            .map(|(_, t)| t.as_str())
    }
}

impl colibri::SourceFs for Substituted<'_> {
    fn read(&self, path: &Path) -> Result<String, String> {
        match self.text(path) {
            Some(text) => Ok(text.to_string()),
            None => self.inner.read(path),
        }
    }
    fn read_prefix(&self, path: &Path, n: usize) -> Option<Vec<u8>> {
        match self.text(path) {
            Some(text) => Some(text.as_bytes()[..n.min(text.len())].to_vec()),
            None => self.inner.read_prefix(path, n),
        }
    }
    fn is_file(&self, path: &Path) -> bool {
        self.text(path).is_some() || self.inner.is_file(path)
    }
    fn is_dir(&self, path: &Path) -> bool {
        self.inner.is_dir(path)
    }
    fn list(&self, dir: &Path) -> Vec<String> {
        self.inner.list(dir)
    }
    fn is_symlink(&self, path: &Path) -> bool {
        self.inner.is_symlink(path)
    }
    fn canonical(&self, path: &Path) -> PathBuf {
        self.inner.canonical(path)
    }
    fn inside(&self, path: &Path, root: &Path) -> bool {
        self.inner.inside(path, root)
    }
    fn display_name(&self, path: &Path) -> String {
        self.inner.display_name(path)
    }
    fn cache_root(&self) -> Result<PathBuf, String> {
        self.inner.cache_root()
    }
}

/// The Rust bindings the package declares, if any: the manifests are read, and the dependencies
/// fetched first when a dependency may declare some. A package without bindings is not read
/// further (a plain `colibri build` does nothing more than before).
fn project_of(options: &Options<'_>) -> Result<Option<Project>, ExitCode> {
    let folder = crate::delegate::package_folder(options.path);
    let wants = crate::delegate::manifest_wants_bindings(&folder.join(colibri::MANIFEST_FILE));
    if wants == crate::delegate::Wants::No {
        return Ok(None);
    }
    depscmd::prepare_once(options.path, options.deps)?;
    if wants == crate::delegate::Wants::Maybe
        && !colibri::declares_rust_bindings(&colibri::DiskFs, &folder, crate::build_cfg())
            .map_err(fail)?
    {
        return Ok(None);
    }
    let (root, found) = crate::bindings::build::project(&folder).map_err(fail)?;
    Ok((!found.is_empty()).then_some(Project { root, found }))
}

/// A runner that a manifest names (`[build] runner`), found and checked to be a file below the
/// folder of the package that names it.
struct Declared {
    /// The runner file.
    path: PathBuf,
    /// The package that names it.
    package: String,
    /// It is the package being built, and not one of its dependencies.
    root: bool,
}

impl Declared {
    /// `package `x``, or `the dependency `x``, for a message.
    fn whose(&self) -> String {
        if self.root {
            format!("the package `{}`", self.package)
        } else {
            format!("the dependency `{}`", self.package)
        }
    }
}

/// What a manifest's text says about `[build] runner`: it names one, or has dependencies that
/// may (their manifests are read after they are fetched), or neither.
fn manifest_wants_runner(manifest: &Path) -> crate::delegate::Wants {
    use crate::delegate::Wants;
    let Ok(text) = fs::read_to_string(manifest) else {
        return Wants::No;
    };
    let Ok(table) = toml::de::DeTable::parse(&text) else {
        return Wants::No;
    };
    let table = table.get_ref();
    let has = |section: &str, key: Option<&str>| {
        table.get(section).is_some_and(|v| {
            v.get_ref().as_table().is_some_and(|t| match key {
                Some(key) => t.contains_key(key),
                None => !t.is_empty(),
            })
        })
    };
    if has("build", Some("runner")) {
        Wants::Yes
    } else if has("dependencies", None) {
        Wants::Maybe
    } else {
        Wants::No
    }
}

/// The runner a manifest names, when `--runner` is not given. Precedence, first to last:
///
/// 1. `--runner PATH` of the command line (this function is not asked);
/// 2. `[build] runner` of the package being built;
/// 3. `[build] runner` of a dependency (direct or not).
///
/// The path is relative to the folder of the package that sets it, and has to be a file inside
/// that folder (a link that leaves it is refused). Two dependencies that name different files
/// are an error, said with both: the package being built settles it by naming one itself or by
/// passing `--runner`. A package's own key is never compared with its dependencies', it wins.
fn manifest_runner(options: &Options<'_>) -> Result<Option<Declared>, ExitCode> {
    use crate::delegate::Wants;
    if options.runner.is_some() {
        return Ok(None);
    }
    let folder = crate::delegate::package_folder(options.path);
    let wants = manifest_wants_runner(&folder.join(colibri::MANIFEST_FILE));
    if wants == Wants::No {
        return Ok(None);
    }
    // The dependencies are fetched first: their manifests are what is read.
    depscmd::prepare_once(options.path, options.deps)?;
    let found =
        colibri::declared_runners(&colibri::DiskFs, &folder, crate::build_cfg()).map_err(fail)?;
    if wants == Wants::Yes && !found.iter().any(|d| d.root) {
        // The manifest names a runner, but it was not read: it has a problem. The check says
        // what, as it does for any manifest.
        crate::checkcmd::check_on(
            &colibri::DiskFs,
            options.path,
            &[],
            false,
            false,
            &mut colibri_std::interface,
        )?;
        return Err(fail(format!(
            "cannot read `[build] runner` in `{}`",
            folder.join(colibri::MANIFEST_FILE).display()
        )));
    }
    pick_runner(&colibri::DiskFs, &found).map_err(fail)
}

/// [`manifest_runner`] on the packages that set the key (the root first).
fn pick_runner(
    fs: &dyn colibri::SourceFs,
    found: &[colibri::DeclaredRunner],
) -> Result<Option<Declared>, String> {
    let resolve = |d: &colibri::DeclaredRunner| -> Result<Declared, String> {
        let whose = if d.root {
            format!("the package `{}`", d.package)
        } else {
            format!("the dependency `{}`", d.package)
        };
        let path = d.dir.join(&d.path);
        if !fs.is_file(&path) {
            return Err(format!(
                "`[build] runner = \"{}\"` of {whose} is not a file (`{}`)",
                d.path,
                path.display()
            ));
        }
        if !fs.inside(&path, &d.dir) {
            return Err(format!(
                "`[build] runner = \"{}\"` of {whose} leaves the package folder (a link on the way): the runner must be a file of the package",
                d.path
            ));
        }
        Ok(Declared {
            path,
            package: d.package.clone(),
            root: d.root,
        })
    };
    if let Some(root) = found.iter().find(|d| d.root) {
        return resolve(root).map(Some);
    }
    let mut chosen: Option<Declared> = None;
    for d in found {
        let next = resolve(d)?;
        match &chosen {
            None => chosen = Some(next),
            Some(first) if fs.canonical(&first.path) == fs.canonical(&next.path) => {}
            Some(first) => {
                return Err(format!(
                    "the dependencies `{}` and `{}` name different runners with `[build] runner` (`{}` and `{}`): a program has one runner. Name the one to use in the `[build] runner` of this package, or pass `--runner`",
                    first.package,
                    next.package,
                    first.path.display(),
                    next.path.display()
                ));
            }
        }
    }
    Ok(chosen)
}

/// The file to copy as the runner: this `colibri`, a project runner built here (for a package
/// with Rust bindings), `--runner` after its checks, or the runner a manifest names.
fn choose_runner(
    options: &Options<'_>,
    project: Option<&Project>,
    declared: Option<&Declared>,
) -> Result<Chosen, String> {
    let list = || {
        platform::TARGETS
            .iter()
            .map(|(n, _)| *n)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let given = options.runner.or(declared.map(|d| d.path.as_path()));
    let Some(given) = given else {
        if options.lib {
            return Err(
                "`--lib` needs `--runner PATH`, a shared library built to carry a program \
                 (`colibri` itself is no library), or a `[build] runner` in `colibri.toml`"
                    .to_string(),
            );
        }
        let foreign = options.target.filter(|t| Some(*t) != Target::host());
        if let Some(target) = foreign {
            return Err(if project.is_some() {
                format!(
                    "building for {} needs `--runner PATH`, a project runner built on that platform \
                     (`colibri bindings --release -o FILE`, version {}); cargo is not asked to cross-compile",
                    target.name(),
                    platform::own_version()
                )
            } else {
                format!(
                    "building for {} needs `--runner PATH`, a `colibri` of that platform (version {}); \
                     `colibri build` never downloads one",
                    target.name(),
                    platform::own_version()
                )
            });
        }
        if let Some(project) = project {
            return project_runner(options, project);
        }
        return std::env::current_exe()
            .map(|path| Chosen {
                path,
                interfaces: Vec::new(),
            })
            .map_err(|e| format!("cannot find the running `colibri` to copy: {e}"));
    };
    // An explicit `--runner` for an executable says which platform it is for. A library, and a
    // runner a manifest names, are for the platform this `colibri` runs on unless `--target`
    // says another.
    let target = match options.target {
        Some(target) => target,
        None if options.runner.is_none() || options.lib => Target::host().ok_or_else(|| {
            format!(
                "this system is not one of the platforms a program can be built for: say which with `--target` (one of: {})",
                list()
            )
        })?,
        None => {
            return Err(format!(
                "`--runner` needs `--target`, the platform the runner is for (one of: {})",
                list()
            ));
        }
    };
    check_runner(
        given,
        target,
        options.kind(),
        project.map(|p| p.found.as_slice()),
    )?;
    Ok(Chosen {
        path: given.to_path_buf(),
        interfaces: Vec::new(),
    })
}

/// Builds (or finds, cached) the release runner of the package.
fn project_runner(options: &Options<'_>, project: &Project) -> Result<Chosen, String> {
    use crate::bindings::build::{self, Env, Profile};
    let env = Env::current()?;
    let runner = build::ensure_runner(
        &env,
        &project.root,
        &project.found,
        build::Options {
            profile: Profile::Release,
            locked: options.deps.locked,
            offline: options.deps.offline,
            write_lock: true,
            write_interfaces: true,
            rebuilding: false,
        },
    )?;
    // A cached runner is not asked again: a committed interface that differs from its own would
    // let the check pass a program the runner then refuses at start.
    let stale: Vec<String> = runner
        .stale
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    if !stale.is_empty() {
        return Err(format!(
            "the interface of the Rust bindings is out of date: {}; run `colibri bindings` to update it, then build again",
            stale.join(", ")
        ));
    }
    // The interface of a git dependency that is not the runner's is the author's to regenerate:
    // the build says so (below) and checks the program against the runner's own.
    let kept = build::interfaces_dir(&runner.path);
    let mut interfaces = Vec::new();
    for (key, path) in &runner.git_stale {
        let text = fs::read_to_string(kept.join(format!("{key}.cbi"))).map_err(|e| {
            format!(
                "the interface of the git dependency `{key}` ({}) is out of date, and the runner's own cannot be read: {e}",
                path.display()
            )
        })?;
        interfaces.push((path.clone(), text));
    }
    crate::delegate::say_interfaces(&runner);
    Ok(Chosen {
        path: runner.path,
        interfaces,
    })
}

/// Refuses a runner that is not a `colibri` (or, for `RunnerKind::Library`, a shared library that
/// carries the same markers) of `target`'s platform and of this version, and, for
/// a package with Rust bindings, one that does not hold exactly those bindings (for one without,
/// one that holds any).
fn check_runner(
    runner: &Path,
    target: Target,
    kind: RunnerKind,
    bindings: Option<&[colibri_runtime::ProjectBinding]>,
) -> Result<(), String> {
    let shown = runner.display();
    let mut file =
        fs::File::open(runner).map_err(|e| format!("cannot read the runner `{shown}`: {e}"))?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err(format!("the runner `{shown}` is not a file"));
    }
    platform::check_format_of(&mut file, target, kind).map_err(|e| format!("`{shown}`: {e}"))?;
    // (A runner that is a built program already is refused when it is copied.)
    use std::io::Seek;
    file.rewind()
        .map_err(|e| format!("cannot read the runner `{shown}`: {e}"))?;
    match platform::runner_version(&mut file)
        .map_err(|e| format!("cannot read the runner `{shown}`: {e}"))?
    {
        Some(v) if v == platform::own_version() => {}
        Some(v) => {
            return Err(format!(
                "the runner `{shown}` is `colibri` {v}, and this is {}: use a runner of the same version",
                platform::own_version()
            ));
        }
        None => {
            return Err(format!(
                "the runner `{shown}` does not say which `colibri` version it is: it is not a `colibri` of this version"
            ));
        }
    }
    file.rewind()
        .map_err(|e| format!("cannot read the runner `{shown}`: {e}"))?;
    match bindings {
        Some(found) => crate::delegate::check_bindings(&mut file, runner, found),
        None => {
            let marker = platform::marker_after(&mut file, crate::bindings::r#gen::MARKER_PREFIX)
                .map_err(|e| format!("cannot read the runner `{shown}`: {e}"))?;
            if marker.is_some() {
                Err(format!(
                    "the runner `{shown}` is a runner with Rust bindings built in, and this package declares none: use a runner without them (a plain `colibri`, or a library built without bindings)"
                ))
            } else {
                Ok(())
            }
        }
    }
}

/// Whether the file is a thin Mach-O (the kind that is prepared for signing).
fn is_thin_file(path: &Path) -> bool {
    fs::File::open(path).is_ok_and(|mut f| {
        let mut b = [0u8; 4];
        std::io::Read::read_exact(&mut f, &mut b).is_ok() && macho::is_thin(&b)
    })
}

/// What signs the file at a path (a temporary file, before it is moved into place).
type Signer<'a> = dyn Fn(&Path) -> Result<(), String> + 'a;

/// Signs `file` ad hoc, as the program that will be called `out` (that name is the identifier
/// of the signature).
fn codesign(file: &Path, out: &Path) -> Result<(), String> {
    let hint = "a program for macOS must be signed, and arm64 Macs refuse an unsigned one: install the Xcode command line tools (`xcode-select --install`), or build on a system that has `codesign`";
    let name = out
        .file_name()
        .map_or_else(|| "program".into(), |n| n.to_string_lossy().into_owned());
    let result = std::process::Command::new("codesign")
        .args(["-s", "-", "-f", "-i", &name])
        .arg(file)
        .output()
        .map_err(|e| {
            format!(
                "cannot run `codesign` to sign `{}`: {e}; {hint}",
                out.display()
            )
        })?;
    if result.status.success() {
        Ok(())
    } else {
        Err(format!(
            "`codesign -s -` failed for `{}`: {}; {hint}",
            out.display(),
            String::from_utf8_lossy(&result.stderr).trim()
        ))
    }
}

/// Says what is left to do when the program for macOS was not signed here.
fn warn_unsigned(out: &Path, thin: bool) {
    if !thin {
        eprintln!(
            "warning: the runner is not a thin Mach-O file (a universal one): the program was added to it as it is. \
             The slices keep their own signatures, but `codesign` cannot sign the whole again: \
             take one slice with `lipo -thin` to sign the program yourself"
        );
    } else if !cfg!(target_os = "macos") {
        eprintln!(
            "warning: the program for macOS is not signed, and arm64 Macs refuse unsigned programs: \
             on a Mac, run `codesign -s - {}` (or sign it with your identity)",
            out.display()
        );
    }
}

/// The name of a source file of the program that `out` would overwrite, if there is one.
pub(crate) fn clobbers(out: &Path, pack: &Pack, entry: &Path) -> Option<String> {
    let out = fs::canonicalize(out).ok()?;
    let same = |p: &Path| fs::canonicalize(p).is_ok_and(|p| p == out);
    if same(entry) {
        return Some(entry.display().to_string());
    }
    pack.files
        .iter()
        .filter(|f| f.kind == Kind::Source)
        .find(|f| same(Path::new(&f.path)))
        .map(|f| f.name.clone())
}

/// A name for the temporary file next to `out`: the process, a counter and the clock, so that
/// two builds never share one and nobody can guess it.
fn temp_name(name: &str, attempt: u32) -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    format!(
        ".{name}.{}-{}-{nanos:x}-{attempt}.colibri-build",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// Creates a new, empty file next to `out` under a name that is not taken. `create_new` never
/// opens an existing file and never follows a link that is already there.
pub(crate) fn create_temp(out: &Path) -> std::io::Result<(fs::File, PathBuf)> {
    let name = out
        .file_name()
        .map_or_else(|| "out".into(), |n| n.to_string_lossy().into_owned());
    let mut last = None;
    for attempt in 0..16 {
        let tmp = out.with_file_name(temp_name(&name, attempt));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => return Ok((file, tmp)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.expect("at least one attempt was made"))
}

/// Copies `runner` to `out` and appends the pack. The file is made new under another name,
/// with the permissions of the runner, and moved into place, so a failure leaves nothing
/// half-written (and a running copy of `out` is not written into).
///
/// With `mac`, a Mach-O runner has its signature taken off and `__LINKEDIT` extended over the
/// pack (see [`crate::macho`]).
fn write_executable(
    runner: &Path,
    out: &Path,
    pack: &Pack,
    mac: bool,
    sign: Option<&Signer<'_>>,
) -> Result<(), String> {
    let cannot = |e: std::io::Error| format!("cannot write `{}`: {e}", out.display());
    let mut source = fs::File::open(runner)
        .map_err(|e| format!("cannot read the runner `{}`: {e}", runner.display()))?;
    if pack::has_pack(&mut source)? {
        return Err(format!(
            "the runner `{}` is a built program already",
            runner.display()
        ));
    }
    let metadata = source.metadata().map_err(cannot)?;
    let permissions = metadata.permissions();
    let prepared = if mac {
        mac_head(&mut source, metadata.len())?
    } else {
        None
    };
    let (mut file, tmp) = create_temp(out).map_err(cannot)?;
    let result = (|| {
        use std::io::{Read, Seek, SeekFrom};
        source.rewind()?;
        let keep = prepared.as_ref().map_or(u64::MAX, |p| p.keep);
        let runner_len = std::io::copy(&mut (&mut source).take(keep), &mut file)?;
        {
            let mut buffered = std::io::BufWriter::new(&mut file);
            pack.write_to(&mut buffered, runner_len)
                .map_err(std::io::Error::other)?;
            buffered.flush()?;
        }
        if let Some(p) = &prepared {
            let total = file.seek(SeekFrom::End(0))?;
            file.seek(SeekFrom::Start(0))?;
            file.write_all(&p.head_with(total))?;
        }
        file.set_permissions(permissions)?;
        file.sync_all()
    })()
    .map_err(cannot);
    drop(file);
    let result = result
        .and_then(|()| sign.map_or(Ok(()), |sign| sign(&tmp)))
        .and_then(|()| fs::rename(&tmp, out).map_err(cannot));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// The runner's header and load commands made ready for a pack, if it is a thin Mach-O file.
fn mac_head(source: &mut fs::File, len: u64) -> Result<Option<macho::Prepared>, String> {
    use std::io::{Read, Seek};
    let mut start = [0u8; 32];
    source
        .rewind()
        .map_err(|e| format!("cannot read the runner: {e}"))?;
    if source.read_exact(&mut start).is_err() || !macho::is_thin(&start) {
        return Ok(None);
    }
    let Some(size) = macho::head_len(&start) else {
        return Ok(None);
    };
    let mut head = start.to_vec();
    head.resize(size, 0);
    source
        .read_exact(&mut head[32..])
        .map_err(|e| format!("cannot read the runner: {e}"))?;
    macho::prepare(&head, len).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("colibri-bc-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn tiny_pack() -> Pack {
        Pack {
            name: "p".to_string(),
            start: Start::File("p.colibri".to_string()),
            cfg: colibri::BuildCfg::default(),
            files: Vec::new(),
            assets: Vec::new(),
            assets_at: 0,
        }
    }

    #[test]
    fn a_failed_write_leaves_no_temporary_file() {
        let dir = scratch("failed");
        fs::write(dir.join("runner"), b"runner code").unwrap();
        // The output is a folder with something in it: the move into place cannot work, after
        // the file has been made and filled.
        fs::create_dir_all(dir.join("out")).unwrap();
        fs::write(dir.join("out").join("keep"), b"x").unwrap();
        let err = write_executable(
            &dir.join("runner"),
            &dir.join("out"),
            &tiny_pack(),
            false,
            None,
        );
        assert!(err.is_err());
        let mut names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["out", "runner"]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// What `codesign -s -` does to a prepared file, as far as this reader can tell: the blob
    /// goes to the next multiple of 16 after `__LINKEDIT`'s end, a command for it is added in
    /// the free room after the others, and `__LINKEDIT` grows over it.
    fn fake_codesign(mut file: Vec<u8>, blob: usize) -> Vec<u8> {
        let at = file.len().next_multiple_of(16);
        file.resize(at, 0);
        file.resize(at + blob, 0xEE);
        let ncmds = u32::from_le_bytes(file[16..20].try_into().unwrap());
        let size = u32::from_le_bytes(file[20..24].try_into().unwrap()) as usize;
        let mut cmd = Vec::new();
        cmd.extend(0x1du32.to_le_bytes());
        cmd.extend(16u32.to_le_bytes());
        cmd.extend((at as u32).to_le_bytes());
        cmd.extend((blob as u32).to_le_bytes());
        file[32 + size..32 + size + 16].copy_from_slice(&cmd);
        file[16..20].copy_from_slice(&(ncmds + 1).to_le_bytes());
        file[20..24].copy_from_slice(&((size + 16) as u32).to_le_bytes());
        file
    }

    #[test]
    fn a_program_for_macos_is_signable_and_still_found_after_signing() {
        let dir = scratch("mac");
        let runner = crate::macho::tests::image(0x8000, 0x100, false);
        fs::write(dir.join("runner"), &runner).unwrap();
        let mut pack = tiny_pack();
        pack.assets = vec![crate::pack::PackAsset::held("a.txt", vec![5; 1000])];
        let out = dir.join("out");
        write_executable(&dir.join("runner"), &out, &pack, true, None).unwrap();
        let built = fs::read(&out).unwrap();
        // The runner's own signature is gone, and what is left of it is untouched.
        assert_eq!(built.len(), 0x7f00 + pack.append_to(0x7f00).unwrap().len());
        assert_eq!(&built[0x4000 + 200..0x7f00], &runner[0x4000 + 200..0x7f00]);
        // __LINKEDIT reaches the end of the file, so that codesign accepts it.
        let linkedit = crate::macho::tests::linkedit_of(&built[..32 + 144]);
        assert_eq!(0x4000 + linkedit.1, built.len() as u64);
        // Unsigned, the program is found at the end of the file; signed, before the signature.
        let mut plain = std::io::Cursor::new(built.clone());
        assert!(pack::read_from(&mut plain).unwrap().is_some());
        for blob in [16, 17, 4000] {
            let signed = fake_codesign(built.clone(), blob);
            let mut file = std::io::Cursor::new(signed);
            let found = pack::read_from(&mut file).unwrap().expect("the pack");
            assert_eq!(found.name, "p");
            assert_eq!(found.assets.len(), 1, "blob {blob}");
            assert!(pack::has_pack(&mut file).unwrap());
        }
        // Without `mac`, the runner is copied as it is.
        write_executable(&dir.join("runner"), &out, &pack, false, None).unwrap();
        assert_eq!(&fs::read(&out).unwrap()[..0x8000], &runner[..]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_signing_leaves_the_earlier_program_and_no_temporary_file() {
        let dir = scratch("sign");
        fs::write(dir.join("runner"), b"runner code").unwrap();
        fs::write(dir.join("out"), b"the earlier program").unwrap();
        let out = dir.join("out");
        let failing = |_: &Path| Err("no codesign here".to_string());
        let err = write_executable(
            &dir.join("runner"),
            &out,
            &tiny_pack(),
            false,
            Some(&failing),
        )
        .unwrap_err();
        assert!(err.contains("no codesign here"), "{err}");
        assert_eq!(fs::read(&out).unwrap(), b"the earlier program");
        let mut names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["out", "runner"]);
        // A signer that works sees the temporary file, complete, while `out` is still the old
        // one, and what it leaves is what is moved into place.
        let seen = std::cell::RefCell::new(Vec::new());
        let signing = |tmp: &Path| {
            let mut bytes = fs::read(tmp).unwrap();
            seen.borrow_mut().push((
                tmp != out,
                bytes.starts_with(b"runner code"),
                fs::read(&out).unwrap() == b"the earlier program",
            ));
            bytes.extend(b"+signature");
            fs::write(tmp, bytes).map_err(|e| e.to_string())
        };
        write_executable(
            &dir.join("runner"),
            &out,
            &tiny_pack(),
            false,
            Some(&signing),
        )
        .unwrap();
        assert_eq!(*seen.borrow(), [(true, true, true)]);
        assert!(fs::read(&out).unwrap().ends_with(b"+signature"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn temporary_names_are_never_the_same_twice() {
        let a = temp_name("out", 0);
        let b = temp_name("out", 0);
        assert_ne!(a, b);
        assert!(a.starts_with(".out.") && a.ends_with(".colibri-build"));
    }

    fn declared(package: &str, dir: &str, path: &str, root: bool) -> colibri::DeclaredRunner {
        colibri::DeclaredRunner {
            package: package.to_string(),
            dir: PathBuf::from(dir),
            path: path.to_string(),
            root,
            from_git: false,
        }
    }

    fn files(names: &[&str]) -> colibri::MemoryFs {
        let mut fs = colibri::MemoryFs::new();
        for name in names {
            fs.insert(name, "runner");
        }
        fs
    }

    fn picked(
        fs: &colibri::MemoryFs,
        found: &[colibri::DeclaredRunner],
    ) -> Result<Option<(PathBuf, String)>, String> {
        pick_runner(fs, found).map(|d| d.map(|d| (d.path, d.package)))
    }

    #[test]
    fn the_package_comes_before_its_dependencies_and_two_dependencies_must_agree() {
        let fs = files(&["app/own.so", "a/r.so", "b/r.so"]);
        let own = declared("app", "app", "own.so", true);
        let a = declared("a", "a", "r.so", false);
        let b = declared("b", "b", "r.so", false);
        // Nothing named: nothing chosen.
        assert_eq!(picked(&fs, &[]), Ok(None));
        // One dependency's is taken, the package's own comes before any dependency's.
        assert_eq!(
            picked(&fs, std::slice::from_ref(&a)),
            Ok(Some((PathBuf::from("a").join("r.so"), "a".to_string())))
        );
        assert_eq!(
            picked(&fs, &[own.clone(), a.clone(), b.clone()]),
            Ok(Some((
                PathBuf::from("app").join("own.so"),
                "app".to_string()
            )))
        );
        // Two dependencies with different files disagree, and the message names both.
        let err = picked(&fs, &[a.clone(), b.clone()]).unwrap_err();
        assert!(
            err.contains("`a` and `b`") && err.contains("different runners"),
            "{err}"
        );
        // The same file named twice (one package reached twice, or two names for one file) is
        // not a disagreement.
        let again = declared("a-again", "a", "r.so", false);
        assert!(picked(&fs, &[a.clone(), again]).unwrap().is_some());
        // A runner that is not there is an error that names its package, also when it is a
        // dependency's, and also when the package's own key would have won over a good one.
        let missing = declared("m", "m", "gone.so", false);
        let err = picked(&fs, &[missing]).unwrap_err();
        assert!(
            err.contains("the dependency `m`") && err.contains("gone.so"),
            "{err}"
        );
        let err = picked(&fs, &[declared("app", "app", "gone.so", true), a]).unwrap_err();
        assert!(err.contains("the package `app`"), "{err}");
    }

    #[test]
    fn a_library_runner_is_for_this_platform_unless_the_target_says_otherwise() {
        let dir = scratch("host-lib");
        let host = Target::host().expect("the tests run on a platform that is a target");
        // The header of a shared library of this platform, and the version marker.
        let mut lib = vec![0u8; 64];
        match host.os {
            platform::Os::Linux => {
                lib[..4].copy_from_slice(b"\x7fELF");
                lib[4] = 2;
                lib[5] = 1;
                lib[16..18].copy_from_slice(&3u16.to_le_bytes());
                let machine: u16 = if host.arch == platform::Arch::X86_64 {
                    0x3e
                } else {
                    0xb7
                };
                lib[18..20].copy_from_slice(&machine.to_le_bytes());
            }
            platform::Os::Windows => {
                lib = vec![0u8; 0x100];
                lib[..2].copy_from_slice(b"MZ");
                lib[60..64].copy_from_slice(&0x80u32.to_le_bytes());
                lib[0x80..0x84].copy_from_slice(b"PE\0\0");
                let machine: u16 = if host.arch == platform::Arch::X86_64 {
                    0x8664
                } else {
                    0xaa64
                };
                lib[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
                lib[0x96..0x98].copy_from_slice(&0x2022u16.to_le_bytes());
            }
            platform::Os::Macos => {
                lib[..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
                let cpu: u32 = if host.arch == platform::Arch::X86_64 {
                    0x0100_0007
                } else {
                    0x0100_000c
                };
                lib[4..8].copy_from_slice(&cpu.to_le_bytes());
                lib[12..16].copy_from_slice(&6u32.to_le_bytes());
            }
        }
        lib.extend(
            format!(
                "\u{1}colibri-runner-version={}\u{2}",
                platform::own_version()
            )
            .bytes(),
        );
        let runner = dir.join("runner");
        fs::write(&runner, &lib).unwrap();
        let options = |lib: bool, runner: Option<&Path>, target: Option<Target>| Options {
            path: Path::new("prog.colibri"),
            out: None,
            deps: DepFlags::default(),
            target,
            runner: runner.map(|_| &*Box::leak(runner.unwrap().to_path_buf().into_boxed_path())),
            lib,
        };
        // `--lib --runner` without `--target`: this platform. (An executable runner without a
        // target is still refused, as before.)
        let chosen = choose_runner(&options(true, Some(&runner), None), None, None).unwrap();
        assert_eq!(chosen.path, runner);
        let err = choose_runner(&options(false, Some(&runner), None), None, None)
            .err()
            .expect("an executable runner needs --target");
        assert!(err.contains("needs `--target`"), "{err}");
        // A runner that a manifest names takes the platform's default too.
        let named = Declared {
            path: runner.clone(),
            package: "p".to_string(),
            root: true,
        };
        assert!(choose_runner(&options(true, None, None), None, Some(&named)).is_ok());
        // `--lib` with nothing to copy.
        let err = choose_runner(&options(true, None, None), None, None)
            .err()
            .expect("a library needs a runner");
        assert!(err.contains("`--lib` needs `--runner"), "{err}");
        // The default names follow the kind and the target.
        let linux: Target = "linux-x86_64".parse().unwrap();
        let windows: Target = "windows-aarch64".parse().unwrap();
        assert_eq!(
            default_out(Path::new("prog.colibri"), Some(linux), true),
            PathBuf::from("prog.so")
        );
        assert_eq!(
            default_out(Path::new("prog.colibri"), Some(windows), true),
            PathBuf::from("prog.dll")
        );
        assert_eq!(
            default_out(Path::new("prog.colibri"), Some(windows), false),
            PathBuf::from("prog.exe")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dependency_file_names_its_checkout() {
        assert_eq!(
            checkout_of("git/checkouts/lib-1a2b/abc123/src/x.colibri").as_deref(),
            Some("git/checkouts/lib-1a2b/abc123")
        );
        assert_eq!(checkout_of("git/checkouts/lib/abc"), None);
        assert_eq!(checkout_of("other/checkouts/lib/abc/x"), None);
    }
}
