//! The tests of the loop budget (plan row 9; design 7.4.4): a `while` (or `loop`) back edge pays
//! one step out of `io.budget`, a counted `for` pays its trip count once as it is entered, and a
//! budget that cannot pay is the `BUDGET` fault of the loop's line. A budget big enough changes
//! nothing: the results are the interpreter's, bit for bit. The vectorized loop pays what the
//! scalar one does. The interpreter has no such budget, so a fault here is compiled code's alone:
//! the tests read the block.

use colibri_rt_abi::{FAULT_BUDGET, FAULT_NONE, IoBlock};

use super::Options;
use super::tests::{Arg, Harness, Observed, Outcome, Setup};
use super::tests_buf::{bf64_plain, same_elements};

const LOOPS: &str = r#"
fn count_while(n: int) -> int {
    let mut i = 0
    while i < n {
        i += 1
    }
    return i
}
fn count_loop(n: int) -> int {
    let mut i = 0
    while true {
        if i >= n { break }
        i += 1
    }
    return i
}
fn sum_for(a: int, b: int) -> int {
    let mut s = 0
    for i in a..b {
        s += i
    }
    return s
}
fn sum_incl(a: int, b: int) -> int {
    let mut s = 0
    for i in a..=b {
        s += i
    }
    return s
}
fn nested(a: int, b: int) -> int {
    let mut s = 0
    for i in 0..a {
        for j in 0..b {
            s += i * j
        }
    }
    return s
}
fn early(n: int) -> int {
    let mut s = 0
    for i in 0..n {
        if i == 3 { break }
        s += 1
    }
    return s
}
fn inner(n: int) -> int {
    let mut i = 0
    while i < n {
        i += 1
    }
    return i
}
fn outer(n: int) -> int {
    return inner(n) + inner(n)
}
fn spin(k: int) -> int {
    let mut i = 0
    while i >= 0 {
        i = (i + 1) % k
    }
    return i
}
fn fill(b: SliceMut[float], n: int) {
    for i in 0..n {
        b[i] = 1.0
    }
}
fn gain(b: SliceMut[float], g: float) {
    for i in 0..b.len() {
        b[i] = b[i] * g
    }
}
fn gain_range(b: SliceMut[float], g: float, lo: int, hi: int) {
    for i in lo..hi {
        b[i] = b[i] * g
    }
}
fn skipped(n: int) -> int {
    let mut s = 0
    if n > 1000 { s = 1 }
    return s
}
fn odd_only(n: int) -> int {
    let mut i = 0
    let mut s = 0
    while i < n {
        i += 1
        if i % 2 == 0 { continue }
        s += 1
    }
    return s
}
fn grid(n: int) -> int {
    let mut i = 0
    let mut s = 0
    while i < n {
        let mut j = 0
        while j < n {
            j += 1
            if j == 2 { continue }
            s += 1
        }
        i += 1
    }
    return s
}
"#;

const NAMES: [&str; 15] = [
    "count_while",
    "count_loop",
    "sum_for",
    "sum_incl",
    "nested",
    "early",
    "inner",
    "outer",
    "spin",
    "fill",
    "gain",
    "gain_range",
    "skipped",
    "odd_only",
    "grid",
];

fn harness(options: Options) -> Harness {
    let setup = Setup {
        options,
        ..Setup::default()
    };
    Harness::build(&setup, LOOPS, &NAMES).expect("the loops compile")
}

/// Runs `name` compiled with `budget` in the block; the outcome (a fault as the tests compare it)
/// and the block, whose `budget` is what is left.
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

/// The 1-based line, in [`LOOPS`], of the first line with `needle` in function `func`.
fn line_of(func: &str, needle: &str) -> u32 {
    let lines: Vec<&str> = LOOPS.lines().collect();
    let start = lines
        .iter()
        .position(|l| l.starts_with(&format!("fn {func}(")))
        .expect("the function");
    let at = lines[start..]
        .iter()
        .position(|l| l.contains(needle))
        .expect("the line");
    (start + at) as u32 + 1
}

fn int(n: i64) -> Arg {
    Arg::Int(n)
}

/// Whether the outcome is the `BUDGET` fault of `function` at `line`, and the block says so too.
fn is_budget_fault(out: &Outcome, io: &IoBlock, function: &str, line: u32) -> bool {
    matches!(out, Outcome::Fault(o)
        if o.code == FAULT_BUDGET && o.function == function && o.line == line)
        && io.fault.aux == 0
}

