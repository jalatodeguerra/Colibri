//! Row 12, part 1: `activate` (real-time design 8.3, tests of 7.6): the ownership walk and the
//! tag check, the private frozen copies, the guard restore after a fault, `Option[C]`
//! normalisation. Compiled code runs through the harness of `tests.rs`.

use std::rc::Rc;

use colibri_check::types::{BUFFER_TYPE, Ty};
use colibri_core::buf::{BufObj, ElemKind};
use colibri_core::heap::{ClassObj, ListObj, freeze_deep};
use colibri_core::release::Release;
use colibri_core::sync::{AtomicCell, KIND_BOOL, SyncHandle};
use colibri_core::value::Value as CoValue;
use colibri_rt_abi::{FAULT_FROZEN_WRITE, FAULT_HELD_LIST, FAULT_NONE};

use super::tests::{Arg, Harness, Outcome};
use crate::activate::{
    ActivateError, ActivateOptions, Activation, Reason, activate, check_handle_param,
};

/// The top bit of a list guard's `iterations`: frozen.
const FROZEN_BIT: u32 = 1 << 31;

pub(super) const PROC: &str = r#"
class Inner { a: float, b: int }
class Voice { gain: float, buf: List[float], inner: Inner, next: Voice? }
class Proc {
    gain: float
    xs: List[float]
    table: List[float]
    voices: List[Voice]
    name: str
    count: int
}
const TABLE = [0.5, 0.25, 0.125]
fn voice(g: float) -> Voice {
    return Voice { gain: g, buf: [g, g], inner: Inner { a: g, b: 1 }, next: none }
}
fn make() -> Proc {
    // Built through locals: every one leaves a clone in a register of the finished call.
    let a = voice(1.0)
    let b = voice(2.0)
    let vs = [a, b]
    let xs = [1.0, 2.0, 3.0, 4.0]
    // `a` and `b` are read after the list was built: the registers keep their objects.
    let g = a.gain * b.gain * 0.25
    return Proc { gain: g, xs: xs, table: TABLE, voices: vs, name: "p", count: 0 }
}
fn process(p: Proc, x: float) -> float {
    let mut acc = 0.0
    for i in 0..p.xs.len() { p.xs[i] = p.xs[i] * p.gain + x }
    for i in 0..p.table.len() { acc += p.table[i] }
    p.count += 1
    return acc + p.xs[0]
}
fn put_table(p: Proc, v: float) { p.table[0] = v }
fn put_xs(p: Proc, v: float) { p.xs[0] = v }
fn tick(a: Atomic[int], p: ParamValues, n: int) -> int { return n }
fn boom(p: Proc, d: int) -> int { return p.count / d }
fn table() -> List[float] { return TABLE }

class Twin { a: List[float], b: List[float] }
fn make_twin() -> Twin { return Twin { a: TABLE, b: TABLE } }
class Cfg { k: List[float], inner: Inner }
class Holder { cfg: Cfg, n: int }
fn make_holder() -> Holder {
    let k = [1.0, 2.0]
    let c = Cfg { k: k, inner: Inner { a: 1.0, b: 2 } }
    return Holder { cfg: c, n: 0 }
}
class Named { s: str, f: float }
class HolderN { c: Named, n: int }
fn make_named() -> HolderN { return HolderN { c: Named { s: "abc", f: 1.0 }, n: 0 } }
class Chain { v: float, next: Chain?, other: Chain? }
fn make_chain() -> Chain {
    let b = Chain { v: 2.0, next: none, other: none }
    return Chain { v: 1.0, next: some(b), other: none }
}
class Syn { a: Atomic[int], p: ParamValues, l: List[Atomic[float]] }
fn make_syn() -> Syn {
    return Syn { a: Atomic[int](1), p: ParamValues(4), l: [Atomic[float](0.5), Atomic[float](1.5)] }
}
class Msg { id: int, gain: float }
class Rings { q: Ring[int], m: Ring[Msg] }
fn make_rings() -> Rings { return Rings { q: Ring[int](capacity: 4), m: Ring[Msg](capacity: 2) } }
fn feed(q: Ring[int], m: Ring[Msg]) -> int { return q.try_pop_or(0) }
class Chans { s: BufferSlot[int], q: Ring[int] }
fn make_chans() -> Chans { return Chans { s: BufferSlot[int](), q: Ring[int](capacity: 4) } }
fn tap(c: Chans) -> int { return c.s.current()[0] * 100 + c.q.try_pop_or(-1) }
class Slots { w: BufferSlot[float], i: BufferSlot[int], again: BufferSlot[float] }
fn make_slots() -> Slots {
    let s = BufferSlot[float]()
    return Slots { w: s, i: BufferSlot[int](), again: s }
}
fn read_for(s: BufferSlot[float], i: BufferSlot[int]) -> bool { return s.swapped() }
class BufHold { b: Buffer[float], f: Buffer[f32] }
fn make_buf() -> BufHold { return BufHold { b: Buffer[float](4), f: Buffer[f32](4) } }
class CfgB { buf: Buffer[float], n: int }
class OuterB { c: CfgB }
fn make_outer_b() -> OuterB { return OuterB { c: CfgB { buf: Buffer[float](4), n: 1 } } }
let mut stash: Proc? = none
fn stash_it(p: Proc) { stash = some(p) }
fn unstash() { stash = none }

struct P { a: int }
enum E { A, B }
fn c_map() -> Map[int, int] {
    let m = Map[int, int]()
    m[1] = 2
    return m
}
fn c_set() -> Set[int] {
    let s = Set[int]()
    s.add(1)
    return s
}
fn c_struct() -> P { return P { a: 1 } }
fn c_tuple() -> (int, int) { return (1, 2) }
fn c_enum() -> E { return E.A }
fn c_fn() -> fn(int) -> int { return fn(x) => x + 1 }
fn c_fns() -> List[fn(int) -> int] { return [fn(x) => x + 1] }
fn c_buf() -> Buffer[float] { return Buffer[float](4) }
fn c_floats() -> List[float] { return [1.0, 2.0] }

interface Gain { fn apply(self, x: float) -> float }
interface Mix { fn mix(self, x: float) -> float }
class Half { k: float }
impl Gain for Half { fn apply(self, x: float) -> float => x * self.k }
impl Mix for Half { fn mix(self, x: float) -> float => x + self.k }
class Other { k: float }
impl Gain for Other { fn apply(self, x: float) -> float => x + self.k }
class Chainer { g: Gain, n: int }
fn make_dyn_root() -> Gain { return Half { k: 0.5 } }
fn make_chainer() -> Chainer { return Chainer { g: Half { k: 0.5 }, n: 1 } }
fn make_chainer_other() -> Chainer { return Chainer { g: Other { k: 0.5 }, n: 1 } }
fn mix_of() -> Mix { return Half { k: 1.0 } }
"#;

/// Drop hooks and a `Clone` that count themselves.
const HOOKS: &str = r#"
let mut drops = 0
let mut clones = 0
class Tracked { n: int }
impl Clone for Tracked {
    fn clone(self) -> Tracked {
        clones += 1
        return Tracked { n: self.n }
    }
}
class P2 { xs: List[int], t: Tracked }
impl Drop for P2 {
    fn drop(self) {
        self.xs.push(1)
        drops += 1
    }
}
fn make2() -> P2 {
    let xs = [1, 2, 3]
    return P2 { xs: xs, t: Tracked { n: 7 } }
}
fn drops_seen() -> int { return drops }
let mut hk_drops = 0
class Hk { n: int }
impl Drop for Hk {
    fn drop(self) { hk_drops += 1 }
}
class OuterH { h: Hk, hs: List[Hk], n: int }
fn make_outer_h() -> OuterH { return OuterH { h: Hk { n: 1 }, hs: [Hk { n: 2 }], n: 0 } }
fn hk_drops_seen() -> int { return hk_drops }
fn clones_seen() -> int { return clones }
fn clone_it(t: Tracked) -> Tracked { return t.clone() }
fn noop() -> int { return 1 }
"#;

/// Runs a function of the program that takes nothing and gives a fresh object, without the
/// harness keeping a reference (`Harness::make` records one to release it, which the count check
/// would see).
fn build(h: &mut Harness, name: &str) -> CoValue {
    let id = h.fn_id(name);
    h.machine
        .call(&mut h.fiber, id, Vec::new())
        .unwrap_or_else(|p| panic!("{name}: {}", p.message))
}

fn go(h: &mut Harness, root: CoValue) -> Result<Activation, ActivateError> {
    act_with(h, root, ActivateOptions::default())
}

fn act_with(
    h: &mut Harness,
    root: CoValue,
    opts: ActivateOptions<'_>,
) -> Result<Activation, ActivateError> {
    activate(&mut h.machine, &mut h.fiber, &h.program, root, opts)
}

