//! The tests of the rest of the numbers and the faults of row 9 (design 6.2, 7.4.3): every
//! conversion of the allow-list, the integer methods that fault or saturate, and `panic` and
//! `assert` with a literal message. Every function runs compiled and in the interpreter on the
//! same inputs; the result bit for bit, or the same fault in the same function on the same line.

use colibri_check::types::IntTy;
use colibri_rt_abi::{
    FAULT_ASSERT, FAULT_BOUNDS, FAULT_CONVERT, FAULT_INTRINSIC, FAULT_NONE, FAULT_OVERFLOW,
    FAULT_PANIC,
};

use super::Error;
use super::tests::{Arg, Harness, Outcome};

// ---- conversions ----

/// The integer types a register holds (`u64` is its 64 bits).
const TYPES: [(&str, IntTy); 7] = [
    ("i8", IntTy::I8),
    ("i16", IntTy::I16),
    ("i32", IntTy::I32),
    ("int", IntTy::I64),
    ("u8", IntTy::U8),
    ("u16", IntTy::U16),
    ("u32", IntTy::U32),
];

/// One program with every conversion between `int`, `float`, `f32` and the integer types.
pub(super) fn conversions() -> (String, Vec<String>) {
    let mut src = String::new();
    let mut names = Vec::new();
    let mut def = |name: String, param: &str, ret: &str, body: String| {
        src.push_str(&format!(
            "fn {name}(x: {param}) -> {ret} {{ return {body} }}\n"
        ));
        names.push(name);
    };
    for (t, _) in TYPES.iter().filter(|(t, _)| *t != "int") {
        // From a `float`, from an `f32` (a `float` rounded first) and from an `int`, to the type
        // (and back to an `int`, the value of a register).
        def(format!("f2{t}"), "float", "int", format!("int({t}(x))"));
        def(
            format!("s2{t}"),
            "float",
            "int",
            format!("int({t}(f32(x)))"),
        );
        def(format!("i2{t}"), "int", "int", format!("int({t}(x))"));
        // From the type to `float` and to `f32`, through an `int` that was checked to fit it.
        def(format!("{t}2f"), "int", "float", format!("float({t}(x))"));
        def(
            format!("{t}2s"),
            "int",
            "float",
            format!("float(f32({t}(x)))"),
        );
    }
    def("f2i".into(), "float", "int", "int(x)".into());
    def("s2i".into(), "float", "int", "int(f32(x))".into());
    def("i2f".into(), "int", "float", "float(x)".into());
    def("i2s".into(), "int", "float", "float(f32(x))".into());
    def("f2s".into(), "float", "float", "float(f32(x))".into());
    // The identities, and a narrow type to a wider or a narrower one.
    def("same_i".into(), "int", "int", "int(x)".into());
    def("same_f".into(), "float", "float", "float(x)".into());
    def("n2n_down".into(), "int", "int", "int(u8(i32(x)))".into());
    def("n2n_up".into(), "int", "int", "int(i32(u8(x)))".into());
    def("n2n_sign".into(), "int", "int", "int(u32(i16(x)))".into());
    def("n2n_u16".into(), "int", "int", "int(i8(u16(x)))".into());
    (src, names)
}

