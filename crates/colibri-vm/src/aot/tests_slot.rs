//! The tests of the `BufferSlot[T]` lowering (plan row 10 part 2; design 7.4.6 and 8.4). Every
//! function runs in the interpreter and compiled, on two equal slots; the results and what the
//! slots hold afterwards (the current buffer, whether it was swapped, what waits, what was given
//! back) are compared bit for bit. What a test can state without the interpreter (which buffer
//! is current) is stated, so that two tiers that are wrong in the same way still fail.
//!
//! Compiled code only reads: `current()` and `swapped()`. The latch is the host's, once per
//! block before the compiled call (design 8.4), and `publish` and `collect` are the main side's:
//! the three have no compiled form (`latch_publish_and_collect_have_no_compiled_form`).
//!
//! The two-thread test runs the host's latch and compiled reads on one thread and the embedding
//! API's main side of the same `Arc` on another; the TSan build has its own (`tests_tsan_run`).

use std::rc::Rc;
use std::sync::Arc;

use colibri_core::buf::ElemKind;
use colibri_core::sync::{Published, SlotBuf, SlotError, SyncHandle};
use colibri_core::value::Value as CoValue;
use colibri_rt_abi::{FAULT_BOUNDS, FAULT_NONE, IoBlock};

use super::Options;
use super::harness::Setup;
use super::lower::Mutation;
use super::tests::{Arg, Harness, Outcome, refusal};
use super::tests_buf::count;

pub(super) const SRC: &str = r#"
fn swapped_i(s: BufferSlot[int]) -> bool { return s.swapped() }
fn len_i(s: BufferSlot[int]) -> int { return s.current().len() }
fn at_i(s: BufferSlot[int], i: int) -> int { return s.current()[i] }
fn at_f(s: BufferSlot[float], i: int) -> float { return s.current()[i] }
fn at_f32(s: BufferSlot[f32], i: int) -> float { return s.current()[i] }
fn at_i32(s: BufferSlot[i32], i: int) -> int { return s.current()[i] }
fn at_u8(s: BufferSlot[u8], i: int) -> int { return s.current()[i] }
fn last_i(s: BufferSlot[int]) -> int {
    let c = s.current()
    if c.len() == 0 { return -1 }
    return c[c.len() - 1]
}

fn row_int(s: BufferSlot[int]) -> int {
    let mut total = 0
    for i in 0..50 {
        let c = s.current()
        if c.len() > 0 { total += c[i % c.len()] }
        if s.swapped() { total += 1000 }
    }
    return total
}

fn row_float(s: BufferSlot[float]) -> float {
    let mut total = 0.0
    for i in 0..50 {
        let c = s.current()
        if c.len() > 1 { total += c[1] * 0.5 }
    }
    return total
}

fn row_u8(s: BufferSlot[u8]) -> int {
    let mut total = 0
    for i in 0..50 {
        let c = s.current()
        for j in 0..c.len() { total += c[j] }
        if s.swapped() { total += 100 }
    }
    return total
}
"#;

const ROOTS: [&str; 11] = [
    "swapped_i",
    "len_i",
    "at_i",
    "at_f",
    "at_f32",
    "at_i32",
    "at_u8",
    "last_i",
    "row_int",
    "row_float",
    "row_u8",
];

fn harness() -> Harness {
    Harness::new(SRC, &ROOTS)
}

/// A published buffer of `i64`s.
fn ints(v: &[i64]) -> Arc<Published> {
    let bytes: Vec<u8> = v.iter().flat_map(|x| x.to_ne_bytes()).collect();
    Published::from_bytes(ElemKind::I64, &bytes).unwrap()
}

fn floats(v: &[f64]) -> Arc<Published> {
    let bytes: Vec<u8> = v.iter().flat_map(|x| x.to_ne_bytes()).collect();
    Published::from_bytes(ElemKind::F64, &bytes).unwrap()
}

fn bytes_of(elem: ElemKind, bytes: &[u8]) -> Arc<Published> {
    Published::from_bytes(elem, bytes).unwrap()
}

/// What a test starts a slot as: the buffer that is current (latched by the host before the
/// call), whether that latch was this block's (`swapped()` is true) or an earlier one's, the
/// buffer that waits, and how many earlier buffers were given back and not collected.
#[derive(Clone)]
struct Spec {
    elem: ElemKind,
    given_back: usize,
    current: Option<Arc<Published>>,
    fresh: bool,
    pending: Option<Arc<Published>>,
}

