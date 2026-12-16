//! The tests of the `Ring[T]` lowering (plan row 10; design 7.4.6 and 8.4). Every function runs
//! in the interpreter and compiled, on two equal rings and equal objects; the results, the
//! words that the rings hold afterwards, and the fields of the objects are compared bit for bit.
//! The expected values that a test can state without the interpreter (what is full, what comes
//! out in what order) are stated, so that two tiers that are wrong in the same way still fail.
//!
//! The two-thread tests run compiled code on one thread and the embedding API's side of the same
//! `Arc` on another; the TSan build has its own (`tests_tsan_run`).

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use colibri_core::sync::{
    AtomicCell, KIND_BOOL, KIND_FLOAT, KIND_INT, RingBuf, RingShape, SyncHandle,
};
use colibri_core::value::Value as CoValue;
use colibri_rt_abi::{FAULT_FROZEN_WRITE, FAULT_NONE, IoBlock};

use super::tests::{Arg, Harness, Outcome};
use super::tests_buf::count;

pub(super) const SRC: &str = r#"
class Msg { id: int, gain: float, on: bool }
class Wide { a: int, b: int, c: float, d: bool, e: int, f: float, g: bool }
class One { v: float }

fn mk_msg() -> Msg { return Msg { id: 0, gain: 0.0, on: false } }
fn mk_wide() -> Wide { return Wide { a: 0, b: 0, c: 0.0, d: false, e: 0, f: 0.0, g: false } }
fn mk_one() -> One { return One { v: 0.0 } }

fn push_i(r: Ring[int], x: int) -> bool { return r.try_push_from(x) }
fn pop_i(r: Ring[int], d: int) -> int { return r.try_pop_or(d) }
fn push_f(r: Ring[float], x: float) -> bool { return r.try_push_from(x) }
fn pop_f(r: Ring[float], d: float) -> float { return r.try_pop_or(d) }
fn push_b(r: Ring[bool], x: bool) -> bool { return r.try_push_from(x) }
fn pop_b(r: Ring[bool], d: bool) -> bool { return r.try_pop_or(d) }

fn push_msg(r: Ring[Msg], m: Msg) -> bool { return r.try_push_from(m) }
fn pop_msg(r: Ring[Msg], m: Msg) -> bool { return r.try_pop_into(m) }
fn push_wide(r: Ring[Wide], m: Wide) -> bool { return r.try_push_from(m) }
fn pop_wide(r: Ring[Wide], m: Wide) -> bool { return r.try_pop_into(m) }
fn push_one(r: Ring[One], m: One) -> bool { return r.try_push_from(m) }
fn pop_one(r: Ring[One], m: One) -> bool { return r.try_pop_into(m) }
fn set_msg(m: Msg, id: int, g: float, on: bool) {
    m.id = id
    m.gain = g
    m.on = on
}

fn row_int(r: Ring[int], q: Ring[int]) -> int {
    let mut s = 0
    for i in 0..200 {
        if r.try_push_from(i * 3) { s += 1 }
        if i % 3 == 0 {
            s += r.try_pop_or(-1)
        }
        if q.try_push_from(s) { s += 1 }
        s += q.try_pop_or(0) % 7
    }
    return s
}

fn row_float(r: Ring[float]) -> float {
    let mut s = 0.0
    for i in 0..200 {
        if r.try_push_from(float(i) * 0.25) { s += 1.0 }
        if i % 2 == 0 { s += r.try_pop_or(-0.5) }
    }
    return s
}

fn row_bool(r: Ring[bool]) -> int {
    let mut n = 0
    for i in 0..100 {
        if r.try_push_from(i % 3 == 0) { n += 1 }
        if r.try_pop_or(false) { n += 10 }
    }
    return n
}

fn row_msg(r: Ring[Msg], inp: Msg, out: Msg) -> float {
    let mut s = 0.0
    for i in 0..200 {
        inp.id = i
        inp.gain = float(i) * 0.5
        inp.on = i % 2 == 0
        if r.try_push_from(inp) { s += 1.0 }
        if i % 3 != 0 {
            if r.try_pop_into(out) {
                s += out.gain + float(out.id)
                if out.on { s += 100.0 }
            }
        }
    }
    return s
}

