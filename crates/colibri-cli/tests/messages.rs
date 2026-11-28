//! What a newcomer sees for the mistakes that single-file goldens cannot show: a bad
//! `colibri.toml`, and the stack trace of a panic. The messages of the language itself are
//! pinned by `tests/golden/messages`.

use std::path::PathBuf;
use std::process::Output;

/// A package folder that is removed when the test ends.
struct Package(PathBuf);

impl Drop for Package {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A fresh package folder (named for the test) holding `colibri.toml` and `main.colibri`.
fn package(test: &str, manifest: &str, main: &str) -> Package {
    let dir = std::env::temp_dir().join(format!("colibri-messages-{}-{test}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::fs::write(dir.join("colibri.toml"), manifest).expect("manifest");
    std::fs::write(dir.join("main.colibri"), main).expect("main");
    Package(dir)
}

fn run_in(dir: &Package) -> (Output, String) {
    let dir = &dir.0;
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_colibri"))
        .arg("run")
        .current_dir(dir)
        .output()
        .expect("the colibri binary runs");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    (out, stderr)
}

/// Runs a package with a bad manifest: it must fail with exit code 1, say `message` and show
/// the help line `help`.
fn bad_manifest(test: &str, manifest: &str, message: &str, help: &str) {
    let dir = package(test, manifest, "fn main() {}\n");
    let (out, stderr) = run_in(&dir);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains(&format!("Error: {message}")), "{stderr}");
    assert!(stderr.contains(&format!("Help: {help}")), "{stderr}");
}

#[test]
fn manifest_key_typo_suggests_the_key() {
    bad_manifest(
        "key_typo",
        "[package]\nnmae = \"x\"\n",
        "unknown key `nmae` in `[package]`",
        "did you mean `name`?",
    );
}

#[test]
fn manifest_version_key_says_what_to_use() {
    bad_manifest(
        "version_key",
        "[package]\nname = \"demo\"\nversion = \"1\"\n",
        "unknown key `version` in `[package]`",
        "a package has no `version` key: the keys are `name`, `ffi`, `allow-ffi` and `allow-rust`; a dependency is picked by `path`, or by `git` with `rev`, `tag` or `branch`",
    );
}

#[test]
fn manifest_table_typo_suggests_the_table() {
    bad_manifest(
        "table_typo",
        "[package]\nname = \"demo\"\n[dependancies]\n",
        "unknown table `[dependancies]`",
        "did you mean `[dependencies]`?",
    );
}

#[test]
fn manifest_dev_dependencies_table_says_there_are_none() {
    bad_manifest(
        "dev_deps",
        "[package]\nname = \"demo\"\n[dev-dependencies]\n",
        "unknown table `[dev-dependencies]`",
        "there are no dev dependencies: tests use the packages in `[dependencies]`",
    );
}

#[test]
fn manifest_without_a_name_says_where_it_goes() {
    bad_manifest(
        "no_name",
        "[package]\n",
        "`colibri.toml` has no package name",
        "add a `[package]` table with `name = \"myapp\"`",
    );
}

#[test]
fn manifest_bad_package_name_says_the_rules() {
    bad_manifest(
        "bad_name",
        "[package]\nname = \"My Demo\"\n",
        "`My Demo` is not a valid package name",
        "use letters, digits and `_`, starting with a letter or `_`, and not a keyword",
    );
}

#[test]
fn manifest_dependency_without_a_source_shows_both_forms() {
    bad_manifest(
        "dep_no_source",
        "[package]\nname = \"demo\"\n[dependencies]\nx = {}\n",
        "the dependency `x` has no `path` or `git`",
        "write `x = { path = \"../x\" }` or `x = { git = \"<url>\" }`",
    );
}

#[test]
fn manifest_unclosed_string_points_at_the_line() {
    let dir = package("unclosed", "[package]\nname = \"demo\n", "fn main() {}\n");
    let (out, stderr) = run_in(&dir);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("Error: this string is not closed"),
        "{stderr}"
    );
    assert!(stderr.contains(" 2 │ name = \"demo"), "{stderr}");
}

#[test]
fn a_panic_prints_its_message_and_one_line_per_call() {
    let main = "fn third(xs: List[int]) -> int => xs[10]\n\
                fn second(xs: List[int]) -> int => third(xs) + 1\n\
                fn first() -> int {\n    return second([1, 2])\n}\n\
                fn main() {\n    print(first())\n}\n";
    let dir = package("trace", "[package]\nname = \"demo\"\n", main);
    let (out, stderr) = run_in(&dir);
    assert_eq!(out.status.code(), Some(101), "{stderr}");
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(
        lines[0],
        "panic: index 10 out of bounds for list of length 2"
    );
    // The innermost call comes first and the file is named with its line and column.
    let frames: Vec<(&str, &str)> = lines[1..]
        .iter()
        .map(|l| {
            let rest = l.trim_start().strip_prefix("at ").expect("an `at` line");
            let (name, place) = rest.split_once(" (").expect("a place");
            (name, place.rsplit_once(':').expect("a column").0)
        })
        .collect();
    let names: Vec<&str> = frames.iter().map(|f| f.0).collect();
    assert_eq!(names, ["third", "second", "first", "main"]);
    let lines_of: Vec<&str> = frames
        .iter()
        .map(|f| f.1.rsplit(':').next().unwrap())
        .collect();
    assert_eq!(lines_of, ["1", "2", "4", "7"]);
}
