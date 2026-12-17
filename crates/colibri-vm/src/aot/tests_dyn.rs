//! Row 9, part 2 (design 7.3): calls through an interface value, dispatched in compiled code on the
//! class id of the receiver's object, against the interpreter. The default bodies of an interface
//! (one body for every class, dispatching on `Self`) and the activate-time walk of an interface
//! field are here too.

use std::rc::Rc;

use colibri_core::value::Value as CoValue;
use colibri_rt_abi::FAULT_DISPATCH;

use super::tests::{Arg, FLOATS, Harness, INTS, Outcome, contents};

/// Two implementations of one interface, a third with a different shape of method, and objects
/// that hold interface values in fields and in a list.
pub(super) const SRC: &str = r#"
interface Tick {
    fn tick(self, x: float) -> float
    fn count(self) -> int
    fn on(self, k: int) -> bool
    fn bump(self, k: int)
}
class G { g: float, n: int }
class H { g: float, m: int }
class K { a: float, b: float, c: float, n: int }
impl Tick for G {
    fn tick(self, x: float) -> float => x * self.g
    fn count(self) -> int => self.n
    fn on(self, k: int) -> bool => k > self.n
    fn bump(self, k: int) { self.n = self.n + k }
}
impl Tick for H {
    fn tick(self, x: float) -> float => x + self.g
    fn count(self) -> int => self.m * 2
    fn on(self, k: int) -> bool => k < self.m
    fn bump(self, k: int) { self.m = self.m + k }
}
impl Tick for K {
    fn tick(self, x: float) -> float => x - self.a - self.b - self.c
    fn count(self) -> int => self.n + 100
    fn on(self, k: int) -> bool => self.n == k
    fn bump(self, k: int) { self.n = self.n - k }
}
class Chain { a: Tick, b: Tick, v: float, n: int }
class Many { ts: List[Tick], v: float }
class Nest { c: Chain, t: Tick }
fn make_g() -> Tick { return G { g: 2.5, n: 3 } }
fn make_h() -> Tick { return H { g: -0.75, m: 4 } }
fn make_k() -> Tick { return K { a: 0.5, b: 0.25, c: 0.125, n: 7 } }
fn make_chain() -> Chain { return Chain { a: G { g: 2.0, n: 1 }, b: H { g: 1.5, m: 2 }, v: 0.0, n: 0 } }
fn make_chain2() -> Chain { return Chain { a: K { a: 1.0, b: 2.0, c: 3.0, n: 5 }, b: G { g: 0.5, n: 9 }, v: 0.0, n: 0 } }
fn make_many() -> Many {
    return Many { ts: [G { g: 1.5, n: 1 }, H { g: 0.5, m: 2 }, K { a: 1.0, b: 1.0, c: 1.0, n: 3 }, G { g: 2.0, n: 4 }], v: 0.0 }
}
fn make_nest() -> Nest { return Nest { c: Chain { a: H { g: 1.0, m: 1 }, b: G { g: 4.0, n: 2 }, v: 0.0, n: 0 }, t: K { a: 0.0, b: 0.0, c: 1.0, n: 1 } } }

fn seeded_tick(seed: int) -> Tick {
    let k = float(seed % 7) * 0.25
    match seed % 3 {
        0 => { return G { g: 1.0 + k, n: seed % 5 } }
        1 => { return H { g: k - 1.0, m: seed % 4 } }
        _ => { return K { a: k, b: 0.5, c: -k, n: seed % 6 } }
    }
}
fn seeded_chain(seed: int) -> Chain {
    return Chain { a: seeded_tick(seed), b: seeded_tick(seed + 1), v: 0.0, n: 0 }
}
fn through_field(c: Chain, x: float) -> float {
    let a = c.a.tick(x)
    let b = c.b.tick(a)
    c.v = b
    c.n = c.a.count() + c.b.count()
    return b
}
fn through_param(t: Tick, x: float) -> float { return t.tick(x) }
fn through_two_params(a: Tick, b: Tick, c: bool) -> float {
    let t = if c { a } else { b }
    return t.tick(1.0)
}
fn bool_and_unit(t: Tick, k: int) -> int {
    t.bump(k)
    if t.on(k) { return t.count() }
    return -t.count()
}
fn over_a_list(m: Many, x: float) -> float {
    let mut a = 0.0
    let mut i = 0
    while i < m.ts.len() {
        a += m.ts[i].tick(x)
        i += 1
    }
    m.v = a
    return a
}
fn nested(n: Nest, x: float) -> float {
    let y = n.c.a.tick(x) + n.t.tick(x)
    return through_param(n.c.b, y)
}
fn in_a_loop(c: Chain, trips: int) -> float {
    let mut a = 0.0
    for i in 0..trips { a += c.a.tick(float(i)) + float(c.b.count()) }
    return a
}
"#;

