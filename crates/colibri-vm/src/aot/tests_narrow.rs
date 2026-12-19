//! Row 9 part 3: `f32` and the integer types other than `int` as values of compiled code (design
//! 6.2, `NarrowNum`): parameters, results, arithmetic, comparisons, bit operations, conversions
//! and methods, run compiled and in the interpreter on the same inputs. A result is compared bit
//! for bit, a fault must be the same fault in the same function on the same line.

use colibri_check::types::IntTy;
use colibri_rt_abi::{FAULT_CONVERT, FAULT_DIV_ZERO, FAULT_INTRINSIC, FAULT_OVERFLOW};

use super::diff::{DIFF_F32, narrow_arg, narrow_edges};
use super::tests::{Arg, Harness, Outcome};

/// Every integer type but `int`, by its name in the source.
pub(super) const NARROW: [(&str, IntTy); 7] = [
    ("i8", IntTy::I8),
    ("i16", IntTy::I16),
    ("i32", IntTy::I32),
    ("u8", IntTy::U8),
    ("u16", IntTy::U16),
    ("u32", IntTy::U32),
    ("u64", IntTy::U64),
];

/// The operands of a binary operation on `ty`: the edges that matter to its range checks.
fn pair_edges(ty: IntTy) -> Vec<i128> {
    let mut v: Vec<i128> = vec![
        ty.min(),
        ty.min() + 1,
        -1,
        0,
        1,
        2,
        3,
        7,
        8,
        15,
        16,
        100,
        ty.max() / 2,
        ty.max() / 2 + 1,
        ty.max() - 1,
        ty.max(),
    ];
    v.retain(|x| ty.fits(*x));
    v.sort_unstable();
    v.dedup();
    v
}

/// The program of one type: every operator and method that has a compiled form, as a function of
/// operands of that type.
fn ops_of(t: &str, ty: IntTy) -> (String, Vec<String>) {
    let mut src = String::new();
    let mut names = Vec::new();
    let mut def = |name: &str, params: &str, ret: &str, body: &str| {
        let name = format!("{t}_{name}");
        src.push_str(&format!(
            "fn {name}({params}) -> {ret} {{ return {body} }}\n"
        ));
        names.push(name);
    };
    let ab = format!("a: {t}, b: {t}");
    for (n, op) in [
        ("add", "+"),
        ("sub", "-"),
        ("mul", "*"),
        ("div", "/"),
        ("rem", "%"),
        ("and", "&"),
        ("or", "|"),
        ("xor", "^"),
    ] {
        def(n, &ab, t, &format!("a {op} b"));
    }
    for (n, op) in [
        ("lt", "<"),
        ("le", "<="),
        ("gt", ">"),
        ("ge", ">="),
        ("eq", "=="),
        ("ne", "!="),
    ] {
        def(n, &ab, "bool", &format!("a {op} b"));
    }
    // The count of a shift is an integer of any type.
    for (n, op) in [("shl", "<<"), ("shr", ">>")] {
        def(n, &format!("a: {t}, n: int"), t, &format!("a {op} n"));
        def(
            &format!("{n}_u8"),
            &format!("a: {t}, n: u8"),
            t,
            &format!("a {op} n"),
        );
        def(
            &format!("{n}_i8"),
            &format!("a: {t}, n: i8"),
            t,
            &format!("a {op} n"),
        );
        def(
            &format!("{n}_u64"),
            &format!("a: {t}, n: u64"),
            t,
            &format!("a {op} n"),
        );
    }
    def("not", &format!("a: {t}"), t, "~a");
    if ty.is_signed() {
        def("neg", &format!("a: {t}"), t, "-a");
        def("abs", &format!("a: {t}"), t, "a.abs()");
    }
    for (n, m) in [
        ("min", "min"),
        ("max", "max"),
        ("wadd", "wrapping_add"),
        ("wsub", "wrapping_sub"),
        ("wmul", "wrapping_mul"),
        ("sadd", "saturating_add"),
        ("ssub", "saturating_sub"),
        ("smul", "saturating_mul"),
    ] {
        def(n, &ab, t, &format!("a.{m}(b)"));
    }
    def(
        "clamp",
        &format!("a: {t}, lo: {t}, hi: {t}"),
        t,
        "a.clamp(lo, hi)",
    );
    def("pow", &format!("a: {t}, n: int"), t, "a.pow(n)");
    // The conversions: to and from every other numeric type.
    def("to_int", &format!("a: {t}"), "int", "int(a)");
    def("to_float", &format!("a: {t}"), "float", "float(a)");
    def("to_f32", &format!("a: {t}"), "f32", "f32(a)");
    def("from_int", "x: int", t, &format!("{t}(x)"));
    def("from_float", "x: float", t, &format!("{t}(x)"));
    def("from_f32", "x: f32", t, &format!("{t}(x)"));
    for (u, _) in NARROW.iter().filter(|(u, _)| *u != t) {
        def(
            &format!("to_{u}"),
            &format!("a: {t}"),
            u,
            &format!("{u}(a)"),
        );
    }
    (src, names)
}

