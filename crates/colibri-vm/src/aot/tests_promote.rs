//! Row 17, promotion of loop-carried class fields to registers (`promote.rs`). Each program here
//! runs through the differential runner in four ways, with the pass on (the default), off, on with
//! no call inlined and on with every call inlined that the growth limit allows, and each way must
//! be the interpreter's, bit for bit (results, faults with their function, line and `aux`, and the
//! state of every object, after the calls that did not fault; the runner also runs every function
//! on one object given twice and on frozen objects). What the runner cannot see is pinned
//! directly: that the pass did, or did not, promote (the report says in which functions and how
//! many fields), the state after a fault (the interpreter's, because the stores stay), the fault
//! record, the budget, the options, and the pass itself on hand-built Cranelift functions.

use colibri_core::value::Value as CoValue;
use colibri_rt_abi::{FAULT_BOUNDS, FAULT_FROZEN_WRITE, FAULT_NONE, FAULT_OVERFLOW};

use super::diff::{Report, Spec, run_program};
use super::harness::Setup;
use super::lower::RoundMode;
use super::tests::{Arg, Harness, Outcome, contents};
use super::{INLINE_MAX, Options};

/// Whether the fields of type float are promoted across a pure math call on the host's target
/// (`promote`, "Pure calls and the target"). The programs are compiled for the host to be run.
fn floats_across_calls() -> bool {
    use cranelift_module::Module;
    super::promote::floats_cross_pure_calls(super::harness::jit_module().isa())
}

fn opts(promote: bool, inline: u16) -> Options {
    opts_round(promote, inline, RoundMode::Auto)
}

/// [`opts`] with a lowering of the rounding functions and `min`/`max` (row 20): `Table` is the
/// calls of rows 19 and before, which is what the tests of the pure-call exemption of those slots
/// need, as the default has none.
fn opts_round(promote: bool, inline: u16, round: RoundMode) -> Options {
    Options {
        promote,
        inline,
        round,
        ..Options::default()
    }
}

/// The four ways, and what each is for.
const WAYS: [(&str, bool, u16); 4] = [
    ("the default", true, INLINE_MAX),
    ("no promotion", false, INLINE_MAX),
    ("no inlining", true, 0),
    ("everything inlined", true, u16::MAX),
];

/// The reports of the four ways (in the order of [`WAYS`]), each already checked to be the
/// interpreter's.
struct Ways {
    reports: Vec<Report>,
}

impl Ways {
    /// The default way.
    fn on(&self) -> &Report {
        &self.reports[0]
    }
    fn no_inlining(&self) -> &Report {
        &self.reports[2]
    }
    fn all_inlined(&self) -> &Report {
        &self.reports[3]
    }
}

/// The fields the pass promoted in the function `f` (as it was compiled: a callee that was
/// inlined is part of its caller), 0 if none.
fn fields_in(r: &Report, f: &str) -> u32 {
    r.promoted
        .iter()
        .filter(|(n, _)| n == f)
        .map(|(_, s)| s.fields)
        .sum()
}

fn run_ways(what: &str, src: &str, roots: &[&str], makers: &[&str], setup: fn() -> Setup) -> Ways {
    run_ways_round(what, src, roots, makers, setup, RoundMode::Auto)
}

fn run_ways_round(
    what: &str,
    src: &str,
    roots: &[&str],
    makers: &[&str],
    setup: fn() -> Setup,
    round: RoundMode,
) -> Ways {
    let mut reports = Vec::new();
    for (way, promote, inline) in WAYS {
        let mut spec = Spec::new(roots, makers);
        spec.cap = 300;
        spec.options = opts_round(promote, inline, round);
        let r = run_program(src, &spec, setup());
        r.assert_clean(&format!("{what} ({way})"));
        assert!(r.calls > 0, "{what} ({way}): nothing was called");
        if !promote {
            assert!(r.promoted.is_empty(), "{what} ({way}): {:?}", r.promoted);
        }
        reports.push(r);
    }
    Ways { reports }
}

fn ways(what: &str, src: &str, roots: &[&str], makers: &[&str]) -> Ways {
    run_ways(what, src, roots, makers, Setup::default)
}

fn build(promote: bool, inline: u16, src: &str, roots: &[&str]) -> Harness {
    let setup = Setup {
        options: opts(promote, inline),
        ..Setup::default()
    };
    Harness::build(&setup, src, roots).unwrap_or_else(|e| panic!("{e}"))
}

// ---- fields of every kind, in every kind of loop ----

const KINDS: &str = r#"
class Acc { a: float, b: float, n: int, on: bool, h: f32, k: i32, u: u8 }
fn mk_acc() -> Acc {
    return Acc { a: 1.5, b: -0.25, n: 3, on: true, h: f32(0.5), k: i32(7), u: u8(250) }
}
fn float_loop(o: Acc, trips: int, x: float) -> float {
    for i in 0..trips {
        o.a = o.a * 0.5 + x
        o.b = o.b + o.a
    }
    return o.b
}
fn int_loop(o: Acc, trips: int, d: int) -> int {
    for i in 0..trips {
        o.n = o.n + d
        if o.n > 1000 { o.n = o.n - 999 }
    }
    return o.n
}
fn bool_loop(o: Acc, trips: int) -> bool {
    for i in 0..trips { o.on = !o.on }
    return o.on
}
fn f32_loop(o: Acc, trips: int, x: f32) -> f32 {
    for i in 0..trips { o.h = o.h * x + o.h }
    return o.h
}
fn narrow_loop(o: Acc, trips: int, d: i32) -> i32 {
    for i in 0..trips {
        o.k = o.k.wrapping_add(d)
        o.u = o.u.wrapping_add(u8(1))
    }
    return o.k
}
fn all_kinds(o: Acc, trips: int, x: float) -> float {
    for i in 0..trips {
        o.a = o.a + x
        o.n = o.n + 1
        o.on = o.n % 2 == 0
        o.h = o.h + f32(1.0)
        o.k = o.k.wrapping_add(i32(3))
        if o.on { o.b = o.b + o.a } else { o.b = o.b - 1.0 }
    }
    return o.b + float(o.n) + float(o.h) + float(o.k)
}
fn read_only(o: Acc, trips: int) -> float {
    let mut s = 0.0
    for i in 0..trips { s += o.a * o.b }
    return s
}
fn write_only(o: Acc, trips: int) {
    for i in 0..trips { o.n = i }
}
fn two_loops(o: Acc, trips: int) -> float {
    for i in 0..trips { o.a = o.a + 1.0 }
    for i in 0..trips { o.a = o.a * 1.5 }
    return o.a
}
"#;

const KIND_ROOTS: [&str; 9] = [
    "float_loop",
    "int_loop",
    "bool_loop",
    "f32_loop",
    "narrow_loop",
    "all_kinds",
    "read_only",
    "write_only",
    "two_loops",
];

#[test]
fn fields_of_every_kind_in_a_loop_are_promoted_and_agree_with_the_interpreter() {
    let w = ways("kinds", KINDS, &KIND_ROOTS, &["mk_acc"]);
    let r = w.on();
    for (f, fields) in [
        ("float_loop", 2),
        ("int_loop", 1),
        ("bool_loop", 1),
        ("f32_loop", 1),
        ("narrow_loop", 2),
        // a, n, on (written, then read by `if o.on`), h, k, b
        ("all_kinds", 6),
        ("read_only", 2),
        // two loops, `a` in each
        ("two_loops", 2),
    ] {
        assert_eq!(fields_in(r, f), fields, "{f}: {:?}", r.promoted);
    }
    // A loop that only writes has nothing to load, so nothing to promote.
    assert_eq!(fields_in(r, "write_only"), 0, "{:?}", r.promoted);
    assert!(r.faults > 0, "some of the calls fault: {r:?}");
}

// ---- break, continue, return, nesting ----

const CONTROL: &str = r#"
class Acc { a: float, b: float, n: int }
fn mk_acc() -> Acc { return Acc { a: 1.5, b: -0.25, n: 3 } }
fn brk(o: Acc, trips: int) -> int {
    for i in 0..trips {
        o.n = o.n + 1
        if o.n > 5 { break }
        o.a = o.a + 1.0
    }
    return o.n
}
fn cont(o: Acc, trips: int) -> float {
    for i in 0..trips {
        if i % 2 == 0 { continue }
        o.n = o.n + i
        o.a = o.a + float(o.n)
    }
    return o.a
}
fn ret_in(o: Acc, trips: int) -> float {
    for i in 0..trips {
        o.a = o.a + 1.0
        if o.a > 4.0 { return o.a * 2.0 }
        o.b = o.b * 2.0
    }
    return o.b
}
fn while_loop(o: Acc, trips: int) -> int {
    let mut i = 0
    while i < trips {
        i += 1
        if i % 3 == 0 { continue }
        o.n = o.n + 2
        if o.n > 50 { break }
        o.a = o.a * 1.25 + float(o.n)
    }
    return o.n
}
fn nested(o: Acc, trips: int) -> float {
    for i in 0..trips {
        for j in 0..3 {
            o.a = o.a + float(j)
            if o.a > 1000.0 { break }
        }
        o.n = o.n + 1
        o.b = o.b + o.a
    }
    return o.b
}
fn nested_early(o: Acc, trips: int) -> float {
    for i in 0..trips {
        for j in 0..trips {
            o.n = o.n + 1
            if o.n % 7 == 0 { return float(o.n) + o.a }
            o.a = o.a + 0.5
        }
    }
    return o.a
}
fn diamond(o: Acc, trips: int, c: bool) -> float {
    for i in 0..trips {
        if c { o.a = o.a + 1.0 } else { o.b = o.b + 2.0 }
        o.n = o.n + 1
        o.a = o.a + o.b
    }
    return o.a
}
fn dead_after(o: Acc, trips: int) -> int {
    let mut i = 0
    while true {
        i += 1
        o.n = o.n + i
        if i >= trips { break }
    }
    return o.n
}
"#;

#[test]
fn break_continue_return_and_nesting_leave_the_fields_as_the_interpreter_does() {
    let roots = [
        "brk",
        "cont",
        "ret_in",
        "while_loop",
        "nested",
        "nested_early",
        "diamond",
        "dead_after",
    ];
    let w = ways("control", CONTROL, &roots, &["mk_acc"]);
    let r = w.on();
    for (f, fields) in [
        ("brk", 2),
        ("cont", 2),
        ("ret_in", 2),
        ("while_loop", 2),
        ("nested", 3),
        ("nested_early", 2),
        ("diamond", 3),
        ("dead_after", 1),
    ] {
        assert_eq!(fields_in(r, f), fields, "{f}: {:?}", r.promoted);
    }
    // A nest is promoted once, at the outer loop (the inner loop's accesses are gone by then).
    for f in ["nested", "nested_early"] {
        let loops: u32 = r
            .promoted
            .iter()
            .filter(|(n, _)| n == f)
            .map(|(_, s)| s.loops)
            .sum();
        assert_eq!(loops, 1, "{f}: {:?}", r.promoted);
    }
}

// ---- aliasing ----