fn obj(v: &CoValue) -> &Rc<ClassObj> {
    let CoValue::Obj(o) = v else {
        panic!("not an object: {v:?}")
    };
    o
}

fn list(v: &CoValue) -> &Rc<ListObj> {
    let CoValue::List(l) = v else {
        panic!("not a list: {v:?}")
    };
    l
}

/// Replaces field `i` of an object, releasing the old value through the machine (an object may
/// only die that way).
fn set(h: &mut Harness, o: &CoValue, i: usize, v: CoValue) {
    if let Ok(old) = obj(o).set_field(i, v) {
        h.machine.release_in_entry(old);
    }
}

/// The same for element `i` of a list.
fn put(h: &mut Harness, l: &CoValue, i: i64, v: CoValue) {
    if let Ok(old) = list(l).write_back(i, v) {
        h.machine.release_in_entry(old);
    }
}

fn field(o: &CoValue, i: usize) -> CoValue {
    obj(o).field(i).expect("a field")
}

#[test]
fn a_graph_built_through_locals_activates_and_runs_compiled() {
    let mut h = Harness::new(PROC, &["process", "boom"]);
    let root = build(&mut h, "make");
    let act = go(&mut h, root).expect("the walk passes");
    let st = act.stats();
    // Proc, Voice x2, Inner x2, and the lists: xs, voices, two bufs, and the table's copy.
    assert_eq!(st.copies, 1, "{st:?}");
    assert_eq!(st.lists, 5, "{st:?}");
    let root = act.root().expect("live").clone();
    let (out, io) = h.run_compiled("process", &[Arg::Ref(root.clone()), Arg::Float(1.0)]);
    assert!(matches!(out, Outcome::Float(_)), "{out:?}");
    assert_eq!(io.fault.code, FAULT_NONE);
    assert_eq!(field(&root, 5).clone(), CoValue::Int(1));
    drop(root);
    act.deactivate(&mut h.machine);
}

/// A program with one class `Proc` that has the one field `decl` (and `n: int` before it), made
/// with `init`; `extra` is declared before it. The error `activate` gives for it.
fn refusal(decl: &str, init: &str, extra: &str) -> ActivateError {
    let src = format!(
        "{extra}\nclass Proc {{ n: int, {decl} }}\nfn make() -> Proc {{ return Proc {{ n: 1, {init} }} }}\nfn noop() -> int {{ return 1 }}\n"
    );
    let mut h = Harness::new(&src, &["noop"]);
    let root = build(&mut h, "make");
    go(&mut h, root).expect_err(&format!("`{decl}` must be refused"))
}

#[test]
fn what_the_design_refuses_is_refused_by_type_with_the_path() {
    let cases: [(&str, &str, &str, &str); 9] = [
        ("f: fn(int) -> int", "f: fn(x) => x + 1", "", "closure"),
        ("m: Map[int, int]", "m: Map[int, int]()", "", "map"),
        ("s: Set[int]", "s: Set[int]()", "", "set"),
        (
            "p: P",
            "p: P { a: 1 }",
            "struct P { a: int }",
            "struct value",
        ),
        ("t: (int, int)", "t: (1, 2)", "", "tuple value"),
        ("e: E", "e: E.A", "enum E { A, B }", "enum value"),
        ("c: Channel[int]", "c: Channel[int]()", "", "Channel"),
        ("x: Mutex[int]", "x: Mutex(1)", "", "Mutex"),
        (
            "parent: weak Node",
            "parent: Node { n: 1 }",
            "class Node { n: int }",
            "weak reference",
        ),
    ];
    for (decl, init, extra, what) in cases {
        let e = refusal(decl, init, extra);
        let name = decl.split(':').next().unwrap();
        assert_eq!(e.path, format!("root.{name}"), "{decl}: {e}");
        match &e.reason {
            Reason::Refused(w) => assert!(w.contains(what), "{decl}: {e}"),
            other => panic!("{decl}: {other:?}"),
        }
    }
    // Not a refusal of a kind but of the shape: an `Option` of a scalar, a generic class.
    let e = refusal("o: int?", "o: some(3)", "");
    assert_eq!(
        (e.path.as_str(), &e.reason),
        ("root.o", &Reason::OptionPayload)
    );
    let e = refusal("o: int?", "o: none", "");
    assert_eq!(
        e.reason,
        Reason::OptionPayload,
        "by the declared type, whatever it holds"
    );
    let e = refusal("b: Box[int]", "b: Box { v: 1 }", "class Box[T] { v: T }");
    assert_eq!(e.path, "root.b");
    assert!(
        matches!(&e.reason, Reason::GenericClass(n) if n == "Box"),
        "{e}"
    );
}

#[test]
fn a_value_that_is_not_what_the_field_promises_is_refused() {
    let mut h = Harness::new(PROC, &["process", "put_table", "put_xs", "tick"]);
    // (what to poke, the error's path, a test of the reason)
    type Poke = (
        &'static str,
        fn(&mut Harness, &CoValue),
        &'static str,
        fn(&Reason) -> bool,
    );
    let cases: [Poke; 9] = [
        (
            "an int in a float field",
            |h, r| set(h, r, 0, CoValue::Int(1)),
            "root.gain",
            |r| {
                matches!(
                    r,
                    Reason::WrongTag {
                        found: "an integer",
                        ..
                    }
                )
            },
        ),
        (
            "a float in an int field",
            |h, r| set(h, r, 5, CoValue::Float(1.0)),
            "root.count",
            |r| {
                matches!(
                    r,
                    Reason::WrongTag {
                        found: "a `float`",
                        ..
                    }
                )
            },
        ),
        (
            "an int in a str field",
            |h, r| set(h, r, 4, CoValue::Int(1)),
            "root.name",
            |r| matches!(r, Reason::WrongTag { .. }),
        ),
        (
            "an int element of a list of floats",
            |h, r| put(h, &field(r, 1), 2, CoValue::Int(5)),
            "root.xs[2]",
            |r| {
                matches!(
                    r,
                    Reason::WrongTag {
                        found: "an integer",
                        ..
                    }
                )
            },
        ),
        (
            "an object of another class",
            |h, r| {
                let v1 = list(&field(r, 3)).get(1).unwrap();
                let other = list(&field(r, 3)).get(0).unwrap();
                set(h, &v1, 2, other);
            },
            "root.voices[1].inner",
            |r| matches!(r, Reason::WrongClass { expected, found } if expected == "Inner" && found == "Voice"),
        ),
        (
            "a host object",
            |h, r| {
                let host = CoValue::Host(Rc::new(colibri_core::hostheap::HostRef {
                    ty: colibri_check::types::TypeId(0),
                    index: 0,
                    generation: 0,
                }));
                set(h, r, 0, host);
            },
            "root.gain",
            |r| matches!(r, Reason::Refused(w) if w.contains("host")),
        ),
        (
            "a weak reference",
            |h, r| set(h, r, 0, CoValue::Weak(std::rc::Weak::new())),
            "root.gain",
            |r| matches!(r, Reason::Refused(w) if w.contains("weak")),
        ),
        (
            "a plain object where `Voice?` is declared",
            |h, r| {
                let v = list(&field(r, 3)).get(0).unwrap();
                let w = list(&field(r, 3)).get(1).unwrap();
                set(h, &v, 3, w);
            },
            "root.voices[0].next",
            |r| matches!(r, Reason::WrongTag { .. }),
        ),
        (
            "a list where a float is declared in a voice",
            |h, r| {
                let v = list(&field(r, 3)).get(0).unwrap();
                set(h, &v, 0, CoValue::list(vec![]));
            },
            "root.voices[0].gain",
            |r| {
                matches!(
                    r,
                    Reason::WrongTag {
                        found: "a list",
                        ..
                    }
                )
            },
        ),
    ];
    for (what, poke, path, ok) in cases {
        let root = build(&mut h, "make");
        poke(&mut h, &root);
        let e = go(&mut h, root).expect_err(what);
        assert_eq!(e.path, path, "{what}: {e}");
        assert!(ok(&e.reason), "{what}: {e}");
    }
    // The harness is still good for the next graph: nothing was left behind.
    let root = build(&mut h, "make");
    go(&mut h, root)
        .expect("a clean graph")
        .deactivate(&mut h.machine);
}

fn call(h: &mut Harness, name: &str, args: Vec<CoValue>) -> CoValue {
    let id = h.fn_id(name);
    h.machine
        .call(&mut h.fiber, id, args)
        .unwrap_or_else(|p| panic!("{name}: {}", p.message))
}

fn int_of(h: &mut Harness, name: &str) -> i64 {
    match call(h, name, Vec::new()) {
        CoValue::Int(i) => i,
        other => panic!("{name}: {other:?}"),
    }
}

