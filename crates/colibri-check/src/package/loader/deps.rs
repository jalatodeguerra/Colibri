//! Dependency loading, git/rust-dependency verification, lockfile checks, and feature unification.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use colibri_syntax::{Diagnostic, FileId, Span};

use super::diag::{display_dir, leaves_repository_diagnostic};
use super::{FeatureRequest, Loader, MANIFEST_FILE, Tree, binding_interface_name};
use crate::package::fs::{leaves_repository, normalize};
use crate::package::git;
use crate::package::lock::{self, LOCK_FILE, Lock};
use crate::package::manifest::{
    self, GitSource, Manifest, RustSource, Source, UrlKind, classify_url,
};
use crate::package::sync::{in_dir, package_dir};
use crate::package::{BUILT_IN_NAMESPACES, RustBinding, std_module};

impl<'a> Loader<'a> {
    /// Decides which features are on in every package, once the whole tree of manifests is
    /// read (DESIGN §3.6). The root package takes the build's flags (`--feature`,
    /// `--no-default-features`). A dependency gets the union of what every package that depends
    /// on it asks for, plus its `default` list unless every one of them says
    /// `default-features = false`. A feature a dependent asks for that the dependency does not
    /// declare is an error that names both manifests.
    pub(super) fn resolve_features(&mut self) {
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

    pub(super) fn load_tree(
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
            runner: manifest
                .as_ref()
                .and_then(|(m, _)| m.build.runner.as_ref().map(|(r, _)| r.clone())),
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
    pub(super) fn check_ffi_allowed(&mut self, dependent: usize, t: usize, span: Span) {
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
                if leaves_repository(root, dir, path) || !self.fs.inside(&crate_dir, root) {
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
}