fn is_float_param(h: &Harness, name: &str, i: usize) -> Option<colibri_check::types::Ty> {
    h.program.fns[h.fn_id(name).0 as usize]
        .sig
        .params
        .get(i)
        .cloned()
}

/// Floats at the edges of the integer ranges that `FLOATS` does not have: past `2^63` (a `u64`
/// that is no `i64`), just under `2^64`, and the fractions that truncate to an edge.
const FLOAT_EDGES: [f64; 12] = [
    9.3e18,
    1.0e19,
    18_446_744_073_709_549_568.0,
    9_223_372_036_854_775_808.0,
    4_294_967_295.5,
    4_294_967_296.0,
    2_147_483_647.5,
    -2_147_483_648.5,
    255.5,
    256.0,
    65_535.9,
    -128.5,
];

/// The inputs of every parameter of `name`, as the cross product (at most a few thousand).
fn inputs(h: &Harness, name: &str, ty: IntTy) -> Vec<Vec<Arg>> {
    use colibri_check::types::Ty;
    let n = h.program.fns[h.fn_id(name).0 as usize].sig.params.len();
    let mut out: Vec<Vec<Arg>> = vec![Vec::new()];
    for i in 0..n {
        let pool: Vec<Arg> = match is_float_param(h, name, i).expect("a parameter") {
            Ty::Int(IntTy::I64) => {
                // A shift count or an exponent, or a plain `int` operand: the edges of the type
                // and of `i64`.
                let mut v: Vec<i64> = vec![
                    -1,
                    0,
                    1,
                    2,
                    3,
                    7,
                    8,
                    9,
                    15,
                    16,
                    31,
                    32,
                    33,
                    63,
                    64,
                    65,
                    100,
                    255,
                    256,
                    65_536,
                    1 << 32,
                    i64::MAX,
                    i64::MIN,
                    -128,
                    -129,
                    127,
                    128,
                ];
                v.extend(
                    pair_edges(ty)
                        .into_iter()
                        .filter_map(|x| i64::try_from(x).ok()),
                );
                v.sort_unstable();
                v.dedup();
                v.into_iter().map(Arg::Int).collect()
            }
            Ty::Int(t) if t == ty => pair_edges(t)
                .into_iter()
                .map(|v| narrow_arg(t, v))
                .collect(),
            Ty::Int(t) => narrow_edges(t)
                .into_iter()
                .map(|v| narrow_arg(t, v))
                .collect(),
            Ty::Float => super::tests::FLOATS
                .iter()
                .chain(&FLOAT_EDGES)
                .map(|&f| Arg::Float(f))
                .collect(),
            Ty::F32 => DIFF_F32
                .iter()
                .map(|&b| Arg::F32(f32::from_bits(b)))
                .collect(),
            other => panic!("{other:?}"),
        };
        out = out
            .into_iter()
            .flat_map(|prefix| {
                pool.iter().map(move |a| {
                    let mut p = prefix.clone();
                    p.push(a.clone());
                    p
                })
            })
            .collect();
    }
    out
}