const ALIAS: &str = r#"
class Acc { a: float, b: float, n: int }
class Pair { l: Acc, r: Acc, t: int }
class Holder { o: Acc, xs: List[Acc] }
fn mk_acc() -> Acc { return Acc { a: 1.5, b: -0.25, n: 3 } }
fn mk_apart() -> Pair { return Pair { l: mk_acc(), r: Acc { a: 2.0, b: 1.0, n: 1 }, t: 0 } }
fn mk_shared() -> Pair {
    let c = mk_acc()
    return Pair { l: c, r: c, t: 0 }
}
fn mk_holder_apart() -> Holder {
    return Holder { o: mk_acc(), xs: [Acc { a: 1.0, b: 2.0, n: 3 }, Acc { a: 4.0, b: 5.0, n: 6 }] }
}
fn mk_holder_alias() -> Holder {
    let c = mk_acc()
    return Holder { o: c, xs: [c, Acc { a: 4.0, b: 5.0, n: 6 }] }
}
fn two(a: Acc, b: Acc, trips: int) -> float {
    for i in 0..trips {
        a.a = a.a + 1.0
        b.a = b.a * 2.0
        a.b = a.b + b.a
    }
    return a.a + b.a + a.b
}
fn through_pair(p: Pair, trips: int) -> float {
    for i in 0..trips {
        p.l.a = p.l.a + 1.0
        p.r.a = p.r.a * 2.0
        p.l.n = p.l.n + 1
    }
    return p.l.a + float(p.l.n)
}
fn read_through_pair(p: Pair, trips: int) -> float {
    let mut s = 0.0
    for i in 0..trips {
        p.l.a = p.l.a + 1.0
        s += p.r.a
    }
    return s
}
fn list_elements(h: Holder, trips: int) -> float {
    for i in 0..trips {
        h.xs[0].a = h.xs[0].a + 1.0
        h.xs[1].a = h.xs[1].a * 2.0
        h.o.n = h.o.n + 1
    }
    return h.xs[0].a + h.xs[1].a + float(h.o.n)
}
fn param_and_list(h: Holder, trips: int) -> float {
    let mut s = 0.0
    for i in 0..trips {
        s += h.o.a
        for x in h.xs { x.a = x.a + 0.5 }
    }
    return s
}
fn element_each_time(h: Holder, trips: int) -> float {
    for i in 0..trips {
        let x = h.xs[i % 2]
        x.a = x.a + 1.0
        h.o.a = h.o.a + x.a
    }
    return h.o.a
}
"#;

#[test]
fn two_references_to_one_class_are_promoted_only_when_they_cannot_be_one_object() {
    // Two parameters: the runner calls with one object given twice. Both touch `Acc.a`, so it is
    // not promoted; `Acc.b` only goes through `a`, which is.
    let w = ways("alias", ALIAS, &["two"], &["mk_acc"]);
    assert_eq!(fields_in(w.on(), "two"), 1, "{:?}", w.on().promoted);
    // Two fields of one object that hold one `Acc`, and two that hold two.
    for maker in ["mk_apart", "mk_shared"] {
        let w = ways(
            "pair",
            ALIAS,
            &["through_pair", "read_through_pair"],
            &[maker],
        );
        let r = w.on();
        // `Acc.a` is reached through `p.l` and `p.r`: no. `Acc.n` only through `p.l`: yes. The
        // two reference fields `Pair.l` and `Pair.r` are loaded in the loop, and are the same
        // object on every iteration: yes (`through_pair`: `n`, `l`, `r` is 3; the other: 2).
        assert_eq!(fields_in(r, "through_pair"), 3, "{:?}", r.promoted);
        assert_eq!(fields_in(r, "read_through_pair"), 2, "{:?}", r.promoted);
    }
    // Elements of a list, and a parameter that is also an element.
    for maker in ["mk_holder_apart", "mk_holder_alias"] {
        let w = ways(
            "holder",
            ALIAS,
            &["list_elements", "param_and_list", "element_each_time"],
            &[maker],
        );
        let r = w.on();
        // `list_elements`: `h.o.n` is the only access to `Acc.n` (promoted), `Acc.a` goes
        // through list elements (the base is computed in the loop: no), and the fields `h.o`
        // and `h.xs` are loaded in the loop (yes): 3. `param_and_list`: `Acc.a` through `h.o`
        // and through every element of the list: no; `h.o` and `h.xs`: 2. `element_each_time`:
        // `Acc.a` through an element and through `h.o`: no; `h.o`, `h.xs`: 2.
        assert_eq!(fields_in(r, "list_elements"), 3, "{:?}", r.promoted);
        assert_eq!(fields_in(r, "param_and_list"), 2, "{:?}", r.promoted);
        assert_eq!(fields_in(r, "element_each_time"), 2, "{:?}", r.promoted);
    }
}

// ---- frozen objects ----

const FROZEN: &str = r#"
class Acc { a: float, b: float, n: int }
fn mk_acc() -> Acc { return Acc { a: 1.5, b: -0.25, n: 3 } }
fn late_write(o: Acc, trips: int) -> float {
    for i in 0..trips {
        o.a = o.a + 1.0
        if i == 5 { o.n = o.n + 1 }
    }
    return o.a
}
fn first_write(o: Acc, trips: int) -> float {
    for i in 0..trips {
        let x = o.b * 2.0
        o.a = x + o.a
    }
    return o.a
}
fn read_loop(o: Acc, trips: int) -> float {
    let mut s = 0.0
    for i in 0..trips { s += o.a + o.b + float(o.n) }
    return s
}
"#;

/// The runner calls every function on frozen objects too: a write faults `FROZEN_WRITE` at its own
/// line (the first write of the loop, or the one on iteration 5, as in the interpreter), and a loop
/// that only reads a frozen object runs.
#[test]
fn a_frozen_object_faults_at_the_write_that_the_interpreter_faults_at() {
    let roots = ["late_write", "first_write", "read_loop"];
    let w = ways("frozen", FROZEN, &roots, &["mk_acc"]);
    let r = w.on();
    for f in roots {
        assert!(fields_in(r, f) > 0, "{f}: {:?}", r.promoted);
    }
    assert!(
        r.fault_codes[FAULT_FROZEN_WRITE as usize] > 0,
        "{:?}",
        r.fault_codes
    );
}

/// What a frozen object holds is what it held, and a fault in the middle of a loop leaves the
/// object as the interpreter leaves it (the stores stay where the source has them).
#[test]
fn a_frozen_object_is_not_written_and_a_fault_leaves_the_state_of_the_interpreter() {
    let mut h = build(
        true,
        INLINE_MAX,
        FROZEN,
        &["late_write", "first_write", "read_loop"],
    );
    for f in ["late_write", "first_write"] {
        let (a, b) = (h.make("mk_acc"), h.make("mk_acc"));
        for v in [&a, &b] {
            let CoValue::Obj(o) = v else { panic!() };
            o.freeze();
        }
        let before = contents(&b);
        let got = h.check_state(f, &Arg::Ref(a), &Arg::Ref(b.clone()), &[Arg::Int(9)]);
        let Outcome::Fault(o) = got else {
            panic!("{f}: a write to a frozen object ran")
        };
        assert_eq!(o.code, FAULT_FROZEN_WRITE, "{f}");
        assert_eq!(contents(&b), before, "{f}: the object is untouched");
    }
    // Not frozen, a fault later in the loop: the writes before it were made.
    let (a, b) = (h.make("mk_acc"), h.make("mk_acc"));
    h.check_state("late_write", &Arg::Ref(a), &Arg::Ref(b), &[Arg::Int(9)]);
}

// ---- calls ----

const CALLS: &str = r#"
class Acc { a: float, b: float, n: int }
fn mk_acc() -> Acc { return Acc { a: 1.5, b: -0.25, n: 3 } }
fn bump(o: Acc) {
    o.a = o.a + 1.0
    o.n = o.n + 1
}
fn with_call(o: Acc, trips: int) -> float {
    for i in 0..trips {
        o.a = o.a * 2.0
        bump(o)
        o.b = o.b + o.a
    }
    return o.b
}
fn call_on_other(o: Acc, p: Acc, trips: int) -> float {
    for i in 0..trips {
        o.a = o.a * 2.0
        bump(p)
        o.b = o.b + o.a
    }
    return o.b + o.a
}
fn untouched_by_call(o: Acc, p: Acc, trips: int) -> int {
    for i in 0..trips {
        o.n = o.n + 1
        bump(p)
    }
    return o.n
}
"#;

#[test]
fn a_call_that_remains_in_the_loop_stops_the_promotion() {
    let roots = ["with_call", "call_on_other", "untouched_by_call"];
    let w = ways("calls", CALLS, &roots, &["mk_acc"]);
    // With the calls left (inlining off) nothing is promoted: a callee may write any field.
    let r = w.no_inlining();
    for f in roots {
        assert_eq!(fields_in(r, f), 0, "{f}: {:?}", r.promoted);
    }
    // `bump` is small and is inlined by default; its body is then part of the loop, its fields
    // are the same tags as the caller's, and a field is promoted where the accesses agree on one
    // object. `with_call`: the callee's `o` is the caller's, so `a`, `b` and `n` (3).
    // `call_on_other`: `a` is reached through `o` and through `p` (no), `b` only through `o` and
    // `n` only through `p` (2). `untouched_by_call`: `n` through `o` and `p` (no), `a` only
    // through `p` (1).
    let r = w.on();
    assert_eq!(fields_in(r, "with_call"), 3, "{:?}", r.promoted);
    assert_eq!(fields_in(r, "call_on_other"), 2, "{:?}", r.promoted);
    assert_eq!(fields_in(r, "untouched_by_call"), 1, "{:?}", r.promoted);
    assert_eq!(w.all_inlined().promoted, r.promoted);
}

const SHIM_LOOP: &str = r#"
class Acc { a: float, n: int }
fn mk_acc() -> Acc { return Acc { a: 1.5, n: 3 } }
@realtime
fn with_shim(o: Acc, trips: int) -> float {
    for i in 0..trips {
        o.a = scale(o.a, 2) * 0.25
        o.n = o.n + halve(o.n)
    }
    return o.a + float(o.n)
}
@realtime
fn with_math(o: Acc, trips: int) -> float {
    for i in 0..trips {
        o.a = o.a * 0.5 + 1.0
        o.n = o.n + 1
    }
    return o.a
}
"#;

#[test]
fn a_host_shim_in_the_loop_stops_the_promotion() {
    let w = run_ways(
        "shims",
        SHIM_LOOP,
        &["with_shim", "with_math"],
        &["mk_acc"],
        super::tests::shims::setup,
    );
    let r = w.on();
    assert_eq!(fields_in(r, "with_shim"), 0, "{:?}", r.promoted);
    assert_eq!(fields_in(r, "with_math"), 2, "{:?}", r.promoted);
}

// ---- pure math calls (row 19) ----

/// Loops that call the math wrappers of the run-time table next to their fields: the shape of a
/// synth oscillator. A call of a pure wrapper (no memory, no fault) is no barrier.
const PURE_MATH: &str = r#"
class Osc { phase: float, inc: float, gain: float, out: float, n: int }
fn mk_osc() -> Osc { return Osc { phase: 0.25, inc: 0.0625, gain: 0.5, out: 0.0, n: 1 } }
fn sine(o: Osc, trips: int) -> float {
    for i in 0..trips {
        o.out = o.out + o.gain * o.phase.sin()
        o.phase = o.phase + o.inc
        if o.phase >= 1.0 { o.phase = o.phase - 1.0 }
    }
    return o.out
}
fn cos_exp(o: Osc, trips: int) -> float {
    for i in 0..trips {
        o.out = o.out * 0.5 + o.phase.cos() + (o.gain * -1.0).exp()
        o.phase = o.phase + o.inc
    }
    return o.out
}
fn pow_tanh(o: Osc, trips: int) -> float {
    for i in 0..trips {
        o.out = o.out + (o.phase + 1.0).pow(o.gain).tanh()
        o.phase = o.phase + o.inc
        o.n = o.n + 1
    }
    return o.out + float(o.n)
}
fn rounding(o: Osc, trips: int) -> float {
    for i in 0..trips {
        let x = o.phase * 7.0
        o.out = o.out + x.floor() + (o.gain * 3.0).ceil() - x.round() + x.trunc()
        o.phase = o.phase + o.inc
    }
    return o.out
}
fn min_max(o: Osc, trips: int) -> float {
    for i in 0..trips {
        o.out = o.out.min(o.phase * 4.0).max(o.gain - 1.0) + 0.125
        o.phase = o.phase + o.inc
    }
    return o.out
}
fn remainder(o: Osc, trips: int) -> float {
    for i in 0..trips {
        o.phase = (o.phase + o.inc * 9.0) % 1.0
        o.out = o.out + o.phase
    }
    return o.out
}
fn everything(o: Osc, trips: int) -> float {
    for i in 0..trips {
        let s = o.phase.sin() * o.gain + o.phase.cos().abs().sqrt()
        let t = (s * 3.0).tanh().atan2(o.gain + 2.0).exp2().ln().log2().log10().cbrt()
        o.out = o.out * 0.25 + s.hypot(t).sinh().cosh().asin().acos().atan().tan() + (s % 0.75).max(-1.0)
        o.phase = o.phase + o.inc
        o.n = o.n + 1
        if o.n > 40 { break }
    }
    return o.out + float(o.n)
}
fn kernel_in_loop(o: Osc, b: Buffer[float], trips: int) -> float {
    for i in 0..trips {
        o.out = o.out + o.phase.sin()
        b.fill(o.out)
        o.phase = o.phase + o.inc
    }
    return o.out
}
fn overflow_after_math(o: Osc, trips: int) -> int {
    o.n = 1
    for i in 0..trips {
        o.out = o.out + o.phase.sin()
        o.phase = o.phase + o.inc
        o.n = o.n * 5 + 1
    }
    return o.n
}
fn two_objects(o: Osc, p: Osc, trips: int) -> float {
    for i in 0..trips {
        o.out = o.out + p.phase.sin()
        p.phase = p.phase + o.inc
    }
    return o.out + p.phase
}
"#;

