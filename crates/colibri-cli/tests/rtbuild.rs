//! `colibri build-rt` (realtime design 9.4.3 a-c): a program in, an object and a pack out.
//!
//! The command is behind the `aot` feature (`cargo test -p colibri-lang --features aot --test
//! rtbuild`); without it the one test here is that the command says so.

use std::path::PathBuf;
use std::process::Output;

/// A folder of its own for one test. The program is built there with relative names, so the
/// pack, and with it the hash, is the same on every system.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str, files: &[(&str, &str)]) -> Dir {
        let dir = std::env::temp_dir().join(format!("colibri-rtb-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (file, text) in files {
            std::fs::write(dir.join(file), text).unwrap();
        }
        Dir(dir)
    }

    /// Runs `colibri build-rt`. A system that is not a target of an object (macOS) builds for
    /// x86-64 Linux: the object is only written and read there, and the gate checks it.
    fn colibri(&self, args: &[&str]) -> Output {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_colibri"));
        cmd.current_dir(&self.0)
            .env("COLIBRI_HOME", self.0.join("home"))
            .arg("build-rt")
            .args(args);
        if !args.contains(&"--target") && colibri_lang::rtbuild::host_triple().is_none() {
            cmd.args(["--target", "x86_64-unknown-linux-gnu"]);
        }
        cmd.output().expect("the colibri binary runs")
    }

    #[cfg(feature = "aot")]
    fn read(&self, name: &str) -> Vec<u8> {
        std::fs::read(self.0.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    fn exists(&self, name: &str) -> bool {
        self.0.join(name).exists()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace("\r\n", "\n")
}

#[cfg(not(feature = "aot"))]
#[test]
fn without_the_aot_feature_the_command_says_so() {
    let dir = Dir::new("noaot", &[("p.colibri", "fn f() -> int { return 1 }\n")]);
    let out = dir.colibri(&["p.colibri", "--object", "o", "--pack", "p", "--fn", "f"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).contains("`aot` feature"));
    assert!(!dir.exists("o") && !dir.exists("p"));
}

#[cfg(feature = "aot")]
mod aot {
    use super::*;

    /// A block processor with a counted loop, a runaway, an interface, a call of a realtime host
    /// function and a plain function.
    pub(super) const PROG: &str = "\
interface Block {
    @realtime fn process(self, x: float) -> float
}

class Gain { k: float }

impl Block for Gain {
    @realtime fn process(self, x: float) -> float {
        return x * self.k
    }
}

@realtime
fn total(n: int) -> int {
    let mut s = 0
    for i in 0..n {
        s += i
    }
    return s
}

@realtime
fn spin(n: int) -> int {
    let mut i = 0
    while i >= 0 {
        i += n
    }
    return i
}

@realtime
fn doubled(x: float) -> float {
    return twice(x) + 1.0
}

fn make() -> Gain {
    return Gain { k: 2.0 }
}

fn grab_make() {
    grab(make())
}
";

    pub(super) const ROOTS: [&str; 8] = [
        "--fn",
        "total",
        "--fn",
        "spin",
        "--fn",
        "doubled",
        "--implements",
        "Block:process",
    ];

    /// The arguments of one build into `o` and `p`.
    pub(super) fn args<'a>(extra: &[&'a str]) -> Vec<&'a str> {
        let mut a = vec!["prog.colibri", "--object", "o", "--pack", "p"];
        a.extend(ROOTS);
        a.extend(extra);
        a
    }

    /// The interface file of the host functions `grab` and `twice` that `PROG` calls: the host of
    /// a test hands the program's objects to itself through `grab`; `twice` is a realtime host
    /// function, which compiled code calls through a shim.
    pub(super) fn write_host_interface(dir: &Dir) {
        let mut vm = colibri_runtime::Vm::builder().build();
        register_host(&mut vm, |_| {});
        vm.write_interface(dir.0.join("host.cbi")).unwrap();
    }

    /// The host functions of `PROG`, with `grab` doing what `on_grab` does.
    pub(super) fn register_host(
        vm: &mut colibri_runtime::Vm,
        on_grab: impl Fn(colibri_runtime::Value) + 'static,
    ) {
        vm.register_fn("grab", on_grab).unwrap();
        vm.register_fn_named("twice", ["x"], |x: f64| 2.0 * x)
            .unwrap()
            .realtime();
    }

    pub(super) fn built(dir: &Dir, extra: &[&str]) -> Output {
        if !dir.exists("host.cbi") {
            write_host_interface(dir);
        }
        let mut extra = extra.to_vec();
        extra.extend(["--interface", "host.cbi"]);
        let extra = &extra[..];
        let out = dir.colibri(&args(extra));
        assert!(
            out.status.success(),
            "build-rt failed:\n{}",
            text(&out.stderr)
        );
        out
    }

    /// The program hash the command printed.
    pub(super) fn hash_of(out: &Output) -> String {
        text(&out.stderr)
            .lines()
            .find_map(|l| l.trim().strip_prefix("program hash "))
            .map(str::to_string)
            .unwrap_or_else(|| panic!("no hash in:\n{}", text(&out.stderr)))
    }

    #[test]
    fn the_same_inputs_give_the_same_two_files() {
        let one = Dir::new("same1", &[("prog.colibri", PROG)]);
        let two = Dir::new("same2", &[("prog.colibri", PROG)]);
        let a = built(&one, &[]);
        let b = built(&two, &[]);
        assert_eq!(one.read("o"), two.read("o"), "the object");
        assert_eq!(one.read("p"), two.read("p"), "the pack");
        assert_eq!(hash_of(&a), hash_of(&b));
        // Again in the same folder, over the files that are there.
        let c = built(&one, &[]);
        assert_eq!(hash_of(&a), hash_of(&c));
        assert_eq!(one.read("o"), two.read("o"));
        // What it said: the entries with their budgets, the stack bound.
        let said = text(&a.stderr);
        assert!(said.contains("4 entries"), "{said}");
        // The host slot of the table that `twice` is in, by name and signature.
        assert!(
            said.contains("host shim 0 (slot 256): host.twice fn(Float) -> Float"),
            "{said}"
        );
        assert!(
            said.contains("entry total (key 0, role 1): budget"),
            "{said}"
        );
        assert!(said.contains("entry Gain.process"), "{said}");
        assert!(said.contains("stack bound"), "{said}");
        // The output is an object and a pack, and the pack reads back.
        let pack = colibri_pack::Pack::from_bytes(&one.read("p")).expect("a pack");
        assert!(pack.files.iter().any(|f| f.path == "prog.colibri"));
    }

    #[test]
    fn the_hash_follows_the_program_and_every_option() {
        let dir = Dir::new("hashes", &[("prog.colibri", PROG)]);
        let base = hash_of(&built(&dir, &[]));
        let mut seen = vec![("base".to_string(), base)];
        for flags in [
            &["--no-budget"][..],
            &["--no-vectorize"],
            &["--no-inline"],
            &["--no-promote"],
            &["--tsan"],
            &["--rt-audit"],
            &["--budget-safety", "8"],
            &["--budget-base", "100"],
            &["--budget-frames-fn", "host.frames"],
            &["--budget-buffer-len", "frames"],
            &["--budget-unknown-trip", "1000"],
            &["--budget-max", "1000000"],
        ] {
            seen.push((flags.join(" "), hash_of(&built(&dir, flags))));
        }
        // Another program.
        std::fs::write(dir.0.join("prog.colibri"), PROG.replace("2.0", "3.0")).unwrap();
        seen.push(("another program".to_string(), hash_of(&built(&dir, &[]))));
        for (i, (a, ha)) in seen.iter().enumerate() {
            for (b, hb) in &seen[i + 1..] {
                assert_ne!(ha, hb, "`{a}` and `{b}` have the same hash");
            }
        }
        // Options that change nothing in the object (the object's own limit, where it is
        // written) leave it as it was.
        std::fs::write(dir.0.join("prog.colibri"), PROG).unwrap();
        assert_eq!(
            hash_of(&built(&dir, &["--stack-limit", "100000"])),
            seen[0].1
        );
    }

    /// A block processor with a loop over its fields, around `body`.
    fn field_loop_program(body: &str) -> String {
        format!(
            "import math\n\
             interface Block {{ @realtime fn process(self, x: float) -> float }}\n\
             class Osc {{ phase: float, inc: float, out: float, n: int }}\n\
             impl Block for Osc {{\n    @realtime fn process(self, x: float) -> float {{\n        \
             for i in 0..8 {{\n{body}\n            self.phase = self.phase + self.inc\n        }}\n        \
             return self.out + x\n    }}\n}}\n"
        )
    }

    /// What `build-rt` says about the fields it promoted in a block processor with this loop body
    /// (`None` when it says nothing: nothing was promoted).
    fn promoted_in(name: &str, target: &str, body: &str) -> Option<String> {
        let dir = Dir::new(name, &[("p.colibri", &field_loop_program(body))]);
        let out = dir.colibri(&[
            "--target",
            target,
            "p.colibri",
            "--object",
            "o",
            "--pack",
            "p",
            "--implements",
            "Block:process",
        ]);
        let said = text(&out.stderr);
        assert!(out.status.success(), "build-rt failed:\n{said}");
        said.lines()
            .find(|l| l.contains("promoted to registers"))
            .map(|l| l.trim().to_string())
    }

    /// The standard `math` functions that the compiler lowers through the run-time table are
    /// pure wrappers (no memory, no fault) except `gcd`, which writes the fault record: a loop
    /// with the first is promoted, a loop with `gcd` is not (row 19).
    #[test]
    fn math_calls_in_a_field_loop_are_promoted_across_except_gcd() {
        // phase and inc are read, out is read and written, n is an integer counter. The three
        // floats are promoted across the calls on Windows x64 and aarch64, not on System V
        // x86-64 (where they would only be spilled); the counter everywhere.
        let pure_body = "            self.out = self.out + math.floor(self.phase * 3.0) + math.log(self.phase + 2.0, 2.0)\n\
             \x20           self.out = self.out + math.fract(self.inc * 5.0) + self.phase.sin() + self.out.min(1.0)\n\
             \x20           self.n = self.n + 1";
        for (target, fields) in [
            ("x86_64-unknown-linux-gnu", 1),
            ("x86_64-pc-windows-msvc", 4),
            ("aarch64-unknown-linux-gnu", 4),
        ] {
            let pure = promoted_in("pure", target, pure_body);
            let want = format!(
                "{fields} class field{} promoted to registers in 1 function",
                if fields == 1 { "" } else { "s" }
            );
            assert_eq!(pure.as_deref(), Some(want.as_str()), "{target}");
            // `gcd` can fault and takes the block: a barrier on every target.
            let gcd = promoted_in(
                "gcd",
                target,
                "            self.n = self.n + math.gcd(self.n, 12)\n\
                 \x20           self.out = self.out + self.phase.sin()",
            );
            assert_eq!(gcd, None, "{target}");
        }
    }

    #[test]
    fn a_form_that_cannot_be_compiled_is_an_error_that_names_where_and_writes_nothing() {
        // The checker admits what the compiler lowers (a root is `@realtime`), with one gap this
        // test uses: a realtime host function may take a handle, and a shim has no C signature
        // for one yet (the bindings of a plug-in host package will give it).
        struct HostBox;
        impl colibri_runtime::HostType for HostBox {
            const NAME: &'static str = "HostBox";
            fn describe(d: &mut colibri_runtime::TypeBuilder<'_, Self>) {
                d.method("read", [], |_: &HostBox| 1i64).realtime();
            }
        }
        let dir = Dir::new(
            "refused",
            &[(
                "prog.colibri",
                "@realtime\nfn fine(a: int) -> int { return a }\n\n@realtime\nfn bad() -> int {\n    return make_box().read()\n}\n",
            )],
        );
        let mut vm = colibri_runtime::Vm::builder().build();
        vm.register_type::<HostBox>().unwrap();
        vm.register_fn("make_box", || HostBox).unwrap().realtime();
        vm.write_interface(dir.0.join("levels.cbi")).unwrap();
        let out = dir.colibri(&[
            "prog.colibri",
            "--object",
            "o",
            "--pack",
            "p",
            "--interface",
            "levels.cbi",
            "--fn",
            "fine",
            "--fn",
            "bad",
        ]);
        assert_eq!(out.status.code(), Some(1));
        let said = text(&out.stderr);
        // The function, the line, the pc and the instruction between brackets.
        assert!(said.contains("not compilable: bad: line 6: pc "), "{said}");
        assert!(said.contains("a `Value::Host` is never"), "{said}");
        let at = said.find("bad: line ").unwrap_or_else(|| panic!("{said}"));
        let rest = &said[at..];
        assert!(rest.contains(": pc "), "{said}");
        let after_pc = &rest[rest.find(": pc ").unwrap() + 5..];
        let digits = after_pc.chars().take_while(char::is_ascii_digit).count();
        assert!(digits > 0, "{said}");
        assert!(after_pc[digits..].starts_with(" ("), "{said}");
        assert!(!dir.exists("o") && !dir.exists("p"), "nothing is written");
    }

    #[test]
    fn a_program_with_errors_and_a_bad_request_are_refused_before_anything_is_written() {
        let dir = Dir::new(
            "bad",
            &[
                ("prog.colibri", PROG),
                ("broken.colibri", "fn f() -> int { return \"x\" }\n"),
            ],
        );
        write_host_interface(&dir);
        let run = |args: &[&str]| {
            let mut args = args.to_vec();
            args.extend(["--interface", "host.cbi"]);
            let out = dir.colibri(&args);
            assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
            assert!(!dir.exists("o") && !dir.exists("p"));
            text(&out.stderr)
        };
        let said = run(&[
            "broken.colibri",
            "--object",
            "o",
            "--pack",
            "p",
            "--fn",
            "f",
        ]);
        assert!(said.contains("Error"), "{said}");
        let said = run(&["prog.colibri", "--object", "o", "--pack", "p"]);
        assert!(said.contains("no root"), "{said}");
        let said = run(&[
            "prog.colibri",
            "--object",
            "o",
            "--pack",
            "p",
            "--fn",
            "nope",
        ]);
        assert!(said.contains("no function `nope`"), "{said}");
        let said = run(&[
            "prog.colibri",
            "--object",
            "o",
            "--pack",
            "p",
            "--implements",
            "Nope:process",
        ]);
        assert!(said.contains("no interface `Nope`"), "{said}");
        let said = run(&[
            "prog.colibri",
            "--object",
            "o",
            "--pack",
            "p",
            "--fn",
            "total",
            "--target",
            "riscv64-unknown-linux-gnu",
        ]);
        assert!(said.contains("not a target"), "{said}");
        let said = run(&[
            "prog.colibri",
            "--object",
            "same",
            "--pack",
            "same",
            "--fn",
            "total",
        ]);
        assert!(said.contains("same file"), "{said}");
        let said = run(&[
            "prog.colibri",
            "--object",
            "o",
            "--pack",
            "p",
            "--fn",
            "total",
            "--stack-limit",
            "1",
        ]);
        assert!(said.contains("stack"), "{said}");
        let said = run(&[
            "prog.colibri",
            "--object",
            "o",
            "--pack",
            "p",
            "--fn",
            "total",
            "--budget-buffer-len",
            "bytes",
        ]);
        assert!(said.contains("frames"), "{said}");
    }

    #[test]
    fn the_budget_of_each_entry_is_derived_and_the_flags_replace_or_remove_it() {
        let dir = Dir::new("budget", &[("prog.colibri", PROG)]);
        let derived = text(&built(&dir, &[]).stderr);
        // `total` loops `n` times, which is not known: the policy's unknown trip counts.
        let line = |said: &str, name: &str| {
            said.lines()
                .find(|l| l.contains(&format!("entry {name} ")))
                .unwrap_or_else(|| panic!("{said}"))
                .to_string()
        };
        assert!(line(&derived, "total").contains("budget "), "{derived}");
        assert_ne!(line(&derived, "total"), line(&derived, "Gain.process"));
        let fixed = text(
            &built(
                &dir,
                &[
                    "--budget-base",
                    "123",
                    "--budget-per-frame",
                    "4",
                    "--budget-per-event",
                    "5",
                ],
            )
            .stderr,
        );
        assert!(
            line(&fixed, "total").ends_with("budget 123 + 4/frame + 5/event, at most 4294967296"),
            "{fixed}"
        );
        let none = text(&built(&dir, &["--no-budget"]).stderr);
        assert!(line(&none, "total").ends_with("no budget"), "{none}");
    }

    /// Four loops whose counts the build cannot read, one in the other: the estimate saturates,
    /// and the cap is what the call gets. The build says which entry and which loop.
    const NEST: &str = "\
@realtime
fn nest(n: int) -> int {
    let mut s = 0
    for a in 0..n {
        for b in 0..n {
            for c in 0..n {
                for d in 0..n {
                    s += 1
                }
            }
        }
    }
    return s
}
";

    #[test]
    fn a_budget_over_the_cap_is_capped_and_the_build_names_the_loop() {
        let dir = Dir::new("cap", &[("nest.colibri", NEST)]);
        let build = |extra: &[&str]| {
            let mut a = vec![
                "nest.colibri",
                "--object",
                "o",
                "--pack",
                "p",
                "--fn",
                "nest",
            ];
            a.extend(extra);
            dir.colibri(&a)
        };
        let out = build(&[]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        let said = text(&out.stderr);
        let warning = said
            .lines()
            .find(|l| l.starts_with("warning: "))
            .unwrap_or_else(|| panic!("no warning in:\n{said}"));
        assert!(
            warning
                .contains("the budget of entry nest (key 0, role 1) is capped at 4294967296 steps"),
            "{warning}"
        );
        assert!(warning.contains("too large to count"), "{warning}");
        // The outermost loop of the nest: line 4, `for a in 0..n`.
        assert!(
            warning.contains("the loop at line 4 of `nest`, whose count the build cannot read"),
            "{warning}"
        );
        assert!(
            said.contains("entry nest (key 0, role 1): budget 4294967296 + 0/frame + 0/event, at most 4294967296"),
            "{said}"
        );
        // Another cap: the record holds it, and the hash says it is another build.
        let first = hash_of(&out);
        let out = build(&["--budget-max", "100000"]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        let said = text(&out.stderr);
        assert!(said.contains("is capped at 100000 steps"), "{said}");
        assert!(
            said.contains("budget 100000 + 0/frame + 0/event, at most 100000"),
            "{said}"
        );
        assert_ne!(hash_of(&out), first);
        // A cap that is no cap, or nothing, is refused before anything is written.
        std::fs::remove_file(dir.0.join("o")).unwrap();
        std::fs::remove_file(dir.0.join("p")).unwrap();
        for bad in ["0", "9223372036854775807"] {
            let out = build(&["--budget-max", bad]);
            assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
            assert!(
                text(&out.stderr).contains("`--budget-max` must be"),
                "{}",
                text(&out.stderr)
            );
            assert!(!dir.exists("o") && !dir.exists("p"));
        }
        // An entry whose estimate is under the cap is not warned about.
        let quiet = Dir::new("cap-quiet", &[("prog.colibri", PROG)]);
        let said = text(&built(&quiet, &[]).stderr);
        assert!(!said.contains("warning: "), "{said}");
    }

    #[test]
    fn a_root_that_is_not_realtime_is_refused() {
        let dir = Dir::new("plain-root", &[("prog.colibri", PROG)]);
        write_host_interface(&dir);
        let out = dir.colibri(&[
            "prog.colibri",
            "--object",
            "o",
            "--pack",
            "p",
            "--interface",
            "host.cbi",
            "--fn",
            "make",
        ]);
        assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
        let said = text(&out.stderr);
        assert!(said.contains("`make` is not `@realtime`"), "{said}");
        assert!(!dir.exists("o") && !dir.exists("p"));
    }

    /// An interface of an imported module is named as the program writes it (`clap.Processor`);
    /// the bare name works while it is unambiguous and is refused, with the qualified names, when
    /// two modules declare it.
    #[test]
    fn an_interface_of_an_imported_module_is_named_with_its_module() {
        let iface = "pub interface Processor { @realtime fn process(self, x: float) -> float }\n";
        let imp = |m: &str, c: &str| {
            format!(
                "class {c} {{ k: float }}\nimpl {m}.Processor for {c} {{ @realtime fn process(self, x: float) -> float => x }}\n"
            )
        };
        let one = format!("import clap\n{}", imp("clap", "A"));
        let two = format!(
            "import clap\nimport other\n{}{}",
            imp("clap", "A"),
            imp("other", "B")
        );
        let dir = Dir::new(
            "qualified",
            &[
                ("one.colibri", &one),
                ("two.colibri", &two),
                ("clap.colibri", iface),
                ("other.colibri", iface),
            ],
        );
        let build = |prog: &str, name: &str| {
            let spec = format!("{name}:process");
            dir.colibri(&[prog, "--object", "o", "--pack", "p", "--implements", &spec])
        };
        for name in ["clap.Processor", "Processor"] {
            let out = build("one.colibri", name);
            assert!(out.status.success(), "{name}: {}", text(&out.stderr));
        }
        let out = build("two.colibri", "other.Processor");
        assert!(out.status.success(), "{}", text(&out.stderr));
        let out = build("two.colibri", "Processor");
        assert_eq!(out.status.code(), Some(1));
        let said = text(&out.stderr);
        assert!(
            said.contains("`clap.Processor`") && said.contains("`other.Processor`"),
            "{said}"
        );
    }

    /// `@when(os == ..)` and `@when(arch == ..)` are decided for the object's target, not for
    /// the system the build runs on: the pack holds the target's files and settings, and so the
    /// program the host loads is the one that was compiled.
    #[test]
    fn the_program_is_chosen_for_the_target_of_the_object() {
        let dir = Dir::new(
            "target",
            &[
                (
                    "prog.colibri",
                    "@when(os == \"windows\")\nimport winmod as plat\n@when(os != \"windows\")\nimport othermod as plat\n\n@realtime\nfn f() -> int { return plat.k() }\n",
                ),
                ("winmod.colibri", "@realtime\npub fn k() -> int => 1\n"),
                ("othermod.colibri", "@realtime\npub fn k() -> int => 2\n"),
            ],
        );
        let packed = |target: &str| {
            let out = dir.colibri(&[
                "prog.colibri",
                "--object",
                "o",
                "--pack",
                "p",
                "--fn",
                "f",
                "--target",
                target,
            ]);
            assert!(out.status.success(), "{}", text(&out.stderr));
            let pack = colibri_pack::Pack::from_bytes(&dir.read("p")).expect("a pack");
            let files: Vec<String> = pack.files.iter().map(|f| f.path.clone()).collect();
            (pack.cfg.os, pack.cfg.arch, files, hash_of(&out))
        };
        let (os, arch, files, windows) = packed("x86_64-pc-windows-msvc");
        assert_eq!((os.as_str(), arch.as_str()), ("windows", "x86_64"));
        assert!(files.iter().any(|f| f == "winmod.colibri"), "{files:?}");
        assert!(!files.iter().any(|f| f == "othermod.colibri"), "{files:?}");
        let (os, arch, files, arm) = packed("aarch64-unknown-linux-gnu");
        assert_eq!((os.as_str(), arch.as_str()), ("linux", "aarch64"));
        assert!(files.iter().any(|f| f == "othermod.colibri"), "{files:?}");
        assert!(!files.iter().any(|f| f == "winmod.colibri"), "{files:?}");
        let (_, arch, _, x86) = packed("x86_64-unknown-linux-gnu");
        assert_eq!(arch, "x86_64");
        // Another target is another program: three hashes.
        assert!(windows != arm && arm != x86 && x86 != windows);
    }

    /// An object written among the package's assets would be packed by the next build, which
    /// would then never give the same hash twice: it is refused, as the pack is.
    #[test]
    fn the_object_is_never_an_asset() {
        let dir = Dir::new("asset", &[]);
        let app = dir.0.join("app");
        std::fs::create_dir_all(app.join("out")).unwrap();
        std::fs::write(
            app.join("colibri.toml"),
            "[package]\nname = \"app\"\n\n[build]\nassets = [\"out/\"]\n",
        )
        .unwrap();
        std::fs::write(
            app.join("main.colibri"),
            "@realtime\nfn f() -> int { return 1 }\n",
        )
        .unwrap();
        std::fs::write(app.join("out/keep.txt"), "kept\n").unwrap();
        let build = || {
            dir.colibri(&[
                "app",
                "--object",
                "app/out/f.o",
                "--pack",
                "f.pack",
                "--fn",
                "f",
            ])
        };
        // The first build: there is no object yet, so it is no asset.
        let out = build();
        assert!(out.status.success(), "{}", text(&out.stderr));
        let first = dir.read("f.pack");
        // The second would pack the first one's object.
        let out = build();
        assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
        assert!(
            text(&out.stderr).contains("the object output is the asset `out/f.o`"),
            "{}",
            text(&out.stderr)
        );
        assert_eq!(dir.read("f.pack"), first, "nothing was written");
    }

    #[cfg(target_os = "linux")]
    mod linked {
        use std::cell::RefCell;
        use std::ffi::{CStr, CString};
        use std::os::unix::ffi::OsStrExt;
        use std::path::Path;
        use std::process::Command;
        use std::rc::Rc;

        use colibri_rt_abi::object::{ObjectView, SYM_OBJECT};
        use colibri_rt_abi::rt::RtTableBuilder;
        use colibri_rt_abi::{BudgetHint, FAULT_BUDGET, FAULT_NONE, IoBlock, RtShim, ShimTy};
        use colibri_runtime as colibri;

        use super::*;

        /// The C compiler that links for the host: `COLIBRI_TEST_CC` if set, else `cc`. Missing,
        /// it fails the test when the variable `CI` is set (the end-to-end test must have run
        /// there) and skips it, saying so, on any other machine.
        fn linker() -> Option<String> {
            let cc = std::env::var("COLIBRI_TEST_CC").unwrap_or_else(|_| "cc".to_string());
            if Command::new(&cc).arg("--version").output().is_ok() {
                return Some(cc);
            }
            assert!(
                std::env::var_os("CI").is_none(),
                "no system linker (`{cc}`): CI must run the end-to-end test of `build-rt`"
            );
            eprintln!("SKIPPED: no system linker (`{cc}`): the end-to-end test needs one");
            None
        }

        /// A shared library of the object: nothing else in it, nothing undefined, no relocation
        /// of read-only memory (what a plugin's link is).
        fn link(dir: &Dir, cc: &str) -> PathBuf {
            let so = dir.0.join("plugin.so");
            let out = Command::new(cc)
                .args([
                    "-shared",
                    "-nostdlib",
                    "-Wl,--no-undefined",
                    "-Wl,-z,defs",
                    "-Wl,-z,text",
                    "-o",
                ])
                .arg(&so)
                .arg(dir.0.join("o"))
                .output()
                .expect("the linker runs");
            assert!(
                out.status.success(),
                "the link failed:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
            so
        }

        struct Lib(*mut libc::c_void);

        impl Lib {
            fn open(path: &Path) -> Lib {
                let c = CString::new(path.as_os_str().as_bytes()).unwrap();
                // SAFETY: `c` is a NUL-terminated path of a library with no constructors (it
                // holds compiled functions and data only).
                let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
                if h.is_null() {
                    // SAFETY: `dlerror` returns a NUL-terminated message or null.
                    let m = unsafe {
                        let e = libc::dlerror();
                        if e.is_null() {
                            String::new()
                        } else {
                            CStr::from_ptr(e).to_string_lossy().into_owned()
                        }
                    };
                    panic!("dlopen: {m}");
                }
                Lib(h)
            }

            fn sym(&self, name: &str) -> *const u8 {
                let c = CString::new(name).unwrap();
                // SAFETY: a live handle and a NUL-terminated name.
                let p = unsafe { libc::dlsym(self.0, c.as_ptr()) };
                assert!(!p.is_null(), "{name} is exported (`--dynamic-exports`)");
                p.cast::<u8>()
            }
        }

        impl Drop for Lib {
            fn drop(&mut self) {
                // SAFETY: closed once; no code of the library runs after the test's calls.
                unsafe { libc::dlclose(self.0) };
            }
        }

        /// A `Vm` with the program of the pack loaded, as a host that read the pack would.
        type Slot = Rc<RefCell<Option<colibri::Value>>>;

        /// A `Vm` with the program of the pack loaded, as a host that read the pack would, and a
        /// `Gain` of it: what `grab` was given by `grab_make`.
        fn vm_of(pack: &colibri_pack::Pack) -> (colibri::Vm, colibri::Value) {
            let (fs, start) = pack.file_system();
            let colibri_pack::Start::File(path) = start else {
                panic!("a script");
            };
            let mut vm = colibri::Vm::builder().build();
            let slot: Slot = Rc::default();
            let into = Rc::clone(&slot);
            register_host(&mut vm, move |v: colibri::Value| {
                *into.borrow_mut() = Some(v);
            });
            vm.load_from(&fs, colibri::Entry::File(Path::new(&path)))
                .expect("the program of the pack loads");
            vm.get_fn::<(), ()>("grab_make")
                .unwrap()
                .call(&mut vm, ())
                .unwrap();
            // What the finished call left in the registers goes: only the host's value holds it.
            vm.quiesce().expect("idle");
            let root = slot.borrow_mut().take().expect("grab ran");
            (vm, root)
        }

        /// The C-ABI shim of `twice` that the host gives compiled code.
        extern "C" fn twice_shim(_io: *mut IoBlock, x: f64) -> f64 {
            2.0 * x
        }

        /// The host's shims by name: what it fills the host slots of its table with, and what
        /// `activate` checks against the record's shim table.
        fn shim_of(name: &str) -> Option<RtShim> {
            (name == "host.twice").then_some(RtShim {
                ptr: twice_shim as *const (),
                params: &[ShimTy::Float],
                ret: ShimTy::Float,
            })
        }

        fn call(code: u64, io: &mut IoBlock, root: usize, x: f64) -> f64 {
            // SAFETY: `code` is the linked code of `Gain.process`, whose signature is the block,
            // the object's address and a float, returning a float; the block is live and the
            // activation that owns the object is alive.
            unsafe {
                std::mem::transmute::<u64, extern "C" fn(*mut IoBlock, usize, f64) -> f64>(code)(
                    io, root, x,
                )
            }
        }

        #[test]
        fn the_object_and_pack_of_the_command_link_activate_and_run() {
            let Some(cc) = linker() else { return };
            let dir = Dir::new("e2e", &[("prog.colibri", PROG)]);
            let printed = hash_of(&built(&dir, &["--dynamic-exports"]));
            let so = link(&dir, &cc);
            let lib = Lib::open(&so);
            // SAFETY: the address of the record of the library, which stays loaded to the end.
            let view = unsafe { ObjectView::from_ptr(lib.sym(SYM_OBJECT)) }.expect("the record");
            let object = view.as_bytes();

            // The runner's side: the pack it holds gives the hash with no compiler.
            let pack = colibri_pack::Pack::from_bytes(&dir.read("p")).expect("the pack");
            let head = pack.program_bytes().unwrap();
            let id = colibri::program_id(&head).expect("the layout");
            let hex: String = view
                .program_hash()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            assert_eq!(hex, printed, "the hash the command printed is the record's");
            view.check_program(&id, false)
                .expect("the pack the command wrote is the one the object was built from");

            // A host with no shims never runs code that calls one.
            let (mut bare, root) = vm_of(&pack);
            let Err(err) = bare.activate_object(root, object, &id) else {
                panic!("the code calls `host.twice`, and this host has no shim for it");
            };
            assert!(
                matches!(&err.reason, colibri::ActivateReason::Shim(m) if m.contains("`host.twice`")),
                "{err}"
            );

            // Activate a `Gain` of the program, and call `process` of the object.
            let (mut vm, root) = vm_of(&pack);
            let act = vm
                .activate_object_with_shims(root, object, &id, &shim_of)
                .expect("the object is the program's");
            let addr = act.root_addr().expect("a live graph");
            let entry = view
                .entries()
                .find(|e| view.function(e.fn_id).unwrap().name == "Gain.process")
                .expect("the entry of the implementors");
            // The table: the math wrappers, and the host slots filled by name from the record.
            let mut builder = RtTableBuilder::new();
            builder.with_math();
            builder
                .with_object_shims(&view, &shim_of)
                .expect("the host has the shims the record names");
            let table = builder.finish();
            let mut io = IoBlock::empty();
            io.rt = table.as_ptr();
            io.consts = act.const_entries().as_ptr();
            io.budget = entry.budget.for_call(0, 0);
            let code = view.function(entry.fn_id).unwrap().code;
            assert_ne!(code, 0, "the linker filled the code slot");
            assert_eq!(call(code, &mut io, addr, 1.5), 3.0);
            assert_eq!(io.fault.code, FAULT_NONE);

            // A counted loop of a function entry: the sum is right, the recorded budget is enough
            // for it, and a runaway loop faults with the budget, not with a hang.
            let find = |name: &str| {
                view.entries()
                    .find(|e| view.function(e.fn_id).unwrap().name == name)
                    .unwrap_or_else(|| panic!("no entry {name}"))
            };
            let run = |name: &str, n: u64, budget: Option<i64>| {
                let e = find(name);
                let mut io = IoBlock::empty();
                io.rt = table.as_ptr();
                io.budget = budget.unwrap_or_else(|| e.budget.for_call(0, 0));
                let code = view.function(e.fn_id).unwrap().code;
                // SAFETY: the linked code of a function of `(int) -> int`: the block and a word.
                let r = unsafe {
                    std::mem::transmute::<u64, extern "C" fn(*mut IoBlock, u64) -> u64>(code)(
                        &mut io, n,
                    )
                };
                (r, io.fault.code)
            };
            assert_eq!(run("total", 1000, None), (499_500, FAULT_NONE));
            // The host function, through the slot the record named.
            let doubled = find("doubled");
            let mut io = IoBlock::empty();
            io.rt = table.as_ptr();
            io.budget = doubled.budget.for_call(0, 0);
            // SAFETY: the linked code of `doubled`, `(float) -> float`: the block and a double.
            let r = unsafe {
                std::mem::transmute::<u64, extern "C" fn(*mut IoBlock, f64) -> f64>(
                    view.function(doubled.fn_id).unwrap().code,
                )(&mut io, 1.5)
            };
            assert_eq!((r, io.fault.code), (4.0, FAULT_NONE));
            assert_eq!(run("spin", 1, None).1, FAULT_BUDGET);
            // And a budget of the hint's own `for_call` is what the call got: the recorded one.
            let hint: BudgetHint = find("total").budget;
            assert!(hint.base > 0 && hint.base < i64::MAX as u64, "{hint:?}");
            assert_eq!(run("total", 1000, Some(hint.for_call(0, 0))).1, FAULT_NONE);
            // Too small a budget for the same call faults: the charge is real.
            assert_eq!(run("total", 1000, Some(10)).1, FAULT_BUDGET);
            vm.deactivate(act);

            // A pack that is not the one the object was built from never runs it.
            let mut other = colibri_pack::Pack::from_bytes(&dir.read("p")).unwrap();
            other.files[0].data.extend_from_slice(b"\n");
            let stale = other.program_bytes().unwrap();
            let id = colibri::program_id(&stale).unwrap();
            let (mut vm, root) = vm_of(&other);
            let Err(err) = vm.activate_object(root, object, &id) else {
                panic!("a stale object must not activate");
            };
            assert!(
                matches!(err.reason, colibri::ActivateReason::Program(_)),
                "{err}"
            );
        }
    }
}
