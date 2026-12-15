use colibri_syntax::{Diagnostic, FileId, Span};

use super::super::toml::{self, Entry, Table, ValueKind};
use super::validate::{
    bad_dir, bad_spec, bad_url, feature_name_problem, is_crate_name, is_name, normalize_dir,
};
use super::{
    Build, Dependency, Features, GitSource, GitSpec, Manifest, RustDependency, RustSource, Source,
};

/// Parses a manifest; every problem is a diagnostic in file `file`. The file is read through
/// [`toml::read_config`]: one with a credential in it is refused as a whole.
pub fn parse(file: FileId, text: &str) -> Result<Manifest, Vec<Diagnostic>> {
    from_tables(file, toml::read_config(file, text, "colibri.toml").tables)
}

/// The manifest that the tables of a `colibri.toml` read by [`toml::read_config`] mean.
pub fn from_tables(
    file: FileId,
    tables: Result<Vec<toml::Table>, Vec<Diagnostic>>,
) -> Result<Manifest, Vec<Diagnostic>> {
    let tables = tables?;
    let mut errors = Vec::new();
    let mut name = None;
    let mut ffi = false;
    let mut allow_ffi: Vec<(String, Span)> = Vec::new();
    let mut allow_rust: Vec<(String, Span)> = Vec::new();
    let mut dependencies: Vec<Dependency> = Vec::new();
    let mut rust_dependencies: Vec<RustDependency> = Vec::new();
    let mut features = Features::default();
    let mut build = Build::default();
    for table in &tables {
        let path: Vec<&str> = table.path.iter().map(String::as_str).collect();
        match path.as_slice() {
            [] => {
                if let Some(e) = table.entries.first() {
                    errors.push(Diagnostic::error(
                        format!("`{}` must be inside a table such as `[package]`", e.key),
                        e.key_span,
                    ));
                }
            }
            ["package"] => package(
                table,
                &mut name,
                &mut ffi,
                &mut allow_ffi,
                &mut allow_rust,
                &mut errors,
            ),
            ["rust-dependencies"] => {
                for entry in &table.entries {
                    rust_dependency(
                        &entry.key,
                        entry.key_span,
                        &entry.value,
                        &mut rust_dependencies,
                        &mut errors,
                    );
                }
            }
            ["rust-dependencies", dep] => {
                let value = toml::Value {
                    span: table.span,
                    kind: ValueKind::Table(table.entries.clone()),
                };
                rust_dependency(dep, table.span, &value, &mut rust_dependencies, &mut errors);
            }
            ["features"] => parse_features(table, &mut features, &mut errors),
            ["build"] => parse_build(table, &mut build, &mut errors),
            ["dependencies"] => {
                for entry in &table.entries {
                    dependency(
                        &entry.key,
                        entry.key_span,
                        &entry.value,
                        &mut dependencies,
                        &mut errors,
                    );
                }
            }
            ["dependencies", dep] => {
                // `[dependencies.foo]` with `path = ".."` under it.
                let value = toml::Value {
                    span: table.span,
                    kind: ValueKind::Table(table.entries.clone()),
                };
                dependency(dep, table.span, &value, &mut dependencies, &mut errors);
            }
            _ => errors.push(
                Diagnostic::error(
                    format!("unknown table `[{}]`", table.path.join(".")),
                    table.span,
                )
                .with_hint(
                    if table.path.first().map(String::as_str) == Some("dev-dependencies") {
                        "there are no dev dependencies: tests use the packages in `[dependencies]`".to_string()
                    } else {
                    match table.path.first().and_then(|name| {
                        crate::suggest::closest(
                            name,
                            ["package", "dependencies", "rust-dependencies", "features", "build"],
                        )
                    }) {
                        Some(near) => format!("did you mean `[{near}]`?"),
                        None => "`colibri.toml` has `[package]`, `[dependencies]`, `[rust-dependencies]`, `[features]` and `[build]`".to_string(),
                    }
                    },
                ),
            ),
        }
    }
    check_rust_clashes(&dependencies, &rust_dependencies, &mut errors);
    let Some((name, name_span)) = name else {
        if errors.is_empty() {
            errors.push(
                Diagnostic::error("`colibri.toml` has no package name", Span::new(file, 0, 0))
                    .with_hint("add a `[package]` table with `name = \"myapp\"`"),
            );
        }
        return Err(errors);
    };
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(Manifest {
        name,
        name_span,
        dependencies,
        ffi,
        allow_ffi_spans: allow_ffi.iter().map(|(_, s)| *s).collect(),
        allow_ffi: allow_ffi.into_iter().map(|(n, _)| n).collect(),
        rust_dependencies,
        allow_rust_spans: allow_rust.iter().map(|(_, s)| *s).collect(),
        allow_rust: allow_rust.into_iter().map(|(n, _)| n).collect(),
        features,
        build,
    })
}

