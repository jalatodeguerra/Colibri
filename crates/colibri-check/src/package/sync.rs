//! Resolving git dependencies and keeping `colibri.lock` in step with `colibri.toml`
//! (ARCHITECTURE §11.6b). This is the only place that may contact the network, and only the
//! command line tool calls it, before it loads a program: the loader and the language server
//! read the lock and the cache and never fetch.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use colibri_syntax::FileId;

use super::fs::{DiskFs, SourceFs, canonical_path, leaves_repository, normalize};
use super::git::{self, Git};
use super::loader::MANIFEST_FILE;
use super::lock::{self, LOCK_FILE, Lock, LockEntry};
use super::manifest::{self, GitSource, RustSource, Source, UrlKind, classify_url};
use super::toml;

/// Which locked dependencies to resolve again, as `colibri update` does.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Update {
    /// Only what is new or changed in the manifest.
    #[default]
    Nothing,
    All,
    Names(Vec<String>),
}

#[derive(Clone, Debug, Default)]
pub struct SyncOptions {
    pub update: Update,
    /// Fail rather than change `colibri.lock`.
    pub locked: bool,
    /// Never contact the network: use the cache.
    pub offline: bool,
}

/// What a sync did, for the tool to tell the user.
#[derive(Clone, Debug, Default)]
pub struct SyncReport {
    /// One line per dependency that was newly locked or moved.
    pub notes: Vec<String>,
    pub lock_written: bool,
}

/// Makes `colibri.lock` next to `root/colibri.toml` list the commit of every git dependency of
/// the package at `root` (direct and transitive), fetching what is not in the cache.
///
/// A folder without a manifest, and a manifest that does not parse or validate (the package's
/// own or a dependency's), are not this function's business: the loader reports them. Nothing
/// more is fetched below such a manifest, and `colibri.lock` is not written in any mode: what
/// was collected is not the whole tree, and a lock made from it would drop what the manifest
/// it could not read had pinned.
pub fn sync(root: &Path, options: &SyncOptions) -> Result<SyncReport, String> {
    #[cfg(target_family = "wasm")]
    {
        let _ = (root, options);
        Err(format!("cannot sync dependencies: {}", git::NO_DISK))
    }
    #[cfg(not(target_family = "wasm"))]
    {
        sync_in(root, options, git::cache_root().ok())
    }
}

fn sync_in(
    root: &Path,
    options: &SyncOptions,
    cache: Option<PathBuf>,
) -> Result<SyncReport, String> {
    let lock_path = root.join(LOCK_FILE);
    // A lock that is there but cannot be read or understood is an error, never "no lock":
    // the file would be overwritten, and with it the commits it pinned.
    let old_text = match std::fs::read(&lock_path) {
        Ok(bytes) => Some(String::from_utf8(bytes).map_err(|_| {
            format!(
                "`{}` is not valid UTF-8 ({})",
                lock_path.display(),
                lock::RECREATE_HINT
            )
        })?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(format!(
                "cannot read `{}`: {e} ({})",
                lock_path.display(),
                lock::RECREATE_HINT
            ));
        }
    };
    let old = match &old_text {
        Some(text) => Lock::parse(FileId(0), text).map_err(|d| {
            format!(
                "{}: {}",
                lock_path.display(),
                lock::describe_error(text, &d)
            )
        })?,
        None => Lock::default(),
    };
    let mut s = Sync {
        git: cache.map(|c| Git::new(c, options.offline)),
        options,
        old,
        new: Lock::default(),
        visited: HashSet::new(),
        report: SyncReport::default(),
        updated: HashSet::new(),
        asked: HashMap::new(),
        incomplete: false,
    };
    if options.locked && options.update == Update::Nothing {
        // What the lock cannot vouch for is known from the manifests the user wrote, before
        // anything is fetched for the dependencies that come first.
        s.check_locked(root, &mut HashSet::new())?;
    }
    s.visit(root, None, None)?;
    if s.incomplete {
        // The loader reports the manifest. What the walk locked or fetched before it met
        // the manifest is not announced (nothing was locked: the lock is never written
        // from an incomplete walk, whatever the mode).
        s.report.notes.clear();
        if old_text.is_some() {
            s.report.notes.push(format!(
                "`{LOCK_FILE}` was left as it is: a `{MANIFEST_FILE}` of the package or of a dependency could not be read (a dependency fetched before it is in the cache, but not locked)"
            ));
        }
        return Ok(s.report);
    }
    if let Update::Names(names) = &options.update {
        for n in names {
            if !s.new.entries.contains_key(n) {
                return Err(format!(
                    "`{n}` is not a git dependency of this package (the git dependencies are: {})",
                    list(s.new.entries.keys().map(String::as_str))
                ));
            }
        }
    }
    let text = s.new.render();
    let unchanged = match &old_text {
        // A checkout that turned the lines into `\r\n` (git's `autocrlf` on Windows) is the
        // same file.
        Some(t) => t.replace("\r\n", "\n") == text,
        None => s.new.entries.is_empty(),
    };
    if !unchanged {
        if options.locked {
            return Err(format!(
                "`{LOCK_FILE}` needs to change, but `--locked` was given: run `colibri update` or `colibri check` without it"
            ));
        }
        write_atomic(&lock_path, text.as_bytes())
            .map_err(|e| format!("cannot write `{}`: {e}", lock_path.display()))?;
        s.report.lock_written = true;
    }
    Ok(s.report)
}

