//! Row 16, inlining of small functions (plan row 16, design 7.5; `inline.rs`). Each program here
//! runs through the differential runner three ways, with the default size, with no call inlined
//! and with every call inlined that the growth limit allows, and each way must be the
//! interpreter's, bit for bit; the programs are chosen so that the calls that are inlined are the
//! ones the test is about (the report says which were).
//!
//! The direct tests below them pin what the differential runner cannot see: the fault record of
//! an inlined callee (its function, line and `aux`) and that the caller stops where it did, the
//! budget (what a program pays does not depend on inlining), the static stack bound (what is left
//! of the calls, and that a callee's use of the table is its caller's), hook mode (the entry and
//! exit of an inlined body), the options and the program hash, and the heuristic itself.

use std::collections::{BTreeMap, BTreeSet};

use colibri_check::hir::FnId;
use colibri_rt_abi::{
    FAULT_ASSERT, FAULT_BOUNDS, FAULT_BUDGET, FAULT_CONVERT, FAULT_DIV_ZERO, FAULT_HELD_LIST,
    FAULT_INTRINSIC, FAULT_NONE, FAULT_OVERFLOW, FAULT_PANIC, Fault,
};

use super::diff::{Report, Spec, run_program};
use super::tests::{Arg, Harness, Outcome, Setup, contents};
use super::{INLINE_GROWTH, INLINE_MAX, Options};

fn opts(inline: u16) -> Options {
    Options {
        inline,
        ..Options::default()
    }
}

/// The three ways: the default, no call inlined, every call inlined that the growth limit allows.
const WAYS: [(&str, u16); 3] = [
    ("the default", INLINE_MAX),
    ("no inlining", 0),
    ("everything", u16::MAX),
];

fn build(inline: u16, src: &str, roots: &[&str]) -> Harness {
    let setup = Setup {
        options: opts(inline),
        ..Setup::default()
    };
    Harness::build(&setup, src, roots).unwrap_or_else(|e| panic!("{e}"))
}

/// Runs `src` through the differential runner in each way and checks that the calls in `inlined`
/// (as `(caller, callee)`) are inlined in the two ways that inline and that none is in the third.
fn diff(
    what: &str,
    src: &str,
    roots: &[&str],
    makers: &[&str],
    inlined: &[(&str, &str)],
) -> Report {
    let mut first = None;
    for (way, inline) in WAYS {
        let mut spec = Spec::new(roots, makers);
        spec.cap = 300;
        spec.options = opts(inline);
        let r = run_program(src, &spec, Setup::default());
        r.assert_clean(&format!("{what} ({way})"));
        assert!(r.calls > 0, "{what} ({way}): nothing was called");
        if inline == 0 {
            assert!(r.inlined.is_empty(), "{what}: {:?}", r.inlined);
        }
        for (caller, callee) in inlined {
            let there = r.inlined.iter().any(|(a, b)| a == caller && b == callee);
            assert_eq!(
                there,
                inline != 0,
                "{what} ({way}): {caller} -> {callee} in {:?}",
                r.inlined
            );
        }
        first.get_or_insert(r);
    }
    first.expect("a way")
}

// ---- differential programs ----

const FAULTS: &str = r#"
class Log { a: int, b: int, f: float }
fn make_log() -> Log { return Log { a: 0, b: 0, f: 0.0 } }
fn div_by(a: int, b: int) -> int {
    return a / b
}
fn add_ov(a: int, b: int) -> int {
    return a + b
}
fn at(b: Buffer[float], i: int) -> float {
    return b[i]
}
fn to_int(x: float) -> int {
    return int(x)
}
fn must(k: int) {
    assert(k > 0, "A: k must be positive")
}
fn three(k: int) -> int {
    if k == 3 { panic("P: three") }
    return k
}
fn within(x: int, lo: int, hi: int) -> int {
    return x.clamp(lo, hi)
}
fn put(l: Log, k: int) {
    l.a = k
}
fn c_div(l: Log, a: int, b: int) -> int {
    l.a = 1
    let r = div_by(a, b)
    l.b = r
    return r + 1
}
fn c_add(l: Log, a: int, b: int) -> int {
    l.a = 1
    let r = add_ov(a, b)
    l.b = r
    return r
}
fn c_at(l: Log, b: Buffer[float], i: int) -> float {
    l.a = 1
    let r = at(b, i)
    l.f = r
    return r
}
fn c_to_int(l: Log, x: float) -> int {
    l.a = 1
    let r = to_int(x)
    l.b = r
    return r
}
fn c_must(l: Log, k: int) {
    l.a = 1
    must(k)
    l.b = k
}
fn c_three(l: Log, k: int) -> int {
    l.a = 1
    let r = three(k)
    l.b = r
    return r
}
fn c_within(l: Log, x: int, lo: int, hi: int) -> int {
    l.a = 1
    let r = within(x, lo, hi)
    l.b = r
    return r
}
fn c_put(l: Log, k: int) {
    put(l, k)
    l.b = 1
}
"#;

const FAULT_ROOTS: [&str; 8] = [
    "c_div", "c_add", "c_at", "c_to_int", "c_must", "c_three", "c_within", "c_put",
];