fn parse_build(table: &Table, build: &mut Build, errors: &mut Vec<Diagnostic>) {
    for entry in &table.entries {
        match (entry.key.as_str(), &entry.value.kind) {
            ("assets", ValueKind::Array(items)) => {
                for item in items {
                    match &item.kind {
                        ValueKind::Str(text) => match super::super::assets::pattern_problem(text) {
                            None => build.assets.push((text.clone(), item.span)),
                            Some(problem) => errors.push(
                                Diagnostic::error(
                                    format!("`{text}` is not a valid asset pattern: {problem}"),
                                    item.span,
                                )
                                .with_hint(
                                    "write a path relative to the package folder, as in `\"data/\"` or `\"img/*.png\"`",
                                ),
                            ),
                        },
                        _ => errors.push(Diagnostic::error(
                            "`assets` lists patterns as strings",
                            item.span,
                        )),
                    }
                }
            }
            ("assets", _) => errors.push(
                Diagnostic::error("`assets` must be a list of patterns", entry.value.span)
                    .with_hint("write `assets = [\"data/\", \"img/logo.png\"]`"),
            ),
            ("runner", ValueKind::Str(text)) => match super::super::assets::path_problem(text) {
                None => build.runner = Some((text.clone(), entry.value.span)),
                Some(problem) => errors.push(
                    Diagnostic::error(
                        format!("`{text}` is not a valid runner path: {problem}"),
                        entry.value.span,
                    )
                    .with_hint(
                        "write a path relative to the package folder, as in `runner = \"runners/host.so\"`",
                    ),
                ),
            },
            ("runner", _) => errors.push(
                Diagnostic::error("`runner` must be a path as text", entry.value.span)
                    .with_hint("write `runner = \"runners/host.so\"`"),
            ),
            (other, _) => errors.push(
                Diagnostic::error(
                    format!("unknown key `{other}` in `[build]`"),
                    entry.key_span,
                )
                .with_hint("the keys are `assets` and `runner`"),
            ),
        }
    }
}