/// A `while` back edge costs one step: `n` iterations cost `n`, a budget of `n` is just enough,
/// one less is the fault on the line of the `while`; and a budget that is enough changes nothing
/// about the result.
#[test]
fn a_while_pays_one_step_per_back_edge() {
    let mut h = harness(Options::default());
    for n in [0i64, 1, 2, 7, 100, 1000] {
        let want = h.interpret("count_while", &[int(n)]);
        let (out, io) = run_with(&h, "count_while", &[int(n)], n);
        assert_eq!(out, want, "n = {n}: a budget of exactly n");
        assert_eq!(io.budget, 0, "n = {n}: all of it was spent");
        let (out, io) = run_with(&h, "count_while", &[int(n)], n + 5);
        assert_eq!((out, io.budget), (want.clone(), 5), "n = {n}");
        if n > 0 {
            let (out, io) = run_with(&h, "count_while", &[int(n)], n - 1);
            assert!(
                is_budget_fault(
                    &out,
                    &io,
                    "count_while",
                    line_of("count_while", "    while")
                ),
                "n = {n}: {out:?}"
            );
        }
    }
    // The unlimited budget of an empty block is not used up by a long run.
    let (out, io) = run_with(&h, "count_while", &[int(100_000)], i64::MAX);
    assert_eq!(out, Outcome::Int(100_000));
    assert_eq!(io.budget, i64::MAX - 100_000);
    // A negative budget (the host's mistake) faults at the first back edge, not wraps.
    let (out, io) = run_with(&h, "count_while", &[int(3)], -1);
    assert!(
        is_budget_fault(
            &out,
            &io,
            "count_while",
            line_of("count_while", "    while")
        ),
        "{out:?}"
    );
    assert_eq!(io.budget, -1, "a fault takes nothing");
}

/// A `while true` (the compiler's `loop`) is a back edge like a `while`'s.
#[test]
fn a_while_true_pays_one_step_per_back_edge() {
    let h = harness(Options::default());
    for n in [0i64, 1, 5, 50] {
        let (out, io) = run_with(&h, "count_loop", &[int(n)], n);
        assert_eq!((out, io.budget), (Outcome::Int(n), 0), "n = {n}");
        if n > 0 {
            let (out, io) = run_with(&h, "count_loop", &[int(n)], n - 1);
            assert!(
                is_budget_fault(&out, &io, "count_loop", line_of("count_loop", "    while")),
                "n = {n}: {out:?}"
            );
        }
    }
}

/// A `continue` goes round through the back edge and pays like a trip that ran to the end of the
/// body; an inner `while` pays its own back edges every time it runs. `odd_only(n)` costs `n`,
/// `grid(n)` costs `n` for the outer loop and `n` for each of its `n` runs of the inner one; one
/// step short of the first inner run is the fault on the inner `while`'s line, one step short of
/// the whole is the fault on the outer one's (its last back edge is the last charge).
#[test]
fn continue_edges_and_nested_whiles_pay_every_back_edge() {
    let mut h = harness(Options::default());
    let (outer, inner) = (line_of("grid", "    while i"), line_of("grid", "while j"));
    for n in [0i64, 1, 2, 3, 10] {
        let want = h.interpret("odd_only", &[int(n)]);
        let (out, io) = run_with(&h, "odd_only", &[int(n)], n);
        assert_eq!((out, io.budget), (want, 0), "odd_only({n})");
        let cost = n + n * n;
        let want = h.interpret("grid", &[int(n)]);
        let (out, io) = run_with(&h, "grid", &[int(n)], cost);
        assert_eq!((out, io.budget), (want, 0), "grid({n})");
        if n == 0 {
            continue;
        }
        let (out, io) = run_with(&h, "odd_only", &[int(n)], n - 1);
        assert!(
            is_budget_fault(&out, &io, "odd_only", line_of("odd_only", "    while")),
            "odd_only({n}): {out:?}"
        );
        let (out, io) = run_with(&h, "grid", &[int(n)], n - 1);
        assert!(
            is_budget_fault(&out, &io, "grid", inner),
            "grid({n}) inner: {out:?}"
        );
        let (out, io) = run_with(&h, "grid", &[int(n)], cost - 1);
        assert!(
            is_budget_fault(&out, &io, "grid", outer),
            "grid({n}) outer: {out:?}"
        );
    }
}

