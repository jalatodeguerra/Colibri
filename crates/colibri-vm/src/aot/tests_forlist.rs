//! Row 9, part 2 (design 7.3): `for x in list` in compiled code, against the interpreter. The loop
//! holds the list's guard for its whole duration (one iteration count up on entry, down on every
//! way out), so a write to the list from the body is the held-list fault, as the interpreter's
//! guarded write is a panic; a trip pays one step of the budget at the item, as the interpreter's
//! `ForListNext` does (the back edge of this loop is a plain jump: it pays nothing).

use colibri_core::value::Value as CoValue;
use colibri_rt_abi::{FAULT_BUDGET, FAULT_FROZEN_WRITE, FAULT_HELD_LIST, FAULT_NONE, IoBlock};

use super::Options;
use super::tests::{Arg, Harness, Observed, Outcome, Setup, contents};

pub(super) const SRC: &str = r#"
interface Weigh { fn weight(self) -> int }
class Cell { v: int, w: float }
class Heavy { v: int }
impl Weigh for Cell { fn weight(self) -> int => self.v }
impl Weigh for Heavy { fn weight(self) -> int => self.v * 100 }
class Bag { xs: List[int], fs: List[float], bs: List[bool], n: int, f: float }
fn ints() -> List[int] { return [4, 5, 6, 7, 8, 9] }
fn floats() -> List[float] { return [1.5, -2.0, 0.25, 8.0] }
fn flags() -> List[bool] { return [true, false, true, true] }
fn nothing() -> List[int] { return [] }
fn cells() -> List[Cell] { return [Cell { v: 1, w: 0.5 }, Cell { v: 2, w: 1.5 }, Cell { v: 3, w: 2.5 }] }
fn weighs() -> List[Weigh] { return [Cell { v: 1, w: 0.5 }, Heavy { v: 2 }, Cell { v: 3, w: 2.5 }] }
fn make_bag() -> Bag {
    return Bag { xs: [1, 2, 3, 4, 5], fs: [1.5, -2.0, 0.25], bs: [true, false, true], n: 0, f: 0.0 }
}

fn sum_ints(xs: List[int]) -> int {
    let mut a = 0
    for x in xs { a += x }
    return a
}
fn sum_floats(xs: List[float]) -> float {
    let mut a = 0.0
    for x in xs { a += x * 0.5 }
    return a
}
fn count_true(xs: List[bool]) -> int {
    let mut a = 0
    for b in xs { if b { a += 1 } }
    return a
}
fn sum_cells(xs: List[Cell]) -> float {
    let mut a = 0.0
    for c in xs { a += c.w * float(c.v) }
    return a
}
// The elements are objects: a write to an element is not a write to the list.
fn bump_cells(xs: List[Cell], k: int) -> int {
    let mut a = 0
    for c in xs {
        c.v = c.v + k
        a += c.v
    }
    return a
}
fn total_weight(xs: List[Weigh]) -> int {
    let mut a = 0
    for t in xs { a += t.weight() }
    return a
}
fn from_fields(b: Bag) -> int {
    for x in b.xs { b.n += x }
    for f in b.fs { b.f += f }
    for t in b.bs { if t { b.n += 100 } }
    return b.n
}
fn first_over(xs: List[int], k: int) -> int {
    for x in xs { if x > k { return x * 10 } }
    return -1
}
fn until(xs: List[int], k: int) -> int {
    let mut a = 0
    for x in xs {
        if x % 2 == 0 { continue }
        if x > k { break }
        a += x
    }
    return a
}
fn nested(xs: List[int], ys: List[int]) -> int {
    let mut a = 0
    for x in xs {
        for y in ys { a += x * y }
    }
    return a
}
// One list held twice at once: the count goes to two and comes back.
fn nested_same(xs: List[int]) -> int {
    let mut a = 0
    for x in xs {
        for y in xs { a += x * y }
    }
    return a
}
fn nested_break(xs: List[int], ys: List[int], k: int) -> int {
    let mut a = 0
    for x in xs {
        for y in ys {
            if y > k { break }
            a += x + y
        }
        if x > k { return a }
    }
    return a
}
fn in_a_while(xs: List[int], trips: int) -> int {
    let mut a = 0
    let mut i = 0
    while i < trips {
        for x in xs { a += x }
        i += 1
    }
    return a
}
fn after_the_loop(xs: List[int]) -> int {
    let mut a = 0
    for x in xs { a += x }
    xs[0] = a
    return xs[0]
}
fn write_in_the_body(xs: List[int]) {
    for x in xs { xs[0] = x }
}
fn poke(xs: List[int], k: int) { xs[1] = k }
fn write_in_a_callee(xs: List[int]) {
    for x in xs { poke(xs, x) }
}
fn write_after_two_trips(xs: List[int]) -> int {
    let mut a = 0
    for x in xs {
        a += 1
        if a == 3 { xs[0] = x }
    }
    return a
}
fn overflows(xs: List[int]) -> int {
    let mut a = 1
    for x in xs { a = a * x * 1000000000 }
    return a
}
fn divides(xs: List[int], k: int) -> int {
    let mut a = 0
    for x in xs { a += 100 / (k - x) }
    return a
}
"#;