const PURE_ROOTS: [&str; 10] = [
    "sine",
    "cos_exp",
    "pow_tanh",
    "rounding",
    "min_max",
    "remainder",
    "everything",
    "kernel_in_loop",
    "overflow_after_math",
    "two_objects",
];

/// A call of a math wrapper in the loop is no barrier: the fields are promoted, with the calls
/// left (inlining off) as with them inlined, and the results are the interpreter's, bit for
/// bit, in every way. A call that writes memory (a buffer kernel) still stops the promotion.
/// `floor`, `ceil`, `trunc`, `round`, `min` and `max` are calls only in the `Table` lowering
/// (row 20); the other lowerings have a test of their own below.
#[test]
fn a_pure_math_call_in_the_loop_does_not_stop_the_promotion() {
    let floats = floats_across_calls();
    for round in [RoundMode::Table, RoundMode::Auto] {
        let w = run_ways_round(
            "pure math",
            PURE_MATH,
            &PURE_ROOTS,
            &["mk_osc"],
            Setup::default,
            round,
        );
        for r in [w.on(), w.no_inlining(), w.all_inlined()] {
            // On a target that does not promote floats across a pure call (System V x86-64, where
            // they would only be spilled) the float fields stay in memory across the call and only
            // the integer counter is promoted: `full` is the count with the floats, `ints` the
            // integers among them. A loop with no call left has all of them on every target.
            let want = |full: u32, ints: u32| if floats { full } else { ints };
            let no_call = |full: u32| if round == RoundMode::Auto { full } else { 0 };
            // phase (read, written), inc, gain, out (read, written): 4.
            assert_eq!(fields_in(r, "sine"), want(4, 0), "{:?}", r.promoted);
            assert_eq!(fields_in(r, "cos_exp"), want(4, 0), "{:?}", r.promoted);
            // And the counter.
            assert_eq!(fields_in(r, "pow_tanh"), want(5, 1), "{:?}", r.promoted);
            assert_eq!(
                fields_in(r, "rounding"),
                want(4, 0).max(no_call(4)),
                "{round:?}: {:?}",
                r.promoted
            );
            assert_eq!(
                fields_in(r, "min_max"),
                want(4, 0).max(no_call(4)),
                "{round:?}: {:?}",
                r.promoted
            );
            // `inc` is read, `gain` is not.
            assert_eq!(fields_in(r, "remainder"), want(3, 0), "{:?}", r.promoted);
            assert_eq!(fields_in(r, "everything"), want(5, 1), "{:?}", r.promoted);
            // The faulting loop has its fields promoted too (and the counter): the stores stay.
            assert_eq!(
                fields_in(r, "overflow_after_math"),
                want(4, 1),
                "{:?}",
                r.promoted
            );
            // `o` and `p` may be one object: `Osc.phase` is read and written through `p` only,
            // `out` and `inc` through `o` only.
            assert_eq!(fields_in(r, "two_objects"), want(3, 0), "{:?}", r.promoted);
            // A call that writes memory (a buffer kernel) is still a barrier.
            assert_eq!(fields_in(r, "kernel_in_loop"), 0, "{:?}", r.promoted);
        }
    }
}

/// The state after a fault in a loop with a math call is the interpreter's and the unpromoted
/// code's: the stores stay, and the call neither reads nor writes the object.
#[test]
fn a_fault_after_a_pure_math_call_leaves_the_state_of_the_unpromoted_code() {
    let names = ["overflow_after_math", "sine", "everything"];
    let mut on = build(true, INLINE_MAX, PURE_MATH, &names);
    let mut off = build(false, INLINE_MAX, PURE_MATH, &names);
    assert!(!on.compiled.promoted.is_empty() && off.compiled.promoted.is_empty());
    let mut faults = 0;
    for f in names {
        for trips in [0, 1, 2, 5, 9, 30, 40, 60] {
            let (a, b) = (on.make("mk_osc"), on.make("mk_osc"));
            let c = off.make("mk_osc");
            let got = on.check_state(f, &Arg::Ref(a), &Arg::Ref(b.clone()), &[Arg::Int(trips)]);
            let (want, io_off) = off.run_compiled(f, &[Arg::Ref(c.clone()), Arg::Int(trips)]);
            let d = on.make("mk_osc");
            let (again, io_on) = on.run_compiled(f, &[Arg::Ref(d), Arg::Int(trips)]);
            assert_eq!(got, want, "{f}({trips})");
            assert_eq!(again, want, "{f}({trips})");
            assert_eq!(contents(&b), contents(&c), "{f}({trips}): the state after");
            assert_eq!(
                (io_on.fault.code, io_on.fault.line, io_on.fault.aux),
                (io_off.fault.code, io_off.fault.line, io_off.fault.aux),
                "{f}({trips}): the record"
            );
            faults += usize::from(io_on.fault.code != FAULT_NONE);
        }
    }
    assert!(faults > 2, "{faults}");
}

/// Every function of the math range that the source can reach is a pure call, one loop each:
/// the lowering tags the function pointer of `table_f1` and `table_f2` (and of nothing else), and
/// a loop with one such call is promoted. The slot list of the module documentation of `promote`.
#[test]
fn every_math_function_the_source_reaches_is_a_pure_call() {
    let unary = [
        "sin", "cos", "tan", "asin", "acos", "atan", "sinh", "cosh", "tanh", "exp", "exp2", "ln",
        "log2", "log10", "cbrt", "trunc", "floor", "ceil", "round",
    ];
    let binary = ["atan2", "pow", "hypot", "min", "max"];
    let mut src = String::from(
        "class Osc { phase: float, gain: float, out: float, h: f32 }\n\
         fn mk_osc() -> Osc { return Osc { phase: 0.375, gain: 0.5, out: 0.25, h: f32(0.5) } }\n",
    );
    let mut bodies: Vec<(String, String)> = Vec::new();
    for f in unary {
        bodies.push((format!("u_{f}"), format!("o.phase.{f}()")));
    }
    for f in binary {
        bodies.push((format!("b_{f}"), format!("o.phase.{f}(o.gain)")));
    }
    bodies.push(("m_rem".into(), "(o.phase * 5.0) % o.gain".into()));
    for (name, e) in &bodies {
        src.push_str(&format!(
            "fn {name}(o: Osc, trips: int) -> float {{\n    for i in 0..trips {{\n        \
             o.out = o.out * 0.5 + {e}\n        o.phase = o.phase + o.gain\n    }}\n    return o.out\n}}\n"
        ));
    }
    src.push_str(
        "fn rem32(o: Osc, trips: int) -> f32 {\n    for i in 0..trips {\n        \
         o.h = o.h * f32(1.5) % f32(0.75) + f32(0.25)\n        o.out = o.out + 1.0\n    }\n    return o.h\n}\n",
    );
    let mut roots: Vec<&str> = bodies.iter().map(|(n, _)| n.as_str()).collect();
    roots.push("rem32");
    // The `Table` lowering has a call for every slot of the list; the default has none for
    // `floor`, `ceil`, `trunc`, `round`, `min` and `max`, which are promoted on every target.
    for round in [RoundMode::Table, RoundMode::Auto] {
        let w = run_ways_round(
            "every pure call",
            &src,
            &roots,
            &["mk_osc"],
            Setup::default,
            round,
        );
        for r in [w.on(), w.no_inlining()] {
            for f in &roots {
                // phase and gain are read, out is read and written; `rem32`: h and out. All are
                // floats: none where floats are not promoted across a call.
                let inline = round == RoundMode::Auto
                    && ["u_trunc", "u_floor", "u_ceil", "u_round", "b_min", "b_max"].contains(f);
                let want = match (floats_across_calls() || inline, *f == "rem32") {
                    (false, _) => 0,
                    (true, true) => 2,
                    (true, false) => 3,
                };
                assert_eq!(fields_in(r, f), want, "{round:?} {f}: {:?}", r.promoted);
            }
        }
    }
}

/// A helper that calls math functions, inlined into a field loop: the pointer loads of its pure
/// calls keep their tag through the inliner (Cranelift copies the region with its user id), so
/// the loop is promoted once the helper is inlined; left as a call, the helper is a barrier.
#[test]
fn a_pure_call_inside_an_inlined_helper_is_still_pure() {
    const SRC: &str = r#"
class Osc { phase: float, inc: float, n: int }
fn mk_osc() -> Osc { return Osc { phase: 0.25, inc: 0.0625, n: 0 } }
fn shaped(x: float) -> float { return x.sin() * 0.5 + (x * 3.0).floor() - x.min(0.5) }
fn run(o: Osc, trips: int) -> float {
    let mut acc = 0.0
    for i in 0..trips {
        acc = acc + shaped(o.phase)
        o.phase = o.phase + o.inc
        o.n = o.n + 1
    }
    return acc + float(o.n)
}
"#;
    let w = ways("pure call in a helper", SRC, &["run"], &["mk_osc"]);
    // `n`, and `phase` and `inc` where floats are promoted across a pure call.
    let want = 1 + 2 * u32::from(floats_across_calls());
    assert_eq!(
        fields_in(w.all_inlined(), "run"),
        want,
        "{:?}",
        w.all_inlined().promoted
    );
    assert_eq!(
        fields_in(w.no_inlining(), "run"),
        0,
        "{:?}",
        w.no_inlining().promoted
    );
}

