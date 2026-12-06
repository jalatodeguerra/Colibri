//! Checking the package a document belongs to, with unsaved buffers laid over the files on
//! disk, and keeping what hover and definition need.

use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use colibri_check::HostEnv;
use colibri_check::insight::Insight;
use colibri_check::package::{
    DiskFs, Entry, LIB_FILE, LoadError, LoadOptions, Loaded, MAIN_FILE, SourceFs,
    is_hidden_or_cache, load_with, normalize, skipped_folder, try_canonical_path,
};
use colibri_syntax::ast::{ItemKind, PatKind, TopLevel};
use colibri_syntax::{Diagnostic, FileId, SourceMap, Span};

/// The manifest's file name.
const MANIFEST: &str = "colibri.toml";

/// The path with links resolved, so two names of one file are equal. A path that is not on
/// disk (an unsaved buffer) is resolved through its nearest folder that is.
pub fn canon(path: &Path) -> PathBuf {
    let dot = |p: &Path| {
        if p.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            p.to_path_buf()
        }
    };
    if let Ok(p) = try_canonical_path(&dot(path)) {
        return p;
    }
    let norm = normalize(path);
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = norm.as_path();
    while let Some(parent) = cur.parent() {
        let Some(name) = cur.file_name() else { break };
        rest.push(name.to_os_string());
        if let Ok(base) = try_canonical_path(&dot(parent)) {
            return rest.iter().rev().fold(base, |acc, n| acc.join(n));
        }
        cur = parent;
    }
    norm
}

/// Unsaved buffers, by canonical path, over the disk. Every path asked about is resolved once
/// (a link, or a name that differs in case on a case-insensitive file system, still reaches
/// its buffer); the folders the buffers are in are indexed, so a listing or a folder test does
/// not scan the buffers.
pub struct Overlay<'a> {
    buffers: &'a HashMap<PathBuf, Arc<str>>,
    /// For each folder above a buffer: the names of its entries that hold or are a buffer.
    entries: HashMap<PathBuf, Vec<String>>,
    /// The canonical form of the paths asked about so far.
    resolved: RefCell<HashMap<PathBuf, PathBuf>>,
    /// Whether what is not a buffer is read from the disk. Off, the buffers are all there is.
    disk: bool,
}

impl<'a> Overlay<'a> {
    /// `buffers` is keyed by canonical path.
    pub fn new(buffers: &'a HashMap<PathBuf, Arc<str>>) -> Overlay<'a> {
        let mut entries: HashMap<PathBuf, Vec<String>> = HashMap::new();
        for path in buffers.keys() {
            let mut cur = path.as_path();
            while let (Some(parent), Some(name)) = (cur.parent(), cur.file_name()) {
                entries
                    .entry(parent.to_path_buf())
                    .or_default()
                    .push(name.to_string_lossy().into_owned());
                cur = parent;
            }
        }
        for names in entries.values_mut() {
            names.sort();
            names.dedup();
        }
        Overlay {
            buffers,
            entries,
            resolved: RefCell::new(HashMap::new()),
            disk: true,
        }
    }

    /// Only the buffers: no file on the disk is read, or looked for.
    pub fn sealed(buffers: &'a HashMap<PathBuf, Arc<str>>) -> Overlay<'a> {
        Overlay {
            disk: false,
            ..Overlay::new(buffers)
        }
    }

    /// The canonical path of `path`, worked out once.
    fn resolve(&self, path: &Path) -> PathBuf {
        if let Some(found) = self.resolved.borrow().get(path) {
            return found.clone();
        }
        let found = canon(path);
        self.resolved
            .borrow_mut()
            .insert(path.to_path_buf(), found.clone());
        found
    }

    /// The text of the buffer that is `path`, if there is one.
    fn buffer(&self, path: &Path) -> Option<&Arc<str>> {
        if self.buffers.is_empty() {
            return None;
        }
        self.buffers.get(&self.resolve(path))
    }
}

impl SourceFs for Overlay<'_> {
    fn read(&self, path: &Path) -> Result<String, String> {
        COUNTERS.with(|c| c.files_read.set(c.files_read.get() + 1));
        match self.buffer(path) {
            Some(text) => Ok(text.to_string()),
            None if self.disk => DiskFs.read(path),
            None => Err(format!("cannot read {}", path.display())),
        }
    }

    fn read_prefix(&self, path: &Path, n: usize) -> Option<Vec<u8>> {
        match self.buffer(path) {
            Some(text) => Some(text.as_bytes()[..n.min(text.len())].to_vec()),
            None if self.disk => DiskFs.read_prefix(path, n),
            None => None,
        }
    }

    fn is_file(&self, path: &Path) -> bool {
        self.buffer(path).is_some() || (self.disk && DiskFs.is_file(path))
    }

    fn is_dir(&self, path: &Path) -> bool {
        (self.disk && DiskFs.is_dir(path))
            || (!self.entries.is_empty() && self.entries.contains_key(&self.resolve(path)))
    }

    fn is_symlink(&self, path: &Path) -> bool {
        self.disk && self.buffer(path).is_none() && DiskFs.is_symlink(path)
    }

    fn canonical(&self, path: &Path) -> PathBuf {
        self.resolve(path)
    }

    fn inside(&self, path: &Path, root: &Path) -> bool {
        if self.disk {
            DiskFs.inside(path, root)
        } else {
            self.resolve(path).starts_with(self.resolve(root))
        }
    }

    fn list(&self, dir: &Path) -> Vec<String> {
        let mut names = if self.disk {
            DiskFs.list(dir)
        } else {
            Vec::new()
        };
        if !self.entries.is_empty()
            && let Some(more) = self.entries.get(&self.resolve(dir))
        {
            names.extend(more.iter().cloned());
            names.sort();
            names.dedup();
        }
        names
    }
}

/// How a program is read: the CLI reads a source file in one of these ways, and what an
/// `import` means differs between them.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Spec {
    /// `colibri check <folder>`: the package in the folder, every module under it, imports
    /// rooted at the package folder.
    Package(PathBuf),
    /// `colibri run <file>` / `colibri check <file>`: the file alone as a script, imports
    /// rooted at the file's own folder.
    File(PathBuf),
}

