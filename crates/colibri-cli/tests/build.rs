//! `colibri build`, end to end: a built executable runs like `colibri run`, with no source file
//! on disk, and a damaged one says so instead of crashing.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

mod common;

struct Out {
    stdout: String,
    stderr: String,
    code: i32,
}

/// A fresh folder, removed at the end, with a private `COLIBRI_HOME` inside.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("colibri-build-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("home")).unwrap();
        // Git's global settings: an empty file, so that nothing of the machine's is used.
        fs::write(dir.join("gitconfig"), "").unwrap();
        Dir(dir)
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }

    fn write(&self, rel: &str, text: &str) {
        let full = self.0.join(rel);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, text).unwrap();
    }

    /// `colibri args..` in this folder.
    fn colibri(&self, args: &[&str]) -> Out {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_colibri"));
        cmd.args(args);
        self.exec(cmd)
    }

    /// `colibri args..` started in the folder `cwd` of this one.
    fn colibri_from(&self, cwd: &str, args: &[&str]) -> Out {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_colibri"));
        cmd.args(args).current_dir(self.path(cwd));
        self.exec(cmd)
    }

    /// A built executable of this folder, with `args`.
    fn built(&self, exe: &str, args: &[&str]) -> Out {
        let mut cmd = Command::new(self.path(exe));
        cmd.args(args);
        self.exec(cmd)
    }

    fn exec(&self, mut cmd: Command) -> Out {
        if cmd.get_current_dir().is_none() {
            cmd.current_dir(&self.0);
        }
        git_env(&mut cmd, &self.path("gitconfig")).env("COLIBRI_HOME", self.path("home"));
        let out = common::output_of(&mut cmd).expect("the program runs");
        Out {
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            code: out.status.code().unwrap_or(-1),
        }
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The name of an executable that `-o name` writes.
fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// Builds `target` into `name` and returns the output of the build.
fn build(dir: &Dir, target: &str, name: &str) -> Out {
    let out = dir.colibri(&["build", target, "-o", &exe(name)]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(dir.path(&exe(name)).is_file());
    out
}

fn same(run: &Out, built: &Out) {
    assert_eq!(run.stdout, built.stdout, "stdout");
    assert_eq!(run.stderr, built.stderr, "stderr");
    assert_eq!(run.code, built.code, "exit code");
}

const SCRIPT: &str = r#"import math
import os
import vec
import util.shout

fn main() {
    print("root {math.sqrt(16.0)}")
    print(shout.loud("hello"))
    let v = vec.vec2 { x: 3.0, y: 4.0 }
    print(v.len())
    print(os.args())
}
"#;

const SHOUT: &str = "pub fn loud(s: str) -> str => \"{s.to_upper()}!\"\n";

#[test]
fn a_built_script_runs_like_run_without_its_sources() {
    let dir = Dir::new("script");
    dir.write("prog.colibri", SCRIPT);
    dir.write("util/shout.colibri", SHOUT);
    let run = dir.colibri(&["run", "prog.colibri", "one", "--two", "-x"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stdout.contains("HELLO!"), "{}", run.stdout);
    let made = build(&dir, "prog.colibri", "prog_bin");
    assert!(made.stderr.contains("2 source files"), "{}", made.stderr);
    // Nothing of the program is left on disk: the built file holds it all.
    fs::remove_file(dir.path("prog.colibri")).unwrap();
    fs::remove_dir_all(dir.path("util")).unwrap();
    let built = dir.built(&exe("prog_bin"), &["one", "--two", "-x"]);
    same(&run, &built);
    // Every argument is the program's, the ones that `colibri` knows too.
    let built = dir.built(&exe("prog_bin"), &["--version"]);
    assert!(
        built.stdout.contains("[\"--version\"]"),
        "{}{}",
        built.stdout,
        built.stderr
    );
}

#[test]
fn a_built_panic_has_the_trace_and_the_exit_code_of_run() {
    let dir = Dir::new("panic");
    dir.write(
        "prog.colibri",
        "import deep.inner\n\nfn main() {\n    print(\"start\")\n    inner.boom(2)\n}\n",
    );
    dir.write(
        "deep/inner.colibri",
        "pub fn boom(n: int) {\n    if n == 0 {\n        let xs: List[int] = []\n        print(xs[1])\n    }\n    boom(n - 1)\n}\n",
    );
    let run = dir.colibri(&["run", "prog.colibri"]);
    assert_eq!(run.code, 101, "{}", run.stderr);
    assert!(run.stderr.contains("inner.colibri"), "{}", run.stderr);
    build(&dir, "prog.colibri", "p");
    fs::remove_file(dir.path("prog.colibri")).unwrap();
    fs::remove_dir_all(dir.path("deep")).unwrap();
    same(&run, &dir.built(&exe("p"), &[]));
}

#[test]
fn a_built_program_exits_with_the_code_it_asks_for() {
    let dir = Dir::new("exit");
    dir.write(
        "prog.colibri",
        "import os\n\nfn main() {\n    print(\"bye\")\n    os.exit(7)\n}\n",
    );
    let run = dir.colibri(&["run", "prog.colibri"]);
    assert_eq!(run.code, 7, "{}", run.stderr);
    build(&dir, "prog.colibri", "p");
    same(&run, &dir.built(&exe("p"), &[]));
}

#[test]
fn the_build_flags_travel_with_the_program() {
    let dir = Dir::new("flags");
    dir.write(
        "app/colibri.toml",
        "[package]\nname = \"app\"\n\n[features]\nextra = []\n",
    );
    dir.write(
        "app/main.colibri",
        r#"@when(debug)
fn mode() -> str => "debug"

@when(!debug)
fn mode() -> str => "release"

@when(extra)
fn more() -> str => "extra on"

@when(!extra)
fn more() -> str => "extra off"

fn main() {
    print("{mode()} {more()}")
}
"#,
    );
    let mut seen = Vec::new();
    for flags in [vec![], vec!["--release"], vec!["--feature", "extra"]] {
        let mut run_args = vec!["run", "app"];
        run_args.extend(&flags);
        let run = dir.colibri(&run_args);
        assert_eq!(run.code, 0, "{}", run.stderr);
        let out_name = exe("f_bin");
        let mut build_args = vec!["build", "app", "-o", out_name.as_str()];
        build_args.extend(&flags);
        let made = dir.colibri(&build_args);
        assert_eq!(made.code, 0, "{}", made.stderr);
        same(&run, &dir.built(&out_name, &[]));
        seen.push(run.stdout);
    }
    // And the three really differ.
    assert_eq!(
        seen,
        [
            "debug extra off\n",
            "release extra off\n",
            "debug extra on\n"
        ]
    );
}

#[test]
fn a_package_is_built_from_its_folder() {
    let dir = Dir::new("package");
    dir.write("app/colibri.toml", "[package]\nname = \"app\"\n");
    dir.write(
        "app/main.colibri",
        "import tools\n\nfn main() {\n    print(tools.twice(21))\n}\n",
    );
    dir.write(
        "app/tools.colibri",
        "pub fn twice(n: int) -> int => n * 2\n",
    );
    let run = dir.colibri(&["run", "app"]);
    assert_eq!(run.stdout, "42\n", "{}", run.stderr);
    // No `-o`: the name of the folder plus the platform's executable suffix, in the current
    // folder. Without a suffix that name is the folder itself, which is refused; on Windows
    // it is `app.exe`, next to the folder.
    let made = dir.colibri(&["build", "app"]);
    if std::env::consts::EXE_SUFFIX.is_empty() {
        assert_eq!(made.code, 1);
        assert!(made.stderr.contains("is a folder"), "{}", made.stderr);
    } else {
        assert_eq!(made.code, 0, "{}", made.stderr);
        assert!(dir.path(&exe("app")).is_file(), "{}", made.stderr);
    }
    let made = dir.colibri(&["build", "app", "-o", &exe("appbin")]);
    assert_eq!(made.code, 0, "{}", made.stderr);
    // Two modules; the manifest is not counted as a source file.
    assert!(made.stderr.contains("(2 source files,"), "{}", made.stderr);
    fs::remove_dir_all(dir.path("app")).unwrap();
    same(&run, &dir.built(&exe("appbin"), &[]));
}

#[test]
fn a_program_that_does_not_check_is_not_built() {
    let dir = Dir::new("broken");
    dir.write("prog.colibri", "fn main() {\n    print(nope)\n}\n");
    let out = dir.colibri(&["build", "prog.colibri", "-o", "x_bin"]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("nope"), "{}", out.stderr);
    assert!(!dir.path("x_bin").exists());
    // No half-written file either.
    let left: Vec<_> = fs::read_dir(&dir.0)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("colibri-build"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn the_output_never_overwrites_a_source_file() {
    let dir = Dir::new("clobber");
    dir.write(
        "prog.colibri",
        "import helper\n\nfn main() {\n    print(helper.f())\n}\n",
    );
    dir.write("helper.colibri", "pub fn f() -> int => 1\n");
    // The entry and a module it imports.
    for target in ["prog.colibri", "helper.colibri"] {
        let before = fs::read_to_string(dir.path(target)).unwrap();
        let out = dir.colibri(&["build", "prog.colibri", "-o", target]);
        assert_eq!(out.code, 1, "{target}");
        assert!(out.stderr.contains("source file"), "{}", out.stderr);
        assert_eq!(fs::read_to_string(dir.path(target)).unwrap(), before);
    }
    // And the manifest of a package.
    dir.write("pk/colibri.toml", "[package]\nname = \"pk\"\n");
    dir.write("pk/main.colibri", "fn main() {\n    print(1)\n}\n");
    let out = dir.colibri(&["build", "pk", "-o", "pk/colibri.toml"]);
    assert_eq!(out.code, 1, "{}", out.stderr);
    assert_eq!(
        fs::read_to_string(dir.path("pk/colibri.toml")).unwrap(),
        "[package]\nname = \"pk\"\n"
    );
}

#[test]
fn the_output_never_replaces_the_running_tool() {
    let dir = Dir::new("selftool");
    dir.write("prog.colibri", "fn main() {\n    print(1)\n}\n");
    let tool = dir.path(&exe("tool"));
    fs::copy(env!("CARGO_BIN_EXE_colibri"), &tool).unwrap();
    let before = fs::metadata(&tool).unwrap().len();
    let mut cmd = Command::new(&tool);
    cmd.args(["build", "prog.colibri", "-o"])
        .arg(&tool)
        .current_dir(&dir.0)
        .env("COLIBRI_HOME", dir.path("home"));
    let out = common::output_of(&mut cmd).unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("running `colibri`"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::metadata(&tool).unwrap().len(), before);
    let version = common::output_of(Command::new(&tool).arg("--version")).unwrap();
    assert!(String::from_utf8_lossy(&version.stdout).starts_with("colibri "));
}

#[cfg(unix)]
#[test]
fn a_planted_link_at_the_old_temporary_name_is_never_followed() {
    let dir = Dir::new("symlink");
    dir.write("prog.colibri", "fn main() {\n    print(1)\n}\n");
    dir.write("victim.txt", "precious");
    let victim = dir.path("victim.txt");
    std::os::unix::fs::symlink(&victim, dir.path(".out_bin.colibri-build")).unwrap();
    let out = dir.colibri(&["build", "prog.colibri", "-o", "out_bin"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(fs::read_to_string(&victim).unwrap(), "precious");
    // The output is a real file, and the link is still the planted one.
    assert!(
        !fs::symlink_metadata(dir.path("out_bin"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(
        fs::symlink_metadata(dir.path(".out_bin.colibri-build"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(dir.built("out_bin", &[]).stdout, "1\n");
}

#[test]
fn warnings_of_a_built_program_are_those_of_run() {
    let dir = Dir::new("warn");
    dir.write(
        "prog.colibri",
        "fn main() {\n    let unused = 5\n    print(\"ok\")\n}\n",
    );
    let run = dir.colibri(&["run", "prog.colibri"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stderr.contains("unused"), "{}", run.stderr);
    build(&dir, "prog.colibri", "w");
    same(&run, &dir.built(&exe("w"), &[]));
}

/// The executable `built` made, with a mistake `damage` makes in its bytes.
fn damaged(dir: &Dir, name: &str, damage: impl FnOnce(&mut Vec<u8>, usize)) -> Out {
    let good = common::plain(fs::read(dir.path(&exe("good"))).unwrap());
    let unsigned_len = good.len() as u64;
    let payload_start = {
        let t = &good[good.len() - 32..];
        u64::from_le_bytes(t[12..20].try_into().unwrap()) as usize
    };
    let mut bytes = good;
    damage(&mut bytes, payload_start);
    common::fit(&mut bytes, unsigned_len);
    let target = dir.path(&exe(name));
    fs::write(&target, &bytes).unwrap();
    common::sign(&target);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
    }
    dir.built(&exe(name), &[])
}

fn clean_error(out: &Out) {
    assert_eq!(out.code, 1, "{}", out.stderr);
    assert!(out.stdout.is_empty(), "{}", out.stdout);
    assert!(
        out.stderr.starts_with("error: ") && out.stderr.contains("program's data"),
        "{}",
        out.stderr
    );
    // A crash would say so.
    assert!(!out.stderr.contains("panicked"), "{}", out.stderr);
    assert!(!out.stderr.contains("RUST_BACKTRACE"), "{}", out.stderr);
}

#[test]
fn a_damaged_or_cut_program_is_a_clean_error() {
    let dir = Dir::new("damaged");
    dir.write("prog.colibri", "fn main() {\n    print(\"fine\")\n}\n");
    build(&dir, "prog.colibri", "good");
    assert_eq!(dir.built(&exe("good"), &[]).stdout, "fine\n");
    // A flipped byte in the source text.
    clean_error(&damaged(&dir, "flip", |b, start| b[start + 40] ^= 0x20));
    // A flipped byte of the check sum.
    clean_error(&damaged(&dir, "sum", |b, _| {
        let at = b.len() - 32 - 3;
        b[at] ^= 1;
    }));
    // The trailer pointing somewhere else.
    clean_error(&damaged(&dir, "offset", |b, _| {
        let at = b.len() - 20;
        b[at] = b[at].wrapping_add(1);
    }));
    clean_error(&damaged(&dir, "length", |b, _| {
        let at = b.len() - 12;
        b[at] = b[at].wrapping_add(1);
    }));
    // A format version of the future.
    let out = damaged(&dir, "version", |b, _| {
        let at = b.len() - 4;
        b[at] = 99;
    });
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("format version 99"), "{}", out.stderr);
    // Part of the payload cut out, the trailer kept.
    clean_error(&damaged(&dir, "cut", |b, start| {
        let trailer: Vec<u8> = b[b.len() - 32..].to_vec();
        b.truncate(start + 20);
        b.extend(trailer);
    }));
    // The payload gone, the trailer kept.
    clean_error(&damaged(&dir, "gone", |b, start| {
        let trailer: Vec<u8> = b[b.len() - 32..].to_vec();
        b.truncate(start);
        b.extend(trailer);
    }));
}

#[test]
fn a_cut_executable_is_the_plain_tool_and_not_a_program() {
    // Without its trailer the file is a plain `colibri`: it does not run the program, it
    // answers to `--version` like the tool does.
    let dir = Dir::new("cut");
    dir.write("prog.colibri", "fn main() {\n    print(\"fine\")\n}\n");
    build(&dir, "prog.colibri", "good");
    let good = common::plain(fs::read(dir.path(&exe("good"))).unwrap());
    assert!(
        !dir.built(&exe("good"), &["--version"])
            .stdout
            .starts_with("colibri ")
    );
    let out = {
        let target = dir.path(&exe("short"));
        // More than the whole trailer is cut, so that no part of its magic is left (on a Mac a
        // file that is signed again has padding where the cut was, and the reader looks
        // before the signature).
        let mut cut = good[..good.len() - 40].to_vec();
        common::fit(&mut cut, good.len() as u64);
        fs::write(&target, &cut).unwrap();
        common::sign(&target);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        }
        dir.built(&exe("short"), &["--version"])
    };
    assert_eq!(
        (out.code, out.stdout.starts_with("colibri ")),
        (0, true),
        "{}{}",
        out.stdout,
        out.stderr
    );
}

const LIB_TOML: &str = "[package]\nname = \"greet\"\n";
const LIB_SRC: &str = "pub fn version() -> str => \"from the repository\"\n";

fn git(dir: &Dir, repo: &Path, args: &[&str]) {
    let mut cmd = Command::new("git");
    git_env(&mut cmd, &dir.path("gitconfig"))
        .current_dir(repo)
        .args(args);
    let out = cmd
        .output()
        .expect("`git` must be installed to run these tests");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn git_env<'a>(cmd: &'a mut Command, global: &Path) -> &'a mut Command {
    cmd.env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .env("GIT_CONFIG_GLOBAL", global)
        .env("GIT_CONFIG_NOSYSTEM", "1")
}

#[test]
fn a_git_dependency_is_inside_the_built_program() {
    let dir = Dir::new("gitdep");
    let repo = dir.path("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&dir, &repo, &["init", "--quiet", "-b", "main"]);
    fs::write(repo.join("colibri.toml"), LIB_TOML).unwrap();
    fs::write(repo.join("lib.colibri"), LIB_SRC).unwrap();
    git(&dir, &repo, &["add", "--all"]);
    git(&dir, &repo, &["commit", "--quiet", "-m", "first"]);
    let url = repo.to_string_lossy().replace('\\', "/");
    dir.write(
        "app/colibri.toml",
        &format!("[package]\nname = \"app\"\n\n[dependencies]\ngreet = {{ git = \"{url}\" }}\n"),
    );
    dir.write(
        "app/main.colibri",
        "import greet\n\nfn main() {\n    print(greet.version())\n    let xs: List[int] = []\n    print(xs[0])\n}\n",
    );
    // The first run fetches and locks; the second is the one the program is compared with.
    let first = dir.colibri(&["run", "app"]);
    assert!(first.stderr.contains("locking greet"), "{}", first.stderr);
    let run = dir.colibri(&["run", "app"]);
    assert_eq!(run.code, 101, "{}", run.stderr);
    assert!(run.stdout.contains("from the repository"));
    let made = dir.colibri(&["build", "app", "-o", &exe("gapp")]);
    assert_eq!(made.code, 0, "{}", made.stderr);
    // The repository, the source, the lock and the cache are all gone; the program's cache
    // folder is another one that does not exist.
    fs::remove_dir_all(dir.path("repo")).unwrap();
    fs::remove_dir_all(dir.path("app")).unwrap();
    fs::remove_dir_all(dir.path("home")).unwrap();
    let mut cmd = Command::new(dir.path(&exe("gapp")));
    cmd.env_remove("COLIBRI_HOME")
        .env("HOME", dir.path("nowhere"))
        .env("XDG_CACHE_HOME", dir.path("nowhere"))
        .env("LOCALAPPDATA", dir.path("nowhere"))
        .current_dir(&dir.0);
    let out = common::output_of(&mut cmd).unwrap();
    let built = Out {
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        code: out.status.code().unwrap_or(-1),
    };
    same(&run, &built);
    assert!(!dir.path("nowhere").exists());
}

/// Issue 190: a git dependency in a folder of its repository (`dir`), with a path dependency
/// beside it, runs from the built program. Its checkout is in memory there: whether the
/// package is inside the repository is a question about those paths, not about the disk.
#[test]
fn a_git_dependency_in_a_folder_of_its_repository_runs_from_the_built_program() {
    let dir = Dir::new("gitdep-dir");
    let repo = dir.path("repo");
    fs::create_dir_all(repo.join("packages/greet")).unwrap();
    fs::create_dir_all(repo.join("packages/words")).unwrap();
    git(&dir, &repo, &["init", "--quiet", "-b", "main"]);
    fs::write(
        repo.join("packages/greet/colibri.toml"),
        "[package]\nname = \"greet\"\n\n[dependencies]\nwords = { path = \"../words\" }\n",
    )
    .unwrap();
    fs::write(
        repo.join("packages/greet/lib.colibri"),
        "import words\n\npub fn version() -> str => words.where()\n",
    )
    .unwrap();
    fs::write(
        repo.join("packages/words/colibri.toml"),
        "[package]\nname = \"words\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("packages/words/lib.colibri"),
        "pub fn where() -> str => \"from a folder of the repository\"\n",
    )
    .unwrap();
    git(&dir, &repo, &["add", "--all"]);
    git(&dir, &repo, &["commit", "--quiet", "-m", "first"]);
    let url = repo.to_string_lossy().replace('\\', "/");
    dir.write(
        "app/colibri.toml",
        &format!(
            "[package]\nname = \"app\"\n\n[dependencies]\ngreet = {{ git = \"{url}\", dir = \"packages/greet\" }}\n"
        ),
    );
    dir.write(
        "app/main.colibri",
        "import greet\n\nfn main() {\n    print(greet.version())\n}\n",
    );
    let first = dir.colibri(&["run", "app"]);
    assert_eq!(first.code, 0, "{}", first.stderr);
    assert!(first.stdout.contains("from a folder of the repository"));
    let made = dir.colibri(&["build", "app", "-o", &exe("gdapp")]);
    assert_eq!(made.code, 0, "{}", made.stderr);
    fs::remove_dir_all(dir.path("repo")).unwrap();
    fs::remove_dir_all(dir.path("app")).unwrap();
    fs::remove_dir_all(dir.path("home")).unwrap();
    let mut cmd = Command::new(dir.path(&exe("gdapp")));
    cmd.env_remove("COLIBRI_HOME")
        .env("HOME", dir.path("nowhere"))
        .env("XDG_CACHE_HOME", dir.path("nowhere"))
        .env("LOCALAPPDATA", dir.path("nowhere"))
        .current_dir(&dir.0);
    let out = common::output_of(&mut cmd).unwrap();
    assert_eq!(
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).trim()
        ),
        (Some(0), "from a folder of the repository"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

const WHERE: &str = r#"import os

fn main() {
    print(os.program_dir().expect("a program folder"))
    print(os.exe_path().expect("an executable"))
}

test "where it lives" {
    print(os.program_dir().expect("a program folder"))
}
"#;

/// The same place, whatever the spelling: `/tmp` may be a link, and Windows adds prefixes.
fn same_place(printed: &str, expected: &Path) {
    let printed = fs::canonicalize(printed).unwrap_or_else(|e| panic!("`{printed}`: {e}"));
    assert_eq!(printed, fs::canonicalize(expected).unwrap());
}

#[test]
fn the_program_folder_is_where_the_program_is_not_where_it_runs_from() {
    let dir = Dir::new("program-dir");
    dir.write("app/colibri.toml", "[package]\nname = \"app\"\n");
    dir.write("app/main.colibri", WHERE);
    dir.write("scripts/tool.colibri", WHERE);
    dir.write("elsewhere/keep", "");
    // A package folder, from another folder, by a relative path.
    for (cwd, target, folder) in [
        (".", "app", "app"),
        ("elsewhere", "../app", "app"),
        ("elsewhere", "./../app/", "app"),
        ("elsewhere", "../scripts/tool.colibri", "scripts"),
    ] {
        let out = dir.colibri_from(cwd, &["run", target]);
        assert_eq!(out.code, 0, "{}", out.stderr);
        let lines: Vec<&str> = out.stdout.lines().collect();
        same_place(lines[0], &dir.path(folder));
        // `colibri` itself is the running executable; the script's folder is not its folder.
        same_place(lines[1], Path::new(env!("CARGO_BIN_EXE_colibri")));
        assert!(Path::new(lines[0]).is_absolute(), "{}", lines[0]);
        // Clean: the folder itself, not a way to it.
        assert!(!lines[0].contains(".."), "{}", lines[0]);
        assert!(!lines[0].ends_with(['/', '\\']), "{}", lines[0]);
    }
    // The tests of a package see the same folder.
    let out = dir.colibri_from("elsewhere", &["test", "../app", "--nocapture"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let line = out
        .stdout
        .lines()
        .find(|l| l.contains("app"))
        .expect("printed");
    same_place(line.trim(), &dir.path("app"));
}

#[test]
fn a_built_program_lives_where_its_executable_is() {
    let dir = Dir::new("built-dir");
    dir.write("src/main.colibri", WHERE);
    build(&dir, "src/main.colibri", "where_bin");
    fs::create_dir_all(dir.path("bin")).unwrap();
    fs::rename(
        dir.path(&exe("where_bin")),
        dir.path(&format!("bin/{}", exe("where_bin"))),
    )
    .unwrap();
    // Started from another folder: the executable's folder, not this one.
    let mut cmd = Command::new(dir.path(&format!("bin/{}", exe("where_bin"))));
    cmd.current_dir(dir.path("src"));
    let out = dir.exec(cmd);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let lines: Vec<&str> = out.stdout.lines().collect();
    same_place(lines[0], &dir.path("bin"));
    same_place(lines[1], &dir.path(&format!("bin/{}", exe("where_bin"))));
}