/// What a whole program of one type saw: calls and faults by code.
#[derive(Default, Debug)]
pub(super) struct Seen {
    pub calls: usize,
    pub overflow: usize,
    pub div_zero: usize,
    pub intrinsic: usize,
    pub convert: usize,
}

fn run_type(t: &str, ty: IntTy) -> Seen {
    let (src, names) = ops_of(t, ty);
    let roots: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut h = Harness::new(&src, &roots);
    let mut seen = Seen::default();
    for name in &names {
        for args in inputs(&h, name, ty) {
            seen.calls += 1;
            if let Outcome::Fault(o) = h.check(name, &args) {
                match o.code {
                    FAULT_OVERFLOW => seen.overflow += 1,
                    FAULT_DIV_ZERO => seen.div_zero += 1,
                    FAULT_INTRINSIC => seen.intrinsic += 1,
                    FAULT_CONVERT => seen.convert += 1,
                    other => panic!("{name}({args:?}): the fault {other}"),
                }
            }
        }
    }
    seen
}

macro_rules! per_type {
    ($($test:ident: $t:literal, $ty:expr;)*) => {$(
        /// Every operator, conversion and method on the type, compiled and interpreted.
        #[test]
        fn $test() {
            let seen = run_type($t, $ty);
            eprintln!("{}: {seen:?}", $t);
            assert!(seen.calls > 5000, "{seen:?}");
            // Every kind of fault of an integer operation was reached.
            assert!(seen.overflow > 20, "{seen:?}");
            assert!(seen.div_zero > 5, "{seen:?}");
            assert!(seen.intrinsic > 5, "{seen:?}");
            assert!(seen.convert > 5, "{seen:?}");
        }
    )*};
}

per_type! {
    i8_operations_are_the_interpreters: "i8", IntTy::I8;
    i16_operations_are_the_interpreters: "i16", IntTy::I16;
    i32_operations_are_the_interpreters: "i32", IntTy::I32;
    u8_operations_are_the_interpreters: "u8", IntTy::U8;
    u16_operations_are_the_interpreters: "u16", IntTy::U16;
    u32_operations_are_the_interpreters: "u32", IntTy::U32;
    u64_operations_are_the_interpreters: "u64", IntTy::U64;
    // `int` too: its bit operations (`&`, `|`, `^`, `~` and the shifts) are the generic
    // instruction, compiled with the rest of this row.
    int_operations_are_the_interpreters: "int", IntTy::I64;
}

// ---- f32 ----

/// Every operator, method and conversion of an `f32`, and the `%` of a `float` (which has the
/// same form).
fn f32_ops() -> (String, Vec<String>) {
    let mut src = String::new();
    let mut names = Vec::new();
    let mut def = |name: &str, params: &str, ret: &str, body: &str| {
        src.push_str(&format!(
            "fn {name}({params}) -> {ret} {{ return {body} }}\n"
        ));
        names.push(name.to_string());
    };
    for (n, op) in [
        ("add", "+"),
        ("sub", "-"),
        ("mul", "*"),
        ("div", "/"),
        ("rem", "%"),
    ] {
        def(
            &format!("s_{n}"),
            "a: f32, b: f32",
            "f32",
            &format!("a {op} b"),
        );
    }
    for (n, op) in [
        ("lt", "<"),
        ("le", "<="),
        ("gt", ">"),
        ("ge", ">="),
        ("eq", "=="),
        ("ne", "!="),
    ] {
        def(
            &format!("s_{n}"),
            "a: f32, b: f32",
            "bool",
            &format!("a {op} b"),
        );
    }
    def("s_neg", "a: f32", "f32", "-a");
    for m in ["abs", "sqrt", "floor", "ceil", "round"] {
        def(&format!("s_{m}"), "a: f32", "f32", &format!("a.{m}()"));
    }
    def("s_is_nan", "a: f32", "bool", "a.is_nan()");
    def("s_min", "a: f32, b: f32", "f32", "a.min(b)");
    def("s_max", "a: f32, b: f32", "f32", "a.max(b)");
    def(
        "s_clamp",
        "a: f32, lo: f32, hi: f32",
        "f32",
        "a.clamp(lo, hi)",
    );
    // The implicit widening, and the calls that name it.
    def("s_widen", "a: f32", "float", "a");
    def("s_to_float", "a: f32", "float", "float(a)");
    def("s_mixed", "a: f32, x: float", "float", "a * x + a");
    def("s_from_float", "x: float", "f32", "f32(x)");
    def("s_from_int", "x: int", "f32", "f32(x)");
    def("s_to_int", "a: f32", "int", "int(a)");
    def("s_same", "a: f32", "f32", "f32(a)");
    for (t, _) in NARROW {
        def(&format!("s_to_{t}"), "a: f32", t, &format!("{t}(a)"));
        def(&format!("s_from_{t}"), &format!("a: {t}"), "f32", "f32(a)");
    }
    // A chain of single-precision operations: each one rounds, so the result differs from the
    // same expression in `float`.
    def(
        "s_chain",
        "a: f32, b: f32",
        "f32",
        "(a * b + a) / (b - a) * 0.1 + 3.0",
    );
    // The `%` of a `float`.
    def("f_rem", "a: float, b: float", "float", "a % b");
    (src, names)
}

