//! Loading a program: the trees (a root folder and its dependencies), the modules reachable by
//! `import` from the entry, the packages they form and the order they initialise in.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use colibri_syntax::ast::{self, ItemKind, NodeId, TopLevel};
use colibri_syntax::{Diagnostic, FileId, SourceMap, Span, parse_file};

use super::cfg::{self, BuildCfg};
use super::fs::{SourceFs, leaves_repository, normalize};
use super::git;
use super::lock::{self, LOCK_FILE, Lock};
use super::manifest::{
    self, Features, GitSource, Manifest, RustSource, Source, UrlKind, classify_url,
    feature_name_problem,
};
use super::sync::{in_dir, package_dir};
use super::toml;
use super::{
    BUILT_IN_NAMESPACES, Dropped, DroppedKind, ImportTarget, LIB_FILE, Loaded, MAIN_FILE,
    MISSING_STD_HINTS, ModuleMeta, PackageNode, RustBinding, SOURCE_EXT, WEB_OS,
    WEB_UNAVAILABLE_STD, std_module,
};

/// The manifest's file name.
pub const MANIFEST_FILE: &str = "colibri.toml";

/// Where a program starts.
#[derive(Clone, Copy, Debug)]
pub enum Entry<'a> {
    /// A script: its folder is the tree root (and the implicit package); a `colibri.toml` in
    /// that folder is read for its name and dependencies, but is not required.
    File(&'a Path),
    /// A package: a folder with a `colibri.toml`, started from its `main.colibri`.
    Package(&'a Path),
}

/// The program cannot be loaded at all (no diagnostic has a place to point to).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadError {
    pub path: String,
    pub message: String,
}

/// A root folder, its name and the trees of its dependencies.
struct Tree {
    root: PathBuf,
    name: String,
    /// A dependency of another tree: its modules are named after it.
    is_dep: bool,
    manifest_name: Option<String>,
    /// The manifest allows `extern` blocks (or there is none: a script).
    ffi: bool,
    /// The package comes from a git checkout (itself, or a path dependency inside one).
    from_git: bool,
    /// `allow-ffi` of the manifest: only the root's counts.
    allow_ffi: Vec<String>,
    /// Where each name of `allow_ffi` is written, with the manifest's file.
    allow_ffi_spans: Vec<Span>,
    /// `allow-rust` of the manifest, as `allow_ffi`.
    allow_rust: Vec<String>,
    allow_rust_spans: Vec<Span>,
    /// The first key of the manifest's `[rust-dependencies]`, if it has any.
    declares_rust: Option<Span>,
    deps: Vec<(String, usize)>,
    /// The feature names `@when` knows in this package's files, and those that are on.
    known_features: HashSet<String>,
    enabled_features: HashSet<String>,
    /// What the manifest declares, and where (for the messages about features).
    declared: Option<(Features, FileId)>,
    /// What each package that depends on this one asks of its features.
    requests: Vec<FeatureRequest>,
}

/// The features one dependent asks for in a dependency entry (`features`,
/// `default-features`).
struct FeatureRequest {
    /// The tree of the package that depends.
    from: usize,
    features: Vec<(String, Span)>,
    default_features: bool,
}

struct Disc {
    file: ast::File,
    name: String,
    tree: usize,
    package: usize,
    entry: bool,
    /// A standard library module written in Colibri.
    std: bool,
    imports: Vec<(NodeId, ImportTarget)>,
    excluded: Vec<cfg::Excluded>,
}

/// One way an import could be satisfied.
enum Candidate {
    Local {
        file: PathBuf,
        tree: usize,
        rel: PathBuf,
    },
    Dependency {
        name: String,
        file: PathBuf,
        tree: usize,
        rel: PathBuf,
    },
    Host(String),
    Std(String),
    /// A standard library module written in Colibri and embedded in the toolchain
    /// ([`LoadOptions::std_sources`]), by its full name (`std.vec`).
    StdSource(String),
}

impl Candidate {
    fn describe(&self, fs: &dyn SourceFs) -> String {
        match self {
            Candidate::Local { file, .. } => format!("the file `{}`", fs.display_name(file)),
            Candidate::Dependency { name, file, .. } => {
                format!("the dependency `{name}` (`{}`)", fs.display_name(file))
            }
            Candidate::Host(name) => format!("the host module `{name}`"),
            Candidate::Std(name) | Candidate::StdSource(name) => {
                format!("the standard library module `{name}`")
            }
        }
    }
}

struct Loader<'a> {
    fs: &'a dyn SourceFs,
    sources: &'a mut SourceMap,
    host_modules: &'a [String],
    /// The standard modules written in Colibri: (full name, text).
    std_sources: Vec<(String, &'static str)>,
    /// The synthetic tree that holds them, made when one is first imported.
    std_tree: Option<usize>,
    trees: Vec<Tree>,
    trees_by_dir: HashMap<PathBuf, usize>,
    discs: Vec<Option<Disc>>,
    by_path: HashMap<PathBuf, usize>,
    pending: VecDeque<usize>,
    packages: Vec<PackageNode>,
    package_keys: HashMap<(usize, PathBuf), usize>,
    diags: Vec<Diagnostic>,
    dropped: Vec<Dropped>,
    cfg: BuildCfg,
    /// `colibri.lock` of the root package, read when the first git dependency needs it.
    lock: Option<Lock>,
    lock_read: bool,
    /// Pairs of trees already reported as one name twice.
    clashes: HashSet<(usize, usize)>,
    /// Trees already reported for `ffi = true` without the root's `allow-ffi`.
    ffi_reported: HashSet<usize>,
    /// The same for `[rust-dependencies]` without the root's `allow-rust`.
    rust_reported: HashSet<usize>,
    /// The keys of every `[rust-dependencies]` seen so far, with what each names (module
    /// names are global to the program), in the order the packages were loaded.
    rust_bindings: Vec<RustBinding>,
    rust_identities: Vec<(String, String, Span)>,
    /// The package that declares each binding key, and whether its `<key>.cbi` exists: only
    /// that package may import the key.
    binding_owner: HashMap<String, (usize, bool)>,
}

/// The interface file of the binding module `key`: `<key>.cbi`, next to `colibri.toml`.
pub fn binding_interface_name(key: &str) -> String {
    format!("{key}.cbi")
}

/// The Rust bindings of the package in `dir`: each key of its `[rust-dependencies]` with the
/// interface file `colibri check` reads for it (`<key>.cbi` in `dir`, which may not exist yet).
/// Empty when there is no manifest or it does not parse: the loader reports that. No other
/// `.cbi` in the folder is a binding. Nothing here calls cargo.
pub fn rust_binding_files(fs: &dyn SourceFs, dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(text) = fs.read(&dir.join(MANIFEST_FILE)) else {
        return Vec::new();
    };
    let Ok(manifest) = manifest::parse(FileId(0), &text) else {
        return Vec::new();
    };
    manifest
        .rust_dependencies
        .into_iter()
        .map(|r| {
            let file = dir.join(binding_interface_name(&r.name));
            (r.name, file)
        })
        .collect()
}

/// The file that marks a folder as a cache (the standard marker, written by Cargo's `target`
/// and by many other tools): what is in it is not source.
pub const CACHE_TAG_FILE: &str = "CACHEDIR.TAG";

/// What a `CACHEDIR.TAG` starts with (the Cache Directory Tagging Specification): a file of
/// that name that does not start with it is not a tag.
pub const CACHE_TAG_SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";

/// Whether a folder is no part of the source tree on its own: its name starts with `.`, or it
/// holds a `CACHEDIR.TAG` that starts with the standard signature (only its first 43 bytes are
/// read). `target` and `node_modules` are ordinary folders to Colibri.
pub fn is_hidden_or_cache(fs: &dyn SourceFs, name: &str, path: &Path) -> bool {
    name.starts_with('.') || has_cache_tag(fs, path)
}

fn has_cache_tag(fs: &dyn SourceFs, dir: &Path) -> bool {
    let tag = dir.join(CACHE_TAG_FILE);
    fs.is_file(&tag)
        && fs
            .read_prefix(&tag, CACHE_TAG_SIGNATURE.len())
            .is_some_and(|head| head == CACHE_TAG_SIGNATURE.as_bytes())
}

/// Whether the walk over the files of a package (every module of `colibri check <folder>`, and
/// what the language server reads) leaves a folder out: [`is_hidden_or_cache`], or a
/// `colibri.toml` of its own (another package). An explicit `import` does not look at this.
pub fn skipped_folder(fs: &dyn SourceFs, name: &str, path: &Path) -> bool {
    is_hidden_or_cache(fs, name, path) || fs.is_file(&path.join(MANIFEST_FILE))
}