impl Spec {
    /// The folder `import`s are rooted at.
    pub fn root(&self) -> PathBuf {
        match self {
            Spec::Package(d) => d.clone(),
            Spec::File(f) => f.parent().map(Path::to_path_buf).unwrap_or_default(),
        }
    }
}

/// The result of checking a program: everything the server answers from.
pub struct Analysis {
    pub sources: SourceMap,
    pub diagnostics: Vec<Diagnostic>,
    pub insight: Insight,
    /// The syntax trees of every module that was loaded, with how they import each other. It
    /// is there even when the program has syntax errors (the parser recovers) or does not
    /// check.
    pub program: Loaded,
    /// What the host provides (the standard library's modules and the client's interfaces).
    pub host: Arc<HostEnv>,
    /// How the program was read.
    pub spec: Spec,
    /// The canonical path of each file, by `FileId`.
    canon: Vec<PathBuf>,
    /// The file of each canonical path.
    by_path: HashMap<PathBuf, FileId>,
    /// The files of the standard modules written in Colibri (`<std>/vec.colibri`): they are
    /// not on disk, so no URI names them, nothing is published for them and nothing in them
    /// is edited.
    std_files: HashSet<FileId>,
    resolved: OnceCell<crate::resolve::Resolution>,
    line_starts: Vec<OnceCell<Vec<usize>>>,
    docs: OnceCell<HashMap<Span, String>>,
}

/// How much work the server on this thread has done: what the tests that bound the cost of a
/// request count, instead of the time it took. (Each server runs on a thread of its own, and
/// the counts are of that thread.)
#[derive(Default)]
struct Counters {
    /// Files read through the overlay (a buffer or the disk).
    files_read: std::cell::Cell<u64>,
    /// Programs checked.
    analyses: std::cell::Cell<u64>,
}

thread_local! {
    static COUNTERS: Counters = Counters::default();
}

/// `(files read, programs checked)` so far by the server of this thread.
pub fn counters() -> (u64, u64) {
    COUNTERS.with(|c| (c.files_read.get(), c.analyses.get()))
}

impl Analysis {
    fn new(
        sources: SourceMap,
        diagnostics: Vec<Diagnostic>,
        insight: Insight,
        program: Loaded,
        host: Arc<HostEnv>,
        spec: Spec,
    ) -> Analysis {
        COUNTERS.with(|c| c.analyses.set(c.analyses.get() + 1));
        let canon: Vec<PathBuf> = (0..)
            .map(FileId)
            .take_while(|f| sources.contains(*f))
            .map(|f| canon(Path::new(sources.name(f))))
            .collect();
        let mut by_path = HashMap::new();
        for (i, p) in canon.iter().enumerate() {
            by_path.entry(p.clone()).or_insert(FileId(i as u32));
        }
        let std_files = program
            .files
            .iter()
            .zip(&program.metas)
            .filter(|(_, meta)| meta.std)
            .map(|(file, _)| file.span.file)
            .collect();
        let line_starts = (0..canon.len()).map(|_| OnceCell::new()).collect();
        Analysis {
            sources,
            diagnostics,
            insight,
            program,
            host,
            spec,
            canon,
            by_path,
            std_files,
            resolved: OnceCell::new(),
            line_starts,
            docs: OnceCell::new(),
        }
    }

    /// The resolved name index for this program, built once per analysis.
    pub fn resolved(&self) -> &crate::resolve::Resolution {
        self.resolved
            .get_or_init(|| crate::resolve::resolve(self, None))
    }