/// A runaway `while` is stopped: the audio thread does not hang (design 7.4.4).
#[test]
fn a_runaway_while_is_stopped_by_the_budget() {
    let h = harness(Options::default());
    let (out, io) = run_with(&h, "spin", &[int(7)], 10_000);
    assert!(
        is_budget_fault(&out, &io, "spin", line_of("spin", "    while")),
        "{out:?}"
    );
    assert_eq!(io.budget, 0, "the budget was spent to the last step");
}

/// A counted `for` pays its trip count once, as it is entered: `b - a` for `a..b` and one more for
/// `a..=b`, nothing for an empty range, a budget of exactly that is enough, one less is the fault
/// on the line of the `for` before the first iteration.
#[test]
fn a_counted_for_pays_its_trip_count_at_the_entry() {
    let mut h = harness(Options::default());
    let ranges: [(i64, i64); 10] = [
        (0, 0),
        (0, 1),
        (0, 10),
        (3, 4),
        (-5, 5),
        (5, 0),
        (10, 3),
        (-100, -90),
        (i64::MIN, i64::MIN + 3),
        (i64::MAX - 4, i64::MAX),
    ];
    for (a, b) in ranges {
        let trips = if a < b { b - a } else { 0 };
        let incl = if a <= b {
            b.saturating_sub(a).saturating_add(1)
        } else {
            0
        };
        for (name, cost) in [("sum_for", trips), ("sum_incl", incl)] {
            let args = [int(a), int(b)];
            // `sum_for(i64::MIN.., ..)` adds up past the range of `int`: the same fault in both.
            let want = h.interpret(name, &args);
            let (out, io) = run_with(&h, name, &args, cost);
            if matches!(want, Outcome::Fault(_)) {
                // An overflow in the sum: not the budget's fault.
                assert!(
                    matches!(&out, Outcome::Fault(o) if o.code != FAULT_BUDGET),
                    "{name}({a}, {b}): {out:?}, interpreter {want:?}"
                );
                continue;
            }
            assert_eq!(out, want, "{name}({a}, {b}) with a budget of its cost");
            assert_eq!(io.budget, 0, "{name}({a}, {b}): cost {cost}");
            if cost > 0 {
                let (out, io) = run_with(&h, name, &args, cost - 1);
                let line = line_of(name, "    for ");
                assert!(
                    is_budget_fault(&out, &io, name, line),
                    "{name}({a}, {b}): {out:?}"
                );
                assert_eq!(io.budget, cost - 1, "a fault takes nothing");
            }
            let spare = run_with(&h, name, &args, cost.saturating_add(9));
            assert_eq!(spare.0, want, "{name}({a}, {b}) with a spare budget");
            assert_eq!(spare.1.budget, 9);
        }
    }
    // The whole range of `int` costs more than any budget but an unlimited one: the trip count
    // saturates (it does not wrap to a small number that a small budget could pay).
    let (out, io) = run_with(
        &h,
        "sum_incl",
        &[int(i64::MIN), int(i64::MAX)],
        i64::MAX - 1,
    );
    assert!(
        is_budget_fault(&out, &io, "sum_incl", line_of("sum_incl", "    for ")),
        "{out:?}"
    );
    let (out, io) = run_with(&h, "sum_for", &[int(i64::MIN), int(i64::MAX)], 1 << 40);
    assert!(
        is_budget_fault(&out, &io, "sum_for", line_of("sum_for", "    for ")),
        "{out:?}"
    );
}

/// The charge comes before the first iteration: an exhausted `for` has done none of its work.
/// Scalar and vectorized loops alike.
#[test]
fn an_exhausted_for_has_run_no_iteration() {
    for vectorize in [false, true] {
        let mut h = harness(Options {
            vectorize,
            ..Options::default()
        });
        let b = bf64_plain(32);
        let before = b.to_bytes();
        let args = [Arg::Buf(b.clone()), int(32)];
        let (out, io) = run_with(&h, "fill", &args, 31);
        assert!(
            is_budget_fault(&out, &io, "fill", line_of("fill", "    for ")),
            "vectorize {vectorize}: {out:?}"
        );
        assert_eq!(
            b.to_bytes(),
            before,
            "vectorize {vectorize}: nothing was written"
        );
        // Enough: the same bytes as the interpreter's.
        let want = bf64_plain(32);
        let wargs = [Arg::Buf(want.clone()), int(32)];
        h.interpret("fill", &wargs);
        let (out, io) = run_with(&h, "fill", &args, 32);
        assert_eq!((out, io.budget), (Outcome::Unit, 0));
        assert!(same_elements(&b, &want, false), "vectorize {vectorize}");
    }
}

