//! A library that embeds the engine runs a program packed after it, with `colibri-pack` and
//! `colibri-runtime` and no `colibri-lang` (realtime design 9.4.1, 9.4.2 and 9.4.4).

use std::collections::{HashMap, HashSet};
use std::process::Command;

use serde_json::Value;

/// `cargo metadata` of the workspace: what this package depends on, and how.
fn metadata() -> Value {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    let out = Command::new(cargo)
        .args([
            "metadata",
            "--format-version",
            "1",
            "--locked",
            "--manifest-path",
        ])
        .arg(manifest)
        .output()
        .expect("cargo runs");
    assert!(
        out.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("cargo metadata prints JSON")
}

/// The names of the packages `root` reaches through edges that `keep` accepts (the kinds of an
/// edge: `null` is a normal dependency, `"build"` a build dependency, `"dev"` a dev-dependency).
fn reachable(meta: &Value, root: &str, keep: impl Fn(&Value) -> bool) -> HashSet<String> {
    let nodes = meta["resolve"]["nodes"]
        .as_array()
        .expect("a resolve graph");
    let by_id: HashMap<&str, &Value> = nodes
        .iter()
        .map(|n| (n["id"].as_str().expect("an id"), n))
        .collect();
    let name_of: HashMap<&str, &str> = meta["packages"]
        .as_array()
        .expect("packages")
        .iter()
        .map(|p| {
            (
                p["id"].as_str().expect("an id"),
                p["name"].as_str().expect("a name"),
            )
        })
        .collect();
    let start = name_of
        .iter()
        .find(|(_, n)| **n == root)
        .map(|(id, _)| *id)
        .unwrap_or_else(|| panic!("the package `{root}` is in the workspace"));
    let mut seen: HashSet<&str> = HashSet::new();
    let mut todo = vec![start];
    while let Some(id) = todo.pop() {
        if !seen.insert(id) {
            continue;
        }
        for dep in by_id[id]["deps"].as_array().expect("deps") {
            let kinds = dep["dep_kinds"].as_array().expect("dep kinds");
            if kinds.iter().any(&keep) {
                todo.push(dep["pkg"].as_str().expect("a package id"));
            }
        }
    }
    seen.into_iter().map(|id| name_of[id].to_string()).collect()
}

fn is_normal_or_build(kind: &Value) -> bool {
    kind["kind"].is_null() || kind["kind"] == "build"
}

#[test]
fn the_library_runner_does_not_depend_on_colibri_lang() {
    let meta = metadata();
    let tree = reachable(&meta, "colibri-lib-fixture", is_normal_or_build);
    // What an embedder is made of is there...
    for name in [
        "colibri-pack",
        "colibri-runtime",
        "colibri-core",
        "colibri-vm",
    ] {
        assert!(tree.contains(name), "`{name}` is missing from {tree:?}");
    }
    // ...and what the command line tool is made of is not.
    for name in [
        "colibri-lang",
        "colibri-lsp",
        "colibri-dap",
        "colibri-std",
        "rustyline",
        "clap",
    ] {
        assert!(
            !tree.contains(name),
            "`{name}` is in the dependency tree of the library runner: {tree:?}"
        );
    }
    // A positive control: the walk does see `colibri-lang` when the dev-dependencies, which the
    // tests of this package use to build programs into the library, are followed.
    let with_dev = reachable(&meta, "colibri-lib-fixture", |_| true);
    assert!(with_dev.contains("colibri-lang"), "{with_dev:?}");
}

#[test]
fn the_engine_is_taken_without_its_default_features() {
    let meta = metadata();
    let package = meta["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "colibri-lib-fixture")
        .expect("the package");
    for dep in package["dependencies"].as_array().unwrap() {
        if dep["name"] == "colibri-runtime" {
            assert_eq!(
                dep["uses_default_features"], false,
                "an embedder builds the engine without libffi and its C compiler step"
            );
        }
    }
}

/// Everything that needs a Linux shared library, `dlopen` and `dladdr`: the library is built by
/// cargo next to this test, a program is packed into a copy of it by `colibri build --lib`
/// (called as a library), and the result is loaded and asked to run it. The other systems have
/// the same checks of the runner's format on synthetic headers in `colibri-lang`'s tests; their
/// real libraries are the work of milestone M4 (Windows) and of a Mac CI run (macOS).
#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::{CString, c_char, c_void};
    use std::path::{Path, PathBuf};

    use colibri_lang::buildcmd::{self, Options};

    type Run = unsafe extern "C" fn(*const c_char, *mut u8, usize) -> isize;

    /// A folder of this test's own, removed at the end.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir = std::env::temp_dir()
                .join(format!("colibri-lib-fixture-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The library of this package, as `cargo build` builds it (once for all the tests): its
    /// place is the one cargo reports, whatever layout cargo keeps its files in. It is a `cargo`
    /// of the same toolchain and target folder as the one that runs the tests.
    fn runner() -> PathBuf {
        static LIB: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        LIB.get_or_init(|| {
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let out = std::process::Command::new(cargo)
                .args(["build", "--lib", "--locked", "--message-format=json"])
                .args([
                    "--manifest-path",
                    concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"),
                ])
                .output()
                .expect("cargo runs");
            assert!(
                out.status.success(),
                "cargo build failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter(|m| {
                    m["reason"] == "compiler-artifact"
                        && m["target"]["name"] == "colibri_lib_fixture"
                })
                .flat_map(|m| m["filenames"].as_array().cloned().unwrap_or_default())
                .filter_map(|f| f.as_str().map(PathBuf::from))
                .find(|f| f.extension().is_some_and(|e| e == "so"))
                .expect("cargo reports the shared library it built")
        })
        .clone()
    }

    /// Builds `source` into a copy of the runner, named `out`, with `colibri build --lib`.
    fn build_into(dir: &Scratch, source: &str, out: &str) -> PathBuf {
        let program = dir.0.join("app.colibri");
        std::fs::write(&program, source).unwrap();
        let out = dir.0.join(out);
        let runner = runner();
        let code = buildcmd::build(&Options {
            path: &program,
            out: Some(&out),
            deps: Default::default(),
            target: None,
            runner: Some(&runner),
            lib: true,
        });
        assert_eq!(code, std::process::ExitCode::SUCCESS);
        out
    }

    /// `dlopen`s `lib` and calls `colibri_fixture_run` with `path` (`None`: null, "this library").
    fn call(lib: &Path, path: Option<&Path>) -> Result<String, String> {
        let name = CString::new(lib.to_str().unwrap()).unwrap();
        // SAFETY: a path to a library of ours; its constructors are Rust's runtime only.
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        assert!(!handle.is_null(), "dlopen {} failed", lib.display());
        // SAFETY: `handle` is a live handle of the library.
        let symbol = unsafe { libc::dlsym(handle, c"colibri_fixture_run".as_ptr()) };
        assert!(!symbol.is_null(), "the library has no entry point");
        // SAFETY: the entry point has this signature, see `colibri_fixture_run`.
        let run: Run = unsafe { std::mem::transmute::<*mut c_void, Run>(symbol) };
        let path = path.map(|p| CString::new(p.to_str().unwrap()).unwrap());
        let mut out = vec![0u8; 4096];
        // SAFETY: a null or NUL-terminated path, and a buffer of the length given.
        let n = unsafe {
            run(
                path.as_ref().map_or(std::ptr::null(), |p| p.as_ptr()),
                out.as_mut_ptr(),
                out.len(),
            )
        };
        let text = String::from_utf8_lossy(&out[..n.unsigned_abs()]).into_owned();
        // The library stays loaded: unloading a Rust library that has run threads or
        // thread-locals is not what is being tested.
        if n >= 0 { Ok(text) } else { Err(text) }
    }

    const PROGRAM: &str = "fn main() {\n    print(\"from the library\")\n    print(6 * 7)\n}\n";

    #[test]
    fn a_program_packed_into_the_library_runs_from_it_by_path() {
        let dir = Scratch::new("by-path");
        let packed = build_into(&dir, PROGRAM, "packed.so");
        let ran = call(&packed, Some(&packed));
        assert_eq!(ran.as_deref(), Ok("from the library\n42\n"));
    }

    #[test]
    fn a_program_packed_into_the_library_runs_from_where_the_library_was_loaded() {
        let dir = Scratch::new("by-dladdr");
        let packed = build_into(&dir, PROGRAM, "packed2.so");
        let ran = call(&packed, None);
        assert_eq!(ran.as_deref(), Ok("from the library\n42\n"));
    }

    #[test]
    fn the_library_without_a_program_says_so() {
        // The runner as cargo built it holds no pack, whichever way it looks for one.
        let runner = runner();
        let err = call(&runner, None).unwrap_err();
        assert!(err.contains("no program"), "{err}");
        let err = call(&runner, Some(&runner)).unwrap_err();
        assert!(err.contains("no program"), "{err}");
    }

    #[test]
    fn the_library_is_no_runner_for_an_executable() {
        // The real library holds the right version marker, so only its header (`ET_DYN` with no
        // interpreter and no `DF_1_PIE`) refuses it as the runner of an executable.
        let dir = Scratch::new("as-exe");
        let program = dir.0.join("app.colibri");
        std::fs::write(&program, PROGRAM).unwrap();
        let out = dir.0.join("app");
        let runner = runner();
        let target = format!("linux-{}", std::env::consts::ARCH);
        let code = buildcmd::build(&Options {
            path: &program,
            out: Some(&out),
            deps: Default::default(),
            target: Some(target.parse().unwrap()),
            runner: Some(&runner),
            lib: false,
        });
        assert_ne!(code, std::process::ExitCode::SUCCESS);
        assert!(!out.exists());
    }

    #[test]
    fn the_runner_is_not_changed_by_a_build() {
        let dir = Scratch::new("copy");
        let before = std::fs::read(runner()).unwrap();
        let packed = build_into(&dir, PROGRAM, "packed3.so");
        assert_eq!(std::fs::read(runner()).unwrap(), before);
        let after = std::fs::read(packed).unwrap();
        assert!(after.len() > before.len() && after.starts_with(&before));
    }
}