/// The floats around the edges of every integer type, and the awkward ones.
fn edge_floats() -> Vec<f64> {
    let mut v = vec![
        0.0,
        -0.0,
        0.5,
        -0.5,
        1.0,
        -1.0,
        1.5,
        -1.5,
        0.999_999_999_999_999_9,
        -0.999_999_999_999_999_9,
        f64::NAN,
        f64::from_bits(0x7ff8_0000_0000_0001),
        f64::from_bits(0xfff4_0000_0000_0002),
        f64::INFINITY,
        f64::NEG_INFINITY,
        1e300,
        -1e300,
        5e-324,
        -5e-324,
        f64::MAX,
        f64::MIN,
        16_777_217.0,
        -16_777_217.0,
        3.4e38,
        3.5e38,
        -3.5e38,
    ];
    for (_, t) in TYPES {
        let lo = t.min() as f64;
        let above = (t.max() + 1) as f64;
        for edge in [lo, above] {
            for d in [-1.5, -1.0, -0.5, 0.0, 0.5, 1.0, 1.5] {
                v.push(edge + d);
            }
            // The neighbours of the edge in `f64`.
            let bits = edge.to_bits();
            v.push(f64::from_bits(bits + 1));
            v.push(f64::from_bits(bits.wrapping_sub(1)));
        }
    }
    v.sort_by(f64::total_cmp);
    v.dedup_by(|a, b| a.to_bits() == b.to_bits());
    v
}

/// The integers around the edges of every integer type.
fn edge_ints() -> Vec<i64> {
    let mut v = vec![
        0,
        1,
        -1,
        2,
        -2,
        100,
        -100,
        i64::MAX,
        i64::MIN,
        i64::MAX - 1,
        i64::MIN + 1,
    ];
    for (_, t) in TYPES {
        for edge in [t.min() as i64, t.max() as i64] {
            for d in [-2i64, -1, 0, 1, 2] {
                v.push(edge.saturating_add(d));
            }
        }
    }
    // Where an `int` stops being exact in an `f64` and in an `f32`.
    for k in [1i64 << 24, 1 << 53] {
        for d in [-1, 0, 1, 2, 3] {
            v.push(k + d);
            v.push(-(k + d));
        }
    }
    // Where a rounding to `f64` first would lose the bit that decides the rounding to `f32`
    // (`int` to `f32` is one rounding, as `as f32`): just above half an `f32` step, and the tie
    // itself (to even).
    for k in [
        (1i64 << 60) + (1 << 36),
        (1i64 << 62) + (1 << 38),
        (1i64 << 55) + (1 << 31),
    ] {
        for d in [-1, 0, 1] {
            v.push(k + d);
            v.push(-(k + d));
        }
    }
    v.sort_unstable();
    v.dedup();
    v
}

#[test]
fn every_conversion_of_the_allow_list_is_the_interpreters() {
    let (src, names) = conversions();
    let roots: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut h = Harness::new(&src, &roots);
    let (floats, ints) = (edge_floats(), edge_ints());
    let (mut faulted, mut passed) = (0usize, 0usize);
    for name in &names {
        let float_in = matches!(
            h.program.fns[h.fn_id(name).0 as usize].sig.params[0],
            colibri_check::types::Ty::Float
        );
        let inputs: Vec<Vec<Arg>> = if float_in {
            floats.iter().map(|&f| vec![Arg::Float(f)]).collect()
        } else {
            ints.iter().map(|&i| vec![Arg::Int(i)]).collect()
        };
        for args in &inputs {
            match h.check(name, args) {
                Outcome::Fault(o) => {
                    assert_eq!(o.code, FAULT_CONVERT, "{name}({args:?})");
                    assert_eq!(o.function, *name);
                    faulted += 1;
                }
                _ => passed += 1,
            }
        }
    }
    // Both sides of every edge were reached.
    assert!(faulted > 1000, "{faulted}");
    assert!(passed > 1000, "{passed}");
    // `int` to `f32` is one rounding: just above half an `f32` step rounds up, where a rounding
    // to `f64` first would make it a tie and round it to even (down).
    let x = (1i64 << 60) + (1 << 36) + 1;
    assert_ne!(
        x as f32,
        (x as f64) as f32,
        "the input rounds twice differently"
    );
    assert_eq!(
        h.check("i2s", &[Arg::Int(x)]),
        Outcome::Float(f64::from(x as f32).to_bits())
    );
}