#[test]
fn f32_operations_are_the_interpreters_bit_for_bit() {
    use colibri_check::types::Ty;
    let (src, names) = f32_ops();
    let roots: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut h = Harness::new(&src, &roots);
    let (mut calls, mut faults) = (0, 0);
    for name in &names {
        let tys = h.program.fns[h.fn_id(name).0 as usize].sig.params.clone();
        let pool = |t: &Ty| -> Vec<Arg> {
            match t {
                Ty::F32 => DIFF_F32
                    .iter()
                    .map(|&b| Arg::F32(f32::from_bits(b)))
                    .collect(),
                Ty::Float => super::tests::FLOATS
                    .iter()
                    .map(|&f| Arg::Float(f))
                    .collect(),
                Ty::Int(IntTy::I64) => super::tests::INTS.iter().map(|&i| Arg::Int(i)).collect(),
                Ty::Int(t) => narrow_edges(*t)
                    .into_iter()
                    .map(|v| narrow_arg(*t, v))
                    .collect(),
                other => panic!("{other:?}"),
            }
        };
        let mut all: Vec<Vec<Arg>> = vec![Vec::new()];
        for t in &tys {
            let p = pool(t);
            all = all
                .into_iter()
                .flat_map(|prefix| {
                    p.iter().map(move |a| {
                        let mut v = prefix.clone();
                        v.push(a.clone());
                        v
                    })
                })
                .collect();
        }
        for args in all {
            calls += 1;
            // With two NaN operands the bits of the result are the hardware's choice of the two
            // (x86-64 and Arm differ, and so does the C library's `fmod`): only the class must
            // match. With at most one, the result is bit for bit.
            let nans = args
                .iter()
                .filter(|a| match a {
                    Arg::F32(x) => x.is_nan(),
                    Arg::Float(x) => x.is_nan(),
                    _ => false,
                })
                .count();
            let out = if nans < 2 {
                h.check(name, &args)
            } else {
                let want = h.interpret(name, &args);
                let (got, _) = h.run_compiled(name, &args);
                let both_nan = match (&got, &want) {
                    (Outcome::F32(a), Outcome::F32(b)) => {
                        f32::from_bits(*a).is_nan() && f32::from_bits(*b).is_nan()
                    }
                    (Outcome::Float(a), Outcome::Float(b)) => {
                        f64::from_bits(*a).is_nan() && f64::from_bits(*b).is_nan()
                    }
                    _ => false,
                };
                assert!(
                    both_nan || got == want,
                    "{name}({args:?}): {got:?} {want:?}"
                );
                got
            };
            if matches!(out, Outcome::Fault(_)) {
                faults += 1;
            }
        }
    }
    eprintln!("f32: {calls} calls, {faults} faulted");
    assert!(calls > 5000 && faults > 100, "{calls} {faults}");
}

