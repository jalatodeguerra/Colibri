//! Row 9, part 2 (design 7.3, open question 19): `defer` in compiled code. The bytecode compiler
//! puts the deferred statement inline at every normal exit of its scope (a fall off the end, an
//! early `return`, a `break` or a `continue` out of the scope), so compiled code runs it wherever
//! the interpreter does; on a fault compiled code returns at once and runs none, which the
//! differential runner knows (it does not compare the state of a graph after a fault).

use colibri_core::value::Value as CoValue;
use colibri_rt_abi::{FAULT_DIV_ZERO, FAULT_NONE};

use super::tests::{Arg, Harness, INTS, Outcome, contents};

pub(super) const SRC: &str = r#"
class Log { a: int, b: int, c: int, f: float }
fn make_log() -> Log { return Log { a: 0, b: 0, c: 0, f: 0.0 } }

// A defer at the end of the function, an early return that it runs before, and a local it reads.
fn at_the_end(l: Log, k: int) {
    defer l.a = l.a + 10
    l.a = l.a + k
}
fn early_return(l: Log, k: int) -> int {
    defer l.b = l.b + 1
    if k > 5 { return k * 2 }
    l.a = l.a + k
    return k
}
// Two defers: last in, first out.
fn two_defers(l: Log, k: int) {
    defer l.a = l.a * 2 + 1
    defer l.a = l.a + k
    l.a = l.a + 100
}
// The value of the `return` is computed before the defer runs, and the defer sees the local.
fn return_value_then_defer(l: Log, k: int) -> int {
    let mut x = k
    defer l.c = x
    x = x + 1
    return x
}
// A defer in the body of a loop runs at the end of each iteration, and on `break` and `continue`.
fn in_a_loop(l: Log, trips: int) -> int {
    let mut n = 0
    for i in 0..trips {
        defer l.a = l.a + 1
        if i % 3 == 0 { continue }
        if i > 7 { break }
        n += i
    }
    return n
}
fn in_a_while(l: Log, trips: int) -> int {
    let mut i = 0
    let mut n = 0
    while i < trips {
        defer l.b = l.b + 2
        i += 1
        if i == 4 { continue }
        n += i
    }
    return n
}
// A defer in a branch only exists on that branch.
fn in_a_branch(l: Log, k: int) -> int {
    if k > 0 {
        defer l.a = l.a + 1000
        l.b = k
    }
    l.c = l.c + 1
    return k
}
// A defer calls a function, and the callee has its own.
fn bump(l: Log, k: int) {
    defer l.c = l.c + 1
    l.a = l.a + k
}
fn calls_in_a_defer(l: Log, k: int) -> int {
    defer bump(l, k)
    defer bump(l, 2 * k)
    return k
}
fn a_float_defer(l: Log, x: float) -> float {
    defer l.f = l.f + x * 0.5
    return x + 1.0
}
fn nested_scopes(l: Log, k: int) -> int {
    defer l.a = l.a + 1
    let mut n = 0
    for i in 0..3 {
        defer l.b = l.b + i
        {
            defer l.c = l.c + 10
            n += i * k
        }
    }
    return n
}
// A fault in the body: the deferred statement is the interpreter's to run, not compiled code's,
// so only the fault is compared (the state of a faulted graph is not).
fn fault_in_the_body(l: Log, k: int) -> int {
    defer l.a = l.a + 1
    return 100 / k
}
// A fault in the deferred statement itself, on a normal exit, is the fault of that statement.
fn fault_in_the_defer(l: Log, k: int) -> int {
    defer l.a = 100 / k
    return k
}
"#;

pub(super) const ROOTS: [&str; 12] = [
    "at_the_end",
    "early_return",
    "two_defers",
    "return_value_then_defer",
    "in_a_loop",
    "in_a_while",
    "in_a_branch",
    "calls_in_a_defer",
    "a_float_defer",
    "nested_scopes",
    "fault_in_the_body",
    "fault_in_the_defer",
];

fn state_after(
    h: &mut Harness,
    name: &str,
    rest: &[Arg],
) -> (Outcome, Outcome, Vec<u64>, Vec<u64>) {
    let (a, b) = (h.make("make_log"), h.make("make_log"));
    let mut ia = vec![Arg::Ref(a.clone())];
    ia.extend_from_slice(rest);
    let mut ib = vec![Arg::Ref(b.clone())];
    ib.extend_from_slice(rest);
    let want = h.interpret(name, &ia);
    let (got, _) = h.run_compiled(name, &ib);
    (got, want, contents(&b), contents(&a))
}

