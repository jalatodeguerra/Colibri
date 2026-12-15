//! `colibri.toml` (ARCHITECTURE §11.6): the package name and local-path dependencies.

mod parse;
mod validate;

use colibri_syntax::Span;

pub use parse::{from_tables, parse};
#[cfg(test)]
use validate::valid_ref_name;
pub use validate::{classify_url, feature_name_problem, is_name};
pub(super) use validate::{is_absolute_path, percent_decode};

/// A dependency listed in `[dependencies]`.
#[derive(Clone, Debug, PartialEq)]
pub struct Dependency {
    /// The name `import` uses.
    pub name: String,
    pub name_span: Span,
    pub source: Source,
    /// `features = ["a", "b"]`: the features of the dependency this package asks for, with the
    /// place of each name (DESIGN §3.6).
    pub features: Vec<(String, Span)>,
    /// `default-features = false` turns off the dependency's `default` list (for this
    /// dependent; another one may still ask for it).
    pub default_features: bool,
}

/// A crate listed in `[rust-dependencies]` (DESIGN §15.5): a Rust crate that registers a binding
/// module, built into the project's runner. Nothing here calls cargo: the key is the module name
/// (`import native`), and `<key>.cbi` next to the manifest is what `colibri check` reads.
#[derive(Clone, Debug, PartialEq)]
pub struct RustDependency {
    /// The key: the name `import` uses and the module name of the `.cbi` header.
    pub name: String,
    /// Where the key is written.
    pub span: Span,
    pub source: RustSource,
    /// `features = [..]`, passed to cargo, with the place of each name.
    pub features: Vec<(String, Span)>,
    /// `default-features = false` is passed to cargo.
    pub default_features: bool,
}

/// Where the crate of a [`RustDependency`] comes from.
#[derive(Clone, Debug, PartialEq)]
pub enum RustSource {
    /// `{ binding = "colibri-rapier", version = "0.1" }`: a crate of the registry.
    Binding { crate_name: String, version: String },
    /// `{ path = "native/" }`: a crate in the project (its package name is read from its
    /// `Cargo.toml` when the runner is made, not here).
    Path { path: String },
    /// `{ git = "https://..", rev = "..", crate = "x" }`.
    Git {
        url: String,
        spec: GitSpec,
        crate_name: String,
    },
}

impl RustSource {
    /// A text that is equal for two sources that name one crate. A git url is compared without
    /// a trailing `/` or `.git`. A path is compared by where it points: in the manifest's
    /// folder `dir` when given (so two packages' `native/` differ), else as written.
    pub(super) fn identity(&self, dir: Option<&std::path::Path>) -> String {
        match self {
            RustSource::Binding { crate_name, .. } => format!("crate {crate_name}"),
            RustSource::Git {
                crate_name, url, ..
            } => {
                let url = url.trim_end_matches('/');
                let url = url.strip_suffix(".git").unwrap_or(url);
                let url = url.trim_end_matches('/');
                format!("git {url} crate {crate_name}")
            }
            RustSource::Path { path } => {
                let trimmed = path.trim_end_matches(['/', '\\']);
                let trimmed = trimmed.strip_prefix("./").unwrap_or(trimmed);
                match dir {
                    Some(dir) => format!(
                        "path {}",
                        super::fs::normalize(&dir.join(trimmed))
                            .to_string_lossy()
                            .replace('\\', "/")
                    ),
                    None => format!("path {trimmed}"),
                }
            }
        }
    }
}

/// Where a dependency comes from.
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    /// A folder, as written (relative to the manifest's folder).
    Path { path: String, path_span: Span },
    /// A git repository; its checkout is found through `colibri.lock` (ARCHITECTURE §11.6b).
    Git(GitSource),
}

/// `{ git = "<url>", rev = ".." }` (or `tag`, or `branch`, or none of them).
#[derive(Clone, Debug, PartialEq)]
pub struct GitSource {
    /// The URL as written; anything `git clone` takes, except a relative path.
    pub url: String,
    pub url_span: Span,
    pub spec: GitSpec,
    /// `dir = "packages/sqlite"`: the package is that folder of the repository, not its root.
    /// Relative to the repository root, `/` separated, normalised (see [`validate::bad_dir`]).
    pub dir: Option<String>,
}