// ---- f32 and the narrow types in parameters, fields, list elements, constants and patterns ----

/// A class with a field of each width, lists of narrow elements, `f32` widened to `float`, a
/// `match` on a narrow integer, and `for x in` over `f32`.
pub(super) const SHAPES: &str = r#"
class Mix { a: f32, b: i32, c: u8, d: u64, e: i16, f: bool }
fn mk_mix() -> Mix {
    return Mix { a: f32(1.5), b: i32(-7), c: u8(200), d: u64(3), e: i16(-300), f: true }
}
fn fl() -> List[f32] { return [f32(1.5), f32(-2.0), f32(0.25)] }
fn il() -> List[i32] { return [i32(4), i32(-5), i32(6)] }
fn ul() -> List[u8] { return [u8(1), u8(250), u8(3)] }
fn dl() -> List[u64] { return [u64(1), u64(2), u64(3)] }
fn mix_read(m: Mix) -> float {
    return float(m.a) + float(m.b) + float(m.c) + float(m.d) + float(m.e)
}
fn mix_put_f32(m: Mix, v: f32) -> f32 { m.a = v; return m.a }
fn mix_put_i32(m: Mix, v: i32) -> i32 { m.b = v; return m.b }
fn mix_put_u8(m: Mix, v: u8) -> u8 { m.c = v; return m.c }
fn mix_put_u64(m: Mix, v: u64) -> u64 { m.d = v; return m.d }
fn mix_put_i16(m: Mix, v: i16) -> i16 { m.e = v; return m.e }
fn mix_step(m: Mix, x: f32) -> f32 {
    m.a = m.a * x + m.a
    m.b = m.b + i32(1)
    m.c = m.c + u8(1)
    m.d = m.d * u64(3)
    return m.a
}
fn fl_sum(xs: List[f32]) -> f32 {
    let mut a = f32(0.0)
    for i in 0..xs.len() { a = a + xs[i] }
    return a
}
fn fl_put(xs: List[f32], i: int, v: f32) { xs[i] = v }
fn fl_each(xs: List[f32]) -> float {
    let mut a = 0.0
    for x in xs { a = a + x }
    return a
}
fn il_bump(xs: List[i32], i: int) -> i32 {
    xs[i] = xs[i] + i32(1)
    return xs[i]
}
fn ul_put(xs: List[u8], i: int, v: u8) -> u8 { xs[i] = v; return xs[i] }
fn dl_put(xs: List[u64], i: int, v: u64) -> u64 { xs[i] = v; return xs[i] }
fn widen(x: f32) -> float {
    let mut a = 0.0
    for i in 0..10 { a = a + x }
    return a
}
fn mixed(i: int) -> float {
    let y = f32(float(i) * 0.5)
    let z = y * y
    let mut k: i32 = 0
    k = k.wrapping_add(i32(i))
    return float(z) + float(k)
}
fn match_u8(x: u8) -> int {
    match x {
        0 => { return 1 }
        255 => { return 2 }
        _ => { return 3 }
    }
}
fn match_u64(x: u64) -> int {
    match x {
        0 => { return 1 }
        18446744073709551615 => { return 2 }
        _ => { return 3 }
    }
}
fn bits_of(x: u32, n: int) -> u32 { return (x << n) ^ (x >> 3) | ~x }
"#;

pub(super) const SHAPE_ROOTS: [&str; 18] = [
    "mix_read",
    "mix_put_f32",
    "mix_put_i32",
    "mix_put_u8",
    "mix_put_u64",
    "mix_put_i16",
    "mix_step",
    "fl_sum",
    "fl_put",
    "fl_each",
    "il_bump",
    "ul_put",
    "dl_put",
    "widen",
    "mixed",
    "match_u8",
    "match_u64",
    "bits_of",
];