fn spec(elem: ElemKind, current: Option<Arc<Published>>, pending: Option<Arc<Published>>) -> Spec {
    Spec {
        elem,
        given_back: 0,
        current,
        fresh: false,
        pending,
    }
}

fn slot(s: &Spec) -> Rc<SyncHandle> {
    let b = SlotBuf::new(s.elem);
    // Each earlier buffer is published and latched, so that the one before it was given back.
    let empty = || Published::from_bytes(s.elem, &[]).unwrap();
    for _ in 0..s.given_back {
        assert_eq!(b.publish(empty()), Ok(false));
        assert_eq!(b.latch(), Ok(true));
    }
    if let Some(c) = &s.current {
        assert_eq!(b.publish(Arc::clone(c)), Ok(false));
        assert_eq!(b.latch(), Ok(true));
    }
    if !s.fresh {
        // The call is in a block whose latch found nothing new.
        assert_eq!(b.latch(), Ok(false));
    }
    if let Some(p) = &s.pending {
        // Past the room check, which a full queue would refuse: the state a publish that raced a
        // latch leaves.
        assert_eq!(b.publish_past_the_room_check(Arc::clone(p)), Ok(false));
    }
    SyncHandle::slot(b)
}

fn arg(h: &Rc<SyncHandle>) -> Arg {
    Arg::Ref(CoValue::Sync(Rc::clone(h)))
}

/// What a slot holds, as comparable words: whether a buffer waits, how many were given back,
/// whether the last latch swapped, the current buffer's bytes.
fn state(h: &SyncHandle) -> Vec<Vec<u8>> {
    let s = h.slot_arc().expect("a slot");
    let cur = s.current_shared().unwrap();
    vec![
        vec![u8::from(s.has_pending())],
        vec![s.returned() as u8],
        vec![u8::from(s.swapped().unwrap())],
        cur.map_or_else(|| vec![0xee], |p| p.to_bytes()),
    ]
}

/// Runs `name` on two equal slots in both tiers: the outcomes and the slots' contents must
/// agree. Gives the outcome and the slot the compiled run left.
fn both(h: &mut Harness, name: &str, s: &Spec, rest: &[Arg]) -> (Outcome, Vec<Vec<u8>>) {
    let (a, b) = (slot(s), slot(s));
    let args = |x: &Rc<SyncHandle>| -> Vec<Arg> {
        std::iter::once(arg(x))
            .chain(rest.iter().cloned())
            .collect()
    };
    let want = h.interpret(name, &args(&a));
    let (got, io) = h.run_compiled(name, &args(&b));
    assert_eq!(
        got, want,
        "{name}({rest:?}): compiled {got:?}, interpreter {want:?}"
    );
    if let Outcome::Fault(o) = &got {
        assert_eq!(io.fault.code, o.code);
    } else {
        assert_eq!(io.fault.code, FAULT_NONE);
    }
    let (sa, sb) = (state(&a), state(&b));
    assert_eq!(sa, sb, "{name}: what the slots hold");
    (got, sb)
}

fn ne64(v: &[i64]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_ne_bytes()).collect()
}