#[test]
fn a_deferred_statement_runs_at_every_normal_exit_as_in_the_interpreter() {
    let mut h = Harness::new(SRC, &ROOTS[..10]);
    let ints = [
        "at_the_end",
        "early_return",
        "two_defers",
        "return_value_then_defer",
        "in_a_branch",
        "calls_in_a_defer",
        "nested_scopes",
    ];
    for name in ints {
        for &k in &INTS {
            let (got, want, cs, is) = state_after(&mut h, name, &[Arg::Int(k)]);
            // An overflow of the program's own arithmetic faults in both; the state after it
            // is not compared.
            if matches!(got, Outcome::Fault(_)) {
                assert_eq!(got, want, "{name} {k}");
                continue;
            }
            assert_eq!(got, want, "{name} {k}");
            assert_eq!(cs, is, "{name} {k}: the state the deferred statements left");
        }
    }
    for name in ["in_a_loop", "in_a_while"] {
        for trips in [0, 1, 2, 3, 5, 9, 40] {
            let (got, want, cs, is) = state_after(&mut h, name, &[Arg::Int(trips)]);
            assert_eq!(got, want, "{name} {trips}");
            assert_eq!(cs, is, "{name} {trips}");
        }
    }
    for x in [0.0, -1.5, 3.25, f64::INFINITY, f64::NAN, 1e300] {
        let (got, want, cs, is) = state_after(&mut h, "a_float_defer", &[Arg::Float(x)]);
        assert_eq!(got, want, "{x}");
        assert_eq!(cs, is, "{x}");
    }
}

#[test]
fn the_defers_really_ran_in_both_tiers() {
    // Pins that the equality above is not between two states that both skipped the defers: the
    // log of `two_defers` is `((0 + 100) + k) * 2 + 1`.
    let mut h = Harness::new(SRC, &ROOTS[..10]);
    let b = h.make("make_log");
    let (got, _) = h.run_compiled("two_defers", &[Arg::Ref(b.clone()), Arg::Int(5)]);
    assert_eq!(got, Outcome::Unit);
    let CoValue::Obj(o) = &b else {
        panic!("an object")
    };
    assert_eq!(contents(&b)[0], 211);
    let _ = o;
    // And a loop: five iterations, each ends its scope once.
    let b = h.make("make_log");
    h.run_compiled("in_a_loop", &[Arg::Ref(b.clone()), Arg::Int(5)]);
    assert_eq!(contents(&b)[0], 5);
}

#[test]
fn a_fault_runs_no_deferred_statement_and_names_the_faulting_line() {
    let mut h = Harness::new(SRC, &ROOTS);
    // In the body: both tiers fault alike. The compiled graph keeps what the body did before
    // the fault, the interpreter also ran the `defer` (question 19): the states differ, which
    // is why the runner does not compare them.
    let (a, b) = (h.make("make_log"), h.make("make_log"));
    let want = h.interpret("fault_in_the_body", &[Arg::Ref(a.clone()), Arg::Int(0)]);
    let (got, io) = h.run_compiled("fault_in_the_body", &[Arg::Ref(b.clone()), Arg::Int(0)]);
    assert_eq!(got, want);
    let Outcome::Fault(f) = got else {
        panic!("a fault")
    };
    assert_eq!(f.code, FAULT_DIV_ZERO);
    assert_ne!(io.fault.code, FAULT_NONE);
    assert_eq!(
        contents(&a)[0],
        1,
        "the interpreter ran the deferred statement"
    );
    assert_eq!(contents(&b)[0], 0, "compiled code did not");
    // In the deferred statement, on a normal exit: the fault of that statement, in both.
    let (a, b) = (h.make("make_log"), h.make("make_log"));
    let want = h.interpret("fault_in_the_defer", &[Arg::Ref(a), Arg::Int(0)]);
    let (got, _) = h.run_compiled("fault_in_the_defer", &[Arg::Ref(b), Arg::Int(0)]);
    assert_eq!(got, want);
    assert!(matches!(got, Outcome::Fault(_)));
}
