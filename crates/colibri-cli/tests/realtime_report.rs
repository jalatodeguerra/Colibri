//! `colibri check --realtime-report` (real-time design 6.5): what each `@realtime` function uses,
//! calls and is refused, as text. The program is checked in a folder of its own with a relative
//! name, so the file names in the report are the same on every system.

use std::path::PathBuf;
use std::process::Output;

use colibri_runtime as colibri;

/// A folder of its own for one test, holding `files`.
fn folder(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("colibri-rt-report-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (file, text) in files {
        std::fs::write(dir.join(file), text).unwrap();
    }
    dir
}

fn check(dir: &PathBuf, args: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_colibri"))
        .current_dir(dir)
        .env("COLIBRI_HOME", dir.join("home"))
        .arg("check")
        .args(args)
        .output()
        .expect("the colibri binary runs")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace("\r\n", "\n")
}

const CLEAN: &str = "\
import math

@realtime
fn gain(x: float, k: float) -> float {
    return x * k
}

@realtime
fn run(a: float) -> float {
    let b = gain(a, 0.5)
    return math.sqrt(b)
}

fn main() {
    print(run(2.0))
}
";

#[test]
fn a_clean_program_lists_what_each_function_uses_and_calls() {
    let dir = folder("clean", &[("clean.colibri", CLEAN)]);
    let out = check(&dir, &["--realtime-report", "clean.colibri"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stderr), "");
    assert_eq!(
        text(&out.stdout),
        "\
@realtime report: 2 functions, 0 refusals (forms admitted: milestone M2 and earlier)

gain  (clean.colibri:3)
  forms:
    scalars and control flow [since M1]: 4 uses (first at line 5)
  calls: none
  host functions: none
  refusals: none

run  (clean.colibri:8)
  forms:
    scalars and control flow [since M1]: 4 uses (first at line 10)
    calls of @realtime functions [since M1]: 1 use (first at line 10)
    realtime host functions [since M1]: 1 use (first at line 11)
  calls: gain
  host functions: math.sqrt
  refusals: none
"
    );
    // Without the flag nothing is printed.
    let out = check(&dir, &["clean.colibri"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), "");
}

#[test]
fn refusals_are_listed_with_kind_line_and_hint_and_the_exit_code_is_the_checks() {
    let source = "\
@realtime
fn run(a: float) -> float {
    let xs = [1.0, 2.0]
    return xs[0] + a
}

fn main() {}
";
    let dir = folder("refused", &[("refused.colibri", source)]);
    let out = check(&dir, &["--realtime-report", "refused.colibri"]);
    assert_eq!(out.status.code(), Some(1), "refusals are errors");
    // The errors themselves are the diagnostics, on stderr, as without the flag.
    let stderr = text(&out.stderr);
    assert!(stderr.contains("a list literal is refused"), "{stderr}");
    let plain = check(&dir, &["refused.colibri"]);
    assert_eq!(plain.status.code(), Some(1));
    assert_eq!(text(&plain.stdout), "");
    assert_eq!(text(&plain.stderr), stderr);
    assert_eq!(
        text(&out.stdout),
        "\
@realtime report: 1 function, 1 refusal (forms admitted: milestone M2 and earlier)

run  (refused.colibri:1)
  forms:
    scalars and control flow [since M1]: 7 uses (first at line 3)
    list element, len [since M1]: 1 use (first at line 4)
    locals of a reference type [since M1]: 1 use (first at line 3)
  calls: none
  host functions: none
  refusals (1):
    line 3:14 [list_literal] a list literal is refused in the `@realtime` function `run`
      hint: build lists at `activate`; in the audio path read and write the elements of a list that already exists
"
    );
}

#[test]
fn a_program_with_no_realtime_function_says_so_in_one_line() {
    let dir = folder(
        "none",
        &[("none.colibri", "fn main() {\n    print(1)\n}\n")],
    );
    let out = check(&dir, &["--realtime-report", "none.colibri"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        text(&out.stdout),
        "@realtime report: no `@realtime` functions in this program\n"
    );
    assert_eq!(text(&out.stderr), "");
}

#[test]
fn a_program_with_other_errors_has_no_report_and_fails() {
    let source = "@realtime\nfn run() -> int {\n    return \"s\"\n}\nfn main() {}\n";
    let dir = folder("errors", &[("errors.colibri", source)]);
    let out = check(&dir, &["--realtime-report", "errors.colibri"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("expected `int`, found `str`"));
    assert_eq!(
        text(&out.stdout),
        "@realtime report: none, the program has errors that stop the pass\n"
    );
    // A program that cannot be read gets the same line.
    let out = check(&dir, &["--realtime-report", "missing.colibri"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stdout),
        "@realtime report: none, the program has errors that stop the pass\n"
    );
}

#[colibri::export(realtime)]
pub fn engine_gain(x: f64, k: f64) -> f64 {
    x * k
}

#[colibri::export]
pub fn engine_label(x: f64) -> f64 {
    x
}

#[test]
fn host_functions_marked_with_the_macro_are_listed_and_unmarked_ones_are_refused() {
    let mut vm = colibri::Vm::new();
    engine_gain::register(&mut vm).unwrap();
    engine_label::register(&mut vm).unwrap();
    let source = "\
@realtime
fn fine(a: float) -> float {
    return engine_gain(a, 2.0)
}

@realtime
fn bad(a: float) -> float {
    return engine_label(a)
}

fn main() {}
";
    let dir = folder(
        "host",
        &[
            ("engine.cbi", &vm.interface_text()),
            ("host.colibri", source),
        ],
    );
    let out = check(
        &dir,
        &[
            "--realtime-report",
            "--interface",
            "engine.cbi",
            "host.colibri",
        ],
    );
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let report = text(&out.stdout);
    assert!(
        report.contains("  host functions: engine_gain\n"),
        "{report}"
    );
    assert!(
        report.contains(
            "    line 8:12 [call_host] a call of the host function `engine_label`, which is not marked realtime, is refused in the `@realtime` function `bad`\n      hint: only host functions marked realtime can be called: `#[colibri::export(realtime)]` on a Rust function (`#[colibri(realtime)]` on a method), `.realtime()` on a registration, or `@realtime` in the interface file\n"
        ),
        "{report}"
    );
}

/// The fenced block of `kind` that follows `after` in `text`.
fn block_after<'a>(text: &'a str, after: &str, kind: &str) -> &'a str {
    let from = text.find(after).expect("the marker is in the page") + after.len();
    let open = format!("```{kind}\n");
    let start = text[from..]
        .find(&open)
        .expect("the block follows the marker")
        + from
        + open.len();
    let len = text[start..].find("```").expect("the block is closed");
    &text[start..start + len]
}

#[test]
fn the_report_in_the_guide_is_what_the_check_prints() {
    let page = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../guide/tools.md"),
    )
    .unwrap()
    .replace("\r\n", "\n");
    let program = block_after(&page, "### The `@realtime` report", "colibri,error");
    let report = block_after(&page, "the report is\n", "text");
    let dir = folder("guide", &[("filter.colibri", program)]);
    let out = check(&dir, &["--realtime-report", "filter.colibri"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(text(&out.stdout), report);
}
