//! Building and caching the project runner (`bindings::build`, `colibri bindings`), with a fake
//! cargo that records its arguments and copies the fixture runner. No real cargo is run.

use std::fs;
use std::path::{Path, PathBuf};

use colibri_lang::bindings::build::{self, Env, Options, Profile};
use colibri_lang::bindings::command::{self, Args};
use colibri_lang::bindings::engine::Inputs;
use colibri_lang::depscmd::DepFlags;

const CRATE_TOML: &str = "[package]\nname = \"colibri-fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\ncolibri-runtime = \"0.1\"\n";

/// A project folder with a path binding `fixture` in `native/`, a cache folder and a cargo log.
struct Project {
    root: PathBuf,
}

impl Project {
    fn new(name: &str) -> Project {
        let root =
            std::env::temp_dir().join(format!("colibri-build-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let p = Project { root };
        p.write(
            "colibri.toml",
            "[package]\nname = \"app\"\n\n[rust-dependencies]\nfixture = { path = \"native/\" }\n",
        );
        p.write("main.colibri", "fn main() {\n}\n");
        p.write("native/Cargo.toml", CRATE_TOML);
        p.write("native/src/lib.rs", "// the binding\n");
        p
    }

    fn write(&self, rel: &str, text: &str) {
        let full = self.root.join(rel);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, text).unwrap();
    }

    /// The root the loader reports (links resolved).
    fn real_root(&self) -> PathBuf {
        fs::canonicalize(&self.root).unwrap()
    }

    fn env(&self, extra: &[(&str, &str)]) -> Env {
        self.env_in(&self.root.join("cache"), extra)
    }

    /// An env whose runners live under `cache` (two projects may share one).
    fn env_in(&self, cache: &Path, extra: &[(&str, &str)]) -> Env {
        let mut cargo_env = vec![
            (
                "FAKE_CARGO_LOG".to_string(),
                self.root.join("cargo.log").display().to_string(),
            ),
            (
                "FAKE_CARGO_RUNNER".to_string(),
                env!("CARGO_BIN_EXE_colibri-runner-fixture").to_string(),
            ),
        ];
        cargo_env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        Env {
            runners: cache.join("runners"),
            cargo: Some(PathBuf::from(env!("CARGO_BIN_EXE_fake-cargo"))),
            cargo_env,
            engine: Inputs::current(),
        }
    }

    /// The lines cargo was called with so far.
    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.root.join("cargo.log"))
            .map(|t| t.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }

    fn ensure(&self, env: &Env, options: Options) -> Result<build::Runner, String> {
        let (root, found) = build::project(&self.root)?;
        build::ensure_runner(env, &root, &found, options)
    }