#[test]
fn the_reads_of_the_latched_buffer_agree_in_both_tiers() {
    let mut h = harness();
    let none = spec(ElemKind::I64, None, None);
    // Nothing latched: an empty current buffer and no swap.
    assert_eq!(both(&mut h, "len_i", &none, &[]).0, Outcome::Int(0));
    assert_eq!(
        both(&mut h, "swapped_i", &none, &[]).0,
        Outcome::Bool(false)
    );
    assert_eq!(both(&mut h, "last_i", &none, &[]).0, Outcome::Int(-1));
    // A buffer latched this block: `swapped()` says so, and the reads are its elements.
    let fresh = Spec {
        fresh: true,
        ..spec(ElemKind::I64, Some(ints(&[1, 2, 3])), None)
    };
    assert_eq!(
        both(&mut h, "swapped_i", &fresh, &[]).0,
        Outcome::Bool(true)
    );
    let (o, st) = both(&mut h, "len_i", &fresh, &[]);
    assert_eq!(o, Outcome::Int(3));
    assert_eq!(st[3], ne64(&[1, 2, 3]));
    assert_eq!(both(&mut h, "last_i", &fresh, &[]).0, Outcome::Int(3));
    // A newer buffer waits for the next latch: the reads are the current one's, and the call
    // leaves the waiting one waiting (compiled code never latches).
    let waiting = spec(ElemKind::I64, Some(ints(&[7])), Some(ints(&[1, 2, 3])));
    let (o, st) = both(&mut h, "len_i", &waiting, &[]);
    assert_eq!(o, Outcome::Int(1));
    assert_eq!(st[0], vec![1], "the newer buffer still waits");
    assert_eq!(st[2], vec![0], "not swapped");
    assert_eq!(
        both(&mut h, "at_i", &waiting, &[Arg::Int(0)]).0,
        Outcome::Int(7)
    );
    // Reading: an index out of range is a bounds fault in both tiers, and so is any index of an
    // empty current buffer.
    let cur = spec(ElemKind::I64, Some(ints(&[10, 20, 30])), None);
    assert_eq!(
        both(&mut h, "at_i", &cur, &[Arg::Int(2)]).0,
        Outcome::Int(30)
    );
    for bad in [3, -1, i64::MAX] {
        let (o, _) = both(&mut h, "at_i", &cur, &[Arg::Int(bad)]);
        let Outcome::Fault(f) = o else {
            panic!("index {bad}: {o:?}");
        };
        assert_eq!(f.code, FAULT_BOUNDS);
    }
    let (o, _) = both(&mut h, "at_i", &none, &[Arg::Int(0)]);
    assert!(matches!(o, Outcome::Fault(_)), "{o:?}");
}

#[test]
fn every_element_type_reads_back_by_its_own_width() {
    let mut h = harness();
    let f = spec(
        ElemKind::F64,
        Some(floats(&[0.5, -0.0, f64::from_bits(0x7ff8_0000_0000_0005)])),
        None,
    );
    for (i, want) in [0.5f64, -0.0, f64::from_bits(0x7ff8_0000_0000_0005)]
        .iter()
        .enumerate()
    {
        let (o, _) = both(&mut h, "at_f", &f, &[Arg::Int(i as i64)]);
        assert_eq!(o, Outcome::Float(want.to_bits()), "float {i}");
    }
    let f32s: Vec<u8> = [1.5f32, -2.25, f32::from_bits(0x7fc0_0001)]
        .iter()
        .flat_map(|x| x.to_ne_bytes())
        .collect();
    let s = spec(ElemKind::F32, Some(bytes_of(ElemKind::F32, &f32s)), None);
    let (o, _) = both(&mut h, "at_f32", &s, &[Arg::Int(1)]);
    assert_eq!(o, Outcome::Float((-2.25f64).to_bits()));
    let (o, _) = both(&mut h, "at_f32", &s, &[Arg::Int(3)]);
    assert!(matches!(o, Outcome::Fault(_)), "{o:?}");
    let i32s: Vec<u8> = [-5i32, i32::MAX, i32::MIN]
        .iter()
        .flat_map(|x| x.to_ne_bytes())
        .collect();
    let s = spec(ElemKind::I32, Some(bytes_of(ElemKind::I32, &i32s)), None);
    for (i, want) in [-5i64, i32::MAX as i64, i32::MIN as i64].iter().enumerate() {
        let (o, _) = both(&mut h, "at_i32", &s, &[Arg::Int(i as i64)]);
        assert_eq!(o, Outcome::Int(*want), "i32 {i}");
    }
    let s = spec(
        ElemKind::U8,
        Some(bytes_of(ElemKind::U8, &[0, 255, 128, 7])),
        None,
    );
    for (i, want) in [0i64, 255, 128, 7].iter().enumerate() {
        let (o, _) = both(&mut h, "at_u8", &s, &[Arg::Int(i as i64)]);
        assert_eq!(o, Outcome::Int(*want), "u8 {i}");
    }
}

