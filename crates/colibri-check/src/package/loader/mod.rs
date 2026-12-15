//! Loading a program: the trees (a root folder and its dependencies), the modules reachable by
//! `import` from the entry, the packages they form and the order they initialise in.

mod deps;
mod diag;
mod modules;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use colibri_syntax::ast::{self, NodeId};
use colibri_syntax::{Diagnostic, FileId, SourceMap, Span};

use super::cfg::{self, BuildCfg};
use super::fs::SourceFs;
use super::lock::Lock;
use super::manifest::{self, Features, feature_name_problem};
use super::toml;
use super::{
    Dropped, ImportTarget, LIB_FILE, Loaded, MAIN_FILE, ModuleMeta, PackageNode, RustBinding,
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
    /// `[build] runner` of the manifest, as written.
    runner: Option<String>,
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

/// A package of the program that sets `[build] runner` in its `colibri.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeclaredRunner {
    /// The package's name.
    pub package: String,
    /// The package folder: the path is relative to it.
    pub dir: PathBuf,
    /// The path as written in the manifest (a relative path with `/`, see [`manifest::Build`]).
    pub path: String,
    /// The root package of the build (the others are its dependencies, direct or not).
    pub root: bool,
    /// The package comes from a git checkout.
    pub from_git: bool,
}

/// The packages of the program in `dir` (the root first, then its dependencies in the order they
/// were found) that set `[build] runner`. Like [`declares_rust_bindings`], only the manifests
/// are read, and a problem in one is left to the load that follows.
pub fn declared_runners(
    fs: &dyn SourceFs,
    dir: &Path,
    cfg: BuildCfg,
) -> Result<Vec<DeclaredRunner>, LoadError> {
    let mut sources = SourceMap::new();
    let mut loader = Loader::new(fs, &mut sources, &[], cfg);
    loader
        .load_tree(dir, true, false, None, None)
        .map_err(|message| LoadError {
            path: fs.display_name(&dir.join(MANIFEST_FILE)),
            message,
        })?;
    Ok(loader
        .trees
        .iter()
        .enumerate()
        .filter_map(|(i, t)| {
            Some(DeclaredRunner {
                package: t.name.clone(),
                dir: t.root.clone(),
                path: t.runner.clone()?,
                root: i == 0,
                from_git: t.from_git,
            })
        })
        .collect())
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
}

#[cfg(test)]
mod tests;