pub(super) const ROOTS: [&str; 20] = [
    "sum_ints",
    "sum_floats",
    "count_true",
    "sum_cells",
    "bump_cells",
    "total_weight",
    "from_fields",
    "first_over",
    "until",
    "nested",
    "nested_same",
    "nested_break",
    "in_a_while",
    "after_the_loop",
    "write_in_the_body",
    "write_in_a_callee",
    "write_after_two_trips",
    "overflows",
    "divides",
    "poke",
];

fn guards(v: &CoValue) -> (u32, u32) {
    let CoValue::List(l) = v else {
        panic!("a list")
    };
    l.guard().words()
}

/// Runs `name` on a fresh list from `maker` in both tiers, checks outcome and contents, and
/// returns the outcome and the two lists (interpreter's, compiled).
fn both(h: &mut Harness, maker: &str, name: &str, rest: &[Arg]) -> (Outcome, CoValue, CoValue) {
    let (a, b) = (h.make(maker), h.make(maker));
    let got = h.check_state(name, &Arg::Ref(a.clone()), &Arg::Ref(b.clone()), rest);
    (got, a, b)
}

#[test]
fn a_loop_over_a_list_gives_the_interpreters_results_and_lets_go_of_the_list() {
    let mut h = Harness::new(SRC, &ROOTS);
    for (maker, name) in [
        ("ints", "sum_ints"),
        ("nothing", "sum_ints"),
        ("floats", "sum_floats"),
        ("flags", "count_true"),
        ("cells", "sum_cells"),
        ("weighs", "total_weight"),
    ] {
        let (out, a, b) = both(&mut h, maker, name, &[]);
        assert!(!matches!(out, Outcome::Fault(_)), "{name}: {out:?}");
        assert_eq!(guards(&a), (0, 0), "{name}");
        assert_eq!(guards(&b), (0, 0), "{name}: compiled code let go");
    }
    let (out, _, b) = both(&mut h, "ints", "sum_ints", &[]);
    assert_eq!(out, Outcome::Int(39));
    assert_eq!(contents(&b), [4, 5, 6, 7, 8, 9]);
    // Elements that are objects are written through the loop.
    for k in [0, 1, -3] {
        let (out, a, b) = both(&mut h, "cells", "bump_cells", &[Arg::Int(k)]);
        assert!(!matches!(out, Outcome::Fault(_)));
        assert_eq!(guards(&a), (0, 0));
        assert_eq!(guards(&b), (0, 0));
    }
    // The lists of an object's fields.
    let (a, b) = (h.make("make_bag"), h.make("make_bag"));
    let out = h.check_state(
        "from_fields",
        &Arg::Ref(a.clone()),
        &Arg::Ref(b.clone()),
        &[],
    );
    assert_eq!(out, Outcome::Int(15 + 200));
}