    /// Cached line index for `file`.
    pub fn line_index(&self, file: FileId) -> crate::convert::LineIndex<'_> {
        let text = self.sources.text(file);
        if let Some(cell) = self.line_starts.get(file.0 as usize) {
            let starts = cell.get_or_init(|| crate::convert::line_starts(text));
            crate::convert::LineIndex::with_starts(text, starts)
        } else {
            crate::convert::LineIndex::new(text)
        }
    }

    /// The `///` doc comment attached to the declaration whose identifier is at `def`, if any.
    pub fn doc_comment(&self, def: Span) -> Option<&str> {
        self.docs
            .get_or_init(|| collect_docs(&self.program))
            .get(&def)
            .map(String::as_str)
    }

    /// Every file of the program that is on disk (or a buffer), with its canonical path.
    pub fn files(&self) -> Vec<(FileId, PathBuf)> {
        self.canon
            .iter()
            .enumerate()
            .map(|(i, p)| (FileId(i as u32), p.clone()))
            .filter(|(f, _)| !self.std_files.contains(f))
            .collect()
    }

    /// Whether `file` is a standard module written in Colibri: a virtual file with no URI.
    pub fn is_std_file(&self, file: FileId) -> bool {
        self.std_files.contains(&file)
    }

    /// The canonical path of `file`.
    pub fn path_of(&self, file: FileId) -> PathBuf {
        self.canon
            .get(file.0 as usize)
            .cloned()
            .unwrap_or_else(|| normalize(Path::new(self.sources.name(file))))
    }

    /// The index of `file` among the loaded modules.
    pub fn module_of(&self, file: FileId) -> Option<usize> {
        self.program.files.iter().position(|f| f.span.file == file)
    }

    /// The file with this canonical path.
    pub fn file_of(&self, path: &Path) -> Option<FileId> {
        self.by_path.get(path).copied()
    }

    /// Whether `path` is a module of the analysed package itself: loaded, and not a module of
    /// one of its dependencies (which is a member of another package, with its own features and
    /// its own lints, and is analysed as that one).
    pub fn owns(&self, path: &Path) -> bool {
        let Some(file) = self.file_of(path) else {
            return false;
        };
        self.program
            .files
            .iter()
            .position(|f| f.span.file == file)
            .and_then(|m| self.program.metas.get(m))
            .is_some_and(|meta| !meta.dependency)
    }

    /// The canonical paths of the source modules this program loaded.
    pub fn module_paths(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.program
            .files
            .iter()
            .filter(|f| !self.std_files.contains(&f.span.file))
            .map(|f| self.path_of(f.span.file))
    }
}

/// What the host interfaces gave: the environment, and what could not be read.
pub struct Hosts {
    pub env: HostEnv,
    pub problems: Vec<(PathBuf, String)>,
}

fn empty_program() -> Loaded {
    Loaded {
        files: Vec::new(),
        metas: Vec::new(),
        packages: Vec::new(),
        diagnostics: Vec::new(),
        dropped: Vec::new(),
        rust_bindings: Vec::new(),
        library: false,
    }
}

/// Collects `///` doc comments from all AST declarations, keyed by identifier `Span`.
fn collect_docs(program: &Loaded) -> HashMap<Span, String> {
    let mut out = HashMap::new();
    for file in &program.files {
        for top in &file.items {
            let TopLevel::Item(item) = top else { continue };
            match &item.kind {
                ItemKind::Fn(f) => {
                    if let Some(doc) = &item.doc {
                        out.insert(f.name.span, doc.clone());
                    }
                }
                ItemKind::Struct(s) => {
                    if let Some(doc) = &item.doc {
                        out.insert(s.name.span, doc.clone());
                    }
                    for field in &s.fields {
                        if let Some(doc) = &field.doc {
                            out.insert(field.name.span, doc.clone());
                        }
                    }
                }
                ItemKind::Enum(e) => {
                    if let Some(doc) = &item.doc {
                        out.insert(e.name.span, doc.clone());
                    }
                    for variant in &e.variants {
                        if let Some(doc) = &variant.doc {
                            out.insert(variant.name.span, doc.clone());
                        }
                    }
                }
                ItemKind::Interface(i) => {
                    if let Some(doc) = &item.doc {
                        out.insert(i.name.span, doc.clone());
                    }
                    for m in &i.items {
                        if let ItemKind::Fn(f) = &m.kind
                            && let Some(doc) = &m.doc
                        {
                            out.insert(f.name.span, doc.clone());
                        }
                    }
                }
                ItemKind::Impl(imp) => {
                    for m in &imp.items {
                        if let ItemKind::Fn(f) = &m.kind
                            && let Some(doc) = &m.doc
                        {
                            out.insert(f.name.span, doc.clone());
                        }
                    }
                }
                ItemKind::TypeAlias(t) => {
                    if let Some(doc) = &item.doc {
                        out.insert(t.name.span, doc.clone());
                    }
                }
                ItemKind::Binding(b) => {
                    if let Some(doc) = &item.doc {
                        match &b.pat.kind {
                            PatKind::Ident(id) => {
                                out.insert(id.span, doc.clone());
                            }
                            _ => {
                                let mut names = Vec::new();
                                crate::symbols::pattern_names(&b.pat, &mut names);
                                for (_, span) in names {
                                    out.insert(span, doc.clone());
                                }
                            }
                        }
                    }
                }
                ItemKind::Extern(block) => {
                    for m in &block.items {
                        if let ItemKind::Fn(f) = &m.kind
                            && let Some(doc) = &m.doc
                        {
                            out.insert(f.name.span, doc.clone());
                        }
                    }
                }
                ItemKind::Import(_) | ItemKind::Test(_) | ItemKind::Error => {}
            }
        }
    }
    out
}