/// The edges, said out loud (not only as "the interpreter agrees"): truncation toward zero, the
/// first value out of range on each side, `nan`, and a value that is only in range after the
/// truncation.
#[test]
fn float_to_int_truncates_toward_zero_and_faults_at_the_edges() {
    let (src, names) = conversions();
    let roots: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut h = Harness::new(&src, &roots);
    let mut run = |f: &str, x: f64| match h.check(f, &[Arg::Float(x)]) {
        Outcome::Int(i) => Ok(i),
        Outcome::Fault(o) => Err(o.code),
        other => panic!("{other:?}"),
    };
    assert_eq!(run("f2u8", 255.9), Ok(255));
    assert_eq!(run("f2u8", 256.0), Err(FAULT_CONVERT));
    assert_eq!(run("f2u8", -0.9), Ok(0));
    assert_eq!(run("f2u8", -1.0), Err(FAULT_CONVERT));
    assert_eq!(run("f2i8", -128.9), Ok(-128));
    assert_eq!(run("f2i8", -129.0), Err(FAULT_CONVERT));
    assert_eq!(run("f2i8", 127.9), Ok(127));
    assert_eq!(run("f2i8", 128.0), Err(FAULT_CONVERT));
    assert_eq!(run("f2i32", -2_147_483_648.9), Ok(i64::from(i32::MIN)));
    assert_eq!(run("f2i32", -2_147_483_649.0), Err(FAULT_CONVERT));
    assert_eq!(run("f2u32", 4_294_967_295.5), Ok(i64::from(u32::MAX)));
    assert_eq!(run("f2u32", 4_294_967_296.0), Err(FAULT_CONVERT));
    assert_eq!(run("f2i", -1.9), Ok(-1));
    assert_eq!(
        run("f2i", 9_223_372_036_854_774_784.0),
        Ok(9_223_372_036_854_774_784)
    );
    assert_eq!(run("f2i", 9_223_372_036_854_775_808.0), Err(FAULT_CONVERT));
    assert_eq!(run("f2i", -9_223_372_036_854_775_808.0), Ok(i64::MIN));
    assert_eq!(run("f2i", -9_223_372_036_854_777_856.0), Err(FAULT_CONVERT));
    assert_eq!(run("f2i", f64::NAN), Err(FAULT_CONVERT));
    assert_eq!(run("f2i", f64::INFINITY), Err(FAULT_CONVERT));
    assert_eq!(run("f2i", f64::NEG_INFINITY), Err(FAULT_CONVERT));
    assert_eq!(run("f2u16", f64::NAN), Err(FAULT_CONVERT));
    assert_eq!(run("s2i", f64::NAN), Err(FAULT_CONVERT));
    // `-0.0` and a tiny negative one are `0`.
    assert_eq!(run("f2i", -0.0), Ok(0));
    assert_eq!(run("f2u8", -5e-324), Ok(0));
    // The edge of the `f32` that `f64` 255.99999999 rounds up to.
    assert_eq!(run("s2u8", 255.999_999_99), Err(FAULT_CONVERT));
}

/// A conversion to or from `u64` is compiled: the interpreter's value is the same 64 bits.
#[test]
fn a_conversion_with_u64_is_compiled() {
    let src = "fn f(x: float) -> float {\n    let y = u64(x)\n    return float(y)\n}\n";
    let mut h = Harness::new(src, &["f"]);
    for x in [
        0.0,
        1.5,
        -3.0,
        9.3e18,
        1.0e19,
        18_446_744_073_709_549_568.0,
        1.8446744073709552e19,
        1e30,
        f64::NAN,
    ] {
        h.check("f", &[Arg::Float(x)]);
    }
}

// ---- number methods ----

pub(super) const METHODS: &str = r#"
fn sat_add(a: int, b: int) -> int { return a.saturating_add(b) }
fn sat_sub(a: int, b: int) -> int { return a.saturating_sub(b) }
fn sat_mul(a: int, b: int) -> int { return a.saturating_mul(b) }
fn power(a: int, n: int) -> int {
    return a.pow(n)
}
"#;