pub(super) const SHAPE_MAKERS: [&str; 5] = ["mk_mix", "fl", "il", "ul", "dl"];

/// Module values of `f32` and the narrow types, read through the const table of an activated
/// graph.
pub(super) const CONSTS: &str = r#"
class P { n: int }
fn make() -> P { return P { n: 0 } }
fn mk_f32() -> f32 { return f32(0.1) }
fn mk_i32() -> i32 { return i32(-70000) }
fn mk_u8() -> u8 { return u8(250) }
fn mk_u64() -> u64 { return u64(1) << 63 }
const GF = mk_f32()
const GI = mk_i32()
const GB = mk_u8()
const GU = mk_u64()
const FT = [f32(0.5), f32(0.25), f32(-0.0)]
const UT = [u64(1), u64(1) << 63]
fn c_f32(x: f32) -> f32 { return x * GF }
fn c_i32(x: i32) -> i32 { return x + GI }
fn c_u8(x: u8) -> u8 { return x + GB }
fn c_u64(x: u64) -> u64 { return x + GU }
fn c_ft(i: int) -> f32 { return FT[i] }
fn c_ut(i: int) -> u64 { return UT[i] }
fn c_widen() -> float { return float(GF) + float(GI) + float(GB) }
"#;

pub(super) const CONST_ROOTS: [&str; 7] =
    ["c_f32", "c_i32", "c_u8", "c_u64", "c_ft", "c_ut", "c_widen"];

/// A root's parameter of a type narrower than 64 bits is an `i64` from the host: one outside the
/// type is the `CONVERT` fault at the entry, on the function's first line, before any operation
/// sees it (a `u32` of `i64::MIN` divided by one of `-1` would otherwise be a `sdiv` that traps
/// in the CPU). A callee is not checked again (its caller's value is in range), and `u64`, `int`
/// and `f32` have no value outside their type.
#[test]
fn a_root_parameter_outside_its_type_is_a_fault_at_the_entry() {
    let src = "\
fn f(a: u8, b: i16, c: u64, d: f32) -> int {
    let x = int(a) + int(b)
    return x + int(c % u64(7)) + int(d)
}
fn quot(a: u32, b: u32) -> u32 {
    return a / b
}
fn squot(a: i8, b: i8) -> i8 {
    return a / b
}
fn outer(x: int) -> int {
    return inner(u8(x % 256))
}
fn inner(a: u8) -> int {
    return int(a)
}
";
    let mut h = Harness::new(src, &["f", "quot", "squot", "outer"]);
    let fault = |h: &Harness, name: &str, args: &[Arg]| match h.run_compiled(name, args).0 {
        Outcome::Fault(o) => (o.code, o.function, o.line),
        other => panic!("{name}({args:?}): {other:?}"),
    };
    let one = |a: i64, b: i64| vec![Arg::Int(a), Arg::Int(b), Arg::U64(u64::MAX), Arg::F32(-0.5)];
    // In range: the interpreter's result.
    for (a, b) in [(0, -32_768), (255, 32_767), (7, -1)] {
        h.check("f", &one(a, b));
    }
    for (a, b) in [(256, 0), (-1, 0), (0, 32_768), (0, -32_769), (i64::MIN, 0)] {
        assert_eq!(
            fault(&h, "f", &one(a, b)),
            (FAULT_CONVERT, "f".to_string(), 1),
            "f({a}, {b})"
        );
    }
    for name in ["quot", "squot"] {
        assert_eq!(
            fault(&h, name, &[Arg::Int(i64::MIN), Arg::Int(-1)]),
            (
                FAULT_CONVERT,
                name.to_string(),
                5 + 3 * u32::from(name == "squot")
            ),
            "{name}"
        );
    }
    h.check("quot", &[Arg::Int(4_294_967_295), Arg::Int(2)]);
    h.check("squot", &[Arg::Int(-128), Arg::Int(-1)]);
    for x in [0, 255, 256, -1, i64::MAX] {
        h.check("outer", &[Arg::Int(x)]);
    }
}