/// Which commit of the repository a git dependency wants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitSpec {
    /// The head of the remote's default branch.
    DefaultBranch,
    /// A commit, by (a prefix of) its hash.
    Rev(String),
    Tag(String),
    Branch(String),
}

impl GitSpec {
    /// The manifest key that says it, and its value (`None` for the default branch).
    pub fn key_value(&self) -> Option<(&'static str, &str)> {
        match self {
            GitSpec::DefaultBranch => None,
            GitSpec::Rev(v) => Some(("rev", v)),
            GitSpec::Tag(v) => Some(("tag", v)),
            GitSpec::Branch(v) => Some(("branch", v)),
        }
    }

    /// How a message names it: `rev abc1234`, `the default branch`.
    pub fn describe(&self) -> String {
        match self.key_value() {
            None => "the default branch".to_string(),
            Some((key, value)) => format!("{key} `{value}`"),
        }
    }
}

/// What `colibri.toml` says.
#[derive(Clone, Debug, PartialEq)]
pub struct Manifest {
    pub name: String,
    pub name_span: Span,
    pub dependencies: Vec<Dependency>,
    /// `ffi = true` in `[package]`: the package may contain `extern` blocks (DESIGN §15.3).
    pub ffi: bool,
    /// `allow-ffi = ["name"]` in `[package]`: the git dependencies (direct or transitive) that
    /// may declare `ffi = true`. Only the root package's list counts (DESIGN §15.3).
    pub allow_ffi: Vec<String>,
    /// Where each name of `allow_ffi` is written.
    pub allow_ffi_spans: Vec<Span>,
    /// `[rust-dependencies]`: the Rust crates that provide binding modules (DESIGN §15.5).
    pub rust_dependencies: Vec<RustDependency>,
    /// `allow-rust = ["name"]` in `[package]`: the git dependencies that may declare
    /// `[rust-dependencies]`. Only the root package's list counts.
    pub allow_rust: Vec<String>,
    /// Where each name of `allow_rust` is written.
    pub allow_rust_spans: Vec<Span>,
    /// `[features]`: the feature flags `@when(name)` can test (DESIGN §3.6).
    pub features: Features,
    /// `[build]`: what `colibri build` adds to the program.
    pub build: Build,
}

/// The `[build]` table of `colibri.toml`:
///
/// ```toml
/// [build]
/// assets = ["data/", "img/*.png"]   # the files `import assets` can read, see [`super::assets`]
/// runner = "runners/host.so"        # the runner `colibri build` copies, relative to this folder
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Build {
    /// The patterns of `assets`, as written, with the place of each.
    pub assets: Vec<(String, Span)>,
    /// `runner`: the file `colibri build` copies as the runner (an executable, or with `--lib` a
    /// shared library), a path relative to the package folder, as written, with its place. Any
    /// package of the program may set it; which one counts is decided by `colibri build`.
    pub runner: Option<(String, Span)>,
}

/// The `[features]` table of `colibri.toml`:
///
/// ```toml
/// [features]
/// default = ["audio"]   # on unless the build says `--no-default-features`
/// audio = []            # a feature; the list holds the features it turns on too
/// net = ["audio"]
/// ```
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Features {
    /// Every declared feature with the features it turns on, in the order written.
    pub declared: Vec<(String, Vec<String>)>,
    /// The `default` list: the features that are on unless the build turns the defaults off.
    pub default: Vec<String>,
}

impl Features {
    /// Whether the package declares a feature called `name`.
    pub fn has(&self, name: &str) -> bool {
        self.declared.iter().any(|(n, _)| n == name)
    }

    /// The features that are on when the build asks for `requested` (and, unless
    /// `no_defaults`, the `default` list), each with everything it turns on.
    pub fn enabled(&self, requested: &[String], no_defaults: bool) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut todo: Vec<String> = requested.to_vec();
        if !no_defaults {
            todo.extend(self.default.iter().cloned());
        }
        while let Some(name) = todo.pop() {
            if out.contains(&name) {
                continue;
            }
            if let Some((_, more)) = self.declared.iter().find(|(n, _)| *n == name) {
                todo.extend(more.iter().cloned());
            }
            out.push(name);
        }
        out.sort();
        out
    }
}

/// Where a repository url leads: to somewhere on the network, or to a folder of this machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UrlKind {
    /// `https://`, `ssh://` or `user@host:path`.
    Remote,
    /// `file://` or an absolute path.
    Local,
}

#[cfg(test)]
mod tests;
