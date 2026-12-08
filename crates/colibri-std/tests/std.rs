//! The standard library through the runtime API: installing it, capability gating, how
//! `import math` is resolved next to local files and dependencies, and a hermetic
//! [`StdConfig`]. The behaviour of each module is covered by the golden tests in
//! `tests/golden/std`.

use std::collections::BTreeMap;
use std::io::Cursor;

use colibri_runtime as colibri;
use colibri_std::{EnvSource, MODULES, ManualClock, StdConfig};

fn vm(caps: &[colibri::Cap]) -> (colibri::Vm, colibri::SharedBuffer) {
    let out = colibri::SharedBuffer::new();
    let mut builder = colibri::Vm::builder().stdout(Box::new(out.clone()));
    for cap in caps {
        builder = builder.allow(*cap);
    }
    let mut vm = builder.build();
    colibri_std::install(&mut vm).expect("installs");
    (vm, out)
}

fn run(vm: &mut colibri::Vm, source: &str) -> Result<(), colibri::Error> {
    vm.load_source("app/main.colibri", source)?;
    vm.run_main()
}

fn compile_error(vm: &mut colibri::Vm, source: &str) -> String {
    vm.load_source("app/main.colibri", source)
        .expect_err("should not compile")
        .render(false)
}

/// A child that waits and then creates `marker`, as the program and the Colibri list literal of
/// its arguments: `sh -c "sleep S; touch marker"` on Unix; on Windows `cmd` with `ping -n N
/// 127.0.0.1` as the sleep (about N-1 seconds; `timeout` fails without a console), each word
/// its own argument so that nothing depends on how `cmd` reads quotes.
fn sleep_then_touch(unix_seconds: &str, pings: u32, marker: &std::path::Path) -> (String, String) {
    let marker = colibri_text(&marker.to_string_lossy());
    if cfg!(windows) {
        (
            "cmd".to_string(),
            format!(
                "[\"/C\", \"ping\", \"-n\", \"{pings}\", \"127.0.0.1\", \">nul\", \"&\", \"echo\", \"x\", \">\", \"{marker}\"]"
            ),
        )
    } else {
        (
            "sh".to_string(),
            format!("[\"-c\", \"sleep {unix_seconds}; touch {marker}\"]"),
        )
    }
}

/// Text for the inside of a Colibri string literal: `\` and `{` are special there.
fn colibri_text(text: &str) -> String {
    text.replace('\\', "\\\\").replace('{', "\\{")
}

#[test]
fn every_module_installs_and_is_listed() {
    let (vm, _) = vm(&[]);
    let names = vm.module_names();
    assert_eq!(names[0], "host");
    let installed: Vec<&str> = names[1..]
        .iter()
        .map(|n| n.strip_prefix("std.").expect("a std module"))
        .collect();
    let mut wanted: Vec<&str> = MODULES.to_vec();
    let mut got = installed.clone();
    wanted.sort_unstable();
    got.sort_unstable();
    assert_eq!(got, wanted);
}

#[test]
fn installing_twice_is_an_error() {
    let (mut vm, _) = vm(&[]);
    assert!(colibri_std::install(&mut vm).is_err());
}

#[test]
fn without_install_there_is_no_standard_library() {
    let mut vm = colibri::Vm::builder().build();
    let err = compile_error(&mut vm, "import math\nfn main() {}\n");
    assert!(err.contains("no module `math`"), "{err}");
}

// ---- capabilities ----

/// A call in each module that reaches outside the program, and the capability it needs.
const GATED: &[(&str, &str, &str, colibri::Cap)] = &[
    ("fs", "fs.read", "fs.read(\"x\")", colibri::Cap::Fs),
    ("fs", "fs.write", "fs.write(\"x\", \"y\")", colibri::Cap::Fs),
    ("fs", "fs.exists", "fs.exists(\"x\")", colibri::Cap::Fs),
    ("fs", "fs.list", "fs.list(\"x\")", colibri::Cap::Fs),
    ("fs", "fs.open", "fs.open(\"x\")", colibri::Cap::Fs),
    ("fs", "fs.create", "fs.create(\"x\")", colibri::Cap::Fs),
    (
        "fs",
        "fs.open_append",
        "fs.open_append(\"x\")",
        colibri::Cap::Fs,
    ),
    (
        "fs",
        "fs.read_bytes",
        "fs.read_bytes(\"x\")",
        colibri::Cap::Fs,
    ),
    (
        "fs",
        "fs.remove_dir",
        "fs.remove_dir(\"x\")",
        colibri::Cap::Fs,
    ),
    (
        "fs",
        "fs.remove_tree",
        "fs.remove_tree(\"x\")",
        colibri::Cap::Fs,
    ),
    ("os", "os.env", "os.env(\"A\")", colibri::Cap::Os),
    ("os", "os.vars", "os.vars()", colibri::Cap::Os),
    (
        "os",
        "os.set_env",
        "os.set_env(\"A\", \"b\")",
        colibri::Cap::Os,
    ),
    (
        "os",
        "os.unset_env",
        "os.unset_env(\"A\")",
        colibri::Cap::Os,
    ),
    ("os", "os.exit", "os.exit(0)", colibri::Cap::Os),
    ("os", "os.temp_dir", "os.temp_dir()", colibri::Cap::Os),
    ("os", "os.cwd", "os.cwd()", colibri::Cap::Os),
    ("time", "time.sleep", "time.sleep(0.0)", colibri::Cap::Os),
    ("time", "time.unix", "time.unix()", colibri::Cap::Clock),
    (
        "datetime",
        "datetime.now",
        "datetime.now()",
        colibri::Cap::Clock,
    ),
    (
        "datetime",
        "datetime.now_local",
        "datetime.now_local()",
        colibri::Cap::Clock,
    ),
    ("io", "io.read_line", "io.read_line()", colibri::Cap::Os),
    ("io", "io.read_all", "io.read_all()", colibri::Cap::Os),
    #[cfg(feature = "http")]
    (
        "http",
        "http.get",
        "http.get(\"http://x\")",
        colibri::Cap::Net,
    ),
    #[cfg(feature = "http")]
    (
        "http",
        "http.post",
        "http.post(\"http://x\", \"b\")",
        colibri::Cap::Net,
    ),
    #[cfg(feature = "http")]
    (
        "http",
        "http.request",
        "http.request(\"GET\", \"http://x\", {:}, \"\")",
        colibri::Cap::Net,
    ),
];

#[test]
fn every_gated_function_is_refused_without_its_capability() {
    for (module, shown, call, cap) in GATED {
        let (mut vm, _) = vm(&[]);
        let source = format!("import {module}\nfn main() {{\n    let _ = {call}\n}}\n");
        let err = compile_error(&mut vm, &source);
        let wanted = format!(
            "`{shown}` needs the `{}` capability, which this host did not grant",
            cap.name()
        );
        assert!(err.contains(&wanted), "{call}: {err}");
        assert!(err.contains("app/main.colibri:3:"), "{call}: {err}");
    }
}

#[test]
fn the_other_capability_does_not_help() {
    for (module, _, call, cap) in GATED {
        // Everything but the one needed (`Os` implies `Clock`, so it is no "other" for it).
        let others: Vec<colibri::Cap> = [colibri::Cap::Fs, colibri::Cap::Os, colibri::Cap::Net]
            .into_iter()
            .filter(|c| c != cap && !(*cap == colibri::Cap::Clock && *c == colibri::Cap::Os))
            .collect();
        let (mut vm, _) = vm(&others);
        let source = format!("import {module}\nfn main() {{\n    let _ = {call}\n}}\n");
        assert!(
            vm.load_source("app/main.colibri", &source).is_err(),
            "{call}"
        );
    }
}

#[test]
fn a_granted_capability_makes_each_function_compile() {
    for (module, _, call, cap) in GATED {
        let (mut vm, _) = vm(&[*cap]);
        let source = format!("import {module}\nfn main() {{\n    let _ = {call}\n}}\n");
        // Compile only: running some of them would touch the machine.
        vm.load_source("app/main.colibri", &source)
            .unwrap_or_else(|e| panic!("{call}: {}", e.render(false)));
    }
}

#[test]
fn the_ungated_modules_need_no_capability() {
    let (mut vm, out) = vm(&[]);
    run(
        &mut vm,
        "import math\nimport path\nimport json\nimport str\nimport rand\nimport time\nimport io\nimport os\nfn main() {\n    print(math.floor(1.5))\n    print(path.join(\"a\", \"b\"))\n    print(json.encode(1))\n    print(str.repeat(\"x\", 2))\n    rand.seed(1)\n    print(rand.int(0, 1))\n    print(time.monotonic() >= 0)\n    io.write(\"w\\n\")\n    print(os.args())\n}\n",
    )
    .unwrap();
    assert_eq!(out.contents(), "1.0\na/b\nok(\"1\")\nxx\n0\ntrue\nw\n[]\n");
}

#[test]
fn an_ungranted_function_is_not_installed_at_all() {
    // The checker refuses every call, so the slot is never reached; a program that does not
    // call it loads fine.
    let (mut vm, out) = vm(&[]);
    run(
        &mut vm,
        "import fs\nfn main() {\n    if false {\n        print(fs.exists(\"x\"))\n    }\n}\n",
    )
    .expect_err("the call is still an error even when it cannot run");
    assert_eq!(out.contents(), "");
}

// ---- resolution ----

#[test]
fn a_local_file_with_the_name_of_a_std_module_makes_the_import_ambiguous() {
    let (mut vm, _) = vm(&[]);
    let err = vm
        .load_sources(&[
            ("app/main.colibri", "import math\nfn main() {}\n"),
            (
                "app/math.colibri",
                "pub fn double(x: int) -> int => x * 2\n",
            ),
        ])
        .unwrap_err()
        .render(false);
    assert!(err.contains("`import math` is ambiguous"), "{err}");
    assert!(err.contains("the file `app/math.colibri`"), "{err}");
    assert!(
        err.contains("the standard library module `std.math`"),
        "{err}"
    );
    assert!(err.contains("import std.math"), "{err}");
}

#[test]
fn the_std_prefix_picks_the_standard_library_whatever_files_exist() {
    let (mut vm, out) = vm(&[]);
    vm.load_sources(&[
        (
            "app/main.colibri",
            "import std.math\nfn main() {\n    print(math.floor(2.5))\n}\n",
        ),
        (
            "app/math.colibri",
            "pub fn floor(x: float) -> float => -1.0\n",
        ),
        (
            "app/std/math.colibri",
            "pub fn floor(x: float) -> float => -2.0\n",
        ),
    ])
    .unwrap();
    vm.run_main().unwrap();
    assert_eq!(out.contents(), "2.0\n");
}

#[test]
fn a_local_file_with_another_name_is_unaffected() {
    let (mut vm, out) = vm(&[]);
    vm.load_sources(&[
        (
            "app/main.colibri",
            "import math\nimport mymath\nfn main() {\n    print(math.floor(2.5))\n    print(mymath.double(4))\n}\n",
        ),
        ("app/mymath.colibri", "pub fn double(x: int) -> int => x * 2\n"),
    ])
    .unwrap();
    vm.run_main().unwrap();
    assert_eq!(out.contents(), "2.0\n8\n");
}