#[test]
fn faults_inside_an_inlined_callee_are_the_interpreters() {
    let r = diff(
        "faults",
        FAULTS,
        &FAULT_ROOTS,
        &["make_log"],
        &[
            ("c_div", "div_by"),
            ("c_add", "add_ov"),
            ("c_at", "at"),
            ("c_to_int", "to_int"),
            ("c_must", "must"),
            ("c_three", "three"),
            ("c_within", "within"),
            ("c_put", "put"),
        ],
    );
    // Every kind of fault of the callees was reached, in the callee, by the runner.
    assert!(r.faults > 100, "{} faults", r.faults);
    for code in [
        FAULT_OVERFLOW,
        FAULT_DIV_ZERO,
        FAULT_BOUNDS,
        FAULT_CONVERT,
        FAULT_ASSERT,
        FAULT_PANIC,
        FAULT_INTRINSIC,
        colibri_rt_abi::FAULT_FROZEN_WRITE,
    ] {
        assert!(
            r.fault_codes[code as usize] > 0,
            "no call faulted {}",
            colibri_rt_abi::fault_name(code)
        );
    }
}

const NESTED: &str = r#"
fn l3(x: int, d: int) -> int { return x / d }
fn l2(x: int, d: int) -> int { return l3(x + 1, d) * 2 }
fn l1(x: int, d: int) -> int { return l2(x, d) + l2(x + 5, d) }
fn l0(x: int, d: int) -> int { return l1(x, d) - 1 }
"#;

#[test]
fn nested_inlining_is_the_interpreters() {
    let r = diff(
        "nested",
        NESTED,
        &["l0"],
        &[],
        &[("l2", "l3"), ("l1", "l2"), ("l0", "l1")],
    );
    // The two calls of `l2` in `l1` are two sites.
    assert_eq!(
        r.inlined
            .iter()
            .filter(|(a, b)| a == "l1" && b == "l2")
            .count(),
        2
    );
    assert!(r.faults > 0);
}

#[test]
fn nested_inlining_leaves_the_root_with_no_call() {
    let h = build(INLINE_MAX, NESTED, &["l0"]);
    // The bound is the root's own frame: nothing is called, nothing uses the table.
    let root = h.fn_id("l0");
    let frame = h
        .compiled
        .stack
        .frames
        .iter()
        .find(|(f, _)| *f == root)
        .unwrap()
        .1;
    assert_eq!(h.compiled.stack.roots, [(root, frame)]);
    // And without inlining the bound is the whole chain.
    let off = build(0, NESTED, &["l0"]);
    assert!(off.compiled.stack.bound > h.compiled.stack.bound);
}

const DEFERS: &str = r#"
class Log { a: int, b: int, c: int }
fn make_log() -> Log { return Log { a: 0, b: 0, c: 0 } }
fn bump(l: Log, k: int) {
    defer l.b = l.b + 1
    l.a = l.a + k
}
fn guarded(l: Log, k: int) -> int {
    defer l.c = l.c + 1
    if k < 0 { return 0 }
    return 100 / k
}
fn twice(l: Log, k: int) -> int {
    bump(l, k)
    bump(l, k * 2)
    return l.a
}
fn use_guarded(l: Log, k: int) -> int {
    let r = guarded(l, k)
    l.a = r
    return r + l.c
}
fn in_a_loop(l: Log, trips: int) -> int {
    let mut s = 0
    for i in 0..trips {
        s += guarded(l, i - 2)
        bump(l, i)
    }
    return s
}
"#;

#[test]
fn a_callee_with_defer_is_the_interpreters() {
    diff(
        "defer",
        DEFERS,
        &["twice", "use_guarded", "in_a_loop"],
        &["make_log"],
        &[
            ("twice", "bump"),
            ("use_guarded", "guarded"),
            ("in_a_loop", "guarded"),
            ("in_a_loop", "bump"),
        ],
    );
}

const LISTS: &str = r#"
class Bag { xs: List[int], n: int }
fn make_bag() -> Bag { return Bag { xs: [3, 1, 4, 1, 5], n: 0 } }
fn total(xs: List[int]) -> int {
    let mut a = 0
    for x in xs { a += x }
    return a
}
fn first_over(xs: List[int], k: int) -> int {
    for x in xs {
        if x > k { return x * 10 }
    }
    return -1
}
fn put(xs: List[int], i: int, k: int) {
    xs[i] = k
}
fn sum_then_write(b: Bag) -> int {
    let t = total(b.xs)
    b.xs[0] = t
    return b.xs[0]
}
fn return_from_the_loop_then_write(b: Bag, k: int) -> int {
    let r = first_over(b.xs, k)
    b.xs[1] = r
    return r
}
fn write_in_the_loop(b: Bag) {
    for x in b.xs { put(b.xs, 1, x) }
}
fn hold_twice(b: Bag) -> int {
    let mut a = 0
    for x in b.xs { a += total(b.xs) * x }
    b.xs[0] = a
    return a
}
"#;

#[test]
fn a_callee_with_a_list_loop_is_the_interpreters() {
    let r = diff(
        "lists",
        LISTS,
        &[
            "sum_then_write",
            "return_from_the_loop_then_write",
            "write_in_the_loop",
            "hold_twice",
        ],
        &["make_bag"],
        &[
            ("sum_then_write", "total"),
            ("return_from_the_loop_then_write", "first_over"),
            ("write_in_the_loop", "put"),
            ("hold_twice", "total"),
        ],
    );
    // The write to a list that is being iterated, in the callee, is the held-list fault.
    assert!(r.fault_codes[FAULT_HELD_LIST as usize] > 0);
}