fn parse_features(table: &Table, features: &mut Features, errors: &mut Vec<Diagnostic>) {
    let names = |value: &toml::Value, errors: &mut Vec<Diagnostic>| -> Option<Vec<String>> {
        let ValueKind::Array(items) = &value.kind else {
            errors.push(
                Diagnostic::error(
                    "a feature is a list of the features it turns on",
                    value.span,
                )
                .with_hint("write `audio = []` or `net = [\"audio\"]`"),
            );
            return None;
        };
        let mut out = Vec::new();
        for item in items {
            match &item.kind {
                ValueKind::Str(n) => out.push(n.clone()),
                _ => errors.push(Diagnostic::error(
                    "a feature list holds feature names as strings",
                    item.span,
                )),
            }
        }
        Some(out)
    };
    let mut default: Option<(Vec<String>, Vec<Span>)> = None;
    for entry in &table.entries {
        if entry.key == "default" {
            if let Some(list) = names(&entry.value, errors) {
                let spans = match &entry.value.kind {
                    ValueKind::Array(items) => items.iter().map(|i| i.span).collect(),
                    _ => Vec::new(),
                };
                default = Some((list, spans));
            }
            continue;
        }
        if let Some((message, hint)) = feature_name_problem(&entry.key) {
            errors.push(Diagnostic::error(message, entry.key_span).with_hint(hint));
            continue;
        }
        if features.has(&entry.key) {
            errors.push(Diagnostic::error(
                format!("the feature `{}` is listed more than once", entry.key),
                entry.key_span,
            ));
            continue;
        }
        if let Some(list) = names(&entry.value, errors) {
            features.declared.push((entry.key.clone(), list));
        }
    }
    // Everything a list names must be declared.
    let spans_of = |entry_key: &str| -> Vec<Span> {
        table
            .entries
            .iter()
            .find(|e| e.key == entry_key)
            .and_then(|e| match &e.value.kind {
                ValueKind::Array(items) => Some(items.iter().map(|i| i.span).collect()),
                _ => None,
            })
            .unwrap_or_default()
    };
    let mut check = |owner: &str, list: &[String]| {
        let spans = spans_of(owner);
        for (i, name) in list.iter().enumerate() {
            if !features.has(name) {
                let known: Vec<&str> = features.declared.iter().map(|(n, _)| n.as_str()).collect();
                let span = spans.get(i).copied().unwrap_or(table.span);
                errors.push(
                    Diagnostic::error(format!("`{name}` is not a declared feature"), span)
                        .with_hint(if known.is_empty() {
                            "declare it as a key of `[features]`: `name = []`".to_string()
                        } else {
                            format!("the declared features are: {}", known.join(", "))
                        }),
                );
            }
        }
    };
    for (owner, list) in features.declared.clone() {
        check(&owner, &list);
    }
    if let Some((list, _)) = &default {
        check("default", list);
        features.default = list.clone();
    }
}

fn package(
    table: &Table,
    name: &mut Option<(String, Span)>,
    ffi: &mut bool,
    allow_ffi: &mut Vec<(String, Span)>,
    allow_rust: &mut Vec<(String, Span)>,
    errors: &mut Vec<Diagnostic>,
) {
    for entry in &table.entries {
        match (entry.key.as_str(), &entry.value.kind) {
            ("name", ValueKind::Str(s)) => {
                if !is_name(s) {
                    errors.push(
                        Diagnostic::error(
                            format!("`{s}` is not a valid package name"),
                            entry.value.span,
                        )
                        .with_hint("use letters, digits and `_`, starting with a letter or `_`, and not a keyword"),
                    );
                }
                *name = Some((s.clone(), entry.value.span));
            }
            ("name", _) => errors.push(Diagnostic::error(
                "the package `name` must be a string",
                entry.value.span,
            )),
            ("ffi", ValueKind::Bool(b)) => *ffi = *b,
            ("ffi", _) => errors.push(
                Diagnostic::error("`ffi` must be `true` or `false`", entry.value.span)
                    .with_hint("write `ffi = true` to let the package contain `extern` blocks"),
            ),
            ("allow-ffi", ValueKind::Array(items)) => {
                for item in items {
                    match &item.kind {
                        ValueKind::Str(n) if is_name(n) => allow_ffi.push((n.clone(), item.span)),
                        _ => errors.push(
                            Diagnostic::error("`allow-ffi` lists package names", item.span)
                                .with_hint(
                                    "write `allow-ffi = [\"name\"]`: the name `import` uses",
                                ),
                        ),
                    }
                }
            }
            ("allow-ffi", _) => errors.push(
                Diagnostic::error(
                    "`allow-ffi` must be a list of package names",
                    entry.value.span,
                )
                .with_hint("write `allow-ffi = [\"name\"]`"),
            ),
            ("allow-rust", ValueKind::Array(items)) => {
                for item in items {
                    match &item.kind {
                        ValueKind::Str(n) if is_name(n) => allow_rust.push((n.clone(), item.span)),
                        _ => errors.push(
                            Diagnostic::error("`allow-rust` lists package names", item.span)
                                .with_hint(
                                    "write `allow-rust = [\"name\"]`: the name `import` uses",
                                ),
                        ),
                    }
                }
            }
            ("allow-rust", _) => errors.push(
                Diagnostic::error(
                    "`allow-rust` must be a list of package names",
                    entry.value.span,
                )
                .with_hint("write `allow-rust = [\"name\"]`"),
            ),
            (other, _) => errors.push(
                Diagnostic::error(
                    format!("unknown key `{other}` in `[package]`"),
                    entry.key_span,
                )
                .with_hint(match other {
                    "version" | "edition" | "authors" | "description" | "license" => {
                        format!("a package has no `{other}` key: the keys are `name`, `ffi`, `allow-ffi` and `allow-rust`; a dependency is picked by `path`, or by `git` with `rev`, `tag` or `branch`")
                    }
                    _ => match crate::suggest::closest(
                        other,
                        ["name", "ffi", "allow-ffi", "allow-rust"],
                    ) {
                        Some(near) => format!("did you mean `{near}`?"),
                        None => "the keys are `name`, `ffi`, `allow-ffi` and `allow-rust`".to_string(),
                    },
                }),
            ),
        }
    }
}