fn proc_harness() -> Harness {
    Harness::new(PROC, &["process", "put_table", "put_xs"])
}

// ---- quiesce, as `activate` uses it ----

#[test]
fn stale_registers_are_cleared_before_the_walk() {
    let mut h = proc_harness();
    let root = build(&mut h, "make");
    // The interpreter of today leaves no clone in a dead register when a call returns (a debug
    // build asserts it at every `Return`), so the stale values are planted where a call that did
    // not run to its end, the native tier or a held temporary would leave them: a dead register
    // and `fiber.temps`.
    let voice = list(&field(&root, 3)).get(0).unwrap();
    let xs = field(&root, 1);
    h.fiber.regs.resize(8, CoValue::Unit);
    h.fiber.regs[5] = voice;
    h.fiber.temps.push(xs);
    let stale = |h: &Harness| {
        h.fiber
            .regs
            .iter()
            .chain(h.fiber.temps.iter())
            .filter(|v| !crate::fiber::is_scalar_value(v))
            .count()
    };
    assert_eq!(stale(&h), 2);
    let act = go(&mut h, root).expect("quiesce clears them, so the counts are exact");
    assert_eq!(stale(&h), 0, "every register is a scalar or ()");
    act.deactivate(&mut h.machine);
}

// ---- ownership ----

#[test]
fn nothing_outside_the_graph_may_hold_a_node() {
    let mut h = proc_harness();
    // A reference to a nested node.
    let root = build(&mut h, "make");
    let keep = list(&field(&root, 3)).get(1).unwrap();
    let e = go(&mut h, root).expect_err("an outside reference");
    assert_eq!(e.path, "root.voices[1]");
    assert_eq!(
        e.reason,
        Reason::SharedOutside {
            strong: 2,
            expected: 1
        }
    );
    h.machine.release_in_entry(keep);
    // A weak reference.
    let root = build(&mut h, "make");
    let weak = Rc::downgrade(obj(&list(&field(&root, 3)).get(0).unwrap()));
    let e = go(&mut h, root).expect_err("a weak reference");
    assert_eq!(e.path, "root.voices[0]");
    assert_eq!(e.reason, Reason::WeakReference { weak: 1 });
    drop(weak);
    // The root itself, held by a global.
    let root = build(&mut h, "make");
    call(&mut h, "stash_it", vec![root.clone()]);
    let e = go(&mut h, root).expect_err("a global holds the processor");
    assert_eq!(e.path, "root");
    assert_eq!(
        e.reason,
        Reason::SharedOutside {
            strong: 2,
            expected: 1
        }
    );
    call(&mut h, "unstash", Vec::new());
    // And the same graph without them goes through.
    let root = build(&mut h, "make");
    go(&mut h, root).expect("clean").deactivate(&mut h.machine);
}

#[test]
fn a_list_under_iteration_or_a_borrowed_node_is_refused() {
    let mut h = proc_harness();
    // Iterated: the token holds the guard (a second reference) and the iteration count.
    let root = build(&mut h, "make");
    let token = list(&field(&root, 1)).iter_hold();
    let e = go(&mut h, root).expect_err("iterated");
    assert_eq!(e.path, "root.xs");
    assert_eq!(e.reason, Reason::GuardShared { strong: 2, weak: 0 });
    drop(token);
    // A count that is not zero with nothing else holding the guard.
    let root = build(&mut h, "make");
    list(&field(&root, 1)).guard().restore_words((1, 0));
    let e = go(&mut h, root).expect_err("held");
    assert_eq!(
        e.reason,
        Reason::Held {
            iterations: 1,
            places: 0
        }
    );
    let root = build(&mut h, "make");
    list(&field(&root, 1)).guard().restore_words((0, 2));
    let e = go(&mut h, root).expect_err("a place");
    assert_eq!(
        e.reason,
        Reason::Held {
            iterations: 0,
            places: 2
        }
    );
    // A list whose body is being read or written.
    let root = build(&mut h, "make");
    let xs = list(&field(&root, 1)).clone();
    let e = xs
        .with(|_| go(&mut h, root))
        .expect_err("a list body is borrowed");
    assert_eq!((e.path.as_str(), &e.reason), ("root.xs", &Reason::Borrowed));
    drop(xs);
    // Borrowed: an access to a node is in progress.
    let root = build(&mut h, "make");
    let v0 = list(&field(&root, 3)).get(0).unwrap();
    let e = obj(&v0)
        .with_fields(|_| go(&mut h, root))
        .expect_err("borrowed");
    assert_eq!(
        (e.path.as_str(), &e.reason),
        ("root.voices[0]", &Reason::Borrowed)
    );
    h.machine.release_in_entry(v0);
}

#[test]
fn the_precondition_of_activate_and_the_leak_tracker() {
    let mut h = proc_harness();
    let e = go(&mut h, CoValue::Int(1)).expect_err("not an object");
    assert!(matches!(e.reason, Reason::RootNotAnObject { .. }), "{e}");
    let root = build(&mut h, "make");
    obj(&root).freeze();
    let e = go(&mut h, root).expect_err("frozen");
    assert_eq!(e.reason, Reason::FrozenRoot);
    h.machine.core.set_track_leaks(true);
    let root = build(&mut h, "make");
    let e = go(&mut h, root).expect_err("the debug leak tracker keeps weak references");
    assert_eq!(e.reason, Reason::LeakTracker);
    h.machine.core.set_track_leaks(false);
}

// ---- Option[C] ----

#[test]
fn option_of_a_class_is_normalised_to_some_obj() {
    let mut h = proc_harness();
    let root = build(&mut h, "make_chain");
    // The interpreter's own `some(b)` is already `SomeObj`; the boxed form is the other one.
    let CoValue::SomeObj(b) = field(&root, 1) else {
        panic!("{:?}", field(&root, 1))
    };
    let at = Rc::as_ptr(&b) as usize;
    let boxed = CoValue::option(Some(CoValue::Obj(b)));
    set(&mut h, &root, 2, boxed);
    let act = go(&mut h, root).expect("both forms are accepted");
    let root = act.root().unwrap().clone();
    for i in [1, 2] {
        let CoValue::SomeObj(o) = field(&root, i) else {
            panic!("field {i} is {:?}", field(&root, i))
        };
        assert_eq!(Rc::as_ptr(&o) as usize, at, "field {i}: the one object");
    }
    // The payload's own `next` is `none`, which stays `none`.
    let CoValue::SomeObj(o) = field(&root, 1) else {
        panic!()
    };
    assert!(matches!(field(&CoValue::Obj(o), 1), CoValue::Enum(_)));
    drop(root);
    act.deactivate(&mut h.machine);
}

#[test]
fn a_boxed_option_is_a_node_of_its_own_and_an_outside_holder_is_refused() {
    let mut h = proc_harness();
    // One box shared by two fields: fine, and both become `SomeObj` of the one object.
    let root = build(&mut h, "make_chain");
    let CoValue::SomeObj(b) = field(&root, 1) else {
        panic!()
    };
    let boxed = CoValue::option(Some(CoValue::Obj(Rc::clone(&b))));
    set(&mut h, &root, 1, boxed.clone());
    set(&mut h, &root, 2, boxed);
    drop(b);
    let act1 = go(&mut h, root).expect("one box, two fields");
    act1.deactivate(&mut h.machine);
    // The box held from outside: whoever holds it can read the payload through it.
    let root = build(&mut h, "make_chain");
    let CoValue::SomeObj(b) = field(&root, 1) else {
        panic!()
    };
    let boxed = CoValue::option(Some(CoValue::Obj(Rc::clone(&b))));
    drop(b);
    set(&mut h, &root, 2, boxed.clone());
    let e = go(&mut h, root).expect_err("the box has another owner");
    assert_eq!(e.path, "root.other");
    assert_eq!(
        e.reason,
        Reason::SharedOutside {
            strong: 2,
            expected: 1
        }
    );
    h.machine.release_in_entry(boxed);
    // A box of another class.
    let root = build(&mut h, "make");
    let inner = obj(&list(&field(&root, 3)).get(0).unwrap())
        .field(2)
        .unwrap();
    let chain = build(&mut h, "make_chain");
    set(&mut h, &chain, 2, CoValue::option(Some(inner)));
    let e = go(&mut h, chain).expect_err("an Inner in a `Chain?`");
    assert_eq!(e.path, "root.other");
    assert!(
        matches!(&e.reason, Reason::WrongClass { expected, found } if expected == "Chain" && found == "Inner"),
        "{e}"
    );
    h.machine.release_in_entry(root);
}

// ---- handles and buffers ----