/// A root's `bool` parameter is a byte from the host, and compiled code takes it to be 0 or 1:
/// `!b` flips the low bit (`!2` would be 3, true), and `b == c` compares bytes (a byte stored
/// into a field is a `bool` that the host reads). Any other byte is the `CONVERT`
/// fault at the entry, on the function's first line, before any of that. A callee is not checked
/// (its caller passes a valid `bool`).
#[test]
fn a_bool_root_parameter_other_than_0_and_1_is_a_fault_at_the_entry() {
    let src = "\
fn flip(a: bool, n: int) -> int {
    if !a { return n }
    return n + 1
}
fn same(a: bool, b: bool) -> bool {
    return a == b
}
fn outer(x: int) -> bool {
    return inner(x > 0)
}
fn inner(a: bool) -> bool {
    return !a
}
";
    let mut h = Harness::new(src, &["flip", "same", "outer"]);
    let fault = |h: &Harness, name: &str, args: &[Arg]| match h.run_compiled(name, args).0 {
        Outcome::Fault(o) => (o.code, o.function, o.line),
        other => panic!("{name}({args:?}): {other:?}"),
    };
    // Valid bools: the interpreter's result.
    for a in [false, true] {
        h.check("flip", &[Arg::Bool(a), Arg::Int(5)]);
        for b in [false, true] {
            h.check("same", &[Arg::Bool(a), Arg::Bool(b)]);
        }
    }
    for x in [-1, 0, 1] {
        h.check("outer", &[Arg::Int(x)]);
    }
    // A byte that is no bool: a fault, wherever the parameter is and whatever it is used for.
    for bad in [2, 3, 0x80, 0xff] {
        let raw = Arg::Int(bad);
        assert_eq!(
            fault(&h, "flip", &[raw.clone(), Arg::Int(5)]),
            (FAULT_CONVERT, "flip".to_string(), 1),
            "flip({bad})"
        );
        assert_eq!(
            fault(&h, "same", &[Arg::Bool(true), raw.clone()]),
            (FAULT_CONVERT, "same".to_string(), 5),
            "same(true, {bad})"
        );
        assert_eq!(
            fault(&h, "same", &[raw, Arg::Bool(true)]),
            (FAULT_CONVERT, "same".to_string(), 5),
            "same({bad}, true)"
        );
    }
}

/// The range patterns of a `match` (`a..b`, `a..=b`, `..b`, `..=b`, `a..`) on every integer type,
/// compiled against the interpreter, on the values around each bound and at the ends of the type.
/// A `u64` register holds its 64 bits, so the compare is unsigned: a value above `i64::MAX` is
/// above a small bound (a signed compare would call it negative and below it).
#[test]
fn range_patterns_match_what_the_interpreter_matches_on_every_integer_type() {
    let mut types = vec![("int", IntTy::I64)];
    types.extend(NARROW);
    let mut checked = 0;
    for (t, ty) in types {
        let (min, max) = (ty.min(), ty.max());
        let third = (max - min) / 3;
        let (a, b) = (min + third, min + 2 * third);
        // Every form, with bounds in the middle and at the ends of the type.
        let mut ranges: Vec<String> = Vec::new();
        for (lo, hi) in [
            (a, b),
            (min, max),
            (min, min + 1),
            (max - 1, max),
            (a, a + 1),
        ] {
            ranges.push(format!("{lo}..{hi}"));
            ranges.push(format!("{lo}..={hi}"));
        }
        for x in [a, min, min + 1, max - 1, max, 0, 1, 5] {
            let x = x.clamp(min, max);
            ranges.push(format!("..{x}"));
            ranges.push(format!("..={x}"));
            ranges.push(format!("{x}.."));
        }
        // `..` of a bound that makes the exclusive range empty (`..min`) is an error of the
        // checker, so it is left out; the ones that are not empty stay.
        ranges.retain(|r| {
            !(r.starts_with("..") && !r.starts_with("..=") && r[2..] == min.to_string())
        });
        let mut src = String::new();
        for (i, r) in ranges.iter().enumerate() {
            src.push_str(&format!(
                "fn r{i}(x: {t}) -> int {{\n    match x {{\n        {r} => {{ return 1 }}\n        _ => {{ return 0 }}\n    }}\n}}\n"
            ));
        }
        let names: Vec<String> = (0..ranges.len()).map(|i| format!("r{i}")).collect();
        let roots: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut h = Harness::new(&src, &roots);
        let mut values: Vec<i128> = vec![
            min,
            min + 1,
            max - 1,
            max,
            0,
            1,
            2,
            4,
            5,
            6,
            7,
            99,
            100,
            101,
        ];
        for k in [a, b] {
            values.extend([k - 1, k, k + 1]);
        }
        values.extend([max / 2, max / 2 + 1, min / 2]);
        values.retain(|v| (min..=max).contains(v));
        values.sort_unstable();
        values.dedup();
        for name in &names {
            for &v in &values {
                let arg = if ty == IntTy::U64 {
                    Arg::U64(v as u64)
                } else {
                    Arg::Int(v as i64)
                };
                h.check(name, &[arg]);
                checked += 1;
            }
        }
    }
    assert!(checked > 5000, "{checked}");
}