/// The canonical text of the standard library's interfaces, built once.
fn std_interface_texts() -> &'static [String] {
    static TEXTS: OnceLock<Vec<String>> = OnceLock::new();
    TEXTS.get_or_init(|| {
        colibri_std::interfaces()
            .iter()
            .map(|i| i.canonical_text())
            .collect()
    })
}

type StdHostCache = (Arc<HostEnv>, Vec<(PathBuf, String)>, Vec<String>);

/// The parsed standard library host environment, built once for the whole process.
fn std_host_env() -> &'static StdHostCache {
    static STD: OnceLock<StdHostCache> = OnceLock::new();
    STD.get_or_init(|| {
        let mut env = HostEnv::new();
        let mut problems = Vec::new();
        for text in std_interface_texts() {
            match HostEnv::from_text(text) {
                Ok(one) => env.merge(one),
                Err(message) => problems.push((PathBuf::from("<std>"), message)),
            }
        }
        env.grant_all();
        let modules = env.named_modules();
        (Arc::new(env), problems, modules)
    })
}

/// Reads the interface files the client configured. The interfaces of Rust bindings are not
/// here: they are read after the load, for the keys the packages declare ([`Reader::load`]). The
/// tool trusts what it checks, so every capability is granted, as `colibri check` does.
pub fn host_env(settings: &Settings, fs: &dyn SourceFs, _package_dir: Option<&Path>) -> Hosts {
    let (std_env, std_problems, _) = std_host_env();
    let mut env = (**std_env).clone();
    let mut problems = std_problems.clone();
    for path in &settings.interfaces {
        match fs.read(path).and_then(|text| HostEnv::from_text(&text)) {
            Ok(one) => env.merge(one),
            Err(message) => problems.push((path.clone(), message)),
        }
    }
    env.grant_all();
    Hosts { env, problems }
}

/// The folder with a `colibri.toml` that holds `doc`, nearest first.
fn manifest_dir(fs: &dyn SourceFs, doc: &Path) -> Option<PathBuf> {
    doc.ancestors()
        .skip(1)
        .find(|dir| fs.is_file(&dir.join(MANIFEST)))
        .map(Path::to_path_buf)
}

/// A program that is loaded (its files read and parsed, its imports resolved) but not yet
/// checked: enough to know which files it holds and what they import.
pub struct Pending {
    pub spec: Spec,
    sources: SourceMap,
    loaded: Loaded,
    env: Arc<HostEnv>,
    /// The canonical path of each module, as in `loaded.files`.
    paths: Vec<PathBuf>,
}

impl Pending {
    fn new(spec: Spec, sources: SourceMap, loaded: Loaded, env: Arc<HostEnv>) -> Pending {
        let paths = loaded
            .files
            .iter()
            .map(|f| canon(Path::new(sources.name(f.span.file))))
            .collect();
        Pending {
            spec,
            sources,
            loaded,
            env,
            paths,
        }
    }

    /// The canonical paths of the modules.
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    pub fn holds(&self, path: &Path) -> bool {
        self.paths.iter().any(|p| p == path)
    }

    /// What was left out of the program while loading it.
    pub fn program(&self) -> (&SourceMap, &Loaded) {
        (&self.sources, &self.loaded)
    }

    /// Checks the program.
    pub fn check(self, settings: &Settings) -> Analysis {
        let mut diagnostics = self.loaded.diagnostics.clone();
        let mut insight = Insight::default();
        if !self.loaded.has_errors() {
            let (checked, found) = colibri_check::check_modules_with_insight(
                &self.loaded.inputs(),
                &self.loaded.packages,
                &self.env,
                settings.stack_budget,
            );
            diagnostics.extend(checked.diagnostics);
            insight = found;
        }
        Analysis::new(
            self.sources,
            diagnostics,
            insight,
            self.loaded,
            self.env,
            self.spec,
        )
    }
}

/// A host environment with the names of its named modules.
type HostChoice = (Arc<HostEnv>, Vec<String>);

/// Loads programs through one file system, with the host environments built once.
pub struct Reader<'a> {
    pub fs: &'a dyn SourceFs,
    pub settings: &'a Settings,
    envs: RefCell<HashMap<Option<PathBuf>, HostChoice>>,
    problems: RefCell<Vec<(PathBuf, String)>>,
}