/// What else `load` may do.
#[derive(Clone, Debug, Default)]
pub struct LoadOptions {
    /// For a package: load every `.colibri` file under its root, not only the modules the
    /// entry reaches by `import` (what `colibri test` needs to find every `test` block).
    /// Folders that [`skipped_folder`] names are not walked (an `import` still reaches into them).
    /// Ignored for a script.
    pub all_modules: bool,
    /// A script is read as a module of the package that holds it, when there is a `colibri.toml`
    /// in a folder above the script's own: its imports are the package's, not those of the
    /// folder it happens to be in (what `colibri test FILE` needs). Without it a script reads
    /// its own folder.
    pub enclosing_package: bool,
    /// What `@when` conditions are decided with (DESIGN §3.6).
    pub cfg: BuildCfg,
    /// The standard library modules that are Colibri source embedded in the toolchain, as
    /// (full name such as `std.vec`, text). `import vec` and `import std.vec` mean one when no
    /// file or dependency has that name (like a host module). The text is parsed only when an
    /// import resolves to it, as the module `std.vec` of the package `std`, with the virtual
    /// file name `<std>/vec.colibri`.
    pub std_sources: Vec<(String, &'static str)>,
}

/// The folder name of the synthetic tree of the standard modules written in Colibri.
pub const STD_SOURCE_ROOT: &str = "<std>";

/// Loads the program that starts at `entry`, reading through `fs` and adding every file it
/// reads to `sources` (so spans name their files). `host_modules` are the named host modules
/// `import` may resolve to.
pub fn load(
    fs: &dyn SourceFs,
    sources: &mut SourceMap,
    entry: Entry<'_>,
    host_modules: &[String],
) -> Result<Loaded, LoadError> {
    load_with(fs, sources, entry, host_modules, LoadOptions::default())
}

/// What to say when `path` names the manifest or the lock file of a package, which is never
/// Colibri source (its text would be parsed and printed as such): `None` for any other file.
/// The names are compared without regard to case, as the file systems that ignore it do. The
/// name is tested as it is given: a link with another name that points at a manifest
/// (`x.colibri -> colibri.toml`) is its owner's own statement that the file is a script, and
/// the path is not resolved.
pub fn not_a_script(path: &Path) -> Option<String> {
    not_a_script_plainly(path)
        .map(|message| format!("{message}: pass the folder that holds it instead"))
}

/// What [`not_a_script`] says without the advice to pass the folder, for a place where a
/// folder cannot be given (the REPL's `:load`, which reads one script).
pub fn not_a_script_plainly(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let (file, what) = if name.eq_ignore_ascii_case(MANIFEST_FILE) {
        (MANIFEST_FILE, "manifest")
    } else if name.eq_ignore_ascii_case(super::lock::LOCK_FILE) {
        (super::lock::LOCK_FILE, "lock file")
    } else {
        return None;
    };
    Some(format!("`{file}` is the {what} of a package, not a script"))
}

/// [`load`] with options.
pub fn load_with(
    fs: &dyn SourceFs,
    sources: &mut SourceMap,
    entry: Entry<'_>,
    host_modules: &[String],
    options: LoadOptions,
) -> Result<Loaded, LoadError> {
    let mut loader = Loader::new(fs, sources, host_modules, options.cfg.clone());
    loader.std_sources = options.std_sources.clone();
    // Flags are checked like the names in a manifest. A bad one is reported once, and left out
    // so that it does not also come back as "not declared".
    let mut flag_problems = Vec::new();
    loader
        .cfg
        .features
        .retain(|name| match feature_name_problem(name) {
            Some(problem) => {
                flag_problems.push((name.clone(), problem));
                false
            }
            None => true,
        });
    for (name, (message, hint)) in flag_problems {
        let text = format!("feature {name}\n");
        let file = loader.sources.add_file("<build flags>".to_string(), text);
        let span = Span::new(file, 8, 8 + name.len() as u32);
        loader
            .diags
            .push(Diagnostic::error(message, span).with_hint(hint));
    }
    // A script that `colibri test` runs belongs to the package that holds it: its imports are
    // the package's, not those of the folder it happens to be in.
    let mut enclosing: Option<PathBuf> = None;
    let (root, file, require_manifest) = match entry {
        Entry::File(path) => {
            if let Some(message) = not_a_script(path) {
                return Err(LoadError {
                    path: fs.display_name(path),
                    message,
                });
            }
            let root = path.parent().map(Path::to_path_buf).unwrap_or_default();
            let name = path
                .file_name()
                .map(PathBuf::from)
                .ok_or_else(|| LoadError {
                    path: fs.display_name(path),
                    message: "this is not a file".to_string(),
                })?;
            match options
                .enclosing_package
                .then(|| enclosing_package(fs, path))
                .flatten()
            {
                Some((package, rel)) => {
                    enclosing = Some(package.join(&rel));
                    (package, rel, false)
                }
                None => (root, name, false),
            }
        }
        Entry::Package(dir) => (dir.to_path_buf(), PathBuf::from(MAIN_FILE), true),
    };
    if require_manifest && !fs.is_dir(&root) {
        return Err(LoadError {
            path: fs.display_name(&root),
            message: "no such folder".to_string(),
        });
    }
    let tree = loader
        .load_tree(&root, require_manifest, false, None, None)
        .map_err(|message| LoadError {
            path: fs.display_name(&root.join(MANIFEST_FILE)),
            message,
        })?;
    loader.warn_unknown_allow_ffi();
    loader.warn_unknown_allow_rust();
    loader.resolve_features();
    let entry_path = match entry {
        Entry::File(path) => enclosing.unwrap_or_else(|| path.to_path_buf()),
        Entry::Package(_) => root.join(&file),
    };
    // A package without `main.colibri` but with `lib.colibri` is a library: its entry is
    // `lib.colibri` (and what that reaches; `all_modules` adds the rest), so that it can be
    // checked and tested on its own. Running it is the caller's refusal (`Loaded::library`).
    let mut library = false;
    let (entry_path, file) = if matches!(entry, Entry::Package(_))
        && !fs.is_file(&entry_path)
        && fs.is_file(&root.join(LIB_FILE))
    {
        library = true;
        (root.join(LIB_FILE), PathBuf::from(LIB_FILE))
    } else {
        (entry_path, file)
    };
    if matches!(entry, Entry::Package(_)) && !fs.is_file(&entry_path) {
        return Err(LoadError {
            path: fs.display_name(&entry_path),
            message: "the package has no `main.colibri` or `lib.colibri` to start from".to_string(),
        });
    }
    let text = fs.read(&entry_path).map_err(|message| LoadError {
        path: fs.display_name(&entry_path),
        message,
    })?;
    let entry_id = loader.add_module(&entry_path, text, tree, &file, true);
    loader.pending.push_back(entry_id);
    while let Some(id) = loader.pending.pop_front() {
        loader.resolve_imports(id);
    }
    if options.all_modules && matches!(entry, Entry::Package(_)) {
        loader.add_tree_modules(tree, &root, Path::new(""));
        while let Some(id) = loader.pending.pop_front() {
            loader.resolve_imports(id);
        }
    }
    let mut loaded = loader.finish(entry_id);
    loaded.library = library;
    Ok(loaded)
}

/// The package that holds the script at `path` when its manifest is in a folder above the
/// script's own: the folder of that `colibri.toml`, and the script's path below it. `None` when
/// the script's own folder has the manifest or none of the folders above does (a loose script).
fn enclosing_package(fs: &dyn SourceFs, path: &Path) -> Option<(PathBuf, PathBuf)> {
    let absolute = std::path::absolute(path).ok()?;
    let own = absolute.parent()?;
    if fs.is_file(&own.join(MANIFEST_FILE)) {
        return None;
    }
    let root = own
        .ancestors()
        .skip(1)
        .find(|dir| fs.is_file(&dir.join(MANIFEST_FILE)))?;
    let rel = absolute.strip_prefix(root).ok()?.to_path_buf();
    Some((root.to_path_buf(), rel))
}

/// Whether the package in `dir`, or a package it depends on, declares `[rust-dependencies]`:
/// only the manifests are read (the root's and each dependency's, which `load_tree` reads before
/// any source file), no module is, so the answer costs what the manifests cost, whatever the size
/// of the program. Problems in a manifest are not reported here: the load that follows says them.
pub fn declares_rust_bindings(
    fs: &dyn SourceFs,
    dir: &Path,
    cfg: BuildCfg,
) -> Result<bool, LoadError> {
    let mut sources = SourceMap::new();
    let mut loader = Loader::new(fs, &mut sources, &[], cfg);
    loader
        .load_tree(dir, true, false, None, None)
        .map_err(|message| LoadError {
            path: fs.display_name(&dir.join(MANIFEST_FILE)),
            message,
        })?;
    Ok(!loader.rust_bindings.is_empty())
}

impl<'a> Loader<'a> {
    fn new(
        fs: &'a dyn SourceFs,
        sources: &'a mut SourceMap,
        host_modules: &'a [String],
        cfg: BuildCfg,
    ) -> Self {
        Loader {
            fs,
            sources,
            host_modules,
            std_sources: Vec::new(),
            std_tree: None,
            trees: Vec::new(),
            trees_by_dir: HashMap::new(),
            discs: Vec::new(),
            by_path: HashMap::new(),
            pending: VecDeque::new(),
            packages: Vec::new(),
            package_keys: HashMap::new(),
            diags: Vec::new(),
            dropped: Vec::new(),
            cfg,
            lock: None,
            lock_read: false,
            clashes: HashSet::new(),
            ffi_reported: HashSet::new(),
            rust_reported: HashSet::new(),
            rust_bindings: Vec::new(),
            rust_identities: Vec::new(),
            binding_owner: HashMap::new(),
        }
    }

    /// Decides which features are on in every package, once the whole tree of manifests is
    /// read (DESIGN §3.6). The root package takes the build's flags (`--feature`,
    /// `--no-default-features`). A dependency gets the union of what every package that depends
    /// on it asks for, plus its `default` list unless every one of them says
    /// `default-features = false`. A feature a dependent asks for that the dependency does not
    /// declare is an error that names both manifests.
    fn resolve_features(&mut self) {
        for t in 0..self.trees.len() {
            let is_dep = self.trees[t].is_dep;
            let mut requested: Vec<String> = Vec::new();
            let defaults;
            if is_dep {
                defaults = self.trees[t].requests.iter().any(|r| r.default_features);
                let requests = std::mem::take(&mut self.trees[t].requests);
                for r in &requests {
                    for (name, span) in &r.features {
                        if !requested.contains(name) {
                            requested.push(name.clone());
                        }
                        self.check_requested(t, name, Some((r.from, *span)));
                    }
                }
                self.trees[t].requests = requests;
            } else {
                requested = self.cfg.features.clone();
                defaults = !self.cfg.no_default_features;
                for name in requested.clone() {
                    self.check_requested(t, &name, None);
                }
            }
            let (known, on) = match &self.trees[t].declared {
                Some((features, _)) => {
                    let known = features.declared.iter().map(|(n, _)| n.clone()).collect();
                    // A request for a feature that is not declared was reported; leave it out.
                    let asked: Vec<String> =
                        requested.into_iter().filter(|n| features.has(n)).collect();
                    let on = features.enabled(&asked, !defaults);
                    (known, on.into_iter().collect())
                }
                // A script has no manifest: the flags the build turned on are the features there
                // are.
                None => {
                    let on: HashSet<String> = requested.into_iter().collect();
                    (on.clone(), on)
                }
            };
            self.trees[t].known_features = known;
            self.trees[t].enabled_features = on;
        }
    }

    /// Reports a requested feature the package of tree `t` does not declare. `from` is the
    /// dependent and the place in its manifest; `None` is a flag of the build.
    fn check_requested(&mut self, t: usize, name: &str, from: Option<(usize, Span)>) {
        let Some((features, file)) = &self.trees[t].declared else {
            return;
        };
        if features.has(name) {
            return;
        }
        let declared: Vec<&str> = features.declared.iter().map(|(n, _)| n.as_str()).collect();
        let hint = if declared.is_empty() {
            "declare it in a `[features]` table: `name = []`".to_string()
        } else {
            format!("the declared features are: {}", declared.join(", "))
        };
        let manifest = self.trees[t].root.join(MANIFEST_FILE);
        let diag = match from {
            None => Diagnostic::error(
                format!("the feature `{name}` is not declared in `colibri.toml`"),
                Span::new(*file, 0, 0),
            )
            .with_hint(hint),
            Some((dependent, span)) => Diagnostic::error(
                format!(
                    "the package `{}` asks for the feature `{name}` of `{}`, which `{}` does not declare",
                    self.trees[dependent].name, self.trees[t].name, self.trees[t].name
                ),
                span,
            )
            .with_label(
                Span::new(*file, 0, 0),
                format!("the features of `{}` are declared here", self.trees[t].name),
            )
            .with_hint(format!("{hint} (in `{}`)", self.fs.display_name(&manifest))),
        };
        self.diags.push(diag);
    }