#[test]
fn break_continue_return_and_nesting_let_go_of_every_hold() {
    let mut h = Harness::new(SRC, &ROOTS);
    for k in [-1, 0, 4, 5, 6, 8, 9, 100] {
        let (out, a, b) = both(&mut h, "ints", "first_over", &[Arg::Int(k)]);
        assert!(!matches!(out, Outcome::Fault(_)));
        assert_eq!((guards(&a), guards(&b)), ((0, 0), (0, 0)), "first_over {k}");
        let (_, a, b) = both(&mut h, "ints", "until", &[Arg::Int(k)]);
        assert_eq!((guards(&a), guards(&b)), ((0, 0), (0, 0)), "until {k}");
    }
    for (xm, ym) in [("ints", "ints"), ("nothing", "ints"), ("ints", "nothing")] {
        let (xa, xb) = (h.make(xm), h.make(xm));
        let (ya, yb) = (h.make(ym), h.make(ym));
        let want = h.interpret("nested", &[Arg::Ref(xa.clone()), Arg::Ref(ya.clone())]);
        let (got, _) = h.run_compiled("nested", &[Arg::Ref(xb.clone()), Arg::Ref(yb.clone())]);
        assert_eq!(got, want, "nested {xm} {ym}");
        for l in [&xa, &xb, &ya, &yb] {
            assert_eq!(guards(l), (0, 0));
        }
    }
    let (out, a, b) = both(&mut h, "ints", "nested_same", &[]);
    assert_eq!(out, Outcome::Int(39 * 39));
    assert_eq!((guards(&a), guards(&b)), ((0, 0), (0, 0)));
    for k in [-1, 0, 4, 6, 7, 20] {
        let (xa, xb) = (h.make("ints"), h.make("ints"));
        let (ya, yb) = (h.make("ints"), h.make("ints"));
        let args =
            |x: &CoValue, y: &CoValue| [Arg::Ref(x.clone()), Arg::Ref(y.clone()), Arg::Int(k)];
        let want = h.interpret("nested_break", &args(&xa, &ya));
        let (got, _) = h.run_compiled("nested_break", &args(&xb, &yb));
        assert_eq!(got, want, "nested_break {k}");
        for l in [&xa, &xb, &ya, &yb] {
            assert_eq!(guards(l), (0, 0), "nested_break {k}");
        }
    }
    for n in [0, 1, 3] {
        let (_, a, b) = both(&mut h, "ints", "in_a_while", &[Arg::Int(n)]);
        assert_eq!((guards(&a), guards(&b)), ((0, 0), (0, 0)));
    }
    // After the loop the list is writable again.
    let (out, a, b) = both(&mut h, "ints", "after_the_loop", &[]);
    assert_eq!(out, Outcome::Int(39));
    assert_eq!((guards(&a), guards(&b)), ((0, 0), (0, 0)));
}

/// A write to the list from the body (or from a callee of it) is the `HELD_LIST` fault of the
/// line of the write in both tiers, after the trips before it; the empty list never enters the
/// body. A fault leaves the hold set in compiled code (the activation restores the words, see
/// `Activation::restore_guards`), and the interpreter's landing pad lets go.
#[test]
fn a_write_to_a_list_that_is_iterated_is_the_held_list_fault() {
    let mut h = Harness::new(SRC, &ROOTS);
    for name in [
        "write_in_the_body",
        "write_in_a_callee",
        "write_after_two_trips",
    ] {
        let (out, a, b) = both(&mut h, "ints", name, &[]);
        assert!(
            matches!(out, Outcome::Fault(ref f) if f.code == FAULT_HELD_LIST),
            "{name}: {out:?}"
        );
        assert_eq!(guards(&a), (0, 0), "{name}: the interpreter let go");
        assert_eq!(guards(&b), (1, 0), "{name}: compiled code left the hold");
        let CoValue::List(l) = &b else { panic!() };
        l.guard().restore_words((0, 0));
    }
    // Nothing to iterate: nothing to hold against.
    for name in [
        "write_in_the_body",
        "write_in_a_callee",
        "write_after_two_trips",
    ] {
        let (out, _, b) = both(&mut h, "nothing", name, &[]);
        assert!(!matches!(out, Outcome::Fault(_)), "{name}: {out:?}");
        assert_eq!(guards(&b), (0, 0));
    }
    // The trips before the fault ran: `write_after_two_trips` faults on its third.
    let (_, _, b) = both(&mut h, "ints", "write_after_two_trips", &[]);
    assert_eq!(contents(&b), [4, 5, 6, 7, 8, 9]);
}