#[test]
fn a_dependency_named_like_a_std_module_is_ambiguous_until_the_prefix_is_used() {
    let files = |main: &'static str| {
        vec![
            ("app/main.colibri", main),
            (
                "app/colibri.toml",
                "[package]\nname = \"app\"\n\n[dependencies]\nmath = { path = \"deps/math\" }\n",
            ),
            ("app/deps/math/colibri.toml", "[package]\nname = \"math\"\n"),
            (
                "app/deps/math/lib.colibri",
                "pub fn floor(x: float) -> float => -1.0\n",
            ),
        ]
    };
    let (mut vm1, _) = vm(&[]);
    let err = vm1
        .load_sources(&files("import math\nfn main() {}\n"))
        .unwrap_err()
        .render(false);
    assert!(err.contains("`import math` is ambiguous"), "{err}");
    assert!(err.contains("the dependency `math`"), "{err}");
    let (mut vm2, out) = vm(&[]);
    vm2.load_sources(&files(
        "import std.math\nfn main() {\n    print(math.floor(2.5))\n}\n",
    ))
    .unwrap();
    vm2.run_main().unwrap();
    assert_eq!(out.contents(), "2.0\n");
}

#[test]
fn a_dependency_named_std_cannot_shadow_the_standard_library() {
    let (mut vm, out) = vm(&[]);
    vm.load_sources(&[
        (
            "app/main.colibri",
            "import std.math\nfn main() {\n    print(math.floor(2.5))\n}\n",
        ),
        (
            "app/colibri.toml",
            "[package]\nname = \"app\"\n\n[dependencies]\nstd = { path = \"deps/std\" }\n",
        ),
        ("app/deps/std/colibri.toml", "[package]\nname = \"std\"\n"),
        (
            "app/deps/std/math.colibri",
            "pub fn floor(x: float) -> float => -1.0\n",
        ),
    ])
    .unwrap();
    vm.run_main().unwrap();
    assert_eq!(out.contents(), "2.0\n");
}

#[test]
fn built_in_names_that_are_not_modules_say_how_to_use_them() {
    let (mut vm, _) = vm(&[]);
    for (module, wanted) in [(
        "task",
        "`task` is built in: use `task.run(...)` without importing it",
    )] {
        for path in [module.to_string(), format!("std.{module}")] {
            let err = compile_error(&mut vm, &format!("import {path}\nfn main() {{}}\n"));
            assert!(
                err.contains(&format!("module `{module}`")) && err.contains(wanted),
                "{path}: {err}"
            );
        }
    }
    let err = compile_error(&mut vm, "import std.nope\nfn main() {}\n");
    assert!(
        err.contains("the standard library has no module `nope`"),
        "{err}"
    );
    assert!(
        err.contains("the standard library modules are io, fs"),
        "{err}"
    );
}

// ---- the interface text ----

#[test]
fn the_interfaces_are_the_text_of_the_installed_modules() {
    let (mut vm, _) = vm(&[]);
    let interfaces = colibri_std::interfaces();
    assert_eq!(interfaces.len(), MODULES.len());
    for (name, interface) in MODULES.iter().zip(&interfaces) {
        let live = vm.std_module(name).interface_text();
        assert_eq!(interface.canonical_text(), live, "{name}");
        assert!(live.contains(&format!("module = \"std.{name}\"")), "{name}");
    }
    let fs = vm.std_module("fs").interface_text();
    assert!(fs.contains("caps = [\"fs\"]"), "{fs}");
    assert!(
        fs.contains("@requires(fs) fn read(path: str) -> Result[str]"),
        "{fs}"
    );
    let math = vm.std_module("math").interface_text();
    assert!(
        math.contains("const PI: float = 3.141592653589793"),
        "{math}"
    );
    let json = vm.std_module("json").interface_text();
    assert!(
        json.contains("@typed fn decode[T](text: str) -> Result[T]"),
        "{json}"
    );
    assert!(
        json.contains("fn encode[T](value: T) -> Result[str]"),
        "{json}"
    );
}

#[test]
fn a_program_checks_against_the_interfaces_without_a_vm() {
    let config = colibri::CheckConfig {
        interfaces: colibri_std::interfaces(),
        caps: colibri::CapSet::all(),
        ..colibri::CheckConfig::default()
    };
    let source = "import math\nimport fs\nimport json\nstruct P { x: int }\nfn main() {\n    print(math.sqrt(4.0))\n    print(fs.exists(\"a\"))\n    let p = json.decode[P](\"[]\")\n    print(math.nothing(1))\n}\n";
    let report = colibri::check_source_with("a.colibri", source, &config);
    let text = report.render(false);
    assert!(
        text.contains("`math` has no `nothing`") || text.contains("nothing"),
        "{text}"
    );
    assert_eq!(
        report.diagnostics.iter().filter(|d| d.is_error()).count(),
        1,
        "{text}"
    );
    // The grants are the config's: without `fs` the same source has a second error.
    let config = colibri::CheckConfig {
        caps: colibri::CapSet::none(),
        ..config
    };
    let report = colibri::check_source_with("a.colibri", source, &config);
    assert!(
        report
            .render(false)
            .contains("`fs.exists` needs the `fs` capability"),
        "{}",
        report.render(false)
    );
}

// ---- a hermetic world ----

#[test]
fn a_config_replaces_the_world() {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(out.clone()))
        .allow(colibri::Cap::Os)
        .build();
    colibri_std::install_with(
        &mut vm,
        StdConfig {
            clock: Box::new(ManualClock::new(100.0)),
            args: vec!["one".to_string()],
            env: EnvSource::Fixed(BTreeMap::from([("K".to_string(), "v".to_string())])),
            temp_dir: Some("/somewhere".into()),
            program_dir: None,
            seed: Some(5),
            stdin: Some(Box::new(Cursor::new("a\nb"))),
            local_offset: None,
            assets: None,
            web: false,
            signals: colibri_std::SignalMode::Host,
        },
    )
    .unwrap();
    run(
        &mut vm,
        "import os\nimport time\nimport rand\nimport io\nfn main() {\n    print(os.args())\n    print(os.env(\"K\"))\n    print(os.env(\"PATH\"))\n    print(os.temp_dir())\n    time.sleep(2.5)\n    print(time.now())\n    print(time.unix())\n    print(rand.int(0, 1000))\n    print(io.read_line())\n    print(io.read_line())\n    print(io.read_line())\n}\n",
    )
    .unwrap();
    let first_draw = colibri_std::Rng::from_seed(5).range(0, 1000).unwrap();
    assert_eq!(
        out.contents(),
        format!(
            "[\"one\"]\nsome(\"v\")\nnone\n/somewhere\n2.5\n102.5\n{first_draw}\nok(some(\"a\"))\nok(some(\"b\"))\nok(none)\n"
        )
    );
}

#[test]
fn the_same_seed_gives_the_same_numbers_in_every_vm() {
    let draw = || {
        let (mut vm, out) = vm(&[]);
        run(
            &mut vm,
            "import rand\nfn main() {\n    rand.seed(2024)\n    print([rand.int(0, 1000), rand.int(0, 1000), rand.int(0, 1000)])\n    print(rand.float())\n}\n",
        )
        .unwrap();
        out.contents()
    };
    assert_eq!(draw(), draw());
}

#[test]
fn exit_code_is_what_the_script_asked_for() {
    let (mut vm, out) = vm(&[colibri::Cap::Os]);
    assert_eq!(colibri_std::exit_code(&mut vm), None);
    let err = run(
        &mut vm,
        "import os\nfn main() {\n    defer print(\"bye\")\n    os.exit(7)\n}\n",
    )
    .unwrap_err();
    assert!(
        matches!(&err, colibri::Error::Panic { message, .. } if message == "the program exited with code 7"),
        "{err:?}"
    );
    assert_eq!(colibri_std::exit_code(&mut vm), Some(7));
    assert_eq!(out.contents(), "bye\n");
}

#[test]
fn a_manual_clock_only_moves_when_told() {
    let mut clock = ManualClock::new(10.0);
    use colibri_std::Clock;
    assert_eq!(clock.monotonic_nanos(), 0);
    clock.sleep(0.5);
    assert_eq!(clock.monotonic_nanos(), 500_000_000);
    assert_eq!(clock.unix_seconds(), 10.5);
    clock.sleep(f64::NAN);
    clock.sleep(-1.0);
    assert_eq!(clock.monotonic_nanos(), 500_000_000);
}

#[test]
fn the_system_clock_never_goes_back_and_sleep_waits() {
    use colibri_std::{Clock, SystemClock};
    let mut clock = SystemClock::new();
    let a = clock.monotonic_nanos();
    clock.sleep(0.01);
    let b = clock.monotonic_nanos();
    assert!(b >= a + 10_000_000, "{a} {b}");
}

// ---- files, only in a folder of the test's own ----

struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("colibri-std-{name}-{}", std::process::id()));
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

#[test]
fn files_are_written_and_read_in_a_scratch_folder() {
    let scratch = Scratch::new("files");
    let (mut vm, out) = vm(&[colibri::Cap::Fs]);
    let dir = scratch.0.to_string_lossy().replace('\\', "/");
    run(
        &mut vm,
        &format!(
            "import fs\nimport path\nfn main() -> Result[()] {{\n    let file = path.join(\"{dir}\", \"a.txt\")\n    fs.write(file, \"héllo\")?\n    print(fs.read(file)?)\n    print(fs.stat(file)?.size)\n    print(fs.read(path.join(\"{dir}\", \"nope\")).is_err())\n    return ok(())\n}}\n"
        ),
    )
    .unwrap();
    assert_eq!(out.contents(), "héllo\n6\ntrue\n");
    assert_eq!(
        std::fs::read_to_string(scratch.0.join("a.txt")).unwrap(),
        "héllo"
    );
}

#[test]
fn a_missing_file_is_an_err_with_the_path_and_the_reason() {
    let scratch = Scratch::new("missing");
    let (mut vm, out) = vm(&[colibri::Cap::Fs]);
    let dir = scratch.0.to_string_lossy().replace('\\', "/");
    run(
        &mut vm,
        &format!(
            "import fs\nfn main() {{\n    match fs.read(\"{dir}/gone.txt\") {{\n        ok(t) => print(t)\n        err(e) => print(e.message())\n    }}\n}}\n"
        ),
    )
    .unwrap();
    assert_eq!(
        out.contents(),
        format!("cannot read `{dir}/gone.txt`: no such file or directory\n")
    );
}

#[test]
fn read_line_strips_one_line_ending_and_no_more() {
    let (mut vm, out) = vm_with(
        StdConfig {
            stdin: Some(Box::new(Cursor::new("a\r\r\nb\r\n\n\r\nlast\r"))),
            ..StdConfig::default()
        },
        &[colibri::Cap::Os],
    );
    run(
        &mut vm,
        "import io\nfn main() {\n    for _ in 0..5 {\n        let line = io.read_line() or |e| { panic(e.message()) }\n        match line {\n            some(l) => print(l.len())\n            none => print(\"none\")\n        }\n    }\n}\n",
    )
    .unwrap();
    // "a\r" (one \r is part of the line), "b", "", "" (a blank "\r\n" line), "last\r" (no \n).
    assert_eq!(out.contents(), "2\n1\n0\n0\n5\n");
}

// ---- args, process and datetime under other configurations ----

fn vm_with(config: StdConfig, caps: &[colibri::Cap]) -> (colibri::Vm, colibri::SharedBuffer) {
    let out = colibri::SharedBuffer::new();
    let mut builder = colibri::Vm::builder().stdout(Box::new(out.clone()));
    for cap in caps {
        builder = builder.allow(*cap);
    }
    let mut vm = builder.build();
    colibri_std::install_with(&mut vm, config).expect("installs");
    (vm, out)
}

fn with_args(args: &[&str]) -> StdConfig {
    StdConfig {
        args: args.iter().map(|a| a.to_string()).collect(),
        ..StdConfig::default()
    }
}