    /// Reads the manifest of the tree rooted at `dir` (and, recursively, its dependencies).
    /// `Err` is a message about the folder itself.
    /// Reads a manifest or a lock file, `text`, through [`toml::read_config`] and puts what
    /// it says to show in the source map: every snippet and printed line of the file comes
    /// from that text, never from `text`.
    fn read_config_file(
        &mut self,
        path: &Path,
        text: &str,
        name: &str,
    ) -> (FileId, Result<Vec<toml::Table>, Vec<Diagnostic>>) {
        let file = self.sources.next_file_id();
        let config = toml::read_config(file, text, name);
        let added = self
            .sources
            .add_file(self.fs.display_name(path), config.display);
        debug_assert_eq!(added, file);
        (file, config.tables)
    }

    fn load_tree(
        &mut self,
        dir: &Path,
        require_manifest: bool,
        is_dep: bool,
        git_root: Option<PathBuf>,
        remote_url: Option<String>,
    ) -> Result<usize, String> {
        let key = self.fs.canonical(dir);
        if let Some(&t) = self.trees_by_dir.get(&key) {
            return Ok(t);
        }
        let manifest_path = dir.join(MANIFEST_FILE);
        let mut manifest: Option<(Manifest, FileId)> = None;
        if self.fs.is_file(&manifest_path) {
            let text = self
                .fs
                .read(&manifest_path)
                .map_err(|e| format!("cannot read it: {e}"))?;
            let (file, tables) = self.read_config_file(&manifest_path, &text, MANIFEST_FILE);
            match manifest::from_tables(file, tables) {
                Ok(m) => manifest = Some((m, file)),
                Err(diags) => self.diags.extend(diags),
            }
        } else if require_manifest {
            return Err(format!(
                "there is no `{MANIFEST_FILE}` in `{}`",
                display_dir(self.fs, dir)
            ));
        }
        let folder_name = normalize(dir)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "main".to_string());
        let tree = self.trees.len();
        self.trees.push(Tree {
            root: dir.to_path_buf(),
            name: manifest
                .as_ref()
                .map_or(folder_name, |(m, _)| m.name.clone()),
            is_dep,
            manifest_name: manifest.as_ref().map(|(m, _)| m.name.clone()),
            // A script with no manifest is the program itself: its host decides.
            ffi: manifest.as_ref().is_none_or(|(m, _)| m.ffi),
            from_git: git_root.is_some(),
            allow_ffi: manifest
                .as_ref()
                .map(|(m, _)| m.allow_ffi.clone())
                .unwrap_or_default(),
            allow_ffi_spans: manifest
                .as_ref()
                .map(|(m, _)| m.allow_ffi_spans.clone())
                .unwrap_or_default(),
            allow_rust: manifest
                .as_ref()
                .map(|(m, _)| m.allow_rust.clone())
                .unwrap_or_default(),
            allow_rust_spans: manifest
                .as_ref()
                .map(|(m, _)| m.allow_rust_spans.clone())
                .unwrap_or_default(),
            declares_rust: manifest
                .as_ref()
                .and_then(|(m, _)| m.rust_dependencies.first().map(|r| r.span)),
            deps: Vec::new(),
            known_features: HashSet::new(),
            enabled_features: HashSet::new(),
            declared: manifest.as_ref().map(|(m, f)| (m.features.clone(), *f)),
            requests: Vec::new(),
        });
        self.trees_by_dir.insert(key, tree);
        if let Some((m, _)) = &manifest {
            self.check_rust_dependencies(tree, dir, m, git_root.as_deref(), remote_url.as_deref());
            for dep in &m.dependencies {
                let (dep_dir, dep_root, dep_remote, span) = match &dep.source {
                    Source::Path { path, path_span } => {
                        let dep_dir = normalize(&dir.join(path));
                        // A package from git is judged by the text of its path first: no
                        // folder outside the repository is looked at (not even to see
                        // whether it is there) when its manifest names one.
                        if let Some(root) = &git_root
                            && leaves_repository(root, dir, path)
                        {
                            self.diags.push(leaves_repository_diagnostic(
                                self.fs, &dep.name, &dep_dir, *path_span,
                            ));
                            continue;
                        }
                        if !self.fs.is_dir(&dep_dir) {
                            self.diags.push(
                                Diagnostic::error(
                                    format!(
                                        "the dependency `{}` is not at `{}`: no such folder",
                                        dep.name,
                                        display_dir(self.fs, &dep_dir)
                                    ),
                                    *path_span,
                                )
                                .with_hint(
                                    "`path` is relative to the folder of this `colibri.toml`",
                                ),
                            );
                            continue;
                        }
                        if let Some(root) = &git_root
                            && !self.fs.inside(&dep_dir, root)
                        {
                            self.diags.push(leaves_repository_diagnostic(
                                self.fs, &dep.name, &dep_dir, *path_span,
                            ));
                            continue;
                        }
                        (dep_dir, git_root.clone(), remote_url.clone(), *path_span)
                    }
                    Source::Git(source) => {
                        if let Some(from_url) = &remote_url
                            && classify_url(&source.url) == Ok(UrlKind::Local)
                        {
                            self.diags.push(
                                Diagnostic::error(
                                    format!(
                                        "the package `{}`, fetched from `{}`, depends on `{}` at the local repository `{}`",
                                        m.name,
                                        git::redact_url(from_url),
                                        dep.name,
                                        git::redact_url(&source.url)
                                    ),
                                    source.url_span,
                                )
                                .with_hint("a package from a remote url may not use a local path or a `file://` url"),
                            );
                            continue;
                        }
                        match self.git_checkout(&dep.name, source) {
                            Ok(checkout) => {
                                let package = package_dir(&checkout, source.dir.as_deref());
                                if let Some(dir) = &source.dir
                                    && (!self.fs.is_dir(&package)
                                        || !self.fs.inside(&package, &checkout))
                                {
                                    self.diags.push(
                                        Diagnostic::error(
                                            format!(
                                                "the git dependency `{}` has no folder `{dir}` in its repository",
                                                dep.name
                                            ),
                                            source.url_span,
                                        )
                                        .with_hint("`dir` is relative to the root of the repository, at the locked commit and not above it; the case of the letters counts (git is case-sensitive, a macOS or Windows disk may not be)"),
                                    );
                                    continue;
                                }
                                let dep_remote = if classify_url(&source.url) == Ok(UrlKind::Remote)
                                {
                                    Some(source.url.clone())
                                } else {
                                    remote_url.clone()
                                };
                                (package, Some(checkout), dep_remote, source.url_span)
                            }
                            Err(diag) => {
                                self.diags.push(diag);
                                continue;
                            }
                        }
                    }
                };
                match self.load_tree(&dep_dir, true, true, dep_root, dep_remote) {
                    Ok(t) => {
                        if self.trees[t]
                            .manifest_name
                            .as_deref()
                            .is_some_and(|n| n != dep.name)
                        {
                            let found = self.trees[t].manifest_name.clone().unwrap_or_default();
                            self.diags.push(
                                Diagnostic::error(
                                    format!(
                                        "the dependency `{}` is called `{found}` in its own `{MANIFEST_FILE}`",
                                        dep.name
                                    ),
                                    dep.name_span,
                                )
                                .with_hint("the name before `=` and the package `name` must agree"),
                            );
                        }
                        self.trees[t].requests.push(FeatureRequest {
                            from: tree,
                            features: dep.features.clone(),
                            default_features: dep.default_features,
                        });
                        self.check_ffi_allowed(tree, t, dep.name_span);
                        self.check_rust_allowed(tree, t, dep.name_span);
                        self.report_clash(t, dep.name_span);
                        self.trees[tree].deps.push((dep.name.clone(), t));
                    }
                    Err(message) => self.diags.push(Diagnostic::error(
                        format!("the dependency `{}`: {message}", dep.name),
                        span,
                    )),
                }
            }
        }
        Ok(tree)
    }

    /// A package from git that declares `ffi = true` must be listed in the root package's
    /// `allow-ffi` (DESIGN §15.3): FFI is a capability, and a dependency the user never read
    /// (a transitive one) must not be able to link C code just by saying so itself.
    fn check_ffi_allowed(&mut self, dependent: usize, t: usize, span: Span) {
        if !self.trees[t].from_git
            || !self.trees[t].ffi
            || self.trees[t].manifest_name.is_none()
            || !self.ffi_reported.insert(t)
        {
            return;
        }
        let name = self.trees[t].name.clone();
        if self.trees[0].allow_ffi.contains(&name) {
            return;
        }
        self.trees[t].ffi = false;
        let root = &self.trees[0];
        let root_manifest = root.root.join(MANIFEST_FILE);
        self.diags.push(
            Diagnostic::error(
                format!(
                    "the git dependency `{name}` declares `ffi = true` (it may link C code), and the package `{}` has not allowed it; it is needed by `{}`",
                    root.name, self.trees[dependent].name
                ),
                span,
            )
            .with_hint(format!(
                "to allow it, add `allow-ffi = [\"{name}\"]` to the `[package]` table of `{}`",
                self.fs.display_name(&root_manifest)
            )),
        );
    }