/// A fault of the program inside the loop (the arithmetic's) is the same fault in both, and the
/// compiled one leaves the hold for the activation to undo.
#[test]
fn a_fault_in_the_body_is_the_interpreters_and_leaves_the_hold_to_the_activation() {
    let mut h = Harness::new(SRC, &ROOTS);
    let (out, a, b) = both(&mut h, "ints", "overflows", &[]);
    assert!(matches!(out, Outcome::Fault(_)), "{out:?}");
    assert_eq!((guards(&a), guards(&b)), ((0, 0), (1, 0)));
    for k in [3, 6, 20] {
        let (out, _, b) = both(&mut h, "ints", "divides", &[Arg::Int(k)]);
        let held = guards(&b);
        let faulted = matches!(out, Outcome::Fault(_));
        assert_eq!(faulted, (4..=9).contains(&k) || k == 6, "k = {k}: {out:?}");
        assert_eq!(held, if faulted { (1, 0) } else { (0, 0) }, "k = {k}");
    }
}

/// A frozen list (a `const`, the copy of a `Shared`) may be iterated: the frozen bit stays, the
/// count goes up and down, and a write from the body is the frozen-write fault, as the
/// interpreter's guard says frozen first.
#[test]
fn a_frozen_list_is_iterated_and_stays_frozen() {
    let mut h = Harness::new(SRC, &ROOTS);
    let (a, b) = (h.make("ints"), h.make("ints"));
    let (CoValue::List(la), CoValue::List(lb)) = (&a, &b) else {
        panic!()
    };
    la.freeze();
    lb.freeze();
    let before = guards(&b);
    assert_eq!(before.0 & 0x8000_0000, 0x8000_0000);
    let out = h.check_state("sum_ints", &Arg::Ref(a.clone()), &Arg::Ref(b.clone()), &[]);
    assert_eq!(out, Outcome::Int(39));
    assert_eq!((guards(&a), guards(&b)), (before, before));
    assert!(lb.guard().is_frozen());
    let out = h.check_state(
        "write_in_the_body",
        &Arg::Ref(a.clone()),
        &Arg::Ref(b.clone()),
        &[],
    );
    assert!(
        matches!(out, Outcome::Fault(ref f) if f.code == FAULT_FROZEN_WRITE),
        "{out:?}"
    );
    assert_eq!(guards(&b).0, before.0 + 1);
    assert!(lb.guard().is_frozen());
}

// ---- the budget ----

fn run_with(h: &Harness, name: &str, args: &[Arg], budget: i64) -> (Outcome, IoBlock) {
    let call = h.prepare(name, args);
    let mut io = h.new_io();
    io.budget = budget;
    let out = h.run_prepared(&call, &mut io);
    let out = if io.fault.code == FAULT_NONE {
        out
    } else {
        Outcome::Fault(Observed {
            code: io.fault.code,
            function: h.program.fns[io.fault.fn_id as usize].name.clone(),
            line: io.fault.line,
        })
    };
    (out, io)
}