fn syn_handle(kind: u32) -> CoValue {
    let cell = AtomicCell::new(0);
    CoValue::Sync(SyncHandle::atomic(kind, cell).expect("a kind with a cell"))
}

#[test]
fn a_handle_of_the_wrong_kind_is_refused_wherever_it_is() {
    use colibri_core::sync::{KIND_FLOAT, KIND_INT, KIND_PARAMS};
    let mut h = proc_harness();
    let root = build(&mut h, "make_syn");
    let counts = |root: &CoValue| -> Vec<usize> {
        let mut v: Vec<usize> = (0..2)
            .map(|i| match field(root, i) {
                CoValue::Sync(s) => Rc::strong_count(&s) - 1,
                _ => unreachable!(),
            })
            .collect();
        for i in 0..2 {
            let CoValue::Sync(s) = list(&field(root, 2)).get(i).unwrap() else {
                unreachable!()
            };
            v.push(Rc::strong_count(&s) - 1);
        }
        v
    };
    let before = counts(&root);
    let act1 = go(&mut h, root).expect("the handles have the kinds the types say");
    let root = act1.root().unwrap().clone();
    // A handle is a leaf: its count is the Vm's business and nothing changed it.
    assert_eq!(before, counts(&root));
    drop(root);
    act1.deactivate(&mut h.machine);

    type Poke = (
        &'static str,
        fn(&mut Harness, &CoValue),
        &'static str,
        Reason,
    );
    let cases: [Poke; 4] = [
        (
            "an Atomic[bool] where an Atomic[int] is declared",
            |h, r| set(h, r, 0, syn_handle(KIND_BOOL)),
            "root.a",
            Reason::WrongHandleKind {
                expected: KIND_INT,
                found: KIND_BOOL,
            },
        ),
        (
            "an Atomic[int] where ParamValues is declared",
            |h, r| set(h, r, 1, syn_handle(KIND_INT)),
            "root.p",
            Reason::WrongHandleKind {
                expected: KIND_PARAMS,
                found: KIND_INT,
            },
        ),
        (
            "an element of a list of handles",
            |h, r| put(h, &field(r, 2), 1, syn_handle(KIND_INT)),
            "root.l[1]",
            Reason::WrongHandleKind {
                expected: KIND_FLOAT,
                found: KIND_INT,
            },
        ),
        (
            "an int where a handle is declared",
            |h, r| set(h, r, 0, CoValue::Int(3)),
            "root.a",
            Reason::WrongTag {
                expected: "Atomic[int]".to_string(),
                found: "an integer",
            },
        ),
    ];
    for (what, poke, path, reason) in cases {
        let root = build(&mut h, "make_syn");
        poke(&mut h, &root);
        let e = go(&mut h, root).expect_err(what);
        assert_eq!((e.path.as_str(), &e.reason), (path, &reason), "{what}");
    }
}

#[test]
fn the_handle_check_for_a_parameter_reads_the_plan_and_not_the_program() {
    use crate::activate::{ParamPlan, Plan, expectation};
    use colibri_check::types::ATOMIC_TYPE;
    use colibri_core::sync::{KIND_INT, KIND_PARAMS};
    let h = proc_harness();
    let tick = h.fn_id("tick").0;
    // What the build records for the entry `tick(a: Atomic[int], p: ParamValues, n: int)`.
    let mut plan = Plan::from_program(&h.program, &[]).with_entries(&h.program, &[h.fn_id("tick")]);
    // The runner has the record and nothing else: the plan goes through its encoding.
    plan = Plan::decode(&plan.encode()).expect("the plan decodes");
    let good = syn_handle(KIND_INT);
    check_handle_param(&plan, tick, 0, &good).expect("the right kind");
    // The wrong kind for `p: ParamValues`.
    let e = check_handle_param(&plan, tick, 1, &good).expect_err("the wrong kind");
    assert_eq!(
        e.reason,
        Reason::WrongHandleKind {
            expected: KIND_PARAMS,
            found: KIND_INT
        }
    );
    // Not a handle at all.
    let e = check_handle_param(&plan, tick, 0, &CoValue::Int(1)).expect_err("not a handle");
    assert!(
        matches!(&e.reason, Reason::WrongTag { expected, .. } if expected == "Atomic[int]"),
        "{e}"
    );
    // A parameter that is no handle (`n: int`), a parameter and a function the plan lacks.
    let e = check_handle_param(&plan, tick, 2, &good).expect_err("an int is no handle");
    assert!(matches!(e.reason, Reason::UnsupportedHandle(_)), "{e}");
    for (f, i) in [(tick, 3), (tick + 1000, 0)] {
        let e = check_handle_param(&plan, f, i, &good).expect_err("not in the plan");
        assert!(matches!(e.reason, Reason::Object(_)), "{e}");
    }
    // An `Atomic` of a type with no compiled form.
    let ty = Ty::Adt(ATOMIC_TYPE, vec![Ty::Str]);
    plan.entries.insert(
        9999,
        vec![ParamPlan {
            ty: ty.render(&h.program.types),
            expect: expectation(&h.program, &ty),
        }],
    );
    let e = check_handle_param(&plan, 9999, 0, &good).expect_err("no compiled form");
    assert!(matches!(e.reason, Reason::UnsupportedHandle(_)), "{e}");
}

#[test]
fn a_buffer_has_its_element_type_and_none_is_frozen_or_under_a_frozen_root() {
    let mut h = proc_harness();
    let root = build(&mut h, "make_buf");
    go(&mut h, root)
        .expect("buffers of the declared types")
        .deactivate(&mut h.machine);
    // `Buffer[f32]` where `Buffer[float]` is declared.
    let root = build(&mut h, "make_buf");
    let wrong = CoValue::Buf(BufObj::zeroed(ElemKind::F32, 4).unwrap());
    set(&mut h, &root, 0, wrong);
    let e = go(&mut h, root).expect_err("wrong element type");
    assert_eq!(e.path, "root.b");
    assert_eq!(
        e.reason,
        Reason::WrongElem {
            expected: "float",
            found: "f32"
        }
    );
    // A frozen buffer.
    let root = build(&mut h, "make_buf");
    let CoValue::Buf(b) = field(&root, 0) else {
        panic!()
    };
    b.freeze();
    drop(b);
    let e = go(&mut h, root).expect_err("frozen buffer");
    assert_eq!((e.path.as_str(), &e.reason), ("root.b", &Reason::Buffer));
    // A buffer under a frozen object (a `const` or a `Shared`): no frozen buffer in phase 1.
    let root = build(&mut h, "make_outer_b");
    freeze_deep(&field(&root, 0));
    let e = go(&mut h, root).expect_err("a Buffer under a frozen root");
    assert_eq!(
        (e.path.as_str(), &e.reason),
        ("root.c.buf", &Reason::Buffer)
    );
}

// ---- private frozen copies (V3) ----

#[test]
fn a_const_in_the_graph_is_replaced_by_its_own_frozen_copy() {
    let mut h = proc_harness();
    let src = call(&mut h, "table", Vec::new());
    assert!(
        list(&src).guard().is_frozen(),
        "the premise: a const is frozen"
    );
    let src_words = list(&src).guard().words();
    let root = build(&mut h, "make");
    assert!(
        Rc::ptr_eq(list(&field(&root, 2)), list(&src)),
        "shared before activate"
    );
    let act = go(&mut h, root).expect("activates");
    let root = act.root().unwrap().clone();
    let copy = field(&root, 2);
    assert!(
        !Rc::ptr_eq(list(&copy), list(&src)),
        "the graph has a private copy"
    );
    assert_eq!(list(&copy).snapshot(), list(&src).snapshot());
    assert_eq!(list(&copy).guard().words(), (FROZEN_BIT | 1, 0));
    assert_eq!(act.copies().len(), 1);
    // The two guards are different words: the Vm iterating its const changes none of the copy's.
    let hold = list(&src).iter_hold();
    assert_eq!(list(&src).guard().words(), (FROZEN_BIT | 2, 0));
    assert_eq!(list(&copy).guard().words(), (FROZEN_BIT | 1, 0));
    drop(hold);
    // Compiled code reads the copy, and a write to it is a fault.
    let (out, io) = h.run_compiled("process", &[Arg::Ref(root.clone()), Arg::Float(0.0)]);
    assert!(matches!(out, Outcome::Float(_)), "{out:?} {:?}", io.fault);
    let (out, io) = h.run_compiled("put_table", &[Arg::Ref(root.clone()), Arg::Float(5.0)]);
    assert!(
        matches!(out, Outcome::Fault(ref f) if f.code == FAULT_FROZEN_WRITE),
        "{out:?}"
    );
    assert_eq!(io.fault.code, FAULT_FROZEN_WRITE);
    assert_eq!(list(&copy).snapshot(), list(&src).snapshot(), "untouched");
    drop((root, copy));
    act.deactivate(&mut h.machine);
    // The Vm's own const is as it was.
    assert_eq!(list(&src).guard().words(), src_words);
    let again = call(&mut h, "table", Vec::new());
    assert!(Rc::ptr_eq(list(&again), list(&src)));
}