const DYN: &str = r#"
interface Shape { fn area(self, x: float) -> float }
class Sq { s: float }
class Circ { r: float, n: int }
impl Shape for Sq {
    fn area(self, x: float) -> float => self.s * self.s * x
}
impl Shape for Circ {
    fn area(self, x: float) -> float {
        return 3.0 * self.r * self.r * x + float(100 / self.n)
    }
}
fn mk_shape(seed: int) -> Shape {
    if seed % 2 == 0 { return Sq { s: 1.5 } }
    return Circ { r: 2.0, n: seed % 3 }
}
fn total_area(s: Shape, x: float) -> float {
    return s.area(x) + s.area(x * 2.0)
}
fn through(s: Shape, x: float) -> float {
    return total_area(s, x) * 0.5
}
"#;

#[test]
fn a_dispatch_to_inlined_arms_is_the_interpreters() {
    let r = diff(
        "dyn",
        DYN,
        &["total_area", "through"],
        &["mk_shape"],
        // The arms of the dispatch are direct calls of each implementation.
        &[("total_area", "Sq.area"), ("total_area", "Circ.area")],
    );
    assert!(r.faults > 0, "the division by `n` of zero was reached");
}

const NARROW: &str = r#"
fn mix(a: f32, b: f32) -> f32 { return a * b + a }
fn wide(x: u8, y: u8) -> u8 { return x + y }
fn tri(x: i32) -> i32 { return x * 3 }
fn shl(x: u32, k: u32) -> u32 { return x << k }
fn c_mix(a: float, b: float) -> float { return float(mix(f32(a), f32(b))) }
fn c_wide(a: int, b: int) -> int { return int(wide(u8(a & 255), u8(b & 255))) }
fn c_tri(a: int) -> int { return int(tri(i32(a % 1000000000))) }
fn c_shl(a: int, k: int) -> int { return int(shl(u32(a & 65535), u32(k & 63))) }
"#;

#[test]
fn a_callee_with_f32_and_narrow_ints_is_the_interpreters() {
    let r = diff(
        "narrow",
        NARROW,
        &["c_mix", "c_wide", "c_tri", "c_shl"],
        &[],
        &[
            ("c_mix", "mix"),
            ("c_wide", "wide"),
            ("c_tri", "tri"),
            ("c_shl", "shl"),
        ],
    );
    assert!(r.faults > 0);
}

#[test]
fn a_root_that_is_also_an_inlined_callee_keeps_its_parameter_check() {
    // `r` is a root (the host may pass any `i64` for its `u8`) and a callee of `top`, which
    // inlines it. The root's own function still checks at its entry; the copy inside `top` gets
    // an in-range value from compiled code and computes what the call did.
    let src = "\
fn r(x: u8, k: i16) -> int {
    return int(x) * 3 + int(k)
}
fn top(a: int) -> int {
    return r(u8(a & 255), i16(a % 1000)) * 2 + r(u8(7), i16(-5))
}
";
    for (way, inline) in WAYS {
        let mut h = build(inline, src, &["r", "top"]);
        assert_eq!(
            h.compiled.inlined.contains(&(h.fn_id("top"), h.fn_id("r"))),
            inline != 0,
            "{way}"
        );
        for a in [0, 255, 256, 999, -1, -999, i64::MAX, i64::MIN] {
            h.check("top", &[Arg::Int(a)]);
        }
        for (x, k) in [(0, 0), (255, -32_768), (9, 32_767)] {
            h.check("r", &[Arg::Int(x), Arg::Int(k)]);
        }
        for (x, k) in [(256, 0), (-1, 0), (0, 32_768), (i64::MIN, -40_000)] {
            match h.run_compiled("r", &[Arg::Int(x), Arg::Int(k)]).0 {
                Outcome::Fault(o) => {
                    assert_eq!(
                        (o.code, o.function.as_str(), o.line),
                        (FAULT_CONVERT, "r", 1)
                    )
                }
                other => panic!("r({x}, {k}) ({way}): {other:?}"),
            }
        }
    }
}

// ---- a negation is a sign flip, NaNs included ----

const NEGS: &str = r#"
fn neg(x: float) -> float { return -x }
fn neg32(x: f32) -> f32 { return -x }
fn direct(a: float, b: float) -> float { return (-a) * (-b) }
fn via(a: float, b: float) -> float { return neg(a) * neg(b) }
fn direct32(a: float, b: float) -> float { return float((-f32(a)) * (-f32(b))) }
fn via32(a: float, b: float) -> float { return float(neg32(f32(a)) * neg32(f32(b))) }
fn lanes(out: SliceMut[float], a: Slice[float], b: Slice[float]) {
    for i in 0..out.len() { out[i] = (-a[i]) * (-b[i]) }
}
"#;