fn bases() -> Vec<i64> {
    vec![
        i64::MIN,
        i64::MIN + 1,
        -3_037_000_500,
        -3_037_000_499,
        -1_000_003,
        -10,
        -3,
        -2,
        -1,
        0,
        1,
        2,
        3,
        10,
        255,
        3_037_000_499,
        3_037_000_500,
        i64::MAX - 1,
        i64::MAX,
    ]
}

#[test]
fn saturating_arithmetic_is_the_interpreters_and_never_faults() {
    let mut h = Harness::new(METHODS, &["sat_add", "sat_sub", "sat_mul"]);
    let vs = bases();
    for f in ["sat_add", "sat_sub", "sat_mul"] {
        let mut saturated = 0;
        for &a in &vs {
            for &b in &vs {
                let o = h.check(f, &[Arg::Int(a), Arg::Int(b)]);
                assert!(matches!(o, Outcome::Int(_)), "{f}({a}, {b}): {o:?}");
                if matches!(o, Outcome::Int(i) if i == i64::MAX || i == i64::MIN) {
                    saturated += 1;
                }
            }
        }
        assert!(saturated > 20, "{f}: {saturated}");
    }
    for (f, a, b, want) in [
        ("sat_add", i64::MAX, 1, i64::MAX),
        ("sat_add", i64::MIN, -1, i64::MIN),
        ("sat_sub", i64::MIN, 1, i64::MIN),
        ("sat_sub", i64::MAX, -1, i64::MAX),
        ("sat_sub", -1, i64::MIN, i64::MAX),
        ("sat_mul", i64::MIN, -1, i64::MAX),
        ("sat_mul", i64::MAX, -2, i64::MIN),
        ("sat_mul", 3_037_000_500, 3_037_000_500, i64::MAX),
        (
            "sat_mul",
            3_037_000_499,
            -3_037_000_500,
            -9_223_372_033_963_249_500,
        ),
    ] {
        assert_eq!(
            h.check(f, &[Arg::Int(a), Arg::Int(b)]),
            Outcome::Int(want),
            "{f}({a}, {b})"
        );
    }
}

#[test]
fn pow_is_the_interpreters_with_its_two_faults() {
    let mut h = Harness::new(METHODS, &["power"]);
    let exps: [i64; 20] = [
        0,
        1,
        2,
        3,
        10,
        31,
        32,
        62,
        63,
        64,
        65,
        127,
        128,
        129,
        1 << 40,
        i64::MAX,
        -1,
        -2,
        -64,
        i64::MIN,
    ];
    let (mut overflow, mut negative, mut fine) = (0, 0, 0);
    for &a in &bases() {
        for &n in &exps {
            match h.check("power", &[Arg::Int(a), Arg::Int(n)]) {
                Outcome::Fault(o) => {
                    assert_eq!((o.function.as_str(), o.line), ("power", 6), "{a}.pow({n})");
                    match o.code {
                        FAULT_OVERFLOW => overflow += 1,
                        FAULT_INTRINSIC => {
                            assert!(n < 0, "{a}.pow({n})");
                            negative += 1;
                        }
                        other => panic!("{a}.pow({n}): fault {other}"),
                    }
                }
                _ => fine += 1,
            }
        }
    }
    // A negative exponent faults for every base, `0`, `1` and `-1` too, before anything else.
    assert_eq!(negative, bases().len() * 4);
    assert!(overflow > 100 && fine > 100, "{overflow} {fine}");
    for (a, n, want) in [
        (2, 62, 1i64 << 62),
        (-2, 63, i64::MIN),
        (0, 0, 1),
        (0, i64::MAX, 0),
        (1, i64::MAX, 1),
        (-1, i64::MAX, -1),
        (-1, i64::MAX - 1, 1),
        (3, 39, 4_052_555_153_018_976_267),
        (-3_037_000_499, 2, 9_223_372_030_926_249_001),
    ] {
        assert_eq!(
            h.check("power", &[Arg::Int(a), Arg::Int(n)]),
            Outcome::Int(want),
            "{a}.pow({n})"
        );
    }
    for (a, n) in [
        (2, 63),
        (3, 40),
        (3_037_000_500, 2),
        (i64::MIN, 2),
        (-2, 64),
    ] {
        assert!(
            matches!(h.check("power", &[Arg::Int(a), Arg::Int(n)]), Outcome::Fault(o) if o.code == FAULT_OVERFLOW),
            "{a}.pow({n})"
        );
    }
}

