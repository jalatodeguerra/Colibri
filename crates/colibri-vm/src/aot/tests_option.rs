//! `Option[C]` of a class in compiled code (plan 3.1 a, design 6.2 and 7.4.6): `none`,
//! `some(object)`, `match` and `if let` on them, in locals, parameters and results of callees, in
//! fields and in list elements. A value is the object's address, or 0 for `none`; a field or an
//! element is read by its tag (`some(obj)` is the one form the walk of `activate` leaves).
//!
//! Every test runs compiled and in the interpreter and compares result, fault and state (the
//! differential runner of `diff.rs`, or `Harness::check` for one call). The positive controls
//! switch a defect on in the lowering (`Mutation::Option*`) and require that the same tests see
//! it.

use std::rc::Rc;

use colibri_core::release::Release;
use colibri_core::value::Value as CoValue;
use colibri_rt_abi::{FAULT_BOUNDS, FAULT_NONE, FAULT_OVERFLOW, FAULT_PANIC};

use super::Options;
use super::diff::{Miss, Report, Spec, run_in, run_program};
use super::lower::Mutation;
use super::tests::{Arg, Harness, INTS, Outcome, Setup, contents, refusal};

pub(super) const SRC: &str = r#"
class G { g: float, n: int }
class Node { x: float, next: Option[Node] }
class Holder { first: Option[G], second: Option[G], slots: List[Option[G]], v: float }

fn mk_g() -> G { return G { g: 1.5, n: 3 } }
fn mk_holder_both() -> Holder {
    let a: Option[G] = some(G { g: 2.5, n: 7 })
    let b: Option[G] = some(G { g: -0.5, n: 11 })
    return Holder { first: a, second: b, slots: [a, b, none], v: 0.0 }
}

// `seed` picks which of the two options are `some` (an object of its own each) and what the list
// of options holds.
fn mk_holder(seed: int) -> Holder {
    let a: Option[G] = if seed % 2 == 0 { some(G { g: 2.5, n: 7 }) } else { none }
    let b: Option[G] = if seed % 3 == 0 { some(G { g: -0.5, n: 1 << 62 }) } else { none }
    return Holder { first: a, second: b, slots: [a, b, none], v: 0.0 }
}

// A chain of 0 to 4 links after the head.
fn mk_node(seed: int) -> Node {
    let mut tail: Option[Node] = none
    let len = seed % 5
    let mut i = 0
    while i < len {
        tail = some(Node { x: float(i) + 0.25, next: tail })
        i += 1
    }
    return Node { x: 100.0, next: tail }
}

// The row of the allocation table (`none_and_some_of_an_object`), its state passed in.
fn row(i: int, g: G) -> float {
    let mut a = 0.0
    for k in 0..100 {
        let o: Option[G] = if k > 50 + i { some(g) } else { none }
        match o {
            some(x) => { a += x.g }
            none => { a += 1.0 }
        }
    }
    return a
}

// A `match` on a field with both arms, and a field that holds `none`.
fn first_g(h: Holder) -> float {
    match h.first {
        some(x) => { return x.g }
        none => { return -1.0 }
    }
}
fn first_g_none_first(h: Holder) -> float {
    match h.first {
        none => { return -1.0 }
        some(x) => { return x.g }
    }
}
fn second_n(h: Holder) -> int {
    if let some(x) = h.second { return x.n }
    return 0 - 1
}
fn both(h: Holder) -> float {
    match h.first {
        some(a) => {
            match h.second {
                some(b) => { return a.g + b.g }
                none => { return a.g }
            }
        }
        none => { return 0.0 }
    }
}
// A guard on a `some` arm falls through to the next arm.
fn guarded(h: Holder, t: float) -> float {
    match h.first {
        some(x) if x.g > t => { return x.g }
        some(x) => { return t }
        none => { return 0.0 - t }
    }
}
// A write through the payload.
fn put_through(h: Holder, k: float) -> float {
    if let some(x) = h.first {
        x.g = k
        x.n = x.n + 1
    }
    return h.v
}
// An element of a list of options.
fn slot_at(h: Holder, i: int) -> float {
    match h.slots[i] {
        some(x) => { return x.g }
        none => { return 0.5 }
    }
}
// A local that joins `none` and a `some` from two paths, and is read after the join.
fn pick(h: Holder, trips: int) -> float {
    let mut cur: Option[G] = none
    let mut s = 0.0
    for i in 0..trips {
        if i % 2 == 0 { cur = h.first } else { cur = h.second }
        match cur {
            some(x) => { s += x.g }
            none => { s -= 1.0 }
        }
    }
    return s
}
// A `none` and a `some` passed to and returned from callees.
fn choose(a: Option[G], b: Option[G]) -> Option[G] {
    match a {
        some(x) => { return some(x) }
        none => { return b }
    }
}
fn nothing() -> Option[G] { return none }
fn via_calls(h: Holder, g: G) -> float {
    let r = choose(h.first, choose(h.second, some(g)))
    match r {
        some(x) => { return x.g }
        none => { return -2.0 }
    }
}
fn only_nones(h: Holder) -> float {
    let r = choose(none, nothing())
    match r {
        some(x) => { return x.g }
        none => { return 4.0 }
    }
}
// A chain followed through the `next` options: `while` with a bound, and `while let`.
fn walk(n: Node, trips: int) -> float {
    let mut cur: Option[Node] = some(n)
    let mut s = 0.0
    let mut k = 0
    while k < trips {
        match cur {
            some(c) => {
                s += c.x
                cur = c.next
            }
            none => { break }
        }
        k += 1
    }
    return s
}
fn depth(n: Node) -> int {
    let mut cur = n.next
    let mut d = 0
    while let some(c) = cur {
        d += 1
        cur = c.next
    }
    return d
}
// A fault in the `some` arm, and one in the `none` arm.
fn must(h: Holder) -> float {
    match h.first {
        some(x) => { return x.g }
        none => { panic("P: the first is none") }
    }
}
fn big(h: Holder) -> int {
    if let some(x) = h.second { return x.n * 4 }
    return 0
}
"#;