#[test]
fn args_reads_flags_values_positionals_and_the_terminator() {
    let (mut vm, out) = vm_with(
        with_args(&[
            "-vq",
            "--out",
            "result.txt",
            "--level=3",
            "input.txt",
            "-5",
            "--",
            "--not-a-flag",
            "-v",
        ]),
        &[],
    );
    run(
        &mut vm,
        "import args\nfn main() {\n    print(args.flag(\"v\"))\n    print(args.flag(\"q\"))\n    print(args.flag(\"out\"))  // present, whether or not it takes a value\n    print(args.flag(\"not-a-flag\"))\n    print(args.value(\"out\"))\n    print(args.value(\"level\"))\n    print(args.value(\"missing\"))\n    print(args.positional())\n    print(args.positional_with([\"out\"]))\n    print(args.list().len())\n}\n",
    )
    .unwrap();
    assert_eq!(
        out.contents(),
        "true\ntrue\ntrue\nfalse\nsome(\"result.txt\")\nsome(\"3\")\nnone\n\
         [\"result.txt\", \"input.txt\", \"-5\", \"--not-a-flag\", \"-v\"]\n\
         [\"input.txt\", \"-5\", \"--not-a-flag\", \"-v\"]\n9\n"
    );
}

/// What a library user's host owns: with the default configuration `os.interrupted()` installs
/// nothing (the host's own handlers stay as they are) and gives a channel that never receives.
#[cfg(unix)]
#[test]
fn an_embedded_program_that_asks_for_signals_gets_a_quiet_channel_and_the_host_keeps_its_own() {
    fn handler_of(signal: i32) -> usize {
        // SAFETY: only asks for the current action (a null new one); `old` is a plain struct.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            assert_eq!(libc::sigaction(signal, std::ptr::null(), &mut old), 0);
            old.sa_sigaction
        }
    }
    let before = [handler_of(libc::SIGINT), handler_of(libc::SIGTERM)];
    let (mut vm, out) = vm_with(StdConfig::default(), &[colibri::Cap::Os]);
    run(
        &mut vm,
        "import os\nfn main() {\n    let signals = os.interrupted()\n    print(signals.try_recv())\n    print(task.select([signals], timeout: 0.05))\n}\n",
    )
    .unwrap();
    assert_eq!(out.contents(), "none\nnone\n");
    assert_eq!(
        before,
        [handler_of(libc::SIGINT), handler_of(libc::SIGTERM)]
    );
}

#[test]
fn args_check_refuses_an_unknown_option_and_names_a_close_one() {
    let source = "import args\nfn main() {\n    let r = args.check([\"quiet\", \"q\", \"v\"], [\"status\", \"n\"])\n    match r {\n        ok(_) => print(\"ok\")\n        err(e) => print(\"{e.as[args.Error]().expect(\"typed\") == args.Error.UnknownOption}: {e.message()}\")\n    }\n}\n";
    let cases: [(&[&str], &str); 5] = [
        (
            &["-qv", "--status", "5xx", "-n", "3", "file", "--", "--zzz"],
            "ok\n",
        ),
        (
            &["--staus", "5xx"],
            "true: unknown option `--staus` (did you mean `--status`?)\n",
        ),
        (&["-qz"], "true: unknown option `-z` in `-qz`\n"),
        (
            &["file", "--verbosity=3"],
            "true: unknown option `--verbosity`\n",
        ),
        (&[], "ok\n"),
    ];
    for (given, expected) in cases {
        let (mut vm, out) = vm_with(with_args(given), &[]);
        run(&mut vm, source).unwrap();
        assert_eq!(out.contents(), expected, "{given:?}");
    }
}

#[test]
fn the_local_time_zone_comes_from_the_config() {
    let config = StdConfig {
        clock: Box::new(ManualClock::new(0.0)),
        local_offset: Some(-3600),
        ..StdConfig::default()
    };
    let (mut vm, out) = vm_with(config, &[colibri::Cap::Os]);
    run(
        &mut vm,
        "import datetime\nfn main() {\n    print(datetime.to_iso(datetime.now_local()))\n    print(datetime.to_iso(datetime.to_local(datetime.now())))\n}\n",
    )
    .unwrap();
    assert_eq!(
        out.contents(),
        "1969-12-31T23:00:00-01:00\n1969-12-31T23:00:00-01:00\n"
    );
}

// Unix only: `sh`, `$VAR` and `pwd -P` (the folder with symlinks resolved); the same options are checked on every system by crates/colibri-cli/tests/process_options.rs and tests/golden/std/process_windows.colibri.
#[cfg(unix)]
#[test]
fn a_child_gets_the_variables_the_script_set_and_its_own_folder() {
    let scratch = Scratch::new("child");
    let dir = scratch.0.to_string_lossy().replace('\\', "/");
    let (mut vm, out) = vm(&[colibri::Cap::Os]);
    run(
    &mut vm,
    &format!(
        "import process\nimport os\nfn main() {{\n    os.set_env(\"A\", \"from-set-env\")\n    let mut o = process.options()\n    o.cwd = some(\"{dir}\")\n    o.env = {{ \"B\": \"from-options\" }}\n    let r = process.run_with(\"sh\", [\"-c\", \"echo $A $B; pwd -P\"], o) or |e| {{ panic(e.message()) }}\n    print(r.stdout)\n}}\n"
    ),
)
.unwrap();
    let real = std::fs::canonicalize(&scratch.0).unwrap();
    assert_eq!(
        out.contents(),
        format!("from-set-env from-options\n{}\n\n", real.display())
    );
}

// Unix only: `/usr/bin/env` lists the whole environment of the child (a fixed environment must not leak the host's variables, and the host surely has a `PATH`). macOS's `printenv` takes one name only, so the list is compared instead, sorted.
#[cfg(unix)]
#[test]
fn a_child_of_a_fixed_environment_gets_that_environment_and_nothing_of_the_hosts() {
    let (mut vm, out) = vm_with(
        StdConfig {
            env: EnvSource::Fixed(BTreeMap::from([
                ("K".to_string(), "fixed".to_string()),
                ("L".to_string(), "dropped".to_string()),
            ])),
            ..StdConfig::default()
        },
        &[colibri::Cap::Os],
    );
    run(
        &mut vm,
        "import process\nimport os\nfn main() {\n    os.set_env(\"L\", \"overridden\")\n    let mut o = process.options()\n    o.env = { \"M\": \"option\" }\n    let r = process.run_with(\"/usr/bin/env\", [], o) or |e| { panic(e.message()) }\n    print(r.stdout)\n}\n",
    )
    .unwrap();
    let contents = out.contents();
    let mut vars: Vec<&str> = contents.lines().filter(|l| !l.is_empty()).collect();
    vars.sort_unstable();
    assert_eq!(vars, ["K=fixed", "L=overridden", "M=option"]);
}

// Unix only: `/usr/bin/env` lists the child's environment. A variable the program unset is not in it, whether the process or the fixed environment has it, and a later `set_env` brings it back.
#[cfg(unix)]
#[test]
fn a_child_does_not_see_an_unset_variable() {
    let (mut vm, out) = vm_with(
        StdConfig {
            env: EnvSource::Fixed(BTreeMap::from([
                ("K".to_string(), "kept".to_string()),
                ("L".to_string(), "dropped".to_string()),
            ])),
            ..StdConfig::default()
        },
        &[colibri::Cap::Os],
    );
    run(
        &mut vm,
        "import process\nimport os\nfn main() {\n    os.unset_env(\"L\")\n    os.unset_env(\"PATH\")\n    print(os.env(\"L\"))\n    let r = process.run(\"/usr/bin/env\", []) or |e| { panic(e.message()) }\n    print(r.stdout)\n    os.set_env(\"L\", \"back\")\n    let r = process.run(\"/usr/bin/env\", []) or |e| { panic(e.message()) }\n    print(r.stdout)\n}\n",
    )
    .unwrap();
    let contents = out.contents();
    let mut parts = contents.split("\n\n");
    assert_eq!(parts.next().unwrap(), "none\nK=kept");
    assert_eq!(parts.next().unwrap().trim_end(), "K=kept\nL=back");
}

#[cfg(unix)]
#[test]
fn a_child_of_the_process_environment_does_not_see_an_unset_variable() {
    let (mut vm, out) = vm(&[colibri::Cap::Os]);
    run(
        &mut vm,
        "import process\nimport os\nfn main() {\n    print(os.env(\"HOME\") != none)\n    os.unset_env(\"HOME\")\n    print(os.env(\"HOME\"))\n    print(os.vars().contains_key(\"HOME\"))\n    let r = process.shell(\"echo [$HOME]\") or |e| { panic(e.message()) }\n    print(r.stdout)\n}\n",
    )
    .unwrap();
    assert_eq!(out.contents(), "true\nnone\nfalse\n[]\n\n");
}

// Unix only: a signal that ends a program exists only on Unix (Windows has exit codes only).
#[cfg(unix)]
#[test]
fn a_child_killed_by_a_signal_has_a_negative_status() {
    let (mut vm, out) = vm(&[colibri::Cap::Os]);
    run(
    &mut vm,
    "import process\nfn main() {\n    let r = process.shell(\"kill -9 $$\") or |e| { panic(e.message()) }\n    print(r.status)\n}\n",
)
.unwrap();
    assert_eq!(out.contents(), "-9\n");
}

#[test]
fn an_unfinished_child_is_killed_when_it_is_dropped() {
    let scratch = Scratch::new("dropped");
    let marker = scratch.0.join("marker");
    // The child waits about a second and then creates the marker, unless it was killed.
    let (program, args) = sleep_then_touch("1", 2, &marker);
    let (mut vm, _) = vm(&[colibri::Cap::Os]);
    run(
    &mut vm,
    &format!(
        "import process\nfn start() {{\n    let c = process.spawn(\"{program}\", {args}) or |e| {{ panic(e.message()) }}\n    print(c.id() > 0)\n}}\nfn main() {{\n    start()\n}}\n"
    ),
)
.unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert!(!marker.exists(), "the child outlived its handle");
}

// ---- process in coroutines ----

/// `process.run` waits on a background thread: a coroutine that is not waiting for the
/// program keeps running meanwhile (real clock; `sh` is on every platform the tests run on).
// Unix only: the child is an `sh` loop that polls for a marker file (a `cmd` loop needs `goto`/`timeout`, and `timeout` fails without a console); the Windows side of running a child beside coroutines is tests/golden/std/process_polling_windows.colibri.
#[cfg(unix)]
#[test]
fn coroutines_make_progress_while_a_child_process_runs() {
    // The child ends when the ticker has written a marker after its tenth tick, so the test
    // waits for a condition and not for a duration (timers on a loaded macOS runner sleep far
    // longer than asked). A blocked `Vm` never writes the marker: the child gives up after
    // twenty seconds and the count stays at one.
    let scratch = Scratch::new("progress");
    let marker = scratch
        .0
        .join("marker")
        .to_string_lossy()
        .replace('\\', "/");
    let (mut vm, out) = vm(&[colibri::Cap::Os, colibri::Cap::Fs]);
    run(
    &mut vm,
    &format!(
        r#"import process
import fs

let mut ticks = 0
let mut finished_at = 0

fn ticker() {{
while true {{
    ticks += 1
    if ticks == 10 {{
        let _ = fs.write("{marker}", "x")
    }}
    wait(0.001)
}}
}}

fn runner() -> int {{
let script = "i=0; while [ ! -f \"$1\" ] && [ $i -lt 1000 ]; do sleep 0.02; i=$((i+1)); done; echo done"
let r = process.run("sh", ["-c", script, "sh", "{marker}"]) or |e| {{ panic(e.message()) }}
finished_at = ticks
return r.status
}}

fn main() {{
let t = go ticker()
let r = go runner()
print(r.join())
t.cancel()
print(finished_at >= 10)
}}
"#
    ),
)
.unwrap();
    assert_eq!(out.contents(), "0\ntrue\n");
}