// ---- panic and assert ----

pub(super) const FAULTS: &str = r#"
fn refuse(x: int) -> int {
    if x < 0 {
        panic("P: negative input")
    }
    return x * 2
}
fn refuse_again(x: int) -> int {
    if x == 7 { panic("P: negative input") }
    if x > 100 { panic("P: too big") }
    return x
}
fn check_one(x: int) -> int {
    assert(x != 5, "A: five is refused")
    return x + 1
}
fn check_two(x: int, y: int) -> int {
    assert(x < y, "A: order")
    assert(y > 0, "A: positive")
    return x + y
}
fn in_a_loop(n: int) -> int {
    let mut s = 0
    for i in 0..n {
        assert(i != 3, "A: not three")
        s += i
    }
    return s
}
fn leaf(x: int) -> int {
    if x == 9 { panic("P: nine in the leaf") }
    return x
}
fn middle(x: int) -> int { return leaf(x) + 1 }
fn top(x: int) -> int { return middle(x) * 2 }
fn same_text(x: int) -> int {
    assert(x != 1, "P: negative input")
    return x
}
"#;

pub(super) const FAULT_FNS: [&str; 9] = [
    "refuse",
    "refuse_again",
    "check_one",
    "check_two",
    "in_a_loop",
    "leaf",
    "middle",
    "top",
    "same_text",
];

fn line_of(needle: &str) -> u32 {
    FAULTS
        .lines()
        .position(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("no line with {needle}")) as u32
        + 1
}

/// The record a failed `panic` or `assert` writes: the code, the function, the line of the call
/// and, in `aux`, the index of the message in the table of literals, which holds exactly the text
/// the interpreter panics with.
#[test]
fn panic_and_assert_write_their_code_line_and_the_index_of_their_message() {
    let mut h = Harness::new(FAULTS, &FAULT_FNS);
    let table = h.compiled.literals.clone();
    // Each message once, in the order the compiler met them: functions in `FnId` order (the
    // order of the source), then the program order inside; a text that two forms share is one
    // entry.
    assert_eq!(
        table,
        [
            "P: negative input",
            "P: too big",
            "A: five is refused",
            "A: order",
            "A: positive",
            "A: not three",
            "P: nine in the leaf",
        ]
    );
    let mut faults = 0;
    for (f, args, code, needle) in [
        (
            "refuse",
            vec![Arg::Int(-1)],
            FAULT_PANIC,
            "panic(\"P: negative input\")",
        ),
        ("refuse_again", vec![Arg::Int(7)], FAULT_PANIC, "if x == 7"),
        (
            "refuse_again",
            vec![Arg::Int(101)],
            FAULT_PANIC,
            "if x > 100",
        ),
        (
            "check_one",
            vec![Arg::Int(5)],
            FAULT_ASSERT,
            "assert(x != 5",
        ),
        (
            "check_two",
            vec![Arg::Int(3), Arg::Int(2)],
            FAULT_ASSERT,
            "assert(x < y",
        ),
        (
            "check_two",
            vec![Arg::Int(-3), Arg::Int(0)],
            FAULT_ASSERT,
            "assert(y > 0",
        ),
        (
            "in_a_loop",
            vec![Arg::Int(10)],
            FAULT_ASSERT,
            "assert(i != 3",
        ),
    ] {
        let want = h.interpret(f, &args);
        let message = h
            .interpret_message(f, &args)
            .expect("the interpreter panics");
        let (got, io) = h.run_compiled(f, &args);
        assert_eq!(got, want, "{f}({args:?})");
        let Outcome::Fault(o) = got else {
            panic!("{f}: no fault")
        };
        assert_eq!(o.code, code, "{f}");
        assert_eq!(io.fault.code, code, "{f}");
        assert_eq!(o.function, f);
        assert_eq!(io.fault.line, line_of(needle), "{f}: the line of the form");
        assert_eq!(io.fault.fn_id, h.fn_id(f).0);
        // The index names the message the interpreter panicked with.
        let at = usize::try_from(io.fault.aux).expect("a small index");
        assert_eq!(table[at], message, "{f}({args:?})");
        faults += 1;
    }
    assert_eq!(faults, 7);
    // An `assert` and a `panic` with one text share one entry of the table, and the record says
    // which form it was (the interpreter's panic is the text alone).
    let (_, a) = h.run_compiled("refuse", &[Arg::Int(-1)]);
    let (_, b) = h.run_compiled("same_text", &[Arg::Int(1)]);
    assert_eq!((a.fault.code, b.fault.code), (FAULT_PANIC, FAULT_ASSERT));
    assert_eq!((a.fault.aux, b.fault.aux), (0, 0));
    assert_eq!(b.fault.line, line_of("assert(x != 1"));
}