fn row_wide(r: Ring[Wide], inp: Wide, out: Wide) -> float {
    let mut s = 0.0
    for i in 0..100 {
        inp.a = i
        inp.b = 0 - i
        inp.c = float(i) * 1.5
        inp.d = i % 2 == 0
        inp.e = i * i
        inp.f = float(i) / 3.0
        inp.g = i % 5 == 0
        r.try_push_from(inp)
        if i % 2 == 1 {
            if r.try_pop_into(out) {
                s += float(out.a + out.b + out.e) + out.c + out.f
                if out.d { s += 1.0 }
                if out.g { s += 2.0 }
            }
        }
    }
    return s
}
"#;

const ROOTS: [&str; 18] = [
    "push_i",
    "pop_i",
    "push_f",
    "pop_f",
    "push_b",
    "pop_b",
    "push_msg",
    "pop_msg",
    "push_wide",
    "pop_wide",
    "push_one",
    "pop_one",
    "set_msg",
    "row_int",
    "row_float",
    "row_bool",
    "row_msg",
    "row_wide",
];

fn harness() -> Harness {
    Harness::new(SRC, &ROOTS)
}

/// What a test starts a ring as: a shape, a capacity, and the slots queued first.
#[derive(Clone, Debug)]
struct Spec {
    shape: RingShape,
    cap: usize,
    queued: Vec<Vec<u64>>,
}

fn scalar(kind: u32, cap: usize, queued: &[u64]) -> Spec {
    Spec {
        shape: RingShape::scalar(kind).unwrap(),
        cap,
        queued: queued.iter().map(|w| vec![*w]).collect(),
    }
}

fn class(kinds: &[u32], cap: usize, queued: &[Vec<u64>]) -> Spec {
    Spec {
        shape: RingShape::class(kinds).unwrap(),
        cap,
        queued: queued.to_vec(),
    }
}

fn ring(s: &Spec) -> Rc<SyncHandle> {
    let r = RingBuf::new(s.cap, s.shape.clone()).unwrap();
    for w in &s.queued {
        assert_eq!(r.try_push(w), Ok(true), "the start fits");
    }
    SyncHandle::ring(r)
}

/// Every slot the ring holds, oldest first (it is emptied).
fn drain(h: &SyncHandle) -> Vec<Vec<u64>> {
    let r = h.ring_arc().expect("a ring");
    let mut out = Vec::new();
    let mut w = vec![0u64; r.shape().words()];
    while r.try_pop(&mut w).unwrap() {
        out.push(w.clone());
    }
    out
}

fn arg(h: &Rc<SyncHandle>) -> Arg {
    Arg::Ref(CoValue::Sync(Rc::clone(h)))
}

/// The fields of an object as comparable words.
fn fields(o: &CoValue) -> Vec<String> {
    let CoValue::Obj(o) = o else {
        panic!("not an object");
    };
    (0..o.field_count())
        .map(|i| format!("{:?}", o.field(i).unwrap()))
        .collect()
}

/// Runs `name` on equal rings and equal objects in both tiers: the outcomes, the contents of every
/// ring and the fields of every object must agree. Gives the outcome and the words the compiled
/// run left in the first ring.
fn both(
    h: &mut Harness,
    name: &str,
    rings: &[Spec],
    objects: &[&str],
    rest: &[Arg],
) -> (Outcome, Vec<Vec<u64>>) {
    let a: Vec<_> = rings.iter().map(ring).collect();
    let b: Vec<_> = rings.iter().map(ring).collect();
    let oa: Vec<CoValue> = objects.iter().map(|m| h.make(m)).collect();
    let ob: Vec<CoValue> = objects.iter().map(|m| h.make(m)).collect();
    let args = |hs: &[Rc<SyncHandle>], os: &[CoValue]| -> Vec<Arg> {
        hs.iter()
            .map(arg)
            .chain(os.iter().cloned().map(Arg::Ref))
            .chain(rest.iter().cloned())
            .collect()
    };
    let want = h.interpret(name, &args(&a, &oa));
    let (got, io) = h.run_compiled(name, &args(&b, &ob));
    assert_eq!(
        got, want,
        "{name}({rings:?}, {rest:?}): compiled {got:?}, interpreter {want:?}"
    );
    if let Outcome::Fault(o) = &got {
        assert_eq!(io.fault.code, o.code);
    } else {
        assert_eq!(io.fault.code, FAULT_NONE);
    }
    for (x, y) in oa.iter().zip(&ob) {
        assert_eq!(fields(x), fields(y), "{name}: the fields of an object");
    }
    let (da, db): (Vec<_>, Vec<_>) = (
        a.iter().map(|r| drain(r)).collect(),
        b.iter().map(|r| drain(r)).collect(),
    );
    assert_eq!(da, db, "{name}({rings:?}): what the rings hold");
    (got, db.into_iter().next().unwrap_or_default())
}