/// Two children started by two coroutines run at the same time.
#[test]
fn child_processes_of_different_coroutines_overlap() {
    // Each child sleeps `nap` seconds (`ping -n 5` is the four seconds a Windows console-less
    // `cmd` can sleep for, long enough that starting two `cmd`s on a busy machine does not
    // eat the margin); run one after the other they would take twice that.
    let (line, nap) = if cfg!(windows) {
        ("ping -n 5 127.0.0.1 >nul & echo {n}", 4.0)
    } else {
        ("sleep 0.4; echo {n}", 0.4)
    };
    let (mut vm, out) = vm(&[colibri::Cap::Os]);
    let start = std::time::Instant::now();
    run(
        &mut vm,
        &format!(
            r#"import process

fn one(n: int) -> str {{
let r = process.shell("{line}") or |e| {{ panic(e.message()) }}
return r.stdout.trim()
}}

fn main() {{
let a = go one(1)
let b = go one(2)
print(a.join() + b.join())
}}
"#
        ),
    )
    .unwrap();
    assert_eq!(out.contents(), "12\n");
    let took = start.elapsed();
    let limit = std::time::Duration::from_secs_f64(nap * 1.875);
    assert!(
        took < limit,
        "two {nap} s programs should overlap, took {took:?}"
    );
}

/// Cancelling the coroutine that waits for a program stops the program.
#[test]
fn cancelling_a_coroutine_stops_its_child_process() {
    let scratch = Scratch::new("cancel-child");
    let marker = scratch.0.join("marker");
    // The child waits and then creates the marker, unless it was stopped; the script looks
    // once the child would have been done.
    let (program, args) = sleep_then_touch("0.5", 2, &marker);
    let settle = if cfg!(windows) { 1.5 } else { 0.8 };
    let marker = colibri_text(&marker.to_string_lossy());
    let (mut vm, out) = vm(&[colibri::Cap::Os, colibri::Cap::Fs]);
    run(
        &mut vm,
        &format!(
            r#"import process
import fs

fn job() {{
let _ = process.run("{program}", {args})
print("never")
}}

fn main() {{
let c = go job()
wait(0.1)
c.cancel()
wait({settle})
print(fs.exists("{marker}"))
}}
"#
        ),
    )
    .unwrap();
    assert_eq!(out.contents(), "false\n");
}

// ---- ending a program and what it started ----

/// Colibri helpers for the tests below, Unix only: `pid_of` waits until a file holds a whole
/// line (the child writes it) and gives it, `gone` waits until no live process has that number
/// (a zombie that nobody collects counts as gone), `alive` looks once.
#[cfg(unix)]
const PID_HELPERS: &str = r#"import process
import fs

fn pid_of(path: str) -> str {
    let mut i = 0
    while i < 3000 {
        match fs.read(path) {
            ok(s) => {
                if s.ends_with("\n") {
                    return s.trim()
                }
            }
            err(_) => {}
        }
        wait(0.01)
        i += 1
    }
    panic("no pid in " + path)
}

fn alive(pid: str) -> bool {
    let script = "s=$(ps -o stat= -p \"$1\" 2>/dev/null); case \"$s\" in \"\"|Z*) exit 1;; *) exit 0;; esac"
    let r = process.run("sh", ["-c", script, "sh", pid]) or |e| { panic(e.message()) }
    return r.status == 0
}

fn gone(pid: str) -> bool {
    let mut i = 0
    while i < 1000 {
        if !alive(pid) {
            return true
        }
        wait(0.01)
        i += 1
    }
    return false
}

fn stop(pid: str) {
    let _ = process.run("kill", [pid])
}
"#;

/// Runs `items` (more functions) and `main` (the body of `fn main`) after the helpers, with `{DIR}` in it replaced by the
/// text of the scratch folder, and gives what it printed.
#[cfg(unix)]
fn run_with_pids(name: &str, items: &str, main: &str) -> String {
    let scratch = Scratch::new(name);
    let dir = colibri_text(&scratch.0.to_string_lossy());
    let (mut vm, out) = vm(&[colibri::Cap::Os, colibri::Cap::Fs]);
    let source = format!(
        "{PID_HELPERS}\n{}\nfn main() {{\n{}\n}}\n",
        items.replace("{DIR}", &dir),
        main.replace("{DIR}", &dir)
    );
    run(&mut vm, &source).unwrap();
    out.contents()
}

/// The child starts a grandchild that keeps the output pipes open for twenty seconds.
/// `kill` must come back when the child is dead, with the output written so far, and the
/// grandchild (not in the child's group) is not touched.
#[cfg(unix)]
#[test]
fn kill_does_not_wait_for_a_grandchild_that_holds_the_pipes() {
    let started = std::time::Instant::now();
    let printed = run_with_pids(
        "kill-grandchild",
        "",
        r#"
let c = process.spawn("sh", ["-c", "echo hi; sleep 20 & echo $! > {DIR}/gc; wait; true"]) or |e| { panic(e.message()) }
let pid = pid_of("{DIR}/gc")
let r = c.kill() or |e| { panic(e.message()) }
print(r.status != 0)
print(r.stdout)
print(alive(pid))
stop(pid)
"#,
    );
    assert_eq!(printed, "true\nhi\n\ntrue\n");
    // Without the fix this takes the twenty seconds of the grandchild.
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_secs(10), "took {took:?}");
}

/// With `group` the child has a process group of its own and `kill` ends all of it.
#[cfg(unix)]
#[test]
fn kill_ends_the_whole_group_with_the_group_option() {
    let started = std::time::Instant::now();
    let printed = run_with_pids(
        "kill-group",
        "",
        r#"
let mut o = process.options()
o.group = true
let c = process.spawn_with("sh", ["-c", "echo hi; sleep 20 & echo $! > {DIR}/gc; wait; true"], o) or |e| { panic(e.message()) }
let pid = pid_of("{DIR}/gc")
let r = c.kill() or |e| { panic(e.message()) }
print(r.stdout.trim())
print(gone(pid))
stop(pid)
"#,
    );
    assert_eq!(printed, "hi\ntrue\n");
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_secs(10), "took {took:?}");
}

/// Dropping a `Child` that has a group ends the group too.
#[cfg(unix)]
#[test]
fn dropping_a_child_with_a_group_ends_the_group() {
    let printed = run_with_pids(
        "drop-group",
        r#"
fn start_and_drop(o: process.Options) -> str {
    let c = process.spawn_with("sh", ["-c", "sleep 20 & echo $! > {DIR}/gc; wait; true"], o) or |e| { panic(e.message()) }
    return pid_of("{DIR}/gc")
}
"#,
        r#"
let mut o = process.options()
o.group = true
let pid = start_and_drop(o)
print(gone(pid))
stop(pid)
"#,
    );
    assert_eq!(printed, "true\n");
}

/// Cancelling the coroutine that waits in `run` ends the program and, with `group`, what it
/// started; without it the program itself is ended and a grandchild lives on.
#[cfg(unix)]
#[test]
fn cancelling_run_ends_the_group_with_the_group_option() {
    let printed = run_with_pids(
        "cancel-group",
        "",
        r#"
let mut o = process.options()
o.group = true
let h = go process.run_with("sh", ["-c", "echo $$ > {DIR}/sh; sleep 20 & echo $! > {DIR}/gc; wait; true"], o)
let sh = pid_of("{DIR}/sh")
let gc = pid_of("{DIR}/gc")
h.cancel()
print(gone(sh))
print(gone(gc))
stop(gc)
"#,
    );
    assert_eq!(printed, "true\ntrue\n");
}

#[cfg(unix)]
#[test]
fn cancelling_run_without_group_ends_only_the_program() {
    let printed = run_with_pids(
        "cancel-no-group",
        "",
        r#"
let h = go process.run("sh", ["-c", "echo $$ > {DIR}/sh; sleep 20 & echo $! > {DIR}/gc; wait; true"])
let sh = pid_of("{DIR}/sh")
let gc = pid_of("{DIR}/gc")
h.cancel()
print(gone(sh))
print(alive(gc))
stop(gc)
"#,
    );
    assert_eq!(printed, "true\ntrue\n");
}

/// The leader of a group may end while a member (a background job) still holds the pipes:
/// cancelling `run` must still end the member, so the leader stays uncollected until the pipes
/// are closed.
#[cfg(unix)]
#[test]
fn cancelling_run_ends_a_group_member_that_outlives_its_leader() {
    let printed = run_with_pids(
        "cancel-after-leader",
        "",
        r#"
let mut o = process.options()
o.group = true
let h = go process.run_with("sh", ["-c", "echo $$ > {DIR}/sh; sleep 20 & echo $! > {DIR}/gc; echo hi"], o)
let sh = pid_of("{DIR}/sh")
let gc = pid_of("{DIR}/gc")
print(gone(sh))
print(alive(gc))
h.cancel()
print(gone(gc))
stop(gc)
"#,
    );
    assert_eq!(printed, "true\ntrue\ntrue\n");
}

/// `try_wait` answers `none` without waiting while a member of the program's group holds the
/// pipes, and `kill` then still ends the group.
#[cfg(unix)]
#[test]
fn try_wait_does_not_wait_for_what_holds_the_pipes() {
    let started = std::time::Instant::now();
    let printed = run_with_pids(
        "try-wait-held",
        "",
        r#"
let mut o = process.options()
o.group = true
let c = process.spawn_with("sh", ["-c", "echo $$ > {DIR}/sh; echo hi; sleep 20 & echo $! > {DIR}/gc"], o) or |e| { panic(e.message()) }
let sh = pid_of("{DIR}/sh")
let gc = pid_of("{DIR}/gc")
print(gone(sh))
print(c.try_wait() or |e| { panic(e.message()) })
let r = c.kill() or |e| { panic(e.message()) }
print(r.stdout.trim())
print(gone(gc))
stop(gc)
"#,
    );
    assert_eq!(printed, "true\nnone\nhi\ntrue\n");
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_secs(10), "took {took:?}");
}

