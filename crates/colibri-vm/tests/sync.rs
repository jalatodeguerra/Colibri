//! `Atomic[T]` and `ParamValues` in the VM: the one instruction the compiler picks for each
//! method (as disassembly), and the behaviour of each end to end, including the panics.

use colibri_vm::{Options, Outcome, compile_source, run_source_with};

fn run(src: &str) -> Outcome {
    run_source_with(
        src,
        &Options {
            instruction_budget: Some(20_000_000),
            ..Options::default()
        },
    )
}

fn ok(src: &str) -> String {
    let o = run(src);
    assert_eq!(o.panic, None, "unexpected panic");
    o.stdout
}

fn panic_of(src: &str) -> String {
    let o = run(src);
    o.panic.expect("expected a panic").to_string()
}

/// The disassembly of the function `name`.
fn dis(src: &str, name: &str) -> String {
    compile_source(src)
        .expect("the program compiles")
        .into_iter()
        .find(|(n, _)| n == name)
        .unwrap_or_else(|| panic!("no function `{name}`"))
        .1
}

/// Every method is one `Sync` instruction: no site, no argument window, no `Builtin` call.
#[test]
fn each_method_is_one_instruction() {
    let d = dis(
        "fn f(a: Atomic[int], p: ParamValues, x: float) -> float {
    a.store(1)
    let old = a.swap(2)
    let before = a.fetch_add(old)
    let _ = a.compare_exchange(before, 3)
    p.set(0, x)
    let n = p.len()
    return p.get(n - 1) + float(a.load())
}
",
        "f",
    );
    for (name, count) in [
        ("Store r", 1),
        ("Swap r", 1),
        ("FetchAdd r", 1),
        ("CompareExchange r", 1),
        ("ParamSet r", 1),
        ("ParamLen r", 1),
        ("ParamGet r", 1),
        ("Load r", 1),
    ] {
        assert_eq!(d.matches(name).count(), count, "{name} in\n{d}");
    }
    assert!(!d.contains("Builtin"), "{d}");
}

/// A two-argument method has its arguments side by side, and the instruction names the first.
#[test]
fn the_two_argument_methods_read_adjacent_registers() {
    let d = dis(
        "fn f(a: Atomic[int], p: ParamValues) {\n let _ = a.compare_exchange(1, 2)\n p.set(3, 4.0)\n}\n",
        "f",
    );
    let cas = d.lines().find(|l| l.contains("CompareExchange r")).unwrap();
    let nums: Vec<usize> = cas
        .split_whitespace()
        .filter_map(|w| w.strip_prefix('r')?.parse().ok())
        .collect();
    assert_eq!(nums.len(), 4, "{cas}");
    assert_eq!(nums[3], nums[2] + 1, "{cas}");
    let set = d.lines().find(|l| l.contains("ParamSet r")).unwrap();
    let nums: Vec<usize> = set
        .split_whitespace()
        .filter_map(|w| w.strip_prefix('r')?.parse().ok())
        .collect();
    assert_eq!(nums.len(), 3, "{set}");
    assert_eq!(nums[2], nums[1] + 1, "{set}");
}