/// The pure slots are exactly the slots of the table's float wrappers. Each entry of
/// `promote::PURE_SLOTS` holds, in the table the runtime fills, a function of the type
/// `extern "C" fn(f64) -> f64` or `fn(f64, f64) -> f64` of `rt.rs` (the types are checked by the
/// compiler here, the addresses against the table); every other slot of the table (`gcd`, which
/// takes the `IoBlock`, the kernels, the hooks) is not in the list; and every slot the lowering
/// calls as pure (`table_f1` and `table_f2`, the numbers of the layout) is in it.
#[test]
fn the_pure_slots_are_the_float_wrappers_of_the_table_and_no_other_slot() {
    use super::promote::{PURE_SLOTS, is_pure_slot};
    use colibri_rt_abi::rt::*;
    use colibri_rt_abi::slot;
    let unary: [(u32, extern "C" fn(f64) -> f64); 20] = [
        (slot::SIN, rt_sin),
        (slot::COS, rt_cos),
        (slot::TAN, rt_tan),
        (slot::ASIN, rt_asin),
        (slot::ACOS, rt_acos),
        (slot::ATAN, rt_atan),
        (slot::SINH, rt_sinh),
        (slot::COSH, rt_cosh),
        (slot::TANH, rt_tanh),
        (slot::EXP, rt_exp),
        (slot::EXP2, rt_exp2),
        (slot::LN, rt_ln),
        (slot::LOG2, rt_log2),
        (slot::LOG10, rt_log10),
        (slot::CBRT, rt_cbrt),
        (slot::TRUNC, rt_trunc),
        (slot::FLOOR, rt_floor),
        (slot::CEIL, rt_ceil),
        (slot::NEAREST, rt_nearest),
        (slot::ROUND, rt_round),
    ];
    let binary: [(u32, extern "C" fn(f64, f64) -> f64); 7] = [
        (slot::ATAN2, rt_atan2),
        (slot::POW, rt_pow),
        (slot::HYPOT, rt_hypot),
        (slot::FMIN, rt_fmin),
        (slot::FMAX, rt_fmax),
        (slot::FMOD, rt_fmod),
        (slot::LOG, rt_log),
    ];
    let wrappers: std::collections::BTreeMap<u32, *const ()> = unary
        .iter()
        .map(|(s, f)| (*s, *f as *const ()))
        .chain(binary.iter().map(|(s, f)| (*s, *f as *const ())))
        .collect();
    assert_eq!(wrappers.len(), unary.len() + binary.len(), "a slot twice");
    let mut b = RtTableBuilder::new();
    b.with_math().with_buffers();
    let table = b.finish();
    for s in 0..slot::HOST {
        match wrappers.get(&s) {
            Some(f) => {
                assert!(
                    is_pure_slot(s),
                    "the float wrapper of slot {s} is not in the list"
                );
                assert_eq!(table.get(s), *f, "slot {s} of the table");
            }
            None => assert!(!is_pure_slot(s), "slot {s} is listed pure"),
        }
    }
    assert_eq!(PURE_SLOTS.len(), wrappers.len());
    assert!(!is_pure_slot(slot::GCD) && !table.get(slot::GCD).is_null());
    // The slots of the layout the lowering passes to `table_f1` and `table_f2`.
    let sl = super::contract::Contract::running()
        .expect("the layout")
        .slots;
    let wrapped = [
        sl.floor, sl.ceil, sl.round, sl.fmin, sl.fmax, sl.fmod, sl.log,
    ];
    for s in sl.math.iter().chain(&wrapped) {
        assert!(is_pure_slot(*s), "slot {s}");
    }
    assert!(!is_pure_slot(sl.gcd) && !is_pure_slot(sl.buf_fill) && !is_pure_slot(sl.host));
}

const PURE_NEXT_TO_BARRIER: &str = r#"
class Proc { level: Atomic[float], out: Ring[int], x: float, n: int }
fn make_proc() -> Proc {
    return Proc { level: Atomic[float](0.5), out: Ring[int](capacity: 4), x: 0.25, n: 0 }
}
@realtime
fn math_only(p: Proc, trips: int) -> float {
    for i in 0..trips {
        p.x = p.x * 0.5 + p.x.sin()
        p.n = p.n + 1
    }
    return p.x
}
@realtime
fn math_atomic(p: Proc, trips: int) -> float {
    for i in 0..trips {
        p.x = p.x.sin() + p.level.load()
        p.n = p.n + 1
    }
    return p.x
}
@realtime
fn math_ring(p: Proc, trips: int) -> int {
    for i in 0..trips {
        p.x = p.x.cos() * 0.5
        p.out.try_push_from(p.n)
        p.n = p.n + 1
    }
    return p.n
}
@realtime
fn math_shim(p: Proc, trips: int) -> float {
    for i in 0..trips {
        p.x = scale(p.x.sin(), 2) * 0.25
        p.n = p.n + 1
    }
    return p.x
}
"#;

/// A pure math call is no barrier, and it makes nothing else one: a loop that also has an atomic,
/// a ring operation or a host shim is not promoted (with the math call in it as without).
#[test]
fn a_math_call_next_to_a_real_barrier_leaves_the_loop_unpromoted() {
    let roots = ["math_only", "math_atomic", "math_ring", "math_shim"];
    for way in [true, false] {
        let mut spec = Spec::new(&roots, &["make_proc"]);
        spec.activate = Some("make_proc");
        spec.repeat = 2;
        spec.cap = 40;
        spec.options = opts(way, INLINE_MAX);
        let r = run_program(PURE_NEXT_TO_BARRIER, &spec, super::tests::shims::setup());
        r.assert_clean(&format!("math and barriers (promote {way})"));
        assert!(r.calls >= 40, "{r:?}");
        if way {
            // `Proc.x` (float) and `Proc.n` (int); the float only where floats cross the call.
            let want = if floats_across_calls() { 2 } else { 1 };
            assert_eq!(fields_in(&r, "math_only"), want, "{:?}", r.promoted);
            for f in ["math_atomic", "math_ring", "math_shim"] {
                assert_eq!(fields_in(&r, f), 0, "{f}: {:?}", r.promoted);
            }
        } else {
            assert!(r.promoted.is_empty());
        }
    }
}

// ---- interface calls ----

const DYN: &str = r#"
interface Step { fn step(self, x: float) -> float }
class Ga { g: float, n: int }
class Gb { g: float, n: int }
impl Step for Ga {
    fn step(self, x: float) -> float {
        self.n = self.n + 1
        self.g = self.g + x
        return self.g
    }
}
impl Step for Gb {
    fn step(self, x: float) -> float {
        self.g = self.g * x
        return self.g
    }
}
class Dh { a: Ga, s: Step, t: float }
fn mk_apart() -> Dh { return Dh { a: Ga { g: 1.0, n: 0 }, s: Gb { g: 2.0, n: 0 }, t: 0.0 } }
fn mk_apart_ga() -> Dh { return Dh { a: Ga { g: 1.0, n: 0 }, s: Ga { g: 2.0, n: 5 }, t: 0.0 } }
fn mk_shared() -> Dh {
    let c = Ga { g: 1.0, n: 0 }
    return Dh { a: c, s: c, t: 0.0 }
}
fn dyn_loop(h: Dh, trips: int) -> float {
    for i in 0..trips {
        h.a.g = h.a.g * 0.5
        let y = h.s.step(1.0)
        h.a.n = h.a.n + 1
        h.t = h.t + y + h.a.g
    }
    return h.t
}
"#;

#[test]
fn a_dispatch_that_may_reach_the_object_is_not_promoted_across() {
    for maker in ["mk_apart", "mk_apart_ga", "mk_shared"] {
        let w = ways("dyn", DYN, &["dyn_loop"], &[maker]);
        let r = w.on();
        // `Ga.g` and `Ga.n` are reached through `h.a` and through the receiver of `step`
        // (an arm of the dispatch is an inlined body of `Ga.step` or a call): never promoted.
        // `Dh.t` is the loop's own, and the fields `Dh.a` and `Dh.s` are loaded in the loop and
        // are the same on every iteration: 3 in all (it would be 5 with `Ga.g` and `Ga.n`).
        assert_eq!(fields_in(r, "dyn_loop"), 3, "{maker}: {:?}", r.promoted);
        assert_eq!(fields_in(w.no_inlining(), "dyn_loop"), 0, "{maker}");
    }
}

/// Interface calls on a receiver that is the same object on every iteration (a local read before
/// the loop, a parameter), with every arm inlined, so no call is left in the loop. The arms access
/// the fields of three classes through the one receiver: one with no field, one with a field
/// (both inline in the object) and one with three (in a field block). Only the arm of the
/// receiver's class runs; loaded before the loop, the others would read the object with another
/// class's layout (the inline first field taken for the field block pointer: a null pointer for
/// the class with no field, a crash). So no field is promoted through a receiver.
const DYN_RECEIVER: &str = r#"
interface Step { fn step(self, x: float) -> float }
class Sz { }
class Sa { g: float }
class Sb { g: float, n: int, k: float }
impl Step for Sz {
    fn step(self, x: float) -> float { return x * 2.0 }
}
impl Step for Sa {
    fn step(self, x: float) -> float {
        self.g = self.g + x
        return self.g
    }
}
impl Step for Sb {
    fn step(self, x: float) -> float {
        self.n = self.n + 1
        self.k = self.k * x
        self.g = self.g * 0.5 + x
        return self.g
    }
}
class Dh { s: Step, t: float }
fn mk_z() -> Dh { return Dh { s: Sz { }, t: 0.0 } }
fn mk_a() -> Dh { return Dh { s: Sa { g: 1.0 }, t: 0.0 } }
fn mk_b() -> Dh { return Dh { s: Sb { g: 2.0, n: 0, k: 1.0 }, t: 0.0 } }
fn step_z() -> Step { return Sz { } }
fn step_a() -> Step { return Sa { g: -1.0 } }
fn step_b() -> Step { return Sb { g: 0.5, n: 7, k: 2.0 } }
fn dyn_local(h: Dh, trips: int) -> float {
    let s = h.s
    for i in 0..trips {
        h.t = h.t + s.step(1.5)
    }
    return h.t
}
fn dyn_param(s: Step, h: Dh, trips: int) -> float {
    for i in 0..trips {
        h.t = h.t * 0.5 + s.step(0.25)
    }
    return h.t
}
"#;

#[test]
fn no_field_is_loaded_before_the_loop_through_the_receiver_of_an_interface_call() {
    // The class with fields in a block first: with the defect it is promoted (5 fields) and
    // fails the count cleanly before the class with no field crashes.
    for makers in [["mk_b", "step_b"], ["mk_a", "step_a"], ["mk_z", "step_z"]] {
        let w = ways(
            "dispatch receiver",
            DYN_RECEIVER,
            &["dyn_local", "dyn_param"],
            &makers,
        );
        for r in [w.on(), w.all_inlined()] {
            // `Dh.t` only: the dispatch is inlined (no call is left, or it would be 0), and none
            // of `Sa.g`, `Sb.g`, `Sb.n`, `Sb.k` is promoted through the receiver.
            assert_eq!(fields_in(r, "dyn_local"), 1, "{makers:?}: {:?}", r.promoted);
            assert_eq!(fields_in(r, "dyn_param"), 1, "{makers:?}: {:?}", r.promoted);
        }
    }
}

// ---- the synchronised types ----

const SYNCS: &str = r#"
class Proc { level: Atomic[float], hits: Atomic[int], x: float, n: int }
fn make_proc() -> Proc {
    return Proc { level: Atomic[float](0.5), hits: Atomic[int](0), x: 0.0, n: 0 }
}
fn atomic_loop(p: Proc, trips: int) -> float {
    for i in 0..trips {
        p.x = p.x + p.level.load()
        p.n = p.n + 1
    }
    return p.x
}
fn atomic_store_loop(p: Proc, trips: int) -> float {
    for i in 0..trips {
        p.x = p.x * 0.5 + 1.0
        p.level.store(p.x)
        p.n = p.n + 1
    }
    return p.x + float(p.level.load())
}
fn atomic_add_loop(p: Proc, trips: int) -> int {
    for i in 0..trips {
        p.n = p.n + p.hits.fetch_add(2)
    }
    return p.n
}
fn plain_loop(p: Proc, trips: int) -> float {
    for i in 0..trips {
        p.x = p.x * 0.5 + 1.0
        p.n = p.n + 1
    }
    return p.x
}
"#;

#[test]
fn an_atomic_in_the_loop_stops_the_promotion() {
    let roots = [
        "atomic_loop",
        "atomic_store_loop",
        "atomic_add_loop",
        "plain_loop",
    ];
    let w = ways("atomics", SYNCS, &roots, &["make_proc"]);
    let r = w.on();
    for f in ["atomic_loop", "atomic_store_loop", "atomic_add_loop"] {
        assert_eq!(fields_in(r, f), 0, "{f}: {:?}", r.promoted);
    }
    assert_eq!(fields_in(r, "plain_loop"), 2, "{:?}", r.promoted);
}