/// The roots of [`SRC`], and the constructors the differential runner builds their arguments with.
pub(super) const ROOTS: [&str; 7] = [
    "through_field",
    "through_param",
    "through_two_params",
    "bool_and_unit",
    "over_a_list",
    "nested",
    "in_a_loop",
];
pub(super) const MAKERS: [&str; 4] = ["seeded_chain", "seeded_tick", "make_many", "make_nest"];

fn harness() -> Harness {
    Harness::new(
        SRC,
        &[
            "through_field",
            "through_param",
            "through_two_params",
            "bool_and_unit",
            "over_a_list",
            "nested",
            "in_a_loop",
        ],
    )
}

#[test]
fn a_call_through_an_interface_field_runs_the_implementation_of_the_class() {
    let mut h = harness();
    for make in ["make_chain", "make_chain2"] {
        for &x in &FLOATS {
            let (a, b) = (h.make(make), h.make(make));
            let got = h.check_state(
                "through_field",
                &Arg::Ref(a),
                &Arg::Ref(b),
                &[Arg::Float(x)],
            );
            assert!(matches!(got, Outcome::Float(_)), "{got:?}");
        }
    }
}

#[test]
fn a_call_through_a_parameter_dispatches_on_the_class_of_each_value() {
    let mut h = harness();
    let mut seen = std::collections::BTreeSet::new();
    for make in ["make_g", "make_h", "make_k"] {
        for &x in &FLOATS {
            let t = h.make(make);
            let got = h.check("through_param", &[Arg::Ref(t), Arg::Float(x)]);
            let Outcome::Float(bits) = got else {
                panic!("{got:?}")
            };
            seen.insert((make, bits == f64::NAN.to_bits()));
        }
    }
    // Three classes ran, so a chain that stopped at the first arm (or the last) would have been
    // caught by the comparison above; this pins that all three were exercised.
    assert!(
        seen.iter()
            .map(|(m, _)| *m)
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            == 3
    );
}

#[test]
fn a_site_that_sees_two_classes_and_methods_of_every_result_shape() {
    let mut h = harness();
    for (ma, mb) in [
        ("make_g", "make_h"),
        ("make_h", "make_k"),
        ("make_k", "make_g"),
    ] {
        for c in [true, false] {
            let (a, b) = (h.make(ma), h.make(mb));
            h.check(
                "through_two_params",
                &[Arg::Ref(a), Arg::Ref(b), Arg::Bool(c)],
            );
        }
    }
    for make in ["make_g", "make_h", "make_k"] {
        for &k in &INTS {
            let (a, b) = (h.make(make), h.make(make));
            let args = |t| [t, Arg::Int(k)];
            let want = h.interpret("bool_and_unit", &args(Arg::Ref(a.clone())));
            let (got, _) = h.run_compiled("bool_and_unit", &args(Arg::Ref(b.clone())));
            assert_eq!(got, want, "{make} {k}");
            // The method that writes a field wrote the same in both.
            let (CoValue::Dyn(da), CoValue::Dyn(db)) = (&a, &b) else {
                panic!("interface values")
            };
            assert_eq!(contents(&da.val), contents(&db.val), "{make} {k}");
        }
    }
}

#[test]
fn a_list_of_interface_values_and_nested_fields() {
    let mut h = harness();
    for &x in &FLOATS {
        let (a, b) = (h.make("make_many"), h.make("make_many"));
        h.check_state("over_a_list", &Arg::Ref(a), &Arg::Ref(b), &[Arg::Float(x)]);
        let (a, b) = (h.make("make_nest"), h.make("make_nest"));
        h.check_state("nested", &Arg::Ref(a), &Arg::Ref(b), &[Arg::Float(x)]);
    }
    for trips in [0, 1, 7, 100] {
        let (a, b) = (h.make("make_chain"), h.make("make_chain"));
        h.check_state("in_a_loop", &Arg::Ref(a), &Arg::Ref(b), &[Arg::Int(trips)]);
    }
}