impl<'a> Reader<'a> {
    pub fn new(fs: &'a dyn SourceFs, settings: &'a Settings) -> Reader<'a> {
        Reader {
            fs,
            settings,
            envs: RefCell::new(HashMap::new()),
            problems: RefCell::new(Vec::new()),
        }
    }

    /// The interface files that could not be used so far.
    pub fn problems(&self) -> Vec<(PathBuf, String)> {
        self.problems.borrow().clone()
    }

    fn env_for(&self, package_dir: Option<&Path>) -> (Arc<HostEnv>, Vec<String>) {
        let key = package_dir.map(Path::to_path_buf);
        if let Some(found) = self.envs.borrow().get(&key) {
            return found.clone();
        }
        let made = if self.settings.interfaces.is_empty() {
            let (std_env, std_problems, modules) = std_host_env();
            self.problems
                .borrow_mut()
                .extend(std_problems.iter().cloned());
            (Arc::clone(std_env), modules.clone())
        } else {
            let Hosts { env, problems } = host_env(self.settings, self.fs, package_dir);
            self.problems.borrow_mut().extend(problems);
            let modules = env.named_modules();
            (Arc::new(env), modules)
        };
        self.envs.borrow_mut().insert(key, made.clone());
        made
    }

    /// Reads the program of `spec` without checking it.
    pub fn load(&self, spec: &Spec, all_modules: bool) -> Result<Pending, LoadError> {
        let package_dir = match spec {
            Spec::Package(d) => Some(d.clone()),
            Spec::File(f) => manifest_dir(self.fs, f),
        };
        let (env, modules) = self.env_for(package_dir.as_deref());
        let mut sources = SourceMap::new();
        let entry = match spec {
            Spec::Package(d) => Entry::Package(d),
            Spec::File(f) => Entry::File(f),
        };
        let loaded = load_with(
            self.fs,
            &mut sources,
            entry,
            &modules,
            LoadOptions {
                all_modules,
                std_sources: colibri_std::sources()
                    .into_iter()
                    .map(|s| (format!("std.{}", s.name), s.text))
                    .collect(),
                ..LoadOptions::default()
            },
        )?;
        let env = self.with_binding_interfaces(&loaded, env);
        Ok(Pending::new(spec.clone(), sources, loaded, env))
    }

    /// `env` with the interface of each Rust binding key the loaded packages declare (the root's
    /// and every dependency's): `<key>.cbi` next to the manifest that declares it, as `colibri
    /// check` reads it. No other `.cbi` is a binding. A file that cannot be read is a problem.
    fn with_binding_interfaces(&self, loaded: &Loaded, env: Arc<HostEnv>) -> Arc<HostEnv> {
        let mut merged: Option<HostEnv> = None;
        for binding in &loaded.rust_bindings {
            if !self.fs.is_file(&binding.interface) {
                continue;
            }
            match self
                .fs
                .read(&binding.interface)
                .and_then(|text| HostEnv::from_text(&text))
            {
                Ok(one) => merged.get_or_insert_with(|| (*env).clone()).merge(one),
                Err(message) => self
                    .problems
                    .borrow_mut()
                    .push((binding.interface.clone(), message)),
            }
        }
        match merged {
            Some(mut e) => {
                e.grant_all();
                Arc::new(e)
            }
            None => env,
        }
    }

    /// Reads and checks the program of `spec`.
    pub fn analyze(&self, spec: &Spec, all_modules: bool) -> Result<Analysis, LoadError> {
        Ok(self.load(spec, all_modules)?.check(self.settings))
    }
}

/// How the program around a document is found and checked.
pub struct Settings {
    pub stack_budget: usize,
    /// Interface (`.cbi`) files named by the client.
    pub interfaces: Vec<PathBuf>,
    /// The workspace folders the client opened, as canonical paths.
    pub roots: Vec<PathBuf>,
    /// The same folders as the client wrote them (what URIs of files under them are built from).
    pub roots_shown: Vec<PathBuf>,
    /// Whether nothing is read from the disk but what the buffers hold (the library).
    pub sealed: bool,
}

impl Settings {
    /// The deepest open workspace folder containing `path`, falling back to `roots.first()`.
    pub fn root_for(&self, path: &Path) -> Option<&Path> {
        self.matching_root(path)
            .or_else(|| self.roots.first().map(PathBuf::as_path))
    }

    /// The deepest open workspace folder containing `path`, if any.
    pub fn matching_root(&self, path: &Path) -> Option<&Path> {
        self.roots
            .iter()
            .filter(|r| path.starts_with(r))
            .max_by_key(|r| r.components().count())
            .map(PathBuf::as_path)
    }

    /// Whether `path` lies inside any open workspace folder.
    pub fn contains(&self, path: &Path) -> bool {
        self.roots.iter().any(|r| path.starts_with(r))
    }
}

/// A package folder starts from a `main.colibri`, or from a `lib.colibri` when it has none (a
/// library).
fn has_entry(fs: &dyn SourceFs, dir: &Path) -> bool {
    fs.is_file(&dir.join(MAIN_FILE)) || fs.is_file(&dir.join(LIB_FILE))
}