const RING_LOOP: &str = r#"
class Ev { id: int, gain: float }
class Proc { out: Ring[int], evs: Ring[Ev], slot: BufferSlot[float], total: float, n: int, scratch: Ev }
fn make_proc() -> Proc {
    let p = Proc {
        out: Ring[int](capacity: 4),
        evs: Ring[Ev](capacity: 2),
        slot: BufferSlot[float](),
        total: 0.0,
        n: 0,
        scratch: Ev { id: 0, gain: 0.0 },
    }
    let a = Buffer[float](3)
    a[0] = 0.5
    a[1] = 1.5
    a[2] = 2.5
    p.slot.publish(a)
    p.slot.latch()
    return p
}
fn ring_loop(p: Proc, trips: int) -> int {
    for i in 0..trips {
        p.n = p.n + 1
        p.out.try_push_from(p.n)
        p.total = p.total + 1.0
    }
    return p.n
}
fn ring_pop_loop(p: Proc, trips: int) -> float {
    for i in 0..trips {
        p.scratch.id = i
        p.scratch.gain = float(i) * 0.5
        p.evs.try_push_from(p.scratch)
        if p.evs.try_pop_into(p.scratch) { p.total = p.total + p.scratch.gain }
    }
    return p.total
}
fn slot_loop(p: Proc, trips: int) -> float {
    for i in 0..trips {
        let w = p.slot.current()
        p.total = p.total + w[i % w.len()]
        if p.slot.swapped() { p.n = p.n + 1 }
    }
    return p.total
}
"#;

#[test]
fn a_ring_or_a_slot_in_the_loop_stops_the_promotion() {
    let roots = ["ring_loop", "ring_pop_loop", "slot_loop"];
    for way in [true, false] {
        let mut spec = Spec::new(&roots, &["make_proc"]);
        spec.activate = Some("make_proc");
        spec.repeat = 2;
        spec.cap = 40;
        spec.options = opts(way, INLINE_MAX);
        let r = run_program(RING_LOOP, &spec, Setup::default());
        r.assert_clean(&format!("rings and slots (promote {way})"));
        assert!(r.calls >= 40, "{r:?}");
        for f in roots {
            assert_eq!(fields_in(&r, f), 0, "{f}: {:?}", r.promoted);
        }
    }
}

// ---- buffers and lists ----

const BUFFERS: &str = r#"
class Delay { buf: Buffer[float], pos: int, fb: float, last: float }
class Bank { xs: List[float], gain: float, total: float }
fn mk_delay() -> Delay { return Delay { buf: Buffer[float](8), pos: 0, fb: 0.5, last: 0.0 } }
fn mk_bank() -> Bank { return Bank { xs: [1.0, 2.0, 3.0, 4.0], gain: 0.5, total: 0.0 } }
fn delay_run(d: Delay, io: Buffer[float]) {
    for i in 0..io.len() {
        let y = d.buf[d.pos]
        d.buf[d.pos] = io[i] + y * d.fb
        d.pos = (d.pos + 1) % d.buf.len()
        d.last = y
        io[i] = y
    }
}
fn bank_run(b: Bank, trips: int) -> float {
    for i in 0..trips {
        b.xs[i % 4] = b.xs[i % 4] * b.gain
        b.gain = b.gain * 0.99
        b.total = b.total + b.xs[(i + 1) % 4]
    }
    return b.total
}
fn bank_each(b: Bank, trips: int) -> float {
    for i in 0..trips {
        for x in b.xs { b.total = b.total + x * b.gain }
        b.gain = b.gain + 0.125
    }
    return b.total
}
fn gain_field(b: Bank, io: Buffer[float]) {
    for i in 0..io.len() { io[i] = io[i] * b.gain }
}
"#;

#[test]
fn buffers_and_lists_in_the_loop_do_not_stop_the_promotion_of_the_fields() {
    let roots = ["delay_run", "bank_run", "bank_each", "gain_field"];
    let w = ways("buffers", BUFFERS, &roots, &["mk_delay", "mk_bank"]);
    let r = w.on();
    // pos, fb and the field that holds the buffer (`last` is only written).
    assert_eq!(fields_in(r, "delay_run"), 3, "{:?}", r.promoted);
    assert_eq!(fields_in(r, "bank_run"), 3, "{:?}", r.promoted);
    assert_eq!(fields_in(r, "bank_each"), 3, "{:?}", r.promoted);
    assert!(fields_in(r, "gain_field") >= 1, "{:?}", r.promoted);
}

// ---- inlined callees ----

const INLINED: &str = r#"
class Acc { a: float, b: float, n: int }
fn mk_acc() -> Acc { return Acc { a: 1.5, b: -0.25, n: 3 } }
fn read_a(o: Acc) -> float { return o.a }
fn put_a(o: Acc, x: float) { o.a = x }
fn step(o: Acc) -> float {
    o.n = o.n + 1
    o.b = o.b + o.a
    return o.b
}
fn caller_writes_callee_reads(o: Acc, trips: int) -> float {
    let mut s = 0.0
    for i in 0..trips {
        o.a = o.a + 0.5
        s += read_a(o)
    }
    return s
}
fn callee_writes_caller_reads(o: Acc, trips: int) -> float {
    let mut s = 0.0
    for i in 0..trips {
        put_a(o, float(i) * 0.25)
        s += o.a * 2.0
        o.a = o.a + 1.0
        s += read_a(o)
    }
    return s
}
fn both(o: Acc, trips: int) -> float {
    let mut s = 0.0
    for i in 0..trips {
        s += step(o)
        o.a = o.a * 0.5
        s += o.b
    }
    return s + o.a
}
fn callee_on_two(o: Acc, p: Acc, trips: int) -> float {
    let mut s = 0.0
    for i in 0..trips {
        put_a(p, 1.0)
        o.a = o.a + 1.0
        s += read_a(p) + o.a
    }
    return s
}
"#;

#[test]
fn a_callee_that_was_inlined_reads_and_writes_the_fields_of_the_loop() {
    let roots = [
        "caller_writes_callee_reads",
        "callee_writes_caller_reads",
        "both",
        "callee_on_two",
    ];
    let w = ways("inlined", INLINED, &roots, &["mk_acc"]);
    let r = w.on();
    assert_eq!(
        fields_in(r, "caller_writes_callee_reads"),
        1,
        "{:?}",
        r.promoted
    );
    assert_eq!(
        fields_in(r, "callee_writes_caller_reads"),
        1,
        "{:?}",
        r.promoted
    );
    assert_eq!(fields_in(r, "both"), 3, "{:?}", r.promoted);
    // `p` and `o` may be one object (the runner calls it so): `Acc.a` is not promoted.
    assert_eq!(fields_in(r, "callee_on_two"), 0, "{:?}", r.promoted);
    // The same with the calls left: no promotion at all.
    for f in roots {
        assert_eq!(fields_in(w.no_inlining(), f), 0, "{f}");
    }
}

/// The DSP shapes of the benchmark (a biquad, an oscillator, a voice that holds both), through
/// the runner: promoted in (b), (c) and (d), identical to the interpreter and to the unpromoted
/// code.
#[test]
fn the_dsp_shapes_are_promoted_and_agree() {
    let roots = [
        "bq_locals",
        "bq_fields",
        "bq_tick",
        "bq_chain",
        "bq_helper",
        "process",
    ];
    let w = ways(
        "dsp",
        super::tests_bench::CALLS_SRC,
        &roots,
        &["mk_biquad", "mk_voice"],
    );
    let r = w.on();
    assert_eq!(fields_in(r, "bq_fields"), 7, "{:?}", r.promoted);
    assert_eq!(fields_in(r, "bq_tick"), 7, "{:?}", r.promoted);
    assert_eq!(fields_in(r, "process"), 12, "{:?}", r.promoted);
    // (a) and (e) have no field to carry.
    assert_eq!(fields_in(r, "bq_locals"), 0);
    assert_eq!(fields_in(r, "bq_helper"), 0);
    assert_eq!(fields_in(w.no_inlining(), "bq_tick"), 0);
}

// ---- faults in the middle of a loop ----

const FAULTS: &str = r#"
class Acc { a: float, n: int, xs: List[int] }
fn mk_acc() -> Acc { return Acc { a: 1.5, n: 3, xs: [1, 2, 3] } }
fn overflow(o: Acc, trips: int) -> int {
    o.n = 1
    for i in 0..trips {
        o.a = o.a + 1.0
        o.n = o.n * 3 + 1
    }
    return o.n
}
fn bounds(o: Acc, trips: int) -> int {
    for i in 0..trips {
        o.a = o.a + 1.0
        o.n = o.n + o.xs[i]
    }
    return o.n
}
fn div_zero(o: Acc, trips: int) -> int {
    o.n = 5
    for i in 0..trips {
        o.a = o.a * 2.0
        o.n = o.n + 100 / (3 - i)
    }
    return o.n
}
fn assertion(o: Acc, trips: int) -> float {
    for i in 0..trips {
        o.a = o.a + 1.0
        assert(o.a < 6.0, "A: a stays below six")
        o.n = o.n + 1
    }
    return o.a
}
fn conversion(o: Acc, trips: int) -> int {
    o.a = 1.0
    for i in 0..trips {
        o.a = o.a * 1e10
        o.n = int(o.a)
    }
    return o.n
}
"#;

const FAULT_ROOTS: [&str; 5] = ["overflow", "bounds", "div_zero", "assertion", "conversion"];

#[test]
fn a_fault_in_the_middle_of_a_loop_is_the_same_fault_in_every_way() {
    let w = ways("faults", FAULTS, &FAULT_ROOTS, &["mk_acc"]);
    let r = w.on();
    for f in FAULT_ROOTS {
        assert!(fields_in(r, f) > 0, "{f}: {:?}", r.promoted);
    }
    assert!(r.faults > 20, "{r:?}");
}

/// The state after a fault: the interpreter's, bit for bit (what the runner does not compare),
/// and the fault record (function, line, `aux`) of the unpromoted build.
#[test]
fn after_a_fault_the_object_holds_what_the_interpreter_and_the_unpromoted_code_leave() {
    let on = build(true, INLINE_MAX, FAULTS, &FAULT_ROOTS);
    let off = build(false, INLINE_MAX, FAULTS, &FAULT_ROOTS);
    assert!(!on.compiled.promoted.is_empty() && off.compiled.promoted.is_empty());
    let mut on = on;
    let mut off = off;
    let mut faults = 0;
    for f in FAULT_ROOTS {
        for trips in [0, 1, 2, 3, 4, 5, 9, 50, 120] {
            let (a, b) = (on.make("mk_acc"), on.make("mk_acc"));
            let c = off.make("mk_acc");
            let got = on.check_state(f, &Arg::Ref(a), &Arg::Ref(b.clone()), &[Arg::Int(trips)]);
            // The unpromoted build, on an equal object.
            let (want, io_off) = off.run_compiled(f, &[Arg::Ref(c.clone()), Arg::Int(trips)]);
            let d = on.make("mk_acc");
            let (again, io_on) = on.run_compiled(f, &[Arg::Ref(d), Arg::Int(trips)]);
            assert_eq!(got, want, "{f}({trips})");
            assert_eq!(again, want, "{f}({trips})");
            assert_eq!(contents(&b), contents(&c), "{f}({trips}): the state after");
            assert_eq!(
                (io_on.fault.code, io_on.fault.line, io_on.fault.aux),
                (io_off.fault.code, io_off.fault.line, io_off.fault.aux),
                "{f}({trips}): the record"
            );
            assert_eq!(io_on.fault.fn_id, io_off.fault.fn_id, "{f}({trips})");
            faults += usize::from(io_on.fault.code != FAULT_NONE);
        }
    }
    assert!(faults > 15, "{faults}");
    // And the kinds of fault the program makes.
    let (a, b) = (on.make("mk_acc"), on.make("mk_acc"));
    let Outcome::Fault(o) = on.check_state("overflow", &Arg::Ref(a), &Arg::Ref(b), &[Arg::Int(60)])
    else {
        panic!("no overflow")
    };
    assert_eq!(o.code, FAULT_OVERFLOW);
    let (a, b) = (on.make("mk_acc"), on.make("mk_acc"));
    let Outcome::Fault(o) = on.check_state("bounds", &Arg::Ref(a), &Arg::Ref(b), &[Arg::Int(5)])
    else {
        panic!("no bounds fault")
    };
    assert_eq!(o.code, FAULT_BOUNDS);
}

// ---- the budget ----

