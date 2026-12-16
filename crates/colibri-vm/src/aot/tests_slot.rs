//! The tests of the `BufferSlot[T]` lowering (plan row 10 part 2; design 7.4.6 and 8.4). Every
//! function runs in the interpreter and compiled, on two equal slots; the results and what the
//! slots hold afterwards (the current buffer, whether it was swapped, what waits, what was given
//! back) are compared bit for bit. What a test can state without the interpreter (which buffer
//! is current after what) is stated, so that two tiers that are wrong in the same way still fail.
//!
//! Only the audio side is compiled: `latch`, `current` and `swapped`. `publish` and `collect` are
//! the main side's and are refused in compiled code (see `tests::compiled_refusals`).
//!
//! The two-thread test runs compiled code on one thread and the embedding API's side of the same
//! `Arc` on another; the TSan build has its own (`tests_tsan_run`).

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use colibri_core::buf::ElemKind;
use colibri_core::sync::{AtomicCell, KIND_BOOL, Published, SlotBuf, SlotError, SyncHandle};
use colibri_core::value::Value as CoValue;
use colibri_rt_abi::{FAULT_BOUNDS, FAULT_NONE, IoBlock};

use super::Options;
use super::harness::Setup;
use super::lower::Mutation;
use super::tests::{Arg, Harness, Outcome};
use super::tests_buf::count;

pub(super) const SRC: &str = r#"
fn latch_i(s: BufferSlot[int]) -> bool { return s.latch() }
fn swapped_i(s: BufferSlot[int]) -> bool { return s.swapped() }
fn len_i(s: BufferSlot[int]) -> int { return s.current().len() }
fn at_i(s: BufferSlot[int], i: int) -> int { return s.current()[i] }
fn at_f(s: BufferSlot[float], i: int) -> float { return s.current()[i] }
fn at_f32(s: BufferSlot[f32], i: int) -> float { return s.current()[i] }
fn at_i32(s: BufferSlot[i32], i: int) -> int { return s.current()[i] }
fn at_u8(s: BufferSlot[u8], i: int) -> int { return s.current()[i] }
fn latch_read_i(s: BufferSlot[int]) -> int {
    s.latch()
    return s.current()[0]
}
fn latch_f(s: BufferSlot[float]) -> bool { return s.latch() }
fn latch_u8(s: BufferSlot[u8]) -> bool { return s.latch() }

fn row_int(s: BufferSlot[int]) -> int {
    let mut total = 0
    for i in 0..50 {
        if s.latch() { total += 1000 }
        let c = s.current()
        if c.len() > 0 { total += c[i % c.len()] }
        if s.swapped() { total += 1 }
    }
    return total
}

fn row_float(s: BufferSlot[float]) -> float {
    let mut total = 0.0
    for i in 0..50 {
        s.latch()
        let c = s.current()
        if c.len() > 1 { total += c[1] * 0.5 }
    }
    return total
}

fn row_u8(s: BufferSlot[u8]) -> int {
    let mut total = 0
    for i in 0..50 {
        if s.latch() { total += 100 }
        let c = s.current()
        for j in 0..c.len() { total += c[j] }
    }
    return total
}
"#;

const ROOTS: [&str; 14] = [
    "latch_i",
    "swapped_i",
    "len_i",
    "at_i",
    "at_f",
    "at_f32",
    "at_i32",
    "at_u8",
    "latch_f",
    "latch_u8",
    "latch_read_i",
    "row_int",
    "row_float",
    "row_u8",
];

fn harness() -> Harness {
    Harness::new(SRC, &ROOTS)
}

/// A published buffer of `i64`s.
fn ints(v: &[i64]) -> Arc<Published> {
    let bytes: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
    Published::from_bytes(ElemKind::I64, &bytes).unwrap()
}

fn floats(v: &[f64]) -> Arc<Published> {
    let bytes: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
    Published::from_bytes(ElemKind::F64, &bytes).unwrap()
}

fn bytes_of(elem: ElemKind, bytes: &[u8]) -> Arc<Published> {
    Published::from_bytes(elem, bytes).unwrap()
}

/// What a test starts a slot as: the buffer that is current (latched before), the buffer that
/// waits, and how many earlier buffers were given back and not collected.
#[derive(Clone)]
struct Spec {
    elem: ElemKind,
    given_back: usize,
    current: Option<Arc<Published>>,
    pending: Option<Arc<Published>>,
}