/// A trip costs one step, at the item (the interpreter's `ForListNext`; the back edge is a plain
/// jump); finding the list used up costs none. A budget one short of `len` is the budget fault on
/// the line of the `for`, with the trips before it done and the hold left (a fault).
#[test]
fn a_trip_pays_one_step_at_the_item() {
    let mut h = Harness::new(SRC, &ROOTS);
    let line = SRC
        .lines()
        .position(|l| l.starts_with("fn sum_ints"))
        .expect("the function") as u32
        + 3;
    for maker in ["nothing", "ints", "floats"] {
        let name = if maker == "floats" {
            "sum_floats"
        } else {
            "sum_ints"
        };
        let l = h.make(maker);
        let CoValue::List(list) = &l else { panic!() };
        let n = list.len() as i64;
        let other = h.make(maker);
        let want = h.interpret(name, &[Arg::Ref(other)]);
        let (out, io) = run_with(&h, name, &[Arg::Ref(l.clone())], n);
        assert_eq!((out, io.budget), (want.clone(), 0), "{maker}");
        let (out, io) = run_with(&h, name, &[Arg::Ref(l.clone())], n + 7);
        assert_eq!((out, io.budget), (want, 7), "{maker}");
        assert_eq!(guards(&l), (0, 0));
        if n > 0 {
            for short in [1, 2] {
                let (out, io) = run_with(&h, name, &[Arg::Ref(l.clone())], n - short);
                if name == "sum_ints" {
                    assert!(
                        matches!(&out, Outcome::Fault(o)
                            if o.code == FAULT_BUDGET && o.function == name && o.line == line),
                        "{maker} short by {short}: {out:?}"
                    );
                } else {
                    assert!(matches!(out, Outcome::Fault(ref o) if o.code == FAULT_BUDGET));
                }
                // The charges that were paid are spent; the one that failed took nothing.
                assert_eq!(io.budget, 0, "{maker} short by {short}");
                list.guard().restore_words((0, 0));
            }
        }
    }
}

/// The budget hint counts the loop: its back edge is a plain jump, which the estimate takes as a
/// loop like any other, and the length of a list is not known at build time, so it runs the
/// policy's `unknown_trip` (a hint that left it out would fault a correct call on a long list).
#[test]
fn the_hint_counts_a_loop_over_a_list_as_one_of_unknown_length() {
    use super::BudgetPolicy;
    let setup = Setup {
        options: Options {
            budget_policy: BudgetPolicy {
                safety: 1,
                unknown_trip: 10,
                ..BudgetPolicy::default()
            },
            ..Options::default()
        },
        ..Setup::default()
    };
    let h = Harness::build(&setup, SRC, &ROOTS).expect("compiles");
    let unknown = 10;
    let hint = |n: &str| h.compiled.budget[&h.fn_id(n)];
    for name in ["sum_ints", "sum_floats", "first_over"] {
        let x = hint(name);
        assert_eq!(
            (x.base, x.per_frame, x.per_event),
            (unknown, 0, 0),
            "{name}"
        );
    }
    // One loop inside the other: each trip of the outer one pays for a whole inner one.
    let x = hint("nested");
    assert_eq!(x.base, unknown * (1 + unknown));
}