#[test]
fn scalar_pushes_and_pops_agree_and_are_in_order() {
    let mut h = harness();
    let f = |x: f64| x.to_bits();
    // int: room, then full, then pops from full, empty and in between.
    let (o, held) = both(
        &mut h,
        "push_i",
        &[scalar(KIND_INT, 4, &[1, 2])],
        &[],
        &[Arg::Int(9)],
    );
    assert_eq!(o, Outcome::Bool(true));
    assert_eq!(held, vec![vec![1], vec![2], vec![9]]);
    let (o, held) = both(
        &mut h,
        "push_i",
        &[scalar(KIND_INT, 2, &[1, 2])],
        &[],
        &[Arg::Int(9)],
    );
    assert_eq!(o, Outcome::Bool(false), "a full ring refuses");
    assert_eq!(held, vec![vec![1], vec![2]], "and keeps what it had");
    let (o, held) = both(
        &mut h,
        "pop_i",
        &[scalar(KIND_INT, 4, &[7, 8])],
        &[],
        &[Arg::Int(-1)],
    );
    assert_eq!(o, Outcome::Int(7), "the oldest comes out first");
    assert_eq!(held, vec![vec![8]]);
    let (o, held) = both(
        &mut h,
        "pop_i",
        &[scalar(KIND_INT, 4, &[])],
        &[],
        &[Arg::Int(-1)],
    );
    assert_eq!(o, Outcome::Int(-1), "an empty ring gives the default");
    assert!(held.is_empty());
    let (o, _) = both(
        &mut h,
        "pop_i",
        &[scalar(KIND_INT, 1, &[i64::MIN as u64])],
        &[],
        &[Arg::Int(0)],
    );
    assert_eq!(o, Outcome::Int(i64::MIN));
    // float: the bits survive (a NaN payload, -0.0).
    let nan = f64::from_bits(0x7ff8_0000_dead_beef);
    let (o, _) = both(
        &mut h,
        "pop_f",
        &[scalar(KIND_FLOAT, 2, &[f(nan)])],
        &[],
        &[Arg::Float(1.0)],
    );
    assert_eq!(o, Outcome::Float(nan.to_bits()));
    let (o, held) = both(
        &mut h,
        "push_f",
        &[scalar(KIND_FLOAT, 2, &[])],
        &[],
        &[Arg::Float(-0.0)],
    );
    assert_eq!(o, Outcome::Bool(true));
    assert_eq!(held, vec![vec![(-0.0f64).to_bits()]]);
    let (o, _) = both(
        &mut h,
        "pop_f",
        &[scalar(KIND_FLOAT, 2, &[])],
        &[],
        &[Arg::Float(2.5)],
    );
    assert_eq!(o, Outcome::Float(2.5f64.to_bits()));
    // bool: 0 and 1 in the slot; a nonzero word another side wrote reads as true.
    let (o, held) = both(
        &mut h,
        "push_b",
        &[scalar(KIND_BOOL, 2, &[])],
        &[],
        &[Arg::Bool(true)],
    );
    assert_eq!((o, held), (Outcome::Bool(true), vec![vec![1]]));
    let (o, _) = both(
        &mut h,
        "pop_b",
        &[scalar(KIND_BOOL, 2, &[0])],
        &[],
        &[Arg::Bool(true)],
    );
    assert_eq!(o, Outcome::Bool(false));
    let (o, _) = both(
        &mut h,
        "pop_b",
        &[scalar(KIND_BOOL, 2, &[7])],
        &[],
        &[Arg::Bool(false)],
    );
    assert_eq!(o, Outcome::Bool(true));
    let (o, _) = both(
        &mut h,
        "pop_b",
        &[scalar(KIND_BOOL, 2, &[])],
        &[],
        &[Arg::Bool(true)],
    );
    assert_eq!(o, Outcome::Bool(true));
}

