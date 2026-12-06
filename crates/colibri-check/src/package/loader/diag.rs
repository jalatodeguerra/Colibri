//! Diagnostic builders and reporting helpers for package loading.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use colibri_syntax::ast::{ItemKind, TopLevel};
use colibri_syntax::{Diagnostic, Span};

use super::Loader;
use crate::package::fs::SourceFs;
use crate::package::{
    BUILT_IN_NAMESPACES, ImportTarget, MISSING_STD_HINTS, SOURCE_EXT, WEB_OS, WEB_UNAVAILABLE_STD,
};

impl<'a> Loader<'a> {
    /// A name in the root package's `allow-rust` that is no dependency allows nothing.
    pub(super) fn warn_unknown_allow_rust(&mut self) {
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
    pub(super) fn warn_unknown_allow_ffi(&mut self) {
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
    pub(super) fn report_clash(&mut self, t: usize, span: Span) {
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

    pub(super) fn report_missing(&mut self, tree: usize, names: &[&str], span: Span) {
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

    /// Import cycles between modules of different packages are an error (DESIGN §13).
    pub(super) fn report_package_cycles(&mut self) {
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

/// The error for a path dependency of a package from git that is not inside its repository.
pub(super) fn leaves_repository_diagnostic(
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

pub(super) fn display_dir(fs: &dyn SourceFs, dir: &Path) -> String {
    if dir.as_os_str().is_empty() {
        ".".to_string()
    } else {
        fs.display_name(dir)
    }
}