#[test]
fn an_object_of_a_class_that_is_not_compiled_into_the_dispatch_is_a_fault_with_its_class_id() {
    // `Z` does not implement the interface, so no arm of the chain has its id; the harness hands
    // the compiled function a `Z` where it expects an interface value, which the walk of an
    // activation would never let in (8.3).
    let src = format!("{SRC}\nclass Z {{ q: int }}\nfn make_z() -> Z {{ return Z {{ q: 1 }} }}\n");
    let mut h = Harness::new(&src, &["through_param"]);
    let z = h.make("make_z");
    let CoValue::Obj(o) = &z else {
        panic!("an object")
    };
    let id = u64::from(o.ty().0);
    let (got, io) = h.run_compiled("through_param", &[Arg::Ref(z), Arg::Float(1.0)]);
    let Outcome::Fault(f) = got else {
        panic!("{got:?}")
    };
    assert_eq!(
        (f.code, f.function.as_str()),
        (FAULT_DISPATCH, "through_param")
    );
    assert_eq!(f.line, line_of(&src, "fn through_param"));
    assert_eq!(io.fault.aux, id as i64);
}

/// A class whose method calls the same interface method through a field can run itself again:
/// the dispatch has an arm for every implementation, so the call graph has a cycle, which the
/// stack bound refuses (7.4.8). The refusal names the line of the interface call that closes it.
#[test]
fn recursion_through_an_interface_call_is_refused_at_that_call() {
    let src = "interface P { fn run(self, x: float) -> float }\n\
               class Leaf { g: float }\n\
               class Wrap { inner: P, g: float }\n\
               impl P for Leaf { fn run(self, x: float) -> float => x * self.g }\n\
               impl P for Wrap {\n\
               \x20   fn run(self, x: float) -> float {\n\
               \x20       let y = x + 1.0\n\
               \x20       return self.inner.run(y) * self.g\n\
               \x20   }\n\
               }\n\
               fn top(w: Wrap, x: float) -> float { return w.run(x) }\n";
    let r = super::tests::refusal(src, "top");
    assert!(r.reason.contains("recursion"), "{r}");
    assert_eq!(
        (r.function.as_str(), r.line),
        ("Wrap.run", line_of(src, "self.inner.run")),
        "{r}"
    );
    assert!(r.op.starts_with("CallDyn"), "{r}");
}

/// The 1-based line of the first line of `src` that contains `needle`.
fn line_of(src: &str, needle: &str) -> u32 {
    src.lines()
        .position(|l| l.contains(needle))
        .expect("the line") as u32
        + 1
}

/// Default bodies: `twice` and `four` are written once in the interface, so one compiled body
/// serves every class that does not override them, its `Self` dispatching on the class id.
const DEFAULTS: &str = r#"
interface Osc {
    fn tick(self, x: float) -> float
    fn twice(self, x: float) -> float => self.tick(self.tick(x))
    fn four(self, x: float) -> float => self.twice(self.twice(x))
    fn scaled(self, x: float, k: int) -> float => self.tick(x) * float(k)
}
class A { g: float }
class B { g: float, n: int }
class C { g: float }
impl Osc for A { fn tick(self, x: float) -> float => x * self.g }
impl Osc for B {
    fn tick(self, x: float) -> float => x + self.g
    fn twice(self, x: float) -> float => x - float(self.n)
}
impl Osc for C { fn tick(self, x: float) -> float => x / self.g }
class Rack { a: Osc, b: Osc, c: Osc, direct: A }
fn make_rack() -> Rack { return Rack { a: A { g: 1.5 }, b: B { g: 0.5, n: 3 }, c: C { g: 4.0 }, direct: A { g: -2.0 } } }
fn through_dyn(r: Rack, x: float) -> float {
    return r.a.twice(x) + r.b.twice(x) + r.c.twice(x) + r.a.four(x) + r.b.four(x) + r.c.four(x)
}
fn scaled(r: Rack, x: float, k: int) -> float { return r.a.scaled(x, k) + r.b.scaled(x, k) + r.c.scaled(x, k) }
fn direct_default(r: Rack, x: float) -> float { return r.direct.twice(x) + r.direct.four(x) }
"#;