#[test]
fn hot_loops_agree_from_several_starts_and_wrap_the_slots() {
    let mut h = harness();
    for (cap, q) in [(1usize, 1usize), (2, 4), (8, 2), (64, 1024)] {
        let start: Vec<u64> = (0..cap.min(3) as u64).map(|i| i + 5).collect();
        let (o, _) = both(
            &mut h,
            "row_int",
            &[scalar(KIND_INT, cap, &start), scalar(KIND_INT, q, &[])],
            &[],
            &[],
        );
        assert!(matches!(o, Outcome::Int(_)), "{o:?}");
        let (o, _) = both(
            &mut h,
            "row_float",
            &[scalar(KIND_FLOAT, cap, &[])],
            &[],
            &[],
        );
        assert!(matches!(o, Outcome::Float(_)), "{o:?}");
        let (o, _) = both(&mut h, "row_bool", &[scalar(KIND_BOOL, cap, &[])], &[], &[]);
        assert!(matches!(o, Outcome::Int(_)), "{o:?}");
    }
}

const MSG: [u32; 3] = [KIND_INT, KIND_FLOAT, KIND_BOOL];
const WIDE: [u32; 7] = [
    KIND_INT, KIND_INT, KIND_FLOAT, KIND_BOOL, KIND_INT, KIND_FLOAT, KIND_BOOL,
];

#[test]
fn a_class_goes_in_by_its_fields_and_comes_out_into_an_existing_object() {
    let mut h = harness();
    // pop: the fields of the target are overwritten in place, in order.
    let q = [vec![11, 2.5f64.to_bits(), 1], vec![12, 0, 0]];
    let a = h.make("mk_msg");
    let ring_a = ring(&class(&MSG, 4, &q));
    let (o, _) = {
        let want = h.interpret("pop_msg", &[arg(&ring_a), Arg::Ref(a.clone())]);
        (want, ())
    };
    assert_eq!(o, Outcome::Bool(true));
    assert_eq!(fields(&a), ["Int(11)", "Float(2.5)", "Bool(true)"]);
    let (o, _) = both(&mut h, "pop_msg", &[class(&MSG, 4, &q)], &["mk_msg"], &[]);
    assert_eq!(o, Outcome::Bool(true));
    // An empty ring leaves the target alone and says so.
    let (o, held) = both(&mut h, "pop_msg", &[class(&MSG, 4, &[])], &["mk_msg"], &[]);
    assert_eq!(o, Outcome::Bool(false));
    assert!(held.is_empty());
    // push: the fields of the object are what the slot holds afterwards.
    let ring_b = ring(&class(&MSG, 4, &[]));
    let m = h.make("mk_msg");
    h.interpret(
        "set_msg",
        &[
            Arg::Ref(m.clone()),
            Arg::Int(-3),
            Arg::Float(0.125),
            Arg::Bool(true),
        ],
    );
    let (got, _) = h.run_compiled("push_msg", &[arg(&ring_b), Arg::Ref(m)]);
    assert_eq!(got, Outcome::Bool(true));
    assert_eq!(
        drain(&ring_b),
        vec![vec![(-3i64) as u64, 0.125f64.to_bits(), 1]]
    );
    // A full ring refuses a class too.
    let full = [vec![1, 0, 0], vec![2, 0, 0]];
    let (o, held) = both(
        &mut h,
        "push_msg",
        &[class(&MSG, 2, &full)],
        &["mk_msg"],
        &[],
    );
    assert_eq!(o, Outcome::Bool(false));
    assert_eq!(held, full.to_vec());
}