    /// The keys of `[rust-dependencies]` become module names, so they may not take a name that
    /// the standard library has (`math = { path = ".." }` would hide `import math`). The root's
    /// keys of every package also need their `<key>.cbi` next to that package's manifest
    /// (`colibri bindings` writes it), and a key may be used once in the whole program: host
    /// modules are global, so two packages with one key (or one crate under two keys) would
    /// register the same module twice.
    fn check_rust_dependencies(
        &mut self,
        tree: usize,
        dir: &Path,
        m: &Manifest,
        git_root: Option<&Path>,
        remote_url: Option<&str>,
    ) {
        let from_git = git_root.is_some();
        for r in &m.rust_dependencies {
            if let (Some(from_url), RustSource::Git { url, .. }) = (remote_url, &r.source)
                && classify_url(url) == Ok(UrlKind::Local)
            {
                self.diags.push(
                    Diagnostic::error(
                        format!(
                            "the package `{}`, fetched from `{}`, has the Rust dependency `{}` at the local repository `{}`",
                            m.name,
                            git::redact_url(from_url),
                            r.name,
                            git::redact_url(url)
                        ),
                        r.span,
                    )
                    .with_hint("a package from a remote url may not use a local path or a `file://` url"),
                );
                continue;
            }
            // A crate of a package from git stays inside the repository, as its path
            // dependencies do: the text of the path is judged first, then where it really is.
            if let (Some(root), RustSource::Path { path }) = (git_root, &r.source) {
                let crate_dir = normalize(&dir.join(path));
                if leaves_repository(root, dir, path)
                    || !self.fs.inside(&crate_dir, root)
                {
                    self.diags.push(
                        Diagnostic::error(
                            format!(
                                "the Rust dependency `{}` leaves the git repository it is in (`{}`)",
                                r.name,
                                display_dir(self.fs, &crate_dir)
                            ),
                            r.span,
                        )
                        .with_hint("a package from git may only use folders of its own repository"),
                    );
                    continue;
                }
            }
            if BUILT_IN_NAMESPACES.iter().any(|(n, _)| *n == r.name) {
                self.diags.push(
                    Diagnostic::error(
                        format!(
                            "the Rust dependency `{}` has the name of a built-in of the language",
                            r.name
                        ),
                        r.span,
                    )
                    .with_hint("the key is the module name `import` uses: choose another"),
                );
                continue;
            }
            let std_name = std_module(&[r.name.as_str()], self.host_modules)
                .or_else(|| self.std_source_name(&[r.name.as_str()]));
            if let Some(std_name) = std_name {
                self.diags.push(
                    Diagnostic::error(
                        format!(
                            "the Rust dependency `{}` has the name of the standard library module `{std_name}`",
                            r.name
                        ),
                        r.span,
                    )
                    .with_hint("the key is the module name `import` uses: choose another"),
                );
                continue;
            }
            if r.name == "std" {
                self.diags.push(
                    Diagnostic::error("`std` is reserved for the standard library", r.span)
                        .with_hint("the key is the module name `import` uses: choose another"),
                );
                continue;
            }
            let id = r.source.identity(Some(dir));
            if let Some((_, _, first)) = self.rust_identities.iter().find(|(k, _, _)| *k == r.name)
            {
                self.diags.push(
                    Diagnostic::error(
                        format!(
                            "the Rust dependency `{}` is already declared by another package: a key names one module in the whole program",
                            r.name
                        ),
                        r.span,
                    )
                    .with_label(*first, "first declared here")
                    .with_hint(
                        "even the same crate cannot be declared twice under one key: the two packages could pin different revisions or features, and the one runner registers one module for the key. Declare it in one package and call the module through the package that declares it",
                    ),
                );
                continue;
            }
            if let Some((first_key, _, first)) =
                self.rust_identities.iter().find(|(_, i, _)| *i == id)
            {
                self.diags.push(
                    Diagnostic::error(
                        format!(
                            "the Rust dependency `{}` is the same crate as `{first_key}`, which another package declares",
                            r.name
                        ),
                        r.span,
                    )
                    .with_label(*first, "first declared here")
                    .with_hint(
                        "a crate registers one module in the runner, under one key: declare it once in the whole program (a second package would have its own `.cbi` that could drift from the first)",
                    ),
                );
                continue;
            }
            self.rust_identities.push((r.name.clone(), id, r.span));
            let cbi = dir.join(binding_interface_name(&r.name));
            if !self.fs.is_file(&cbi) {
                let mut d = Diagnostic::error(
                    format!(
                        "`{0}` is a Rust binding: run `colibri bindings` to generate `{0}.cbi`",
                        r.name
                    ),
                    r.span,
                );
                d = d.with_hint(if from_git {
                    "the file sits next to this `colibri.toml`; the author of this git package must generate it and commit it"
                } else {
                    "the file sits next to `colibri.toml`; commit it so `colibri check` needs no Rust toolchain"
                });
                self.diags.push(d);
            }
            let exists = self.fs.is_file(&cbi);
            self.binding_owner.insert(r.name.clone(), (tree, exists));
            let allowed = !from_git || self.trees[0].allow_rust.contains(&self.trees[tree].name);
            self.rust_bindings.push(RustBinding {
                key: r.name.clone(),
                span: r.span,
                interface: cbi,
                from_git,
                allowed,
            });
        }
    }

    /// A package from git that declares `[rust-dependencies]` must be listed in the root
    /// package's `allow-rust`: building its crates runs Rust build scripts, which a package
    /// nobody read must not be able to ask for just by saying so (as for `allow-ffi`).
    fn check_rust_allowed(&mut self, dependent: usize, t: usize, span: Span) {
        let Some(_) = self.trees[t].declares_rust else {
            return;
        };
        if !self.trees[t].from_git || !self.rust_reported.insert(t) {
            return;
        }
        let name = self.trees[t].name.clone();
        if self.trees[0].allow_rust.contains(&name) {
            return;
        }
        let root = &self.trees[0];
        let root_manifest = root.root.join(MANIFEST_FILE);
        self.diags.push(
            Diagnostic::error(
                format!(
                    "the git dependency `{name}` declares `[rust-dependencies]` (it may build Rust code), and the package `{}` has not allowed it; it is needed by `{}`",
                    root.name, self.trees[dependent].name
                ),
                span,
            )
            .with_hint(format!(
                "to allow it, add `allow-rust = [\"{name}\"]` to the `[package]` table of `{}`",
                self.fs.display_name(&root_manifest)
            )),
        );
    }

    /// A name in the root package's `allow-rust` that is no dependency allows nothing.
    fn warn_unknown_allow_rust(&mut self) {
        let Some(root) = self.trees.first() else {
            return;
        };
        let unknown: Vec<(String, Span)> = root
            .allow_rust
            .iter()
            .zip(&root.allow_rust_spans)
            .filter(|(name, _)| !self.trees.iter().any(|t| t.is_dep && t.name == **name))
            .map(|(n, s)| (n.clone(), *s))
            .collect();
        for (name, span) in unknown {
            self.diags.push(
                Diagnostic::warning(
                    format!(
                        "`allow-rust` lists `{name}`, which is not a dependency of this package"
                    ),
                    span,
                )
                .with_hint(
                    "check the spelling: the name is the one before `=` in `[dependencies]`",
                ),
            );
        }
    }

    /// A name in the root package's `allow-ffi` that is no dependency (direct or transitive)
    /// allows nothing: most likely a misspelling, which would leave the real one refused.
    fn warn_unknown_allow_ffi(&mut self) {
        let Some(root) = self.trees.first() else {
            return;
        };
        let unknown: Vec<(String, Span)> = root
            .allow_ffi
            .iter()
            .zip(&root.allow_ffi_spans)
            .filter(|(name, _)| !self.trees.iter().any(|t| t.is_dep && t.name == **name))
            .map(|(n, s)| (n.clone(), *s))
            .collect();
        for (name, span) in unknown {
            self.diags.push(
                Diagnostic::warning(
                    format!(
                        "`allow-ffi` lists `{name}`, which is not a dependency of this package"
                    ),
                    span,
                )
                .with_hint(
                    "check the spelling: the name is the one before `=` in `[dependencies]`",
                ),
            );
        }
    }

    /// Two different packages with one name cannot both be imported as that name: say so.
    fn report_clash(&mut self, t: usize, span: Span) {
        let name = self.trees[t].name.clone();
        let Some(other) = (0..t).find(|&o| {
            self.trees[o].is_dep
                && self.trees[o].name == name
                && self.fs.canonical(&self.trees[o].root) != self.fs.canonical(&self.trees[t].root)
        }) else {
            return;
        };
        if !self.clashes.insert((other, t)) {
            return;
        }
        self.diags.push(
            Diagnostic::error(
                format!(
                    "two different packages are both called `{name}`: `{}` and `{}`",
                    display_dir(self.fs, &self.trees[other].root),
                    display_dir(self.fs, &self.trees[t].root)
                ),
                span,
            )
            .with_hint(
                "a build can have one version of a package; make the dependencies agree on one",
            ),
        );
    }

    /// The folder of the pinned checkout of a git dependency; never fetches.
    fn git_checkout(&mut self, name: &str, source: &GitSource) -> Result<PathBuf, Diagnostic> {
        let span = source.url_span;
        let fetch_hint = "run `colibri check` or `colibri update` in a terminal to fetch it (editors and the language server never use the network)";
        if !self.lock_read {
            self.lock_read = true;
            let root = self
                .trees
                .first()
                .map(|t| t.root.clone())
                .unwrap_or_default();
            let path = root.join(LOCK_FILE);
            if self.fs.is_file(&path) {
                match self.fs.read(&path) {
                    Ok(text) => {
                        let (_, tables) = self.read_config_file(&path, &text, LOCK_FILE);
                        match Lock::from_tables(tables) {
                            Ok(lock) => self.lock = Some(lock),
                            Err(d) => {
                                let hint = match &d.hint {
                                    Some(h) => format!("{h}; {}", lock::RECREATE_HINT),
                                    None => lock::RECREATE_HINT.to_string(),
                                };
                                self.diags.push(d.with_hint(hint));
                            }
                        }
                    }
                    Err(e) => self.diags.push(
                        Diagnostic::error(
                            format!("cannot read `{}`: {e}", self.fs.display_name(&path)),
                            span,
                        )
                        .with_hint(lock::RECREATE_HINT),
                    ),
                }
            }
        }
        let entry = match self.lock.as_ref().and_then(|l| l.entries.get(name)) {
            Some(e) if e.matches(source) => e.clone(),
            Some(e) => {
                let asked = source.spec.describe();
                return Err(Diagnostic::error(
                    format!(
                        "`{LOCK_FILE}` is out of date for the dependency `{name}`: it was locked for `{}`{} ({}), and `colibri.toml` now says `{}`{} ({asked})",
                        git::redact_url(&e.url),
                        in_dir(e.dir.as_deref()),
                        e.spec.describe(),
                        git::redact_url(&source.url),
                        in_dir(source.dir.as_deref())
                    ),
                    span,
                )
                .with_hint("run `colibri check` or `colibri update` to lock it again"));
            }
            None => {
                return Err(Diagnostic::error(
                    format!("the git dependency `{name}` is not in `{LOCK_FILE}` yet"),
                    span,
                )
                .with_hint(fetch_hint));
            }
        };
        let cache = self
            .fs
            .cache_root()
            .map_err(|m| Diagnostic::error(m, span))?;
        if let Err(why) = git::validate_commit(&entry.commit) {
            return Err(Diagnostic::error(
                format!("the git dependency `{name}` in `{LOCK_FILE}`: {why}"),
                span,
            ));
        }
        let dir = git::checkout_dir(&cache, &entry.url, &entry.commit);
        if !self.fs.is_file(&dir.join(git::COMPLETE_MARKER)) {
            return Err(Diagnostic::error(
                format!(
                    "the git dependency `{name}` ({}) is not in the cache",
                    entry.commit.get(..10).unwrap_or(&entry.commit)
                ),
                span,
            )
            .with_hint(fetch_hint));
        }
        Ok(dir)
    }

    /// Adds every source file under `dir` (`rel` is its path under the tree root) that is not a
    /// module yet, depth first in name order.
    fn add_tree_modules(&mut self, tree: usize, dir: &Path, rel: &Path) {
        for name in self.fs.list(dir) {
            let path = dir.join(&name);
            let rel_path = rel.join(&name);
            if self.fs.is_dir(&path) {
                // A link to a folder is not followed: its files are reached where they are
                // (and a link back up the tree would never end).
                if self.fs.is_symlink(&path) {
                    continue;
                }
                if !skipped_folder(self.fs, &name, &path) {
                    self.add_tree_modules(tree, &path, &rel_path);
                }
            } else if name.ends_with(&format!(".{SOURCE_EXT}"))
                && !self.by_path.contains_key(&self.fs.canonical(&path))
                && let Ok(text) = self.fs.read(&path)
            {
                let id = self.add_module(&path, text, tree, &rel_path, false);
                self.pending.push_back(id);
            }
        }
    }