    fn lock(&self) -> PathBuf {
        self.real_root().join(build::LOCK_FILE)
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

const RUN: Options = Options {
    profile: Profile::Run,
    locked: false,
    offline: false,
    write_lock: true,
    write_interfaces: false,
    rebuilding: false,
};

fn bump_mtime(path: &Path) {
    // Same size, later time: only the modification time tells.
    let f = fs::OpenOptions::new().write(true).open(path).unwrap();
    let t = f.metadata().unwrap().modified().unwrap() + std::time::Duration::from_secs(5);
    f.set_modified(t).unwrap();
}

#[test]
fn an_unchanged_project_does_not_call_cargo_again() {
    let p = Project::new("unchanged");
    let env = p.env(&[]);
    let first = p.ensure(&env, RUN).unwrap();
    assert!(first.built);
    assert!(first.path.is_file());
    let second = p.ensure(&env, RUN).unwrap();
    assert!(!second.built);
    assert_eq!(first.path, second.path);
    assert_eq!(p.calls().len(), 1, "{:?}", p.calls());
    // The line cargo gets: the profile, the manifest, a shared target folder, the one binary.
    let call = &p.calls()[0];
    assert!(
        call.starts_with("build --profile colibri-run --manifest-path "),
        "{call}"
    );
    assert!(call.contains("target-0.1.0"), "{call}");
    assert!(
        !call.contains("--locked") && !call.contains("--offline"),
        "{call}"
    );
}

#[test]
fn touching_the_crate_the_manifest_or_the_lock_calls_cargo() {
    let p = Project::new("touch");
    let env = p.env(&[]);
    let first = p.ensure(&env, RUN).unwrap();

    // A path file with another size.
    p.write("native/src/lib.rs", "// the binding, edited\n");
    let second = p.ensure(&env, RUN).unwrap();
    assert!(second.built);
    assert_ne!(first.path, second.path);
    assert!(first.path.is_file(), "the older runner is kept");

    // The same size and another time.
    bump_mtime(&p.root.join("native/src/lib.rs"));
    let third = p.ensure(&env, RUN).unwrap();
    assert!(third.built);
    assert_eq!(p.calls().len(), 3);

    // A new file in the crate.
    p.write("native/src/more.rs", "\n");
    assert!(p.ensure(&env, RUN).unwrap().built);

    // The crate's own `target/` and `.git` do not count.
    p.write("native/target/debug/junk", "x");
    p.write("native/.git/HEAD", "x");
    assert!(!p.ensure(&env, RUN).unwrap().built);

    // The manifest (a feature of the dependency).
    p.write(
        "colibri.toml",
        "[package]\nname = \"app\"\n\n[rust-dependencies]\nfixture = { path = \"native/\", features = [\"fast\"] }\n",
    );
    assert!(p.ensure(&env, RUN).unwrap().built);

    // The lock.
    let lock = fs::read_to_string(p.lock()).unwrap();
    fs::write(p.lock(), format!("{lock}# edited\n")).unwrap();
    assert!(p.ensure(&env, RUN).unwrap().built);
    assert_eq!(p.calls().len(), 6, "{:?}", p.calls());
    // No change in between: no call.
    assert!(!p.ensure(&env, RUN).unwrap().built);
}

#[test]
fn locked_and_offline_reach_cargo() {
    let p = Project::new("flags");
    let env = p.env(&[]);
    let options = Options {
        locked: true,
        offline: true,
        ..RUN
    };
    p.ensure(&env, options).unwrap();
    let call = &p.calls()[0];
    assert!(
        call.contains(" --locked") && call.contains(" --offline"),
        "{call}"
    );
}

#[test]
fn the_release_profile_is_a_runner_of_its_own() {
    let p = Project::new("profiles");
    let env = p.env(&[]);
    let run = p.ensure(&env, RUN).unwrap();
    let release = p
        .ensure(
            &env,
            Options {
                profile: Profile::Release,
                ..RUN
            },
        )
        .unwrap();
    assert!(release.built);
    assert_ne!(run.path, release.path);
    assert!(
        p.calls()[1].starts_with("build --profile release "),
        "{:?}",
        p.calls()
    );
    assert!(!p.ensure(&env, RUN).unwrap().built);
}

#[test]
fn the_lock_is_copied_back_once_and_crlf_is_lf() {
    let p = Project::new("lock");
    let env = p.env(&[]);
    assert!(!p.lock().exists());
    p.ensure(&env, RUN).unwrap();
    let text = fs::read_to_string(p.lock()).unwrap();
    assert!(text.contains("# resolved by fake cargo"), "{text}");
    // The same lock with Windows line ends is the same lock: no call, no rewrite.
    let crlf = text.replace('\n', "\r\n");
    fs::write(p.lock(), &crlf).unwrap();
    assert!(!p.ensure(&env, RUN).unwrap().built);
    assert_eq!(fs::read_to_string(p.lock()).unwrap(), crlf);
}

#[test]
fn a_failed_build_keeps_the_old_runner_and_the_old_interfaces() {
    let p = Project::new("fail");
    let env = p.env(&[]);
    let args = Args {
        path: &p.root,
        release: false,
        output: None,
        check: false,
        deps: DepFlags::default(),
    };
    assert!(command::bindings(&env, &args).unwrap());
    let cbi = p.real_root().join("fixture.cbi");
    let before = fs::read_to_string(&cbi).unwrap();
    assert!(before.contains("fn double"), "{before}");
    let old = p.ensure(&env, RUN).unwrap();
    // A stale-looking interface that a failed build must not touch.
    fs::write(&cbi, "stale\n").unwrap();

    p.write("native/src/lib.rs", "// edited, and it does not compile\n");
    let failing = p.env(&[("FAKE_CARGO_FAIL", "build")]);
    let err = command::bindings(&failing, &args).unwrap_err();
    assert!(err.contains("could not be built"), "{err}");
    assert!(!err.contains("cargo fetch"), "{err}");
    assert!(old.path.is_file());
    assert_eq!(fs::read_to_string(&cbi).unwrap(), "stale\n");
    // The old runner is still the one for the old sources.
    assert!(old.path.is_file());
}

#[test]
fn no_interface_is_written_when_the_first_build_fails() {
    let p = Project::new("firstfail");
    let failing = p.env(&[("FAKE_CARGO_FAIL", "build")]);
    let args = Args {
        path: &p.root,
        release: false,
        output: None,
        check: false,
        deps: DepFlags::default(),
    };
    assert!(command::bindings(&failing, &args).is_err());
    assert!(!p.real_root().join("fixture.cbi").exists());
    assert!(!p.lock().exists());
}

#[test]
fn a_network_failure_suggests_fetch_and_offline() {
    let p = Project::new("network");
    let env = p.env(&[("FAKE_CARGO_FAIL", "network")]);
    let err = p.ensure(&env, RUN).unwrap_err();
    assert!(
        err.contains("cargo fetch") && err.contains("`--offline`"),
        "{err}"
    );
}

#[test]
fn two_runtimes_in_the_resolved_lock_are_refused() {
    let p = Project::new("dup");
    let env = p.env(&[("FAKE_CARGO_DUP_RUNTIME", "1")]);
    let err = p.ensure(&env, RUN).unwrap_err();
    assert!(err.contains("two copies of `colibri-runtime`"), "{err}");
    assert!(
        !p.lock().exists(),
        "the lock is copied back only after a success"
    );
    let runners = p.root.join("cache/runners");
    let kept: Vec<_> = fs::read_dir(&runners)
        .unwrap()
        .flat_map(|d| fs::read_dir(d.unwrap().path()).into_iter().flatten())
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("runner-"))
        .collect();
    assert!(kept.is_empty(), "{kept:?}");
}

#[test]
fn two_builds_at_once_both_end_with_a_working_runner() {
    let p = Project::new("concurrent");
    let runs: Vec<(PathBuf, bool)> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let env = p.env(&[("FAKE_CARGO_SLEEP_MS", "300")]);
                s.spawn(|| {
                    let env = env;
                    let runner = p.ensure(&env, RUN).unwrap();
                    (runner.path, runner.built)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    // One of them built; the other waited for the lock and found the runner.
    assert_eq!(runs[0].0, runs[1].0);
    assert_eq!(runs.iter().filter(|r| r.1).count(), 1, "{runs:?}");
    assert_eq!(p.calls().len(), 1, "{:?}", p.calls());
    let paths = [runs[0].0.clone()];
    let out = std::process::Command::new(&paths[0])
        .arg("__write-interfaces")
        .arg(p.root.join("cbi-out"))
        .status()
        .unwrap();
    assert!(out.success());
    assert!(p.root.join("cbi-out/fixture.cbi").is_file());
    // And the next call is a cache hit.
    assert!(!p.ensure(&p.env(&[]), RUN).unwrap().built);
}

#[test]
fn an_installed_runner_is_never_overwritten_not_even_while_it_runs() {
    let dir = std::env::temp_dir().join(format!("colibri-install-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    // `to` is a real runner that is running (it waits for input); `from` holds other bytes.
    let to = dir.join(format!("runner-1{}", std::env::consts::EXE_SUFFIX));
    fs::copy(env!("CARGO_BIN_EXE_colibri-runner-fixture"), &to).unwrap();
    let mut running = std::process::Command::new(&to)
        .arg("repl")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let from = dir.join("new-bytes");
    fs::write(&from, "other bytes").unwrap();
    let before = fs::read(&to).unwrap();
    build::install(&from, &to).unwrap();
    assert_eq!(fs::read(&to).unwrap(), before);
    drop(running.stdin.take());
    let _ = running.wait();
    // Running or not, a name that is taken keeps its bytes (a build that lost the race to make
    // it must not touch what the winner made: it may be running, and Windows would refuse).
    let idle = dir.join("runner-3");
    fs::write(&idle, "first bytes").unwrap();
    build::install(&from, &idle).unwrap();
    assert_eq!(fs::read(&idle).unwrap(), b"first bytes");
    // A free name gets the bytes.
    let free = dir.join("runner-2");
    build::install(&from, &free).unwrap();
    assert_eq!(fs::read(&free).unwrap(), b"other bytes");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bindings_writes_the_interface_and_check_compares() {
    let p = Project::new("check");
    let env = p.env(&[]);
    let args = |check| Args {
        path: &p.root,
        release: false,
        output: None,
        check,
        deps: DepFlags::default(),
    };
    let cbi = p.real_root().join("fixture.cbi");
    // Missing: stale. `--check` writes nothing.
    assert!(!command::bindings(&env, &args(true)).unwrap());
    assert!(!cbi.exists());
    // Written.
    assert!(command::bindings(&env, &args(false)).unwrap());
    let text = fs::read_to_string(&cbi).unwrap();
    assert!(
        text.contains("module = \"fixture\"") && text.contains("fn double"),
        "{text}"
    );
    // Fresh: passes and changes nothing.
    assert!(command::bindings(&env, &args(true)).unwrap());
    // The same text with CRLF line ends (a Windows checkout with `core.autocrlf`) is not stale,
    // and is not rewritten.
    let crlf = text.replace('\n', "\r\n");
    fs::write(&cbi, &crlf).unwrap();
    assert!(command::bindings(&env, &args(true)).unwrap());
    assert!(command::bindings(&env, &args(false)).unwrap());
    assert_eq!(fs::read_to_string(&cbi).unwrap(), crlf);
    // Stale: fails and is not touched.
    fs::write(&cbi, "old\n").unwrap();
    assert!(!command::bindings(&env, &args(true)).unwrap());
    assert_eq!(fs::read_to_string(&cbi).unwrap(), "old\n");
    // Repaired.
    assert!(command::bindings(&env, &args(false)).unwrap());
    assert_eq!(fs::read_to_string(&cbi).unwrap(), text);
    // The cargo calls: the `--check` without a lock builds (it cannot write the lock it
    // resolved, so the next call does not find that runner), the write builds, the rest hit.
    assert_eq!(p.calls().len(), 2);
}

#[test]
fn bindings_writes_the_cargo_config_of_the_crate_and_the_runner_stays_valid() {
    let p = Project::new("cargo-config");
    let env = p.env(&[]);
    let args = |check| Args {
        path: &p.root,
        release: false,
        output: None,
        check,
        deps: DepFlags::default(),
    };
    let config = p.real_root().join("native/.cargo/config.toml");
    // `--check` writes nothing.
    command::bindings(&env, &args(true)).unwrap();
    assert!(!config.exists());
    command::bindings(&env, &args(false)).unwrap();
    let text = fs::read_to_string(&config).unwrap();
    assert!(
        text.contains("[patch.crates-io]\ncolibri-runtime = { path = ")
            && text.contains("colibri-runtime"),
        "{text}"
    );
    // The patch is the one the runner's own manifest has.
    let line = text
        .lines()
        .find(|l| l.starts_with("colibri-runtime = "))
        .unwrap();
    let manifests = fs::read_dir(p.root.join("cache/runners")).unwrap();
    let runner_manifest: String = manifests
        .filter_map(Result::ok)
        .filter_map(|e| fs::read_to_string(e.path().join("Cargo.toml")).ok())
        .collect();
    assert!(runner_manifest.contains(line), "{runner_manifest}");
    // The runner patches every engine crate a binding may name, and the crate's file only the
    // ones that crate names (this one names the runtime alone).
    for name in [
        "colibri-std",
        "colibri-syntax",
        "colibri-core",
        "colibri-check",
        "colibri-bind",
        "colibri-pack",
    ] {
        assert!(
            runner_manifest.contains(&format!("\n{name} = {{ path = ")),
            "{name}: {runner_manifest}"
        );
        assert!(!text.contains(&format!("\n{name} = ")), "{name}: {text}");
    }
    // What cargo leaves in the crate when it works there (the file above, a lock of its own) is
    // not an edit of the crate: the runner is not built again for it.
    let calls = p.calls().len();
    p.write(
        "native/Cargo.lock",
        "# written by a cargo run in the crate\n",
    );
    let again = p.ensure(&env, RUN).unwrap();
    assert!(
        !again.built,
        "a `.cargo` folder or a `Cargo.lock` counts as an edit of the crate"
    );
    assert_eq!(p.calls().len(), calls);
    // A file of the user's is kept.
    fs::write(&config, "[build]\njobs = 1\n").unwrap();
    command::bindings(&env, &args(false)).unwrap();
    assert_eq!(fs::read_to_string(&config).unwrap(), "[build]\njobs = 1\n");
}

#[test]
fn a_dependency_package_gets_its_interface_in_its_own_folder() {
    let p = Project::new("dep");
    p.write(
        "colibri.toml",
        "[package]\nname = \"app\"\n\n[dependencies]\ndep = { path = \"dep\" }\n",
    );
    p.write("main.colibri", "import dep\nfn main() {\n}\n");
    p.write(
        "dep/colibri.toml",
        "[package]\nname = \"dep\"\n\n[rust-dependencies]\nfixture = { path = \"native/\" }\n",
    );
    p.write("dep/dep.colibri", "pub fn nothing() {}\n");
    p.write("dep/native/Cargo.toml", CRATE_TOML);
    p.write("dep/native/src/lib.rs", "\n");
    fs::remove_dir_all(p.root.join("native")).unwrap();
    let env = p.env(&[]);
    let args = Args {
        path: &p.root,
        release: false,
        output: None,
        check: false,
        deps: DepFlags::default(),
    };
    assert!(command::bindings(&env, &args).unwrap());
    assert!(p.real_root().join("dep/fixture.cbi").is_file());
    assert!(!p.real_root().join("fixture.cbi").exists());
}

#[test]
fn a_script_without_bindings_has_nothing_to_build() {
    let p = Project::new("none");
    p.write("colibri.toml", "[package]\nname = \"app\"\n");
    let err = p.ensure(&p.env(&[]), RUN).unwrap_err();
    assert!(err.contains("declares no `[rust-dependencies]`"), "{err}");
}

#[test]
fn a_crate_the_binding_depends_on_by_path_is_part_of_the_stamp() {
    let p = Project::new("shared");
    p.write(
        "native/Cargo.toml",
        &format!("{CRATE_TOML}shared = {{ path = \"../shared\" }}\n"),
    );
    p.write(
        "shared/Cargo.toml",
        // It names the binding back: a cycle of path crates must not hang the walk.
        "[package]\nname = \"shared\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nnative = { path = \"../native\" }\n",
    );
    p.write("shared/src/lib.rs", "// shared\n");
    let env = p.env(&[]);
    assert!(p.ensure(&env, RUN).unwrap().built);
    assert!(!p.ensure(&env, RUN).unwrap().built);
    p.write("shared/src/lib.rs", "// shared, edited\n");
    assert!(p.ensure(&env, RUN).unwrap().built);
    // A further level, and a build dependency.
    p.write(
        "shared/Cargo.toml",
        "[package]\nname = \"shared\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[build-dependencies]\ndeep = { path = \"../deep\" }\n",
    );
    p.write("deep/Cargo.toml", "[package]\nname = \"deep\"\n");
    p.write("deep/src/lib.rs", "// deep\n");
    assert!(p.ensure(&env, RUN).unwrap().built);
    p.write("deep/src/lib.rs", "// deep, edited\n");
    assert!(p.ensure(&env, RUN).unwrap().built);
    assert!(!p.ensure(&env, RUN).unwrap().built);
}

/// A copy of the fixture runner with `mark` after its last byte, so that the runner of one
/// project can be told from another's.
fn marked_runner(dir: &Path, mark: &str) -> PathBuf {
    let path = dir.join(format!("runner-{mark}{}", std::env::consts::EXE_SUFFIX));
    fs::copy(env!("CARGO_BIN_EXE_colibri-runner-fixture"), &path).unwrap();
    let mut bytes = fs::read(&path).unwrap();
    bytes.extend_from_slice(mark.as_bytes());
    fs::write(&path, bytes).unwrap();
    path
}

#[test]
fn two_projects_building_at_once_each_get_their_own_runner() {
    let a = Project::new("two-a");
    let b = Project::new("two-b");
    let shared_cache = a.root.join("shared-cache");
    let runner_a = marked_runner(&a.root, "AAAA");
    let runner_b = marked_runner(&b.root, "BBBB");
    let results: Vec<PathBuf> = std::thread::scope(|s| {
        let ha = s.spawn(|| {
            let env = a.env_in(
                &shared_cache,
                &[
                    ("FAKE_CARGO_SLEEP_MS", "200"),
                    ("FAKE_CARGO_RUNNER", runner_a.to_str().unwrap()),
                ],
            );
            a.ensure(&env, RUN).unwrap().path
        });
        let hb = s.spawn(|| {
            let env = b.env_in(
                &shared_cache,
                &[
                    ("FAKE_CARGO_SLEEP_MS", "200"),
                    ("FAKE_CARGO_RUNNER", runner_b.to_str().unwrap()),
                ],
            );
            b.ensure(&env, RUN).unwrap().path
        });
        vec![ha.join().unwrap(), hb.join().unwrap()]
    });
    assert_ne!(results[0], results[1]);
    assert!(fs::read(&results[0]).unwrap().ends_with(b"AAAA"));
    assert!(fs::read(&results[1]).unwrap().ends_with(b"BBBB"));
}

#[test]
fn check_changes_nothing_not_even_the_lock() {
    let p = Project::new("checklock");
    let env = p.env(&[]);
    let args = |check| Args {
        path: &p.root,
        release: false,
        output: None,
        check,
        deps: DepFlags::default(),
    };
    // No lock and no interface: stale, and neither is created.
    assert!(!command::bindings(&env, &args(true)).unwrap());
    assert!(!p.lock().exists());
    assert!(!p.real_root().join("fixture.cbi").exists());
    // Written for real.
    assert!(command::bindings(&env, &args(false)).unwrap());
    assert!(p.lock().exists());
    assert!(command::bindings(&env, &args(true)).unwrap());
    // A lock that is gone (or would change) is a reason to fail, and is not repaired.
    fs::remove_file(p.lock()).unwrap();
    assert!(!command::bindings(&env, &args(true)).unwrap());
    assert!(!p.lock().exists());
    // Another resolution is the same: the committed lock is not touched.
    assert!(command::bindings(&env, &args(false)).unwrap());
    let lock = fs::read_to_string(p.lock()).unwrap();
    let older = lock.replace("# resolved by fake cargo\n", "");
    fs::write(p.lock(), &older).unwrap();
    assert!(!command::bindings(&env, &args(true)).unwrap());
    assert_eq!(fs::read_to_string(p.lock()).unwrap(), older);
}

#[test]
fn interfaces_of_git_packages_are_reported_never_written() {
    let p = Project::new("gitdep");
    let env = p.env(&[]);
    let runner = p.ensure(&env, RUN).unwrap();
    // A binding as the loader reports it for a package in a git checkout.
    let manifest = colibri_runtime::parse_manifest(
        colibri_runtime::debug::FileId(0),
        "[package]\nname = \"lib\"\n[rust-dependencies]\nfixture = { path = \"native/\" }\n",
    )
    .unwrap();
    let checkout = p.root.join("checkout");
    fs::create_dir_all(&checkout).unwrap();
    let binding = colibri_runtime::ProjectBinding {
        dep: manifest.rust_dependencies[0].clone(),
        dir: checkout.clone(),
        interface: checkout.join("fixture.cbi"),
        from_git: true,
    };
    for check in [true, false] {
        // Missing: reported, not created.
        let report =
            command::write_interfaces(&runner, std::slice::from_ref(&binding), check).unwrap();
        assert!(report.changed.is_empty(), "{report:?}");
        assert_eq!(report.git_stale, std::slice::from_ref(&binding.interface));
        assert!(!binding.interface.exists());
        // Stale: reported, not touched.
        fs::write(&binding.interface, "authors own\n").unwrap();
        let report =
            command::write_interfaces(&runner, std::slice::from_ref(&binding), check).unwrap();
        assert_eq!(report.git_stale.len(), 1);
        assert_eq!(
            fs::read_to_string(&binding.interface).unwrap(),
            "authors own\n"
        );
        fs::remove_file(&binding.interface).unwrap();
    }
    // The same binding from the user's own package is written.
    let own = colibri_runtime::ProjectBinding {
        from_git: false,
        ..binding
    };
    let report = command::write_interfaces(&runner, std::slice::from_ref(&own), false).unwrap();
    assert_eq!(report.changed.len(), 1);
    assert!(own.interface.is_file());
}

#[test]
fn an_edit_in_the_engine_tree_rebuilds_the_runner() {
    let p = Project::new("engine");
    let tree = p.root.join("engine-tree");
    for (rel, text) in [
        (
            "Cargo.toml",
            format!(
                "[workspace]\nmembers = [\"crates/*\"]\n[workspace.package]\nversion = \"{}\"\n",
                env!("CARGO_PKG_VERSION")
            ),
        ),
        ("crates/colibri-cli/Cargo.toml", "[package]\n".to_string()),
        ("crates/colibri-cli/src/lib.rs", "// cli\n".to_string()),
        ("crates/colibri-cli/tests/t.rs", "// test\n".to_string()),
        (
            "crates/colibri-runtime/Cargo.toml",
            "[package]\n".to_string(),
        ),
        (
            "crates/colibri-runtime/src/lib.rs",
            "// runtime\n".to_string(),
        ),
    ] {
        let full = tree.join(rel);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, text).unwrap();
    }
    let mut env = p.env(&[]);
    env.engine.env = Some(tree.clone().into_os_string());
    assert!(p.ensure(&env, RUN).unwrap().built);
    assert!(!p.ensure(&env, RUN).unwrap().built);
    // A test of the engine is no part of a runner.
    fs::write(
        tree.join("crates/colibri-cli/tests/t.rs"),
        "// test, edited\n",
    )
    .unwrap();
    assert!(!p.ensure(&env, RUN).unwrap().built);
    // Its source is.
    fs::write(
        tree.join("crates/colibri-runtime/src/lib.rs"),
        "// runtime, edited\n",
    )
    .unwrap();
    assert!(p.ensure(&env, RUN).unwrap().built);
    assert_eq!(p.calls().len(), 2);
}