fn spec(elem: ElemKind, current: Option<Arc<Published>>, pending: Option<Arc<Published>>) -> Spec {
    Spec {
        elem,
        given_back: 0,
        current,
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
    if s.current.is_some() {
        // The test starts as after a block in which nothing was swapped.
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
/// whether the last latch swapped, the current buffer's length and bytes.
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

fn le64(v: &[i64]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

#[test]
fn a_latch_installs_the_published_buffer_and_both_tiers_agree() {
    let mut h = harness();
    let none = spec(ElemKind::I64, None, None);
    // Nothing published: no swap, an empty current buffer, nothing changes.
    let (o, st) = both(&mut h, "latch_i", &none, &[]);
    assert_eq!(o, Outcome::Bool(false));
    assert_eq!(st[3], vec![0xee]);
    assert_eq!(both(&mut h, "len_i", &none, &[]).0, Outcome::Int(0));
    assert_eq!(
        both(&mut h, "swapped_i", &none, &[]).0,
        Outcome::Bool(false)
    );
    // One waits: the latch takes it, the old current buffer is given back.
    let waiting = spec(ElemKind::I64, Some(ints(&[7])), Some(ints(&[1, 2, 3])));
    let (o, st) = both(&mut h, "latch_i", &waiting, &[]);
    assert_eq!(o, Outcome::Bool(true));
    assert_eq!(st[0], vec![0], "nothing waits after the latch");
    assert_eq!(st[1], vec![1], "the old current buffer was given back");
    assert_eq!(st[2], vec![1], "swapped");
    assert_eq!(st[3], le64(&[1, 2, 3]));
    // No latch yet: swapped is the last latch's answer, the current buffer is the old one.
    assert_eq!(both(&mut h, "len_i", &waiting, &[]).0, Outcome::Int(1));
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
        .flat_map(|x| x.to_le_bytes())
        .collect();
    let s = spec(ElemKind::F32, Some(bytes_of(ElemKind::F32, &f32s)), None);
    let (o, _) = both(&mut h, "at_f32", &s, &[Arg::Int(1)]);
    assert_eq!(o, Outcome::Float((-2.25f64).to_bits()));
    let (o, _) = both(&mut h, "at_f32", &s, &[Arg::Int(3)]);
    assert!(matches!(o, Outcome::Fault(_)), "{o:?}");
    let i32s: Vec<u8> = [-5i32, i32::MAX, i32::MIN]
        .iter()
        .flat_map(|x| x.to_le_bytes())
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
fn a_loop_of_latches_agrees_from_several_starts() {
    let mut h = harness();
    let starts = [
        spec(ElemKind::I64, None, None),
        spec(ElemKind::I64, Some(ints(&[1, 2, 3])), None),
        spec(ElemKind::I64, None, Some(ints(&[5, 6]))),
        spec(ElemKind::I64, Some(ints(&[1, 2, 3])), Some(ints(&[9]))),
        Spec {
            given_back: 3,
            ..spec(ElemKind::I64, Some(ints(&[4])), Some(ints(&[8, 8])))
        },
    ];
    // Each start's total, worked out by hand: a swap counts 1000 and 1, and every iteration adds
    // the element it reads (the index wraps over the length).
    let sum = |v: &[i64]| (0..50).map(|i| v[i % v.len()]).sum::<i64>();
    let want = [
        0,
        sum(&[1, 2, 3]),
        1001 + sum(&[5, 6]),
        1001 + sum(&[9]),
        1001 + sum(&[8, 8]),
    ];
    for (i, s) in starts.iter().enumerate() {
        let (o, _) = both(&mut h, "row_int", s, &[]);
        let Outcome::Int(v) = o else {
            panic!("{o:?}");
        };
        assert_eq!(v, want[i], "start {i}");
    }
    let f = spec(ElemKind::F64, None, Some(floats(&[1.0, 4.0])));
    assert_eq!(
        both(&mut h, "row_float", &f, &[]).0,
        Outcome::Float(100.0f64.to_bits())
    );
    let u = spec(ElemKind::U8, None, Some(bytes_of(ElemKind::U8, &[1, 2, 3])));
    assert_eq!(
        both(&mut h, "row_u8", &u, &[]).0,
        Outcome::Int(100 + 6 * 50)
    );
}

#[test]
fn a_latch_with_a_full_return_queue_does_nothing_and_loses_nothing() {
    let mut h = harness();
    // Four buffers are waiting to be collected: the latch has nowhere to put the old current
    // buffer, so it leaves the pending one where it is (the safety of the protocol).
    let full = Spec {
        given_back: 4,
        ..spec(ElemKind::I64, Some(ints(&[1])), Some(ints(&[2])))
    };
    let probe = slot(&full);
    let sb = probe.slot_arc().unwrap();
    assert_eq!(sb.returned(), 4, "the start: a full queue");
    let (o, st) = both(&mut h, "latch_i", &full, &[]);
    assert_eq!(o, Outcome::Bool(false), "no room: no swap");
    assert_eq!(st[0], vec![1], "the pending buffer is still pending");
    assert_eq!(st[3], le64(&[1]), "the current buffer is unchanged");
    // After the host collects, the same latch goes through.
    let again = slot(&full);
    let b = again.slot_arc().unwrap();
    assert_eq!(b.collect(), Ok(4));
    let (got, _) = h.run_compiled("latch_i", &[arg(&again)]);
    assert_eq!(got, Outcome::Bool(true));
    assert_eq!(state(&again)[3], le64(&[2]));
}

/// The machine code of a latch, a read and `swapped` does not allocate, and nor does the
/// interpreter's latch (it only moves pointers and counts).
#[test]
fn compiled_latch_and_reads_do_not_allocate() {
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
    let (allocs, frees) = count(|| {
        let _ = h.run_prepared(&prep, &mut io);
    });
    assert_eq!(
        (allocs, frees),
        (0, 0),
        "compiled latch, current and swapped"
    );
    // The interpreter's: a latch with nothing pending, and a publish-free read.
    let sb = s.slot_arc().unwrap();
    let (allocs, frees) = count(|| {
        for _ in 0..100 {
            assert_eq!(sb.latch(), Ok(false));
            assert_eq!(sb.swapped(), Ok(false));
        }
    });
    assert_eq!((allocs, frees), (0, 0), "the core latch");
}

/// Compiled code on one thread (the audio side), the embedding API on another (the main side),
/// one slot: every buffer that compiled code reads is whole (all its words equal), the numbers
/// only grow, and the host's publishing twice between two latches loses nothing: every
/// published buffer is freed once (`Drop` of the slot and `collect`), and the buffers the host
/// collects plus those it freed on the spot account for all but the one still current.
const THREADS: &str = r#"
fn watch(s: BufferSlot[int], last: int, stop: Atomic[bool]) -> int {
    let mut seen = 0
    let mut bad = 0
    let mut prev = 0
    while seen < last && !stop.load() {
        if s.latch() {
            let c = s.current()
            let k = c[0]
            if c.len() != 4 || c[1] != k || c[2] != k || c[3] != k || k <= prev { bad += 1 }
            prev = k
            seen = k
        }
    }
    if seen < last { return -1 }
    return bad
}
"#;

const N: i64 = 20_000;

/// How long the host waits for the audio side before it raises `stop` and fails: far beyond what
/// a run takes.
const PATIENCE: std::time::Duration = std::time::Duration::from_secs(120);

/// A raw call of a compiled `(io, BufferSlot, i64, Atomic[bool]) -> i64`.
///
/// # Safety
/// `code` must be the address of such a function that stays valid for the call.
unsafe fn call(code: usize, s: &Rc<SyncHandle>, n: i64, stop: &Rc<SyncHandle>) -> (i64, IoBlock) {
    let mut io = IoBlock::empty();
    io.budget = i64::MAX;
    // SAFETY: the caller's contract; `io` is live, `s` and `stop` live handles.
    let v = unsafe {
        std::mem::transmute::<
            usize,
            extern "C" fn(*mut IoBlock, *const SyncHandle, i64, *const SyncHandle) -> i64,
        >(code)(&mut io, Rc::as_ptr(s), n, Rc::as_ptr(stop))
    };
    (v, io)
}

#[test]
fn compiled_latches_race_the_hosts_double_publish_and_see_whole_buffers_in_order() {
    let h = Harness::new(THREADS, &["watch"]);
    let watch = h.code_of("watch") as usize;
    let slot = SlotBuf::new(ElemKind::I64);
    let stop = AtomicCell::new(0);
    let bad = std::thread::scope(|sc| {
        let compiled = {
            let (slot, stop) = (Arc::clone(&slot), Arc::clone(&stop));
            sc.spawn(move || {
                let handle = SyncHandle::slot(slot);
                let stop = SyncHandle::atomic(KIND_BOOL, stop).unwrap();
                // SAFETY: `watch` is `(io, BufferSlot[int], int, Atomic[bool]) -> int`; the
                // harness outlives the scope.
                let (bad, io) = unsafe { call(watch, &handle, N, &stop) };
                assert_eq!(io.fault.code, FAULT_NONE);
                bad
            })
        };
        let until = std::time::Instant::now() + PATIENCE;
        let mut freed_on_the_spot = 0usize;
        let mut collected = 0usize;
        let mut k = 1i64;
        while k <= N {
            collected += slot.collect().unwrap();
            // Publish twice in a row where the latch may take either: the first may be freed
            // here, or already be pending, or already be current.
            for _ in 0..2 {
                if k > N {
                    break;
                }
                let new = ints(&[k, k, k, k]);
                match slot.publish(new) {
                    Ok(replaced) => {
                        freed_on_the_spot += usize::from(replaced);
                        k += 1;
                    }
                    Err(SlotError::Full) => {
                        if std::time::Instant::now() > until || compiled.is_finished() {
                            stop.bits.store(1, Ordering::Release);
                            break;
                        }
                        std::hint::spin_loop();
                    }
                    Err(e) => panic!("{e:?}"),
                }
            }
            if std::time::Instant::now() > until {
                stop.bits.store(1, Ordering::Release);
                break;
            }
        }
        // Compiled code has until the deadline to see the last buffer.
        while !compiled.is_finished() && std::time::Instant::now() < until {
            std::hint::spin_loop();
        }
        stop.bits.store(1, Ordering::Release);
        let bad = compiled.join().unwrap();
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
    assert_eq!(
        bad, 0,
        "buffers that arrived torn or out of order (-1: the last one never arrived)"
    );
}

/// The orderings are in the instructions, as for `Atomic` and `Ring`: on aarch64 a latch loads
/// the return queue's head with `ldar` and stores its tail with `stlr`, and takes the pending
/// pointer with an atomic exchange that has acquire and release ordering (`swpal`, or a
/// load-exclusive and store-exclusive pair `ldaxr` and `stlxr`). On x86-64 the exchange is an
/// `xchg` (which is a full barrier) and the tail store is a `mov` and an `mfence`, or an `xchg`.
/// A plain `ldr`, `str` or `swp` without both orderings would let the buffer's words move across
/// the pointer, which no single-threaded test can see.
#[test]
fn the_latch_is_an_acquire_exchange_and_a_release_store_on_every_target() {
    use super::Target;
    use super::tests_sync::{emit, text_of, words32};
    let h = harness();
    const LDAR: (u32, u32) = (0xffff_fc00, 0xc8df_fc00);
    const STLR: (u32, u32) = (0xffff_fc00, 0xc89f_fc00);
    // swpal x, x, [x]: size 3, A and R set; ldaxr and stlxr for the exclusive pair.
    const SWPAL: (u32, u32) = (0xffe0_fc00, 0xf8e0_8000);
    const LDAXR: (u32, u32) = (0xffff_fc00, 0xc85f_fc00);
    const STLXR: (u32, u32) = (0xffe0_fc00, 0xc800_fc00);
    let w = words32(&text_of(&emit(&h, Target::Aarch64LinuxGnu, &["latch_i"])));
    let n = |(m, v): (u32, u32)| w.iter().filter(|x| *x & m == v).count();
    assert_eq!(
        n(LDAR),
        2,
        "both indices of the return queue are loaded with `ldar`"
    );
    assert_eq!(
        n(STLR),
        1,
        "the tail of the return queue is stored with `stlr`"
    );
    assert!(
        n(SWPAL) == 1 || (n(LDAXR) == 1 && n(STLXR) == 1),
        "the pending pointer is taken with one acquire-release exchange ({} swpal, {} ldaxr, {} stlxr)",
        n(SWPAL),
        n(LDAXR),
        n(STLXR)
    );
    let x = text_of(&emit(&h, Target::X86_64LinuxGnu, &["latch_i"]));
    let xchg = x
        .windows(2)
        .filter(|w| w[0] & 0xf0 == 0x40 && w[1] == 0x87)
        .count();
    let fences = x.windows(3).filter(|w| *w == [0x0f, 0xae, 0xf0]).count();
    // The exchange of `pending` is an `xchg`; the store of the tail is a `mov` and an `mfence`, or
    // another `xchg`.
    assert!(xchg >= 1, "an `xchg` takes the pending pointer");
    assert!(
        xchg >= 2 || fences >= 1,
        "the store of the tail is sequentially consistent ({xchg} xchg, {fences} mfence)"
    );
}

/// The positive controls of the differential comparison: each mutation of the latch's lowering
/// makes the two tiers differ on the state it is built for, and the comparison sees it. (Without
/// these, a comparison that compared nothing would pass.)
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
    let differ = got != want || state(&a) != state(&b);
    // A latch that ignores a full queue writes one entry over another: the slot's `Drop` would
    // free that buffer twice. The mutated run's slot is leaked instead.
    std::mem::forget(b);
    differ
}

#[test]
fn a_latch_that_never_installs_the_buffer_is_seen() {
    let s = spec(ElemKind::I64, Some(ints(&[1])), Some(ints(&[2, 3])));
    assert!(!differs(Mutation::None, "latch_read_i", &s));
    assert!(differs(Mutation::SlotNoInstall, "latch_read_i", &s));
}

#[test]
fn a_latch_that_ignores_a_full_queue_is_seen() {
    let full = Spec {
        given_back: 4,
        ..spec(ElemKind::I64, Some(ints(&[1])), Some(ints(&[2])))
    };
    assert!(!differs(Mutation::None, "latch_i", &full));
    assert!(differs(Mutation::SlotIgnoreFull, "latch_i", &full));
}
