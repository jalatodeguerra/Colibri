use std::path::{Path, PathBuf};

use colibri_syntax::{FileId, SourceMap, Span};

use super::*;
use crate::package::cfg::BuildCfg;
use crate::package::fs::{MemoryFs, SourceFs};
use crate::package::{ImportTarget, Loaded};

fn load_mem(files: &[(&str, &str)], host: &[&str]) -> (Loaded, SourceMap) {
    let mut fs = MemoryFs::new();
    for (p, t) in files {
        fs.insert(p, *t);
    }
    let mut sources = SourceMap::new();
    let host: Vec<String> = host.iter().map(|s| s.to_string()).collect();
    let loaded = load(&fs, &mut sources, Entry::File(Path::new(files[0].0)), &host).expect("loads");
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
        let err = load(&fs, &mut sources, Entry::File(Path::new(name)), &[]).expect_err("refused");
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

#[test]
fn the_packages_that_name_a_runner_are_found_from_the_manifests_alone() {
    use crate::package::fs::RecordingFs;
    let mut fs = MemoryFs::new();
    fs.insert(
        "p/colibri.toml",
        "[package]\nname = \"app\"\n[dependencies]\na = { path = \"../a\" }\nb = { path = \"../b\" }\n",
    );
    fs.insert("p/main.colibri", "this is not a program");
    fs.insert(
        "a/colibri.toml",
        "[package]\nname = \"a\"\n[build]\nrunner = \"r/a.so\"\n[dependencies]\nc = { path = \"../c\" }\n",
    );
    fs.insert("a/lib.colibri", "pub fn f() {");
    fs.insert("b/colibri.toml", "[package]\nname = \"b\"\n");
    fs.insert("b/lib.colibri", "pub fn f() {");
    fs.insert(
        "c/colibri.toml",
        "[package]\nname = \"c\"\n[build]\nrunner = \"c.so\"\n",
    );
    fs.insert("c/lib.colibri", "pub fn f() {");
    let recording = RecordingFs::new(&fs);
    let found = declared_runners(&recording, Path::new("p"), BuildCfg::default()).unwrap();
    let who: Vec<(&str, &str, bool)> = found
        .iter()
        .map(|d| (d.package.as_str(), d.path.as_str(), d.root))
        .collect();
    // A dependency of a dependency counts; a package with no key does not; no source is read.
    assert_eq!(who, [("a", "r/a.so", false), ("c", "c.so", false)]);
    assert_eq!(found[0].dir, Path::new("a"));
    assert!(!found[0].from_git);
    let read: Vec<String> = recording
        .into_files()
        .iter()
        .map(|r| r.path.to_string_lossy().replace('\\', "/"))
        .collect();
    assert!(read.iter().all(|p| p.ends_with("colibri.toml")), "{read:?}");
    // The root's own key is marked as the root's.
    fs.insert(
        "p/colibri.toml",
        "[package]\nname = \"app\"\n[build]\nrunner = \"mine.so\"\n",
    );
    let found = declared_runners(&fs, Path::new("p"), BuildCfg::default()).unwrap();
    assert_eq!(found.len(), 1);
    assert!(found[0].root && found[0].package == "app" && found[0].path == "mine.so");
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
fn a_path_of_a_git_package_that_leaves_its_repository_is_refused_before_any_folder_is_looked_at() {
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
    loader.check_ffi_allowed(root_tree, dep_tree, Span::new(FileId(0), 0, 0));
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