#[test]
fn the_product_of_two_negations_keeps_the_sign_of_a_nan() {
    // Cranelift's optimiser rewrites `fneg x * fneg y` to `x * y`: the same number, but the
    // product of a NaN has that NaN's sign, so `(-NaN) * (-2.0)` is `-NaN` (the interpreter, the
    // hardware) and `NaN * 2.0` is `+NaN`. Inlining `neg` makes the pattern out of `via`.
    use colibri_core::buf::ElemKind;
    use colibri_core::value::Value as CoValue;
    let roots = ["direct", "via", "direct32", "via32", "lanes"];
    let nans = [
        f64::NAN,
        -f64::NAN,
        f64::from_bits(0x7ff4_0000_0000_0007),
        f64::from_bits(0xfff8_0000_0000_0123),
    ];
    let others = [2.0, -0.0, f64::INFINITY, -3.5];
    for (way, inline) in WAYS {
        let mut h = build(inline, NEGS, &roots);
        if inline != 0 {
            assert!(
                h.compiled
                    .inlined
                    .contains(&(h.fn_id("via"), h.fn_id("neg")))
            );
            assert!(
                h.compiled
                    .inlined
                    .contains(&(h.fn_id("via32"), h.fn_id("neg32")))
            );
        }
        // One NaN operand (either side) and a number: bit for bit (the rule of the harness).
        for n in nans {
            for x in others {
                for (a, b) in [(n, x), (x, n)] {
                    for f in ["direct", "via", "direct32", "via32"] {
                        let out = h.check(f, &[Arg::Float(a), Arg::Float(b)]);
                        assert!(
                            matches!(out, Outcome::Float(r) if f64::from_bits(r).is_nan()),
                            "{f} ({way})"
                        );
                    }
                }
            }
        }
        // The vectorized loop: every lane of the same operands, against the interpreter.
        let lanes = h.fn_id("lanes").0;
        assert!(h.compiled.vectorized.iter().any(|(f, _)| *f == lanes));
        let pairs: Vec<(f64, f64)> = nans
            .iter()
            .flat_map(|n| others.iter().flat_map(move |x| [(*n, *x), (*x, *n)]))
            .collect();
        let make = |side: usize| {
            super::tests_buf::buffer(ElemKind::F64, pairs.len(), |i| {
                CoValue::Float(if side == 0 { pairs[i].0 } else { pairs[i].1 })
            })
        };
        let (want, got) = (make(0), make(0));
        h.interpret(
            "lanes",
            &[Arg::Buf(want.clone()), Arg::Buf(make(0)), Arg::Buf(make(1))],
        );
        let (out, _) = h.run_compiled(
            "lanes",
            &[Arg::Buf(got.clone()), Arg::Buf(make(0)), Arg::Buf(make(1))],
        );
        assert_eq!(out, Outcome::Unit);
        assert_eq!(want.to_bytes(), got.to_bytes(), "lanes ({way})");
    }
}

// ---- recursion is never inlined ----

#[test]
fn recursion_is_refused_in_every_way_and_so_never_inlined() {
    let direct =
        "fn fact(n: int) -> int {\n    if n <= 1 { return 1 }\n    return n * fact(n - 1)\n}\n";
    let mutual = "fn even(n: int) -> bool {\n    if n == 0 { return true }\n    return odd(n - 1)\n}\nfn odd(n: int) -> bool {\n    if n == 0 { return false }\n    return even(n - 1)\n}\n";
    for (way, inline) in WAYS {
        for (src, root) in [(direct, "fact"), (mutual, "even")] {
            let setup = Setup {
                options: opts(inline),
                ..Setup::default()
            };
            // The refusal of the recursion check itself, before anything is emitted (a cycle
            // that reached the inliner would be a backend error, and one that reached the stack
            // bound would not end: `callees_first` stops it).
            match Harness::build(&setup, src, &[root]) {
                Err(super::Error::Refused(r)) => {
                    assert!(r.reason.starts_with("recursion ("), "{way}: {r}");
                    assert!(
                        ["fact", "even", "odd"].contains(&r.function.as_str()),
                        "{way}: {r}"
                    );
                }
                Err(e) => panic!("{root} ({way}): not the recursion refusal: {e}"),
                Ok(_) => panic!("{root} compiled ({way})"),
            }
        }
    }
    // A recursive function nothing compiled calls is not in the graph, and its neighbour, which
    // is, is inlined as usual.
    let src = format!(
        "{direct}fn small(x: int) -> int {{ return x + 1 }}\nfn top(x: int) -> int {{ return small(x) * 2 }}\n"
    );
    let h = build(INLINE_MAX, &src, &["top"]);
    assert_eq!(h.compiled.inlined, [(h.fn_id("top"), h.fn_id("small"))]);
}

#[test]
fn the_order_of_compilation_puts_every_callee_before_its_callers() {
    use super::inline::callees_first;
    let g = |pairs: &[(u32, &[u32])]| -> BTreeMap<FnId, BTreeSet<FnId>> {
        pairs
            .iter()
            .map(|(f, cs)| (FnId(*f), cs.iter().map(|c| FnId(*c)).collect()))
            .collect()
    };
    // A diamond, a chain and a function nothing calls, in an order that is not the topological one.
    let calls = g(&[
        (0, &[3, 4]),
        (1, &[]),
        (2, &[0, 1]),
        (3, &[1]),
        (4, &[3]),
        (5, &[]),
    ]);
    let order = callees_first(&calls).expect("acyclic");
    assert_eq!(order.len(), calls.len());
    let at = |f: u32| order.iter().position(|x| *x == FnId(f)).unwrap();
    for (f, cs) in &calls {
        for c in cs {
            assert!(at(c.0) < at(f.0), "{c:?} before {f:?}: {order:?}");
        }
    }
    // A cycle (which the recursion check refuses before this runs) is an error naming the call
    // that closes it, not an order: a self call, a cycle of three under a root, and one that a
    // second root reaches after the first root's search finished part of the graph.
    assert_eq!(callees_first(&g(&[(0, &[0])])), Err((FnId(0), FnId(0))));
    assert_eq!(
        callees_first(&g(&[(0, &[1]), (1, &[2]), (2, &[3]), (3, &[1])])),
        Err((FnId(3), FnId(1)))
    );
    assert_eq!(
        callees_first(&g(&[(0, &[2]), (1, &[3]), (2, &[]), (3, &[4]), (4, &[3])])),
        Err((FnId(4), FnId(3)))
    );
}