#[test]
fn one_copy_per_source_object_and_the_const_table_shares_it() {
    let mut h = proc_harness();
    let twin = build(&mut h, "make_twin");
    assert!(Rc::ptr_eq(list(&field(&twin, 0)), list(&field(&twin, 1))));
    let src = call(&mut h, "table", Vec::new());
    let ty = Ty::List(Box::new(Ty::Float));
    let opts = ActivateOptions {
        const_roots: vec![(src.clone(), ty)],
        ..Default::default()
    };
    let act = act_with(&mut h, twin, opts).expect("activates");
    let twin = act.root().unwrap().clone();
    assert!(
        Rc::ptr_eq(list(&field(&twin, 0)), list(&field(&twin, 1))),
        "two fields that held the same const hold the same copy"
    );
    assert!(
        Rc::ptr_eq(list(&field(&twin, 0)), list(&act.const_table()[0])),
        "and so does the const table"
    );
    assert_eq!(act.stats().copies, 1);
    assert!(!Rc::ptr_eq(list(&field(&twin, 0)), list(&src)));
    drop((twin, src));
    act.deactivate(&mut h.machine);
}

#[test]
fn a_frozen_subgraph_is_copied_deeply_and_checked_like_the_graph() {
    let mut h = proc_harness();
    let root = build(&mut h, "make_holder");
    let cfg = field(&root, 0);
    freeze_deep(&cfg);
    let (src_k, src_inner) = (field(&cfg, 0), field(&cfg, 1));
    let act = go(&mut h, root).expect("activates");
    let root = act.root().unwrap().clone();
    let c = field(&root, 0);
    assert!(!Rc::ptr_eq(obj(&c), obj(&cfg)));
    assert!(obj(&c).is_frozen());
    let (k, inner) = (field(&c, 0), field(&c, 1));
    assert!(!Rc::ptr_eq(list(&k), list(&src_k)) && !Rc::ptr_eq(obj(&inner), obj(&src_inner)));
    assert!(list(&k).guard().is_frozen() && obj(&inner).is_frozen());
    assert_eq!(act.stats().copies, 3, "{:?}", act.stats());
    drop((root, c, k, inner, cfg, src_k, src_inner));
    act.deactivate(&mut h.machine);

    // A frozen copy is checked like any node: a wrong tag inside it is refused.
    let root = build(&mut h, "make_holder");
    let cfg = field(&root, 0);
    set(&mut h, &field(&cfg, 1), 0, CoValue::Int(1));
    freeze_deep(&cfg);
    let e = act_fail(&mut h, root);
    assert_eq!(e.path, "root.cfg.inner.a");
    assert!(matches!(e.reason, Reason::WrongTag { .. }), "{e}");
    h.machine.release_in_entry(cfg);
}

#[test]
fn a_refusal_gives_back_what_the_copies_shared() {
    let mut h = Harness::new(PROC, &["process"]);
    let root = build(&mut h, "make_named");
    let named = field(&root, 0);
    freeze_deep(&named);
    // A shared leaf: the copy of `Named` holds the same string, one more reference to it.
    let CoValue::Str(s) = field(&named, 0) else {
        panic!("a string")
    };
    // A wrong tag in the root, found after the copy was made.
    set(&mut h, &root, 1, CoValue::Float(1.0));
    let before = Rc::strong_count(&s);
    let e = act_fail(&mut h, root);
    assert!(matches!(e.reason, Reason::WrongTag { .. }), "{e}");
    assert_eq!(
        Rc::strong_count(&s),
        before,
        "the copy's reference to the shared string was released with the refusal"
    );
    h.machine.release_in_entry(named);
}

fn act_fail(h: &mut Harness, root: CoValue) -> ActivateError {
    go(h, root).expect_err("must be refused")
}

#[test]
fn the_copy_runs_no_user_code() {
    let mut h = Harness::new(HOOKS, &["noop"]);
    // Control: the program's `Clone` is live, so a count of 0 below means something.
    let t = build_t(&mut h);
    let c = call(&mut h, "clone_it", vec![t.clone()]);
    assert_eq!(
        int_of(&mut h, "clones_seen"),
        1,
        "the control: `.clone()` runs the impl"
    );
    h.machine.release_in_entry(c);
    h.machine.release_in_entry(t);
    // A frozen object in the graph: copied, with no call of `clone`.
    let root = build(&mut h, "make2");
    freeze_deep(&field(&root, 1));
    let act = go(&mut h, root).expect("activates");
    assert_eq!(act.stats().copies, 1);
    assert_eq!(
        int_of(&mut h, "clones_seen"),
        1,
        "the copy called no `Clone` impl"
    );
    let root = act.root().unwrap().clone();
    assert!(obj(&field(&root, 1)).is_frozen());
    assert_eq!(obj(&field(&root, 1)).field(0), Some(CoValue::Int(7)));
    drop(root);
    act.deactivate(&mut h.machine);
}

fn build_t(h: &mut Harness) -> CoValue {
    let root = build(h, "make2");
    let t = field(&root, 1);
    h.machine.release_in_entry(root);
    t
}

#[test]
fn a_copy_that_something_outside_still_holds_is_refused() {
    let mut h = proc_harness();
    let root = build(&mut h, "make");
    let mut stash: Vec<CoValue> = Vec::new();
    let opts = ActivateOptions {
        after_copies: Some(Box::new(|copies: &[CoValue]| stash.push(copies[0].clone()))),
        ..Default::default()
    };
    // Whatever could hold a copy (a stale register, a callback), the count check sees it.
    let e = act_with(&mut h, root, opts).expect_err("an outside reference to a copy");
    assert_eq!(e.path, "root.table");
    assert!(matches!(e.reason, Reason::SharedOutside { .. }), "{e}");
    assert_eq!(stash.len(), 1);
    // The same activation with no one holding it passes (the control of the mutation test).
    let root = build(&mut h, "make");
    go(&mut h, root)
        .expect("no holder")
        .deactivate(&mut h.machine);
}

#[test]
fn a_const_of_a_refused_kind_is_refused_as_a_const_root() {
    let mut h = proc_harness();
    let ret = |h: &Harness, f: &str| h.program.fns[h.fn_id(f).0 as usize].sig.ret.clone();
    // (function that builds it, the reason's text)
    for (f, what) in [
        ("c_map", "map"),
        ("c_set", "set"),
        ("c_struct", "struct value"),
        ("c_tuple", "tuple value"),
        ("c_enum", "enum value"),
        ("c_fn", "closure"),
    ] {
        let v = call(&mut h, f, Vec::new());
        let ty = ret(&h, f);
        let root = build(&mut h, "make");
        let opts = ActivateOptions {
            const_roots: vec![(v, ty)],
            ..Default::default()
        };
        let e = act_with(&mut h, root, opts).expect_err(f);
        assert_eq!(e.path, "const[0]", "{f}");
        assert!(
            matches!(&e.reason, Reason::Refused(w) if w.contains(what)),
            "{f}: {e}"
        );
    }
    // A list of closures: refused by its declared type, before anything is copied.
    let v = call(&mut h, "c_fns", Vec::new());
    freeze_deep(&v);
    let ty = ret(&h, "c_fns");
    let root = build(&mut h, "make");
    let opts = ActivateOptions {
        const_roots: vec![(v, ty)],
        ..Default::default()
    };
    let e = act_with(&mut h, root, opts).expect_err("a list of closures");
    assert_eq!(e.path, "const[0]");
    assert!(
        matches!(&e.reason, Reason::Refused(w) if w.contains("closure")),
        "{e}"
    );
    // The same frozen list under a declared type that is allowed (a host can pass one): the
    // copy is made before the tag check and refuses the closure, with the path into the list.
    let v = call(&mut h, "c_fns", Vec::new());
    freeze_deep(&v);
    let root = build(&mut h, "make");
    let opts = ActivateOptions {
        const_roots: vec![(v, Ty::List(Box::new(Ty::Float)))],
        ..Default::default()
    };
    let e = act_with(&mut h, root, opts).expect_err("a closure in a const list");
    assert_eq!(e.path, "const[0][0]");
    assert!(
        matches!(&e.reason, Reason::Refused(w) if w.contains("closure")),
        "{e}"
    );
    // A frozen Buffer, and an aggregate that is not frozen.
    let v = call(&mut h, "c_buf", Vec::new());
    let CoValue::Buf(b) = &v else { panic!() };
    b.freeze();
    let root = build(&mut h, "make");
    let opts = ActivateOptions {
        const_roots: vec![(v, Ty::Adt(BUFFER_TYPE, vec![Ty::Float]))],
        ..Default::default()
    };
    let e = act_with(&mut h, root, opts).expect_err("a Buffer const");
    assert_eq!((e.path.as_str(), &e.reason), ("const[0]", &Reason::Buffer));
    let v = call(&mut h, "c_floats", Vec::new());
    let root = build(&mut h, "make");
    let opts = ActivateOptions {
        const_roots: vec![(v, Ty::List(Box::new(Ty::Float)))],
        ..Default::default()
    };
    let e = act_with(&mut h, root, opts).expect_err("not frozen");
    assert_eq!(
        (e.path.as_str(), &e.reason),
        ("const[0]", &Reason::ConstNotFrozen)
    );
}