/// Checks the program `doc` belongs to: the package of the nearest `colibri.toml`, or the
/// `main.colibri` of its folder, if they reach `doc`; else `doc` as a script of its own.
pub fn analyze(
    doc: &Path,
    fs: &dyn SourceFs,
    settings: &Settings,
) -> (Analysis, Vec<(PathBuf, String)>) {
    analyze_with(doc, fs, settings, false)
}

/// [`analyze`] over the whole package when `all_modules` is set: every `.colibri` file under
/// the package's root is loaded, not only the modules the entry imports (the ones nothing
/// imports are scripts of their own), as `colibri check <folder>` does.
pub fn analyze_with(
    doc: &Path,
    fs: &dyn SourceFs,
    settings: &Settings,
    all_modules: bool,
) -> (Analysis, Vec<(PathBuf, String)>) {
    let reader = Reader::new(fs, settings);
    let analysis = analyze_in(&reader, doc, all_modules);
    (analysis, reader.problems())
}

/// [`analyze_with`] in a reader.
pub fn analyze_in(reader: &Reader<'_>, doc: &Path, all_modules: bool) -> Analysis {
    let fs = reader.fs;
    let doc = canon(doc);
    let package_dir = manifest_dir(fs, &doc);
    let mut specs: Vec<Spec> = Vec::new();
    if let Some(dir) = &package_dir
        && fs.is_file(&dir.join(MANIFEST))
        && has_entry(fs, dir)
        && *dir != doc
    {
        specs.push(Spec::Package(dir.clone()));
    }
    if let Some(main) = doc
        .parent()
        .map(|d| d.join(MAIN_FILE))
        .filter(|m| *m != doc && fs.is_file(m))
    {
        specs.push(Spec::File(main));
    }
    for spec in specs {
        if let Ok(pending) = reader.load(&spec, all_modules)
            && pending.holds(&doc)
        {
            return pending.check(reader.settings);
        }
    }
    let own = Spec::File(doc.clone());
    match reader.analyze(&own, all_modules) {
        Ok(a) => a,
        Err(e) => {
            // Nothing could be loaded (the document itself is unreadable): say so at its start.
            let mut sources = SourceMap::new();
            let file = sources.add_file(doc.to_string_lossy(), String::new());
            let (env, _) = reader.env_for(package_dir.as_deref());
            Analysis::new(
                sources,
                vec![Diagnostic::error(
                    format!("cannot load `{}`: {}", e.path, e.message),
                    Span::new(file, 0, 0),
                )],
                Insight::default(),
                empty_program(),
                env,
                own,
            )
        }
    }
}

/// How many files of the tree are looked at before giving up.
const FILE_CAP: usize = 2000;

/// How many folders of the workspace are looked at for packages that depend on the one
/// being edited.
const FOLDER_CAP: usize = 5000;

/// What a walk for source files found.
#[derive(Default)]
struct Walk {
    /// The canonical path of each file, in the order found.
    files: Vec<PathBuf>,
    seen_files: HashSet<PathBuf>,
    /// The folders already walked, by canonical path.
    seen_dirs: HashSet<PathBuf>,
}

/// Adds the `.colibri` files under `dir` (itself a folder with a manifest, or one without):
/// no skipped folders, no folders with a manifest of their own, and no links to folders (the
/// walk of `colibri check <folder>` does not follow them either; a file behind one is reached
/// where it is, or by an import). `Err` past `FILE_CAP`.
fn source_files(fs: &dyn SourceFs, dir: &Path, walk: &mut Walk) -> Result<(), ()> {
    // `dir` is a canonical path: only a link needs resolving to get one for what is under it.
    if !walk.seen_dirs.insert(dir.to_path_buf()) {
        return Ok(());
    }
    for name in fs.list(dir) {
        let path = dir.join(&name);
        if fs.is_dir(&path) {
            if !fs.is_symlink(&path) && !skipped_folder(fs, &name, &path) {
                source_files(fs, &path, walk)?;
            }
        } else if name.ends_with(".colibri") {
            let c = if fs.is_symlink(&path) {
                canon(&path)
            } else {
                path
            };
            if walk.seen_files.insert(c.clone()) {
                walk.files.push(c);
            }
        }
        if walk.files.len() > FILE_CAP {
            return Err(());
        }
    }
    Ok(())
}

/// Whether the workspace symbol walk skips `dir` (`name`): `.git`, `target`, `node_modules`,
/// and hidden or cache-tagged directories, while descending into nested subpackages.
fn skipped_workspace_folder(fs: &dyn SourceFs, name: &str, path: &Path) -> bool {
    name == "target" || name == "node_modules" || is_hidden_or_cache(fs, name, path)
}