/// A `group` program leads a session of its own (no controlling terminal); by default it is in
/// ours. The system is asked in Rust (`getsid`), while the programs are still alive.
#[cfg(unix)]
#[test]
fn a_group_program_leads_a_session_of_its_own() {
    let scratch = Scratch::new("session");
    let dir = colibri_text(&scratch.0.to_string_lossy());
    let source = format!(
        r#"import process
import fs

fn main() {{
    let mut o = process.options()
    o.group = true
    let a = process.spawn_with("sleep", ["30"], o) or |e| {{ panic(e.message()) }}
    let b = process.spawn("sleep", ["30"]) or |e| {{ panic(e.message()) }}
    let _ = fs.write("{dir}/pids.tmp", "{{a.id()}} {{b.id()}}\n")
    let _ = fs.rename("{dir}/pids.tmp", "{dir}/pids")
    let mut i = 0
    while !fs.exists("{dir}/go") && i < 3000 {{
        wait(0.01)
        i += 1
    }}
}}
"#
    );
    // The `Vm` stays on its thread; the pids come back in a file.
    let worker = std::thread::spawn(move || {
        let (mut vm, _) = vm(&[colibri::Cap::Os, colibri::Cap::Fs]);
        run(&mut vm, &source)
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let line = loop {
        if let Ok(text) = std::fs::read_to_string(scratch.0.join("pids")) {
            break text;
        }
        assert!(std::time::Instant::now() < deadline, "no pids in time");
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let ids: Vec<libc::pid_t> = line
        .split_whitespace()
        .map(|n| n.parse().unwrap())
        .collect();
    // SAFETY: plain system calls on processes of this test.
    let (own, inherited, ours) =
        unsafe { (libc::getsid(ids[0]), libc::getsid(ids[1]), libc::getsid(0)) };
    std::fs::write(scratch.0.join("go"), "x").unwrap();
    worker.join().unwrap().unwrap();
    assert_eq!(own, ids[0], "a group program is its session's leader");
    assert_eq!(inherited, ours, "by default the session is ours");
}

/// A `Vm` that is embedded keeps the signals of its host: a `group` child must not make
/// the library install handlers for SIGINT and SIGTERM (`colibri run` does, see the
/// CLI's tests/signals.rs).
#[cfg(unix)]
#[test]
fn a_group_child_in_an_embedded_vm_installs_no_signal_handler() {
    let disposition = |signal: libc::c_int| {
        // SAFETY: reads the current action; `sigaction` is zeroed plain data.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            libc::sigaction(signal, std::ptr::null(), &mut old);
            old.sa_sigaction
        }
    };
    let before = (disposition(libc::SIGINT), disposition(libc::SIGTERM));
    let (mut vm, out) = vm(&[colibri::Cap::Os]);
    run(
        &mut vm,
        r#"import process

fn main() {
    let mut o = process.options()
    o.group = true
    let c = process.spawn_with("sleep", ["30"], o) or |e| { panic(e.message()) }
    let r = c.kill() or |e| { panic(e.message()) }
    print(r.status != 0)
}
"#,
    )
    .unwrap();
    assert_eq!(out.contents(), "true\n");
    let after = (disposition(libc::SIGINT), disposition(libc::SIGTERM));
    assert_eq!(before, after, "the host's signal handlers were replaced");
}

/// The same promptness where the grandchild is a `ping` of `cmd` (there is no group there:
/// only the program itself is ended).
#[cfg(windows)]
#[test]
fn kill_does_not_wait_for_a_grandchild_that_holds_the_pipes_windows() {
    let started = std::time::Instant::now();
    let (mut vm, out) = vm(&[colibri::Cap::Os]);
    run(
        &mut vm,
        r#"import process

fn main() {
    let c = process.spawn("cmd", ["/C", "ping", "-n", "30", "127.0.0.1"]) or |e| { panic(e.message()) }
    wait(0.5)
    let r = c.kill() or |e| { panic(e.message()) }
    print(r.status != 0)
}
"#,
    )
    .unwrap();
    assert_eq!(out.contents(), "true\n");
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_secs(10), "took {took:?}");
}

/// `run_bytes` and the `_bytes` methods of `Child` keep what is not UTF-8, which `run` turns
/// into U+FFFD (three bytes each).
#[cfg(unix)]
#[test]
fn bytes_output_keeps_what_is_not_utf8() {
    let (mut vm, out) = vm(&[colibri::Cap::Os]);
    run(
        &mut vm,
        r#"import process

fn main() {
    let args = ["-c", "printf '\\377\\376'; printf '\\200' >&2"]
    let text = process.run("sh", args) or |e| { panic(e.message()) }
    print(text.stdout.len())
    let b = process.run_bytes("sh", args) or |e| { panic(e.message()) }
    print("{b.status} {b.stdout.len()} {b.stdout[0]} {b.stdout[1]} {b.stderr.len()} {b.stderr[0]}")
    let c = process.spawn("sh", args) or |e| { panic(e.message()) }
    let j = c.join_bytes() or |e| { panic(e.message()) }
    print(j.stdout == b.stdout)
    let c2 = process.spawn("sh", args) or |e| { panic(e.message()) }
    let k = c2.kill_bytes() or |e| { panic(e.message()) }
    print(k.stdout.len() <= 2)
    let w = process.spawn("sh", ["-c", "printf '\\377'"]) or |e| { panic(e.message()) }
    let mut t = w.try_wait_bytes() or |e| { panic(e.message()) }
    while t == none {
        wait(0.01)
        t = w.try_wait_bytes() or |e| { panic(e.message()) }
    }
    match t {
        some(o) => print(o.stdout.len())
        none => print("none")
    }
}
"#,
    )
    .unwrap();
    assert_eq!(out.contents(), "6\n0 2 255 254 1 128\ntrue\ntrue\n1\n");
}

// ---- removed functions say what replaced them ----

#[test]
fn a_removed_function_names_its_replacement() {
    let cases = [
        ("fs", "size", "fs.stat(path)?.size"),
        ("fs", "modified", "fs.stat(path)?.modified"),
        ("fs", "remove_empty_dir", "fs.remove_dir"),
        ("str", "pad_left", "s.pad_left(width)"),
        ("str", "pad_right", "s.pad_right(width)"),
    ];
    for (module, item, hint) in cases {
        let (mut first, _) = vm(&[colibri::Cap::Fs]);
        // Qualified use, and a named import.
        let qualified = compile_error(
            &mut first,
            &format!("import {module}\nfn main() {{\n    let _ = {module}.{item}(\"x\")\n}}\n"),
        );
        assert!(
            qualified.contains(&format!("has no `{item}`")) && qualified.contains(hint),
            "{module}.{item}: {qualified}"
        );
        let (mut second, _) = vm(&[colibri::Cap::Fs]);
        let named = compile_error(
            &mut second,
            &format!("import {module}.{{{item}}}\nfn main() {{}}\n"),
        );
        assert!(named.contains(hint), "{module}.{{{item}}}: {named}");
    }
}

// Unix only: creating a symlink needs a privilege on Windows that a test cannot count on.
#[cfg(unix)]
#[test]
fn stat_follow_looks_through_a_symlink_and_stat_does_not() {
    let scratch = Scratch::new("stat-follow");
    let dir = scratch.0.to_string_lossy().replace('\\', "/");
    std::fs::write(scratch.0.join("target.txt"), "twelve bytes").unwrap();
    std::os::unix::fs::symlink(scratch.0.join("target.txt"), scratch.0.join("link")).unwrap();
    std::os::unix::fs::symlink(scratch.0.join("missing"), scratch.0.join("dangling")).unwrap();
    let (mut vm, out) = vm(&[colibri::Cap::Fs]);
    run(
        &mut vm,
        &format!(
            "import fs\nfn main() -> Result[()] {{\n    let direct = fs.stat(\"{dir}/link\")?\n    let through = fs.stat_follow(\"{dir}/link\")?\n    print(\"{{direct.kind}} {{through.kind}} {{through.size}}\")\n    print(fs.stat_follow(\"{dir}/dangling\").is_err())\n    print(fs.stat(\"{dir}/dangling\")?.kind)\n    return ok(())\n}}\n"
        ),
    )
    .unwrap();
    assert_eq!(out.contents(), "symlink file 12\ntrue\nsymlink\n");
}

// ---- typed errors (DESIGN §10.2) ----

#[test]
fn every_failing_module_declares_its_error_enum_and_keeps_the_erased_signatures() {
    let (mut vm, _) = vm(&[]);
    let expected = [
        (
            "fs",
            "enum Error { NotFound, PermissionDenied, AlreadyExists, NotADirectory, IsADirectory, DirectoryNotEmpty, InvalidData, Closed, WrongMode, Other }",
        ),
        #[cfg(feature = "http")]
        (
            "http",
            "enum Error { Timeout, Connect, Dns, Tls, InvalidUrl, TooLarge, Closed, LineTooLong, InvalidData, UnexpectedEnd, Other }",
        ),
        (
            "process",
            "enum Error { NotFound, PermissionDenied, Failed, Cancelled, InvalidDirectory, InvalidOptions, NotPiped, Closed, BrokenPipe, LineTooLong, InvalidData, UnexpectedEnd, Timeout, Other }",
        ),
        ("os", "enum Error { NotFound, PermissionDenied, Other }"),
        ("io", "enum Error { InvalidData, Other }"),
        ("regex", "enum Error { Syntax, TooBig }"),
        ("json", "enum Error { Syntax, Mismatch, Unsupported }"),
        (
            "datetime",
            "enum Error { OutOfRange, Syntax, InvalidPattern }",
        ),
        ("str", "enum Error { Empty, Invalid, OutOfRange }"),
        ("base64", "enum Error { Invalid }"),
        ("hex", "enum Error { Invalid }"),
        ("csv", "enum Error { Syntax, Shape, Separator }"),
        ("toml", "enum Error { Syntax, Mismatch, Unsupported }"),
        (
            "assets",
            "enum Error { NotFound, Invalid, InvalidData, Other }",
        ),
        ("log", "enum Error { InvalidLevel }"),
        (
            "args",
            "enum Error { UnknownOption, UnknownFlag, MissingValue, MissingRequired, InvalidInt, InvalidFloat, TooManyArgs, Other }",
        ),
        ("url", "enum Error { Syntax, Escape, NotAbsolute }"),
        (
            "gzip",
            "enum Error { Invalid, TooLarge, Argument, NotFound, PermissionDenied, Other }",
        ),
        (
            "zip",
            "enum Error { Invalid, Unsupported, Unsafe, TooLarge, NotFound, Argument, PermissionDenied, Other }",
        ),
        (
            "term",
            "enum Error { NotATerminal, EndOfInput, NotRaw, Other }",
        ),
    ];
    for (module, decl) in expected {
        let text = vm.std_module(module).interface_text();
        assert!(text.contains(decl), "{module}: {text}");
        // The functions still return the erased `Error`; the enum is recovered with `as`.
        assert!(!text.contains("-> Result[Error"), "{module}: {text}");
    }
    // `hash` has nothing that fails, so it has no `Error`.
    assert!(
        !vm.std_module("hash")
            .interface_text()
            .contains("enum Error")
    );
}

#[test]
fn the_error_enums_check_without_a_vm() {
    let config = colibri::CheckConfig {
        interfaces: colibri_std::interfaces(),
        caps: colibri::CapSet::all(),
        ..colibri::CheckConfig::default()
    };
    // `http` when this build has it; else another module with an `Error` of its own.
    let other = if cfg!(feature = "http") {
        "http"
    } else {
        "process"
    };
    let source = format!(
        "import fs\nimport {other}\nfn kind(e: Error) -> str {{\n    if e.is[fs.Error]() {{ return \"fs\" }}\n    match e.as[{other}.Error]() {{\n        some(k) => return \"{{k}}\"\n        none => return \"other\"\n    }}\n}}\nfn main() {{\n    print(kind(error(\"x\")))\n    print(fs.Error.NotFound == fs.Error.NotFound)\n}}\n"
    );
    let report = colibri::check_source_with("a.colibri", &source, &config);
    assert!(!report.has_errors(), "{}", report.render(false));
}

#[test]
fn modules_with_the_same_error_name_are_different_types() {
    let (mut vm, out) = vm(&[colibri::Cap::Fs, colibri::Cap::Os]);
    run(
        &mut vm,
        r#"import fs
import os
import process

fn main() {
    let a = fs.read("/colibri/no/such/file").err().expect("fails")
    let b = process.run("colibri-no-such-program", []).err().expect("fails")
    print("{a.is[fs.Error]()} {a.is[process.Error]()} {a.is[os.Error]()}")
    print("{b.is[fs.Error]()} {b.is[process.Error]()} {b.is[os.Error]()}")
    // Both are `NotFound`, but not the same value.
    print("{a.as[fs.Error]()} {b.as[process.Error]()}")
}
"#,
    )
    .unwrap();
    assert_eq!(
        out.contents(),
        "true false false\nfalse true false\nsome(NotFound) some(NotFound)\n"
    );
}

#[test]
fn a_typed_error_survives_context_and_main_prints_the_message() {
    let (mut vm, _) = vm(&[colibri::Cap::Fs]);
    let err = run(
        &mut vm,
        "import fs\nfn main() -> Result[()] {\n    let t = fs.read(\"/colibri/no/such/file\").context(\"loading\")?\n    print(t)\n    return ok(())\n}\n",
    )
    .unwrap_err();
    assert_eq!(
        err.render(false),
        "error: loading: cannot read `/colibri/no/such/file`: no such file or directory\n"
    );
}

#[test]
fn reading_input_that_is_not_text_is_an_io_invalid_data_error() {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(out.clone()))
        .allow(colibri::Cap::Os)
        .build();
    colibri_std::install_with(
        &mut vm,
        StdConfig {
            stdin: Some(Box::new(Cursor::new(vec![0xff, 0xfe, b'\n']))),
            ..StdConfig::default()
        },
    )
    .unwrap();
    run(
        &mut vm,
        "import io\nfn main() {\n    let e = io.read_line().err().expect(\"not text\")\n    print(e.as[io.Error]().expect(\"an io error\") == io.Error.InvalidData)\n    print(e.message())\n}\n",
    )
    .unwrap();
    assert_eq!(
        out.contents(),
        "true\ncannot read standard input: the data is not valid UTF-8 text\n"
    );
}