#[test]
fn a_refused_activation_leaves_the_graph_as_it_was() {
    let mut h = proc_harness();
    let src = call(&mut h, "table", Vec::new());
    let root = build(&mut h, "make");
    // A fault after the copy was made: a wrong tag in a later field.
    set(&mut h, &root, 5, CoValue::Float(1.0));
    let before = field(&root, 2);
    let root_keep = root.clone();
    let e = act_fail(&mut h, root);
    assert_eq!(e.path, "root.count");
    assert!(
        Rc::ptr_eq(list(&field(&root_keep, 2)), list(&before))
            && Rc::ptr_eq(list(&before), list(&src)),
        "the field still holds the Vm's const, not a copy"
    );
    assert!(list(&src).guard().is_frozen());
    h.machine.release_in_entry(root_keep);
}

// ---- the guard words after a fault (V4) ----

#[test]
fn after_a_fault_the_guard_words_are_restored_not_zeroed() {
    let mut h = proc_harness();
    let root = build(&mut h, "make");
    let table = call(&mut h, "c_floats", Vec::new());
    freeze_deep(&table);
    let opts = ActivateOptions {
        const_roots: vec![(table, Ty::List(Box::new(Ty::Float)))],
        ..Default::default()
    };
    let mut act = act_with(&mut h, root, opts).expect("activates");
    let root = act.root().unwrap().clone();
    let recorded: Vec<(Rc<ListObj>, (u32, u32))> = act
        .recorded_guards()
        .map(|(l, w)| (Rc::clone(l), w))
        .collect();
    // xs, the two bufs and voices (0, 0); the table's copy and the const root's (FROZEN | 1, 0).
    assert_eq!(recorded.len(), 6);
    assert_eq!(recorded.iter().filter(|(_, w)| *w == (0, 0)).count(), 4);
    assert_eq!(
        recorded
            .iter()
            .filter(|(_, w)| *w == (FROZEN_BIT | 1, 0))
            .count(),
        2
    );
    // What a compiled `for x in list` that faulted leaves: the hold taken, never given back.
    for (l, w) in &recorded {
        l.guard().restore_words((w.0 + 1, w.1));
    }
    act.mark_faulted();
    assert_eq!(act.root_addr(), None, "a faulted graph is not reused");
    // The hazard: a write to a held list is `HELD_LIST` now.
    let (out, _) = h.run_compiled("put_xs", &[Arg::Ref(root.clone()), Arg::Float(9.0)]);
    assert!(
        matches!(out, Outcome::Fault(ref f) if f.code == FAULT_HELD_LIST),
        "{out:?}"
    );
    act.restore_guards();
    for (l, w) in &recorded {
        assert_eq!(l.guard().words(), *w);
    }
    // Restored, not zeroed: a copy is still frozen, and a graph list is writable again.
    let (out, _) = h.run_compiled("put_table", &[Arg::Ref(root.clone()), Arg::Float(9.0)]);
    assert!(
        matches!(out, Outcome::Fault(ref f) if f.code == FAULT_FROZEN_WRITE),
        "{out:?}"
    );
    let (out, _) = h.run_compiled("put_xs", &[Arg::Ref(root.clone()), Arg::Float(9.0)]);
    assert_eq!(out, Outcome::Unit);
    assert!(list(&act.const_table()[0]).guard().is_frozen());
    drop((root, recorded));
    act.deactivate(&mut h.machine);
}

#[test]
fn a_drop_hook_that_writes_a_list_runs_after_a_fault_without_a_panic() {
    let mut h = Harness::new(HOOKS, &["noop"]);
    // The control: a graph that is released with a hold left on its list panics in the hook.
    let root = build(&mut h, "make2");
    list(&field(&root, 0)).guard().restore_words((1, 0));
    h.machine.release_in_entry(root);
    // (A hook's panic waits in the machine and is folded into the next call's result.)
    let panics = std::mem::take(&mut h.machine.core.hook_panics);
    assert!(
        panics
            .iter()
            .any(|p| p.message.contains("modified during iteration")),
        "the control must show the failure it is about: {panics:?}"
    );
    assert_eq!(
        int_of(&mut h, "drops_seen"),
        0,
        "the hook panicked before it counted"
    );
    // Activated, "faulted" (the hold is left set), deactivated: the guard is restored first.
    let root = build(&mut h, "make2");
    let act = go(&mut h, root).expect("activates");
    let xs = list(&field(act.root().unwrap(), 0)).clone();
    xs.guard().restore_words((1, 0));
    drop(xs);
    act.deactivate(&mut h.machine);
    assert_eq!(int_of(&mut h, "drops_seen"), 1, "the hook ran, once");
    assert!(
        h.machine.core.hook_panics.is_empty(),
        "{:?}",
        h.machine.core.hook_panics
    );
}

// ---- the token ----

#[test]
fn a_dropped_token_leaks_the_graph_and_runs_no_hook() {
    let mut h = Harness::new(HOOKS, &["noop"]);
    let root = build(&mut h, "make2");
    let act = go(&mut h, root).expect("activates");
    drop(act);
    assert_eq!(
        int_of(&mut h, "drops_seen"),
        0,
        "freeing is the main thread's, at deactivate"
    );
    let root = build(&mut h, "make2");
    go(&mut h, root)
        .expect("activates")
        .deactivate(&mut h.machine);
    assert_eq!(int_of(&mut h, "drops_seen"), 1);
}

// ---- interface values ----

#[test]
fn an_interface_field_holds_an_implementation_for_its_class() {
    let mut h = proc_harness();
    // Every class that implements the interface is reached by `dyn_targets`, so a field of a
    // class without compiled entries never gets here: the walk checks the class only.
    for maker in ["make_chainer", "make_chainer_other"] {
        let root = build(&mut h, maker);
        go(&mut h, root)
            .expect("an implementation for its class")
            .deactivate(&mut h.machine);
    }
    // An implementation of another interface.
    let root = build(&mut h, "make_chainer");
    let mix = call(&mut h, "mix_of", Vec::new());
    set(&mut h, &root, 0, mix);
    let e = go(&mut h, root).expect_err("a `Mix` where a `Gain` is declared");
    assert_eq!(e.path, "root.g");
    assert!(
        matches!(&e.reason, Reason::Dyn(w) if w.contains("another interface")),
        "{e}"
    );
}

#[test]
fn the_root_may_be_an_interface_value_over_a_class_object() {
    let mut h = proc_harness();
    let root = call(&mut h, "make_dyn_root", Vec::new());
    assert!(matches!(root, CoValue::Dyn(_)), "{root:?}");
    let half = h
        .program
        .types
        .iter()
        .position(|t| t.name == "Half")
        .unwrap();
    let act = go(&mut h, root).expect("a Dyn root");
    assert_eq!(act.root_type().0 as usize, half);
    let CoValue::Dyn(d) = act.root().unwrap() else {
        panic!()
    };
    let CoValue::Obj(o) = &d.val else { panic!() };
    assert_eq!(act.root_addr(), Some(Rc::as_ptr(o) as usize));
    act.deactivate(&mut h.machine);
}

// ---- review of row 12, part 1 ----

/// Two fields of two list types, and an `Option` field.
const SHAPES: &str = r#"
class LT { a: List[int], b: List[float] }
fn make_lt() -> LT { return LT { a: [1, 2], b: [1.0] } }
class In { a: float }
class Hb { o: In?, n: int }
fn make_hb() -> Hb { return Hb { o: none, n: 0 } }
fn make_in() -> In { return In { a: 1.5 } }
interface G[T] { fn get(self) -> T }
class A { k: int }
impl G[int] for A { fn get(self) -> int => self.k }
class B { k: int }
impl G[float] for B { fn get(self) -> float => 1.0 }
class GH { g: G[int], n: int }
fn make_gh() -> GH { return GH { g: A { k: 1 }, n: 0 } }
fn g_float() -> G[float] { return B { k: 2 } }
fn noop() -> int { return 1 }
"#;