/// Recursively collects `.colibri` files under `dir` for workspace-wide symbol search,
/// descending into nested subpackages that contain `colibri.toml`. `Err` past `FILE_CAP`.
fn workspace_files(fs: &dyn SourceFs, dir: &Path, walk: &mut Walk) -> Result<(), ()> {
    if !walk.seen_dirs.insert(dir.to_path_buf()) {
        return Ok(());
    }
    for name in fs.list(dir) {
        let path = dir.join(&name);
        if fs.is_dir(&path) {
            if !fs.is_symlink(&path) && !skipped_workspace_folder(fs, &name, &path) {
                workspace_files(fs, &path, walk)?;
            }
        } else if name.ends_with(".colibri") {
            let c = if fs.is_symlink(&path) {
                canon(&path)
            } else {
                path
            };
            if walk.seen_files.insert(c.clone()) {
                walk.files.push(c);
            }
        }
        if walk.files.len() > FILE_CAP {
            return Err(());
        }
    }
    Ok(())
}

/// Collects up to `FILE_CAP` `.colibri` source files under `dir` (canonical paths).
pub fn collect_workspace_files(fs: &dyn SourceFs, dir: &Path) -> Vec<PathBuf> {
    let mut walk = Walk::default();
    let root = fs.canonical(dir);
    if workspace_files(fs, &root, &mut walk).is_err() {
        walk.files.truncate(FILE_CAP);
    }
    walk.files
}

/// The folders under `dir` (itself included) that hold a `colibri.toml`; no skipped folders,
/// no links. `Err` after `FOLDER_CAP` folders.
fn manifest_dirs(
    fs: &dyn SourceFs,
    dir: &Path,
    seen: &mut usize,
    out: &mut Vec<PathBuf>,
) -> Result<(), ()> {
    *seen += 1;
    if *seen > FOLDER_CAP {
        return Err(());
    }
    if fs.is_file(&dir.join(MANIFEST)) {
        out.push(dir.to_path_buf());
    }
    for name in fs.list(dir) {
        let path = dir.join(&name);
        if fs.is_dir(&path) && !fs.is_symlink(&path) && !is_hidden_or_cache(fs, &name, &path) {
            manifest_dirs(fs, &path, seen, out)?;
        }
    }
    Ok(())
}

/// The folder a script `doc` (no `colibri.toml` above it) is analysed from: the workspace
/// folder if it holds `doc`, else the topmost folder of an unbroken chain of folders that
/// hold scripts, going up from `doc`'s own (a file higher up that imports `doc` can only
/// be found there).
fn script_root(fs: &dyn SourceFs, doc: &Path, settings: &Settings) -> PathBuf {
    if let Some(root) = settings.matching_root(doc) {
        return root.to_path_buf();
    }
    let mut top = doc.parent().map(Path::to_path_buf).unwrap_or_default();
    while let Some(up) = top.parent() {
        let holds_scripts = fs.list(up).iter().any(|n| n.ends_with(".colibri"));
        if !holds_scripts || fs.is_file(&up.join(MANIFEST)) {
            break;
        }
        top = up.to_path_buf();
    }
    top
}

/// What a request about a name works from: every way the files that can refer to it are read.
pub struct Coverage {
    /// Readings that are loaded but not checked; the first analysis is not among them.
    pub pending: Vec<Pending>,
    /// The folders of packages (inside the workspace folder, or nested in the package) whose files depend on the package of
    /// the document by `path`: their analyses see its items as a dependency's, and a rename
    /// may still edit them.
    pub editable: Vec<PathBuf>,
    /// Why not every file that can use the name was found, if so: an item that other
    /// files could use then cannot be renamed.
    pub incomplete: Option<String>,
}

/// What a loaded reading tells about covering another: the folder its imports are rooted
/// at, the files it holds, and which of them import nothing.
struct Cover {
    root: PathBuf,
    held: HashSet<PathBuf>,
    leaves: HashSet<PathBuf>,
    clean: bool,
}

impl Cover {
    fn of(spec: &Spec, paths: &[PathBuf], loaded: &Loaded) -> Cover {
        Cover {
            root: spec.root(),
            held: paths.iter().cloned().collect(),
            leaves: paths
                .iter()
                .zip(&loaded.metas)
                .filter(|(_, m)| m.imports.is_empty())
                .map(|(p, _)| p.clone())
                .collect(),
            clean: !loaded.has_errors(),
        }
    }
}

