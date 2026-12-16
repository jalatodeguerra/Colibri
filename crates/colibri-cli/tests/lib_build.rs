//! `colibri build --lib --runner PATH`: a shared library is written from a library runner, the
//! way an executable is from `--runner`.
//!
//! No real library of another platform is at hand, so a runner is a small file that looks like
//! one to the checks: the header of its format (a shared library's, or an executable's), and the
//! version marker. A library that really loads and runs its program is the test of
//! `crates/colibri-lib-fixture`.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

struct Out {
    stderr: String,
    code: i32,
}

/// A fresh folder, removed at the end.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("colibri-lib-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("home")).unwrap();
        Dir(dir)
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }

    fn write(&self, rel: &str, text: &str) {
        self.write_bytes(rel, text.as_bytes());
    }

    fn write_bytes(&self, rel: &str, bytes: &[u8]) {
        let full = self.0.join(rel);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, bytes).unwrap();
    }

    /// `colibri` run in the folder with these arguments.
    fn colibri(&self, args: &[&str]) -> Out {
        let out = Command::new(env!("CARGO_BIN_EXE_colibri"))
            .args(args)
            .current_dir(&self.0)
            .env("COLIBRI_HOME", self.path("home"))
            .output()
            .expect("colibri runs");
        Out {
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

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn marker(version: &str) -> Vec<u8> {
    format!("\u{1}colibri-runner-version={version}\u{2}").into_bytes()
}

/// An ELF header: `e_type` 3 is a shared library (or a position-independent executable), 2 an
/// executable that is not.
fn elf(e_type: u16) -> Vec<u8> {
    let mut b = vec![0u8; 64];
    b[..4].copy_from_slice(b"\x7fELF");
    b[4] = 2;
    b[5] = 1;
    b[16..18].copy_from_slice(&e_type.to_le_bytes());
    b[18..20].copy_from_slice(&0x3eu16.to_le_bytes());
    b
}

/// A PE header for x86_64, with the `IMAGE_FILE_DLL` flag or without it.
fn pe(dll: bool) -> Vec<u8> {
    let mut b = vec![0u8; 0x100];
    b[..2].copy_from_slice(b"MZ");
    b[60..64].copy_from_slice(&0x80u32.to_le_bytes());
    b[0x80..0x84].copy_from_slice(b"PE\0\0");
    b[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
    let characteristics: u16 = if dll { 0x2022 } else { 0x0022 };
    b[0x96..0x98].copy_from_slice(&characteristics.to_le_bytes());
    b
}

/// A runner that looks like a library (or executable) of `version`, after `header`; `fill`
/// tells two runners apart.
fn fake(header: Vec<u8>, version: Option<&str>, fill: u8) -> Vec<u8> {
    let mut b = header;
    b.extend(vec![fill; 3000]);
    if let Some(v) = version {
        b.extend(marker(v));
    }
    b.extend(vec![fill; 3000]);
    b
}

fn pack_of(path: PathBuf) -> Option<colibri_lang::pack::Pack> {
    let mut f = fs::File::open(path).unwrap();
    colibri_lang::pack::read_from(&mut f).unwrap()
}

const PROGRAM: &str = "fn main() {\n    print(1)\n}\n";

#[test]
fn a_library_is_written_from_a_library_runner() {
    let dir = Dir::new("write");
    dir.write("prog.colibri", PROGRAM);
    for (target, runner, name) in [
        ("linux-x86_64", fake(elf(3), Some(VERSION), 1), "prog.so"),
        (
            "windows-x86_64",
            fake(pe(true), Some(VERSION), 1),
            "prog.dll",
        ),
    ] {
        dir.write_bytes("runner", &runner);
        // The name of the output follows the target, as `.exe` does.
        let out = dir.colibri(&[
            "build",
            "prog.colibri",
            "--lib",
            "--target",
            target,
            "--runner",
            "runner",
        ]);
        assert_eq!(out.code, 0, "{target}: {}", out.stderr);
        let written = fs::read(dir.path(name)).unwrap();
        // The runner, whole and first, then the pack that a reader finds.
        assert!(written.starts_with(&runner), "{target}");
        assert!(written.len() > runner.len(), "{target}");
        let pack = pack_of(dir.path(name)).expect("the library holds a pack");
        assert_eq!(pack.name, "prog");
        assert_eq!(pack.cfg.os, target.split('-').next().unwrap());
        // With `-o`, the name is the user's.
        let out = dir.colibri(&[
            "build",
            "prog.colibri",
            "--lib",
            "--target",
            target,
            "--runner",
            "runner",
            "-o",
            "gain.plugin",
        ]);
        assert_eq!(out.code, 0, "{target}: {}", out.stderr);
        assert_eq!(
            fs::read(dir.path("gain.plugin")).unwrap(),
            written,
            "{target}"
        );
    }
}

#[test]
fn a_library_build_needs_a_library_runner() {
    let dir = Dir::new("needs");
    dir.write("prog.colibri", PROGRAM);
    // No runner: `colibri` is no library.
    let out = dir.colibri(&["build", "prog.colibri", "--lib", "-o", "x.so"]);
    assert_eq!(out.code, 1, "{}", out.stderr);
    assert!(
        out.stderr.contains("`--lib` needs `--runner"),
        "{}",
        out.stderr
    );
    assert!(!dir.path("x.so").exists());
    // `--web` is another kind of output.
    let out = dir.colibri(&["build", "prog.colibri", "--lib", "--web"]);
    assert_ne!(out.code, 0);
    assert!(out.stderr.contains("--web"), "{}", out.stderr);
}

#[test]
fn an_executable_is_not_a_library_runner_and_a_library_is_not_an_executable_runner() {
    let dir = Dir::new("kinds");
    dir.write("prog.colibri", PROGRAM);
    let cases: Vec<(&str, &str, bool, Vec<u8>, &str)> = vec![
        (
            "linux-x86_64",
            "an executable given to --lib",
            true,
            fake(elf(2), Some(VERSION), 1),
            "not a shared library for linux-x86_64",
        ),
        (
            "windows-x86_64",
            "a program given to --lib",
            true,
            fake(pe(false), Some(VERSION), 1),
            "not a shared library for windows-x86_64",
        ),
        (
            "windows-x86_64",
            "a dll given as an executable runner",
            false,
            fake(pe(true), Some(VERSION), 1),
            "not an executable for windows-x86_64",
        ),
        (
            "linux-x86_64",
            "a library of another version",
            true,
            fake(elf(3), Some("99.0.1"), 1),
            "99.0.1",
        ),
        (
            "linux-x86_64",
            "a library with no marker",
            true,
            fake(elf(3), None, 1),
            "does not say",
        ),
    ];
    for (target, what, lib, bytes, message) in cases {
        dir.write_bytes("runner", &bytes);
        let mut args = vec!["build", "prog.colibri", "-o", "x"];
        args.extend(["--target", target, "--runner", "runner"]);
        if lib {
            args.push("--lib");
        }
        let out = dir.colibri(&args);
        assert_eq!(out.code, 1, "{what}: {}", out.stderr);
        assert!(out.stderr.contains(message), "{what}: {}", out.stderr);
        assert!(!dir.path("x").exists(), "{what}");
    }
}

#[test]
fn a_library_that_is_already_a_built_program_is_not_a_runner() {
    let dir = Dir::new("again");
    dir.write("prog.colibri", PROGRAM);
    dir.write_bytes("runner", &fake(elf(3), Some(VERSION), 1));
    let args = |runner: &'static str, out: &'static str| {
        [
            "build",
            "prog.colibri",
            "--lib",
            "--target",
            "linux-x86_64",
            "--runner",
            runner,
            "-o",
            out,
        ]
    };
    let out = dir.colibri(&args("runner", "first.so"));
    assert_eq!(out.code, 0, "{}", out.stderr);
    let out = dir.colibri(&args("first.so", "second.so"));
    assert_eq!(out.code, 1, "{}", out.stderr);
    assert!(
        out.stderr.contains("built program already"),
        "{}",
        out.stderr
    );
}