#[test]
fn a_default_body_is_one_compiled_function_that_dispatches_on_the_class() {
    let mut h = Harness::new(DEFAULTS, &["through_dyn", "scaled", "direct_default"]);
    for &x in &FLOATS {
        let (a, b) = (h.make("make_rack"), h.make("make_rack"));
        h.check_state("through_dyn", &Arg::Ref(a), &Arg::Ref(b), &[Arg::Float(x)]);
        let (a, b) = (h.make("make_rack"), h.make("make_rack"));
        h.check_state(
            "direct_default",
            &Arg::Ref(a),
            &Arg::Ref(b),
            &[Arg::Float(x)],
        );
        for k in [-3, 0, 5] {
            let (a, b) = (h.make("make_rack"), h.make("make_rack"));
            h.check_state(
                "scaled",
                &Arg::Ref(a),
                &Arg::Ref(b),
                &[Arg::Float(x), Arg::Int(k)],
            );
        }
    }
}

/// `Self` beyond the receiver: a parameter and a result of type `Self` are objects of the
/// receiver's class, so the one body serves every class as a body per class would (design 6.5):
/// a class object passed as a `Self` parameter, a `Self` value passed to the class's own method
/// that takes its class, and a `Self` result read as an object of the caller's class.
const SELF_TYPES: &str = r#"
interface Mix {
    fn level(self) -> float
    fn blend(self, o: Self) -> float => self.level() + o.level() * 0.5
    fn pick(self, o: Self) -> Self => o
    fn mine(self, o: Self) -> float => self.pick(o).level() - self.weigh(o)
    fn weigh(self, o: Self) -> float
}
class A { g: float }
class B { g: float, n: int }
impl Mix for A {
    fn level(self) -> float => self.g
    fn weigh(self, o: A) -> float => o.g * 2.0
}
impl Mix for B {
    fn level(self) -> float => self.g + float(self.n)
    fn pick(self, o: B) -> B { return self }
    fn weigh(self, o: B) -> float => float(o.n)
}
class Pair { a: A, a2: A, b: B, b2: B, m: Mix, m2: Mix }
fn make_pair() -> Pair {
    return Pair { a: A { g: 1.5 }, a2: A { g: -4.0 }, b: B { g: 0.25, n: 3 }, b2: B { g: 2.0, n: -7 }, m: A { g: 8.0 }, m2: B { g: 1.0, n: 2 } }
}
fn direct(p: Pair, x: float) -> float {
    return p.a.blend(p.a2) + p.b.blend(p.b2) * x + p.a.pick(p.a2).g + p.b.pick(p.b2).g
}
fn through_dyn(p: Pair, x: float) -> float { return p.m.level() * x + p.m2.level() }
fn bound(p: Pair) -> float { return p.a.mine(p.a2) + p.b.mine(p.b2) }
"#;

#[test]
fn self_parameters_and_results_of_a_default_body_are_objects_of_the_receivers_class() {
    let mut h = Harness::new(SELF_TYPES, &["direct", "through_dyn", "bound"]);
    for &x in &FLOATS {
        for name in ["direct", "through_dyn"] {
            let (a, b) = (h.make("make_pair"), h.make("make_pair"));
            h.check_state(name, &Arg::Ref(a), &Arg::Ref(b), &[Arg::Float(x)]);
        }
    }
    let (a, b) = (h.make("make_pair"), h.make("make_pair"));
    let got = h.check_state("bound", &Arg::Ref(a), &Arg::Ref(b), &[]);
    // `A.mine`: pick is the default (`a2`, -4.0) minus `a2.g * 2`; `B.mine`: B's pick (`self`,
    // 0.25 + 3) minus `b2.n`.
    assert_eq!(
        got,
        Outcome::Float(((-4.0 - -8.0) + (3.25 - -7.0f64)).to_bits())
    );
}

// ---- hook mode ----