/// Every way the files around `doc` are read, besides `first` (the analysis of `doc` itself).
///
/// A `.colibri` file can be read as a module of its package (imports rooted at the package
/// folder), as a script of its own (`colibri run file`: imports rooted at its folder), and as
/// a module of a package that depends on its package. The same `import util` means different
/// files in each. So every file under the tree gets its script reading, and every package
/// with a `main.colibri` its package reading. A script reading is left out only when another
/// reading that loaded without errors rooted its imports at the same folder and holds the
/// file, or when the file imports nothing and such a reading holds it (then there is nothing
/// the root could change).
pub fn coverage(first: &Analysis, doc: &Path, reader: &Reader<'_>) -> Result<Coverage, String> {
    let (fs, settings) = (reader.fs, reader.settings);
    let doc = canon(doc);
    let dir = manifest_dir(fs, &doc);
    let mut editable = Vec::new();
    let mut incomplete = None;
    // Folders to read, whose failure to be read is an error (`hard`) or only a gap.
    let mut tops: Vec<(PathBuf, bool)> = vec![(
        dir.clone()
            .unwrap_or_else(|| script_root(fs, &doc, settings)),
        true,
    )];
    if let Some(package) = &dir {
        // The world of a rename: the workspace folders, and the package's own folder (which
        // holds the packages nested in it, even when no workspace folder is above it).
        let mut worlds: Vec<&Path> = settings.roots.iter().map(PathBuf::as_path).collect();
        if !settings.contains(package) {
            worlds.push(package);
        }
        let mut found = Vec::new();
        let mut seen = 0;
        let walked = worlds
            .iter()
            .try_for_each(|w| manifest_dirs(fs, w, &mut seen, &mut found));
        found.sort();
        found.dedup();
        if walked.is_err() {
            incomplete = Some(format!(
                "the workspace has more than {FOLDER_CAP} folders, too many to find the packages that depend on this one"
            ));
        } else {
            for dependent in dependents(fs, package, &found, &mut incomplete) {
                tops.push((dependent, true));
            }
            editable.push(package.clone());
        }
    }
    if let Some(root) = settings.root_for(&doc)
        && !tops.iter().any(|(t, _)| t == root)
    {
        tops.push((root.to_path_buf(), false));
    }
    let mut walk = Walk::default();
    let mut specs: Vec<Spec> = Vec::new();
    for (top, hard) in &tops {
        if fs.is_file(&top.join(MANIFEST)) && has_entry(fs, top) {
            specs.push(Spec::Package(top.clone()));
        }
        if source_files(fs, top, &mut walk).is_err() {
            if *hard {
                return Err(format!(
                    "the package has more than {FILE_CAP} source files, too many to know every use of a name"
                ));
            }
            incomplete.get_or_insert_with(|| {
                format!(
                    "the workspace has more than {FILE_CAP} source files, too many to know every use of a name"
                )
            });
            // What was found of the workspace is still read.
            walk.files.truncate(FILE_CAP);
        }
    }
    specs.extend(walk.files.iter().cloned().map(Spec::File));
    let mut covers: Vec<Cover> = vec![Cover::of(
        &first.spec,
        &first.module_paths().collect::<Vec<_>>(),
        &first.program,
    )];
    let mut pending: Vec<Pending> = Vec::new();
    for spec in specs {
        if spec == first.spec {
            continue;
        }
        if let Spec::File(file) = &spec
            && covers.iter().any(|c| {
                c.clean
                    && c.held.contains(file)
                    && (c.leaves.contains(file) || Some(c.root.as_path()) == file.parent())
            })
        {
            continue;
        }
        let p = match reader.load(&spec, true) {
            Ok(p) => p,
            Err(e) => {
                return Err(format!(
                    "`{}` cannot be read ({}), so its uses of a name are not known",
                    e.path, e.message
                ));
            }
        };
        covers.push(Cover::of(&spec, p.paths(), &p.loaded));
        pending.push(p);
    }
    Ok(Coverage {
        pending,
        editable,
        incomplete,
    })
}

/// The packages among `found` (folders with a manifest) that depend on `package` by `path`,
/// directly or through another one.
fn dependents(
    fs: &dyn SourceFs,
    package: &Path,
    found: &[PathBuf],
    incomplete: &mut Option<String>,
) -> Vec<PathBuf> {
    let mut wants: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
    for dir in found.iter().filter(|d| d.as_path() != package) {
        let path = dir.join(MANIFEST);
        let parsed = fs.read(&path).map_err(|e| e.to_string()).and_then(|text| {
            colibri_check::package::parse_manifest(FileId(0), &text)
                .map_err(|d| d.first().map_or_else(String::new, |d| d.message.clone()))
        });
        match parsed {
            Ok(manifest) => {
                let paths = manifest
                    .dependencies
                    .iter()
                    .filter_map(|d| match &d.source {
                        colibri_check::package::Source::Path { path, .. } => {
                            Some(canon(&dir.join(path)))
                        }
                        _ => None,
                    })
                    .collect();
                wants.push((dir.clone(), paths));
            }
            Err(message) => {
                incomplete.get_or_insert_with(|| {
                    format!(
                        "`{}` cannot be read ({message}), so it is not known whether that package depends on this one",
                        path.display()
                    )
                });
            }
        }
    }
    let mut out: Vec<PathBuf> = Vec::new();
    let mut reach: Vec<&Path> = vec![package];
    loop {
        let more: Vec<&(PathBuf, Vec<PathBuf>)> = wants
            .iter()
            .filter(|(dir, paths)| {
                !out.contains(dir) && paths.iter().any(|p| reach.contains(&p.as_path()))
            })
            .collect();
        if more.is_empty() {
            break;
        }
        for (dir, _) in more {
            out.push(dir.clone());
            reach.push(dir);
        }
    }
    out
}