    /// Registers and parses a file as a module of `tree`; `rel` is its path under the root.
    fn add_module(
        &mut self,
        path: &Path,
        text: String,
        tree: usize,
        rel: &Path,
        entry: bool,
    ) -> usize {
        let display = self.fs.display_name(path);
        let key = self.fs.canonical(path);
        self.add_module_named(display, key, text, tree, rel, entry, false)
    }

    /// [`Loader::add_module`] for a file known by `display` and registered under `key`.
    /// `std` marks a module of the standard library written in Colibri.
    #[allow(clippy::too_many_arguments)]
    fn add_module_named(
        &mut self,
        display: String,
        key: PathBuf,
        text: String,
        tree: usize,
        rel: &Path,
        entry: bool,
        std: bool,
    ) -> usize {
        let file_id = self.sources.add_file(display, text.clone());
        let (mut file, diags) = parse_file(file_id, &text);
        for d in diags.iter().filter(|d| d.is_error()) {
            self.dropped.push(Dropped {
                kind: DroppedKind::Syntax,
                span: d.span,
                message: d.message.clone(),
            });
        }
        self.diags.extend(diags);
        let env = cfg::Env {
            cfg: &self.cfg,
            known: &self.trees[tree].known_features,
            enabled: &self.trees[tree].enabled_features,
            has_manifest: self.trees[tree].manifest_name.is_some(),
        };
        let excluded = cfg::apply(&mut file, &text, &env, &mut self.diags);
        let package = self.package_of(tree, rel);
        let name = self.module_name(tree, rel, entry);
        let id = self.discs.len();
        self.discs.push(Some(Disc {
            file,
            name,
            tree,
            package,
            entry,
            std,
            imports: Vec::new(),
            excluded,
        }));
        self.by_path.insert(key, id);
        id
    }

    fn module_name(&self, tree: usize, rel: &Path, entry: bool) -> String {
        let stem = rel.with_extension("");
        let dotted = dotted(&stem);
        if entry {
            // A script is named by its path below its package (just the file's name when it
            // reads its own folder).
            return dotted;
        }
        let t = &self.trees[tree];
        if t.is_dep {
            if dotted == "lib" {
                t.name.clone()
            } else {
                format!("{}.{dotted}", t.name)
            }
        } else {
            dotted
        }
    }

    fn package_of(&mut self, tree: usize, rel: &Path) -> usize {
        let dir = rel.parent().map(Path::to_path_buf).unwrap_or_default();
        if let Some(&p) = self.package_keys.get(&(tree, dir.clone())) {
            return p;
        }
        let t = &self.trees[tree];
        let name = match (dir.as_os_str().is_empty(), t.is_dep) {
            (true, _) => t.name.clone(),
            (false, true) => format!("{}.{}", t.name, dotted(&dir)),
            (false, false) => dotted(&dir),
        };
        self.packages.push(PackageNode { name });
        let p = self.packages.len() - 1;
        self.package_keys.insert((tree, dir), p);
        p
    }

    fn resolve_imports(&mut self, id: usize) {
        let tree = self.discs[id].as_ref().map_or(0, |d| d.tree);
        let imports: Vec<(NodeId, ast::Import, Span)> = match &self.discs[id] {
            Some(disc) => disc
                .file
                .items
                .iter()
                .filter_map(|top| match top {
                    TopLevel::Item(item) => match &item.kind {
                        ItemKind::Import(imp) => Some((item.id, imp.clone(), item.span)),
                        _ => None,
                    },
                    TopLevel::Stmt(_) => None,
                })
                .collect(),
            None => return,
        };
        let mut resolved = Vec::new();
        for (node, imp, item_span) in imports {
            let target = self.resolve_import(tree, &imp, item_span);
            resolved.push((node, target));
        }
        if let Some(disc) = &mut self.discs[id] {
            disc.imports = resolved;
        }
    }

    /// The candidates an import path can mean, in a fixed order.
    fn candidates(&self, tree: usize, path: &[&str]) -> Vec<Candidate> {
        let mut out = Vec::new();
        let t = &self.trees[tree];
        // `std` is reserved for the standard library: `import std.math` is never a file, a
        // dependency or a host module (ARCHITECTURE §13).
        // The same goes for every import inside a module of the standard library written in
        // Colibri: it names the standard library only. Nothing is looked up on disk (the tree's
        // root is a virtual name, and a folder that happens to be called that is not the
        // library) and an embedder's own module of the same name does not take part.
        if path[0] == "std" || self.std_tree == Some(tree) {
            if let Some(name) = std_module(path, self.host_modules) {
                out.push(Candidate::Std(name));
            }
            if let Some(name) = self.std_source_name(path) {
                out.push(Candidate::StdSource(name));
            }
            out.retain(|c| !self.left_out_of_web(c));
            return out;
        }
        // 1. A file of this tree.
        let mut rel: PathBuf = path.iter().collect();
        rel.set_extension(SOURCE_EXT);
        let file = t.root.join(&rel);
        if self.fs.is_file(&file) {
            out.push(Candidate::Local { file, tree, rel });
        }
        // 2. A dependency of this tree.
        if let Some(&(_, dep)) = t.deps.iter().find(|(n, _)| n == path[0]) {
            let rel: PathBuf = if path.len() == 1 {
                PathBuf::from(LIB_FILE)
            } else {
                let mut r: PathBuf = path[1..].iter().collect();
                r.set_extension(SOURCE_EXT);
                r
            };
            let file = self.trees[dep].root.join(&rel);
            if self.fs.is_file(&file) {
                out.push(Candidate::Dependency {
                    name: path[0].to_string(),
                    file,
                    tree: dep,
                    rel,
                });
            }
        }
        // 3. A named host module. A Rust binding is one only for the package that declares it
        // (and only once its interface file exists); the host's own list does not make it
        // visible to the others.
        if path.len() == 1 {
            let owner = self.binding_owner.get(path[0]);
            let host = match owner {
                Some(&(owner_tree, exists)) => owner_tree == tree && exists,
                None => self.host_modules.iter().any(|m| m == path[0]),
            };
            if host {
                out.push(Candidate::Host(path[0].to_string()));
            }
        }
        // 4. The standard library.
        if let Some(name) = std_module(path, self.host_modules) {
            out.push(Candidate::Std(name));
        }
        if let Some(name) = self.std_source_name(path) {
            out.push(Candidate::StdSource(name));
        }
        out.retain(|c| !self.left_out_of_web(c));
        out
    }

    /// Whether the candidate is a standard module that a web build does not have (and so is
    /// not a candidate there).
    fn left_out_of_web(&self, candidate: &Candidate) -> bool {
        let (Candidate::Std(name) | Candidate::StdSource(name)) = candidate else {
            return false;
        };
        self.cfg.os == WEB_OS
            && name
                .strip_prefix(crate::host::STD_PREFIX)
                .is_some_and(|short| WEB_UNAVAILABLE_STD.contains(&short))
    }

    /// The full name of the standard module written in Colibri that `path` names (`vec` and
    /// `std.vec` are `std.vec`), if there is one.
    fn std_source_name(&self, path: &[&str]) -> Option<String> {
        let name = match path {
            ["std", name] => *name,
            [name] => *name,
            _ => return None,
        };
        self.std_sources.iter().find_map(|(n, _)| {
            (n.strip_prefix(crate::host::STD_PREFIX) == Some(name)).then(|| n.clone())
        })
    }