fn dependency(
    name: &str,
    name_span: Span,
    value: &toml::Value,
    out: &mut Vec<Dependency>,
    errors: &mut Vec<Diagnostic>,
) {
    if !is_name(name) {
        errors.push(
            Diagnostic::error(
                format!("`{name}` is not a valid dependency name"),
                name_span,
            )
            .with_hint("it is the name `import` uses: letters, digits and `_`, not a keyword"),
        );
        return;
    }
    if let Some(prev) = out.iter().find(|d| d.name == name) {
        errors.push(
            Diagnostic::error(
                format!("the dependency `{name}` is listed more than once"),
                name_span,
            )
            .with_label(prev.name_span, "first listed here"),
        );
        return;
    }
    let entries: &[Entry] = match &value.kind {
        ValueKind::Table(entries) => entries,
        ValueKind::Str(_) | ValueKind::Bool(_) | ValueKind::Array(_) => {
            errors.push(
                Diagnostic::error(
                    format!("the dependency `{name}` must say where it is"),
                    value.span,
                )
                .with_hint(format!("write `{name} = {{ path = \"../{name}\" }}`")),
            );
            return;
        }
    };
    let before = errors.len();
    let mut path: Option<(String, Span)> = None;
    let mut git: Option<(String, Span)> = None;
    let mut dir: Option<(String, Span, Span)> = None;
    let mut specs: Vec<(&'static str, String, Span, Span)> = Vec::new();
    let mut features: Vec<(String, Span)> = Vec::new();
    let mut default_features = true;
    for entry in entries {
        let vspan = entry.value.span;
        match (entry.key.as_str(), &entry.value.kind) {
            ("path", ValueKind::Str(p)) => path = Some((p.clone(), vspan)),
            ("path", _) => errors.push(Diagnostic::error("`path` must be a string", vspan)),
            ("git", ValueKind::Str(u)) => git = Some((u.clone(), vspan)),
            ("git", _) => errors.push(
                Diagnostic::error("`git` must be a string", vspan)
                    .with_hint("write `git = \"https://example.com/name.git\"`"),
            ),
            ("dir", ValueKind::Str(d)) => dir = Some((d.clone(), entry.key_span, vspan)),
            ("dir", _) => errors.push(
                Diagnostic::error("`dir` must be a string", vspan)
                    .with_hint("write `dir = \"packages/name\"`"),
            ),
            (key @ ("rev" | "tag" | "branch"), ValueKind::Str(v)) => {
                let key = match key {
                    "rev" => "rev",
                    "tag" => "tag",
                    _ => "branch",
                };
                specs.push((key, v.clone(), entry.key_span, vspan));
            }
            ("rev" | "tag" | "branch", _) => errors.push(Diagnostic::error(
                format!("`{}` must be a string", entry.key),
                vspan,
            )),
            ("features", ValueKind::Array(items)) => {
                for item in items {
                    match &item.kind {
                        ValueKind::Str(f) => {
                            if let Some((message, hint)) = feature_name_problem(f) {
                                errors.push(Diagnostic::error(message, item.span).with_hint(hint));
                            } else if !features.iter().any(|(n, _)| n == f) {
                                features.push((f.clone(), item.span));
                            }
                        }
                        _ => errors.push(
                            Diagnostic::error("`features` lists feature names", item.span)
                                .with_hint("write `features = [\"fast\"]`"),
                        ),
                    }
                }
            }
            ("features", _) => errors.push(
                Diagnostic::error("`features` must be a list of feature names", vspan)
                    .with_hint("write `features = [\"fast\"]`"),
            ),
            ("default-features", ValueKind::Bool(b)) => default_features = *b,
            ("default-features", _) => errors.push(
                Diagnostic::error("`default-features` must be `true` or `false`", vspan)
                    .with_hint("write `default-features = false` to leave the dependency's default features off"),
            ),
            ("version" | "registry", _) => errors.push(
                Diagnostic::error(
                    format!(
                        "registry dependencies are not supported yet (`{}` in `{name}`)",
                        entry.key
                    ),
                    entry.key_span,
                )
                .with_hint("use a git repository or a local folder: `{ git = \"..\" }` or `{ path = \"../name\" }`"),
            ),
            (other, _) => errors.push(
                Diagnostic::error(
                    format!("unknown key `{other}` in the dependency `{name}`"),
                    entry.key_span,
                )
                .with_hint("a dependency has `path`, or `git` with `rev`, `tag` or `branch` and perhaps `dir`, and may have `features` and `default-features`"),
            ),
        }
    }
    if let [first, second, ..] = specs.as_slice() {
        errors.push(
            Diagnostic::error(
                format!(
                    "the dependency `{name}` says both `{}` and `{}`: use only one of `rev`, `tag` and `branch`",
                    first.0, second.0
                ),
                second.2,
            )
            .with_label(first.2, "first given here"),
        );
    }
    if let (Some((_, path_span)), Some((_, git_span))) = (&path, &git) {
        errors.push(
            Diagnostic::error(
                format!("the dependency `{name}` has both `path` and `git`"),
                *git_span,
            )
            .with_label(*path_span, "`path` is here")
            .with_hint("a dependency is either a local folder or a git repository"),
        );
    }
    if git.is_none()
        && let Some((_, key_span, _)) = &dir
    {
        errors.push(
            Diagnostic::error(
                format!("`dir` in the dependency `{name}` only goes with `git`"),
                *key_span,
            )
            .with_hint(if path.is_some() {
                "a `path` is already a folder: write the whole path in it"
            } else {
                "`dir` is a folder of the git repository"
            }),
        );
    }
    if git.is_none() && path.is_some() {
        for (key, _, key_span, _) in &specs {
            errors.push(
                Diagnostic::error(
                    format!("`{key}` in the dependency `{name}` only goes with `git`"),
                    *key_span,
                )
                .with_hint("a local folder has no revision"),
            );
        }
    } else if git.is_none()
        && let Some((key, _, key_span, _)) = specs.first()
    {
        errors.push(
            Diagnostic::error(
                format!("`{key}` in the dependency `{name}` needs a `git` url"),
                *key_span,
            )
            .with_hint(format!(
                "write `{name} = {{ git = \"<url>\", {key} = \"..\" }}`"
            )),
        );
    }
    if errors.len() > before {
        return;
    }
    match (path, git) {
        (Some((path, path_span)), None) => out.push(Dependency {
            name: name.to_string(),
            name_span,
            source: Source::Path { path, path_span },
            features,
            default_features,
        }),
        (None, Some((url, url_span))) => {
            if let Some(why) = super::super::git::userinfo_problem(&url) {
                errors.push(
                    Diagnostic::error(
                        format!("the url of the dependency `{name}` has credentials in it: {why}"),
                        url_span,
                    )
                    .with_hint(
                        "keep credentials out of `colibri.toml` (it is shared and copied into `colibri.lock`): use a git credential helper (`git config --global credential.helper`) or an ssh key",
                    ),
                );
                return;
            }
            if let Some(d) = bad_url(&url, url_span) {
                errors.push(d);
                return;
            }
            let url = super::super::git::lower_scheme(&url);
            let spec = match specs.pop() {
                None => GitSpec::DefaultBranch,
                Some((key, value, _, vspan)) => {
                    if let Some(d) = bad_spec(key, &value, vspan) {
                        errors.push(d);
                        return;
                    }
                    match key {
                        "rev" => GitSpec::Rev(value),
                        "tag" => GitSpec::Tag(value),
                        _ => GitSpec::Branch(value),
                    }
                }
            };
            let dir = match dir {
                None => None,
                Some((d, _, vspan)) => match bad_dir(&d, vspan) {
                    Some(diag) => {
                        errors.push(diag);
                        return;
                    }
                    None => Some(normalize_dir(&d)),
                },
            };
            out.push(Dependency {
                name: name.to_string(),
                name_span,
                source: Source::Git(GitSource {
                    url,
                    url_span,
                    spec,
                    dir,
                }),
                features,
                default_features,
            });
        }
        _ => errors.push(
            Diagnostic::error(
                format!("the dependency `{name}` has no `path` or `git`"),
                value.span,
            )
            .with_hint(format!(
                "write `{name} = {{ path = \"../{name}\" }}` or `{name} = {{ git = \"<url>\" }}`"
            )),
        ),
    }
}

fn rust_dependency(
    name: &str,
    name_span: Span,
    value: &toml::Value,
    out: &mut Vec<RustDependency>,
    errors: &mut Vec<Diagnostic>,
) {
    if !is_name(name) {
        errors.push(
            Diagnostic::error(
                format!("`{name}` is not a valid name for a Rust dependency"),
                name_span,
            )
            .with_hint(
                "the key is the module name `import` uses: letters, digits and `_`, not a keyword",
            ),
        );
        return;
    }
    if let Some(prev) = out.iter().find(|d| d.name == name) {
        errors.push(
            Diagnostic::error(
                format!("the Rust dependency `{name}` is listed more than once"),
                name_span,
            )
            .with_label(prev.span, "first listed here"),
        );
        return;
    }
    let ValueKind::Table(entries) = &value.kind else {
        errors.push(
            Diagnostic::error(
                format!("the Rust dependency `{name}` must say where the crate is"),
                value.span,
            )
            .with_hint(format!(
                "write `{name} = {{ path = \"native/\" }}`, `{{ binding = \"crate\", version = \"0.1\" }}` or `{{ git = \"<url>\", crate = \"crate\" }}`"
            )),
        );
        return;
    };
    let before = errors.len();
    let string = |key: &str, vspan: Span, errors: &mut Vec<Diagnostic>, v: &str| {
        let empty = v.trim().is_empty();
        if empty {
            errors.push(Diagnostic::error(format!("`{key}` is empty"), vspan));
        }
        (!empty).then(|| (v.to_string(), vspan))
    };
    let mut binding: Option<(String, Span)> = None;
    let mut version: Option<(String, Span)> = None;
    let mut path: Option<(String, Span)> = None;
    let mut git: Option<(String, Span)> = None;
    let mut crate_name: Option<(String, Span)> = None;
    let mut specs: Vec<(&'static str, String, Span, Span)> = Vec::new();
    let mut features: Vec<(String, Span)> = Vec::new();
    let mut default_features = true;
    // The keys that choose a source, in the order written, for the "more than one" message.
    let mut sources: Vec<(&'static str, Span)> = Vec::new();
    for entry in entries {
        let vspan = entry.value.span;
        let kspan = entry.key_span;
        match (entry.key.as_str(), &entry.value.kind) {
            ("binding", ValueKind::Str(v)) => {
                sources.push(("binding", kspan));
                binding = string("binding", vspan, errors, v);
            }
            ("path", ValueKind::Str(v)) => {
                sources.push(("path", kspan));
                path = string("path", vspan, errors, v);
            }
            ("git", ValueKind::Str(v)) => {
                sources.push(("git", kspan));
                git = string("git", vspan, errors, v);
            }
            ("version", ValueKind::Str(v)) => version = string("version", vspan, errors, v),
            ("crate", ValueKind::Str(v)) => crate_name = string("crate", vspan, errors, v),
            (key @ ("binding" | "path" | "git" | "version" | "crate"), _) => errors
                .push(Diagnostic::error(format!("`{key}` must be a string"), vspan)),
            (key @ ("rev" | "tag" | "branch"), ValueKind::Str(v)) => {
                let key = match key {
                    "rev" => "rev",
                    "tag" => "tag",
                    _ => "branch",
                };
                specs.push((key, v.clone(), kspan, vspan));
            }
            ("rev" | "tag" | "branch", _) => errors.push(Diagnostic::error(
                format!("`{}` must be a string", entry.key),
                vspan,
            )),
            ("features", ValueKind::Array(items)) => {
                for item in items {
                    match &item.kind {
                        // Cargo's feature names, not Colibri's: any non-empty text.
                        ValueKind::Str(f) if !f.is_empty() => {
                            if !features.iter().any(|(n, _)| n == f) {
                                features.push((f.clone(), item.span));
                            }
                        }
                        _ => errors.push(
                            Diagnostic::error("`features` lists feature names", item.span)
                                .with_hint("write `features = [\"serde\"]`"),
                        ),
                    }
                }
            }
            ("features", _) => errors.push(
                Diagnostic::error("`features` must be a list of feature names", vspan)
                    .with_hint("write `features = [\"serde\"]`"),
            ),
            ("default-features", ValueKind::Bool(b)) => default_features = *b,
            ("default-features", _) => errors.push(
                Diagnostic::error("`default-features` must be `true` or `false`", vspan)
                    .with_hint("write `default-features = false` to leave the crate's default features off"),
            ),
            (other, _) => errors.push(
                Diagnostic::error(
                    format!("unknown key `{other}` in the Rust dependency `{name}`"),
                    kspan,
                )
                .with_hint("a Rust dependency is `binding` with `version`, or `path`, or `git` with `crate` and optionally `rev`, `tag` or `branch`; it may have `features` and `default-features`"),
            ),
        }
    }
    if let [first, second, ..] = sources.as_slice() {
        errors.push(
            Diagnostic::error(
                format!(
                    "the Rust dependency `{name}` says both `{}` and `{}`: use only one of `binding`, `path` and `git`",
                    first.0, second.0
                ),
                second.1,
            )
            .with_label(first.1, "first given here"),
        );
    } else if sources.is_empty() && errors.len() == before {
        errors.push(
            Diagnostic::error(
                format!("the Rust dependency `{name}` has no `binding`, `path` or `git`"),
                value.span,
            )
            .with_hint(format!(
                "write `{name} = {{ path = \"native/\" }}`, `{{ binding = \"crate\", version = \"0.1\" }}` or `{{ git = \"<url>\", crate = \"crate\" }}`"
            )),
        );
    }
    let key_span = |key: &str| {
        entries
            .iter()
            .find(|e| e.key == key)
            .map_or(value.span, |e| e.key_span)
    };
    if let [first, second, ..] = specs.as_slice() {
        errors.push(
            Diagnostic::error(
                format!(
                    "the Rust dependency `{name}` says both `{}` and `{}`: use only one of `rev`, `tag` and `branch`",
                    first.0, second.0
                ),
                second.2,
            )
            .with_label(first.2, "first given here"),
        );
    }
    if git.is_none() {
        if let Some((key, _, kspan, _)) = specs.first() {
            errors.push(
                Diagnostic::error(
                    format!("`{key}` in the Rust dependency `{name}` only goes with `git`"),
                    *kspan,
                )
                .with_hint("a crate from the registry or a folder has no revision here"),
            );
        }
        if crate_name.is_some() {
            errors.push(
                Diagnostic::error(
                    format!("`crate` in the Rust dependency `{name}` only goes with `git`"),
                    key_span("crate"),
                )
                .with_hint("`binding` already names the crate"),
            );
        }
    }
    if binding.is_none() && version.is_some() {
        errors.push(
            Diagnostic::error(
                format!("`version` in the Rust dependency `{name}` only goes with `binding`"),
                key_span("version"),
            )
            .with_hint("a `path` crate has its version in its own `Cargo.toml`"),
        );
    }
    if binding.is_some() && version.is_none() {
        errors.push(
            Diagnostic::error(
                format!("the Rust dependency `{name}` has `binding` but no `version`"),
                key_span("binding"),
            )
            .with_hint(format!(
                "write `{name} = {{ binding = \"{}\", version = \"0.1\" }}`",
                binding.as_ref().map_or("crate", |(b, _)| b.as_str())
            )),
        );
    }
    if git.is_some() && crate_name.is_none() {
        errors.push(
            Diagnostic::error(
                format!("the Rust dependency `{name}` has `git` but no `crate`"),
                key_span("git"),
            )
            .with_hint(
                "`crate` names the package inside the repository: `crate = \"colibri-rapier\"`",
            ),
        );
    }
    for (key, found) in [("binding", &binding), ("crate", &crate_name)] {
        if let Some((n, span)) = found
            && !is_crate_name(n)
        {
            errors.push(
                Diagnostic::error(format!("`{n}` is not a crate name"), *span).with_hint(format!(
                    "`{key}` is a Cargo package name: letters, digits, `-` and `_`"
                )),
            );
        }
    }
    if errors.len() > before {
        return;
    }
    let source = match (binding, version, path, git, crate_name) {
        (Some((crate_name, _)), Some((version, _)), None, None, None) => RustSource::Binding {
            crate_name,
            version,
        },
        (None, None, Some((path, _)), None, None) => RustSource::Path { path },
        (None, None, None, Some((url, url_span)), Some((crate_name, _))) => {
            if let Some(why) = super::super::git::userinfo_problem(&url) {
                errors.push(
                    Diagnostic::error(
                        format!(
                            "the url of the Rust dependency `{name}` has credentials in it: {why}"
                        ),
                        url_span,
                    )
                    .with_hint(
                        "keep credentials out of `colibri.toml`: use a git credential helper or an ssh key",
                    ),
                );
                return;
            }
            if let Some(d) = bad_url(&url, url_span) {
                errors.push(d);
                return;
            }
            let spec = match specs.pop() {
                None => GitSpec::DefaultBranch,
                Some((key, value, _, vspan)) => {
                    if let Some(d) = bad_spec(key, &value, vspan) {
                        errors.push(d);
                        return;
                    }
                    match key {
                        "rev" => GitSpec::Rev(value),
                        "tag" => GitSpec::Tag(value),
                        _ => GitSpec::Branch(value),
                    }
                }
            };
            RustSource::Git {
                url: super::super::git::lower_scheme(&url),
                spec,
                crate_name,
            }
        }
        // Every other combination was reported above.
        _ => return,
    };
    out.push(RustDependency {
        name: name.to_string(),
        span: name_span,
        source,
        features,
        default_features,
    });
}

/// The rules between tables: a Rust dependency's key may not be a `[dependencies]` key (both are
/// names for `import`), and one crate may not be listed under two keys (it would be
/// registered twice).
fn check_rust_clashes(
    dependencies: &[Dependency],
    rust: &[RustDependency],
    errors: &mut Vec<Diagnostic>,
) {
    for (i, r) in rust.iter().enumerate() {
        if let Some(d) = dependencies.iter().find(|d| d.name == r.name) {
            errors.push(
                Diagnostic::error(
                    format!(
                        "`{}` is both a dependency and a Rust dependency: one name cannot be imported two ways",
                        r.name
                    ),
                    r.span,
                )
                .with_label(d.name_span, "listed in `[dependencies]` here")
                .with_hint("rename one of them: the key of a Rust dependency is its module name"),
            );
        }
        let id = r.source.identity(None);
        if let Some(first) = rust[..i].iter().find(|o| o.source.identity(None) == id) {
            errors.push(
                Diagnostic::error(
                    format!(
                        "the Rust dependency `{}` is the same crate as `{}`",
                        r.name, first.name
                    ),
                    r.span,
                )
                .with_label(first.span, "first listed here")
                .with_hint("a crate registers one module: list it once, under the name `import` should use"),
            );
        }
    }
}