/// An inner loop is paid every time it is entered, the outer one once: `a` for the outer `for`
/// and `b` for each of the `a` entries of the inner one. An empty inner range is not paid.
#[test]
fn nested_loops_pay_each_entry() {
    let mut h = harness(Options::default());
    for (a, b) in [(0i64, 5i64), (1, 1), (3, 4), (10, 0), (4, -2), (7, 9)] {
        let cost = if a > 0 { a + a * b.max(0) } else { 0 };
        let args = [int(a), int(b)];
        let want = h.interpret("nested", &args);
        let (out, io) = run_with(&h, "nested", &args, cost);
        assert_eq!((out, io.budget), (want, 0), "nested({a}, {b})");
        if cost > 0 {
            let (out, io) = run_with(&h, "nested", &args, cost - 1);
            assert!(
                matches!(&out, Outcome::Fault(o) if o.code == FAULT_BUDGET),
                "nested({a}, {b}): {out:?}"
            );
            assert_eq!(io.fault.fn_id, h.fn_id("nested").0);
        }
    }
}

/// A `break` does not give back: the charge is the trip count of the range, not what ran (the
/// budget bounds the work, it does not measure it).
#[test]
fn a_break_does_not_refund_the_trip_count() {
    let h = harness(Options::default());
    let (out, io) = run_with(&h, "early", &[int(100)], 1000);
    assert_eq!((out, io.budget), (Outcome::Int(3), 900));
}

/// The budget is the call's, not the function's: the loops of the callees are paid out of the
/// same block, and a fault names the callee that ran out.
#[test]
fn the_callees_loops_pay_out_of_the_same_budget() {
    let mut h = harness(Options::default());
    let want = h.interpret("outer", &[int(10)]);
    let (out, io) = run_with(&h, "outer", &[int(10)], 20);
    assert_eq!((out, io.budget), (want, 0));
    let (out, io) = run_with(&h, "outer", &[int(10)], 19);
    assert!(
        is_budget_fault(&out, &io, "inner", line_of("inner", "    while")),
        "{out:?}"
    );
    // The first call took ten, the second took nine more and could not pay its tenth.
    assert_eq!(io.budget, 0);
}

/// `[realtime] budget = false`: no loop reads or writes `io.budget`, so a runaway `while` is not
/// stopped (the plugin asked for that), and the block's budget is as it was.
#[test]
fn with_the_budget_off_no_loop_touches_it() {
    let mut h = harness(Options {
        budget: false,
        ..Options::default()
    });
    for name in ["count_while", "count_loop"] {
        let want = h.interpret(name, &[int(50)]);
        let (out, io) = run_with(&h, name, &[int(50)], 0);
        assert_eq!((out, io.budget), (want, 0), "{name}");
        let (out, io) = run_with(&h, name, &[int(50)], 7);
        assert_eq!(io.budget, 7, "{name}");
        assert_eq!(out, Outcome::Int(50));
    }
    let want = h.interpret("sum_for", &[int(0), int(10)]);
    let (out, io) = run_with(&h, "sum_for", &[int(0), int(10)], 0);
    assert_eq!((out, io.budget), (want, 0));
    // The same program with the budget on faults at a budget of 0.
    let on = harness(Options::default());
    let (out, io) = run_with(&on, "sum_for", &[int(0), int(10)], 0);
    assert!(
        is_budget_fault(&out, &io, "sum_for", line_of("sum_for", "    for ")),
        "{out:?}"
    );
}