// ---- the fault record ----

/// The fault record of the compiled run of `name` in each way, and the state of the log.
fn fault_of(
    inline: u16,
    src: &str,
    roots: &[&str],
    name: &str,
    args: impl Fn(&mut Harness) -> Vec<Arg>,
) -> (Fault, Vec<u64>, Vec<(String, String)>, String) {
    let mut h = build(inline, src, roots);
    let a = args(&mut h);
    let (out, io) = h.run_compiled(name, &a);
    assert!(matches!(out, Outcome::Fault(_)), "{name}: {out:?}");
    let log = match &a[0] {
        Arg::Ref(v) => contents(v),
        _ => vec![],
    };
    let name_of = |f: FnId| h.program.fns[f.0 as usize].name.clone();
    let inlined = h
        .compiled
        .inlined
        .iter()
        .map(|(a, b)| (name_of(*a), name_of(*b)))
        .collect();
    let fault_fn = h.program.fns[io.fault.fn_id as usize].name.clone();
    (io.fault, log, inlined, fault_fn)
}

fn line_in_src(src: &str, needle: &str) -> u32 {
    src.lines()
        .position(|l| l.contains(needle))
        .map(|i| i as u32 + 1)
        .unwrap_or_else(|| panic!("no line with {needle:?}"))
}

#[test]
fn a_fault_in_an_inlined_callee_records_the_callees_function_line_and_aux() {
    // (caller, callee, the line of the faulting statement in the callee, the arguments, the code)
    type Cases<'a> = Vec<(
        &'a str,
        &'a str,
        &'a str,
        Box<dyn Fn(&mut Harness) -> Vec<Arg>>,
        u32,
    )>;
    let cases: Cases = vec![
        (
            "c_div",
            "div_by",
            "return a / b",
            Box::new(|h| vec![Arg::Ref(h.make("make_log")), Arg::Int(7), Arg::Int(0)]),
            FAULT_DIV_ZERO,
        ),
        (
            "c_add",
            "add_ov",
            "return a + b",
            Box::new(|h| {
                vec![
                    Arg::Ref(h.make("make_log")),
                    Arg::Int(i64::MAX),
                    Arg::Int(1),
                ]
            }),
            FAULT_OVERFLOW,
        ),
        (
            "c_at",
            "at",
            "return b[i]",
            Box::new(|h| {
                let b = super::tests_buf::bf64_plain(5);
                vec![Arg::Ref(h.make("make_log")), Arg::Buf(b), Arg::Int(9)]
            }),
            FAULT_BOUNDS,
        ),
        (
            "c_must",
            "must",
            "assert(k > 0",
            Box::new(|h| vec![Arg::Ref(h.make("make_log")), Arg::Int(-4)]),
            FAULT_ASSERT,
        ),
        (
            "c_three",
            "three",
            "panic(\"P: three\")",
            Box::new(|h| vec![Arg::Ref(h.make("make_log")), Arg::Int(3)]),
            FAULT_PANIC,
        ),
    ];
    for (caller, callee, needle, args, code) in cases {
        let want_line = line_in_src(FAULTS, needle);
        let mut seen = Vec::new();
        for (way, inline) in WAYS {
            let (fault, log, inlined, fault_fn) =
                fault_of(inline, FAULTS, &FAULT_ROOTS, caller, &args);
            assert_eq!(fault.code, code, "{caller} ({way})");
            // The callee's function and line, in every way: the record of a call that was not
            // inlined is the record of one that was.
            assert_eq!(fault_fn, callee, "{caller} ({way})");
            assert_eq!(fault.line, want_line, "{caller} ({way})");
            // The caller stopped: `l.a = 1` ran before the call, `l.b = ...` after it did not.
            assert_eq!(&log[..2], [1, 0], "{caller} ({way}): the log {log:?}");
            if inline != 0 {
                assert!(
                    inlined.iter().any(|(a, b)| a == caller && b == callee),
                    "{caller} did not inline {callee} ({way}): {inlined:?}"
                );
            }
            seen.push((fault.code, fault.fn_id, fault.line, fault.aux));
        }
        // The record is the same in every way, `aux` included (a bounds fault's index and
        // length, the index of a literal).
        assert!(seen.iter().all(|s| *s == seen[0]), "{caller}: {seen:?}");
        if code == FAULT_BOUNDS {
            assert_eq!(seen[0].3, (5 << 32) | 9, "the aux of a bounds fault");
        }
    }
}