#[test]
fn class_loops_agree_for_narrow_and_wide_slots() {
    let mut h = harness();
    for cap in [1usize, 2, 4, 32] {
        let (o, _) = both(
            &mut h,
            "row_msg",
            &[class(&MSG, cap, &[])],
            &["mk_msg", "mk_msg"],
            &[],
        );
        assert!(matches!(o, Outcome::Float(_)), "{o:?}");
        // Seven fields: more than the object's inline fields, so it has a block.
        let (o, _) = both(
            &mut h,
            "row_wide",
            &[class(&WIDE, cap, &[])],
            &["mk_wide", "mk_wide"],
            &[],
        );
        assert!(matches!(o, Outcome::Float(_)), "{o:?}");
    }
    // One field: the object has its field inline.
    let (o, held) = both(
        &mut h,
        "push_one",
        &[class(&[KIND_FLOAT], 2, &[])],
        &["mk_one"],
        &[],
    );
    assert_eq!((o, held), (Outcome::Bool(true), vec![vec![0]]));
    let (o, _) = both(
        &mut h,
        "pop_one",
        &[class(&[KIND_FLOAT], 2, &[vec![1.5f64.to_bits()]])],
        &["mk_one"],
        &[],
    );
    assert_eq!(o, Outcome::Bool(true));
}

/// Popping into a frozen object is the fault of every field write, before anything is taken.
#[test]
fn a_pop_into_a_frozen_object_is_refused_and_the_element_stays() {
    let mut h = harness();
    let queued = vec![vec![5, 0, 1]];
    let a = ring(&class(&MSG, 4, &queued));
    let b = ring(&class(&MSG, 4, &queued));
    let (oa, ob) = (h.make("mk_msg"), h.make("mk_msg"));
    colibri_core::heap::freeze_deep(&oa);
    colibri_core::heap::freeze_deep(&ob);
    let want = h.interpret("pop_msg", &[arg(&a), Arg::Ref(oa)]);
    let (got, io) = h.run_compiled("pop_msg", &[arg(&b), Arg::Ref(ob.clone())]);
    assert_eq!(got, want);
    assert!(
        matches!(got, Outcome::Fault(ref f) if f.code == FAULT_FROZEN_WRITE),
        "{got:?}"
    );
    assert_eq!(io.fault.code, FAULT_FROZEN_WRITE);
    assert_eq!(drain(&a), queued, "the interpreter took nothing");
    assert_eq!(drain(&b), queued, "compiled code took nothing");
    // Empty ring, frozen target: still the fault, as in the interpreter (the check is first).
    let a = ring(&class(&MSG, 4, &[]));
    let b = ring(&class(&MSG, 4, &[]));
    let want = h.interpret("pop_msg", &[arg(&a), Arg::Ref(ob.clone())]);
    let (got, _) = h.run_compiled("pop_msg", &[arg(&b), Arg::Ref(ob)]);
    assert_eq!(got, want);
    assert!(matches!(got, Outcome::Fault(_)), "{got:?}");
}

/// The machine code of a push and a pop does not allocate, and nor do the interpreter's ops.
#[test]
fn compiled_push_and_pop_do_not_allocate() {
    let mut h = harness();
    let ints = ring(&scalar(KIND_INT, 8, &[]));
    let msgs = ring(&class(&MSG, 8, &[]));
    let (m1, m2) = (h.make("mk_msg"), h.make("mk_msg"));
    let args = [arg(&ints), arg(&ints)];
    let msg_args = [arg(&msgs), Arg::Ref(m1), Arg::Ref(m2)];
    // Warm both paths, then count.
    for _ in 0..3 {
        h.run_compiled("row_int", &[args[0].clone(), args[1].clone()]);
        h.run_compiled("row_msg", &msg_args);
    }
    let prep_int = h.prepare("row_int", &[args[0].clone(), args[1].clone()]);
    let prep_msg = h.prepare("row_msg", &msg_args);
    let mut io = h.new_io();
    let (allocs, frees) = count(|| {
        let _ = h.run_prepared(&prep_int, &mut io);
        let _ = h.run_prepared(&prep_msg, &mut io);
    });
    assert_eq!((allocs, frees), (0, 0), "compiled push and pop");
    // The same loop in the interpreter's ops: no allocation either.
    let ids = h.fn_id("row_int");
    let _ = ids;
    let (allocs, frees) = count(|| {
        for i in 0..100u64 {
            assert!(ints.ring_push(&CoValue::Int(i as i64)).is_ok());
            let _ = ints.ring_pop();
        }
    });
    assert_eq!(
        (allocs, frees),
        (0, 0),
        "the interpreter's push and pop of scalars"
    );
}

