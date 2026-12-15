//! The differential tests of compiled buffers (plan row 8): `Buffer`, `Slice` and `SliceMut` of
//! every element type, element reads and writes, `len`, the bulk operations, buffers reached
//! through a class field and a list, writes to a frozen buffer, aliasing, and what the compiled
//! code allocates. Every function runs compiled and in the interpreter on equal buffers; the
//! results and the bytes of every buffer afterwards are compared bit for bit (NaN payloads
//! included), and a fault must be the same fault in the same function on the same line.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::rc::Rc;

use colibri_core::buf::{BufObj, ElemKind};
use colibri_core::value::Value as CoValue;
use colibri_rt_abi::{
    FAULT_BOUNDS, FAULT_CONVERT, FAULT_FROZEN_WRITE, FAULT_INTRINSIC, FAULT_NONE,
};

use super::tests::{Arg, Harness, Outcome, contents};

// ---- the counting allocator (the test binary's, counts only on the thread that armed it) ----

struct Counting;

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
    static FREES: Cell<u64> = const { Cell::new(0) };
}

// SAFETY: every method forwards to `System` unchanged, with the caller's arguments, so the
// contract of `GlobalAlloc` is the one `System` already keeps; the thread-local counters are
// `const`-initialised `Cell`s, which never allocate. A `realloc` counts as one allocation and
// one free: it may move the block.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if ARMED.with(Cell::get) {
            ALLOCS.with(|c| c.set(c.get() + 1));
        }
        // SAFETY: the caller upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { System.alloc(l) }
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        if ARMED.with(Cell::get) {
            ALLOCS.with(|c| c.set(c.get() + 1));
        }
        // SAFETY: as above.
        unsafe { System.alloc_zeroed(l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        if ARMED.with(Cell::get) {
            ALLOCS.with(|c| c.set(c.get() + 1));
            FREES.with(|c| c.set(c.get() + 1));
        }
        // SAFETY: as above.
        unsafe { System.realloc(p, l, n) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        if ARMED.with(Cell::get) {
            FREES.with(|c| c.set(c.get() + 1));
        }
        // SAFETY: as above.
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// The allocations and frees `f` makes on this thread.
pub(super) fn count(f: impl FnOnce()) -> (u64, u64) {
    ALLOCS.with(|c| c.set(0));
    FREES.with(|c| c.set(0));
    ARMED.with(|c| c.set(true));
    f();
    ARMED.with(|c| c.set(false));
    (ALLOCS.with(Cell::get), FREES.with(Cell::get))
}

// ---- buffers and inputs ----

/// `float`s with the values where a store, a widening or a product goes wrong: two NaNs of
/// different payload and sign, a signalling one, both zeros, infinities, a subnormal.
pub(super) const F64S: [f64; 12] = [
    0.0,
    -0.0,
    1.5,
    -2.25,
    1e300,
    -1e300,
    f64::INFINITY,
    f64::NEG_INFINITY,
    f64::NAN,
    f64::from_bits(0x7ff4_0000_0000_0007),
    f64::from_bits(0xfff8_0000_0000_0003),
    5e-324,
];

/// The same for `f32` elements, as bit patterns (a signalling NaN among them).
pub(super) const F32S: [u32; 10] = [
    0x0000_0000,
    0x8000_0000,
    0x3fc0_0000,
    0xc010_0000,
    0x7f80_0000,
    0xff80_0000,
    0x7fc0_0000,
    0x7fa0_0005,
    0xffc0_0009,
    0x0000_0001,
];

pub(super) fn buffer(elem: ElemKind, n: usize, value: impl Fn(usize) -> CoValue) -> Rc<BufObj> {
    let b = BufObj::zeroed(elem, n).expect("a small buffer");
    for i in 0..n {
        b.set(i as i64, &value(i)).expect("an element of the type");
    }
    b
}

pub(super) fn bf64(n: usize) -> Rc<BufObj> {
    buffer(ElemKind::F64, n, |i| {
        CoValue::Float(F64S[(i * 5 + 2) % F64S.len()])
    })
}

pub(super) fn bf32(n: usize) -> Rc<BufObj> {
    buffer(ElemKind::F32, n, |i| {
        CoValue::F32(f32::from_bits(F32S[(i * 3 + 1) % F32S.len()]))
    })
}

/// The same without a NaN: an operation on one of these and a NaN is deterministic.
pub(super) fn bf64_plain(n: usize) -> Rc<BufObj> {
    buffer(ElemKind::F64, n, |i| {
        CoValue::Float(F64S[[0, 1, 2, 3, 4, 5, 6, 7, 11][(i * 5 + 2) % 9]])
    })
}

pub(super) fn bf32_plain(n: usize) -> Rc<BufObj> {
    buffer(ElemKind::F32, n, |i| {
        CoValue::F32(f32::from_bits(F32S[[0, 1, 2, 3, 4, 5, 9][(i * 3 + 1) % 7]]))
    })
}

fn bi32(n: usize) -> Rc<BufObj> {
    buffer(ElemKind::I32, n, |i| CoValue::Int(i as i64 * -70_001 + 5))
}

fn bi64(n: usize) -> Rc<BufObj> {
    buffer(ElemKind::I64, n, |i| {
        CoValue::Int((i as i64).wrapping_mul(i64::MAX / 3).wrapping_sub(7))
    })
}

fn bu8(n: usize) -> Rc<BufObj> {
    buffer(ElemKind::U8, n, |i| CoValue::Int((i as i64 * 37) % 256))
}

/// Runs `name` in the interpreter on the arguments `make` gives and compiled on the arguments
/// it gives again (buffers are shared between positions as `make` shares them: the same buffer
/// twice is an alias in both tiers), and compares the outcomes and the bytes of every buffer
/// afterwards.
fn check_bufs(h: &mut Harness, name: &str, make: &dyn Fn() -> Vec<Arg>) -> Outcome {
    check_with(h, name, make, false)
}

/// As [`check_bufs`], but a float element, or a `float` result, that is a NaN in one tier need
/// only be a NaN in the other. The result of an operation on two NaNs of different payloads is
/// the payload of one of them, and which one is the hardware's and the code generator's choice
/// (the operands of a commutative operation may be swapped): it is unspecified across tiers, so
/// the tests that put NaNs on both sides of an operation compare the class of the NaN only (and
/// the others compare bit for bit).
fn check_loose(h: &mut Harness, name: &str, make: &dyn Fn() -> Vec<Arg>) -> Outcome {
    check_with(h, name, make, true)
}

pub(super) fn same_elements(x: &BufObj, y: &BufObj, loose: bool) -> bool {
    let (a, b) = (x.to_bytes(), y.to_bytes());
    if !loose || a == b {
        return a == b;
    }
    let w = match x.elem() {
        ElemKind::F32 => 4,
        ElemKind::F64 => 8,
        _ => return false,
    };
    let nan = |c: &[u8]| {
        if w == 4 {
            f32::from_le_bytes(c.try_into().unwrap()).is_nan()
        } else {
            f64::from_le_bytes(c.try_into().unwrap()).is_nan()
        }
    };
    a.len() == b.len()
        && a.chunks(w)
            .zip(b.chunks(w))
            .all(|(p, q)| p == q || (nan(p) && nan(q)))
}

fn check_with(h: &mut Harness, name: &str, make: &dyn Fn() -> Vec<Arg>, loose: bool) -> Outcome {
    let (a, b) = (make(), make());
    let want = h.interpret(name, &a);
    let (got, io) = h.run_compiled(name, &b);
    let nan = |o: &Outcome| matches!(o, Outcome::Float(x) if f64::from_bits(*x).is_nan());
    assert!(
        got == want || (loose && nan(&got) && nan(&want)),
        "{name}: compiled {got:?}, interpreter {want:?}"
    );
    if let Outcome::Fault(o) = &got {
        assert_eq!(io.fault.code, o.code);
    } else {
        assert_eq!(io.fault.code, FAULT_NONE);
    }
    for (i, (x, y)) in a.iter().zip(&b).enumerate() {
        if let (Arg::Buf(x), Arg::Buf(y)) = (x, y) {
            assert!(
                same_elements(x, y, loose),
                "{name}: argument {i} after the call: {:?} and {:?}",
                x.to_bytes(),
                y.to_bytes()
            );
            assert_eq!(x.is_frozen(), y.is_frozen());
        }
    }
    got
}

pub(super) fn faults(o: &Outcome, code: u32) -> bool {
    matches!(o, Outcome::Fault(f) if f.code == code)
}

/// Indices around the ends of a buffer of 8, and far outside.
const INDICES: [i64; 9] = [0, 1, 7, 8, 9, -1, i64::MIN, i64::MAX, 1 << 32];

// ---- the programs ----

pub(super) const BUFFERS: &str = r#"
fn rw(b: Buffer[float], k: float) -> float {
    let mut s = 0.0
    for i in 0..b.len() {
        b[i] = float(i) * k
        s += b[i]
        b[i] += 1.0
    }
    return s
}
fn get(b: Buffer[float], i: int) -> float { return b[i] }
fn put(b: Buffer[float], i: int, v: float) { b[i] = v }
fn len_of(b: Buffer[float]) -> int { return b.len() }
fn len_i(b: Buffer[int]) -> int { return b.len() }
fn put_i(b: Buffer[int], i: int, v: int) { b[i] = v }
fn get_i(b: Buffer[int], i: int) -> int { return b[i] }
fn swap01(b: Buffer[float]) {
    let t = b[0]
    b[0] = b[1]
    b[1] = t
}
"#;

#[test]
fn row_buffer_index_read_write_len() {
    let mut h = Harness::new(
        BUFFERS,
        &[
            "rw", "get", "put", "len_of", "len_i", "put_i", "get_i", "swap01",
        ],
    );
    let mut nfaults = 0;
    for n in [0, 1, 2, 8] {
        check_bufs(&mut h, "len_of", &|| vec![Arg::Buf(bf64(n))]);
        check_bufs(&mut h, "len_i", &|| vec![Arg::Buf(bi64(n))]);
        for k in F64S {
            check_bufs(&mut h, "rw", &|| vec![Arg::Buf(bf64(n)), Arg::Float(k)]);
        }
        for i in INDICES {
            let r = check_bufs(&mut h, "get", &|| vec![Arg::Buf(bf64(n)), Arg::Int(i)]);
            nfaults += usize::from(faults(&r, FAULT_BOUNDS));
            for v in F64S {
                let r = check_bufs(&mut h, "put", &|| {
                    vec![Arg::Buf(bf64(n)), Arg::Int(i), Arg::Float(v)]
                });
                nfaults += usize::from(faults(&r, FAULT_BOUNDS));
            }
            for v in [0, -1, i64::MIN, i64::MAX, 12345] {
                check_bufs(&mut h, "put_i", &|| {
                    vec![Arg::Buf(bi64(n)), Arg::Int(i), Arg::Int(v)]
                });
            }
            check_bufs(&mut h, "get_i", &|| vec![Arg::Buf(bi64(n)), Arg::Int(i)]);
        }
        check_bufs(&mut h, "swap01", &|| vec![Arg::Buf(bf64(n))]);
    }
    // Reads and writes at 0..=8 of a buffer of 8: the last two of each of the 4 lengths and the
    // far ones fault, and nothing else does.
    assert!(nfaults > 100, "{nfaults}");
}

/// The fault names the length and the index like a list's (`aux`: the length in the high half,
/// the index saturated to an `i32` in the low half).
#[test]
fn a_bounds_fault_of_a_buffer_names_the_length_and_the_index() {
    let h = Harness::new(BUFFERS, &["get", "put"]);
    for (i, low) in [
        (8, 8u64),
        (-1, 0xFFFF_FFFF),
        (1 << 32, 0x7FFF_FFFF),
        (i64::MIN, 0x8000_0000),
    ] {
        let b = bf64(8);
        let (out, io) = h.run_compiled("get", &[Arg::Buf(b.clone()), Arg::Int(i)]);
        assert!(faults(&out, FAULT_BOUNDS));
        assert_eq!(io.fault.aux, (8 << 32) | low as i64, "{i}");
        let (out, io) = h.run_compiled("put", &[Arg::Buf(b), Arg::Int(i), Arg::Float(1.0)]);
        assert!(faults(&out, FAULT_BOUNDS));
        assert_eq!(io.fault.aux, (8 << 32) | low as i64, "{i}");
    }
}

// ---- narrow elements ----

pub(super) const NARROW: &str = r#"
fn getf32(b: Buffer[f32], i: int) -> float {
    let a: float = b[i]
    return a
}
fn getf32c(b: Buffer[f32], i: int) -> float { return float(b[i]) }
fn putf32(b: Buffer[f32], i: int, v: float) { b[i] = f32(v) }
fn get32(b: Buffer[i32], i: int) -> int { return b[i] }
fn put32(b: Buffer[i32], i: int, v: int) { b[i] = i32(v) }
fn get8(b: Buffer[u8], i: int) -> int { return b[i] }
fn put8(b: Buffer[u8], i: int, v: int) { b[i] = u8(v) }
fn f32_copy(a: Buffer[f32], b: Buffer[f32], i: int) { b[i] = a[i] }
fn f32_local(b: Buffer[f32], i: int) -> float {
    let t = b[i]
    b[0] = t
    let u: float = t
    return u
}
fn f32_gain(b: Buffer[f32], k: float) {
    for i in 0..b.len() { b[i] = f32(float(b[i]) * k) }
}
fn f32_lit(b: Buffer[f32]) { b[0] = f32(0.5) }
fn mixed(f: Buffer[f32], n: Buffer[i32], u: Buffer[u8], x: float, i: int) -> float {
    let a: float = f[i]
    f[i] = f32(x)
    n[i] = i32(n[i] + u[i] + i)
    u[i] = u8(u[i] + 1)
    return a + float(n[i]) + float(u[i])
}
"#;

pub(super) const NARROW_FNS: [&str; 13] = [
    "getf32",
    "getf32c",
    "putf32",
    "get32",
    "put32",
    "get8",
    "put8",
    "f32_copy",
    "f32_local",
    "f32_gain",
    "f32_lit",
    "mixed",
    "f32_gain",
];

/// Values around the edges of `i32` and `u8`.
const EDGES: [i64; 13] = [
    0,
    1,
    -1,
    127,
    128,
    255,
    256,
    i32::MAX as i64,
    i32::MAX as i64 + 1,
    i32::MIN as i64,
    i32::MIN as i64 - 1,
    i64::MIN,
    i64::MAX,
];

#[test]
fn row_buffer_narrow_element_types() {
    let mut h = Harness::new(NARROW, &NARROW_FNS[..12]);
    let (mut converts, mut bounds) = (0, 0);
    for i in [0, 3, 7, 8, -1] {
        let r = check_bufs(&mut h, "getf32", &|| vec![Arg::Buf(bf32(8)), Arg::Int(i)]);
        bounds += usize::from(faults(&r, FAULT_BOUNDS));
        check_bufs(&mut h, "getf32c", &|| vec![Arg::Buf(bf32(8)), Arg::Int(i)]);
        check_bufs(&mut h, "f32_local", &|| {
            vec![Arg::Buf(bf32(8)), Arg::Int(i)]
        });
        check_bufs(&mut h, "f32_copy", &|| {
            vec![Arg::Buf(bf32(8)), Arg::Buf(bf32(8)), Arg::Int(i)]
        });
        // The same buffer as source and destination.
        check_bufs(&mut h, "f32_copy", &|| {
            let b = bf32(8);
            vec![Arg::Buf(b.clone()), Arg::Buf(b), Arg::Int(i)]
        });
        for v in F64S {
            check_bufs(&mut h, "putf32", &|| {
                vec![Arg::Buf(bf32(8)), Arg::Int(i), Arg::Float(v)]
            });
        }
        let r = check_bufs(&mut h, "get32", &|| vec![Arg::Buf(bi32(8)), Arg::Int(i)]);
        bounds += usize::from(faults(&r, FAULT_BOUNDS));
        check_bufs(&mut h, "get8", &|| vec![Arg::Buf(bu8(8)), Arg::Int(i)]);
        for v in EDGES {
            let r = check_bufs(&mut h, "put32", &|| {
                vec![Arg::Buf(bi32(8)), Arg::Int(i), Arg::Int(v)]
            });
            converts += usize::from(faults(&r, FAULT_CONVERT));
            let r = check_bufs(&mut h, "put8", &|| {
                vec![Arg::Buf(bu8(8)), Arg::Int(i), Arg::Int(v)]
            });
            converts += usize::from(faults(&r, FAULT_CONVERT));
        }
        for x in F64S {
            check_bufs(&mut h, "mixed", &|| {
                vec![
                    Arg::Buf(bf32(8)),
                    Arg::Buf(bi32(8)),
                    Arg::Buf(bu8(8)),
                    Arg::Float(x),
                    Arg::Int(i),
                ]
            });
        }
    }
    for k in F64S {
        check_bufs(&mut h, "f32_gain", &|| {
            vec![Arg::Buf(bf32(8)), Arg::Float(k)]
        });
    }
    check_bufs(&mut h, "f32_lit", &|| vec![Arg::Buf(bf32(8))]);
    check_bufs(&mut h, "f32_lit", &|| vec![Arg::Buf(bf32(0))]);
    assert!(converts > 20 && bounds >= 4, "{converts} {bounds}");
}

/// A value a narrowing conversion refuses is the `CONVERT` fault in both tiers, and the buffer
/// keeps what it had; the bounds of `i32` themselves fit.
#[test]
fn a_narrowing_store_that_does_not_fit_faults_and_leaves_the_buffer_alone() {
    let mut h = Harness::new(NARROW, &["put32", "put8"]);
    let (b, w) = (bu8(4), bu8(4));
    let before = b.to_bytes();
    let out = h.interpret("put8", &[Arg::Buf(b.clone()), Arg::Int(1), Arg::Int(256)]);
    let (got, io) = h.run_compiled("put8", &[Arg::Buf(w.clone()), Arg::Int(1), Arg::Int(256)]);
    assert_eq!(got, out);
    assert!(faults(&got, FAULT_CONVERT));
    assert_eq!(io.fault.code, FAULT_CONVERT);
    assert_eq!(w.to_bytes(), before);
    let b = bi32(4);
    let before = b.to_bytes();
    let (got, _) = h.run_compiled(
        "put32",
        &[Arg::Buf(b.clone()), Arg::Int(1), Arg::Int(1 << 31)],
    );
    assert!(faults(&got, FAULT_CONVERT));
    assert_eq!(b.to_bytes(), before);
    let (got, _) = h.run_compiled(
        "put32",
        &[Arg::Buf(b.clone()), Arg::Int(1), Arg::Int(-(1 << 31))],
    );
    assert_eq!(got, Outcome::Unit);
    let (got, _) = h.run_compiled(
        "put32",
        &[Arg::Buf(b.clone()), Arg::Int(2), Arg::Int((1 << 31) - 1)],
    );
    assert_eq!(got, Outcome::Unit);
    assert_eq!(b.get(1).unwrap(), CoValue::Int(i64::from(i32::MIN)));
    assert_eq!(b.get(2).unwrap(), CoValue::Int(i64::from(i32::MAX)));
}

/// `float(i)` and `f32(x)` on their own (not fused into a store): the integers where `int` to
/// `float` rounds (ties to even above 2^53, and above 2^24, where a conversion through `f32`
/// would round once more), and the `float`s where `f32` rounds, overflows or underflows.
const CONVERT: &str = r#"
fn i2f(v: int) -> float { return float(v) }
fn f2f32(b: Buffer[f32], x: float) {
    let t = f32(x)
    b[0] = t
}
"#;

#[test]
fn int_to_float_and_float_to_f32_round_like_the_interpreter() {
    let mut h = Harness::new(CONVERT, &["i2f", "f2f32"]);
    let p53 = 1i64 << 53;
    for v in [
        0,
        -1,
        (1 << 24) + 1,
        -(1 << 24) - 1,
        p53 + 1,
        p53 + 3,
        -p53 - 1,
        -p53 - 3,
        i64::MAX,
        i64::MAX - 1024,
        i64::MIN,
        i64::MIN + 1,
    ] {
        check_bufs(&mut h, "i2f", &|| vec![Arg::Int(v)]);
    }
    let halfway = f64::from(1.0f32) + f64::from(f32::EPSILON) / 2.0;
    for x in F64S.into_iter().chain([
        halfway,
        -halfway,
        f64::from(f32::MAX) * (1.0 + f64::EPSILON),
        3.4028235677973366e38,
        1e-46,
        f64::from(f32::from_bits(1)) / 2.0,
    ]) {
        check_bufs(&mut h, "f2f32", &|| vec![Arg::Buf(bf32(2)), Arg::Float(x)]);
    }
}

// ---- bulk operations ----

pub(super) const BULK: &str = r#"
fn b_fill(b: Buffer[float], v: float) { b.fill(v) }
fn b_fill32(b: Buffer[f32], v: float) { b.fill(f32(v)) }
fn b_filli(b: Buffer[i32], v: int) { b.fill(i32(v)) }
fn b_fill8(b: Buffer[u8], v: int) { b.fill(u8(v)) }
fn b_fill64(b: Buffer[int], v: int) { b.fill(v) }
fn b_copy(d: Buffer[float], s: Buffer[float]) { d.copy_from(s) }
fn b_copy32(d: Buffer[f32], s: Buffer[f32]) { d.copy_from(s) }
fn b_copyi(d: Buffer[i32], s: Buffer[i32]) { d.copy_from(s) }
fn b_copy8(d: Buffer[u8], s: Buffer[u8]) { d.copy_from(s) }
fn b_copy64(d: Buffer[int], s: Buffer[int]) { d.copy_from(s) }
fn b_scale(b: Buffer[float], k: float) { b.scale(k) }
fn b_scale32(b: Buffer[f32], k: float) { b.scale(k) }
fn b_add(d: Buffer[float], s: Buffer[float], k: float) { d.add_from(s, k) }
fn b_add32(d: Buffer[f32], s: Buffer[f32], k: float) { d.add_from(s, k) }
fn b_scale_from(d: Buffer[float], s: Buffer[float], k: float) { d.scale_from(s, k) }
fn b_scale_from32(d: Buffer[f32], s: Buffer[f32], k: float) { d.scale_from(s, k) }
fn b_all(o: SliceMut[float], a: Slice[float], m: SliceMut[float], k: float) {
    o.fill(k)
    m.copy_from(a)
    o.scale(0.5)
    m.add_from(a, k)
    o.add_from(m, 2.0)
    m.scale_from(o, k)
}
fn b_all_buf(a: Buffer[float], b: Buffer[float], c: Buffer[float], k: float) {
    b_all(a, b, c, k)
}
"#;

pub(super) const BULK_FNS: [&str; 19] = [
    "b_fill",
    "b_fill32",
    "b_filli",
    "b_fill8",
    "b_fill64",
    "b_copy",
    "b_copy32",
    "b_copyi",
    "b_copy8",
    "b_copy64",
    "b_scale",
    "b_scale32",
    "b_add",
    "b_add32",
    "b_scale_from",
    "b_scale_from32",
    "b_all",
    "b_all_buf",
    "b_all",
];

#[test]
fn row_buffer_bulk_operations() {
    let mut h = Harness::new(BULK, &BULK_FNS[..18]);
    let mut mismatched = 0;
    for n in [0usize, 1, 3, 8, 17] {
        for k in F64S {
            check_bufs(&mut h, "b_fill", &|| vec![Arg::Buf(bf64(n)), Arg::Float(k)]);
            check_bufs(&mut h, "b_fill32", &|| {
                vec![Arg::Buf(bf32(n)), Arg::Float(k)]
            });
            check_loose(&mut h, "b_scale", &|| {
                vec![Arg::Buf(bf64(n)), Arg::Float(k)]
            });
            check_loose(&mut h, "b_scale32", &|| {
                vec![Arg::Buf(bf32(n)), Arg::Float(k)]
            });
            for (name, make) in [
                ("b_add", &(|| (bf64(n), bf64(n + 1))) as &dyn Fn() -> _),
                ("b_scale_from", &|| (bf64(n), bf64(n))),
            ] {
                let r = check_loose(&mut h, name, &|| {
                    let (d, s) = make();
                    vec![Arg::Buf(d), Arg::Buf(s), Arg::Float(k)]
                });
                mismatched += usize::from(faults(&r, FAULT_INTRINSIC));
            }
            check_loose(&mut h, "b_add32", &|| {
                vec![Arg::Buf(bf32(n)), Arg::Buf(bf32(n)), Arg::Float(k)]
            });
            check_loose(&mut h, "b_scale_from32", &|| {
                vec![Arg::Buf(bf32(n)), Arg::Buf(bf32(n)), Arg::Float(k)]
            });
            // Onto itself: the two operands are one buffer.
            for name in ["b_add", "b_scale_from"] {
                check_loose(&mut h, name, &|| {
                    let b = bf64(n);
                    vec![Arg::Buf(b.clone()), Arg::Buf(b), Arg::Float(k)]
                });
            }
            for name in ["b_add32", "b_scale_from32"] {
                check_loose(&mut h, name, &|| {
                    let b = bf32(n);
                    vec![Arg::Buf(b.clone()), Arg::Buf(b), Arg::Float(k)]
                });
            }
            check_loose(&mut h, "b_all", &|| {
                vec![
                    Arg::Buf(bf64(n)),
                    Arg::Buf(bf64(n)),
                    Arg::Buf(bf64(n)),
                    Arg::Float(k),
                ]
            });
            check_loose(&mut h, "b_all_buf", &|| {
                let b = bf64(n);
                vec![
                    Arg::Buf(b.clone()),
                    Arg::Buf(b.clone()),
                    Arg::Buf(b),
                    Arg::Float(k),
                ]
            });
        }
        for v in [0, 1, -1, 255, 256, i32::MIN as i64, i64::MAX, i64::MIN] {
            check_bufs(&mut h, "b_filli", &|| vec![Arg::Buf(bi32(n)), Arg::Int(v)]);
            check_bufs(&mut h, "b_fill8", &|| vec![Arg::Buf(bu8(n)), Arg::Int(v)]);
            check_bufs(&mut h, "b_fill64", &|| vec![Arg::Buf(bi64(n)), Arg::Int(v)]);
        }
        check_bufs(&mut h, "b_copy", &|| {
            vec![Arg::Buf(bf64(n)), Arg::Buf(bf64(n + 2))]
        });
        for (name, make) in [
            ("b_copy", &(|| (bf64(n), bf64(n))) as &dyn Fn() -> _),
            ("b_copy", &|| (bf64(n), bf64(n + 1))),
        ] {
            let r = check_bufs(&mut h, name, &|| {
                let (d, s) = make();
                vec![Arg::Buf(d), Arg::Buf(s)]
            });
            mismatched += usize::from(faults(&r, FAULT_INTRINSIC));
        }
        check_bufs(&mut h, "b_copy32", &|| {
            vec![Arg::Buf(bf32(n)), Arg::Buf(bf32(n))]
        });
        check_bufs(&mut h, "b_copyi", &|| {
            vec![Arg::Buf(bi32(n)), Arg::Buf(bi32(n))]
        });
        check_bufs(&mut h, "b_copy8", &|| {
            vec![Arg::Buf(bu8(n)), Arg::Buf(bu8(n))]
        });
        check_bufs(&mut h, "b_copy64", &|| {
            vec![Arg::Buf(bi64(n)), Arg::Buf(bi64(n))]
        });
        // `copy_from` of a buffer onto itself leaves it as it is.
        for name in ["b_copy", "b_copy32", "b_copyi", "b_copy8", "b_copy64"] {
            check_bufs(&mut h, name, &|| {
                let b = match name {
                    "b_copy" => bf64(n),
                    "b_copy32" => bf32(n),
                    "b_copyi" => bi32(n),
                    "b_copy8" => bu8(n),
                    _ => bi64(n),
                };
                vec![Arg::Buf(b.clone()), Arg::Buf(b)]
            });
        }
    }
    assert!(mismatched >= 10, "{mismatched}");
}

/// A bulk operation is a call through the table, so the stack bound of a function that makes one
/// has the run-time functions' allowance on top of its frames (design 7.4.8); an element access
/// is inline and adds nothing.
#[test]
fn a_bulk_operation_counts_the_run_time_stack_and_an_element_access_does_not() {
    let roots = [
        "get",
        "put",
        "b_fill32",
        "b_copy8",
        "b_scale",
        "b_scale_from32",
        "b_all_buf",
    ];
    let h = Harness::new(&format!("{BUFFERS}{BULK}"), &roots);
    let bound = |name: &str| {
        let id = h.fn_id(name);
        let (_, b) = h
            .compiled
            .stack
            .roots
            .iter()
            .find(|(f, _)| *f == id)
            .unwrap();
        *b
    };
    for name in &roots[2..] {
        assert!(
            bound(name) >= super::RUNTIME_STACK,
            "{name}: {}",
            bound(name)
        );
    }
    for name in &roots[..2] {
        assert!(
            bound(name) < super::RUNTIME_STACK,
            "{name}: {}",
            bound(name)
        );
    }
}

/// With a NaN on one side of an operation only, the payload is kept and the sign too, in both
/// tiers alike (a NaN that meets a NaN is the case the loose comparison is for).
#[test]
fn bulk_arithmetic_keeps_the_payload_of_a_single_nan_bit_for_bit() {
    let mut h = Harness::new(BULK, &BULK_FNS[..18]);
    for n in [1usize, 3, 8, 17] {
        for k in F64S.into_iter().filter(|k| !k.is_nan()) {
            check_bufs(&mut h, "b_scale", &|| {
                vec![Arg::Buf(bf64(n)), Arg::Float(k)]
            });
            check_bufs(&mut h, "b_scale32", &|| {
                vec![Arg::Buf(bf32(n)), Arg::Float(k)]
            });
            // A product of the plain operands that is itself a NaN (infinity by zero) would meet
            // the NaN on the other side.
            if !k.is_finite() || k == 0.0 {
                continue;
            }
            for (d, s) in [(true, false), (false, true)] {
                let m64 = |nan: bool| if nan { bf64(n) } else { bf64_plain(n) };
                let m32 = |nan: bool| if nan { bf32(n) } else { bf32_plain(n) };
                for name in ["b_add", "b_scale_from"] {
                    check_bufs(&mut h, name, &|| {
                        vec![Arg::Buf(m64(d)), Arg::Buf(m64(s)), Arg::Float(k)]
                    });
                }
                for name in ["b_add32", "b_scale_from32"] {
                    check_bufs(&mut h, name, &|| {
                        vec![Arg::Buf(m32(d)), Arg::Buf(m32(s)), Arg::Float(k)]
                    });
                }
            }
        }
    }
}

/// The length that does not match is named by the fault: the destination's in the high half of
/// `aux`, the source's in the low half.
#[test]
fn a_bulk_operation_of_two_lengths_faults_and_names_them() {
    let h = Harness::new(BULK, &["b_copy", "b_add"]);
    let (d, s) = (bf64(3), bf64(5));
    let before = (d.to_bytes(), s.to_bytes());
    let (out, io) = h.run_compiled("b_copy", &[Arg::Buf(d.clone()), Arg::Buf(s.clone())]);
    assert!(faults(&out, FAULT_INTRINSIC));
    assert_eq!(io.fault.aux, (3 << 32) | 5);
    let (out, io) = h.run_compiled(
        "b_add",
        &[Arg::Buf(d.clone()), Arg::Buf(s.clone()), Arg::Float(1.0)],
    );
    assert!(faults(&out, FAULT_INTRINSIC));
    assert_eq!(io.fault.aux, (3 << 32) | 5);
    assert_eq!((d.to_bytes(), s.to_bytes()), before);
}

#[test]
fn a_bulk_write_to_a_frozen_buffer_faults_and_leaves_it_alone() {
    let ops: [(&str, usize); 8] = [
        ("b_fill", 2),
        ("b_copy", 2),
        ("b_scale", 2),
        ("b_add", 3),
        ("b_scale_from", 3),
        ("b_fill32", 2),
        ("b_copy32", 2),
        ("b_all", 4),
    ];
    let mut h = Harness::new(BULK, &BULK_FNS[..17]);
    for (name, argc) in ops {
        for len in [0usize, 4] {
            let make = || {
                let f32s = name.ends_with("32");
                let b = if f32s { bf32(len) } else { bf64(len) };
                b.freeze();
                let other = if f32s { bf32(len) } else { bf64(len) };
                let mut args = vec![Arg::Buf(b)];
                if name == "b_all" {
                    args.extend([Arg::Buf(bf64(len)), Arg::Buf(bf64(len)), Arg::Float(2.0)]);
                } else {
                    if argc == 3 || name.starts_with("b_copy") {
                        args.push(Arg::Buf(other));
                    }
                    if name != "b_copy" && name != "b_copy32" {
                        args.push(Arg::Float(2.0));
                    }
                }
                args
            };
            let before = match &make()[0] {
                Arg::Buf(b) => b.to_bytes(),
                _ => unreachable!(),
            };
            let r = check_bufs(&mut h, name, &make);
            assert!(faults(&r, FAULT_FROZEN_WRITE), "{name} {len}: {r:?}");
            let args = make();
            let (_, io) = h.run_compiled(name, &args);
            assert_eq!(io.fault.code, FAULT_FROZEN_WRITE);
            let Arg::Buf(b) = &args[0] else { panic!() };
            assert_eq!(b.to_bytes(), before);
        }
    }
    // Reading a frozen buffer, and the element stores, are the same: reads go, stores fault.
    let mut h = Harness::new(BUFFERS, &["get", "put", "len_of", "rw"]);
    let frozen = || {
        let b = bf64(8);
        b.freeze();
        b
    };
    let r = check_bufs(&mut h, "get", &|| vec![Arg::Buf(frozen()), Arg::Int(3)]);
    assert!(matches!(r, Outcome::Float(_)));
    check_bufs(&mut h, "len_of", &|| vec![Arg::Buf(frozen())]);
    for i in [0, 7, 8, -1] {
        let r = check_bufs(&mut h, "put", &|| {
            vec![Arg::Buf(frozen()), Arg::Int(i), Arg::Float(1.0)]
        });
        // The frozen check comes first: an out-of-bounds store to a frozen buffer is a frozen
        // write, as in the interpreter.
        assert!(faults(&r, FAULT_FROZEN_WRITE), "{i}: {r:?}");
    }
    let r = check_bufs(&mut h, "rw", &|| vec![Arg::Buf(frozen()), Arg::Float(1.0)]);
    assert!(faults(&r, FAULT_FROZEN_WRITE));
}

// ---- slices, calls between functions ----

pub(super) const SLICES: &str = r#"
fn sum_of(s: Slice[float]) -> float {
    let mut t = 0.0
    for i in 0..s.len() { t += s[i] }
    return t
}
fn ramp(o: SliceMut[float], k: float) {
    for i in 0..o.len() {
        o[i] = float(i) * k
        o[i] += 1.0
    }
}
fn both(b: Buffer[float], k: float) -> float {
    ramp(b, k)
    return sum_of(b)
}
fn mid(o: SliceMut[float], k: float) -> float {
    ramp(o, k)
    return sum_of(o) + float(o.len())
}
fn top(b: Buffer[float], k: float) -> float { return mid(b, k) + sum_of(b) }
fn first(s: Slice[float]) -> float { return s[0] }
fn put_s(o: SliceMut[float], i: int, v: float) { o[i] = v }
fn get_s(s: Slice[int], i: int) -> int { return s[i] }
fn copy_narrow(
    af: Slice[f32], bf: SliceMut[f32], ai: Slice[i32], bi: SliceMut[i32], au: Slice[u8],
    bu: SliceMut[u8],
) {
    bf.copy_from(af)
    bi.copy_from(ai)
    bu.copy_from(au)
    bf[0] = af[af.len() - 1]
    bu[0] = u8(au[1])
}
"#;

pub(super) const SLICE_FNS: [&str; 9] = [
    "sum_of",
    "ramp",
    "both",
    "top",
    "first",
    "put_s",
    "get_s",
    "copy_narrow",
    "mid",
];

#[test]
fn row_slice_index_read_write_len() {
    let mut h = Harness::new(SLICES, &SLICE_FNS);
    for n in [0usize, 1, 5, 8] {
        // A buffer of 8 holds two NaNs of different payloads, and the sum adds one to the other.
        check_loose(&mut h, "sum_of", &|| vec![Arg::Buf(bf64(n))]);
        for k in F64S {
            check_bufs(&mut h, "ramp", &|| vec![Arg::Buf(bf64(n)), Arg::Float(k)]);
            check_bufs(&mut h, "both", &|| vec![Arg::Buf(bf64(n)), Arg::Float(k)]);
            check_bufs(&mut h, "mid", &|| vec![Arg::Buf(bf64(n)), Arg::Float(k)]);
            check_bufs(&mut h, "top", &|| vec![Arg::Buf(bf64(n)), Arg::Float(k)]);
        }
        check_bufs(&mut h, "first", &|| vec![Arg::Buf(bf64(n))]);
        for i in INDICES {
            check_bufs(&mut h, "put_s", &|| {
                vec![Arg::Buf(bf64(n)), Arg::Int(i), Arg::Float(1.0)]
            });
            check_bufs(&mut h, "get_s", &|| vec![Arg::Buf(bi64(n)), Arg::Int(i)]);
        }
    }
    // A fault in the callee names the callee.
    let r = check_bufs(&mut h, "top", &|| vec![Arg::Buf(bf64(0)), Arg::Float(1.0)]);
    assert!(matches!(r, Outcome::Float(_)));
    let r = check_bufs(&mut h, "first", &|| vec![Arg::Buf(bf64(0))]);
    let Outcome::Fault(f) = r else {
        panic!("{r:?}")
    };
    assert!(
        f.function.ends_with("first") && f.code == FAULT_BOUNDS,
        "{f:?}"
    );
}

#[test]
fn row_slice_narrow_element_types() {
    let mut h = Harness::new(SLICES, &["copy_narrow"]);
    for n in [0usize, 1, 2, 6] {
        check_bufs(&mut h, "copy_narrow", &|| {
            vec![
                Arg::Buf(bf32(n)),
                Arg::Buf(bf32(n)),
                Arg::Buf(bi32(n)),
                Arg::Buf(bi32(n)),
                Arg::Buf(bu8(n)),
                Arg::Buf(bu8(n)),
            ]
        });
        // Source and destination are one buffer.
        check_bufs(&mut h, "copy_narrow", &|| {
            let (f, i, u) = (bf32(n), bi32(n), bu8(n));
            vec![
                Arg::Buf(f.clone()),
                Arg::Buf(f),
                Arg::Buf(i.clone()),
                Arg::Buf(i),
                Arg::Buf(u.clone()),
                Arg::Buf(u),
            ]
        });
    }
    check_bufs(&mut h, "copy_narrow", &|| {
        vec![
            Arg::Buf(bf32(3)),
            Arg::Buf(bf32(4)),
            Arg::Buf(bi32(3)),
            Arg::Buf(bi32(3)),
            Arg::Buf(bu8(3)),
            Arg::Buf(bu8(3)),
        ]
    });
}

#[test]
fn row_slice_bulk_operations() {
    let mut h = Harness::new(BULK, &["b_all"]);
    for k in F64S {
        for n in [0usize, 2, 9] {
            // The two writable views may be the same buffer, and one of them the readable one.
            for shape in 0..4 {
                check_loose(&mut h, "b_all", &|| {
                    let (a, b, c) = (bf64(n), bf64(n), bf64(n));
                    let (o, s, m) = match shape {
                        0 => (a.clone(), b, c),
                        1 => (a.clone(), a.clone(), c),
                        2 => (a.clone(), b, a),
                        _ => (a.clone(), a.clone(), a),
                    };
                    vec![Arg::Buf(o), Arg::Buf(s), Arg::Buf(m), Arg::Float(k)]
                });
            }
        }
    }
}

// ---- buffers in classes and lists ----

pub(super) const HOLDER: &str = r#"
class H {
    b: Buffer[float], f: Buffer[f32], bi: Buffer[i32], bu: Buffer[u8], bl: Buffer[int],
    l: List[Buffer[float]], v: float,
}
fn holder() -> H {
    let h = H {
        b: Buffer[float](8), f: Buffer[f32](8), bi: Buffer[i32](8), bu: Buffer[u8](8),
        bl: Buffer[int](8), l: [Buffer[float](8), Buffer[float](4)], v: 0.0,
    }
    for i in 0..8 {
        h.b[i] = float(i) * 1.5 - 3.0
        h.f[i] = f32(float(i) * 0.25)
        h.bi[i] = i32(i * -70001)
        h.bu[i] = u8(i * 31)
        h.bl[i] = i * 1000003
        h.l[0][i] = float(i) + 0.125
    }
    return h
}
fn sum_of(s: Slice[float]) -> float {
    let mut t = 0.0
    for i in 0..s.len() { t += s[i] }
    return t
}
fn ramp(o: SliceMut[float], k: float) {
    for i in 0..o.len() { o[i] = float(i) * k }
}
fn fld(h: H, i: int) -> float {
    h.b[i] += 1.0
    h.l[0][i % 8] += h.b[0]
    let x: float = h.f[i]
    h.f[i] = f32(x * 2.0)
    h.bi[i] = i32(h.bi[i] + h.bu[i] + 1)
    h.bu[i] = u8(i)
    h.bl[i] = h.bl[i] * 3 + h.bu[i]
    h.v = x + float(h.b.len())
    return h.v
}
fn lst(h: H, j: int, i: int) -> float {
    let b = h.l[j]
    b[i] = 2.0
    return h.l[j][i] + b[0]
}
fn view_of(h: H) -> float { return sum_of(h.b) + sum_of(h.l[1]) + sum_of(h.l[0]) }
fn ramp_field(h: H, k: float) -> float {
    ramp(h.b, k)
    ramp(h.l[1], k)
    return sum_of(h.b)
}
fn bulk_fields(h: H, k: float) {
    h.l[0].copy_from(h.b)
    h.b.scale(k)
    h.b.add_from(h.l[0], k)
    h.f.fill(f32(k))
    h.bi.copy_from(h.bi)
}
fn bulk_mismatch(h: H) { h.l[1].copy_from(h.l[0]) }
fn use_pick(h: H, w: bool, i: int) -> float {
    if w { h.b[i] = 9.0 } else { h.l[0][i] = 9.0 }
    return h.b[0] + float(h.l[0].len())
}
fn lens(h: H) -> int { return h.b.len() + h.f.len() + h.bi.len() + h.bu.len() + h.bl.len() }
"#;

pub(super) const HOLDER_FNS: [&str; 8] = [
    "fld",
    "lst",
    "view_of",
    "ramp_field",
    "bulk_fields",
    "bulk_mismatch",
    "use_pick",
    "lens",
];

fn holders(h: &mut Harness) -> (Arg, Arg) {
    (Arg::Ref(h.make("holder")), Arg::Ref(h.make("holder")))
}

#[test]
fn row_buffer_in_a_field_and_a_list() {
    let mut h = Harness::new(HOLDER, &HOLDER_FNS);
    let mut faulted = 0;
    for i in [0, 1, 7, 8, -1, 100] {
        let (a, b) = holders(&mut h);
        let r = h.check_state("fld", &a, &b, &[Arg::Int(i)]);
        faulted += usize::from(matches!(r, Outcome::Fault(_)));
        for j in [0, 1, 2, -1] {
            let (a, b) = holders(&mut h);
            let r = h.check_state("lst", &a, &b, &[Arg::Int(j), Arg::Int(i)]);
            faulted += usize::from(matches!(r, Outcome::Fault(_)));
        }
        for w in [true, false] {
            let (a, b) = holders(&mut h);
            h.check_state("use_pick", &a, &b, &[Arg::Bool(w), Arg::Int(i)]);
        }
    }
    for k in [0.0, 1.5, -2.0, f64::NAN, f64::INFINITY] {
        for name in ["ramp_field", "bulk_fields"] {
            let (a, b) = holders(&mut h);
            h.check_state(name, &a, &b, &[Arg::Float(k)]);
        }
    }
    for name in ["view_of", "lens", "bulk_mismatch"] {
        let (a, b) = holders(&mut h);
        let r = h.check_state(name, &a, &b, &[]);
        if name == "bulk_mismatch" {
            assert!(faults(&r, FAULT_INTRINSIC));
        }
    }
    assert!(faulted > 10, "{faulted}");
    // The object a field of the holder is kept alive, whatever the compiled code did.
    let (a, b) = holders(&mut h);
    h.check_state("lens", &a, &b, &[]);
}

#[test]
fn a_write_through_a_frozen_holder_faults_and_leaves_its_buffers_alone() {
    let mut h = Harness::new(HOLDER, &HOLDER_FNS);
    for (name, rest) in [
        ("fld", vec![Arg::Int(2)]),
        ("lst", vec![Arg::Int(0), Arg::Int(1)]),
        ("ramp_field", vec![Arg::Float(1.0)]),
        ("bulk_fields", vec![Arg::Float(2.0)]),
        ("use_pick", vec![Arg::Bool(true), Arg::Int(0)]),
        ("use_pick", vec![Arg::Bool(false), Arg::Int(0)]),
    ] {
        let (a, b) = holders(&mut h);
        for v in [&a, &b] {
            let Arg::Ref(v) = v else { panic!() };
            colibri_core::heap::freeze_deep(v);
        }
        let Arg::Ref(av) = &a else { panic!() };
        let before = contents(av);
        let r = h.check_state(name, &a, &b, &rest);
        assert!(faults(&r, FAULT_FROZEN_WRITE), "{name}: {r:?}");
        let Arg::Ref(bv) = &b else { panic!() };
        assert_eq!(contents(bv), before, "{name}");
    }
    // Reads of a frozen holder's buffers are fine.
    let (a, b) = holders(&mut h);
    for v in [&a, &b] {
        let Arg::Ref(v) = v else { panic!() };
        colibri_core::heap::freeze_deep(v);
    }
    let r = h.check_state("view_of", &a, &b, &[]);
    assert!(matches!(r, Outcome::Float(_)));
}

// ---- views of memory no buffer owns (what a host hands over), and the kernels themselves ----

/// A host hands a view of its own memory: partially overlapping views, in place, in both
/// directions, compared with the memmove a `Vec` makes.
#[test]
fn compiled_bulk_operations_on_overlapping_host_views_are_memmoves() {
    let h = Harness::new(BULK, &["b_copy", "b_add", "b_scale_from"]);
    let words: Vec<u64> = (0..24).map(|i| (1.0 + i as f64 * 0.5).to_bits()).collect();
    for (d0, s0) in [(0usize, 3usize), (3, 0), (2, 2), (0, 8), (8, 0), (0, 16)] {
        for (name, k) in [("b_copy", 0.0), ("b_add", 2.0), ("b_scale_from", -1.5)] {
            let mut mem = words.clone();
            let base = mem.as_mut_ptr().cast::<u8>();
            let n = 8;
            // SAFETY: both views lie inside `mem`, which outlives the call.
            let (d, s) = unsafe { (base.add(d0 * 8), base.add(s0 * 8)) };
            let mut args = vec![Arg::View(d, n), Arg::View(s, n)];
            if name != "b_copy" {
                args.push(Arg::Float(k));
            }
            let (out, _) = h.run_compiled(name, &args);
            assert_eq!(out, Outcome::Unit);
            // The reference: the same operation, element by element, the source read first
            // for a copy (memmove) and in index order for the arithmetic ones.
            let mut want = words.clone();
            match name {
                "b_copy" => want.copy_within(s0..s0 + n as usize, d0),
                _ => {
                    for i in 0..n as usize {
                        let sv = f64::from_bits(want[s0 + i]);
                        let dv = f64::from_bits(want[d0 + i]);
                        want[d0 + i] = if name == "b_add" {
                            (dv + sv * k).to_bits()
                        } else {
                            (sv * k).to_bits()
                        };
                    }
                }
            }
            // With a partial overlap, the arithmetic kernels give the in-order result (a
            // destination element is written before a later source element is read).
            assert_eq!(mem, want, "{name} {d0} {s0}");
        }
    }
}

/// The kernels are the interpreter's bulk operations bit for bit, NaN payloads included, for
/// every element type (the whole path: guard, table slot, kernel).
#[test]
fn the_kernels_give_the_bytes_of_the_interpreters_bulk_operations() {
    let ints = [0, 1, -1, 255, 256, i64::MIN];
    for (name, fresh) in [
        ("b_fill32", &(|| bf32(9)) as &dyn Fn() -> Rc<BufObj>),
        ("b_fill", &|| bf64(9)),
    ] {
        let mut h = Harness::new(BULK, &[name]);
        for x in F64S {
            check_bufs(&mut h, name, &|| vec![Arg::Buf(fresh()), Arg::Float(x)]);
        }
    }
    for (name, fresh) in [
        ("b_filli", &(|| bi32(9)) as &dyn Fn() -> Rc<BufObj>),
        ("b_fill64", &|| bi64(9)),
        ("b_fill8", &|| bu8(9)),
    ] {
        let mut h = Harness::new(BULK, &[name]);
        for x in ints {
            check_bufs(&mut h, name, &|| vec![Arg::Buf(fresh()), Arg::Int(x)]);
        }
    }
}

// ---- the compiled path allocates and frees nothing ----

#[test]
fn compiled_buffer_code_allocates_and_frees_nothing() {
    let src = format!("{BUFFERS}{NARROW}{BULK}{SLICES}");
    let h = Harness::new(
        &src,
        &[
            "rw",
            "mixed",
            "f32_gain",
            "b_all",
            "b_add32",
            "b_copy",
            "top",
            "copy_narrow",
        ],
    );
    let (f, f2, n, u) = (bf32(8), bf32(8), bi32(8), bu8(8));
    let (a, b, c) = (bf64(8), bf64(8), bf64(8));
    let calls = [
        h.prepare("rw", &[Arg::Buf(a.clone()), Arg::Float(0.5)]),
        h.prepare(
            "mixed",
            &[
                Arg::Buf(f.clone()),
                Arg::Buf(n.clone()),
                Arg::Buf(u.clone()),
                Arg::Float(2.5),
                Arg::Int(3),
            ],
        ),
        h.prepare("f32_gain", &[Arg::Buf(f.clone()), Arg::Float(0.5)]),
        h.prepare(
            "b_all",
            &[
                Arg::Buf(a.clone()),
                Arg::Buf(b.clone()),
                Arg::Buf(c.clone()),
                Arg::Float(0.25),
            ],
        ),
        h.prepare(
            "b_add32",
            &[Arg::Buf(f.clone()), Arg::Buf(f2.clone()), Arg::Float(2.0)],
        ),
        h.prepare("b_copy", &[Arg::Buf(a.clone()), Arg::Buf(b.clone())]),
        h.prepare("top", &[Arg::Buf(a.clone()), Arg::Float(1.0)]),
        h.prepare(
            "copy_narrow",
            &[
                Arg::Buf(f.clone()),
                Arg::Buf(f2.clone()),
                Arg::Buf(n.clone()),
                Arg::Buf(n.clone()),
                Arg::Buf(u.clone()),
                Arg::Buf(u.clone()),
            ],
        ),
    ];
    let mut io = h.new_io();
    let mut done = 0;
    let (allocs, frees) = count(|| {
        for _ in 0..1000 {
            for c in &calls {
                if h.run_prepared(c, &mut io) == Outcome::Unit {
                    done += 1;
                }
            }
        }
    });
    assert!(done > 0);
    assert_eq!(
        (allocs, frees),
        (0, 0),
        "the compiled calls allocated or freed"
    );
    // The counter counts: a clone of a buffer is an allocation.
    let (allocs, frees) = count(|| drop(bf64(4)));
    assert!(allocs > 0 && frees > 0, "{allocs} {frees}");
    eprintln!(
        "compiled buffer calls: 0 allocations, 0 frees over {} calls",
        8000
    );
}

// ---- what is still refused, and the contract ----

#[test]
fn what_buffers_still_cannot_do_compiled_is_refused() {
    let r = |src: &str| super::tests::refusal(src, "f").to_string();
    let m = r("fn f() -> int {\n    let b = Buffer[float](8)\n    return b.len()\n}\n");
    assert!(m.contains("f: line 2"), "{m}");
    let m = r("fn f(x: f32) -> int { return 1 }\n");
    assert!(m.contains("f32"), "{m}");
    let m = r("fn f(b: Buffer[float]) -> Buffer[float] { return b }\n");
    assert!(m.contains("as a result"), "{m}");
    let m = r("fn f(x: float) -> int {\n    let y = u64(x)\n    return 1\n}\n");
    assert!(m.contains("f: line 2") && m.contains("u64"), "{m}");
}

/// The buffer's offsets and the kernels' slots come from the layout, and a layout that numbers
/// them otherwise is refused.
#[test]
fn the_contract_reads_the_buffer_layout_and_refuses_another() {
    let l = super::contract_layout().unwrap();
    let c = super::Contract::from_layout(&l).unwrap();
    assert_eq!(
        (c.buf_ptr, c.buf_len, c.buf_frozen),
        (
            colibri_core::buf::PTR as i32,
            colibri_core::buf::LEN as i32,
            colibri_core::buf::FROZEN as i32
        )
    );
    for name in [
        "io.rt.slot.buf_fill",
        "io.rt.slot.buf_copy",
        "io.rt.slot.buf_scale",
        "io.rt.slot.buf_add_from",
        "io.rt.slot.buf_scale_from",
    ] {
        let v = l.get(name).unwrap();
        let err =
            super::Contract::from_layout(&super::tests::with_entry(&l, name, v + 1)).unwrap_err();
        assert!(err.contains(name), "{err}");
    }
    for name in [
        "buf.kind.f32",
        "buf.kind.u8",
        "buf.stride.i32",
        "buf.stride.f64",
    ] {
        let v = l.get(name).unwrap();
        let err =
            super::Contract::from_layout(&super::tests::with_entry(&l, name, v + 1)).unwrap_err();
        assert!(err.contains("buffer element"), "{name}: {err}");
    }
}