    /// The module of the embedded standard source `name`, parsed on the first import.
    fn load_std_source(&mut self, name: &str) -> ImportTarget {
        let short = name.strip_prefix(crate::host::STD_PREFIX).unwrap_or(name);
        let rel = PathBuf::from(format!("{short}.{SOURCE_EXT}"));
        let key = Path::new(STD_SOURCE_ROOT).join(&rel);
        if let Some(&id) = self.by_path.get(&key) {
            return ImportTarget::Module(id);
        }
        let Some(text) = self
            .std_sources
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, t)| *t)
        else {
            return ImportTarget::Failed;
        };
        let tree = match self.std_tree {
            Some(t) => t,
            None => {
                let t = self.trees.len();
                self.trees.push(Tree {
                    root: PathBuf::from(STD_SOURCE_ROOT),
                    name: "std".to_string(),
                    is_dep: true,
                    manifest_name: None,
                    ffi: false,
                    from_git: false,
                    allow_ffi: Vec::new(),
                    allow_ffi_spans: Vec::new(),
                    allow_rust: Vec::new(),
                    allow_rust_spans: Vec::new(),
                    declares_rust: None,
                    deps: Vec::new(),
                    known_features: HashSet::new(),
                    enabled_features: HashSet::new(),
                    declared: None,
                    requests: Vec::new(),
                });
                self.std_tree = Some(t);
                t
            }
        };
        let display = format!("{STD_SOURCE_ROOT}/{short}.{SOURCE_EXT}");
        let id = self.add_module_named(display, key, text.to_string(), tree, &rel, false, true);
        self.pending.push_back(id);
        ImportTarget::Module(id)
    }

    fn resolve_import(&mut self, tree: usize, imp: &ast::Import, item_span: Span) -> ImportTarget {
        let names: Vec<&str> = imp.path.iter().map(|i| i.name.as_str()).collect();
        let span = match (imp.path.first(), imp.path.last()) {
            (Some(a), Some(b)) => a.span.to(b.span),
            _ => item_span,
        };
        let dotted_path = names.join(".");
        let mut candidates = self.candidates(tree, &names);
        match candidates.len() {
            0 => {
                if names.len() == 1
                    && let Some(&(owner, _)) = self.binding_owner.get(names[0])
                {
                    // The key has its own diagnostics when the interface file is missing; a
                    // package that does not declare it may not import it.
                    if owner != tree {
                        let declared_by = self.trees[owner].name.clone();
                        self.diags.push(
                            Diagnostic::error(
                                format!(
                                    "`{}` is a Rust binding declared by the package `{declared_by}`, not by this package",
                                    names[0]
                                ),
                                span,
                            )
                            .with_hint(
                                "a package imports a binding only if its own `colibri.toml` declares it under `[rust-dependencies]`",
                            ),
                        );
                    }
                    return ImportTarget::Failed;
                }
                self.report_missing(tree, &names, span);
                ImportTarget::Failed
            }
            1 => match candidates.remove(0) {
                // The standard library is a host module (ARCHITECTURE §13).
                Candidate::Host(name) | Candidate::Std(name) => ImportTarget::Host(name),
                Candidate::StdSource(name) => self.load_std_source(&name),
                Candidate::Local { file, tree, rel }
                | Candidate::Dependency {
                    file, tree, rel, ..
                } => {
                    let key = self.fs.canonical(&file);
                    if let Some(&id) = self.by_path.get(&key) {
                        return ImportTarget::Module(id);
                    }
                    match self.fs.read(&file) {
                        Ok(text) => {
                            let id = self.add_module(&file, text, tree, &rel, false);
                            self.pending.push_back(id);
                            ImportTarget::Module(id)
                        }
                        Err(e) => {
                            let message =
                                format!("cannot read `{}`: {e}", self.fs.display_name(&file));
                            self.dropped.push(Dropped {
                                kind: DroppedKind::Unreadable,
                                span,
                                message: message.clone(),
                            });
                            self.diags.push(Diagnostic::error(message, span));
                            ImportTarget::Failed
                        }
                    }
                }
            },
            _ => {
                let list: Vec<String> = candidates.iter().map(|c| c.describe(self.fs)).collect();
                let hint = if candidates
                    .iter()
                    .any(|c| matches!(c, Candidate::Std(_) | Candidate::StdSource(_)))
                {
                    format!(
                        "rename the file or the dependency, or write `import std.{dotted_path}` for the standard library"
                    )
                } else {
                    "rename the file or the dependency so that only one matches".to_string()
                };
                let message = format!(
                    "`import {dotted_path}` is ambiguous: it could be {}",
                    list.join(", or ")
                );
                self.dropped.push(Dropped {
                    kind: DroppedKind::Ambiguous,
                    span,
                    message: message.clone(),
                });
                self.diags
                    .push(Diagnostic::error(message, span).with_hint(hint));
                ImportTarget::Failed
            }
        }
    }

    fn report_missing(&mut self, tree: usize, names: &[&str], span: Span) {
        let dotted_path = names.join(".");
        let t = &self.trees[tree];
        let mut diag = Diagnostic::error(format!("no module `{dotted_path}`"), span);
        if names[0] == "host" {
            diag = diag.with_hint(
                "the default `host` module is always in scope; its names need no import",
            );
            self.diags.push(diag);
            return;
        }
        let std_name = match names {
            ["std", name] => Some(*name),
            ["std"] => Some(""),
            [name] => Some(*name),
            _ => None,
        };
        if let Some(name) = std_name
            && self.cfg.os == WEB_OS
            && WEB_UNAVAILABLE_STD.contains(&name)
            && self.candidates(tree, names).is_empty()
        {
            let diag = Diagnostic::error(format!("`{name}` is not available in a web build"), span)
                .with_hint(
                    "a page cannot reach the machine: there are no files, environment, processes, network or standard input (`print` writes to the page)",
                );
            self.diags.push(diag);
            return;
        }
        if let Some(name) = std_name
            && let Some((_, hint)) = BUILT_IN_NAMESPACES.iter().find(|(n, _)| *n == name)
        {
            let message = match names {
                ["std", _] => format!("the standard library has no module `{name}`"),
                _ => format!("no module `{dotted_path}`"),
            };
            self.diags
                .push(Diagnostic::error(message, span).with_hint(*hint));
            return;
        }
        if let Some(name) = std_name
            && let Some((_, hint)) = MISSING_STD_HINTS.iter().find(|(n, _)| *n == name)
            && self.candidates(tree, names).is_empty()
        {
            let message = match names {
                ["std", _] => format!("the standard library has no module `{name}`"),
                _ => format!("no module `{dotted_path}`"),
            };
            self.diags
                .push(Diagnostic::error(message, span).with_hint(*hint));
            return;
        }
        let available = self.std_module_names();
        if names[0] == "std" {
            let near = match names {
                ["std", name] => crate::suggest::closest(name, available.iter().copied()),
                _ => None,
            };
            let hint = if available.is_empty() {
                "this program was checked without the standard library".to_string()
            } else if let Some(near) = near {
                format!("did you mean `std.{near}`?")
            } else {
                format!("the standard library modules are {}", available.join(", "))
            };
            let message = match names {
                ["std", name] => format!("the standard library has no module `{name}`"),
                _ => format!("no module `{dotted_path}`"),
            };
            self.diags
                .push(Diagnostic::error(message, span).with_hint(hint));
            return;
        }
        // `import a.b.X`: a module followed by a name.
        for cut in (1..names.len()).rev() {
            let prefix = &names[..cut];
            if !self.candidates(tree, prefix).is_empty() {
                let rest = names[cut..].join(", ");
                diag = diag.with_hint(format!(
                    "`{}` is a module; to bring in a name from it write `import {}.{{{rest}}}`",
                    prefix.join("."),
                    prefix.join(".")
                ));
                self.diags.push(diag);
                return;
            }
        }
        let near_std = match names {
            [name] => crate::suggest::closest(name, available.iter().copied()),
            _ => None,
        };
        let mut rel: PathBuf = names.iter().collect();
        let folder = t.root.join(&rel);
        rel.set_extension(SOURCE_EXT);
        let mut hint = format!("looked for `{}`", self.fs.display_name(&t.root.join(&rel)));
        if let Some((_, dep)) = t.deps.iter().find(|(n, _)| n == names[0]) {
            hint.push_str(&format!(
                " and in the dependency `{}` (`{}`)",
                names[0],
                self.fs.display_name(&self.trees[*dep].root)
            ));
        }
        if let Some(near) = near_std {
            hint = format!("did you mean the standard library module `{near}`? ({hint})");
        }
        if self.fs.is_dir(&folder) {
            let modules: Vec<String> = self
                .fs
                .list(&folder)
                .into_iter()
                .filter_map(|f| {
                    f.strip_suffix(&format!(".{SOURCE_EXT}"))
                        .map(str::to_string)
                })
                .map(|stem| format!("{dotted_path}.{stem}"))
                .collect();
            if !modules.is_empty() {
                hint = format!(
                    "`{dotted_path}` is a folder (a package), not a module; import one of its modules: {}",
                    modules.join(", ")
                );
            }
        }
        self.diags.push(diag.with_hint(hint));
    }

    /// The names of the standard library modules (`math`): the host's and the embedded ones.
    fn std_module_names(&self) -> Vec<&str> {
        self.host_modules
            .iter()
            .filter_map(|m| m.strip_prefix(crate::host::STD_PREFIX))
            .chain(
                self.std_sources
                    .iter()
                    .filter_map(|(m, _)| m.strip_prefix(crate::host::STD_PREFIX)),
            )
            .collect()
    }

    /// Orders the modules, finds cycles between packages and assembles the result.
    fn finish(mut self, entry: usize) -> Loaded {
        // Post-order of the import graph from the entry: imports first.
        let n = self.discs.len();
        let edges: Vec<Vec<usize>> = (0..n)
            .map(|i| {
                self.discs[i]
                    .as_ref()
                    .map(|d| {
                        d.imports
                            .iter()
                            .filter_map(|(_, t)| match t {
                                ImportTarget::Module(m) => Some(*m),
                                _ => None,
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .collect();
        // A module nothing imports (loaded by `all_modules`) is a script of its own.
        let mut imported = vec![false; n];
        for (from, targets) in edges.iter().enumerate() {
            for &to in targets {
                if to != from {
                    imported[to] = true;
                }
            }
        }
        let mut order: Vec<usize> = Vec::with_capacity(n);
        let mut seen = vec![false; n];
        seen[entry] = true;
        // Modules nobody imports (loaded on request, see `LoadOptions::all_modules`) come
        // first, in discovery order; the entry is always last.
        let roots: Vec<usize> = (0..n)
            .filter(|&i| i != entry && self.discs[i].is_some())
            .chain([entry])
            .collect();
        for root in roots {
            if root != entry && seen[root] {
                continue;
            }
            seen[root] = true;
            let mut stack: Vec<(usize, usize)> = vec![(root, 0)];
            while let Some(&(node, next)) = stack.last() {
                match edges[node].get(next) {
                    Some(&to) => {
                        if let Some(top) = stack.last_mut() {
                            top.1 += 1;
                        }
                        if !seen[to] {
                            seen[to] = true;
                            stack.push((to, 0));
                        }
                    }
                    None => {
                        order.push(node);
                        stack.pop();
                    }
                }
            }
        }
        self.report_package_cycles();
        let mut new_index = vec![usize::MAX; n];
        for (new, &old) in order.iter().enumerate() {
            new_index[old] = new;
        }
        let mut files = Vec::with_capacity(n);
        let mut metas = Vec::with_capacity(n);
        let std_modules: Vec<String> = self
            .std_module_names()
            .into_iter()
            .map(String::from)
            .collect();
        for &old in &order {
            let Some(disc) = self.discs[old].take() else {
                continue;
            };
            let imports = disc
                .imports
                .into_iter()
                .map(|(node, target)| {
                    let target = match target {
                        ImportTarget::Module(m) => ImportTarget::Module(new_index[m]),
                        other => other,
                    };
                    (node, target)
                })
                .collect();
            metas.push(ModuleMeta {
                name: disc.name,
                package: disc.package,
                entry: disc.entry,
                script: !disc.entry && !imported[old],
                dependency: self.trees[disc.tree].is_dep,
                ffi: self.trees[disc.tree].ffi,
                std: disc.std,
                imports,
                excluded: disc.excluded,
                std_modules: std_modules.clone(),
            });
            files.push(disc.file);
        }
        Loaded {
            files,
            metas,
            packages: self.packages,
            diagnostics: self.diags,
            dropped: self.dropped,
            rust_bindings: self.rust_bindings,
            library: false,
        }
    }

    /// Import cycles between modules of different packages are an error (DESIGN §13).
    fn report_package_cycles(&mut self) {
        // (from package, to package, the import's path span)
        let mut pkg_edges: Vec<(usize, usize, Span)> = Vec::new();
        for d in self.discs.iter().flatten() {
            for (node, target) in &d.imports {
                let ImportTarget::Module(to) = target else {
                    continue;
                };
                let Some(to_pkg) = self.discs[*to].as_ref().map(|t| t.package) else {
                    continue;
                };
                if to_pkg == d.package {
                    continue;
                }
                let span = d
                    .file
                    .items
                    .iter()
                    .find_map(|top| match top {
                        TopLevel::Item(item) if item.id == *node => match &item.kind {
                            ItemKind::Import(imp) => match (imp.path.first(), imp.path.last()) {
                                (Some(a), Some(b)) => Some(a.span.to(b.span)),
                                _ => Some(item.span),
                            },
                            _ => None,
                        },
                        _ => None,
                    })
                    .unwrap_or(d.file.span);
                pkg_edges.push((d.package, to_pkg, span));
            }
        }
        let count = self.packages.len();
        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); count];
        for (idx, (from, _, _)) in pkg_edges.iter().enumerate() {
            adj[*from].push(idx);
        }
        #[derive(Clone, Copy, PartialEq)]
        enum Color {
            White,
            Grey,
            Black,
        }
        let mut color = vec![Color::White; count];
        let mut reported: HashSet<Vec<usize>> = HashSet::new();
        for start in 0..count {
            if color[start] != Color::White {
                continue;
            }
            // (package, next edge to try); `path` holds the edges taken to get here.
            let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
            let mut path: Vec<usize> = Vec::new();
            color[start] = Color::Grey;
            while let Some(&(node, next)) = stack.last() {
                match adj[node].get(next) {
                    None => {
                        color[node] = Color::Black;
                        stack.pop();
                        path.pop();
                    }
                    Some(&edge) => {
                        if let Some(top) = stack.last_mut() {
                            top.1 += 1;
                        }
                        let to = pkg_edges[edge].1;
                        match color[to] {
                            Color::White => {
                                color[to] = Color::Grey;
                                stack.push((to, 0));
                                path.push(edge);
                            }
                            Color::Black => {}
                            Color::Grey => {
                                let from = stack.iter().position(|&(p, _)| p == to).unwrap_or(0);
                                let mut cycle: Vec<usize> = path[from..].to_vec();
                                cycle.push(edge);
                                let mut key: Vec<usize> =
                                    cycle.iter().map(|&e| pkg_edges[e].0).collect();
                                key.sort_unstable();
                                if reported.insert(key) {
                                    self.report_cycle(&cycle, &pkg_edges);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn report_cycle(&mut self, cycle: &[usize], pkg_edges: &[(usize, usize, Span)]) {
        let name = |p: usize| self.packages[p].name.clone();
        let mut chain: Vec<String> = cycle
            .iter()
            .map(|&e| format!("`{}`", name(pkg_edges[e].0)))
            .collect();
        chain.push(format!("`{}`", name(pkg_edges[cycle[0]].0)));
        let first = pkg_edges[cycle[0]];
        let mut diag = Diagnostic::error(
            format!("import cycle between packages: {}", chain.join(" -> ")),
            first.2,
        )
        .with_hint(
            "files of one package may import each other, but packages may not import in a circle; move what they share into a third package",
        );
        for &e in &cycle[1..] {
            let (from, to, span) = pkg_edges[e];
            diag = diag.with_label(
                span,
                format!("`{}` imports `{}` here", name(from), name(to)),
            );
        }
        self.diags.push(diag);
    }
}

/// `a/b` as `a.b`.
fn dotted(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(".")
}

/// The error for a path dependency of a package from git that is not inside its repository.
fn leaves_repository_diagnostic(
    fs: &dyn SourceFs,
    name: &str,
    dep_dir: &Path,
    span: Span,
) -> Diagnostic {
    Diagnostic::error(
        format!(
            "the path dependency `{name}` leaves the git repository it is in (`{}`)",
            display_dir(fs, dep_dir)
        ),
        span,
    )
    .with_hint("a package from git may only use folders of its own repository")
}

fn display_dir(fs: &dyn SourceFs, dir: &Path) -> String {
    if dir.as_os_str().is_empty() {
        ".".to_string()
    } else {
        fs.display_name(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::fs::MemoryFs;

    fn load_mem(files: &[(&str, &str)], host: &[&str]) -> (Loaded, SourceMap) {
        let mut fs = MemoryFs::new();
        for (p, t) in files {
            fs.insert(p, *t);
        }
        let mut sources = SourceMap::new();
        let host: Vec<String> = host.iter().map(|s| s.to_string()).collect();
        let loaded =
            load(&fs, &mut sources, Entry::File(Path::new(files[0].0)), &host).expect("loads");
        (loaded, sources)
    }

    #[test]
    fn a_recording_load_reads_exactly_the_files_of_the_program() {
        use crate::package::fs::RecordingFs;
        let mut mem = MemoryFs::new();
        mem.insert("app/main.colibri", "import jobs.worker\nimport util\n");
        mem.insert("app/jobs/worker.colibri", "pub fn run() {}\n");
        mem.insert("app/util.colibri", "pub fn f() {}\n");
        // In the folder, but nothing imports them.
        mem.insert("app/unused.colibri", "pub fn g() {}\n");
        mem.insert("app/jobs/other.colibri", "pub fn h() {}\n");
        mem.insert("app/notes.txt", "not source");
        let rec = RecordingFs::new(&mem);
        let mut sources = SourceMap::new();
        let loaded = load(
            &rec,
            &mut sources,
            Entry::File(Path::new("app/main.colibri")),
            &[],
        )
        .expect("loads");
        assert!(!loaded.has_errors());
        let mut read: Vec<String> = rec
            .into_files()
            .into_iter()
            .map(|f| f.path.to_string_lossy().replace('\\', "/"))
            .collect();
        read.sort();
        assert_eq!(
            read,
            [
                "app/jobs/worker.colibri",
                "app/main.colibri",
                "app/util.colibri"
            ]
        );
    }

    #[test]
    fn a_manifest_or_a_lock_is_not_an_entry_file() {
        for name in ["colibri.toml", "app/colibri.lock", "app/Colibri.TOML"] {
            let mut fs = MemoryFs::new();
            fs.insert(name, "x = \"https://u:SeCrEt@h\"\n");
            let mut sources = SourceMap::new();
            let err =
                load(&fs, &mut sources, Entry::File(Path::new(name)), &[]).expect_err("refused");
            assert!(err.message.contains("not a script"), "{name}: {err:?}");
            assert!(!err.message.contains("SeCrEt"));
        }
    }

    #[test]
    fn asking_for_rust_bindings_reads_manifests_and_no_source() {
        use crate::package::fs::RecordingFs;
        let mut fs = MemoryFs::new();
        fs.insert(
            "p/colibri.toml",
            "[package]\nname = \"app\"\n[dependencies]\nlib = { path = \"../lib\" }\n",
        );
        fs.insert("p/main.colibri", "import lib\nthis is not a program");
        fs.insert("lib/colibri.toml", "[package]\nname = \"lib\"\n");
        fs.insert("lib/lib.colibri", "pub fn f() {");
        let recording = RecordingFs::new(&fs);
        let found = declares_rust_bindings(&recording, Path::new("p"), BuildCfg::default());
        assert!(!found.unwrap());
        let read: Vec<String> = recording
            .into_files()
            .iter()
            .map(|r| r.path.to_string_lossy().replace('\\', "/"))
            .collect();
        assert!(
            read.iter().all(|p| p.ends_with("colibri.toml")),
            "a source was read: {read:?}"
        );
        assert_eq!(read.len(), 2, "{read:?}");
        // And a dependency's bindings are found the same way.
        fs.insert(
            "lib/colibri.toml",
            "[package]\nname = \"lib\"\n[rust-dependencies]\nnat = { path = \"nat\" }\n",
        );
        assert!(declares_rust_bindings(&fs, Path::new("p"), BuildCfg::default()).unwrap());
    }

    fn all_module_names(files: &[(&str, &str)]) -> Vec<String> {
        let mut fs = MemoryFs::new();
        for (p, t) in files {
            fs.insert(p, *t);
        }
        let mut sources = SourceMap::new();
        let loaded = load_with(
            &fs,
            &mut sources,
            Entry::Package(Path::new("p")),
            &[],
            LoadOptions {
                all_modules: true,
                ..LoadOptions::default()
            },
        )
        .expect("loads");
        let mut names: Vec<String> = loaded.metas.iter().map(|m| m.name.clone()).collect();
        names.sort();
        names
    }

    /// Files in memory that fail the test when asked about a path with `FORBIDDEN` in it: what
    /// the loader must not look at.
    struct Watching(MemoryFs);

    const FORBIDDEN: &str = "FORBIDDEN";

    impl Watching {
        fn guard(&self, path: &Path) {
            assert!(
                !path.to_string_lossy().contains(FORBIDDEN),
                "the loader looked at {path:?}"
            );
        }
    }

    impl SourceFs for Watching {
        fn read(&self, path: &Path) -> Result<String, String> {
            self.guard(path);
            self.0.read(path)
        }
        fn read_prefix(&self, path: &Path, n: usize) -> Option<Vec<u8>> {
            self.guard(path);
            self.0.read_prefix(path, n)
        }
        fn is_file(&self, path: &Path) -> bool {
            self.guard(path);
            self.0.is_file(path)
        }
        fn is_dir(&self, path: &Path) -> bool {
            self.guard(path);
            self.0.is_dir(path)
        }
        fn list(&self, dir: &Path) -> Vec<String> {
            self.guard(dir);
            self.0.list(dir)
        }
        fn is_symlink(&self, path: &Path) -> bool {
            self.guard(path);
            self.0.is_symlink(path)
        }
        fn inside(&self, path: &Path, root: &Path) -> bool {
            self.guard(path);
            self.0.inside(path, root)
        }
        fn canonical(&self, path: &Path) -> PathBuf {
            self.guard(path);
            self.0.canonical(path)
        }
        fn display_name(&self, path: &Path) -> String {
            self.0.display_name(path)
        }
    }

    #[test]
    fn a_path_of_a_git_package_that_leaves_its_repository_is_refused_before_any_folder_is_looked_at()
     {
        for rel in [
            "/FORBIDDEN/x",
            "\\FORBIDDEN\\x",
            "//FORBIDDEN/share/x",
            "\\\\FORBIDDEN\\share\\x",
            "\\\\?\\C:\\FORBIDDEN",
            "\\\\?\\UNC\\FORBIDDEN\\share",
            "C:/FORBIDDEN",
            "C:\\FORBIDDEN",
            "c:FORBIDDEN",
            "../../FORBIDDEN",
            "..\\..\\FORBIDDEN",
            "x/../../../FORBIDDEN",
            "x\\..\\..\\..\\FORBIDDEN",
            "./../../FORBIDDEN/./y",
        ] {
            let mut mem = MemoryFs::new();
            mem.insert(
                "/cache/repo/pkg/colibri.toml",
                format!("[package]\nname = \"pkg\"\n\n[dependencies]\nd = {{ path = '{rel}' }}\n"),
            );
            let fs = Watching(mem);
            let mut sources = SourceMap::new();
            let mut loader = Loader::new(&fs, &mut sources, &[], BuildCfg::default());
            let root = PathBuf::from("/cache/repo");
            loader
                .load_tree(Path::new("/cache/repo/pkg"), true, true, Some(root), None)
                .unwrap();
            let said: Vec<String> = loader.diags.iter().map(|d| d.message.clone()).collect();
            assert_eq!(said.len(), 1, "{rel}: {said:?}");
            assert!(
                said[0].contains("leaves the git repository"),
                "{rel}: {said:?}"
            );
        }
    }

    #[test]
    fn a_rust_path_of_a_git_package_stays_inside_its_repository() {
        for (rel, leaves) in [
            ("../../outside-crate", true),
            ("../../../outside-crate", true),
            ("/outside-crate", true),
            ("..\\..\\outside-crate", true),
            ("../native", false),
            ("native", false),
        ] {
            let mut mem = MemoryFs::new();
            mem.insert(
                "/cache/repo/pkg/colibri.toml",
                format!(
                    "[package]\nname = \"pkg\"\n\n[rust-dependencies]\nnat = {{ path = '{rel}' }}\n"
                ),
            );
            mem.insert("/cache/repo/pkg/nat.cbi", "");
            let mut sources = SourceMap::new();
            let mut loader = Loader::new(&mem, &mut sources, &[], BuildCfg::default());
            loader
                .load_tree(
                    Path::new("/cache/repo/pkg"),
                    true,
                    true,
                    Some(PathBuf::from("/cache/repo")),
                    None,
                )
                .unwrap();
            let said: Vec<String> = loader.diags.iter().map(|d| d.message.clone()).collect();
            assert_eq!(
                said.iter().any(|m| m.contains("leaves the git repository")),
                leaves,
                "{rel}: {said:?}"
            );
            assert_eq!(loader.rust_bindings.len(), usize::from(!leaves), "{rel}");
        }
    }

    #[test]
    fn a_cachedir_tag_without_the_signature_does_not_make_a_cache() {
        let names = all_module_names(&[
            ("p/colibri.toml", "[package]\nname = \"p\"\n"),
            ("p/main.colibri", ""),
            ("p/empty/CACHEDIR.TAG", ""),
            ("p/empty/e.colibri", ""),
            (
                "p/words/CACHEDIR.TAG",
                "this is not a signature, only a file",
            ),
            ("p/words/w.colibri", ""),
            (
                "p/short/CACHEDIR.TAG",
                "Signature: 8a477f597d28d172789f06886806bc5",
            ),
            ("p/short/s.colibri", ""),
            (
                "p/other/CACHEDIR.TAG",
                "Signature: 00000000000000000000000000000000",
            ),
            ("p/other/o.colibri", ""),
            // The signature at the start, whatever follows it.
            (
                "p/real/CACHEDIR.TAG",
                "Signature: 8a477f597d28d172789f06886806bc55\n# a comment\n",
            ),
            ("p/real/r.colibri", ""),
        ]);
        for walked in ["empty.e", "words.w", "short.s", "other.o"] {
            assert!(names.contains(&walked.to_string()), "{walked}: {names:?}");
        }
        assert!(!names.contains(&"real.r".to_string()), "{names:?}");
    }

    #[test]
    fn the_all_modules_walk_skips_cache_folders_but_not_target_or_node_modules() {
        let names = all_module_names(&[
            ("p/colibri.toml", "[package]\nname = \"p\"\n"),
            ("p/main.colibri", "import cached.c\n"),
            ("p/target/a.colibri", ""),
            ("p/node_modules/n.colibri", ""),
            (
                "p/build/CACHEDIR.TAG",
                "Signature: 8a477f597d28d172789f06886806bc55",
            ),
            ("p/build/b.colibri", ""),
            (
                "p/cached/CACHEDIR.TAG",
                "Signature: 8a477f597d28d172789f06886806bc55",
            ),
            ("p/cached/c.colibri", ""),
            ("p/.hidden/h.colibri", ""),
        ]);
        // `build` is walked past; `cached` is only there because `main` imports it by name.
        assert!(names.contains(&"target.a".to_string()), "{names:?}");
        assert!(names.contains(&"node_modules.n".to_string()), "{names:?}");
        assert!(!names.contains(&"build.b".to_string()), "{names:?}");
        assert!(names.contains(&"cached.c".to_string()), "{names:?}");
        assert!(!names.iter().any(|n| n.contains("hidden")), "{names:?}");
    }

    fn messages(l: &Loaded) -> Vec<String> {
        l.diagnostics.iter().map(|d| d.message.clone()).collect()
    }

    #[test]
    fn modules_come_in_initialisation_order_with_the_entry_last() {
        let (l, _) = load_mem(
            &[
                ("m.colibri", "import a\nimport b\n"),
                ("a.colibri", "import b\n"),
                ("b.colibri", ""),
            ],
            &[],
        );
        assert!(!l.has_errors(), "{:?}", messages(&l));
        let names: Vec<_> = l.metas.iter().map(|m| m.name.clone()).collect();
        assert_eq!(names, ["b", "a", "m"].map(String::from));
        assert!(l.metas.last().unwrap().entry);
    }

    #[test]
    fn a_missing_module_is_reported_at_the_import() {
        let (l, _) = load_mem(&[("m.colibri", "import nothing\n")], &[]);
        assert!(
            messages(&l)
                .iter()
                .any(|m| m.contains("no module `nothing`"))
        );
    }

    #[test]
    fn a_local_file_and_a_host_module_are_ambiguous() {
        let (l, _) = load_mem(
            &[("m.colibri", "import physics\n"), ("physics.colibri", "")],
            &["physics"],
        );
        let msgs = messages(&l);
        assert!(
            msgs.iter()
                .any(|m| m.contains("physics") && m.contains("ambiguous")),
            "{msgs:?}"
        );
    }

    #[test]
    fn a_host_module_resolves_without_a_file() {
        let (l, _) = load_mem(&[("m.colibri", "import physics\n")], &["physics"]);
        assert!(!l.has_errors(), "{:?}", messages(&l));
        assert!(
            l.metas[0]
                .imports
                .values()
                .any(|t| matches!(t, ImportTarget::Host(n) if n == "physics"))
        );
    }

    #[test]
    fn cycles_between_packages_are_listed() {
        let (l, _) = load_mem(
            &[
                ("m.colibri", "import a.x\n"),
                ("a/x.colibri", "import b.y\n"),
                ("b/y.colibri", "import a.x\n"),
            ],
            &[],
        );
        let msgs = messages(&l);
        assert!(
            msgs.iter()
                .any(|m| m.contains("cycle") && m.contains("`a`") && m.contains("`b`")),
            "{msgs:?}"
        );
    }

    #[test]
    fn cycles_inside_a_package_are_fine() {
        let (l, _) = load_mem(
            &[
                ("m.colibri", "import a\n"),
                ("a.colibri", "import b\n"),
                ("b.colibri", "import a\n"),
            ],
            &[],
        );
        assert!(!l.has_errors(), "{:?}", messages(&l));
    }

    #[test]
    fn import_collections_says_the_collections_are_built_in() {
        let (l, _) = load_mem(&[("m.colibri", "import collections\n")], &[]);
        let d = &l.diagnostics[0];
        assert_eq!(d.message, "no module `collections`");
        assert!(
            d.hint
                .as_deref()
                .unwrap()
                .contains("`List`, `Map` and `Set` are built in")
        );
        let (l, _) = load_mem(&[("m.colibri", "import mem\n")], &[]);
        assert_eq!(l.diagnostics[0].message, "no module `mem`");
    }

    #[test]
    fn remote_git_package_cannot_use_local_repo_in_rust_dependencies() {
        for local_url in ["file:///tmp/private-crate", "/tmp/private-crate"] {
            let mut mem = MemoryFs::new();
            mem.insert(
                "/cache/repo/pkg/colibri.toml",
                format!(
                    "[package]\nname = \"pkg\"\n\n[rust-dependencies]\nnat = {{ git = '{local_url}', crate = 'c' }}\n"
                ),
            );
            mem.insert("/cache/repo/pkg/nat.cbi", "");
            let mut sources = SourceMap::new();
            let mut loader = Loader::new(&mem, &mut sources, &[], BuildCfg::default());
            loader
                .load_tree(
                    Path::new("/cache/repo/pkg"),
                    true,
                    true,
                    Some(PathBuf::from("/cache/repo")),
                    Some("https://example.com/pkg.git".to_string()),
                )
                .unwrap();
            let said: Vec<String> = loader.diags.iter().map(|d| d.message.clone()).collect();
            assert!(
                said.iter()
                    .any(|m| m.contains("at the local repository") && m.contains("pkg")),
                "{local_url}: {said:?}"
            );
            assert!(loader.rust_bindings.is_empty(), "{local_url}");
        }

        // A local git package (`remote_url: None`) may still reference a local repo.
        let mut mem = MemoryFs::new();
        mem.insert(
            "/cache/repo/pkg/colibri.toml",
            "[package]\nname = \"pkg\"\n\n[rust-dependencies]\nnat = { git = 'file:///tmp/local-crate', crate = 'c' }\n",
        );
        mem.insert("/cache/repo/pkg/nat.cbi", "");
        let mut sources = SourceMap::new();
        let mut loader = Loader::new(&mem, &mut sources, &[], BuildCfg::default());
        loader
            .load_tree(
                Path::new("/cache/repo/pkg"),
                true,
                true,
                Some(PathBuf::from("/cache/repo")),
                None,
            )
            .unwrap();
        assert!(loader.diags.is_empty(), "{:?}", loader.diags);
        assert_eq!(loader.rust_bindings.len(), 1);
    }

    #[test]
    fn disallowed_git_dependency_has_ffi_revoked() {
        let mut mem = MemoryFs::new();
        mem.insert(
            "/app/colibri.toml",
            "[package]\nname = \"app\"\n[dependencies]\ndep = { path = \"../dep\" }\n",
        );
        mem.insert("/app/main.colibri", "import dep\n");
        mem.insert(
            "/dep/colibri.toml",
            "[package]\nname = \"dep\"\nffi = true\n",
        );
        mem.insert("/dep/lib.colibri", "");
        let mut sources = SourceMap::new();
        let mut loader = Loader::new(&mem, &mut sources, &[], BuildCfg::default());
        let root_tree = loader
            .load_tree(Path::new("/app"), true, false, None, None)
            .unwrap();
        // Simulate the dependency having been loaded from git without root allow-ffi.
        let dep_tree = loader.trees[root_tree].deps[0].1;
        loader.trees[dep_tree].from_git = true;
        loader.check_ffi_allowed(
            root_tree,
            dep_tree,
            Span::new(FileId(0), 0, 0),
        );
        assert!(!loader.trees[dep_tree].ffi);
        assert!(
            loader
                .diags
                .iter()
                .any(|d| d.message.contains("has not allowed it"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_ancestor_cycle_and_dangling_rust_path_are_handled_safely() {
        use crate::package::fs::DiskFs;
        let base = std::env::temp_dir().join(format!("colibri-loader-sec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let pkg = base.join("pkg");
        let sub = pkg.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(
            pkg.join("colibri.toml"),
            "[package]\nname = \"pkg\"\n[dependencies]\ncycle = { path = \"sub/back\" }\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&pkg, sub.join("back")).unwrap();

        let mut sources = SourceMap::new();
        let mut loader = Loader::new(&DiskFs, &mut sources, &[], BuildCfg::default());
        let t = loader.load_tree(&pkg, true, false, None, None).unwrap();
        assert_eq!(loader.trees[t].deps[0].1, t);

        // Dangling symlink in RustSource::Path of a git package is rejected.
        let git_pkg = base.join("git_pkg");
        std::fs::create_dir_all(&git_pkg).unwrap();
        std::fs::write(
            git_pkg.join("colibri.toml"),
            "[package]\nname = \"git_pkg\"\n[rust-dependencies]\nnat = { path = \"dangling\" }\n",
        )
        .unwrap();
        std::fs::write(git_pkg.join("nat.cbi"), "").unwrap();
        std::os::unix::fs::symlink(base.join("outside_missing"), git_pkg.join("dangling")).unwrap();

        let mut sources = SourceMap::new();
        let mut loader = Loader::new(&DiskFs, &mut sources, &[], BuildCfg::default());
        loader
            .load_tree(&git_pkg, true, true, Some(git_pkg.clone()), None)
            .unwrap();
        assert!(
            loader
                .diags
                .iter()
                .any(|d| d.message.contains("leaves the git repository")),
            "{:?}",
            loader.diags
        );
        assert!(loader.rust_bindings.is_empty());

        std::fs::remove_dir_all(&base).unwrap();
    }
}
