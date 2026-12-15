//! Module tree discovery, `import` target resolution, and file reading.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use colibri_syntax::ast::{self, ItemKind, TopLevel};
use colibri_syntax::{Diagnostic, Span, parse_file};

use super::{Candidate, Disc, Loader, STD_SOURCE_ROOT, Tree, skipped_folder};
use crate::package::cfg;
use crate::package::{
    Dropped, DroppedKind, ImportTarget, LIB_FILE, PackageNode, SOURCE_EXT, WEB_OS,
    WEB_UNAVAILABLE_STD, std_module,
};

impl<'a> Loader<'a> {
    /// Adds every source file under `dir` (`rel` is its path under the tree root) that is not a
    /// module yet, depth first in name order.
    pub(super) fn add_tree_modules(&mut self, tree: usize, dir: &Path, rel: &Path) {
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
    pub(super) fn add_module(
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

    pub(super) fn resolve_imports(&mut self, id: usize) {
        let tree = self.discs[id].as_ref().map_or(0, |d| d.tree);
        let imports: Vec<(ast::NodeId, ast::Import, Span)> = match &self.discs[id] {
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
    pub(super) fn candidates(&self, tree: usize, path: &[&str]) -> Vec<Candidate> {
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
    pub(super) fn std_source_name(&self, path: &[&str]) -> Option<String> {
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
                    runner: None,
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
}

/// `a/b` as `a.b`.
fn dotted(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(".")
}