#[test]
fn a_result_is_used_as_a_value_in_every_position() {
    let out = ok("fn pick(a: Atomic[int]) -> int => a.fetch_add(1) + a.load()

fn main() {
    let a = Atomic[int](10)
    print(pick(a))
    print(a.swap(1) * 2 + a.swap(3))
    let xs = [a.load(), a.fetch_add(5), a.load()]
    print(xs)
}
");
    // pick: 10 + 11; swaps: 11 * 2 + 1; list: 3, 3, 8
    assert_eq!(out, "21\n23\n[3, 3, 8]\n");
}

#[test]
fn a_set_in_an_expression_position_is_unit() {
    let out = ok("fn main() {
    let a = Atomic[int](0)
    let p = ParamValues(1)
    let u = a.store(5)
    let v = p.set(0, 1.5)
    print(u)
    print(v)
    print(a.load())
}
");
    assert_eq!(out, "()\n()\n5\n");
}

#[test]
fn a_float_keeps_every_bit_through_store_and_load() {
    let out = ok("fn main() {
    let a = Atomic[float](0.0)
    a.store(-0.0)
    print(1.0 / a.load())
    let nan = 0.0 / 0.0
    a.store(nan)
    let back = a.load()
    print(back != back)
    a.store(5e-324)
    print(a.load() == 5e-324)
    let p = ParamValues(1)
    p.set(0, -0.0)
    print(1.0 / p.get(0))
}
");
    assert_eq!(out, "-inf\ntrue\ntrue\n-inf\n");
}

#[test]
fn fetch_add_wraps_where_plus_panics() {
    assert_eq!(
        ok("fn main() {
    let a = Atomic[int](9223372036854775807)
    print(a.fetch_add(1))
    print(a.load())
}
"),
        "9223372036854775807\n-9223372036854775808\n"
    );
    let msg = panic_of("fn main() {\n let m = 9223372036854775807\n let n = m + 1\n print(n)\n}\n");
    assert!(msg.contains("overflow"), "{msg}");
}

#[test]
fn compare_exchange_changes_the_cell_only_when_it_matches() {
    let out = ok("fn main() {
    let a = Atomic[int](1)
    print(a.compare_exchange(2, 5))
    print(a.load())
    print(a.compare_exchange(1, 5))
    print(a.load())
    let b = Atomic[bool](true)
    print(b.compare_exchange(false, false))
    print(b.load())
    print(b.compare_exchange(true, false))
    print(b.load())
}
");
    assert_eq!(out, "false\n1\ntrue\n5\nfalse\ntrue\ntrue\nfalse\n");
}

#[test]
fn the_parameter_id_is_checked_below_and_above() {
    for (call, id) in [
        ("p.get(4)", 4),
        ("p.get(100)", 100),
        ("p.get(-1)", -1),
        ("p.set(4, 1.0)", 4),
        ("p.set(-2, 1.0)", -2),
        ("p.get(-9223372036854775807 - 1)", i64::MIN),
    ] {
        let msg = panic_of(&format!(
            "fn main() {{\n let p = ParamValues(4)\n {call}\n}}\n"
        ));
        assert!(
            msg.contains(&format!(
                "parameter {id} out of bounds for ParamValues of length 4"
            )),
            "{call}: {msg}"
        );
    }
    // The last parameter is fine, and an empty table has none.
    assert_eq!(
        ok("fn main() {\n let p = ParamValues(4)\n p.set(3, 2.0)\n print(p.get(3))\n}\n"),
        "2.0\n"
    );
    let msg = panic_of("fn main() {\n let p = ParamValues(0)\n print(p.get(0))\n}\n");
    assert!(
        msg.contains("out of bounds for ParamValues of length 0"),
        "{msg}"
    );
}

#[test]
fn handles_are_shared_by_assignment_clone_and_fields() {
    let out = ok("class Proc { level: Atomic[float] }

fn main() {
    let a = Atomic[float](1.0)
    let alias = a
    let copy = a.clone()
    let proc = Proc { level: a }
    let deep = proc.clone()
    alias.store(2.0)
    print(copy.load())
    print(proc.level.load())
    deep.level.store(3.0)
    print(a.load())
    print(a == copy)
    print(a == Atomic[float](3.0))
}
");
    assert_eq!(out, "2.0\n2.0\n3.0\ntrue\nfalse\n");
}

#[test]
fn show_prints_the_state() {
    let out = ok("fn main() {
    let a = Atomic[int](4)
    print(a)
    a.store(5)
    print(\"{a}\")
    print(Atomic[bool](true))
    print(Atomic[float](1.5))
    print(ParamValues(3))
}
");
    assert_eq!(
        out,
        "Atomic[int](4)\nAtomic[int](5)\nAtomic[bool](true)\nAtomic[float](1.5)\nParamValues(len 3)\n"
    );
}

#[test]
fn a_negative_or_huge_parameter_count_panics() {
    let msg = panic_of("fn main() {\n let n = -1\n let p = ParamValues(n)\n print(p.len())\n}\n");
    assert!(msg.contains("not negative"), "{msg}");
    let msg =
        panic_of("fn main() {\n let n = 5000000\n let p = ParamValues(n)\n print(p.len())\n}\n");
    assert!(msg.contains("too many"), "{msg}");
    assert_eq!(
        ok("fn main() {\n let n = 1048576\n print(ParamValues(n).len())\n}\n"),
        "1048576\n"
    );
}