/// A budget big enough is invisible: every loop of the program gives the interpreter's result
/// over a grid of inputs, with the budget on and unlimited.
#[test]
fn a_big_enough_budget_changes_no_result() {
    let mut h = harness(Options::default());
    for n in [-3i64, 0, 1, 2, 9, 64] {
        for f in ["count_while", "count_loop", "early", "outer", "skipped"] {
            let want = h.interpret(f, &[int(n)]);
            let (out, _) = run_with(&h, f, &[int(n)], i64::MAX);
            assert_eq!(out, want, "{f}({n})");
        }
    }
    for (a, b) in [(0i64, 0i64), (2, 5), (5, 2), (-4, 4), (3, 3)] {
        for f in ["sum_for", "sum_incl", "nested"] {
            let want = h.interpret(f, &[int(a), int(b)]);
            let (out, _) = run_with(&h, f, &[int(a), int(b)], i64::MAX);
            assert_eq!(out, want, "{f}({a}, {b})");
        }
    }
}

/// The vectorized loop is paid like the scalar one: the trip count, once, at the entry (the guard
/// is lowered before the vector plan is consulted), whatever the vector loop and the scalar tail
/// make of it; neither charges on a back edge. Over every length that has a tail of 0 to 3
/// elements, and a loop of a range that does not start at zero.
#[test]
fn a_vectorized_loop_pays_what_the_scalar_loop_pays() {
    let mut v = harness(Options::default());
    let s = harness(Options {
        vectorize: false,
        ..Options::default()
    });
    assert!(
        s.compiled.vectorized.is_empty(),
        "the scalar build has no vector loop"
    );
    // `gain` and `gain_range` are loops of the idiom (`fill` stores a constant and reads no
    // element: it is not one).
    assert!(
        ["gain", "gain_range"].iter().all(|f| {
            let id = v.program.fn_by_name(f).expect("the function").0;
            v.compiled.vectorized.iter().any(|(g, _)| *g == id)
        }),
        "the loops under test are vectorized: {:?}",
        v.compiled.vectorized
    );
    for n in [0usize, 1, 2, 3, 4, 5, 7, 8, 9, 33] {
        let (bv, bs, bi) = (bf64_plain(n), bf64_plain(n), bf64_plain(n));
        let g = Arg::Float(1.5);
        let cost = n as i64;
        let got_v = run_with(&v, "gain", &[Arg::Buf(bv.clone()), g.clone()], cost + 11);
        let got_s = run_with(&s, "gain", &[Arg::Buf(bs.clone()), g.clone()], cost + 11);
        v.interpret("gain", &[Arg::Buf(bi.clone()), g.clone()]);
        assert_eq!(got_v.0, got_s.0, "n = {n}");
        assert_eq!(got_v.1.budget, 11, "n = {n}: vectorized");
        assert_eq!(got_s.1.budget, 11, "n = {n}: scalar");
        assert!(
            same_elements(&bv, &bi, true) && same_elements(&bs, &bi, true),
            "n = {n}"
        );
        if n > 0 {
            // One step short: both fault at the `for`, with nothing written.
            let (fv, ev) = (bf64_plain(n), bf64_plain(n));
            let before = fv.to_bytes();
            for (h, b) in [(&v, &fv), (&s, &ev)] {
                let (out, io) = run_with(h, "gain", &[Arg::Buf(b.clone()), g.clone()], cost - 1);
                assert!(
                    is_budget_fault(&out, &io, "gain", line_of("gain", "    for ")),
                    "n = {n}: {out:?}"
                );
                assert_eq!(b.to_bytes(), before, "n = {n}: nothing was written");
            }
        }
    }
    // A range that does not start at zero, with a tail.
    for (lo, hi) in [(0i64, 10i64), (3, 12), (5, 5), (7, 3), (1, 2), (2, 11)] {
        let cost = (hi - lo).max(0);
        let (bv, bs) = (bf64_plain(12), bf64_plain(12));
        let a = |b: &std::rc::Rc<colibri_core::buf::BufObj>| {
            [Arg::Buf(b.clone()), Arg::Float(0.5), int(lo), int(hi)]
        };
        let rv = run_with(&v, "gain_range", &a(&bv), cost + 3);
        let rs = run_with(&s, "gain_range", &a(&bs), cost + 3);
        assert_eq!(
            (rv.0.clone(), rv.1.budget),
            (rs.0.clone(), rs.1.budget),
            "{lo}..{hi}"
        );
        assert_eq!(rv.1.budget, 3, "{lo}..{hi}");
        assert!(same_elements(&bv, &bs, false), "{lo}..{hi}");
    }
}