#[test]
fn one_list_reached_under_two_element_types_is_refused() {
    let mut h = Harness::new(SHAPES, &["noop"]);
    // The control: two lists, one per field.
    let root = build(&mut h, "make_lt");
    go(&mut h, root)
        .expect("two lists")
        .deactivate(&mut h.machine);
    // Both fields hold the `List[int]` (a host can store it so): every element checks as an
    // `int`, and compiled code reading `b` would take the integers for floats.
    let root = build(&mut h, "make_lt");
    set(&mut h, &root, 1, field(&root, 0));
    let e = go(&mut h, root).expect_err("one list, two element types");
    assert_eq!(e.path, "root.b");
    assert!(
        matches!(&e.reason, Reason::ListTypes { here, first, first_at }
            if here == "List[float]" && first == "List[int]" && first_at == "root.a"),
        "{e}"
    );
}

#[test]
fn a_displaced_frozen_source_is_released_at_deactivate_not_dropped() {
    let mut h = Harness::new(SHAPES, &["noop"]);
    let root = build(&mut h, "make_hb");
    let inner = build(&mut h, "make_in");
    freeze_deep(&inner);
    let weak = Rc::downgrade(obj(&inner));
    // The boxed `some` is the frozen object's only owner.
    set(&mut h, &root, 0, CoValue::option(Some(inner)));
    let act = go(&mut h, root).expect("activates");
    let CoValue::SomeObj(c) = field(act.root().unwrap(), 0) else {
        panic!("{:?}", field(act.root().unwrap(), 0))
    };
    assert!(c.is_frozen() && !std::ptr::eq(Rc::as_ptr(&c), weak.as_ptr()));
    drop(c);
    // Dropped with the box at `activate`, it would die outside `release` (a debug build asserts
    // it) and with no `Drop` hook, on the walk's watch.
    assert!(
        weak.upgrade().is_some(),
        "the frozen source lives until deactivate"
    );
    act.deactivate(&mut h.machine);
    assert!(weak.upgrade().is_none(), "and is released then");
    // The same for a const root that the caller hands over as its only owner.
    let root = build(&mut h, "make_hb");
    let inner = build(&mut h, "make_in");
    freeze_deep(&inner);
    let weak = Rc::downgrade(obj(&inner));
    let ty = h.program.fns[h.fn_id("make_in").0 as usize].sig.ret.clone();
    let opts = ActivateOptions {
        const_roots: vec![(inner, ty)],
        ..Default::default()
    };
    let act = act_with(&mut h, root, opts).expect("activates");
    assert!(
        weak.upgrade().is_some(),
        "the const source lives until deactivate"
    );
    act.deactivate(&mut h.machine);
    assert!(weak.upgrade().is_none(), "and is released then");
}

#[test]
fn a_frozen_copy_of_a_class_with_a_drop_hook_is_refused() {
    let mut h = Harness::new(HOOKS, &["noop"]);
    // The control: nothing frozen, nothing copied; each hook runs once, at deactivate.
    let root = build(&mut h, "make_outer_h");
    go(&mut h, root)
        .expect("no copy")
        .deactivate(&mut h.machine);
    assert_eq!(int_of(&mut h, "hk_drops_seen"), 2);
    for (i, path) in [(0, "root.h"), (1, "root.hs[0]")] {
        let root = build(&mut h, "make_outer_h");
        freeze_deep(&field(&root, i));
        let before = int_of(&mut h, "hk_drops_seen");
        let e = go(&mut h, root).expect_err("the copy would run the hook a second time");
        assert_eq!(e.path, path, "{e}");
        assert_eq!(e.reason, Reason::DropHook("Hk".into()), "{e}");
        assert!(e.to_string().contains("`Drop` hook"), "{e}");
        // The refusal released the graph through the machine: one hook per object, the source's.
        assert_eq!(int_of(&mut h, "hk_drops_seen"), before + 2, "{path}");
    }
}

#[test]
fn an_interface_value_must_be_for_the_declared_type_arguments() {
    let mut h = Harness::new(SHAPES, &["noop"]);
    let root = build(&mut h, "make_gh");
    go(&mut h, root)
        .expect("a G[int]")
        .deactivate(&mut h.machine);
    // The same interface, an implementation for `G[float]`.
    let root = build(&mut h, "make_gh");
    let gf = call(&mut h, "g_float", Vec::new());
    set(&mut h, &root, 0, gf);
    let e = go(&mut h, root).expect_err("a G[float] where a G[int] is declared");
    assert_eq!(e.path, "root.g");
    assert!(
        matches!(&e.reason, Reason::Dyn(w) if w.contains("another interface")),
        "{e}"
    );
}

// ---- rings ----

fn ring_value(shape: colibri_core::sync::RingShape) -> CoValue {
    CoValue::Sync(SyncHandle::ring(
        colibri_core::sync::RingBuf::new(4, shape).expect("a ring"),
    ))
}

#[test]
fn a_ring_has_the_kind_and_the_element_shape_the_type_declares() {
    use colibri_core::sync::{KIND_BOOL, KIND_FLOAT, KIND_INT, RingShape};
    let mut h = proc_harness();
    let root = build(&mut h, "make_rings");
    go(&mut h, root)
        .expect("rings of the declared shapes")
        .deactivate(&mut h.machine);
    let scalar = |k| RingShape::scalar(k).unwrap();
    let msg = |kinds: &[u32]| RingShape::class(kinds).unwrap();
    let cases: [(&str, usize, CoValue, &str); 6] = [
        (
            "a Ring[float] for a Ring[int]",
            0,
            ring_value(scalar(KIND_FLOAT)),
            "root.q",
        ),
        (
            "a Ring[bool] for a Ring[int]",
            0,
            ring_value(scalar(KIND_BOOL)),
            "root.q",
        ),
        (
            "a ring of a class for a Ring[int]",
            0,
            ring_value(msg(&[KIND_INT])),
            "root.q",
        ),
        (
            "a Ring[int] for a Ring[Msg]",
            1,
            ring_value(scalar(KIND_INT)),
            "root.m",
        ),
        (
            "fields in the wrong order",
            1,
            ring_value(msg(&[KIND_FLOAT, KIND_INT])),
            "root.m",
        ),
        (
            "a ring with a field too many",
            1,
            ring_value(msg(&[KIND_INT, KIND_FLOAT, KIND_FLOAT])),
            "root.m",
        ),
    ];
    for (what, i, v, path) in cases {
        let root = build(&mut h, "make_rings");
        set(&mut h, &root, i, v);
        let e = go(&mut h, root).expect_err(what);
        assert_eq!(e.path, path, "{what}");
        assert!(
            matches!(e.reason, Reason::WrongRingShape { .. }),
            "{what}: {e}"
        );
    }
    // A handle of another kind, and a number, where a ring is declared.
    let root = build(&mut h, "make_rings");
    set(&mut h, &root, 0, syn_handle(KIND_INT));
    let e = go(&mut h, root).expect_err("an Atomic where a Ring is declared");
    assert_eq!(e.path, "root.q");
    assert_eq!(
        e.reason,
        Reason::WrongHandleKind {
            expected: colibri_core::sync::KIND_RING,
            found: KIND_INT
        }
    );
    let root = build(&mut h, "make_rings");
    set(&mut h, &root, 0, CoValue::Int(3));
    let e = go(&mut h, root).expect_err("an int where a ring is declared");
    assert!(matches!(e.reason, Reason::WrongTag { .. }), "{e}");
}

#[test]
fn the_ring_check_for_a_parameter_reads_the_plan_and_the_plan_round_trips() {
    use crate::activate::Plan;
    use colibri_core::sync::{KIND_FLOAT, KIND_INT, RingShape};
    let h = proc_harness();
    let feed = h.fn_id("feed").0;
    let plan = Plan::from_program(&h.program, &[]).with_entries(&h.program, &[h.fn_id("feed")]);
    let encoded = plan.encode();
    let plan = Plan::decode(&encoded).expect("the plan decodes");
    let q = ring_value(RingShape::scalar(KIND_INT).unwrap());
    let m = ring_value(RingShape::class(&[KIND_INT, KIND_FLOAT]).unwrap());
    check_handle_param(&plan, feed, 0, &q).expect("a Ring[int]");
    check_handle_param(&plan, feed, 1, &m).expect("a Ring[Msg]");
    for (i, v) in [(0, &m), (1, &q)] {
        let e = check_handle_param(&plan, feed, i, v).expect_err("the other shape");
        assert!(matches!(e.reason, Reason::WrongRingShape { .. }), "{e}");
    }
    // A cut record is refused, not read.
    for cut in 0..encoded.len() {
        assert!(Plan::decode(&encoded[..cut]).is_err(), "cut at {cut}");
    }
}