#[test]
fn a_loop_of_reads_agrees_from_several_starts() {
    let mut h = harness();
    let starts = [
        spec(ElemKind::I64, None, None),
        spec(ElemKind::I64, Some(ints(&[1, 2, 3])), None),
        Spec {
            fresh: true,
            ..spec(ElemKind::I64, Some(ints(&[5, 6])), None)
        },
        spec(ElemKind::I64, Some(ints(&[1, 2, 3])), Some(ints(&[9]))),
        Spec {
            given_back: 3,
            fresh: true,
            ..spec(ElemKind::I64, Some(ints(&[4])), Some(ints(&[8, 8])))
        },
    ];
    // Each start's total, worked out by hand: every iteration adds the element it reads (the
    // index wraps over the length), and 1000 when the block's latch swapped.
    let sum = |v: &[i64]| (0..50).map(|i| v[i % v.len()]).sum::<i64>();
    let want = [
        0,
        sum(&[1, 2, 3]),
        50_000 + sum(&[5, 6]),
        sum(&[1, 2, 3]),
        50_000 + sum(&[4]),
    ];
    for (i, s) in starts.iter().enumerate() {
        let (o, _) = both(&mut h, "row_int", s, &[]);
        let Outcome::Int(v) = o else {
            panic!("{o:?}");
        };
        assert_eq!(v, want[i], "start {i}");
    }
    let f = spec(ElemKind::F64, Some(floats(&[1.0, 4.0])), None);
    assert_eq!(
        both(&mut h, "row_float", &f, &[]).0,
        Outcome::Float(100.0f64.to_bits())
    );
    let u = Spec {
        fresh: true,
        ..spec(ElemKind::U8, Some(bytes_of(ElemKind::U8, &[1, 2, 3])), None)
    };
    assert_eq!(
        both(&mut h, "row_u8", &u, &[]).0,
        Outcome::Int((100 + 6) * 50)
    );
}

/// The latch, `publish` and `collect` have no compiled form: the latch is the host's, before the
/// block (inside it, it would give back a buffer that a slice from `current()` still reads), and
/// the other two are the main thread's.
#[test]
fn latch_publish_and_collect_have_no_compiled_form() {
    for (src, what) in [
        (
            "fn f(s: BufferSlot[int]) -> int {\n    let v = s.current()\n    s.latch()\n    return v[0]\n}\n",
            "SlotLatch",
        ),
        (
            "fn f(s: BufferSlot[int]) -> int {\n    return s.collect()\n}\n",
            "SlotCollect",
        ),
        (
            "fn f(s: BufferSlot[int], b: Buffer[int]) {\n    s.publish(b)\n}\n",
            "SlotPublish",
        ),
    ] {
        let r = refusal(src, "f");
        assert!(
            r.reason.contains(what) || r.op.contains(what),
            "{what}: {r}"
        );
    }
}

/// The machine code of the reads does not allocate, and nor does the host's latch (it only
/// moves pointers).
#[test]
fn compiled_reads_and_the_hosts_latch_do_not_allocate() {
    let h = harness();
    let s = slot(&spec(
        ElemKind::I64,
        Some(ints(&[1, 2, 3])),
        Some(ints(&[4, 5])),
    ));
    let args = [arg(&s)];
    for _ in 0..3 {
        h.run_compiled("row_int", &args);
    }
    let prep = h.prepare("row_int", &args);
    let mut io = h.new_io();
    let sb = s.slot_arc().unwrap();
    let (allocs, frees) = count(|| {
        // The host's block: a latch that installs the waiting buffer and gives the old one
        // back, then the compiled call; then a block with nothing new.
        assert_eq!(sb.latch(), Ok(true));
        let _ = h.run_prepared(&prep, &mut io);
        assert_eq!(sb.latch(), Ok(false));
        let _ = h.run_prepared(&prep, &mut io);
    });
    assert_eq!((allocs, frees), (0, 0), "the latch, current and swapped");
}

/// The host's latch and compiled reads on one thread (the audio side), the embedding API's main
/// side on another, one slot: every buffer that compiled code reads is whole (all its words
/// equal), the numbers only grow, and the main side's publishing twice between two latches loses
/// nothing: the buffers it collects plus those it freed on the spot account for all but the one
/// still current and the one still pending.
const THREADS: &str = r#"
fn whole(s: BufferSlot[int]) -> int {
    let c = s.current()
    if c.len() != 4 { return -1 }
    let k = c[0]
    if c[1] != k || c[2] != k || c[3] != k { return -1 }
    return k
}
"#;

const N: i64 = 20_000;

/// How long either side waits for the other before it fails: far beyond what a run takes.
const PATIENCE: std::time::Duration = std::time::Duration::from_secs(120);