/// Compiled code on one thread, the embedding API on another, one queue: every element arrives
/// once, whole and in order, in both directions. The compiled loops also end when `stop` is set,
/// which the host does when it gives up waiting: a queue that lost an element fails the test
/// instead of hanging it.
const THREADS: &str = r#"
class Pair { a: int, b: int }
fn produce(r: Ring[Pair], m: Pair, n: int, stop: Atomic[bool]) -> int {
    let mut sent = 0
    while sent < n && !stop.load() {
        m.a = sent
        m.b = 0 - sent
        if r.try_push_from(m) { sent += 1 }
    }
    return sent
}
fn consume(r: Ring[Pair], m: Pair, n: int, stop: Atomic[bool]) -> int {
    let mut got = 0
    let mut bad = 0
    while got < n && !stop.load() {
        if r.try_pop_into(m) {
            if m.a != got || m.b != 0 - got { bad += 1 }
            got += 1
        }
    }
    if got < n { return -1 }
    return bad
}
fn mk_pair() -> Pair { return Pair { a: 0, b: 0 } }
"#;

const N: i64 = 100_000;

/// How long one side waits for the other before it raises `stop` and fails: far beyond what a
/// run takes.
const PATIENCE: std::time::Duration = std::time::Duration::from_secs(120);

/// The address of the object `v` holds, as compiled code takes it.
fn obj_addr(v: &CoValue) -> *const u8 {
    match v {
        CoValue::Obj(o) => Rc::as_ptr(o).cast(),
        other => panic!("not an object: {other:?}"),
    }
}

/// A raw call of a compiled `(io, ring, object, i64, Atomic[bool]) -> i64`.
///
/// # Safety
/// `code` must be the address of such a function that stays valid for the call.
unsafe fn call(
    code: usize,
    r: &Rc<SyncHandle>,
    m: usize,
    n: i64,
    stop: &Rc<SyncHandle>,
) -> (i64, IoBlock) {
    let mut io = IoBlock::empty();
    io.budget = i64::MAX;
    // SAFETY: the caller's contract; `io` is live, `r` and `stop` live handles.
    let v = unsafe {
        std::mem::transmute::<
            usize,
            extern "C" fn(
                *mut IoBlock,
                *const SyncHandle,
                *const u8,
                i64,
                *const SyncHandle,
            ) -> i64,
        >(code)(&mut io, Rc::as_ptr(r), m as *const u8, n, Rc::as_ptr(stop))
    };
    (v, io)
}