#[test]
fn the_caller_does_no_work_after_an_inlined_callee_faults() {
    // `deep` calls `mid` calls `leaf`, each a few statements around its call, all inlined into
    // `deep`. The statements after the faulting one, at every level, must not run; the ones before
    // must have.
    let src = r#"
class Log { a: int, b: int, c: int, d: int, e: int, f: int }
fn make_log() -> Log { return Log { a: 0, b: 0, c: 0, d: 0, e: 0, f: 0 } }
fn leaf(l: Log, k: int) -> int {
    l.c = 1
    let r = 10 / k
    l.d = 1
    return r
}
fn mid(l: Log, k: int) -> int {
    l.b = 1
    let r = leaf(l, k)
    l.e = 1
    return r + 1
}
fn deep(l: Log, k: int) -> int {
    l.a = 1
    let r = mid(l, k)
    l.f = 1
    return r
}
"#;
    for (way, inline) in WAYS {
        let mut h = build(inline, src, &["deep"]);
        let l = h.make("make_log");
        let (out, io) = h.run_compiled("deep", &[Arg::Ref(l.clone()), Arg::Int(0)]);
        let Outcome::Fault(f) = out else {
            panic!("{way}: no fault")
        };
        assert_eq!(
            (f.code, f.function.as_str()),
            (FAULT_DIV_ZERO, "leaf"),
            "{way}"
        );
        assert_eq!(f.line, line_in_src(src, "let r = 10 / k"), "{way}");
        assert_eq!(io.fault.aux, 0);
        // a, b, c ran; d, e, f did not.
        assert_eq!(contents(&l), [1, 1, 1, 0, 0, 0], "{way}");
        // And with no fault, all of them ran.
        let l = h.make("make_log");
        let (out, io) = h.run_compiled("deep", &[Arg::Ref(l.clone()), Arg::Int(5)]);
        assert_eq!(out, Outcome::Int(3), "{way}");
        assert_eq!(io.fault.code, FAULT_NONE);
        assert_eq!(contents(&l), [1; 6], "{way}");
        if inline != 0 {
            let (deep, mid, leaf) = (h.fn_id("deep"), h.fn_id("mid"), h.fn_id("leaf"));
            assert!(h.compiled.inlined.contains(&(deep, mid)));
            assert!(h.compiled.inlined.contains(&(mid, leaf)));
        }
    }
}

// ---- the budget ----

const BUDGET: &str = r#"
fn spin_to(n: int) -> int {
    let mut i = 0
    while i < n { i += 1 }
    return i
}
fn sum_to(n: int) -> int {
    let mut s = 0
    for i in 0..n { s += i }
    return s
}
fn two(n: int) -> int { return spin_to(n) + spin_to(n) }
fn mixed(n: int) -> int { return sum_to(n) + two(n) }
fn leaf(x: int) -> int { return x + 1 }
fn chain(x: int) -> int { return leaf(leaf(leaf(x))) }
"#;

#[test]
fn what_a_program_is_charged_does_not_depend_on_inlining() {
    let names = ["mixed", "chain", "two"];
    // The hints the build records are the same: they come from the bytecode.
    let hints: Vec<_> = WAYS
        .iter()
        .map(|(_, i)| {
            let h = build(*i, BUDGET, &names);
            names
                .iter()
                .map(|n| format!("{:?}", h.compiled.budget[&h.fn_id(n)]))
                .collect::<Vec<_>>()
        })
        .collect();
    assert!(hints.iter().all(|h| *h == hints[0]), "{hints:?}");
    // The charge at run time: a call is free, a loop pays as it did.
    for n in [0i64, 1, 5, 40] {
        let mut seen: Vec<(Outcome, i64)> = Vec::new();
        for (_, inline) in WAYS {
            let h = build(inline, BUDGET, &names);
            let call = h.prepare("mixed", &[Arg::Int(n)]);
            let mut io = h.new_io();
            io.budget = 3 * n;
            let out = h.run_prepared(&call, &mut io);
            assert_eq!(io.fault.code, FAULT_NONE, "n = {n}");
            seen.push((out, io.budget));
        }
        assert!(seen.iter().all(|s| *s == seen[0]), "{seen:?}");
        // `sum_to` pays `n` once, each `spin_to` pays `n`: 3n in all, all spent.
        assert_eq!(seen[0].1, 0, "n = {n}");
    }
    // One step short: the second `spin_to`'s last back edge cannot be paid, in the callee, in
    // every way, and what was left is the same.
    let mut seen = Vec::new();
    for (way, inline) in WAYS {
        let h = build(inline, BUDGET, &names);
        let call = h.prepare("mixed", &[Arg::Int(9)]);
        let mut io = h.new_io();
        io.budget = 26;
        h.run_prepared(&call, &mut io);
        assert_eq!(io.fault.code, FAULT_BUDGET, "{way}");
        assert_eq!(
            h.program.fns[io.fault.fn_id as usize].name, "spin_to",
            "{way}"
        );
        assert_eq!(io.fault.line, line_in_src(BUDGET, "while i < n"), "{way}");
        seen.push((io.fault.code, io.fault.fn_id, io.fault.line, io.budget));
    }
    assert!(seen.iter().all(|s| *s == seen[0]), "{seen:?}");
    // A call charges nothing: a chain of calls runs on a budget of zero.
    for (way, inline) in WAYS {
        let h = build(inline, BUDGET, &names);
        let call = h.prepare("chain", &[Arg::Int(4)]);
        let mut io = h.new_io();
        io.budget = 0;
        let out = h.run_prepared(&call, &mut io);
        assert_eq!(
            (out, io.budget, io.fault.code),
            (Outcome::Int(7), 0, FAULT_NONE),
            "{way}"
        );
    }
}

