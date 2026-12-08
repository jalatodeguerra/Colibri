//! `path` through the real module: where `\` is a separator (Windows) and where it is a name byte
//! (everywhere else). The text logic of both is also unit-tested on every system in
//! `src/path.rs`; these tests check that the module is wired to the host's own answer.

use colibri_runtime as colibri;

fn output(source: &str) -> String {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    colibri_std::install(&mut vm).expect("installs");
    vm.load_source("app/main.colibri", source).expect("loads");
    vm.run_main().expect("runs");
    out.contents()
}

const PROGRAM: &str = r#"import path
fn main() {
    print(path.is_absolute("E:\\desarrollo\\x"))
    print(path.join("C:/cwd", "E:\\desarrollo\\x"))
    print(path.join("a", "b\\c"))
    print(path.normalize("C:\\a\\..\\b"))
    print(path.parent("C:\\a\\b"))
    print(path.file_name("C:\\a\\b.txt"))
    print(path.ext("C:\\a\\b.txt"))
    print(path.stem("C:\\a\\b.txt"))
    print(path.with_ext("C:\\a\\b.txt", "md"))
    print(path.split("\\\\host\\share\\x"))
    print(path.is_absolute("\\\\host\\share\\x"))
    print(path.from_native("C:\\a\\b"))
    print(path.to_native("C:/a/b"))
}
"#;

#[cfg(windows)]
#[test]
fn backslash_paths_are_absolute_and_joined_on_windows() {
    let expected = [
        "true",
        "E:/desarrollo/x",
        "a/b/c",
        "C:/b",
        "some(\"C:/a\")",
        "some(\"b.txt\")",
        "some(\"txt\")",
        "some(\"b\")",
        "C:/a/b.md",
        "[\"//host/share/\", \"x\"]",
        "true",
        "C:/a/b",
        "C:\\a\\b",
    ];
    assert_eq!(output(PROGRAM), expected.join("\n") + "\n");
}

#[cfg(not(windows))]
#[test]
fn backslash_stays_an_ordinary_character_off_windows() {
    let expected = [
        "false",
        "C:/cwd/E:\\desarrollo\\x",
        "a/b\\c",
        "C:\\a\\..\\b",
        "some(\"\")",
        "some(\"C:\\\\a\\\\b.txt\")",
        "some(\"txt\")",
        "some(\"C:\\\\a\\\\b\")",
        "C:\\a\\b.md",
        "[\"\\\\\\\\host\\\\share\\\\x\"]",
        "false",
        "C:\\a\\b",
        "C:/a/b",
    ];
    assert_eq!(output(PROGRAM), expected.join("\n") + "\n");
}