pub(super) const ROOTS: [&str; 15] = [
    "row",
    "first_g",
    "first_g_none_first",
    "second_n",
    "both",
    "guarded",
    "put_through",
    "slot_at",
    "pick",
    "via_calls",
    "only_nones",
    "walk",
    "depth",
    "must",
    "big",
];

/// The roots that take a `Holder` and nothing else of a class but a `G`.
pub(super) const HOLDER_ROOTS: [&str; 12] = [
    "first_g",
    "first_g_none_first",
    "second_n",
    "both",
    "guarded",
    "pick",
    "slot_at",
    "via_calls",
    "only_nones",
    "put_through",
    "must",
    "big",
];

pub(super) const MAKERS: [&str; 3] = ["mk_g", "mk_holder", "mk_node"];

fn src() -> String {
    SRC.to_string()
}

fn roots() -> Vec<&'static str> {
    ROOTS.to_vec()
}

fn spec<'a>(roots: &'a [&'a str], options: Options) -> Spec<'a> {
    let mut s = Spec::new(roots, &MAKERS);
    s.cap = 300;
    s.seed = 5;
    s.options = options;
    s
}

fn run(options: Options) -> Report {
    let roots = roots();
    run_program(&src(), &spec(&roots, options), Setup::default())
}

#[test]
fn option_of_a_class_runs_as_the_interpreter_does() {
    let r = run(Options::default());
    r.assert_clean("Option[C]");
    // Every root was called, and the faulting ones faulted as the interpreter does, in both
    // tiers (`assert_clean` compares code, function, line and aux).
    assert!(r.calls > 200, "{} calls", r.calls);
    assert!(
        r.states > 100,
        "{} calls with their state compared",
        r.states
    );
    let faults = |name: &str| r.per_fn.iter().find(|f| f.0 == name).expect("a root").1;
    assert!(faults("must") > 0, "a none first: the panic arm");
    assert!(faults("big") > 0, "n * 4 overflows");
    assert!(faults("slot_at") > 0, "an index past the list");
    assert!(r.fault_codes[FAULT_PANIC as usize] > 0);
    assert!(r.fault_codes[FAULT_OVERFLOW as usize] > 0);
    assert!(r.fault_codes[FAULT_BOUNDS as usize] > 0);
}

#[test]
fn the_same_program_without_inlining_or_promotion_and_in_hook_mode() {
    for options in [
        Options {
            inline: 0,
            ..Options::default()
        },
        Options {
            inline: u16::MAX,
            ..Options::default()
        },
        Options {
            promote: false,
            ..Options::default()
        },
        Options {
            tsan: true,
            ..Options::default()
        },
    ] {
        run(options).assert_clean("Option[C]");
    }
}

/// The compiled side's graph is an activated one: the walk visits every `Option` field and
/// element, and the compiled code reads what it leaves. This is the end-to-end run over the
/// generated shapes; that the walk really rewrites a boxed `some` is
/// `a_boxed_some_is_read_as_some_after_the_walk`, since every `some` here is already a `SomeObj`.
#[test]
fn an_activated_graph_is_read_through_the_normalised_tag() {
    let makers = MAKERS;
    let roots_h = [
        "first_g",
        "second_n",
        "both",
        "pick",
        "slot_at",
        "via_calls",
        "guarded",
    ];
    let mut s_h = Spec::new(&roots_h, &makers);
    s_h.cap = 200;
    s_h.seed = 9;
    s_h.activate = Some("mk_holder");
    run_program(&src(), &s_h, Setup::default()).assert_clean("an activated Holder");
    let roots_n = ["walk", "depth"];
    let mut s_n = Spec::new(&roots_n, &makers);
    s_n.cap = 200;
    s_n.seed = 9;
    s_n.activate = Some("mk_node");
    run_program(&src(), &s_n, Setup::default()).assert_clean("an activated Node chain");
}

/// A boxed `Option` field (what `Value::option(Some(obj))` makes) is a `some` to compiled code
/// once `activate` has rewritten it, and `none` stays `none`.
#[test]
fn a_boxed_some_is_read_as_some_after_the_walk() {
    use crate::activate::{ActivateOptions, activate};
    let mut h = Harness::new(&src(), &["first_g", "second_n", "slot_at"]);
    let root = h.make("mk_holder_both");
    let CoValue::Obj(o) = &root else { panic!() };
    // Field 0 holds `SomeObj`; replace it with the boxed spelling of the same object, and field 1
    // with `none`.
    let CoValue::SomeObj(g) = o.field(0).unwrap() else {
        panic!()
    };
    if let Ok(old) = o.set_field(1, h.machine.core.none()) {
        h.machine.release_in_entry(old);
    }
    let unboxed = contents(&root);
    let boxed = CoValue::option(Some(CoValue::Obj(Rc::clone(&g))));
    drop(g);
    if let Ok(old) = o.set_field(0, boxed) {
        h.machine.release_in_entry(old);
    }
    assert!(
        matches!(o.field(0).unwrap(), CoValue::Enum(_)),
        "a boxed some"
    );
    assert_eq!(
        contents(&root),
        unboxed,
        "a boxed some holds what its object does"
    );
    let want = h.interpret("first_g", &[Arg::Ref(root.clone())]);
    assert_eq!(want, Outcome::Float(2.5f64.to_bits()));
    let want_slot = h.interpret("slot_at", &[Arg::Ref(root.clone()), Arg::Int(0)]);
    assert_eq!(want_slot, Outcome::Float(2.5f64.to_bits()));
    // The activated graph owns the object; hand the root over without keeping the harness's
    // own reference (the count check would see it).
    let root2 = {
        let id = h.fn_id("mk_holder_both");
        h.machine.call(&mut h.fiber, id, Vec::new()).unwrap()
    };
    let CoValue::Obj(o2) = &root2 else { panic!() };
    let CoValue::SomeObj(g2) = o2.field(0).unwrap() else {
        panic!()
    };
    let boxed2 = CoValue::option(Some(CoValue::Obj(Rc::clone(&g2))));
    drop(g2);
    if let Ok(old) = o2.set_field(0, boxed2) {
        h.machine.release_in_entry(old);
    }
    if let Ok(old) = o2.set_field(1, h.machine.core.none()) {
        h.machine.release_in_entry(old);
    }
    // The list element `slots[0]` is the same object: box it too, so that the walk's rewriting
    // of list elements is what compiled code reads through `slot_at`.
    let CoValue::List(slots) = o2.field(2).unwrap() else {
        panic!()
    };
    let mut items = slots.snapshot();
    let CoValue::SomeObj(e0) = items[0].clone() else {
        panic!()
    };
    items[0] = CoValue::option(Some(CoValue::Obj(Rc::clone(&e0))));
    drop(e0);
    for old in slots.replace_all(items) {
        h.machine.release_in_entry(old);
    }
    drop(slots);
    let act = activate(
        &mut h.machine,
        &mut h.fiber,
        &h.program,
        root2,
        ActivateOptions::default(),
    )
    .expect("a boxed some is accepted and rewritten");
    let live = act.root().expect("live").clone();
    let CoValue::Obj(lo) = &live else { panic!() };
    assert!(
        matches!(lo.field(0).unwrap(), CoValue::SomeObj(_)),
        "{:?}",
        lo.field(0)
    );
    let (got, io) = h.run_compiled("first_g", &[Arg::Ref(live.clone())]);
    assert_eq!(io.fault.code, FAULT_NONE);
    assert_eq!(got, want, "the field read through the rewritten tag");
    let CoValue::List(ls) = lo.field(2).unwrap() else {
        panic!()
    };
    assert!(
        matches!(ls.at(0), Some(CoValue::SomeObj(_))),
        "{:?}",
        ls.at(0)
    );
    drop(ls);
    let (got, io) = h.run_compiled("slot_at", &[Arg::Ref(live.clone()), Arg::Int(0)]);
    assert_eq!(io.fault.code, FAULT_NONE);
    assert_eq!(
        got, want_slot,
        "the list element read through the rewritten tag"
    );
    let (got, _) = h.run_compiled("second_n", &[Arg::Ref(live.clone())]);
    assert_eq!(got, Outcome::Int(-1), "a none field takes the none arm");
    drop(live);
    act.deactivate(&mut h.machine);
    h.machine.release_in_entry(root);
}

/// One call: a field that holds `none` and a match with both arms, a fault in each arm.
#[test]
fn a_none_field_a_match_with_both_arms_and_the_faults_of_each() {
    let mut h = Harness::new(&src(), &ROOTS);
    // seed 1: first none, second none; 2: first some, second none; 3: first none, second some
    // with n = 1 << 62; 6: both some.
    let make = |h: &mut Harness, seed: i64| -> CoValue {
        let id = h.fn_id("mk_holder");
        let v = h
            .machine
            .call(&mut h.fiber, id, vec![CoValue::Int(seed)])
            .unwrap();
        h.keep(&v);
        v
    };
    for seed in [1, 2, 3, 6] {
        let (a, b) = (make(&mut h, seed), make(&mut h, seed));
        for name in [
            "first_g",
            "first_g_none_first",
            "second_n",
            "both",
            "must",
            "big",
        ] {
            let (ra, rb) = (Arg::Ref(a.clone()), Arg::Ref(b.clone()));
            let want = h.interpret(name, &[ra]);
            let (got, io) = h.run_compiled(name, &[rb]);
            assert_eq!(got, want, "{name} on seed {seed}");
            let faulted = matches!(got, Outcome::Fault(_));
            assert_eq!(io.fault.code != FAULT_NONE, faulted);
            if !faulted {
                assert_eq!(
                    contents(&a),
                    contents(&b),
                    "{name} on seed {seed}: the state"
                );
            }
        }
    }
    // The faults, by name: the none arm of `must` is the panic, the some arm of `big` overflows.
    let (a, b) = (make(&mut h, 1), make(&mut h, 3));
    let must = h.check("must", &[Arg::Ref(a)]);
    let Outcome::Fault(f) = must else {
        panic!("{must:?}")
    };
    assert_eq!((f.code, f.function.as_str()), (FAULT_PANIC, "must"));
    let big = h.check("big", &[Arg::Ref(b)]);
    let Outcome::Fault(f) = big else {
        panic!("{big:?}")
    };
    assert_eq!((f.code, f.function.as_str()), (FAULT_OVERFLOW, "big"));
}

/// The table's row, over the edges of its `i` and with the object the `some` holds.
#[test]
fn the_row_none_and_some_of_an_object() {
    let mut h = Harness::new(&src(), &["row"]);
    let g = h.make("mk_g");
    // `k > 50 + i` overflows for the largest `i`: the same fault in both.
    let mut faults = 0;
    for i in INTS {
        let out = h.check("row", &[Arg::Int(i), Arg::Ref(g.clone())]);
        faults += usize::from(matches!(out, Outcome::Fault(_)));
    }
    assert_eq!(faults, 2);
    // 100 trips: with `i = 0` the `some` arm runs 49 times, with `i = 50` never.
    let mut sum = |i: i64| match h.check("row", &[Arg::Int(i), Arg::Ref(g.clone())]) {
        Outcome::Float(b) => f64::from_bits(b),
        other => panic!("{other:?}"),
    };
    assert_eq!(sum(0), 51.0 + 49.0 * 1.5);
    assert_eq!(sum(50), 100.0);
}

#[test]
fn what_an_option_may_not_be_stays_refused() {
    // An `Option` of anything but a class is boxed: no compiled form.
    let r = refusal(
        "fn f(o: Option[int]) -> int { return 1 }\nfn g(x: int) -> int { return f(none) }\n",
        "g",
    );
    assert!(r.reason.contains("only an `Option` of a class"), "{r}");
    // A root cannot take or give an `Option`: nothing outside has a convention for one.
    let src = "class G { g: float }\nfn r(o: Option[G]) -> float { return 1.0 }\n";
    let r = refusal(src, "r");
    assert!(
        r.reason.contains("parameter 0 of a root is an `Option`"),
        "{r}"
    );
    let src = "class G { g: float }\nfn r(g: G) -> Option[G] { return some(g) }\n";
    let r = refusal(src, "r");
    assert!(
        r.reason.contains("its result of a root is an `Option`"),
        "{r}"
    );
    // Other forms of an `Option` have none: building an object in a `some`, comparing, the
    // methods.
    let src = "class G { g: float }\nfn r(a: float) -> float {\n    let o = some(G { g: a })\n    return a\n}\n";
    let r = refusal(src, "r");
    assert_eq!(r.line, 3, "{r}");
    assert!(
        r.op.starts_with("NewSomeObj") || r.op.starts_with("NewObject"),
        "{r}"
    );
    let src = "class G { g: float }\nfn r(h: G, a: Option[G]) -> bool { return a == none }\nfn q(h: G) -> bool { return r(h, none) }\n";
    let r = refusal(src, "q");
    assert_eq!(r.function, "r");
    assert!(r.op.starts_with("Binary"), "{r}");
}

// ---- promotion ----

/// A loop that tests an `Option` it did not make and reads and writes a field of its payload:
/// `o` is an address or 0, and a load of the field hoisted before the loop would read through 0.
const SPIN: &str = r#"
class G { g: float, n: int }
class Holder { first: Option[G], v: float }
fn mk(seed: int) -> Holder {
    let a: Option[G] = if seed % 2 == 0 { some(G { g: 2.5, n: 7 }) } else { none }
    return Holder { first: a, v: 0.0 }
}
// The test is inside the loop.
fn spin(h: Holder, trips: int) -> float {
    let o = h.first
    let mut s = 0.0
    for i in 0..trips {
        match o {
            some(x) => {
                s += x.g
                x.g = s * 0.5
            }
            none => { s += 1.0 }
        }
    }
    return s
}
// The loop is inside the `some` arm: the object exists for all of it, and is promoted.
fn inside(h: Holder, trips: int) -> float {
    let mut s = 0.0
    if let some(x) = h.first {
        for i in 0..trips {
            s += x.g
            x.g = s * 0.5
        }
    }
    return s
}
"#;

fn promoted_fields(h: &Harness, name: &str) -> u32 {
    h.compiled
        .promoted
        .iter()
        .find(|(f, _)| **f == h.fn_id(name))
        .map_or(0, |(_, s)| s.fields)
}

fn spin_harness(options: Options) -> Harness {
    Harness::build(
        &Setup {
            options,
            ..Setup::default()
        },
        SPIN,
        &["spin", "inside"],
    )
    .expect("compiles")
}

#[test]
fn a_loop_that_tests_an_option_does_not_promote_through_its_payload() {
    let mut h = spin_harness(Options::default());
    // The test is in the loop and the object may not exist: nothing is hoisted. Inside the arm
    // the object does exist, and the fields are promoted as for any object.
    assert_eq!(promoted_fields(&h, "spin"), 0);
    assert!(
        promoted_fields(&h, "inside") > 0,
        "{:?}",
        h.compiled.promoted
    );
    let mut s = Spec::new(&["spin", "inside"], &["mk"]);
    s.cap = 200;
    let r = run_in(&mut h, &s);
    r.assert_clean("spin");
    assert!(r.states > 20, "{}", r.states);
}

#[test]
fn control_a_payload_that_is_not_marked_is_promoted_through_a_base_that_may_be_0() {
    let h = spin_harness(Options {
        mutation: Mutation::OptionNoMarker,
        ..Options::default()
    });
    assert!(
        promoted_fields(&h, "spin") > 0,
        "the control: without the marker the pass hoists the load of the field: {:?}",
        h.compiled.promoted
    );
    // (It is not run: with a `none` the hoisted load reads address 0.)
}

// ---- the controls of the lowering ----

fn miss_of(m: Mutation) -> Report {
    run(Options {
        mutation: m,
        ..Options::default()
    })
}

#[test]
fn control_a_test_of_some_that_never_holds_is_seen() {
    let r = miss_of(Mutation::OptionNeverSome);
    eprintln!("{} disagreements", r.mismatch_count);
    assert!(r.count(Miss::Result) > 0, "{:?}", r.mismatches);
}

#[test]
fn control_a_field_always_read_as_none_is_seen() {
    let r = miss_of(Mutation::OptionAlwaysNone);
    eprintln!("{} disagreements", r.mismatch_count);
    assert!(r.count(Miss::Result) > 0, "{:?}", r.mismatches);
}