// ---- the stack bound ----

#[test]
fn the_bound_of_inlined_code_is_of_the_code_that_is_left() {
    // `top` calls `small` (inlined) and `big` (a frame of several KiB, kept out of line by its
    // size); `small` calls the table (`sin`; `floor` is in line, row 20).
    let src = format!(
        "{}{}",
        super::tests::wide_function("big", 600),
        r#"
fn small(x: float) -> float {
    return x.sin() + 1.0
}
fn top(x: float) -> float {
    return small(x) + big(x)
}
fn only_small(x: float) -> float {
    return small(x) * 2.0
}
"#
    );
    let on = build(INLINE_MAX, &src, &["top", "only_small"]);
    let off = build(0, &src, &["top", "only_small"]);
    let frame = |h: &Harness, n: &str| {
        let id = h.fn_id(n);
        h.compiled
            .stack
            .frames
            .iter()
            .find(|(f, _)| *f == id)
            .unwrap()
            .1
    };
    let bound = |h: &Harness, n: &str| {
        let id = h.fn_id(n);
        h.compiled
            .stack
            .roots
            .iter()
            .find(|(f, _)| *f == id)
            .unwrap()
            .1
    };
    let (top, small, big) = (on.fn_id("top"), on.fn_id("small"), on.fn_id("big"));
    assert!(on.compiled.inlined.contains(&(top, small)));
    assert!(
        !on.compiled.inlined.contains(&(top, big)),
        "big is too large"
    );
    // `top` still calls `big`, and the code it inlined calls the table: its bound is its frame
    // and the deeper of `big` and the run-time functions.
    let below = (frame(&on, "big") + frame(&on, "big_one")).max(super::RUNTIME_STACK);
    assert_eq!(bound(&on, "top"), frame(&on, "top") + below);
    // The same program without inlining counts `small`'s frame on the path to the table.
    let below_off = (frame(&off, "big") + frame(&off, "big_one"))
        .max(frame(&off, "small") + super::RUNTIME_STACK);
    assert_eq!(bound(&off, "top"), frame(&off, "top") + below_off);
    // The bound did not get larger.
    assert!(bound(&on, "top") <= bound(&off, "top"));
    // A function whose only callee was inlined has the table's allowance of the callee, with
    // nothing below it but that.
    assert_eq!(
        bound(&on, "only_small"),
        frame(&on, "only_small") + super::RUNTIME_STACK
    );
    assert!(bound(&on, "only_small") < bound(&off, "only_small"));
}

// ---- hook mode ----

const HOOKED: &str = r#"
class Cell { v: float, n: int }
fn make_cell() -> Cell { return Cell { v: 1.5, n: 3 } }
fn bump(c: Cell, k: int) {
    c.n = c.n + k
}
fn div(a: int, b: int) -> int {
    return a / b
}
fn top(c: Cell, k: int) -> int {
    bump(c, k)
    bump(c, k)
    return c.n
}
fn fails(c: Cell, k: int) -> int {
    bump(c, k)
    return div(c.n, 0)
}
"#;

#[test]
fn an_inlined_body_keeps_its_entry_and_exit_hooks() {
    use super::tests_tsan::{Ev, RECORDER, record, shape};
    let build_hooked = |inline: u16| {
        let setup = Setup {
            options: Options {
                tsan: true,
                inline,
                ..Options::default()
            },
            tsan_hooks: Some(RECORDER),
            ..Setup::default()
        };
        Harness::build(&setup, HOOKED, &["top", "fails"]).expect("the hook-mode build")
    };
    for name in ["top", "fails"] {
        let mut logs = Vec::new();
        for inline in [0, INLINE_MAX] {
            let mut h = build_hooked(inline);
            let c = h.make("make_cell");
            let base = super::tests_tsan::addr_of(&c);
            let (out, log, _) = record(&h, name, &[Arg::Ref(c), Arg::Int(2)]);
            assert_eq!(matches!(out, Outcome::Fault(_)), name == "fails");
            let entries = log.iter().filter(|e| matches!(e, Ev::Entry(_))).count();
            let exits = log.iter().filter(|e| matches!(e, Ev::Exit)).count();
            assert_eq!(entries, exits, "{name} inline {inline}: balanced, {log:?}");
            assert!(entries >= 3, "{name}: {entries}");
            if inline == 0 {
                assert!(h.compiled.inlined.is_empty());
            } else {
                assert!(!h.compiled.inlined.is_empty());
            }
            // The entry hook of an inlined body is given the return address of the function it
            // was inlined into (an inlined body has no return address of its own): every entry
            // of the run has the root's. Called, each callee has its own.
            let ras: BTreeSet<usize> = log
                .iter()
                .filter_map(|e| {
                    if let Ev::Entry(ra) = e {
                        Some(*ra)
                    } else {
                        None
                    }
                })
                .collect();
            if inline == 0 {
                assert!(ras.len() > 1, "{name}: {ras:?}");
            } else {
                assert_eq!(ras.len(), 1, "{name}: {ras:?}");
            }
            // The addresses relative to the object the call was given (each run has its own).
            let rel = |e: &Ev| match *e {
                Ev::Read(n, a) => Ev::Read(n, a.wrapping_sub(base)),
                Ev::Write(n, a) => Ev::Write(n, a.wrapping_sub(base)),
                other => other,
            };
            logs.push(shape(&log).iter().map(rel).collect::<Vec<_>>());
        }
        // The sequence of hooks is the same: an inlined body enters and exits in its place, and
        // touches the same memory in the same order.
        assert_eq!(logs[0], logs[1], "{name}");
    }
}