/// A list that is a module `const` written as a literal has the length of the literal, known at
/// build time: the hint of a loop over it counts that many trips, not `unknown_trip`. Any other
/// list (a parameter, a `const` made by a call, a field) keeps the policy's number.
#[test]
fn the_hint_of_a_loop_over_a_const_list_counts_its_length() {
    use super::BudgetPolicy;
    const SRC: &str = r#"
const TABLE = [1, 2, 3]
const ALIAS = TABLE
const WIDE = [0.5, 0.25, 0.125, 0.0625, 0.5]
fn made() -> List[int] { return [1, 2] }
const MADE = made()
fn over_table() -> int {
    let mut a = 0
    for x in TABLE { a += x }
    return a
}
fn over_alias() -> int {
    let mut a = 0
    for x in ALIAS { a += x }
    return a
}
fn over_wide() -> float {
    let mut a = 0.0
    for x in WIDE { a += x }
    return a
}
fn over_made() -> int {
    let mut a = 0
    for x in MADE { a += x }
    return a
}
fn over_param(xs: List[int]) -> int {
    let mut a = 0
    for x in xs { a += x }
    return a
}
fn nested() -> int {
    let mut a = 0
    for x in TABLE {
        for y in TABLE { a += x * y }
    }
    return a
}
fn two() -> int { return over_table() + over_alias() }
"#;
    let setup = Setup {
        options: Options {
            budget_policy: BudgetPolicy {
                safety: 1,
                unknown_trip: 10,
                ..BudgetPolicy::default()
            },
            ..Options::default()
        },
        ..Setup::default()
    };
    let roots = [
        "over_table",
        "over_alias",
        "over_wide",
        "over_made",
        "over_param",
        "nested",
        "two",
    ];
    let h = Harness::build(&setup, SRC, &roots).expect("compiles");
    let base = |n: &str| {
        let x = h.compiled.budget[&h.fn_id(n)];
        assert_eq!((x.per_frame, x.per_event), (0, 0), "{n}");
        x.base
    };
    assert_eq!(base("over_table"), 3);
    assert_eq!(base("over_alias"), 3);
    assert_eq!(base("over_wide"), 5);
    assert_eq!(base("over_made"), 10);
    assert_eq!(base("over_param"), 10);
    assert_eq!(base("nested"), 3 * (1 + 3));
    assert_eq!(base("two"), 6);
}

/// The loop's charge follows the build option: with the budget off a trip costs nothing and the
/// block is not touched.
#[test]
fn without_the_budget_a_trip_costs_nothing() {
    let setup = Setup {
        options: Options {
            budget: false,
            ..Options::default()
        },
        ..Setup::default()
    };
    let mut h = Harness::build(&setup, SRC, &ROOTS).expect("compiles");
    let l = h.make("ints");
    let (out, io) = run_with(&h, "sum_ints", &[Arg::Ref(l)], 0);
    assert_eq!(out, Outcome::Int(39));
    assert_eq!(io.budget, 0);
}

// ---- hook mode ----

/// In hook mode (design 7.6) the loop's accesses to the heap are hooked, in order: the pointer
/// to the guard and the count's read and write on entry, per trip the length, the pointer and
/// the element, the length once more when the list is used up, then the guard's pointer and the
/// count's read and write on the way out.
#[test]
fn a_loop_over_a_list_hooks_the_guard_the_length_and_the_elements() {
    use super::tests_tsan::{Ev, addr_of, ct, entry, hooked, r, record, shape, w, word};
    let src = r#"
fn make() -> List[int] { return [10, 20] }
fn run(xs: List[int]) -> int {
    let mut a = 0
    for x in xs { a += x }
    return a
}
"#;
    let mut h = hooked(src, &["run"]);
    let l = h.make("make");
    h.keep(&l);
    let c = ct();
    let base = addr_of(&l);
    let (len_at, ptr_at, guard_at) = (
        base + c.list_len as usize,
        base + c.list_ptr as usize,
        base + c.list_guard as usize,
    );
    let counter = word(guard_at) + (c.rc_data + c.guard_iterations) as usize;
    let buf = word(ptr_at);
    let el = |i: usize| buf + i * c.value_size as usize + c.value_word as usize;
    let (out, log, _) = record(&h, "run", &[Arg::Ref(l.clone())]);
    assert_eq!(out, Outcome::Int(30));
    assert_eq!(
        shape(&log),
        [
            entry(),
            r(8, guard_at),
            r(4, counter),
            w(4, counter),
            r(8, len_at),
            r(8, ptr_at),
            r(8, el(0)),
            r(8, len_at),
            r(8, ptr_at),
            r(8, el(1)),
            r(8, len_at),
            r(8, guard_at),
            r(4, counter),
            w(4, counter),
            Ev::Exit
        ]
    );
    assert_eq!(guards(&l), (0, 0));
}