/// A raw call of a compiled `(io, BufferSlot) -> i64`.
///
/// # Safety
/// `code` must be the address of such a function that stays valid for the call.
unsafe fn call(code: usize, s: &Rc<SyncHandle>) -> (i64, IoBlock) {
    let mut io = IoBlock::empty();
    io.budget = i64::MAX;
    // SAFETY: the caller's contract; `io` is live, `s` a live handle.
    let v = unsafe {
        std::mem::transmute::<usize, extern "C" fn(*mut IoBlock, *const u8) -> i64>(code)(
            &mut io,
            s.payload_addr() as *const u8,
        )
    };
    (v, io)
}

#[test]
fn the_hosts_latch_and_compiled_reads_race_a_double_publish_and_see_whole_buffers_in_order() {
    let h = Harness::new(THREADS, &["whole"]);
    let whole = h.code_of("whole") as usize;
    let slot = SlotBuf::new(ElemKind::I64);
    let until = std::time::Instant::now() + PATIENCE;
    let bad = std::thread::scope(|sc| {
        let audio = {
            let slot = Arc::clone(&slot);
            sc.spawn(move || {
                let handle = SyncHandle::slot(Arc::clone(&slot));
                let (mut seen, mut bad) = (0i64, 0usize);
                while seen < N {
                    if std::time::Instant::now() > until {
                        return usize::MAX;
                    }
                    // The host's block: the latch, then the compiled call.
                    if slot.latch() == Ok(true) {
                        // SAFETY: `whole` is `(io, BufferSlot[int]) -> int`; the harness outlives
                        // the scope.
                        let (k, io) = unsafe { call(whole, &handle) };
                        assert_eq!(io.fault.code, FAULT_NONE);
                        if k <= seen {
                            bad += 1;
                        }
                        seen = seen.max(k);
                    }
                }
                bad
            })
        };
        let mut freed_on_the_spot = 0usize;
        let mut collected = 0usize;
        let mut k = 1i64;
        while k <= N && std::time::Instant::now() < until && !audio.is_finished() {
            collected += slot.collect().unwrap();
            // Publish twice in a row where the latch may take either: the first may be freed
            // here, or already be pending, or already be current.
            for _ in 0..2 {
                if k > N {
                    break;
                }
                match slot.publish(ints(&[k, k, k, k])) {
                    Ok(replaced) => {
                        freed_on_the_spot += usize::from(replaced);
                        k += 1;
                    }
                    Err(SlotError::Full) => std::hint::spin_loop(),
                    Err(e) => panic!("{e:?}"),
                }
            }
        }
        // The audio side may still need room in the queue to take the last buffer.
        while !audio.is_finished() && std::time::Instant::now() < until {
            collected += slot.collect().unwrap();
            std::hint::spin_loop();
        }
        let bad = audio.join().unwrap();
        assert_ne!(bad, usize::MAX, "the last buffer never arrived");
        collected += slot.collect().unwrap();
        // Every buffer is somewhere: the one current, one pending at most, the rest freed.
        let published = (k - 1) as usize;
        let pending = usize::from(slot.has_pending());
        assert_eq!(
            freed_on_the_spot + collected + 1 + pending,
            published,
            "buffers published, freed on the spot, collected, current and pending"
        );
        bad
    });
    assert_eq!(bad, 0, "buffers that arrived torn or out of order");
}

/// The positive controls of the differential comparison: each mutation of the reads' lowering
/// makes the two tiers differ, and the comparison sees it. (Without these, a comparison that
/// compared nothing would pass.)
fn differs(mutation: Mutation, name: &str, s: &Spec) -> bool {
    let setup = Setup {
        options: Options {
            mutation,
            ..Options::default()
        },
        ..Setup::default()
    };
    let mut h = Harness::build(&setup, SRC, &ROOTS).unwrap();
    let (a, b) = (slot(s), slot(s));
    let want = h.interpret(name, &[arg(&a)]);
    let (got, _) = h.run_compiled(name, &[arg(&b)]);
    got != want || state(&a) != state(&b)
}

#[test]
fn a_current_of_the_wrong_length_is_seen() {
    let s = spec(ElemKind::I64, Some(ints(&[1, 2, 3, 4])), None);
    assert!(!differs(Mutation::None, "last_i", &s));
    assert!(differs(Mutation::SlotShortView, "last_i", &s));
}

#[test]
fn a_swapped_that_answers_the_opposite_is_seen() {
    let s = Spec {
        fresh: true,
        ..spec(ElemKind::I64, Some(ints(&[1])), None)
    };
    assert!(!differs(Mutation::None, "swapped_i", &s));
    assert!(differs(Mutation::SlotSwappedInverted, "swapped_i", &s));
}