const BUDGETS: &str = r#"
class Acc { a: float, n: int }
fn mk_acc() -> Acc { return Acc { a: 1.5, n: 3 } }
fn counted(o: Acc, trips: int) -> float {
    for i in 0..trips { o.a = o.a * 0.5 + 1.0; o.n = o.n + 1 }
    return o.a
}
fn spin(o: Acc, trips: int) -> int {
    let mut i = 0
    while i < trips {
        i += 1
        o.n = o.n + i
    }
    return o.n
}
fn runaway(o: Acc) -> int {
    while true { o.n = o.n + 1 }
    return o.n
}
"#;

#[test]
fn the_budget_is_charged_as_without_promotion_and_a_runaway_loop_still_faults() {
    let on = build(true, INLINE_MAX, BUDGETS, &["counted", "spin", "runaway"]);
    let mut off = build(false, INLINE_MAX, BUDGETS, &["counted", "spin", "runaway"]);
    assert_eq!(on.compiled.budget, off.compiled.budget, "the hints");
    assert_eq!(on.compiled.inlined, off.compiled.inlined);
    assert_eq!(on.compiled.body_sizes, off.compiled.body_sizes);
    let mut on = on;
    for (f, trips) in [("counted", 17), ("spin", 33), ("counted", 0), ("spin", 1)] {
        let args = |h: &mut Harness| vec![Arg::Ref(h.make("mk_acc")), Arg::Int(trips)];
        let mut left = Vec::new();
        for h in [&mut on, &mut off] {
            let a = args(h);
            let call = h.prepare(f, &a);
            let mut io = h.new_io();
            io.budget = 1000;
            let out = h.run_prepared(&call, &mut io);
            left.push((out, io.budget, io.fault.code));
        }
        assert_eq!(left[0], left[1], "{f}({trips})");
        assert!(
            left[0].1 < 1000 || trips == 0,
            "{f}({trips}) charged nothing"
        );
    }
    // A loop with no end runs out of its budget at the same line and with the same state.
    let (mut a, mut b) = (None, None);
    for (h, slot) in [(&mut on, &mut a), (&mut off, &mut b)] {
        let o = h.make("mk_acc");
        let call = h.prepare("runaway", &[Arg::Ref(o.clone())]);
        let mut io = h.new_io();
        io.budget = 50;
        h.run_prepared(&call, &mut io);
        *slot = Some((io.fault.code, io.fault.line, io.fault.fn_id, contents(&o)));
    }
    assert_eq!(a, b);
    assert_ne!(a.unwrap().0, FAULT_NONE);
}

// ---- hook mode, the option, the hash ----

#[test]
fn hook_mode_never_promotes_and_the_option_is_in_the_hash() {
    let tsan = |promote: bool| {
        let setup = Setup {
            options: Options {
                tsan: true,
                promote,
                ..Options::default()
            },
            ..Setup::default()
        };
        Harness::build(&setup, KINDS, &KIND_ROOTS).expect("hook mode builds")
    };
    let (a, b) = (tsan(true), tsan(false));
    assert!(a.compiled.promoted.is_empty());
    // The same machine code (hook mode makes no tag, so the pass has nothing to do).
    let sizes = |h: &Harness| h.compiled.code.iter().map(|c| c.size).collect::<Vec<_>>();
    assert_eq!(sizes(&a), sizes(&b));
    // The options and their hash.
    assert!(Options::default().promote);
    let hash = |promote: bool| {
        Options {
            promote,
            ..Options::default()
        }
        .program_hash(b"pack", "0.1.0", b"")
        .expect("a hash")
    };
    assert_ne!(hash(true), hash(false));
    let record = Options::default().build_options().encode();
    assert_eq!(record[1] & 0x10, 0x10, "bit 4 of the flags");
    assert_eq!(
        Options {
            promote: false,
            ..Options::default()
        }
        .build_options()
        .encode()[1]
            & 0x10,
        0
    );
    // The pass does something to this program, in the default build, and the object is smaller
    // or equal in loads: the code differs.
    let on = build(true, INLINE_MAX, KINDS, &KIND_ROOTS);
    let off = build(false, INLINE_MAX, KINDS, &KIND_ROOTS);
    assert!(!on.compiled.promoted.is_empty());
    assert_ne!(sizes(&on), sizes(&off));
}

// ---- the pass on hand-built functions ----

/// The pass over Cranelift functions made here, with the tags the lowering gives: what it
/// promotes, what it leaves, that the result verifies and that no tag is left.
mod pass {
    /// A body emitter of the barrier tests.
    type Emit = fn(&mut FunctionBuilder, &Env);
    /// A body emitter that gives a value.
    type Emit2 = fn(&mut FunctionBuilder, &Env) -> Value;

    use cranelift_codegen::Context;
    use cranelift_codegen::ir::condcodes::IntCC;
    use cranelift_codegen::ir::types::{F64, I64};
    use cranelift_codegen::ir::{
        AbiParam, AliasRegionData, AtomicRmwOp, Block, Function, InstBuilder, MemFlagsData, Opcode,
        Signature, UserFuncName, Value,
    };
    use cranelift_codegen::isa::CallConv;
    use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
    use cranelift_module::Module;

    use super::super::harness::jit_module;
    use super::super::promote::{self, ELEM, LIST, PURE_CALL, SYNC, Stats};
    use colibri_check::types::TypeId;

    fn frontend() -> cranelift_codegen::isa::TargetFrontendConfig {
        jit_module().target_config()
    }

    /// The tag of field `idx` of class 1.
    fn field(idx: usize) -> u32 {
        promote::field_tag(TypeId(1), idx).expect("a tag")
    }

    fn tagged(b: &mut FunctionBuilder, id: u32) -> MemFlagsData {
        let region = b.func.dfg.alias_regions.insert(AliasRegionData {
            user_id: id,
            description: "test".into(),
        });
        MemFlagsData::trusted().with_alias_region(Some(region))
    }

    /// What the body of a loop can use.
    struct Env {
        /// The block the host passes first (the `IoBlock`).
        io: Value,
        /// Two class objects.
        o: Value,
        p: Value,
        /// The counter.
        i: Value,
        /// A function to call.
        callee: cranelift_codegen::ir::FuncRef,
    }

    /// A function `(io, o, p, n) -> f64` that runs `body` for `i` in `0..n` and returns the float
    /// `body` last gave (0.0 if none). The count is the one thing the loop's exit depends on.
    fn counted(body: impl FnOnce(&mut FunctionBuilder, &Env) -> Option<Value>) -> Context {
        let mut sig = Signature::new(CallConv::SystemV);
        for _ in 0..4 {
            sig.params.push(AbiParam::new(I64));
        }
        sig.returns.push(AbiParam::new(F64));
        let mut ctx = Context::new();
        ctx.func = Function::with_name_signature(UserFuncName::user(0, 0), sig.clone());
        let sigref = ctx.func.import_signature(sig);
        let callee = ctx
            .func
            .import_function(cranelift_codegen::ir::ExtFuncData {
                name: cranelift_codegen::ir::ExternalName::testcase("callee"),
                signature: sigref,
                colocated: false,
                patchable: false,
            });
        let mut fctx = FunctionBuilderContext::new();
        {
            let mut b = FunctionBuilder::new(&mut ctx.func, &mut fctx);
            let entry = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.switch_to_block(entry);
            let ps = b.block_params(entry).to_vec();
            let (head, bodyb, exit) = (b.create_block(), b.create_block(), b.create_block());
            b.append_block_param(head, I64);
            b.append_block_param(head, F64);
            b.append_block_param(exit, F64);
            let zero = b.ins().iconst(I64, 0);
            let fz = b.ins().f64const(0.0);
            b.ins().jump(head, &[zero.into(), fz.into()]);
            b.switch_to_block(head);
            let i = b.block_params(head)[0];
            let last = b.block_params(head)[1];
            let more = b.ins().icmp(IntCC::SignedLessThan, i, ps[3]);
            b.ins().brif(more, bodyb, &[], exit, &[last.into()]);
            b.switch_to_block(bodyb);
            let env = Env {
                io: ps[0],
                o: ps[1],
                p: ps[2],
                i,
                callee,
            };
            let got = body(&mut b, &env).unwrap_or(last);
            let next = b.ins().iadd_imm_s(i, 1);
            b.ins().jump(head, &[next.into(), got.into()]);
            b.switch_to_block(exit);
            let r = b.block_params(exit)[0];
            b.ins().return_(&[r]);
            b.seal_all_blocks();
            b.finalize(frontend());
        }
        ctx
    }

    /// Runs the pass; the function must verify afterwards and have no tag.
    fn promote(ctx: &mut Context) -> Stats {
        let module = jit_module();
        promote_for(ctx, module.isa())
    }

    /// [`promote`] for the target of `isa`.
    fn promote_for(ctx: &mut Context, isa: &dyn cranelift_codegen::isa::TargetIsa) -> Stats {
        let stats = promote::run(ctx, isa).expect("the pass runs");
        cranelift_codegen::verify_function(&ctx.func, isa)
            .unwrap_or_else(|e| panic!("{e}\n{}", ctx.func.display()));
        for b in ctx.func.layout.blocks() {
            for inst in ctx.func.layout.block_insts(b) {
                if let cranelift_codegen::ir::InstructionData::Load { flags, .. }
                | cranelift_codegen::ir::InstructionData::Store { flags, .. } =
                    &ctx.func.dfg.insts[inst]
                {
                    assert!(
                        ctx.func.dfg.mem_flags[*flags].alias_region().is_none(),
                        "a tag is left: {}",
                        ctx.func.display()
                    );
                }
            }
        }
        stats
    }

    fn count(ctx: &Context, op: Opcode) -> usize {
        ctx.func
            .layout
            .blocks()
            .flat_map(|b| ctx.func.layout.block_insts(b))
            .filter(|i| ctx.func.dfg.insts[*i].opcode() == op)
            .count()
    }

    /// The loads of the loop's blocks only (not the preheader's).
    fn loads_in_loops(ctx: &Context) -> usize {
        let mut cfg = cranelift_codegen::flowgraph::ControlFlowGraph::new();
        cfg.compute(&ctx.func);
        let dt = cranelift_codegen::dominator_tree::DominatorTree::with_function(&ctx.func, &cfg);
        let mut la = cranelift_codegen::loop_analysis::LoopAnalysis::new();
        la.compute(&ctx.func, &cfg, &dt);
        ctx.func
            .layout
            .blocks()
            .filter(|b| la.innermost_loop(*b).is_some())
            .flat_map(|b| ctx.func.layout.block_insts(b))
            .filter(|i| ctx.func.dfg.insts[*i].opcode() == Opcode::Load)
            .count()
    }

    #[test]
    fn a_field_read_and_written_in_a_loop_is_loaded_once_and_stored_where_it_was() {
        let mut ctx = counted(|b, e| {
            let fl = tagged(b, field(0));
            let v = b.ins().load(F64, fl, e.o, 8);
            let one = b.ins().f64const(1.0);
            let w = b.ins().fadd(v, one);
            b.ins().store(fl, w, e.o, 8);
            Some(w)
        });
        assert_eq!(count(&ctx, Opcode::Load), 1);
        let s = promote(&mut ctx);
        assert_eq!(
            s,
            Stats {
                loops: 1,
                fields: 1,
                loads: 1
            }
        );
        // One load (before the loop) and the store, in the loop, as before.
        assert_eq!(count(&ctx, Opcode::Load), 1);
        assert_eq!(loads_in_loops(&ctx), 0);
        assert_eq!(count(&ctx, Opcode::Store), 1);
    }

    #[test]
    fn two_objects_that_may_be_one_stop_the_promotion_of_the_field_both_touch() {
        let mut ctx = counted(|b, e| {
            let fl = tagged(b, field(0));
            let g = tagged(b, field(1));
            let v = b.ins().load(F64, fl, e.o, 8);
            let u = b.ins().load(F64, fl, e.p, 8);
            let w = b.ins().fadd(v, u);
            b.ins().store(fl, w, e.o, 8);
            // Field 1 only through `p`.
            let x = b.ins().load(F64, g, e.p, 16);
            let y = b.ins().fadd(x, w);
            b.ins().store(g, y, e.p, 16);
            Some(y)
        });
        let s = promote(&mut ctx);
        assert_eq!(
            s,
            Stats {
                loops: 1,
                fields: 1,
                loads: 1
            }
        );
        assert_eq!(loads_in_loops(&ctx), 2, "field 0 stays in memory");
    }