// ---- the options and the hash ----

#[test]
fn the_inline_size_is_in_the_program_hash_and_the_record_of_the_options() {
    let pack = b"a pack";
    let shims = [0u8, 0, 0, 0];
    let hash = |o: &Options| o.program_hash(pack, "0.0.0", &shims).expect("a hash");
    let base = hash(&Options::default());
    assert_ne!(base, hash(&opts(0)));
    assert_ne!(base, hash(&opts(INLINE_MAX + 1)));
    assert_eq!(base, hash(&opts(INLINE_MAX)));
    // The record of the options holds it, and reads back.
    let b = opts(INLINE_MAX).build_options();
    assert_eq!(b.inline, INLINE_MAX);
    assert_eq!(
        colibri_rt_abi::hash::BuildOptions::decode(&b.encode()),
        Some(b)
    );
    assert_eq!(opts(0).build_options().inline, 0);
}

#[test]
fn objects_made_with_different_sizes_differ_and_both_pass_the_gate() {
    use super::{EntrySpec, ObjectSpec, Target, emit_object};
    let (program, sources) = crate::source::check_source(NESTED).expect("checks");
    let root = program.fn_by_name("l0").expect("l0");
    let entries = [EntrySpec {
        key: 0,
        role: 1,
        root,
    }];
    let line_of = |s| super::harness::line_in(&sources, s);
    for target in Target::ALL {
        let mut made = Vec::new();
        for inline in [0, INLINE_MAX] {
            let mut spec = ObjectSpec::new(target, b"pack", &entries);
            spec.options = opts(inline);
            let e = emit_object(&program, &spec, &line_of).expect("an object that passes the gate");
            // `emit_object` ran the gate: no undefined symbol, one function per source function.
            assert_eq!(
                e.report.functions.len(),
                e.compiled.functions.len(),
                "{target:?}"
            );
            made.push(e);
        }
        assert_ne!(made[0].program_hash, made[1].program_hash, "{target:?}");
        assert_ne!(made[0].bytes, made[1].bytes, "{target:?}");
        assert!(made[0].compiled.inlined.is_empty());
        assert!(!made[1].compiled.inlined.is_empty());
        // The record's frame of each function is the compiled one, the root's smaller bound
        // is what it says.
        assert!(made[1].compiled.stack.bound < made[0].compiled.stack.bound);
    }
}

// ---- the heuristic ----

#[test]
fn only_a_callee_within_the_size_is_inlined_and_the_growth_is_bounded() {
    // `top` calls `l0` thirty times, as ten sums of three (a long expression is one statement).
    let mut top = String::from("fn top(x: int, d: int) -> int {\n    let mut s = 0\n");
    for i in 0..10 {
        top.push_str(&format!(
            "    s += l0(x + {i}, d) + l0(x + {}, d) + l0(x + {}, d)\n",
            i + 10,
            i + 20
        ));
    }
    top.push_str("    return s\n}\n");
    let src = format!("{NESTED}{top}");
    // The sizes with everything inlined: the smallest function and the biggest callee.
    let probe = build(u16::MAX, &src, &["top"]);
    let size = |h: &Harness, n: &str| h.compiled.body_sizes[&h.fn_id(n)];
    let (s3, s0) = (size(&probe, "l3"), size(&probe, "l0"));
    assert!(s3 < s0, "{s3} {s0}");
    let into = |h: &Harness, callee: &str| -> Vec<FnId> {
        let c = h.fn_id(callee);
        h.compiled
            .inlined
            .iter()
            .filter(|(_, b)| *b == c)
            .map(|(a, _)| *a)
            .collect()
    };
    // A limit under `l3` does not inline it; `l3`'s size does, where it is called.
    let h = build((s3 - 1) as u16, &src, &["top"]);
    assert!(into(&h, "l3").is_empty(), "{:?}", h.compiled.inlined);
    let h = build(s3 as u16, &src, &["top"]);
    assert_eq!(into(&h, "l3"), [h.fn_id("l2")]);
    // A limit that admits all of `l0` inlines it into `top` as far as the growth limit goes: no
    // further, and not a site fewer.
    let max = s0 as u16;
    let mut h = build(max, &src, &["top"]);
    let sites = into(&h, "l0").len();
    let l0_size = size(&h, "l0");
    assert!(l0_size <= usize::from(max));
    assert!((INLINE_GROWTH..30).contains(&sites), "{sites}");
    assert!(
        sites * l0_size <= usize::from(max) * INLINE_GROWTH,
        "{sites} sites of {l0_size}"
    );
    assert!((sites + 1) * l0_size > usize::from(max) * INLINE_GROWTH);
    // The calls that were not inlined are calls: the program is the same.
    for (x, d) in [(1, 1), (5, 0), (i64::MAX - 3, 2), (-9, 7)] {
        h.check("top", &[Arg::Int(x), Arg::Int(d)]);
    }
}