#[test]
fn compiled_code_and_the_embedding_api_pass_whole_elements_in_order_both_ways() {
    let mut h = Harness::new(THREADS, &["produce", "consume"]);
    let (produce, consume) = (h.code_of("produce") as usize, h.code_of("consume") as usize);
    let shape = RingShape::class(&[KIND_INT, KIND_INT]).unwrap();
    // Compiled produces, the host consumes.
    let q = RingBuf::new(16, shape.clone()).unwrap();
    let stop = AtomicCell::new(0);
    let (mp, mc) = (
        obj_addr(&h.make("mk_pair")) as usize,
        obj_addr(&h.make("mk_pair")) as usize,
    );
    let next = std::thread::scope(|s| {
        let compiled = {
            let (q, stop) = (Arc::clone(&q), Arc::clone(&stop));
            s.spawn(move || {
                let handle = SyncHandle::ring(q);
                let stop = SyncHandle::atomic(KIND_BOOL, stop).unwrap();
                // SAFETY: `produce` is `(io, Ring[Pair], Pair, int, Atomic[bool]) -> int`; the
                // harness and the object outlive the scope, and only this thread touches the
                // object.
                let (sent, io) = unsafe { call(produce, &handle, mp, N, &stop) };
                assert_eq!(io.fault.code, FAULT_NONE);
                sent
            })
        };
        let until = std::time::Instant::now() + PATIENCE;
        let mut w = [0u64; 2];
        let mut next = 0i64;
        while next < N {
            if q.try_pop(&mut w).unwrap() {
                if (w[0] as i64, w[1] as i64) != (next, -next) {
                    stop.bits.store(1, Ordering::Release);
                    panic!("a torn or reordered element: {w:?} at {next}");
                }
                next += 1;
            } else if compiled.is_finished() && q.is_empty() {
                break;
            } else if std::time::Instant::now() > until {
                stop.bits.store(1, Ordering::Release);
                break;
            } else {
                std::hint::spin_loop();
            }
        }
        assert_eq!(compiled.join().unwrap(), N, "what compiled code pushed");
        next
    });
    assert_eq!(next, N, "what the host popped");
    // The host produces, compiled code consumes and counts the elements that are wrong.
    let q = RingBuf::new(16, shape).unwrap();
    let stop = AtomicCell::new(0);
    let bad = std::thread::scope(|s| {
        let compiled = {
            let (q, stop) = (Arc::clone(&q), Arc::clone(&stop));
            s.spawn(move || {
                let handle = SyncHandle::ring(q);
                let stop = SyncHandle::atomic(KIND_BOOL, stop).unwrap();
                // SAFETY: `consume` is `(io, Ring[Pair], Pair, int, Atomic[bool]) -> int`; as
                // above.
                let (bad, io) = unsafe { call(consume, &handle, mc, N, &stop) };
                assert_eq!(io.fault.code, FAULT_NONE);
                bad
            })
        };
        let until = std::time::Instant::now() + PATIENCE;
        let mut i = 0i64;
        while i < N && !compiled.is_finished() {
            if q.try_push(&[i as u64, (-i) as u64]).unwrap() {
                i += 1;
            } else if std::time::Instant::now() > until {
                break;
            } else {
                std::hint::spin_loop();
            }
        }
        // Once everything is pushed, compiled code has until the deadline to take it.
        while !compiled.is_finished() && std::time::Instant::now() < until {
            std::hint::spin_loop();
        }
        stop.bits.store(1, Ordering::Release);
        compiled.join().unwrap()
    });
    assert_eq!(
        bad, 0,
        "elements that arrived torn or out of order (-1: not all arrived)"
    );
}

/// The orderings of the index accesses are in the instructions, as for `Atomic` (see
/// `tests_sync`): on aarch64 a push or a pop loads both indices with `ldar` (an acquire load) and
/// stores its own with `stlr` (a release store). A plain `ldr` or `str` would be relaxed and
/// would let the slot words move across the index, which no single-threaded test can see. On
/// x86-64 the loads are plain `mov`s (acquire by the memory model) and the store is the
/// sequentially consistent one: a `mov` and an `mfence`, or an `xchg`.
#[test]
fn the_index_accesses_are_acquire_loads_and_release_stores_on_every_target() {
    use super::Target;
    use super::tests_sync::{emit, text_of, words32};
    let h = harness();
    // ldar x, [x] and stlr x, [x] (64-bit): see `tests_sync`.
    const LDAR: (u32, u32) = (0xffff_fc00, 0xc8df_fc00);
    const STLR: (u32, u32) = (0xffff_fc00, 0xc89f_fc00);
    for name in ["push_i", "pop_i", "push_msg", "pop_msg"] {
        let w = words32(&text_of(&emit(&h, Target::Aarch64LinuxGnu, &[name])));
        let count = |(m, v): (u32, u32)| w.iter().filter(|x| *x & m == v).count();
        assert_eq!(
            count(LDAR),
            2,
            "{name}: both indices are loaded with `ldar`"
        );
        assert_eq!(
            count(STLR),
            1,
            "{name}: its own index is stored with `stlr`"
        );
        let x = text_of(&emit(&h, Target::X86_64LinuxGnu, &[name]));
        let fences = x.windows(3).filter(|w| *w == [0x0f, 0xae, 0xf0]).count();
        let xchg = x.windows(2).any(|w| w[0] & 0xf0 == 0x40 && w[1] == 0x87);
        assert!(
            fences == 1 || xchg,
            "{name}: the store of the index is followed by a fence, or is an `xchg`"
        );
    }
}