// ---- flushing standard output ----

/// A writer that holds what is written until `flush`, and keeps what each flush wrote out: the
/// shape of a pipe or a terminal behind a buffer.
#[derive(Clone, Default)]
struct Heldback {
    pending: std::rc::Rc<std::cell::RefCell<Vec<u8>>>,
    flushed: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
}

impl std::io::Write for Heldback {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.pending.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let bytes = std::mem::take(&mut *self.pending.borrow_mut());
        if !bytes.is_empty() {
            self.flushed
                .borrow_mut()
                .push(String::from_utf8_lossy(&bytes).into_owned());
        }
        Ok(())
    }
}

fn heldback_vm(stdin: &'static str) -> (colibri::Vm, Heldback) {
    let held = Heldback::default();
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(held.clone()))
        .allow(colibri::Cap::Os)
        .build();
    colibri_std::install_with(
        &mut vm,
        StdConfig {
            stdin: Some(Box::new(Cursor::new(stdin))),
            ..StdConfig::default()
        },
    )
    .unwrap();
    (vm, held)
}

#[test]
fn io_flush_writes_a_partial_line_through_before_the_program_ends() {
    let (mut vm, held) = heldback_vm("");
    run(
        &mut vm,
        "import io\nfn main() {\n    io.write(\"partial \")\n    io.flush()\n    io.write(\"rest\")\n}\n",
    )
    .unwrap();
    // The first flush carries exactly what was written before the call, the second is the end
    // of the program.
    assert_eq!(*held.flushed.borrow(), ["partial ", "rest"]);
}

#[test]
fn a_prompt_is_flushed_before_a_read_waits_for_input() {
    let (mut vm, held) = heldback_vm("answer\nmore\n");
    run(
        &mut vm,
        "import io\nfn main() {\n    io.write(\"> \")\n    let line = io.read_line()\n    print(\"got {line}\")\n    io.write(\"all> \")\n    let rest = io.read_all()\n    print(\"rest {rest}\")\n}\n",
    )
    .unwrap();
    assert_eq!(
        *held.flushed.borrow(),
        [
            "> ",
            "got ok(some(\"answer\"))\nall> ",
            "rest ok(\"more\\n\")\n"
        ]
    );
}

#[test]
fn the_end_of_a_program_flushes_a_partial_line() {
    let (mut vm, held) = heldback_vm("");
    run(
        &mut vm,
        "import io\nfn main() {\n    io.write(\"no newline\")\n}\n",
    )
    .unwrap();
    assert_eq!(*held.flushed.borrow(), ["no newline"]);
}

#[test]
fn io_flush_also_flushes_a_standard_error_that_buffers() {
    let flushes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    struct Counting(std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl std::io::Write for Counting {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }
    let (mut vm, _held) = heldback_vm("");
    colibri_std::set_stderr(&mut vm, Box::new(Counting(flushes.clone())));
    run(
        &mut vm,
        "import io\nfn main() {\n    io.eprint(\"x\")\n    io.flush()\n}\n",
    )
    .unwrap();
    assert_eq!(flushes.load(std::sync::atomic::Ordering::SeqCst), 1);
}

// ---- assets ----

/// An asset source in memory that remembers what it was asked for.
struct Held {
    files: Vec<(&'static str, &'static [u8])>,
    asked: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
}

impl colibri_std::AssetSource for Held {
    fn read(&mut self, path: &str) -> Result<Vec<u8>, colibri_std::AssetError> {
        self.asked.borrow_mut().push(format!("read {path}"));
        match self.files.iter().find(|(p, _)| *p == path) {
            Some((_, data)) => Ok(data.to_vec()),
            None if path == "broken" => Err(colibri_std::AssetError::Other("disk on fire".into())),
            None => Err(colibri_std::AssetError::NotFound("not here".into())),
        }
    }

    fn list(&mut self, dir: &str) -> Result<Vec<String>, colibri_std::AssetError> {
        self.asked.borrow_mut().push(format!("list {dir}"));
        Ok(vec!["a".to_string(), "sub/".to_string()])
    }
}

const ASSETS_PROGRAM: &str = r#"import assets
fn kind(e: Error) -> str {
    match e.as[assets.Error]() {
        some(k) => return "{k}"
        none => return "other"
    }
}
fn show(path: str) {
    match assets.read_bytes(path) {
        ok(b) => print("{path}: {b.len()}")
        err(e) => print("{path}: {kind(e)} / {e.message()}")
    }
}
fn main() {
    show("a.txt")
    show("missing")
    show("broken")
    show("../a.txt")
    show("/a.txt")
    show("a/./b")
    show("")
    match assets.read("bin") {
        ok(_) => print("bin: text")
        err(e) => print("bin: {kind(e)}")
    }
    print(assets.read("a.txt").expect("text"))
    print(assets.list("").expect("top"))
    print(assets.list("d/").expect("d"))
    match assets.list("../d") {
        ok(_) => print("list: ok")
        err(e) => print("list: {kind(e)}")
    }
}
"#;

#[test]
fn assets_come_from_the_source_the_host_gave_and_a_bad_path_never_reaches_it() {
    let asked = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let config = StdConfig {
        assets: Some(Box::new(Held {
            files: vec![("a.txt", b"hello"), ("bin", &[0xff, 0xfe])],
            asked: asked.clone(),
        })),
        ..StdConfig::default()
    };
    let (mut vm, out) = vm_with(config, &[]);
    run(&mut vm, ASSETS_PROGRAM).unwrap();
    assert_eq!(
        out.contents(),
        "a.txt: 5\n\
         missing: NotFound / cannot read asset `missing`: not here\n\
         broken: Other / cannot read asset `broken`: disk on fire\n\
         ../a.txt: Invalid / cannot read asset `../a.txt`: the path leaves the package folder with `..`\n\
         /a.txt: Invalid / cannot read asset `/a.txt`: the path is absolute: asset paths are relative to the package folder\n\
         a/./b: Invalid / cannot read asset `a/./b`: the path has a `.` piece\n\
         : Invalid / cannot read asset ``: the path is empty\n\
         bin: InvalidData\nhello\n[\"a\", \"sub/\"]\n[\"a\", \"sub/\"]\nlist: Invalid\n"
    );
    // Only well-formed paths were asked for; a folder is asked for without its slash.
    assert_eq!(
        *asked.borrow(),
        [
            "read a.txt",
            "read missing",
            "read broken",
            "read bin",
            "read a.txt",
            "list ",
            "list d"
        ]
    );
}

#[test]
fn a_vm_without_an_asset_source_has_no_assets() {
    let (mut vm, out) = vm_with(StdConfig::default(), &[]);
    run(
        &mut vm,
        "import assets\nfn main() {\n    print(assets.list(\"\").expect(\"top\"))\n    print(assets.read_bytes(\"x\").err().expect(\"no\").message())\n    print(assets.list(\"d\").err().expect(\"no\").message())\n}\n",
    )
    .unwrap();
    assert_eq!(
        out.contents(),
        "[]\ncannot read asset `x`: this program has no assets\ncannot list assets in `d`: this program has no assets\n"
    );
}

// ---- binary stdin, temporary folders, CPU count ----

#[test]
fn read_all_bytes_reads_input_that_is_not_text() {
    let data: Vec<u8> = vec![0x1f, 0x8b, 0x08, 0x00, 0xff, 0xfe, 0x00, b'\n', 0x80];
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(out.clone()))
        .allow(colibri::Cap::Os)
        .build();
    colibri_std::install_with(
        &mut vm,
        StdConfig {
            stdin: Some(Box::new(Cursor::new(data.clone()))),
            ..StdConfig::default()
        },
    )
    .unwrap();
    run(
        &mut vm,
        "import io\nfn main() {\n    let b = io.read_all_bytes().expect(\"bytes\")\n    print(b.len())\n    print(b[0])\n    print(b[4])\n    print(b[b.len() - 1])\n    print(io.read_all_bytes().expect(\"again\").len())\n}\n",
    )
    .unwrap();
    assert_eq!(out.contents(), "9\n31\n255\n128\n0\n");
}