    #[test]
    fn one_base_with_two_offsets_or_types_is_not_promoted() {
        let mut ctx = counted(|b, e| {
            let fl = tagged(b, field(0));
            let v = b.ins().load(F64, fl, e.o, 8);
            let u = b.ins().load(F64, fl, e.o, 16);
            Some(b.ins().fadd(v, u))
        });
        assert_eq!(promote(&mut ctx), Stats::default());
        let mut ctx = counted(|b, e| {
            let fl = tagged(b, field(0));
            let v = b.ins().load(F64, fl, e.o, 8);
            let n = b.ins().load(I64, fl, e.o, 8);
            let m = b.ins().fcvt_from_sint(F64, n);
            Some(b.ins().fadd(v, m))
        });
        assert_eq!(promote(&mut ctx), Stats::default());
    }

    #[test]
    fn a_call_or_an_atomic_or_a_fence_in_the_loop_is_a_barrier() {
        let kinds: [(&str, Emit); 7] = [
            ("a call", |b, e| {
                b.ins().call(e.callee, &[e.io, e.o, e.p, e.i]);
            }),
            ("an indirect call", |b, e| {
                let sig = b.func.import_signature({
                    let mut s = Signature::new(CallConv::SystemV);
                    s.params.push(AbiParam::new(I64));
                    s
                });
                b.ins().call_indirect(sig, e.p, &[e.o]);
            }),
            ("an atomic load", |b, e| {
                let f = MemFlagsData::trusted();
                b.ins().atomic_load(I64, f, e.p);
            }),
            ("an atomic store", |b, e| {
                let f = MemFlagsData::trusted();
                b.ins().atomic_store(f, e.i, e.p);
            }),
            ("an atomic read-modify-write", |b, e| {
                let f = MemFlagsData::trusted();
                b.ins().atomic_rmw(I64, f, AtomicRmwOp::Add, e.p, e.i);
            }),
            ("a fence", |b, _| {
                b.ins().fence();
            }),
            ("a plain access of the synchronised types", |b, e| {
                let s = tagged(b, SYNC);
                b.ins().load(I64, s, e.p, 0);
            }),
        ];
        for (what, barrier) in kinds {
            let mut ctx = counted(|b, e| {
                let fl = tagged(b, field(0));
                let v = b.ins().load(F64, fl, e.o, 8);
                barrier(b, e);
                let one = b.ins().f64const(1.0);
                let w = b.ins().fadd(v, one);
                b.ins().store(fl, w, e.o, 8);
                Some(w)
            });
            let before = loads_in_loops(&ctx);
            assert_eq!(promote(&mut ctx), Stats::default(), "{what}");
            assert_eq!(
                loads_in_loops(&ctx),
                before,
                "{what}: the loads are where they were"
            );
        }
    }

    /// A loop that reads and writes field 0 of `o`, with a `call_indirect` of `callee` made by
    /// `make` (which gets the tagged or untagged load of the pointer) in the middle of it.
    fn indirect_call(make: impl FnOnce(&mut FunctionBuilder, &Env) -> Value) -> Context {
        indirect_call_of(F64, make)
    }

    /// [`indirect_call`] on a field of type `ty` (`F64` or `I64`); the call is always of an
    /// `f64 -> f64` function (an integer field goes through a conversion).
    fn indirect_call_of(
        ty: cranelift_codegen::ir::Type,
        make: impl FnOnce(&mut FunctionBuilder, &Env) -> Value,
    ) -> Context {
        indirect_call_sig(ty, &[F64], &[F64], make)
    }

    /// [`indirect_call_of`] with a call of the signature `params -> returns` (an argument of
    /// another type than the field's is the field's address).
    fn indirect_call_sig(
        ty: cranelift_codegen::ir::Type,
        params: &[cranelift_codegen::ir::Type],
        returns: &[cranelift_codegen::ir::Type],
        make: impl FnOnce(&mut FunctionBuilder, &Env) -> Value,
    ) -> Context {
        let (params, returns) = (params.to_vec(), returns.to_vec());
        counted(move |b, e| {
            let fl = tagged(b, field(0));
            let v = b.ins().load(ty, fl, e.o, 8);
            let callee = make(b, e);
            let sig = b.func.import_signature({
                let mut s = Signature::new(CallConv::SystemV);
                s.params.extend(params.iter().map(|t| AbiParam::new(*t)));
                s.returns.extend(returns.iter().map(|t| AbiParam::new(*t)));
                s
            });
            let x = if ty == F64 {
                v
            } else {
                b.ins().fcvt_from_sint(F64, v)
            };
            let args: Vec<Value> = params
                .iter()
                .map(|t| if *t == F64 { x } else { e.o })
                .collect();
            let call = b.ins().call_indirect(sig, callee, &args);
            let r = match b.inst_results(call).first().copied() {
                Some(r) if b.func.dfg.value_type(r) == F64 => r,
                Some(r) => b.ins().fcvt_from_sint(F64, r),
                None => x,
            };
            let w = if ty == F64 {
                b.ins().fadd(v, r)
            } else {
                let r = b.ins().fcvt_to_sint_sat(I64, r);
                b.ins().iadd(v, r)
            };
            b.ins().store(fl, w, e.o, 8);
            (ty == F64).then_some(w)
        })
    }

    fn pure_pointer(b: &mut FunctionBuilder, e: &Env) -> Value {
        let ro = tagged(b, PURE_CALL).with_readonly(true);
        b.ins().load(I64, ro, e.p, 0)
    }

    /// The ISA of a target the host is not (the pass only reads its triple and calling
    /// convention).
    fn isa_of(triple: &str) -> cranelift_codegen::isa::OwnedTargetIsa {
        use cranelift_codegen::settings::{self, Configurable};
        let mut shared = settings::builder();
        shared.set("opt_level", "speed").unwrap();
        cranelift_codegen::isa::lookup(triple.parse().expect("a triple"))
            .unwrap_or_else(|e| panic!("{triple}: {e}"))
            .finish(settings::Flags::new(shared))
            .unwrap_or_else(|e| panic!("{triple}: {e}"))
    }

    const ONE: Stats = Stats {
        loops: 1,
        fields: 1,
        loads: 1,
    };

    #[test]
    fn an_integer_field_is_promoted_across_a_pure_call_on_every_target() {
        for triple in [
            "x86_64-unknown-linux-gnu",
            "x86_64-pc-windows-msvc",
            "aarch64-unknown-linux-gnu",
        ] {
            let mut ctx = indirect_call_of(I64, pure_pointer);
            let isa = isa_of(triple);
            assert_eq!(promote_for(&mut ctx, &*isa), ONE, "{triple}");
            assert_eq!(count(&ctx, Opcode::CallIndirect), 1);
            assert_eq!(loads_in_loops(&ctx), 1, "{triple}: only the pointer");
        }
    }

    /// A float field across a pure call is promoted on Windows x64 (it stays in a callee-saved
    /// `xmm` register) and aarch64 (spilled, measured faster), and not on System V x86-64 (spilled,
    /// no gain): the decision comes from the ISA the function is compiled for, not the host.
    #[test]
    fn a_float_field_is_promoted_across_a_pure_call_only_on_the_targets_that_gain() {
        for (triple, promoted) in [
            ("x86_64-unknown-linux-gnu", false),
            ("x86_64-pc-windows-msvc", true),
            ("aarch64-unknown-linux-gnu", true),
            ("aarch64-apple-darwin", true),
        ] {
            let mut ctx = indirect_call(pure_pointer);
            let before = loads_in_loops(&ctx);
            let isa = isa_of(triple);
            let want = if promoted { ONE } else { Stats::default() };
            assert_eq!(promote_for(&mut ctx, &*isa), want, "{triple}");
            assert_eq!(
                loads_in_loops(&ctx),
                if promoted { 1 } else { before },
                "{triple}"
            );
        }
    }