/// In hook mode (design 7.6) every load of the graph is hooked, the loads of a `Dyn` call
/// included: the field's `Value` payload (the `DynVal`), the payload of the `DynVal`'s own `val`
/// (the class object), and the class id the dispatch compares; then the callee's own entry,
/// reads and exit.
#[test]
fn a_dyn_call_hooks_the_interface_value_the_class_object_and_the_class_id() {
    use super::tests_tsan::{Ev, ct, entry, hooked, inline_field, r, record, shape, word};
    let src = r#"
interface Tick { fn tick(self, x: float) -> float }
class G { g: float }
class H { g: float }
impl Tick for G { fn tick(self, x: float) -> float => x * self.g }
impl Tick for H { fn tick(self, x: float) -> float => x + self.g }
class Box { t: Tick }
fn make_box() -> Box { return Box { t: H { g: 0.5 } } }
fn run(b: Box, x: float) -> float { return b.t.tick(x) }
"#;
    let mut h = hooked(src, &["run"]);
    let b = h.make("make_box");
    h.keep(&b);
    let c = ct();
    let CoValue::Obj(bo) = &b else {
        panic!("an object")
    };
    let box_addr = Rc::as_ptr(bo) as usize;
    // The `Dyn` field's payload word is the `Rc` of the `DynVal`; its object is `rc_data` on.
    let field = inline_field(box_addr, 0);
    let dynv = word(field) + c.rc_data as usize;
    let inner_at = dynv + (c.dyn_val + c.value_word) as usize;
    let obj = word(inner_at) + c.rc_data as usize;
    let CoValue::Dyn(d) = bo.snapshot()[0].clone() else {
        panic!("a Dyn field")
    };
    let CoValue::Obj(inner) = &d.val else {
        panic!("a class object")
    };
    assert_eq!(
        obj,
        Rc::as_ptr(inner) as usize,
        "the address the test derives"
    );
    let cls = obj + c.class_ty as usize;
    // `H` is the second class, so the first arm (G) misses and the second calls `H.tick`, whose
    // one read is its field.
    let g = inline_field(obj, 0);
    let (out, log, _) = record(&h, "run", &[Arg::Ref(b.clone()), Arg::Float(2.0)]);
    assert_eq!(out, Outcome::Float(2.5f64.to_bits()));
    assert_eq!(
        shape(&log),
        [
            entry(),
            r(8, field),
            r(8, inner_at),
            r(4, cls),
            entry(),
            r(8, g),
            Ev::Exit,
            Ev::Exit
        ]
    );
}

// ---- the budget ----

/// A call through an interface runs one implementation, so the budget hint of a function that
/// makes one is that of the costliest implementation (each of the three numbers at its largest),
/// not the sum and not the first.
#[test]
fn the_hint_of_a_dyn_call_is_the_costliest_implementation() {
    use super::tests::Setup;
    use super::{BudgetPolicy, Options};
    let src = r#"
interface Tick { fn tick(self, x: float) -> float }
class A { g: float }
class B { g: float }
class C { g: float }
impl Tick for A {
    fn tick(self, x: float) -> float {
        let mut a = 0.0
        for i in 0..3 { a += x }
        return a
    }
}
impl Tick for B {
    fn tick(self, x: float) -> float {
        let mut a = 0.0
        for i in 0..20 { a += x }
        return a
    }
}
impl Tick for C {
    fn tick(self, x: float) -> float {
        let mut a = 0.0
        for i in 0..7 { a += x }
        return a
    }
}
fn via_dyn(t: Tick) -> float { return t.tick(1.0) }
fn direct_a(a: A) -> float { return a.tick(1.0) }
fn direct_b(b: B) -> float { return b.tick(1.0) }
fn direct_c(c: C) -> float { return c.tick(1.0) }
"#;
    let setup = Setup {
        options: Options {
            budget_policy: BudgetPolicy {
                safety: 1,
                ..BudgetPolicy::default()
            },
            ..Options::default()
        },
        ..Setup::default()
    };
    let roots = ["via_dyn", "direct_a", "direct_b", "direct_c"];
    let h = Harness::build(&setup, src, &roots).expect("compiles");
    let hint = |n: &str| h.compiled.budget[&h.fn_id(n)];
    assert!(hint("direct_a").base < hint("direct_c").base);
    assert!(hint("direct_c").base < hint("direct_b").base);
    assert_eq!(hint("via_dyn"), hint("direct_b"));
}