#[test]
fn make_temp_dir_makes_a_new_folder_each_time_under_the_temp_dir() {
    // The folder this test works in is its own, so nothing is shared with another test.
    let base = std::env::temp_dir().join(format!(
        "colibri-mkdtemp-{}-{:x}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(out.clone()))
        .allow(colibri::Cap::Fs)
        .allow(colibri::Cap::Os)
        .build();
    colibri_std::install_with(
        &mut vm,
        StdConfig {
            temp_dir: Some(base.clone()),
            ..StdConfig::default()
        },
    )
    .unwrap();
    let result = run(
        &mut vm,
        "import fs\nimport os\nimport path\nfn main() {\n    let a = fs.make_temp_dir(\"job-\").expect(\"a\")\n    let b = fs.make_temp_dir(\"job-\").expect(\"b\")\n    print(a != b)\n    print(fs.is_dir(a) && fs.is_dir(b))\n    print(fs.list(a).expect(\"la\").len() + fs.list(b).expect(\"lb\").len())\n    print(path.parent(a).expect(\"parent\") == os.temp_dir())\n    print(path.file_name(a).expect(\"name\").starts_with(\"job-\"))\n    print(fs.make_temp_dir(\"a/b\").is_err())\n    fs.write(path.join(a, \"f.txt\"), \"x\").expect(\"write\")\n    fs.remove_tree(a).expect(\"cleanup\")\n    print(fs.exists(a))\n}\n",
    );
    let printed = out.contents();
    let listing = std::fs::read_dir(&base).unwrap().count();
    // Only the owner may enter the folder (what `mkdtemp` does), whatever the umask.
    #[cfg(unix)]
    for entry in std::fs::read_dir(&base).unwrap() {
        use std::os::unix::fs::PermissionsExt;
        let mode = entry.unwrap().metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{mode:o}");
    }
    let _ = std::fs::remove_dir_all(&base);
    result.unwrap_or_else(|e| panic!("{}", e.render(false)));
    assert_eq!(printed, "true\ntrue\n0\ntrue\ntrue\ntrue\nfalse\n");
    // `a` was removed by the program; `b` is still there and nothing else was made.
    assert_eq!(listing, 1);
}

#[test]
fn make_temp_dir_in_a_missing_temp_dir_is_an_fs_error() {
    let missing = std::env::temp_dir().join(format!("colibri-nodir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&missing);
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(out.clone()))
        .allow(colibri::Cap::Fs)
        .allow(colibri::Cap::Os)
        .build();
    colibri_std::install_with(
        &mut vm,
        StdConfig {
            temp_dir: Some(missing),
            ..StdConfig::default()
        },
    )
    .unwrap();
    run(
        &mut vm,
        "import fs\nfn main() {\n    let e = fs.make_temp_dir(\"x\").err().expect(\"fails\")\n    print(e.as[fs.Error]().expect(\"fs\") == fs.Error.NotFound)\n}\n",
    )
    .unwrap();
    assert_eq!(out.contents(), "true\n");
}

#[test]
fn cpu_count_is_at_least_one_and_what_the_system_reports() {
    let (mut vm, out) = vm(&[]);
    run(
        &mut vm,
        "import os\nfn main() {\n    print(os.cpu_count())\n}\n",
    )
    .unwrap();
    let expected = std::thread::available_parallelism().map_or(1, |n| n.get());
    assert_eq!(out.contents(), format!("{expected}\n"));
    assert!(expected >= 1);
}

#[test]
fn program_dir_is_what_the_host_says_and_an_error_when_it_says_nothing() {
    let source = "import os\nfn main() {\n    match os.program_dir() {\n        ok(d) => print(\"dir {d}\")\n        err(e) => print(\"{e.as[os.Error]().expect(\"typed\") == os.Error.NotFound}\")\n    }\n}\n";
    let (mut vm, out) = vm_with(StdConfig::default(), &[colibri::Cap::Os]);
    run(&mut vm, source).unwrap();
    assert_eq!(out.contents(), "true\n");
    let dir = std::env::temp_dir().join("app");
    let config = StdConfig {
        program_dir: Some(dir.clone()),
        ..StdConfig::default()
    };
    let (mut vm, out) = vm_with(config, &[colibri::Cap::Os]);
    run(&mut vm, source).unwrap();
    let shown = out.contents();
    let shown = shown.trim_end().strip_prefix("dir ").expect("a folder");
    assert_eq!(std::path::Path::new(shown).file_name(), dir.file_name());
}

#[test]
fn make_temp_dir_rejects_drive_prefix_traversal_and_control_chars() {
    let base = std::env::temp_dir().join(format!(
        "colibri-mkdtemp-bad-{}-{:x}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(out.clone()))
        .allow(colibri::Cap::Fs)
        .allow(colibri::Cap::Os)
        .build();
    colibri_std::install_with(
        &mut vm,
        StdConfig {
            temp_dir: Some(base.clone()),
            ..StdConfig::default()
        },
    )
    .unwrap();
    let res = run(
        &mut vm,
        "import fs\nfn main() {\n    for p in [\"C:evil\", \"c:\", \"..\", \"a..b\", \"a\\0b\", \"a\\nb\"] {\n        print(fs.make_temp_dir(p).is_err())\n    }\n}\n",
    );
    let _ = std::fs::remove_dir_all(&base);
    res.unwrap();
    assert_eq!(out.contents(), "true\ntrue\ntrue\ntrue\ntrue\ntrue\n");
}

#[test]
fn set_modified_far_before_epoch_never_panics() {
    let scratch = Scratch::new("set-modified");
    let file = scratch.0.join("f.txt");
    std::fs::write(&file, "x").unwrap();
    let path = colibri_text(&file.to_string_lossy().replace('\\', "/"));
    let (mut vm, out) = vm(&[colibri::Cap::Fs]);
    run(
        &mut vm,
        &format!(
            "import fs\nfn main() {{\n    let r = fs.set_modified(\"{path}\", -1.0e11)\n    print(r.is_ok() || r.is_err())\n}}\n"
        ),
    )
    .unwrap();
    assert_eq!(out.contents(), "true\n");
}

#[test]
fn zip_rejects_windows_illegal_chars_and_overlong_names_through_vm() {
    let (mut vm, out) = vm(&[]);
    run(
        &mut vm,
        r#"import str
import zip

fn main() {
    for bad in ["a<b", "a>b", "a\"b", "a|b", "a?b", "a*b"] {
        let r = zip.pack([zip.Member { name: bad, data: Bytes() }])
        print(r.is_err())
    }
    let long = str.repeat("a", 65536)
    let r = zip.pack([zip.Member { name: long, data: Bytes() }])
    print(r.is_err())
}
"#,
    )
    .unwrap();
    assert_eq!(out.contents(), "true\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\n");
}

#[test]
fn fs_walk_and_copy_tree_handle_deep_trees_iteratively() {
    let scratch = Scratch::new("deep-fs");
    let src = scratch.0.join("src");
    let mut cur = src.clone();
    for i in 0..120 {
        cur = cur.join(format!("d{i}"));
    }
    std::fs::create_dir_all(&cur).unwrap();
    std::fs::write(cur.join("leaf.txt"), "ok").unwrap();
    let dst = scratch.0.join("dst");
    let src_s = colibri_text(&src.to_string_lossy().replace('\\', "/"));
    let dst_s = colibri_text(&dst.to_string_lossy().replace('\\', "/"));
    let (mut vm, out) = vm(&[colibri::Cap::Fs]);
    run(
        &mut vm,
        &format!(
            "import fs\nfn main() -> Result[()] {{\n    fs.copy_tree(\"{src_s}\", \"{dst_s}\")?\n    let walked = fs.walk(\"{dst_s}\")?\n    print(walked.len())\n    print(walked[walked.len() - 1].ends_with(\"/leaf.txt\"))\n    return ok(())\n}}\n"
        ),
    )
    .unwrap();
    assert_eq!(out.contents(), "121\ntrue\n");
}

#[test]
fn hash_hmac_sha256_and_constant_time_eq_match_rfc4231_through_vm() {
    let (mut vm, out) = vm(&[]);
    run(
        &mut vm,
        r#"import hash
import hex

fn main() -> Result[()] {
    // RFC 4231 Test Case 1
    let k1 = hex.decode("0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b")?
    let d1 = "Hi There".to_bytes()
    let mac1 = hash.hmac_sha256(k1, d1)
    let hex1 = hash.hmac_sha256_hex(k1, d1)
    print(mac1.len())
    print(hex1)
    print(hex.encode(mac1) == hex1)

    // RFC 4231 Test Case 2
    print(hash.hmac_sha256_hex("Jefe".to_bytes(), "what do ya want for nothing?".to_bytes()))

    // RFC 4231 Test Case 6 (key > 64 bytes)
    let long_key = BytesBuilder()
    for _ in 0..131 {
        long_key.push(170)
    }
    print(hash.hmac_sha256_hex(
        long_key.to_bytes(),
        "Test Using Larger Than Block-Size Key - Hash Key First".to_bytes(),
    ))

    // constant_time_eq
    let expected = hex.decode(hex1)?
    let bad = hex.decode("b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff8")?
    print(hash.constant_time_eq(mac1, expected))
    print(hash.constant_time_eq(mac1, bad))
    print(hash.constant_time_eq(mac1, "short".to_bytes()))
    return ok(())
}
"#,
    )
    .unwrap_or_else(|e| panic!("{}", e.render(false)));
    assert_eq!(
        out.contents(),
        "32\n\
         b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7\n\
         true\n\
         5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843\n\
         60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54\n\
         true\n\
         false\n\
         false\n"
    );
}

#[test]
fn toml_encode_round_trips_and_refuses_invalid_values() {
    let (mut vm, out) = vm(&[]);
    run(
        &mut vm,
        r#"import json
import math
import toml

fn main() -> Result[()] {
    let src = "title = \"Colibri\"\ncount = 7\nratio = 2.5\n[server]\nhost = \"127.0.0.1\"\n[[items]]\nname = \"a\"\n[[items]]\nname = \"b\"\n"
    let doc = toml.parse(src)?
    let encoded = toml.encode(doc)?
    let reparsed = toml.parse(encoded)?
    print(doc == reparsed)
    print(toml.encode(json.Value.map({"a": json.Value.null()}))? == "")

    for bad in [
        json.Value.int(1),
        json.Value.null(),
        json.Value.map({"a": json.Value.list([json.Value.null()])}),
        json.Value.map({"f": json.Value.float(math.sqrt(-1.0))}),
        json.Value.map({"f": json.Value.float(1.0 / 0.0)}),
    ] {
        let e = toml.encode(bad).err().expect("refused")
        print(e.as[toml.Error]().expect("toml.Error") == toml.Error.Unsupported)
    }
    return ok(())
}
"#,
    )
    .unwrap_or_else(|e| panic!("{}", e.render(false)));
    assert_eq!(out.contents(), "true\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\n");
}

#[test]
fn the_clock_is_its_own_capability_and_os_implies_it() {
    let source = "import time\nimport datetime\nfn main() {\n    print(time.unix() > 0.0)\n    print(datetime.now().year > 2000)\n}\n";
    // `Clock` alone reads the clock, and does not open the rest of `os`.
    let (mut v, out) = vm(&[colibri::Cap::Clock]);
    run(&mut v, source).unwrap();
    assert_eq!(out.contents(), "true\ntrue\n");
    let (mut v2, _) = vm(&[colibri::Cap::Clock]);
    let err = compile_error(&mut v2, "import os\nfn main() {\n    let _ = os.cwd()\n}\n");
    assert!(err.contains("`os.cwd` needs the `os` capability"), "{err}");
    // `Os` keeps reading the clock, as it did before `Clock` existed.
    let (mut v3, out3) = vm(&[colibri::Cap::Os]);
    run(&mut v3, source).unwrap();
    assert_eq!(out3.contents(), "true\ntrue\n");
    // With neither, it is refused.
    let (mut v4, _) = vm(&[colibri::Cap::Fs]);
    assert!(compile_error(&mut v4, source).contains("`time.unix` needs the `clock` capability"));
}

#[test]
fn datetime_value_methods_work_and_match_module_functions() {
    let config = StdConfig {
        clock: Box::new(ManualClock::new(0.0)),
        local_offset: Some(-3600),
        ..StdConfig::default()
    };
    let (mut vm, out) = vm_with(config, &[]);
    let iface = vm.std_module("datetime").interface_text();
    assert!(iface.contains("impl DateTime {"), "{iface}");
    for sig in [
        "fn to_iso(self) -> str",
        "fn format(self, pattern: str) -> str",
        "fn to_unix(self) -> float",
        "fn to_utc(self) -> DateTime",
        "fn to_local(self) -> DateTime",
        "fn with_offset(self, seconds: int) -> DateTime",
        "fn add_seconds(self, seconds: float) -> DateTime",
        "fn add_days(self, days: int) -> DateTime",
        "fn diff(self, other: DateTime) -> float",
        "fn weekday(self) -> int",
        "fn day_of_year(self) -> int",
    ] {
        assert!(iface.contains(sig), "missing `{sig}` in:\n{iface}");
    }
    let docs = colibri_std::docs("datetime");
    for key in [
        "DateTime.to_iso",
        "DateTime.format",
        "DateTime.to_unix",
        "DateTime.to_utc",
        "DateTime.to_local",
        "DateTime.with_offset",
        "DateTime.add_seconds",
        "DateTime.add_days",
        "DateTime.diff",
        "DateTime.weekday",
        "DateTime.day_of_year",
    ] {
        assert!(docs.iter().any(|(k, _)| *k == key), "missing doc `{key}`");
    }

    run(
        &mut vm,
        r#"import datetime

fn main() -> Result[()] {
    let dt = datetime.new(2024, 2, 28, 23, 30, 0)?
    print(dt.to_iso())
    print(dt.format("%Y-%m-%d %H:%M:%S"))
    print(dt.format(pattern: "%F"))
    print(dt.to_unix())
    print(dt.weekday())
    print(dt.day_of_year())

    let shifted = dt.with_offset(3600)
    print(shifted.to_iso())
    print(shifted.to_utc() == dt)
    print(dt.to_local().to_iso())
    print(dt.with_offset(seconds: -18000).to_iso())

    let next_day = dt.add_days(2)
    print(next_day.to_iso())
    print(next_day.add_days(days: -1).to_iso())

    let later = dt.add_seconds(1800.5)
    print(later.to_iso())
    print(later.diff(dt))
    print(dt.diff(other: later))
    print(dt.add_days(1).add_seconds(seconds: 1800.0).to_utc().to_iso())
    return ok(())
}
"#,
    )
    .unwrap_or_else(|e| panic!("{}", e.render(false)));
    assert_eq!(
        out.contents(),
        "2024-02-28T23:30:00Z\n\
         2024-02-28 23:30:00\n\
         2024-02-28\n\
         1709163000.0\n\
         3\n\
         59\n\
         2024-02-29T00:30:00+01:00\n\
         true\n\
         2024-02-28T22:30:00-01:00\n\
         2024-02-28T18:30:00-05:00\n\
         2024-03-01T23:30:00Z\n\
         2024-02-29T23:30:00Z\n\
         2024-02-29T00:00:00.5Z\n\
         1800.5\n\
         -1800.5\n\
         2024-03-01T00:00:00Z\n"
    );
}

#[test]
fn url_value_methods_work_and_transform_immutably() {
    let (mut vm, out) = vm(&[]);
    let iface = vm.std_module("url").interface_text();
    assert!(iface.contains("impl Url {"), "{iface}");
    for sig in [
        "fn format(self) -> Result[str]",
        "fn query_params(self) -> Result[List[(str, str)]]",
        "fn query_map(self) -> Result[Map[str, str]]",
        "fn query_param(self, name: str) -> Option[str]",
        "fn with_path(self, path: str) -> Url",
        "fn with_query(self, query: Option[str]) -> Url",
        "fn with_fragment(self, fragment: Option[str]) -> Url",
    ] {
        assert!(iface.contains(sig), "missing `{sig}` in:\n{iface}");
    }
    let docs = colibri_std::docs("url");
    for key in [
        "Url.format",
        "Url.query_params",
        "Url.query_map",
        "Url.query_param",
        "Url.with_path",
        "Url.with_query",
        "Url.with_fragment",
    ] {
        assert!(docs.iter().any(|(k, _)| *k == key), "missing doc `{key}`");
    }

    run(
        &mut vm,
        r#"import url

fn main() -> Result[()] {
    let u = url.parse("https://example.com/v1/items?page=2&tag=a+b&tag=c#top")?
    print(u.format()?)
    print(u.query_params()?)
    print(u.query_map()?)
    print(u.query_param("page"))
    print(u.query_param(name: "tag"))
    print(u.query_param("missing"))

    let bare = url.parse("https://example.com")?
    print(bare.query_params()?)
    print(bare.query_map()?)
    print(bare.query_param("x"))

    let u2 = u.with_path("/v2/users")
    print(u2.format()?)
    let u3 = u2.with_query(some("q=rust"))
    print(u3.format()?)
    let u4 = u3.with_fragment(fragment: none)
    print(u4.format()?)
    let u5 = u4.with_path(path: "/clean").with_query(query: none).with_fragment(some("end"))
    print(u5.format()?)
    // Original value is unchanged.
    print(u.format()?)
    let bad = url.parse("https://example.com/?a=1&bad=%FF")?
    assert(bad.query_param("a") == some("1"))
    assert(bad.query_param("bad") == none)
    assert(bad.query_param("missing") == none)
    return ok(())
}
"#,
    )
    .unwrap_or_else(|e| panic!("{}", e.render(false)));
    assert_eq!(
        out.contents(),
        "https://example.com/v1/items?page=2&tag=a+b&tag=c#top\n\
         [(\"page\", \"2\"), (\"tag\", \"a b\"), (\"tag\", \"c\")]\n\
         {\"page\": \"2\", \"tag\": \"a b\"}\n\
         some(\"2\")\n\
         some(\"a b\")\n\
         none\n\
         []\n\
         {:}\n\
         none\n\
         https://example.com/v2/users?page=2&tag=a+b&tag=c#top\n\
         https://example.com/v2/users?q=rust#top\n\
         https://example.com/v2/users?q=rust\n\
         https://example.com/clean#end\n\
         https://example.com/v1/items?page=2&tag=a+b&tag=c#top\n"
    );
}

#[test]
fn csv_gzip_zip_default_parameters_work_omitted_positional_and_named() {
    let scratch = Scratch::new("defaults");
    let dir = colibri_text(&scratch.0.to_string_lossy().replace('\\', "/"));
    let (mut vm, out) = vm(&[colibri::Cap::Fs]);

    let csv_iface = vm.std_module("csv").interface_text();
    assert!(
        csv_iface
            .contains("fn parse(text: str, separator: str = \",\") -> Result[List[List[str]]]"),
        "{csv_iface}"
    );
    assert!(
        csv_iface.contains(
            "fn parse_rows(text: str, separator: str = \",\") -> Result[List[Map[str, str]]]"
        ),
        "{csv_iface}"
    );

    let gzip_iface = vm.std_module("gzip").interface_text();
    assert!(
        gzip_iface.contains("fn compress(data: Bytes, level: int = 6) -> Bytes"),
        "{gzip_iface}"
    );
    assert!(
        gzip_iface
            .contains("fn decompress(data: Bytes, max_bytes: int = 268435456) -> Result[Bytes]"),
        "{gzip_iface}"
    );
    assert!(
        gzip_iface.contains(
            "@requires(fs) fn decompress_file(from: str, to: str, max_bytes: int = 268435456) -> Result[()]"
        ),
        "{gzip_iface}"
    );

    let zip_iface = vm.std_module("zip").interface_text();
    assert!(
        zip_iface.contains(
            "fn read(data: Bytes, name: str, max_bytes: int = 268435456) -> Result[Bytes]"
        ),
        "{zip_iface}"
    );
    assert!(
        zip_iface.contains(
            "@requires(fs) fn read_file(path: str, name: str, max_bytes: int = 268435456) -> Result[Bytes]"
        ),
        "{zip_iface}"
    );
    assert!(
        zip_iface.contains(
            "@requires(fs) fn extract_file(path: str, folder: str, max_bytes: int = 268435456) -> Result[()]"
        ),
        "{zip_iface}"
    );

    run(
        &mut vm,
        &format!(
            r#"import csv
import fs
import gzip
import zip

fn main() -> Result[()] {{
    // csv.parse & csv.parse_rows: omitted, positional, named
    print(csv.parse("a,b\n1,2")?)
    print(csv.parse("a;b\n1;2", ";")?)
    print(csv.parse("a\tb\n1\t2", separator: "\t")?)
    print(csv.parse("a,b", ";;").err().expect("bad sep").as[csv.Error]() == some(csv.Error.Separator))
    print(csv.parse_rows("k,v\nx,1")?)
    print(csv.parse_rows("k;v\nx;1", ";")?)
    print(csv.parse_rows("k|v\nx|1", separator: "|")?)

    // gzip.compress, gzip.decompress, gzip.decompress_file
    let raw = "hello default parameters, hello default parameters!".to_bytes()
    let c_def = gzip.compress(raw)
    let c_pos = gzip.compress(raw, 0)
    let c_nam = gzip.compress(raw, level: 9)
    print(c_def == gzip.compress_level(raw, 6)?)
    print(c_pos.len() > c_nam.len())
    print(gzip.decompress(c_def)? == raw)
    print(gzip.decompress(c_pos, 1000)? == raw)
    print(gzip.decompress(c_nam, max_bytes: 1000)? == raw)
    print(gzip.decompress(c_def, max_bytes: 5).err().expect("too large").as[gzip.Error]() == some(gzip.Error.TooLarge))

    let gz_path = "{dir}/sample.gz"
    let out1 = "{dir}/out1.txt"
    let out2 = "{dir}/out2.txt"
    let out3 = "{dir}/out3.txt"
    fs.write_bytes(gz_path, c_def)?
    gzip.decompress_file(gz_path, out1)?
    gzip.decompress_file(gz_path, out2, 1000)?
    print(fs.read_bytes(out1)? == raw && fs.read_bytes(out2)? == raw)
    print(gzip.decompress_file(gz_path, out3, max_bytes: 5).err().expect("too large").as[gzip.Error]() == some(gzip.Error.TooLarge))

    // zip.read, zip.read_file, zip.extract_file
    let archive = zip.pack([zip.Member {{ name: "hi.txt", data: "hello zip".to_bytes() }}])?
    print(zip.read(archive, "hi.txt")?.to_str()?)
    print(zip.read(archive, "hi.txt", 100)?.to_str()?)
    print(zip.read(archive, "hi.txt", max_bytes: 100)?.to_str()?)
    print(zip.read(archive, "hi.txt", max_bytes: 3).err().expect("too large").as[zip.Error]() == some(zip.Error.TooLarge))

    let zip_path = "{dir}/sample.zip"
    fs.write_bytes(zip_path, archive)?
    print(zip.read_file(zip_path, "hi.txt")?.to_str()?)
    print(zip.read_file(zip_path, "hi.txt", 100)?.to_str()?)
    print(zip.read_file(zip_path, "hi.txt", max_bytes: 3).err().expect("too large").as[zip.Error]() == some(zip.Error.TooLarge))

    let ext1 = "{dir}/ext1"
    let ext2 = "{dir}/ext2"
    let ext3 = "{dir}/ext3"
    zip.extract_file(zip_path, ext1)?
    zip.extract_file(zip_path, ext2, 100)?
    print(fs.read("{dir}/ext1/hi.txt")? == "hello zip" && fs.read("{dir}/ext2/hi.txt")? == "hello zip")
    print(zip.extract_file(zip_path, ext3, max_bytes: 3).err().expect("too large").as[zip.Error]() == some(zip.Error.TooLarge))

    return ok(())
}}
"#
        ),
    )
    .unwrap_or_else(|e| panic!("{}", e.render(false)));
    assert_eq!(
        out.contents(),
        "[[\"a\", \"b\"], [\"1\", \"2\"]]\n\
         [[\"a\", \"b\"], [\"1\", \"2\"]]\n\
         [[\"a\", \"b\"], [\"1\", \"2\"]]\n\
         true\n\
         [{\"k\": \"x\", \"v\": \"1\"}]\n\
         [{\"k\": \"x\", \"v\": \"1\"}]\n\
         [{\"k\": \"x\", \"v\": \"1\"}]\n\
         true\n\
         true\n\
         true\n\
         true\n\
         true\n\
         true\n\
         true\n\
         true\n\
         hello zip\n\
         hello zip\n\
         hello zip\n\
         true\n\
         hello zip\n\
         hello zip\n\
         true\n\
         true\n\
         true\n"
    );
}

#[test]
fn the_http_feature_decides_whether_http_is_a_module() {
    // `default-features = false` leaves `http` (and `ureq`, `rustls`) out: see `no_http.rs`.
    assert_eq!(MODULES.contains(&"http"), cfg!(feature = "http"));
    let has_http_interface = colibri_std::interfaces()
        .iter()
        .any(|i| i.canonical_text().contains("module = \"std.http\""));
    assert_eq!(has_http_interface, cfg!(feature = "http"));
}