    /// A loop of ten float fields and one integer field around a pure call: on a target that
    /// promotes floats across one at most `FLOATS_ACROSS_CALL` floats are promoted, plus the
    /// integer; with no pure call every field is.
    #[test]
    fn the_floats_promoted_across_a_pure_call_are_capped() {
        let build = |call: bool| {
            counted(|b, e| {
                let mut acc = b.ins().f64const(0.0);
                for k in 0..10 {
                    let fl = tagged(b, field(k));
                    let v = b.ins().load(F64, fl, e.o, 8 * (k as i32 + 1));
                    acc = b.ins().fadd(acc, v);
                    b.ins().store(fl, acc, e.o, 8 * (k as i32 + 1));
                }
                let n = tagged(b, field(20));
                let v = b.ins().load(I64, n, e.o, 200);
                let w = b.ins().iadd_imm_s(v, 1);
                b.ins().store(n, w, e.o, 200);
                if call {
                    let f = pure_pointer(b, e);
                    let sig = b.func.import_signature({
                        let mut s = Signature::new(CallConv::SystemV);
                        s.params.push(AbiParam::new(F64));
                        s.returns.push(AbiParam::new(F64));
                        s
                    });
                    let c = b.ins().call_indirect(sig, f, &[acc]);
                    return Some(b.inst_results(c)[0]);
                }
                Some(acc)
            })
        };
        let fields = |triple: &str, call: bool| {
            let mut ctx = build(call);
            promote_for(&mut ctx, &*isa_of(triple)).fields
        };
        let cap = promote::FLOATS_ACROSS_CALL as u32;
        assert_eq!(fields("aarch64-unknown-linux-gnu", true), cap + 1);
        assert_eq!(fields("x86_64-pc-windows-msvc", true), cap + 1);
        assert_eq!(fields("x86_64-unknown-linux-gnu", true), 1);
        for t in ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"] {
            assert_eq!(fields(t, false), 11, "{t}: no call, no cap");
        }
    }

    #[test]
    fn a_call_indirect_that_is_not_through_a_pure_tagged_load_is_a_barrier() {
        let cases: [(&str, Emit2); 6] = [
            ("an untagged load", |b, e| {
                let ro = MemFlagsData::trusted().with_readonly(true);
                b.ins().load(I64, ro, e.p, 0)
            }),
            ("a load tagged as a field", |b, e| {
                let f = tagged(b, field(4));
                b.ins().load(I64, f, e.p, 0)
            }),
            ("a load tagged as a synchronised cell", |b, e| {
                let f = tagged(b, SYNC);
                b.ins().load(I64, f, e.p, 0)
            }),
            ("a pointer that is not a load", |_, e| e.p),
            ("a tagged pointer that went through arithmetic", |b, e| {
                let ro = tagged(b, PURE_CALL).with_readonly(true);
                let p = b.ins().load(I64, ro, e.p, 0);
                b.ins().iadd_imm_s(p, 0)
            }),
            ("a tagged load of a parameter pointer, not used", |b, e| {
                let ro = tagged(b, PURE_CALL).with_readonly(true);
                b.ins().load(I64, ro, e.p, 0);
                e.p
            }),
        ];
        for (what, callee) in cases {
            let mut ctx = indirect_call(callee);
            let before = loads_in_loops(&ctx);
            assert_eq!(promote(&mut ctx), Stats::default(), "{what}");
            assert_eq!(loads_in_loops(&ctx), before, "{what}: the loads stay");
        }
    }

    /// The pointer of the call is tagged pure, but the function it calls takes or gives
    /// something that is not a float (an address, the `IoBlock`, an integer): a barrier. Only a
    /// function of floats to floats is exempt, whatever the tag says.
    #[test]
    fn a_pure_tagged_call_of_a_function_that_is_not_floats_to_floats_is_a_barrier() {
        // Windows x64, where a float field is promoted across a pure call too.
        let isa = isa_of("x86_64-pc-windows-msvc");
        for (what, params, returns) in [
            ("an address and a float in", &[I64, F64][..], &[F64][..]),
            ("only an address in", &[I64][..], &[F64][..]),
            ("an integer out", &[F64][..], &[I64][..]),
            ("nothing out", &[F64][..], &[][..]),
            ("two out", &[F64][..], &[F64, F64][..]),
        ] {
            for ty in [F64, I64] {
                let mut ctx = indirect_call_sig(ty, params, returns, pure_pointer);
                let before = loads_in_loops(&ctx);
                assert_eq!(
                    promote_for(&mut ctx, &*isa),
                    Stats::default(),
                    "{what}, field {ty}"
                );
                assert_eq!(loads_in_loops(&ctx), before, "{what}: the loads stay");
            }
        }
        // The control: the same loops with an `f64 -> f64` or `(f64, f64) -> f64` call are
        // promoted.
        for params in [&[F64][..], &[F64, F64][..]] {
            for ty in [F64, I64] {
                let mut ctx = indirect_call_sig(ty, params, &[F64], pure_pointer);
                assert_eq!(promote_for(&mut ctx, &*isa), ONE, "{params:?}, field {ty}");
            }
        }
    }

    #[test]
    fn a_pure_call_does_not_hide_another_barrier_in_the_loop() {
        let others: [(&str, Emit); 4] = [
            ("a call", |b, e| {
                b.ins().call(e.callee, &[e.io, e.o, e.p, e.i]);
            }),
            ("an atomic", |b, e| {
                b.ins().atomic_load(I64, MemFlagsData::trusted(), e.p);
            }),
            ("an untagged indirect call", |b, e| {
                let sig = b.func.import_signature({
                    let mut s = Signature::new(CallConv::SystemV);
                    s.params.push(AbiParam::new(I64));
                    s
                });
                b.ins().call_indirect(sig, e.p, &[e.o]);
            }),
            ("a store through anything but the block", |b, e| {
                b.ins().store(MemFlagsData::trusted(), e.i, e.p, 0);
            }),
        ];
        for (what, other) in others {
            let mut ctx = counted(|b, e| {
                let fl = tagged(b, field(0));
                let v = b.ins().load(F64, fl, e.o, 8);
                let ro = tagged(b, PURE_CALL).with_readonly(true);
                let f = b.ins().load(I64, ro, e.p, 0);
                let sig = b.func.import_signature({
                    let mut s = Signature::new(CallConv::SystemV);
                    s.params.push(AbiParam::new(F64));
                    s.returns.push(AbiParam::new(F64));
                    s
                });
                let call = b.ins().call_indirect(sig, f, &[v]);
                let r = b.inst_results(call)[0];
                other(b, e);
                let w = b.ins().fadd(v, r);
                b.ins().store(fl, w, e.o, 8);
                Some(w)
            });
            assert_eq!(promote(&mut ctx), Stats::default(), "{what}");
        }
    }

    #[test]
    fn a_store_that_cannot_be_a_field_is_no_barrier_and_any_other_store_is() {
        // The elements of a buffer, the cells of a list, and the `IoBlock`: not fields.
        let free: [(&str, Emit); 3] = [
            ("a buffer element", |b, e| {
                let f = tagged(b, ELEM);
                b.ins().store(f, e.i, e.p, 0);
            }),
            ("a list cell", |b, e| {
                let f = tagged(b, LIST);
                b.ins().store(f, e.i, e.p, 0);
            }),
            ("the block", |b, e| {
                b.ins().store(MemFlagsData::trusted(), e.i, e.io, 192);
            }),
        ];
        for (what, store) in free {
            let mut ctx = counted(|b, e| {
                let fl = tagged(b, field(0));
                let v = b.ins().load(F64, fl, e.o, 8);
                store(b, e);
                Some(v)
            });
            assert_eq!(promote(&mut ctx).fields, 1, "{what}");
        }
        // An untagged store through anything but the block: it may be anything.
        let mut ctx = counted(|b, e| {
            let fl = tagged(b, field(0));
            let v = b.ins().load(F64, fl, e.o, 8);
            b.ins().store(MemFlagsData::trusted(), e.i, e.p, 0);
            Some(v)
        });
        assert_eq!(promote(&mut ctx), Stats::default());
        // A store of another tag than a field's, a field of the same class that is another one.
        let mut ctx = counted(|b, e| {
            let fl = tagged(b, field(0));
            let other = tagged(b, field(3));
            let v = b.ins().load(F64, fl, e.o, 8);
            b.ins().store(other, v, e.p, 32);
            Some(v)
        });
        assert_eq!(promote(&mut ctx).fields, 1);
    }

    #[test]
    fn a_base_that_is_a_reference_field_nobody_writes_is_the_same_object_each_time() {
        // `o.child.x`: the child is loaded from a field in the loop, and that field is not
        // stored, so the child is the same object on every iteration.
        let mut ctx = counted(|b, e| {
            let child = tagged(b, field(5));
            let x = tagged(b, field(0));
            let c = b.ins().load(I64, child, e.o, 24);
            let v = b.ins().load(F64, x, c, 8);
            let one = b.ins().f64const(1.0);
            let w = b.ins().fadd(v, one);
            let c2 = b.ins().load(I64, child, e.o, 24);
            b.ins().store(x, w, c2, 8);
            Some(w)
        });
        let s = promote(&mut ctx);
        // The child field and `x`.
        assert_eq!(s.fields, 2, "{}", ctx.func.display());
        assert_eq!(loads_in_loops(&ctx), 0);
        // Written in the loop: not the same object any more.
        let mut ctx = counted(|b, e| {
            let child = tagged(b, field(5));
            let x = tagged(b, field(0));
            let c = b.ins().load(I64, child, e.o, 24);
            let v = b.ins().load(F64, x, c, 8);
            b.ins().store(child, e.p, e.o, 24);
            Some(v)
        });
        let s = promote(&mut ctx);
        // The field itself is loaded and stored at one place, so it is carried; what it points
        // at is not the same object each time, so `x` stays in memory.
        assert_eq!(s.fields, 1, "{}", ctx.func.display());
        assert_eq!(loads_in_loops(&ctx), 1, "{}", ctx.func.display());
    }

    #[test]
    fn a_base_computed_in_the_loop_is_not_invariant() {
        let mut ctx = counted(|b, e| {
            let fl = tagged(b, field(0));
            let off = b.ins().imul_imm_s(e.i, 8);
            let a = b.ins().iadd(e.o, off);
            let v = b.ins().load(F64, fl, a, 8);
            b.ins().store(fl, v, a, 8);
            Some(v)
        });
        assert_eq!(promote(&mut ctx), Stats::default());
    }

    #[test]
    fn an_exit_in_the_middle_of_a_loop_and_a_diamond_verify_and_promote() {
        // loop { if x < 0 { return } ; if c { o.a += 1 } else { o.a += 2 } ; o.b = o.a }
        let mut sig = Signature::new(CallConv::SystemV);
        for _ in 0..4 {
            sig.params.push(AbiParam::new(I64));
        }
        sig.returns.push(AbiParam::new(F64));
        let mut ctx = Context::new();
        ctx.func = Function::with_name_signature(UserFuncName::user(0, 1), sig);
        let mut fctx = FunctionBuilderContext::new();
        {
            let mut b = FunctionBuilder::new(&mut ctx.func, &mut fctx);
            let entry = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.switch_to_block(entry);
            let ps = b.block_params(entry).to_vec();
            let blocks: Vec<Block> = (0..7).map(|_| b.create_block()).collect();
            let [head, left, right, join, early, out, spare] = blocks[..] else {
                unreachable!()
            };
            let _ = spare;
            b.ins().jump(head, &[]);
            b.switch_to_block(head);
            let fa = tagged(&mut b, field(0));
            let fb = tagged(&mut b, field(1));
            let one = b.ins().f64const(1.0);
            let a = b.ins().load(F64, fa, ps[1], 8);
            let zero = b.ins().f64const(0.0);
            let neg = b
                .ins()
                .fcmp(cranelift_codegen::ir::condcodes::FloatCC::LessThan, a, zero);
            b.ins().brif(neg, early, &[], left, &[]);
            b.switch_to_block(left);
            let c = b.ins().icmp_imm_s(IntCC::Equal, ps[3], 0);
            b.ins().brif(c, right, &[], join, &[]);
            b.switch_to_block(right);
            let a1 = b.ins().load(F64, fa, ps[1], 8);
            let s = b.ins().fadd(a1, one);
            b.ins().store(fa, s, ps[1], 8);
            b.ins().jump(join, &[]);
            b.switch_to_block(join);
            let a2 = b.ins().load(F64, fa, ps[1], 8);
            b.ins().store(fb, a2, ps[1], 16);
            let more = b
                .ins()
                .fcmp(cranelift_codegen::ir::condcodes::FloatCC::LessThan, a2, one);
            b.ins().brif(more, head, &[], out, &[]);
            b.switch_to_block(early);
            let r = b.ins().f64const(-1.0);
            b.ins().return_(&[r]);
            b.switch_to_block(out);
            let r = b.ins().load(F64, fb, ps[1], 16);
            b.ins().return_(&[r]);
            b.switch_to_block(spare);
            b.ins()
                .trap(cranelift_codegen::ir::TrapCode::unwrap_user(1));
            b.seal_all_blocks();
            b.finalize(frontend());
        }
        let s = promote(&mut ctx);
        // Field 0 (read at the head, read and written in the right arm, read at the join).
        // Field 1 is written in the loop and read after it: only written in it, so not promoted.
        assert_eq!(
            s,
            Stats {
                loops: 1,
                fields: 1,
                loads: 3
            },
            "{}",
            ctx.func.display()
        );
        // Both stores are where they were.
        assert_eq!(count(&ctx, Opcode::Store), 2);
    }

    #[test]
    fn a_loop_whose_header_is_reached_from_two_places_gets_one_preheader() {
        // if c { jump head } else { jump head }: two entries from outside.
        let mut sig = Signature::new(CallConv::SystemV);
        for _ in 0..4 {
            sig.params.push(AbiParam::new(I64));
        }
        sig.returns.push(AbiParam::new(F64));
        let mut ctx = Context::new();
        ctx.func = Function::with_name_signature(UserFuncName::user(0, 2), sig);
        let mut fctx = FunctionBuilderContext::new();
        {
            let mut b = FunctionBuilder::new(&mut ctx.func, &mut fctx);
            let entry = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.switch_to_block(entry);
            let ps = b.block_params(entry).to_vec();
            let (l, r, head, out) = (
                b.create_block(),
                b.create_block(),
                b.create_block(),
                b.create_block(),
            );
            b.append_block_param(head, I64);
            let c = b.ins().icmp_imm_s(IntCC::Equal, ps[3], 0);
            b.ins().brif(c, l, &[], r, &[]);
            b.switch_to_block(l);
            let z = b.ins().iconst(I64, 0);
            b.ins().jump(head, &[z.into()]);
            b.switch_to_block(r);
            let k = b.ins().iconst(I64, 5);
            b.ins().jump(head, &[k.into()]);
            b.switch_to_block(head);
            let i = b.block_params(head)[0];
            let fl = tagged(&mut b, field(0));
            let v = b.ins().load(F64, fl, ps[1], 8);
            let one = b.ins().f64const(1.0);
            let w = b.ins().fadd(v, one);
            b.ins().store(fl, w, ps[1], 8);
            let n = b.ins().iadd_imm_s(i, 1);
            let more = b.ins().icmp(IntCC::SignedLessThan, n, ps[3]);
            b.ins().brif(more, head, &[n.into()], out, &[]);
            b.switch_to_block(out);
            let r = b.ins().f64const(0.0);
            b.ins().return_(&[r]);
            b.seal_all_blocks();
            b.finalize(frontend());
        }
        let before = ctx.func.layout.blocks().count();
        let s = promote(&mut ctx);
        assert_eq!(
            s,
            Stats {
                loops: 1,
                fields: 1,
                loads: 1
            }
        );
        assert_eq!(
            ctx.func.layout.blocks().count(),
            before + 1,
            "one preheader"
        );
        assert_eq!(loads_in_loops(&ctx), 0);
    }
}