/// Ranges among other arms: the first arm that matches wins, a binding with a range (`1..=9 as n`)
/// and a guard see the value, an or-pattern of ranges, and an arm after a range that did not match.
#[test]
fn range_arms_mix_with_literals_bindings_guards_and_or_patterns() {
    let src = "\
fn grade(x: int) -> int {
    match x {
        ..0 => { return -1 }
        0 => { return 0 }
        1..=9 => { return 1 }
        10..100 => { return 2 }
        100..=199 as n => { return n }
        200..=300 | 400.. => { return 3 }
        301..400 => { return 4 }
        _ => { return 5 }
    }
}
fn guarded(x: u8, odd: bool) -> int {
    match x {
        0..=127 if odd => { return 1 }
        0..=127 => { return 2 }
        _ => { return 3 }
    }
}
fn big(x: u64) -> int {
    match x {
        0..=9 => { return 1 }
        10..=9223372036854775807 => { return 2 }
        9223372036854775808..=18446744073709551614 => { return 3 }
        _ => { return 4 }
    }
}
fn looped(n: int) -> int {
    let mut a = 0
    for i in 0..n {
        match i % 7 {
            0..=1 => { a += 1 }
            2..5 => { a += 10 }
            _ => { a += 100 }
        }
    }
    return a
}
";
    let mut h = Harness::new(src, &["grade", "guarded", "big", "looped"]);
    for x in [
        i64::MIN,
        -5,
        -1,
        0,
        1,
        9,
        10,
        99,
        100,
        150,
        199,
        200,
        201,
        300,
        301,
        350,
        399,
        400,
        401,
        i64::MAX,
    ] {
        h.check("grade", &[Arg::Int(x)]);
    }
    for x in 0..=255 {
        for odd in [false, true] {
            h.check("guarded", &[Arg::Int(x), Arg::Bool(odd)]);
        }
    }
    for x in [
        0,
        9,
        10,
        i64::MAX as u64,
        i64::MAX as u64 + 1,
        u64::MAX - 1,
        u64::MAX,
    ] {
        h.check("big", &[Arg::U64(x)]);
    }
    for n in [0, 1, 7, 50] {
        h.check("looped", &[Arg::Int(n)]);
    }
}

/// A range of `char`s is still refused (`char` has no compiled form), at the parameter that holds
/// it and with that reason, not as a range pattern.
#[test]
fn a_char_range_pattern_is_refused_for_its_type() {
    let src = "fn f(c: char) -> int {\n    match c {\n        'a'..='z' => { return 1 }\n        _ => { return 0 }\n    }\n}\n";
    let r = super::tests::refusal(src, "f");
    assert_eq!((r.function.as_str(), r.line), ("f", 1), "{r}");
    assert!(
        r.reason.contains("no compiled form for the type char"),
        "{r}"
    );
}