fn write_atomic(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(LOCK_FILE);
    let pid = std::process::id();
    let mut attempt = 0u64;
    let (tmp_path, file) = loop {
        let candidate = dir.join(format!(".{file_name}.tmp.{pid}.{attempt}"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => break (candidate, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    };
    let write_res = {
        let mut file = file;
        file.write_all(contents).and_then(|()| file.sync_all())
    };
    if let Err(e) = write_res.and_then(|()| std::fs::rename(&tmp_path, path)) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
}

fn list<'a>(names: impl Iterator<Item = &'a str>) -> String {
    let names: Vec<String> = names.map(|n| format!("`{n}`")).collect();
    if names.is_empty() {
        "none".to_string()
    } else {
        names.join(", ")
    }
}

/// Where the package being looked at was fetched from, when it was fetched.
#[derive(Clone)]
struct Origin {
    url: String,
    kind: UrlKind,
}

struct Sync<'a> {
    git: Option<Git>,
    options: &'a SyncOptions,
    old: Lock,
    new: Lock,
    visited: HashSet<PathBuf>,
    report: SyncReport,
    updated: HashSet<String>,
    /// The package that first asked for each git dependency of this run.
    asked: HashMap<String, String>,
    /// A manifest in the tree could not be read into a `Manifest` (it does not parse, does
    /// not validate, or cannot be read): what was collected is not the whole tree, so the lock
    /// made from it would drop the entries of what was not seen. It is not written.
    incomplete: bool,
}

impl Sync<'_> {
    /// For `--locked`: fails if a git dependency named by the manifest in `dir` (or by one of
    /// the path dependencies of the same tree) is not in the lock, or is locked for another
    /// url or another revision. Nothing is fetched.
    fn check_locked(&self, dir: &Path, seen: &mut HashSet<PathBuf>) -> Result<(), String> {
        if !seen.insert(canonical_path(dir)) {
            return Ok(());
        }
        let Ok(text) = std::fs::read_to_string(dir.join(MANIFEST_FILE)) else {
            return Ok(());
        };
        let Ok(manifest) = read_manifest(dir, &text)? else {
            return Ok(());
        };
        for dep in &manifest.dependencies {
            match &dep.source {
                Source::Path { path, .. } => {
                    self.check_locked(&normalize(&dir.join(path)), seen)?
                }
                Source::Git(source) => {
                    let vouched = self.old.entries.get(&dep.name).is_some_and(|e| {
                        e.url == source.url && e.dir == source.dir && e.asks(&source.spec)
                    });
                    if !vouched {
                        return Err(format!(
                            "the dependency `{}` is not in `{LOCK_FILE}` (or differs from it), but `--locked` was given: run `colibri check` or `colibri update` without it",
                            dep.name
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Looks at the manifest in `dir` and follows its dependencies. `git_root` is the checkout
    /// that `dir` is inside, if any: path dependencies may not leave it.
    fn visit(
        &mut self,
        dir: &Path,
        git_root: Option<&Path>,
        origin: Option<&Origin>,
    ) -> Result<(), String> {
        let key = canonical_path(dir);
        if !self.visited.insert(key) {
            return Ok(());
        }
        let text = match std::fs::read_to_string(dir.join(MANIFEST_FILE)) {
            Ok(text) => text,
            Err(e) => {
                // No manifest has no dependencies to lose (a script; the loader reports a
                // path dependency without one); one that is there and cannot be read has.
                if e.kind() == std::io::ErrorKind::NotFound {
                    return Ok(());
                }
                if self.options.update != Update::Nothing {
                    return Err(format!(
                        "cannot read `{}`: {e}, so no dependency was resolved and `{LOCK_FILE}` was not written",
                        dir.join(MANIFEST_FILE).display()
                    ));
                }
                self.incomplete = true;
                return Ok(());
            }
        };
        let manifest = match read_manifest(dir, &text)? {
            Ok(m) => m,
            // `run` and `check` leave the report to the loader, which shows the source line;
            // `update` fails here.
            Err(errors) if self.options.update != Update::Nothing => {
                return Err(manifest_errors(dir, &text, &errors));
            }
            // Nothing more is fetched below it, and the lock is not written (see `sync_in`).
            Err(_) => {
                self.incomplete = true;
                return Ok(());
            }
        };
        for r in &manifest.rust_dependencies {
            if let RustSource::Git { url, .. } = &r.source {
                let kind = classify_url(url).map_err(|e| {
                    format!(
                        "the Rust dependency `{}` of `{}`: {e}",
                        r.name, manifest.name
                    )
                })?;
                if let Some(from) = origin
                    && from.kind == UrlKind::Remote
                    && kind == UrlKind::Local
                {
                    return Err(format!(
                        "the package `{}`, fetched from `{}`, has the Rust dependency `{}` at the local repository `{}`: a package from a remote url may not use a local path or a `file://` url",
                        manifest.name,
                        git::redact_url(&from.url),
                        r.name,
                        git::redact_url(url)
                    ));
                }
            }
        }
        for dep in &manifest.dependencies {
            // A manifest that could not be read makes the sync incomplete: nothing more is
            // resolved or fetched.
            if self.incomplete {
                return Ok(());
            }
            match &dep.source {
                Source::Path { path, .. } => {
                    let target = normalize(&dir.join(path));
                    // By the text first: `inside` resolves links, which looks at the disk.
                    if let Some(root) = git_root
                        && (leaves_repository(root, dir, path) || !inside(&target, root))
                    {
                        continue; // the loader says why
                    }
                    self.visit(&target, git_root, origin)?;
                }
                Source::Git(source) => {
                    let kind = classify_url(&source.url).map_err(|e| {
                        format!("the dependency `{}` of `{}`: {e}", dep.name, manifest.name)
                    })?;
                    // What was fetched from the network may not make the tool fetch from the
                    // user's own disk: a transitive manifest could name `file:///home/me/private`.
                    if let Some(from) = origin
                        && from.kind == UrlKind::Remote
                        && kind == UrlKind::Local
                    {
                        return Err(format!(
                            "the package `{}`, fetched from `{}`, depends on `{}` at the local repository `{}`: a package from a remote url may not use a local path or a `file://` url",
                            manifest.name,
                            git::redact_url(&from.url),
                            dep.name,
                            git::redact_url(&source.url)
                        ));
                    }
                    let checkout = self.git_dependency(&manifest.name, &dep.name, source)?;
                    let package = package_dir(&checkout, source.dir.as_deref());
                    let at = match &source.dir {
                        Some(dir) => format!(" in the folder `{dir}`"),
                        None => String::new(),
                    };
                    if source.dir.is_some() && !inside(&package, &checkout) {
                        return Err(format!(
                            "the repository `{}` (the dependency `{}`) has no folder `{}` at its commit {} that stays inside the repository",
                            git::redact_url(&source.url),
                            dep.name,
                            source.dir.as_deref().unwrap_or_default(),
                            short(&self.new.entries[&dep.name].commit)
                        ));
                    }
                    if !package.join(MANIFEST_FILE).is_file() {
                        let commit = &self.new.entries[&dep.name].commit;
                        let rel = match &source.dir {
                            Some(dir) => format!("{dir}/{MANIFEST_FILE}"),
                            None => MANIFEST_FILE.to_string(),
                        };
                        if self
                            .git
                            .as_ref()
                            .is_some_and(|g| g.is_symlink_at(&source.url, commit, &rel))
                        {
                            return Err(format!(
                                "the repository `{}` (the dependency `{}`) has a `{MANIFEST_FILE}`{at} that is a symbolic link at its commit {}: symbolic links in dependencies are ignored, so the package has no manifest; the repository must hold the file itself",
                                git::redact_url(&source.url),
                                dep.name,
                                short(commit)
                            ));
                        }
                        return Err(format!(
                            "the repository `{}` (the dependency `{}`) has no `{MANIFEST_FILE}`{at} at its commit {}",
                            git::redact_url(&source.url),
                            dep.name,
                            short(&self.new.entries[&dep.name].commit)
                        ));
                    }
                    let next = Origin {
                        url: source.url.clone(),
                        kind,
                    };
                    self.visit(&package, Some(&checkout), Some(&next))?;
                }
            }
        }
        Ok(())
    }

    /// Pins the git dependency `name` and makes sure its files are in the cache.
    ///
    /// `dependent` is the package whose manifest lists it. A package that several dependents
    /// need is one package when they all mean the same repository url and commit, however they
    /// spell it (`tag = "v1"` here, `branch = "main"` there).
    fn git_dependency(
        &mut self,
        dependent: &str,
        name: &str,
        source: &GitSource,
    ) -> Result<PathBuf, String> {
        let context = |e: String| format!("the dependency `{name}`: {e}");
        let wants_update = match &self.options.update {
            Update::Nothing => false,
            Update::All => true,
            Update::Names(names) => names.iter().any(|n| n == name),
        };
        if let Some(prev) = self.new.entries.get(name).cloned() {
            let git = self.git.as_mut().ok_or_else(|| context(git::no_cache()))?;
            // The lock already vouches for this spec meaning the commit: no need to ask git.
            let vouched = !wants_update
                && self.old.entries.get(name).is_some_and(|o| {
                    o.url == source.url
                        && o.dir == source.dir
                        && o.commit == prev.commit
                        && o.asks(&source.spec)
                        && o.commit_fits(&source.spec)
                });
            let commit = if (prev.url == source.url
                && prev.dir == source.dir
                && prev.asks(&source.spec)
                && prev.commit_fits(&source.spec))
                || vouched
            {
                prev.commit.clone()
            } else if self.options.locked && !wants_update {
                // Another package asks for it differently than the lock records: the lock
                // would have to change, and asking git cannot help.
                return Err(context(format!(
                    "another package asks for it as {}, which `{LOCK_FILE}` does not record, but `--locked` was given: run `colibri update` or `colibri check` without it",
                    source.spec.describe()
                )));
            } else {
                git.resolve(&source.url, &source.spec).map_err(context)?
            };
            if prev.url != source.url || prev.dir != source.dir || prev.commit != commit {
                let first = self.asked.get(name).cloned().unwrap_or_default();
                return Err(format!(
                    "two different versions of the package `{name}` are needed: `{first}` asks for `{}`{} at {} ({}), and `{dependent}` asks for `{}`{} at {} ({})",
                    git::redact_url(&prev.url),
                    in_dir(prev.dir.as_deref()),
                    short(&prev.commit),
                    prev.spec.describe(),
                    git::redact_url(&source.url),
                    in_dir(source.dir.as_deref()),
                    short(&commit),
                    source.spec.describe()
                ));
            }
            if let Some(entry) = self.new.entries.get_mut(name) {
                entry.add_also(source.spec.clone());
            }
            return git.checkout(&source.url, &commit).map_err(context);
        }
        let kept = self
            .old
            .entries
            .get(name)
            .filter(|e| {
                // A change of `dir` alone is not a reason to look for a newer commit: the
                // repository, the spec and the commit still fit, so the lock keeps the commit
                // (`--locked` still refuses, as the lock would change).
                !wants_update
                    && (e.matches(source)
                        || (!self.options.locked
                            && e.url == source.url
                            && e.asks(&source.spec)
                            && e.commit_fits(&source.spec)))
            })
            .cloned();
        if kept.is_none()
            && !wants_update
            && let Some(e) = self.old.entries.get(name)
            && e.url == source.url
            && e.asks(&source.spec)
            && !e.commit_fits(&source.spec)
        {
            // The text of the lock was edited to point a `rev` somewhere else.
            if self.options.locked {
                return Err(context(format!(
                    "its entry in `{LOCK_FILE}` is the commit {}, which does not start with the rev `{}`, but `--locked` was given: run `colibri update` or `colibri check` without it",
                    short(&e.commit),
                    source.spec.key_value().map_or("", |(_, v)| v)
                )));
            }
            self.report.notes.push(format!(
                "the locked commit {} of {name} does not match its {}: resolving it again",
                short(&e.commit),
                source.spec.describe()
            ));
        }
        let git = self.git.as_mut().ok_or_else(|| context(git::no_cache()))?;
        let commit = match &kept {
            Some(e) => e.commit.clone(),
            None => {
                if self.options.locked && !wants_update {
                    return Err(format!(
                        "the dependency `{name}` is not in `{LOCK_FILE}` (or differs from it), but `--locked` was given: run `colibri check` or `colibri update` without it"
                    ));
                }
                git.resolve(&source.url, &source.spec).map_err(context)?
            }
        };
        let dir = git.checkout(&source.url, &commit).map_err(context)?;
        let entry = LockEntry {
            url: source.url.clone(),
            spec: source.spec.clone(),
            also: Vec::new(),
            dir: source.dir.clone(),
            commit,
        };
        if self.updated.insert(name.to_string()) {
            match self.old.entries.get(name) {
                None => self.report.notes.push(format!(
                    "locking {name} to {} ({})",
                    short(&entry.commit),
                    source.spec.describe()
                )),
                Some(prev) if prev.commit != entry.commit => self.report.notes.push(format!(
                    "updating {name}: {} -> {} ({})",
                    short(&prev.commit),
                    short(&entry.commit),
                    source.spec.describe()
                )),
                Some(_) => {}
            }
        }
        self.asked.insert(name.to_string(), dependent.to_string());
        self.new.entries.insert(name.to_string(), entry);
        Ok(dir)
    }
}

/// Reads the manifest `text` of `dir` through [`toml::read_config`]. A manifest with a
/// credential written in it is refused as a whole, whatever the command: the outer `Err`,
/// nothing is fetched and no lock is written from it. The message gives the line, never the
/// text. The inner `Err` is a manifest that does not mean anything.
fn read_manifest(
    dir: &Path,
    text: &str,
) -> Result<Result<manifest::Manifest, Vec<colibri_syntax::Diagnostic>>, String> {
    let config = toml::read_config(FileId(0), text, MANIFEST_FILE);
    if let Some(&(first, _)) = config.credentials.first() {
        let line = text.as_bytes()[..first.min(text.len())]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
            + 1;
        let places = config.credentials.len();
        return Err(format!(
            "{}:{line}: `{MANIFEST_FILE}` is refused: a url or address in it has something before an `@` that is read as a user name and password ({places} place{}); nothing was fetched and `{LOCK_FILE}` was not written; a plain ssh user (`git@host:path`, `ssh://git@host/path`) is fine, for a user name and password use a git credential helper or an ssh key",
            dir.join(MANIFEST_FILE).display(),
            if places == 1 { "" } else { "s" }
        ));
    }
    Ok(manifest::from_tables(FileId(0), config.tables))
}

/// The errors of the manifest in `dir` as text: each with its line, and no credentials.
fn manifest_errors(dir: &Path, text: &str, errors: &[colibri_syntax::Diagnostic]) -> String {
    let file = dir.join(MANIFEST_FILE);
    let lines: Vec<String> = errors
        .iter()
        .map(|d| {
            let start = (d.span.start as usize).min(text.len());
            let line = text.as_bytes()[..start]
                .iter()
                .filter(|&&b| b == b'\n')
                .count()
                + 1;
            let hint = d
                .hint
                .as_ref()
                .map(|h| format!(" ({h})"))
                .unwrap_or_default();
            format!(
                "{}:{line}: {}{hint}",
                file.display(),
                git::redact(&d.message)
            )
        })
        .collect();
    format!(
        "cannot read the manifest, so no dependency was resolved and `{LOCK_FILE}` was not written:\n  {}",
        lines.join("\n  ")
    )
}

/// The first digits of a commit hash, as people write them.
fn short(commit: &str) -> &str {
    &commit[..commit.len().min(10)]
}

/// ` (folder `x`)` for a package in a folder of its repository, else nothing.
pub(super) fn in_dir(dir: Option<&str>) -> String {
    dir.map(|d| format!(" (folder `{d}`)")).unwrap_or_default()
}

/// The folder of a git dependency's package: the checkout, or its folder `dir` (see
/// `GitSource::dir`, which is relative, has no `..` and uses `/`).
pub(super) fn package_dir(checkout: &Path, dir: Option<&str>) -> PathBuf {
    match dir {
        Some(dir) => dir
            .split('/')
            .fold(checkout.to_path_buf(), |p, piece| p.join(piece)),
        None => checkout.to_path_buf(),
    }
}

/// Whether `path` is inside `root`, links resolved where they exist.
pub(super) fn inside(path: &Path, root: &Path) -> bool {
    inside_fs(&DiskFs, path, root)
}

/// Whether `path` is inside `root`, links resolved through `fs` where they exist.
/// Returns `false` if `path` or any existing ancestor along it is a dangling symbolic link.
pub(super) fn inside_fs(fs: &dyn SourceFs, path: &Path, root: &Path) -> bool {
    let Some(resolved) = resolved_from_ancestor_fs(fs, path) else {
        return false;
    };
    resolved.starts_with(fs.canonical(root))
}

/// `path` with its longest existing ancestor resolved through `fs` and the rest put back on top,
/// so a path that is not there compares in the same form as its resolved root. Windows resolves
/// a short name such as `RUNNER~1` to the long one, and a link resolves to its target: neither
/// would match the plain text of a missing path below it. Returns `None` if `path` or an
/// ancestor is a dangling symbolic link whose target cannot be verified.
fn resolved_from_ancestor_fs(fs: &dyn SourceFs, path: &Path) -> Option<PathBuf> {
    let plain = normalize(path);
    let mut base = plain.as_path();
    let mut rest = Vec::new();
    loop {
        if fs.is_dir(base) || fs.is_file(base) {
            let resolved = fs.canonical(base);
            return Some(rest.iter().rev().fold(resolved, |at, name| at.join(name)));
        }
        if fs.is_symlink(base) {
            return None;
        }
        match (base.file_name(), base.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name.to_os_string());
                base = parent;
            }
            _ => return Some(fs.canonical(path)),
        }
    }
}

// The one test needs symlinks made the Unix way.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A missing folder under a root that is reached through a link (on Windows CI, a short
    /// name such as `RUNNER~1` behaves the same way) is still inside that root.
    #[test]
    fn a_missing_path_under_a_linked_root_is_inside_it() {
        let base = std::env::temp_dir().join(format!("colibri-inside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let real = base.join("real");
        std::fs::create_dir_all(real.join("packages")).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let inside_missing = inside(&link.join("packages/missing"), &link);
        let inside_existing = inside(&link.join("packages"), &link);
        let outside = inside(&link.join("../elsewhere/x"), &link);
        std::fs::remove_dir_all(&base).unwrap();
        assert!(inside_missing);
        assert!(inside_existing);
        assert!(!outside);
    }
}