/// When the form does not fire it costs nothing and changes nothing: the result and the block
/// are the interpreter's, over every input of a grid.
#[test]
fn a_passing_assert_and_a_panic_not_taken_change_nothing() {
    let mut h = Harness::new(FAULTS, &FAULT_FNS);
    for x in [-5i64, -1, 0, 2, 5, 6, 7, 9, 100, 101, 1000] {
        for f in [
            "refuse",
            "refuse_again",
            "check_one",
            "in_a_loop",
            "leaf",
            "middle",
            "top",
        ] {
            h.check(f, &[Arg::Int(x)]);
        }
        for y in [-1i64, 0, 1, 5, 100] {
            h.check("check_two", &[Arg::Int(x), Arg::Int(y)]);
        }
    }
    // The block of a call that passes has no fault and its aux is untouched.
    let (out, io) = h.run_compiled("check_one", &[Arg::Int(4)]);
    assert_eq!(out, Outcome::Int(5));
    assert_eq!((io.fault.code, io.fault.aux), (FAULT_NONE, 0));
}

/// A fault in a callee returns through every frame above it, naming the callee.
#[test]
fn a_panic_in_a_callee_unwinds_through_the_callers_naming_the_callee() {
    let mut h = Harness::new(FAULTS, &["top"]);
    let Outcome::Fault(o) = h.check("top", &[Arg::Int(9)]) else {
        panic!("no fault")
    };
    assert_eq!(
        (o.code, o.function.as_str(), o.line),
        (FAULT_PANIC, "leaf", line_of("nine in the leaf"))
    );
}

/// A message is a string literal: one the function loaded and copied (`"P: a"`, or `let m = "P: a"`
/// and `panic(m)`), not a `str` that is passed in, and not one of two literals, which the object's
/// table of literals cannot name. The refusal names the function and the line of the `panic`.
#[test]
fn a_message_that_is_not_one_literal_is_refused() {
    for (src, function, line) in [
        (
            "fn g(m: str) -> int {\n    panic(m)\n}\nfn f(x: int) -> int {\n    return g(\"P: x\")\n}\n",
            "g",
            2,
        ),
        (
            "fn f(x: int) -> int {\n    if x > 0 {\n        panic(if x > 5 { \"P: big\" } else { \"P: small\" })\n    }\n    return x\n}\n",
            "f",
            3,
        ),
    ] {
        match Harness::try_new(src, &["f"]) {
            Err(Error::Refused(r)) => {
                assert_eq!(
                    (r.function.as_str(), r.line),
                    (function, line),
                    "{src}: {r}"
                );
                assert!(
                    r.reason.contains("a string literal is needed"),
                    "{src}: {r}"
                );
            }
            other => panic!("{src}: {:?}", other.map(|_| ())),
        }
    }
    // A literal that is copied first is still one literal.
    let src = "fn f(x: int) -> int {\n    let m = \"P: copied\"\n    if x > 0 { panic(m) }\n    return x\n}\n";
    let mut h = Harness::new(src, &["f"]);
    assert!(matches!(h.check("f", &[Arg::Int(1)]), Outcome::Fault(_)));
}