// ---- buffer slots ----

fn slot_value(elem: colibri_core::buf::ElemKind) -> CoValue {
    CoValue::Sync(SyncHandle::slot(colibri_core::sync::SlotBuf::new(elem)))
}

#[test]
fn a_slot_has_the_kind_and_the_element_the_type_declares_and_the_walk_lists_each_once() {
    use colibri_core::buf::ElemKind;
    let mut h = proc_harness();
    // Three fields, two slots: `again` is the same slot as `w`, and it is listed once.
    let root = build(&mut h, "make_slots");
    let act = go(&mut h, root).expect("slots of the declared elements");
    assert_eq!(act.slots().len(), 2, "the walk lists each slot once");
    let elems: Vec<ElemKind> = act.slots().iter().map(|s| s.slot().elem()).collect();
    assert!(elems.contains(&ElemKind::F64) && elems.contains(&ElemKind::I64));
    act.deactivate(&mut h.machine);
    // Nothing to latch in a graph without slots.
    let root = build(&mut h, "make_syn");
    let act = go(&mut h, root).expect("handles");
    assert!(act.slots().is_empty());
    act.deactivate(&mut h.machine);
    // The wrong element, in either field.
    let cases = [
        (
            "a BufferSlot[int] for a BufferSlot[float]",
            0,
            ElemKind::I64,
            "root.w",
        ),
        (
            "a BufferSlot[f32] for a BufferSlot[float]",
            0,
            ElemKind::F32,
            "root.w",
        ),
        (
            "a BufferSlot[float] for a BufferSlot[int]",
            1,
            ElemKind::F64,
            "root.i",
        ),
        (
            "a BufferSlot[u8] for the alias",
            2,
            ElemKind::U8,
            "root.again",
        ),
    ];
    for (what, i, elem, path) in cases {
        let root = build(&mut h, "make_slots");
        set(&mut h, &root, i, slot_value(elem));
        let e = go(&mut h, root).expect_err(what);
        assert_eq!(e.path, path, "{what}");
        assert!(
            matches!(e.reason, Reason::WrongSlotElem { .. }),
            "{what}: {e}"
        );
    }
    // A handle of another kind, and a number, where a slot is declared.
    let root = build(&mut h, "make_slots");
    set(&mut h, &root, 0, syn_handle(colibri_core::sync::KIND_INT));
    let e = go(&mut h, root).expect_err("an Atomic where a slot is declared");
    assert_eq!(e.path, "root.w");
    assert_eq!(
        e.reason,
        Reason::WrongHandleKind {
            expected: colibri_core::sync::KIND_BUFFER_SLOT,
            found: colibri_core::sync::KIND_INT
        }
    );
    let root = build(&mut h, "make_slots");
    set(
        &mut h,
        &root,
        0,
        ring_value(colibri_core::sync::RingShape::scalar(colibri_core::sync::KIND_INT).unwrap()),
    );
    let e = go(&mut h, root).expect_err("a ring where a slot is declared");
    assert!(matches!(e.reason, Reason::WrongHandleKind { .. }), "{e}");
    let root = build(&mut h, "make_slots");
    set(&mut h, &root, 1, CoValue::Int(3));
    let e = go(&mut h, root).expect_err("an int where a slot is declared");
    assert!(matches!(e.reason, Reason::WrongTag { .. }), "{e}");
}

#[test]
fn the_slot_check_for_a_parameter_reads_the_plan_and_a_damaged_element_is_refused() {
    use crate::activate::Plan;
    use colibri_core::buf::ElemKind;
    let h = proc_harness();
    let read = h.fn_id("read_for").0;
    let plan = Plan::from_program(&h.program, &[]).with_entries(&h.program, &[h.fn_id("read_for")]);
    let encoded = plan.encode();
    let plan = Plan::decode(&encoded).expect("the plan decodes");
    check_handle_param(&plan, read, 0, &slot_value(ElemKind::F64)).expect("a BufferSlot[float]");
    check_handle_param(&plan, read, 1, &slot_value(ElemKind::I64)).expect("a BufferSlot[int]");
    for (i, elem) in [(0, ElemKind::I64), (1, ElemKind::F64), (0, ElemKind::U8)] {
        let e =
            check_handle_param(&plan, read, i, &slot_value(elem)).expect_err("the other element");
        assert!(matches!(e.reason, Reason::WrongSlotElem { .. }), "{e}");
    }
    // A cut record is refused, not read.
    for cut in 0..encoded.len() {
        assert!(Plan::decode(&encoded[..cut]).is_err(), "cut at {cut}");
    }
    // The element byte after the tag (17) is one a buffer has: a plan whose element is no
    // `ElemKind` is refused, so that no garbage reaches the walk. (Every place that reads `17`
    // then `3` or `1` is tried; the slot expectations are among them.)
    let mut refused = 0;
    for at in 0..encoded.len() - 1 {
        if encoded[at] == 17 && matches!(encoded[at + 1], 1 | 3) {
            let mut bad = encoded.clone();
            bad[at + 1] = 9;
            if let Err(e) = Plan::decode(&bad)
                && e.0 == "a damaged slot element"
            {
                refused += 1;
            }
        }
    }
    assert!(
        refused >= 2,
        "both slot parameters carry a checked element: {refused}"
    );
}

/// The graph's slot has its audio side held and its ring end is held by the host for the life of
/// the activation: the interpreter's use of them (a copy of the handle outside the graph) is
/// busy, and compiled code, which takes no flag, still reads the latched buffer and pops the
/// ring (design 8.3, 14).
#[test]
fn held_ends_are_busy_for_the_interpreter_and_compiled_code_still_runs() {
    use colibri_core::sync::{Published, RingEnd};
    let mut h = Harness::new(PROC, &["tap"]);
    let root = build(&mut h, "make_chans");
    let (CoValue::Sync(slot_h), CoValue::Sync(ring_h)) = (field(&root, 0), field(&root, 1)) else {
        panic!("handles")
    };
    let act = go(&mut h, root).expect("a slot and a ring in fields");
    assert_eq!((act.slots().len(), act.rings().len()), (1, 1));
    let hold = act.rings()[0]
        .hold_end(RingEnd::Consumer)
        .expect("the consumer end is free");
    // The interpreter's calls on copies of the handles are refused.
    assert!(slot_h.slot_latch().is_err());
    assert!(slot_h.slot_swapped().is_err());
    assert!(ring_h.ring_pop().is_err());
    // The host publishes, latches through the activation and pushes: the producer end is free.
    let s = slot_h.slot_arc().unwrap();
    s.publish(Published::from_bytes(ElemKind::I64, &7i64.to_ne_bytes()).unwrap())
        .unwrap();
    // SAFETY: no compiled code runs between entries.
    assert_eq!(unsafe { act.slots()[0].latch() }, Ok(true));
    assert_eq!(act.rings()[0].try_push(&[5]), Ok(true));
    let root = act.root().expect("live").clone();
    let (out, io) = h.run_compiled("tap", &[Arg::Ref(root.clone())]);
    assert_eq!(out, Outcome::Int(705), "{out:?}");
    assert_eq!(io.fault.code, FAULT_NONE);
    drop(root);
    drop(hold);
    assert_eq!(ring_h.ring_pop().unwrap(), None, "the end is free again");
    act.deactivate(&mut h.machine);
    assert!(!slot_h.slot_latch().unwrap(), "released by deactivate");
}

/// A refusal after a slot was held (the second slot of the graph is held elsewhere) releases
/// what it took, and names the path of the slot it could not hold.
#[test]
fn a_slot_held_elsewhere_refuses_the_activation_and_leaves_no_hold() {
    let mut h = proc_harness();
    let root = build(&mut h, "make_slots");
    let CoValue::Sync(second) = field(&root, 1) else {
        panic!("a handle")
    };
    let CoValue::Sync(first) = field(&root, 0) else {
        panic!("a handle")
    };
    // The very slot the refused activation held before it met the second one.
    let first = first.slot_arc().unwrap();
    let theirs = second.slot_arc().unwrap();
    let held = theirs.hold_audio().expect("free");
    let e = go(&mut h, root).expect_err("a slot whose audio side is held");
    assert_eq!(e.path, "root.i");
    assert_eq!(e.reason, Reason::SlotInUse);
    drop(held);
    // The first slot (`w`) was held before the refusal: the refusal released it (a leaked hold
    // would refuse this one, and the next activation too).
    assert!(
        first.latch().is_ok(),
        "the refusal left its hold on the first slot"
    );
    assert!(first.hold_audio().is_ok());
    let root = build(&mut h, "make_slots");
    let act = go(&mut h, root).expect("nothing is held now");
    assert_eq!(act.slots().len(), 2);
    act.deactivate(&mut h.machine);
}