/// `assert_eq` and `compare` show both values, which a fault record cannot carry: the compiler
/// refuses them (the `@realtime` pass does too), naming the function and the line, and so does a
/// `panic` whose message is not a literal.
#[test]
fn assert_eq_compare_and_a_message_that_is_not_a_literal_are_refused() {
    for (src, what) in [
        (
            "fn f(x: int) -> int {\n    assert_eq(x, 1)\n    return x\n}\n",
            "AssertEq",
        ),
        (
            "fn f(x: int) -> int {\n    return compare(x, 1)\n}\n",
            "Compare",
        ),
        ("fn f(m: str) -> int {\n    panic(m)\n}\n", "str"),
    ] {
        match Harness::try_new(src, &["f"]) {
            Err(Error::Refused(r)) => {
                assert_eq!(r.function, "f", "{what}");
                assert!(r.line >= 1, "{what}: {r}");
                assert!(
                    format!("{r}").contains(what) || r.reason.contains("str"),
                    "{what}: {r}"
                );
            }
            other => panic!("{what}: {:?}", other.map(|_| ())),
        }
    }
}

/// Found by the generated programs of the differential runner (row 13): a condition that needs
/// temporaries, an element read for one, makes the bytecode load the message into a register of its
/// own and move it into the window of the call, and the check that a string literal is only ever
/// the message of a `panic` or an `assert` read the register it was loaded into, not the one it was
/// moved to: `assert(xs[0] != 1.0, "...")` was refused as "a string literal that is not the message".
#[test]
fn an_assert_or_a_panic_whose_condition_needs_temporaries_compiles_with_its_message() {
    let src = r#"
fn mk() -> List[float] { return [1.0, 2.0, 3.0] }
fn first_not_one(xs: List[float]) -> float {
    assert(xs[0] != 1.0, "A: the first is one")
    return xs[1]
}
fn positive_at(xs: List[float], i: int) -> float {
    assert(xs[i] > 0.5, "A: not positive")
    return xs[i]
}
fn big_at(xs: List[float], i: int) -> float {
    if xs[i] > 1.5 { panic("P: big") }
    return xs[i]
}
"#;
    let mut h = Harness::new(src, &["first_not_one", "positive_at", "big_at"]);
    let table = h.compiled.literals.clone();
    assert_eq!(table, ["A: the first is one", "A: not positive", "P: big"]);
    let xs = Arg::Ref(h.make("mk"));
    for (f, args, code, text) in [
        ("first_not_one", vec![], FAULT_ASSERT, "A: the first is one"),
        ("positive_at", vec![Arg::Int(1)], FAULT_NONE, ""),
        ("big_at", vec![Arg::Int(0)], FAULT_NONE, ""),
        ("big_at", vec![Arg::Int(2)], FAULT_PANIC, "P: big"),
        ("big_at", vec![Arg::Int(3)], FAULT_BOUNDS, ""),
    ] {
        let mut all = vec![xs.clone()];
        all.extend(args);
        let want = h.interpret(f, &all);
        let (got, io) = h.run_compiled(f, &all);
        assert_eq!(got, want, "{f}");
        assert_eq!(io.fault.code, code, "{f}");
        if !text.is_empty() {
            assert_eq!(table[io.fault.aux as usize], text, "{f}");
        }
    }
}
