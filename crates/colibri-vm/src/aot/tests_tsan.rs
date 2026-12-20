//! Row 14: ThreadSanitizer hook mode (real-time design 7.6; `Options::tsan`).
//!
//! This file has two halves.
//!
//! **Every build** (the first half): the hooks are emitted where they must be. The table of the
//! tests holds a recorder in the fourteen TSan slots, compiled code runs on one thread, and the log
//! of the recorder is compared with what the layout contract says the code touches: the exact
//! sequence for each form (a field of an inline object and of a block, a list header, an element
//! and its guard words, a buffer element of every width, the sync handle's immutable words, the
//! vectorized loop's 16-byte accesses), the entry and exit of every function on every path
//! (calls, faults), that no hook names the `IoBlock`, and that with the option off the code never
//! calls a hook (and the hook-mode build computes what the interpreter does). Whether TSan then
//! reports what the hooks tell it is the second half.
//!
//! **A ThreadSanitizer build** (`-Z sanitizer=thread`, `cfg(colibri_tsan)`, set by `build.rs`):
//! the two-thread stress test and the four positive controls, `tests_tsan_run`.

use std::cell::RefCell;
use std::rc::Rc;

use colibri_core::value::Value as CoValue;
use colibri_rt_abi::rt::TsanHooks;
use colibri_rt_abi::{FAULT_BOUNDS, FAULT_NONE, IoBlock};

use super::contract::Contract;
use super::harness::view_words;
use super::tests::{Arg, Harness, Outcome, Setup};
use super::tests_buf::{bf32, bf64};
use super::tests_vec::LOOPS;
use super::{Options, Target};

/// One call of a hook, as the recorder saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ev {
    /// `__tsan_func_entry(return address)`.
    Entry(usize),
    Exit,
    Read(u8, usize),
    Write(u8, usize),
    /// `__tsan_acquire(addr)`: after the load of a `Ring` index (row 10).
    Acquire(usize),
    /// `__tsan_release(addr)`: before the store of a `Ring` index.
    Release(usize),
}

thread_local! {
    static LOG: RefCell<Vec<Ev>> = const { RefCell::new(Vec::new()) };
}

fn note(e: Ev) {
    LOG.with(|l| l.borrow_mut().push(e));
}

unsafe extern "C" fn rec_entry(ra: *const u8) {
    note(Ev::Entry(ra as usize));
}
unsafe extern "C" fn rec_exit() {
    note(Ev::Exit);
}
unsafe extern "C" fn rec_acquire(a: *const u8) {
    note(Ev::Acquire(a as usize));
}
unsafe extern "C" fn rec_release(a: *const u8) {
    note(Ev::Release(a as usize));
}
macro_rules! recorders {
    ($($r:ident $w:ident $n:literal),*) => {
        $(
            unsafe extern "C" fn $r(a: *const u8) { note(Ev::Read($n, a as usize)); }
            unsafe extern "C" fn $w(a: *const u8) { note(Ev::Write($n, a as usize)); }
        )*
        /// The table slots of the unit tests: each hook appends to this thread's log.
        pub(super) const RECORDER: TsanHooks = TsanHooks {
            func_entry: rec_entry,
            func_exit: rec_exit,
            read: [$($r),*],
            write: [$($w),*],
            acquire: rec_acquire,
            release: rec_release,
        };
    };
}
recorders!(r1 w1 1, r2 w2 2, r4 w4 4, r8 w8 8, r16 w16 16);

fn take_log() -> Vec<Ev> {
    LOG.with(|l| std::mem::take(&mut *l.borrow_mut()))
}

pub(super) fn hooked(src: &str, roots: &[&str]) -> Harness {
    hooked_with(src, roots, Options::default())
}

fn hooked_with(src: &str, roots: &[&str], options: Options) -> Harness {
    let setup = Setup {
        options: Options {
            tsan: true,
            ..options
        },
        tsan_hooks: Some(RECORDER),
        ..Setup::default()
    };
    Harness::build(&setup, src, roots).expect("the hook-mode build")
}

/// Runs `name` and gives the outcome, the log of the hooks, and the address range of the block
/// the call ran with.
pub(super) fn record(
    h: &Harness,
    name: &str,
    args: &[Arg],
) -> (Outcome, Vec<Ev>, std::ops::Range<usize>) {
    let call = h.prepare(name, args);
    let mut io: IoBlock = h.new_io();
    let lo = std::ptr::from_ref(&io) as usize;
    let range = lo..lo + size_of::<IoBlock>();
    take_log();
    let out = h.run_prepared(&call, &mut io);
    let log = take_log();
    let out = if io.fault.code != FAULT_NONE {
        Outcome::Fault(super::tests::Observed {
            code: io.fault.code,
            function: h.program.fns[io.fault.fn_id as usize].name.clone(),
            line: io.fault.line,
        })
    } else {
        out
    };
    (out, log, range)
}

pub(super) fn ct() -> Contract {
    Contract::running().expect("the layout contract")
}

/// The address of the object a `CoValue` holds, as compiled code gets it.
pub(super) fn addr_of(v: &CoValue) -> usize {
    match v {
        CoValue::Obj(o) => Rc::as_ptr(o) as usize,
        CoValue::List(l) => Rc::as_ptr(l) as usize,
        CoValue::Sync(s) => Rc::as_ptr(s) as usize,
        other => panic!("not a reference: {other:?}"),
    }
}

/// A word of memory the test may read (an object it made, alive).
pub(super) fn word(at: usize) -> usize {
    // SAFETY: `at` is inside an object or a field block the test made and still holds.
    unsafe { std::ptr::read(at as *const usize) }
}

const SRC: &str = r#"
class Small { x: float, n: int }
class Big { a: float, n: int, ok: bool, xs: List[float], b: Buffer[float], s: Atomic[int], p: ParamValues }
class Mut { a: float, b: float, c: float }
class Wide { f: f32, n: i32, d: u64, ok: bool }
fn make_small() -> Small { return Small { x: 1.5, n: 2 } }
fn make_big() -> Big {
    return Big { a: 1.5, n: 2, ok: true, xs: [1.0, 2.0, 3.0], b: Buffer[float](4), s: Atomic[int](1), p: ParamValues(3) }
}
fn make_list() -> List[float] { return [1.0, 2.0, 3.0] }
fn make_wide() -> Wide { return Wide { f: f32(1.5), n: i32(-3), d: u64(9), ok: true } }
fn make_flist() -> List[f32] { return [f32(1.0), f32(2.5), f32(3.0)] }
fn make_ulist() -> List[u64] { return [u64(4), u64(5), u64(6)] }
fn make_mut() -> Mut { return Mut { a: 1.0, b: 2.0, c: 3.0 } }
fn make_atomic() -> Atomic[int] { return Atomic[int](5) }
fn make_params() -> ParamValues { return ParamValues(3) }

fn small_x(c: Small) -> float { return c.x }
fn small_set(c: Small, v: float) { c.x = v }
fn big_a(c: Big) -> float { return c.a }
fn big_ok(c: Big) -> bool { return c.ok }
fn big_set_n(c: Big, v: int) { c.n = v }
fn big_xs_get(c: Big) -> float { return c.xs[1] }
fn big_buf(c: Big) -> float { return c.b[2] }
fn big_buf_set(c: Big, v: float) { c.b[3] = v }
fn mut_sum(c: Mut) -> float { return c.a + c.b + c.c }
fn list_len(l: List[float]) -> int { return l.len() }
fn list_get(l: List[float], i: int) -> float { return l[i] }
fn list_set(l: List[float], i: int, v: float) { l[i] = v }
fn atomic_get(a: Atomic[int]) -> int { return a.load() }
fn atomic_add(a: Atomic[int]) -> int { return a.fetch_add(1) }
fn param_get(p: ParamValues, i: int) -> float { return p.get(i) }
fn param_len(p: ParamValues) -> int { return p.len() }
fn buf_get(b: Buffer[float], i: int) -> float { return b[i] }
fn buf_set(b: Buffer[float], i: int, v: float) { b[i] = v }
fn f32_get(b: Buffer[f32], i: int) -> float { return float(b[i]) }
fn f32_set(b: Buffer[f32], i: int, v: float) { b[i] = f32(v) }
fn u8_get(b: Buffer[u8], i: int) -> int { return b[i] }
fn wide_f(c: Wide) -> f32 { return c.f }
fn wide_f_set(c: Wide, v: f32) { c.f = v }
fn wide_n(c: Wide) -> i32 { return c.n }
fn wide_d_set(c: Wide, v: u64) { c.d = v }
fn wide_ok(c: Wide) -> bool { return c.ok }
fn flist_get(l: List[f32], i: int) -> f32 { return l[i] }
fn flist_set(l: List[f32], i: int, v: f32) { l[i] = v }
fn ulist_get(l: List[u64], i: int) -> u64 { return l[i] }
fn leaf(c: Small) -> float { return c.x }
fn middle(c: Small) -> float { return leaf(c) + 1.0 }
fn top(c: Small) -> float { return middle(c) + leaf(c) }
fn pure(x: float) -> float { return x * 2.0 }
fn bad_index(l: List[float]) -> float { return l[10] }
fn bad_assert(x: int) { assert(x > 0, "positive") }
fn early(x: int) -> int {
    if x > 0 { return 1 }
    return 2
}
"#;

fn build() -> Harness {
    // Every function of the source is a root: the table of the harness is the recorder's.
    let names: Vec<&str> = SRC
        .lines()
        .filter_map(|l| l.strip_prefix("fn "))
        .filter(|l| !l.starts_with("make_"))
        .filter_map(|l| l.split('(').next())
        .collect();
    hooked(SRC, &names)
}

fn made(h: &mut Harness, name: &str) -> CoValue {
    let v = h.make(name);
    h.keep(&v);
    v
}

pub(super) fn r(n: u8, a: usize) -> Ev {
    Ev::Read(n, a)
}

pub(super) fn w(n: u8, a: usize) -> Ev {
    Ev::Write(n, a)
}

/// The log without the entry's address (it is somewhere in the code of the function): the exact
/// events, with the entry as `Entry(0)`, and the entry's address checked to be set.
pub(super) fn shape(log: &[Ev]) -> Vec<Ev> {
    log.iter()
        .map(|e| match e {
            Ev::Entry(ra) => {
                assert_ne!(*ra, 0, "the return address of the entry");
                Ev::Entry(0)
            }
            other => *other,
        })
        .collect()
}

pub(super) fn entry() -> Ev {
    Ev::Entry(0)
}

/// The address of the payload of field `i` of the object at `o` whose fields are inline.
pub(super) fn inline_field(o: usize, i: i32) -> usize {
    let c = ct();
    o + (c.class_fields + i * c.value_size + c.value_word) as usize
}

/// The address of field `i` of the object at `o` with a block, and the block pointer's own address.
fn block_field(o: usize, i: i32) -> (usize, usize) {
    let c = ct();
    let at = o + c.class_fields as usize;
    let block = word(at);
    (at, block + (i * c.value_size + c.value_word) as usize)
}

#[test]
fn a_field_of_an_inline_object_is_one_payload_read_between_the_entry_and_the_exit() {
    let mut h = build();
    let o = made(&mut h, "make_small");
    let (out, log, _) = record(&h, "small_x", &[Arg::Ref(o.clone())]);
    assert_eq!(out, Outcome::Float(1.5f64.to_bits()));
    let x = inline_field(addr_of(&o), 0);
    assert_eq!(shape(&log), [entry(), r(8, x), Ev::Exit]);
    // A write: the frozen byte is read first (the write is refused on a frozen object), then
    // the payload is written.
    let (_, log, _) = record(&h, "small_set", &[Arg::Ref(o.clone()), Arg::Float(7.0)]);
    let frozen = addr_of(&o) + ct().class_frozen as usize;
    assert_eq!(shape(&log), [entry(), r(1, frozen), w(8, x), Ev::Exit]);
}

#[test]
fn a_field_of_a_class_with_a_block_reads_the_block_pointer_first() {
    let mut h = build();
    let o = made(&mut h, "make_big");
    let base = addr_of(&o);
    let c = ct();
    // A float field, a bool field (one byte), and a write of an int.
    let (ptr_at, a) = block_field(base, 0);
    let (out, log, _) = record(&h, "big_a", &[Arg::Ref(o.clone())]);
    assert_eq!(out, Outcome::Float(1.5f64.to_bits()));
    assert_eq!(shape(&log), [entry(), r(8, ptr_at), r(8, a), Ev::Exit]);
    let ok = word(ptr_at) + (2 * c.value_size + c.value_byte) as usize;
    let (out, log, _) = record(&h, "big_ok", &[Arg::Ref(o.clone())]);
    assert_eq!(out, Outcome::Bool(true));
    assert_eq!(shape(&log), [entry(), r(8, ptr_at), r(1, ok), Ev::Exit]);
    let n = word(ptr_at) + (c.value_size + c.value_word) as usize;
    let frozen = base + c.class_frozen as usize;
    let (_, log, _) = record(&h, "big_set_n", &[Arg::Ref(o.clone()), Arg::Int(9)]);
    assert_eq!(
        shape(&log),
        [entry(), r(1, frozen), r(8, ptr_at), w(8, n), Ev::Exit]
    );
}

#[test]
fn a_list_element_read_is_the_length_the_pointer_and_the_payload() {
    let mut h = build();
    let l = made(&mut h, "make_list");
    let base = addr_of(&l);
    let c = ct();
    let (len_at, ptr_at) = (base + c.list_len as usize, base + c.list_ptr as usize);
    let (out, log, _) = record(&h, "list_len", &[Arg::Ref(l.clone())]);
    assert_eq!(out, Outcome::Int(3));
    assert_eq!(shape(&log), [entry(), r(8, len_at), Ev::Exit]);
    let el = word(ptr_at) + (c.value_size + c.value_word) as usize;
    let (out, log, _) = record(&h, "list_get", &[Arg::Ref(l.clone()), Arg::Int(1)]);
    assert_eq!(out, Outcome::Float(2.0f64.to_bits()));
    assert_eq!(
        shape(&log),
        [entry(), r(8, len_at), r(8, ptr_at), r(8, el), Ev::Exit]
    );
    // A write checks the guard words first (the pointer to the guard, then its counters), then
    // the length and the pointer, then writes the payload.
    let guard_at = base + c.list_guard as usize;
    let counters = word(guard_at) + (c.rc_data + c.guard_iterations) as usize;
    let (_, log, _) = record(
        &h,
        "list_set",
        &[Arg::Ref(l.clone()), Arg::Int(1), Arg::Float(5.0)],
    );
    assert_eq!(
        shape(&log),
        [
            entry(),
            r(8, guard_at),
            r(8, counters),
            r(8, len_at),
            r(8, ptr_at),
            w(8, el),
            Ev::Exit
        ]
    );
}

/// A field (of a class with a block) or an element of `f32` is a four-byte payload at
/// `value.narrow`, a `bool` one byte, and every other scalar (the integer types included: they
/// are an `i64` register, and `u64` its bits) the eight bytes of `value.word`: the hook of each
/// is the width of its access.
#[test]
fn a_four_byte_field_or_element_is_hooked_at_four_bytes_and_a_byte_at_one() {
    let mut h = build();
    let c = ct();
    let o = made(&mut h, "make_wide");
    let base = addr_of(&o);
    // The class has a block: the pointer to it is read first, then the payload.
    let ptr_at = base + c.class_fields as usize;
    let at = |i: i32, off: i32| word(ptr_at) + (i * c.value_size + off) as usize;
    let frozen = base + c.class_frozen as usize;
    let (out, log, _) = record(&h, "wide_f", &[Arg::Ref(o.clone())]);
    assert_eq!(out, Outcome::F32(1.5f32.to_bits()));
    assert_eq!(
        shape(&log),
        [entry(), r(8, ptr_at), r(4, at(0, c.value_narrow)), Ev::Exit]
    );
    let (_, log, _) = record(&h, "wide_f_set", &[Arg::Ref(o.clone()), Arg::F32(2.0)]);
    assert_eq!(
        shape(&log),
        [
            entry(),
            r(1, frozen),
            r(8, ptr_at),
            w(4, at(0, c.value_narrow)),
            Ev::Exit
        ]
    );
    let (out, log, _) = record(&h, "wide_n", &[Arg::Ref(o.clone())]);
    assert_eq!(out, Outcome::Int(-3));
    assert_eq!(
        shape(&log),
        [entry(), r(8, ptr_at), r(8, at(1, c.value_word)), Ev::Exit]
    );
    let (_, log, _) = record(&h, "wide_d_set", &[Arg::Ref(o.clone()), Arg::U64(u64::MAX)]);
    assert_eq!(
        shape(&log),
        [
            entry(),
            r(1, frozen),
            r(8, ptr_at),
            w(8, at(2, c.value_word)),
            Ev::Exit
        ]
    );
    let (out, log, _) = record(&h, "wide_ok", &[Arg::Ref(o.clone())]);
    assert_eq!(out, Outcome::Bool(true));
    assert_eq!(
        shape(&log),
        [entry(), r(8, ptr_at), r(1, at(3, c.value_byte)), Ev::Exit]
    );
    // The elements of a list: the length, the pointer, the payload at its own width.
    let l = made(&mut h, "make_flist");
    let base = addr_of(&l);
    let (len_at, ptr_at) = (base + c.list_len as usize, base + c.list_ptr as usize);
    let el = word(ptr_at) + (c.value_size + c.value_narrow) as usize;
    let (out, log, _) = record(&h, "flist_get", &[Arg::Ref(l.clone()), Arg::Int(1)]);
    assert_eq!(out, Outcome::F32(2.5f32.to_bits()));
    assert_eq!(
        shape(&log),
        [entry(), r(8, len_at), r(8, ptr_at), r(4, el), Ev::Exit]
    );
    let guard_at = base + c.list_guard as usize;
    let counters = word(guard_at) + (c.rc_data + c.guard_iterations) as usize;
    let (_, log, _) = record(
        &h,
        "flist_set",
        &[Arg::Ref(l.clone()), Arg::Int(1), Arg::F32(7.0)],
    );
    assert_eq!(
        shape(&log),
        [
            entry(),
            r(8, guard_at),
            r(8, counters),
            r(8, len_at),
            r(8, ptr_at),
            w(4, el),
            Ev::Exit
        ]
    );
    let l = made(&mut h, "make_ulist");
    let ptr_at = addr_of(&l) + c.list_ptr as usize;
    let el = word(ptr_at) + (2 * c.value_size + c.value_word) as usize;
    let (out, log, _) = record(&h, "ulist_get", &[Arg::Ref(l.clone()), Arg::Int(2)]);
    assert_eq!(out, Outcome::Int(6));
    assert_eq!(log.last(), Some(&Ev::Exit));
    assert!(
        log.contains(&r(8, el)),
        "a u64 element is read at 8 bytes: {log:?}"
    );
}

#[test]
fn a_list_field_and_a_buffer_field_are_read_through_the_object() {
    let mut h = build();
    let o = made(&mut h, "make_big");
    let c = ct();
    let base = addr_of(&o);
    // `c.xs[1]`: the block pointer, the field's `Value` word (a reference), then the list's
    // length, pointer and the element.
    let (ptr_at, xs) = block_field(base, 3);
    let list = word(xs) + c.rc_data as usize;
    let el = word(list + c.list_ptr as usize) + (c.value_size + c.value_word) as usize;
    let (out, log, _) = record(&h, "big_xs_get", &[Arg::Ref(o.clone())]);
    assert_eq!(out, Outcome::Float(2.0f64.to_bits()));
    assert_eq!(
        shape(&log),
        [
            entry(),
            r(8, ptr_at),
            r(8, xs),
            r(8, list + c.list_len as usize),
            r(8, list + c.list_ptr as usize),
            r(8, el),
            Ev::Exit
        ]
    );
    // `c.b[2]`: the buffer header (pointer, length, frozen byte) once, then the element.
    let (_, bfield) = block_field(base, 4);
    let bobj = word(bfield) + c.rc_data as usize;
    let elem = word(bobj + c.buf_ptr as usize) + 2 * 8;
    let (out, log, _) = record(&h, "big_buf", &[Arg::Ref(o.clone())]);
    assert_eq!(out, Outcome::Float(0.0f64.to_bits()));
    assert_eq!(
        shape(&log),
        [
            entry(),
            r(8, ptr_at),
            r(8, bfield),
            r(8, bobj + c.buf_ptr as usize),
            r(8, bobj + c.buf_len as usize),
            r(1, bobj + c.buf_frozen as usize),
            r(8, elem),
            Ev::Exit
        ]
    );
    let elem3 = word(bobj + c.buf_ptr as usize) + 3 * 8;
    let (_, log, _) = record(&h, "big_buf_set", &[Arg::Ref(o.clone()), Arg::Float(1.0)]);
    assert_eq!(
        shape(&log),
        [
            entry(),
            r(8, ptr_at),
            r(8, bfield),
            r(8, bobj + c.buf_ptr as usize),
            r(8, bobj + c.buf_len as usize),
            r(1, bobj + c.buf_frozen as usize),
            w(8, elem3),
            Ev::Exit
        ]
    );
}

#[test]
fn a_buffer_element_is_hooked_at_its_own_width() {
    let h = build();
    let b64 = bf64(4);
    let at = view_words(&b64)[0] as usize;
    let (_, log, _) = record(&h, "buf_get", &[Arg::Buf(b64.clone()), Arg::Int(2)]);
    assert_eq!(shape(&log), [entry(), r(8, at + 16), Ev::Exit]);
    let (_, log, _) = record(
        &h,
        "buf_set",
        &[Arg::Buf(b64.clone()), Arg::Int(1), Arg::Float(1.0)],
    );
    assert_eq!(shape(&log), [entry(), w(8, at + 8), Ev::Exit]);
    let b32 = bf32(4);
    let at = view_words(&b32)[0] as usize;
    let (_, log, _) = record(&h, "f32_get", &[Arg::Buf(b32.clone()), Arg::Int(3)]);
    assert_eq!(shape(&log), [entry(), r(4, at + 12), Ev::Exit]);
    let (_, log, _) = record(
        &h,
        "f32_set",
        &[Arg::Buf(b32.clone()), Arg::Int(1), Arg::Float(2.0)],
    );
    assert_eq!(shape(&log), [entry(), w(4, at + 4), Ev::Exit]);
    let b8 = super::tests_buf::buffer(colibri_core::buf::ElemKind::U8, 4, |i| {
        CoValue::Int(i as i64 + 7)
    });
    let at = view_words(&b8)[0] as usize;
    let (out, log, _) = record(&h, "u8_get", &[Arg::Buf(b8.clone()), Arg::Int(3)]);
    assert_eq!(out, Outcome::Int(10));
    assert_eq!(shape(&log), [entry(), r(1, at + 3), Ev::Exit]);
}

#[test]
fn the_cells_of_atomics_are_not_hooked_and_the_immutable_words_of_the_handle_are() {
    use colibri_core::sync::{AtomicArray, AtomicCell, KIND_INT, SyncHandle};
    let h = build();
    let c = ct();
    let a = SyncHandle::atomic(KIND_INT, AtomicCell::new(5)).unwrap();
    let a_at = Rc::as_ptr(&a) as usize;
    let (out, log, _) = record(&h, "atomic_get", &[Arg::Ref(CoValue::Sync(Rc::clone(&a)))]);
    assert_eq!(out, Outcome::Int(5));
    // The handle's `payload` word, nothing at the cell.
    assert_eq!(
        shape(&log),
        [entry(), r(8, a_at + c.sync_payload as usize), Ev::Exit]
    );
    let (_, log, _) = record(&h, "atomic_add", &[Arg::Ref(CoValue::Sync(Rc::clone(&a)))]);
    assert_eq!(
        shape(&log),
        [entry(), r(8, a_at + c.sync_payload as usize), Ev::Exit]
    );
    let p = SyncHandle::params(AtomicArray::from_values(&[1.0, 2.0, 3.0]));
    let p_at = Rc::as_ptr(&p) as usize;
    let payload = word(p_at + c.sync_payload as usize);
    let (out, log, _) = record(
        &h,
        "param_get",
        &[Arg::Ref(CoValue::Sync(Rc::clone(&p))), Arg::Int(1)],
    );
    assert_eq!(out, Outcome::Float(2.0f64.to_bits()));
    // The payload word, the array's length and its cells pointer; the cell itself is an atomic
    // access and has no hook.
    assert_eq!(
        shape(&log),
        [
            entry(),
            r(8, p_at + c.sync_payload as usize),
            r(8, payload + c.sync_array_len as usize),
            r(8, payload + c.sync_array_cells as usize),
            Ev::Exit
        ]
    );
    let (_, log, _) = record(&h, "param_len", &[Arg::Ref(CoValue::Sync(Rc::clone(&p)))]);
    assert_eq!(
        shape(&log),
        [
            entry(),
            r(8, p_at + c.sync_payload as usize),
            r(8, payload + c.sync_array_len as usize),
            Ev::Exit
        ]
    );
}

#[test]
fn every_function_has_one_entry_and_one_exit_on_every_path() {
    let mut h = build();
    let o = made(&mut h, "make_small");
    // Calls: the entries and exits nest like the calls.
    let (out, log, _) = record(&h, "top", &[Arg::Ref(o.clone())]);
    assert_eq!(out, Outcome::Float(4.0f64.to_bits()));
    let x = inline_field(addr_of(&o), 0);
    let nest: Vec<Ev> = shape(&log);
    assert_eq!(
        nest,
        [
            entry(),
            entry(), // middle
            entry(), // leaf
            r(8, x),
            Ev::Exit,
            Ev::Exit,
            entry(), // leaf
            r(8, x),
            Ev::Exit,
            Ev::Exit
        ]
    );
    // Entry and exit, and nothing else, for a function that touches no heap.
    let (_, log, _) = record(&h, "pure", &[Arg::Float(1.0)]);
    assert_eq!(shape(&log), [entry(), Ev::Exit]);
    // Two returns, one taken each time.
    for x in [1, -1] {
        let (_, log, _) = record(&h, "early", &[Arg::Int(x)]);
        assert_eq!(shape(&log), [entry(), Ev::Exit], "x = {x}");
    }
    // A fault leaves through the common return: exactly one exit. The list is read (length)
    // before the bounds fault, and not the element.
    let l = made(&mut h, "make_list");
    let (out, log, _) = record(&h, "bad_index", &[Arg::Ref(l.clone())]);
    assert!(matches!(out, Outcome::Fault(ref f) if f.code == FAULT_BOUNDS));
    assert_eq!(
        shape(&log),
        [
            entry(),
            r(8, addr_of(&l) + ct().list_len as usize),
            Ev::Exit
        ]
    );
    let (out, log, _) = record(&h, "bad_assert", &[Arg::Int(-1)]);
    assert!(matches!(out, Outcome::Fault(_)));
    assert_eq!(shape(&log), [entry(), Ev::Exit]);
}

#[test]
fn the_entry_hook_is_given_a_return_address_inside_the_code_of_a_caller() {
    // `get_return_address` in the function that was called from Rust: an address in the text of
    // the test binary (the trampoline or `invoke`), not zero and not the function's own.
    let h = build();
    let (_, log, _) = record(&h, "pure", &[Arg::Float(1.0)]);
    let Ev::Entry(ra) = log[0] else {
        panic!("{log:?}")
    };
    let own = h.code_of("pure") as usize;
    assert!(ra > 0x1000 && ra != own, "{ra:#x}");
}

#[test]
fn no_hook_names_the_block_the_call_was_given() {
    // The `IoBlock` is the audio thread's scratch: the fault record, the budget and the table
    // pointers are not heap memory the Vm can reach.
    let mut h = build();
    let o = made(&mut h, "make_big");
    let l = made(&mut h, "make_list");
    let b = bf64(4);
    for (name, args) in [
        ("big_set_n", vec![Arg::Ref(o.clone()), Arg::Int(3)]),
        ("big_xs_get", vec![Arg::Ref(o.clone())]),
        (
            "list_set",
            vec![Arg::Ref(l.clone()), Arg::Int(0), Arg::Float(1.0)],
        ),
        (
            "buf_set",
            vec![Arg::Buf(b.clone()), Arg::Int(0), Arg::Float(1.0)],
        ),
        ("bad_index", vec![Arg::Ref(l.clone())]),
        ("pure", vec![Arg::Float(2.0)]),
    ] {
        let (_, log, io) = record(&h, name, &args);
        assert!(log.len() >= 2, "{name}");
        for e in &log {
            let (Ev::Read(_, a) | Ev::Write(_, a)) = e else {
                continue;
            };
            assert!(!io.contains(a), "{name}: a hook on the block at {a:#x}");
        }
    }
}

#[test]
fn with_the_option_off_no_hook_is_called_and_the_table_may_be_null() {
    // The recorder is in the table, the code is not in hook mode: nothing is recorded.
    let setup = Setup {
        tsan_hooks: Some(RECORDER),
        ..Setup::default()
    };
    let mut h = Harness::build(&setup, SRC, &["big_xs_get", "list_set", "buf_set", "top"]).unwrap();
    let o = made(&mut h, "make_big");
    let s = made(&mut h, "make_small");
    for (name, args) in [
        ("big_xs_get", vec![Arg::Ref(o.clone())]),
        ("top", vec![Arg::Ref(s.clone())]),
    ] {
        let (out, log, _) = record(&h, name, &args);
        assert!(!matches!(out, Outcome::Fault(_)));
        assert_eq!(log, [], "{name}");
    }
    // And with the slots null (the default table): the code runs, it never reads them.
    let mut h = Harness::new(SRC, &["big_xs_get"]);
    let o = made(&mut h, "make_big");
    let (out, _) = h.run_compiled("big_xs_get", &[Arg::Ref(o)]);
    assert_eq!(out, Outcome::Float(2.0f64.to_bits()));
}

#[test]
fn hook_mode_code_is_larger_and_the_off_mode_has_none_of_it() {
    let off = Harness::new(SRC, &["big_xs_get", "top"]);
    let on = hooked(SRC, &["big_xs_get", "top"]);
    for (a, b) in off.compiled.code.iter().zip(&on.compiled.code) {
        assert!(b.size > a.size, "{:?}: {} vs {}", a.fn_id, b.size, a.size);
    }
    // The recorded stack bound counts the run-time function below every frame (a hook is one).
    assert!(on.compiled.stack.bound >= off.compiled.stack.bound + super::RUNTIME_STACK);
}

#[test]
fn hook_mode_records_what_ran_not_what_was_asked_for_promotion() {
    use colibri_rt_abi::hash::BuildOptions;
    let opts = |tsan: bool, promote: bool| Options {
        tsan,
        promote,
        ..Options::default()
    };
    let hash = |o: &Options| {
        o.program_hash(b"pack", "9.9.9", &[0; 4])
            .expect("the layout")
    };
    // Hook mode never promotes (`em.promote = promote && !tsan`), so the record says off, the
    // two builds are the same code, and so they have one hash.
    assert!(!opts(true, true).build_options().promote);
    assert_eq!(
        opts(true, true).build_options(),
        opts(true, false).build_options()
    );
    assert_eq!(hash(&opts(true, true)), hash(&opts(true, false)));
    assert_eq!(opts(true, true).build_options().encode()[1] & 0x10, 0);
    // A production build still records what it asked for, and the flag still changes its hash.
    assert!(opts(false, true).build_options().promote);
    assert!(!opts(false, false).build_options().promote);
    assert_ne!(hash(&opts(false, true)), hash(&opts(false, false)));
    // The pass really did not run in the hook-mode build the record describes.
    let h = hooked_with(SRC, &["big_xs_get", "top"], opts(true, true));
    assert!(h.compiled.promoted.is_empty());
    // A record made before (hook mode with promote set) still decodes, to what it says.
    let old = BuildOptions {
        promote: true,
        tsan: true,
        ..Options::default().build_options()
    };
    assert_eq!(BuildOptions::decode(&old.encode()), Some(old));
}

#[test]
fn the_hook_mode_object_has_no_undefined_symbol_and_a_hash_of_its_own() {
    use super::{EntrySpec, ObjectSpec, emit_object};
    use colibri_rt_abi::hash::{HashMismatch, ProgramId};
    use colibri_rt_abi::object::ObjectView;
    let h = Harness::new(SRC, &["big_xs_get", "top"]);
    // The hash is of the pack, the version and the options (hook mode among them): no masking.
    // The program calls no host function, so its shim table is empty.
    let pack = b"the pack bytes";
    let hash_for = |tsan: bool| {
        Options {
            tsan,
            ..Options::default()
        }
        .program_hash(pack, "9.9.9", &[0; 4])
        .expect("the layout")
    };
    assert_ne!(hash_for(true), hash_for(false));
    let layout_hash = super::contract_layout().expect("layout").hash();
    let id = ProgramId {
        pack,
        version: "9.9.9",
        layout_hash,
    };
    let entries: Vec<EntrySpec> = ["big_xs_get", "top"]
        .iter()
        .enumerate()
        .map(|(i, n)| EntrySpec {
            key: i as u64,
            role: 1,
            root: h.fn_id(n),
        })
        .collect();
    let mut seen = Vec::new();
    for target in Target::ALL {
        let make = |tsan: bool| {
            let mut spec = ObjectSpec::new(target, pack, &entries);
            spec.version = "9.9.9";
            spec.options = Options {
                tsan,
                ..Options::default()
            };
            // `emit_object` runs the gate: zero undefined symbols, own relocations only.
            emit_object(&h.program, &spec, &|s| {
                super::harness::line_in(&h.sources, s)
            })
            .unwrap_or_else(|e| panic!("{}: {e}", target.triple()))
        };
        let (prod, hooks) = (make(false), make(true));
        assert_ne!(prod.bytes, hooks.bytes);
        assert!(hooks.bytes.len() > prod.bytes.len());
        let blob_of = |e: &super::Emitted| {
            let file = object::File::parse(&*e.bytes).expect("an object file");
            super::tests_obj::blob_of(&file)
        };
        let (pb, hb) = (blob_of(&prod), blob_of(&hooks));
        let (pv, hv) = (
            ObjectView::parse(&pb).expect("a record"),
            ObjectView::parse(&hb).expect("a record"),
        );
        assert_eq!(*pv.program_hash(), hash_for(false));
        assert_eq!(*hv.program_hash(), hash_for(true));
        assert!(!pv.options().expect("options").tsan);
        assert!(hv.options().expect("options").tsan);
        // The runner's comparison: production passes; hook mode is refused unless the host is
        // the sanitizer's.
        assert_eq!(pv.check_program(&id, false), Ok(()));
        assert_eq!(hv.check_program(&id, false), Err(HashMismatch::HookMode));
        assert_eq!(hv.check_program(&id, true), Ok(()));
        seen.push(*hv.program_hash());
    }
    assert!(seen.windows(2).all(|p| p[0] == p[1]));
}

#[test]
fn the_vector_loops_are_hooked_with_sixteen_byte_accesses_covering_what_the_scalar_loop_touches() {
    // The bytes the hooks name, per loop: the vectorized build and the scalar build touch the
    // same ones (the hooks of a 16-byte access cover its 16 bytes).
    let src = LOOPS;
    let roots = [
        "mix64", "mix32", "widen", "narrow", "fill64", "range", "gain32", "range32",
    ];
    let on = hooked(src, &roots);
    let off = hooked_with(
        src,
        &roots,
        Options {
            vectorize: false,
            ..Options::default()
        },
    );
    let covered = |log: &[Ev]| -> (
        std::collections::BTreeSet<usize>,
        std::collections::BTreeSet<usize>,
    ) {
        let (mut rd, mut wr) = (
            std::collections::BTreeSet::new(),
            std::collections::BTreeSet::new(),
        );
        for e in log {
            match *e {
                Ev::Read(n, a) => rd.extend(a..a + usize::from(n)),
                Ev::Write(n, a) => wr.extend(a..a + usize::from(n)),
                _ => {}
            }
        }
        (rd, wr)
    };
    let (mut wide, mut unaligned) = (0, 0);
    for name in roots {
        let n = 19;
        let mk = |name: &str| -> Vec<Arg> {
            let f32s = matches!(name, "mix32" | "gain32");
            let buf = |len| if f32s { bf32(len) } else { bf64(len) };
            match name {
                "mix64" | "mix32" => vec![
                    Arg::Buf(buf(n)),
                    Arg::Buf(buf(n)),
                    Arg::Buf(buf(n)),
                    Arg::Float(0.5),
                ],
                "widen" => vec![Arg::Buf(bf64(n)), Arg::Buf(bf32(n))],
                "narrow" => vec![Arg::Buf(bf32(n)), Arg::Buf(bf64(n))],
                "fill64" => vec![Arg::Buf(bf64(n)), Arg::Float(2.0)],
                "range" => vec![
                    Arg::Buf(bf64(n)),
                    Arg::Buf(bf64(n)),
                    Arg::Int(2),
                    Arg::Int(17),
                ],
                "gain32" => vec![Arg::Buf(bf32(n)), Arg::Float(0.5)],
                // From an odd index: the `f32` vectors are 4 bytes off an 8-byte boundary.
                "range32" => vec![
                    Arg::Buf(bf32(n)),
                    Arg::Buf(bf32(n)),
                    Arg::Int(1),
                    Arg::Int(17),
                ],
                _ => unreachable!(),
            }
        };
        // The same buffers for both builds: the addresses are what is compared.
        let args = mk(name);
        let (_, log_v, _) = record(&on, name, &args);
        let (_, log_s, _) = record(&off, name, &args);
        let (rv, wv) = covered(&log_v);
        let (rs, ws) = covered(&log_s);
        assert_eq!(rv, rs, "{name}: the bytes read");
        assert_eq!(wv, ws, "{name}: the bytes written");
        assert!(!ws.is_empty(), "{name}");
        wide += log_v
            .iter()
            .filter(|e| matches!(e, Ev::Read(16, _) | Ev::Write(16, _)))
            .count();
        unaligned += log_v
            .iter()
            .filter(|e| matches!(e, Ev::Read(16, a) | Ev::Write(16, a) if a % 8 != 0))
            .count();
        assert!(
            log_s
                .iter()
                .all(|e| !matches!(e, Ev::Read(16, _) | Ev::Write(16, _))),
            "{name}: the scalar loop has no 16-byte access"
        );
    }
    assert!(wide > 0, "the vector loops are hooked at 16 bytes");
    // A 16-byte access need not be 8-byte aligned, which is why its slots hold the sanitizer's
    // `unaligned` entry points (`slot::TSAN_UNALIGNED_READ16`): the aligned ones round the address
    // down to 8 and would name other bytes than these.
    assert!(unaligned > 0, "an f32 vector off an 8-byte boundary");
}

#[test]
fn the_hook_mode_build_computes_what_the_interpreter_does() {
    // The same programs, compared with the interpreter bit for bit, with the hooks in.
    let mut h = hooked(
        SRC,
        &[
            "small_x",
            "big_xs_get",
            "list_get",
            "buf_get",
            "param_get",
            "top",
        ],
    );
    let s = made(&mut h, "make_small");
    let o = made(&mut h, "make_big");
    let l = made(&mut h, "make_list");
    for (name, args) in [
        ("small_x", vec![Arg::Ref(s.clone())]),
        ("top", vec![Arg::Ref(s.clone())]),
        ("big_xs_get", vec![Arg::Ref(o.clone())]),
        ("list_get", vec![Arg::Ref(l.clone()), Arg::Int(2)]),
        ("list_get", vec![Arg::Ref(l.clone()), Arg::Int(9)]),
    ] {
        h.check(name, &args);
    }
}

// ---- Ring (row 10) ----

const RING_SRC: &str = r#"
class Pr { a: int, b: float }
fn rpush(r: Ring[int], x: int) -> bool { return r.try_push_from(x) }
fn rpop(r: Ring[int]) -> int { return r.try_pop_or(-1) }
fn cpush(r: Ring[Pr], m: Pr) -> bool { return r.try_push_from(m) }
fn cpop(r: Ring[Pr], m: Pr) -> bool { return r.try_pop_into(m) }
fn make_pr() -> Pr { return Pr { a: 7, b: 1.5 } }
"#;
const RING_ROOTS: [&str; 4] = ["rpush", "rpop", "cpush", "cpop"];

fn ring_of(fields: &[u32], cap: usize) -> Rc<colibri_core::sync::SyncHandle> {
    let shape = if fields.len() == 1 {
        colibri_core::sync::RingShape::scalar(fields[0])
    } else {
        colibri_core::sync::RingShape::class(fields)
    };
    colibri_core::sync::SyncHandle::ring(
        colibri_core::sync::RingBuf::new(cap, shape.unwrap()).unwrap(),
    )
}

/// What the recorder saw of the ring `h` in `log`: the acquires, the releases, the writes and
/// reads of slot words (inside the slot block), and any hook that names an index word.
struct RingLog {
    acquires: Vec<usize>,
    releases: Vec<usize>,
    slot_writes: Vec<usize>,
    slot_reads: Vec<usize>,
    on_indices: usize,
}

fn ring_log(h: &colibri_core::sync::SyncHandle, log: &[Ev]) -> (RingLog, usize, usize, usize) {
    let c = ct();
    let payload = h.payload_addr();
    let (tail, head) = (
        payload + c.ring_tail as usize,
        payload + c.ring_head as usize,
    );
    let slots = word(payload + c.ring_slots as usize);
    let cap = h.ring_arc().expect("a ring").capacity();
    let words = h.ring_arc().expect("a ring").shape().words();
    let in_slots = |a: usize| (slots..slots + 8 * cap * words).contains(&a);
    let mut out = RingLog {
        acquires: vec![],
        releases: vec![],
        slot_writes: vec![],
        slot_reads: vec![],
        on_indices: 0,
    };
    for e in log {
        match *e {
            Ev::Acquire(a) => out.acquires.push(a),
            Ev::Release(a) => out.releases.push(a),
            Ev::Write(8, a) if in_slots(a) => out.slot_writes.push(a),
            Ev::Read(8, a) if in_slots(a) => out.slot_reads.push(a),
            Ev::Read(_, a) | Ev::Write(_, a) if a == tail || a == head => out.on_indices += 1,
            _ => {}
        }
    }
    (out, tail, head, slots)
}

#[test]
fn a_ring_push_and_pop_tell_tsan_the_edges_and_hook_the_slot_words_only() {
    let mut h = hooked(RING_SRC, &RING_ROOTS);
    // A scalar push: acquire of `head` after its load, one write of slot 0, release of `tail`
    // before its store; the indices themselves are not read or written through a plain hook.
    let r = ring_of(&[colibri_core::sync::KIND_INT], 4);
    let (out, log, _) = record(
        &h,
        "rpush",
        &[Arg::Ref(CoValue::Sync(Rc::clone(&r))), Arg::Int(5)],
    );
    assert_eq!(out, Outcome::Bool(true));
    let (l, tail, head, slots) = ring_log(&r, &log);
    assert_eq!(
        l.acquires,
        [head],
        "the acquire is of the other side's index"
    );
    assert_eq!(l.releases, [tail], "the release is of the index it stores");
    assert_eq!(
        l.slot_writes,
        [slots],
        "one write of the first word of slot 0"
    );
    assert!(l.slot_reads.is_empty());
    assert_eq!(l.on_indices, 0, "an atomic word has no plain hook");
    // The release comes after the slot write and the acquire before it.
    let pos = |ev: Ev| log.iter().position(|e| *e == ev).unwrap();
    assert!(pos(Ev::Acquire(head)) < pos(Ev::Write(8, slots)));
    assert!(pos(Ev::Write(8, slots)) < pos(Ev::Release(tail)));
    // A scalar pop: acquire of `tail`, one read of the slot, release of `head`.
    let (out, log, _) = record(&h, "rpop", &[Arg::Ref(CoValue::Sync(Rc::clone(&r)))]);
    assert_eq!(out, Outcome::Int(5));
    let (l, tail, head, slots) = ring_log(&r, &log);
    assert_eq!((l.acquires, l.releases), (vec![tail], vec![head]));
    assert_eq!((l.slot_reads, l.slot_writes), (vec![slots], vec![]));
    assert_eq!(l.on_indices, 0);
    // A push into a full ring and a pop from an empty one publish nothing: no release, no slot access.
    let (_, log, _) = record(&h, "rpop", &[Arg::Ref(CoValue::Sync(Rc::clone(&r)))]);
    let (l, ..) = ring_log(&r, &log);
    assert!(
        l.releases.is_empty() && l.slot_reads.is_empty(),
        "an empty pop touches nothing"
    );
    assert_eq!(
        l.acquires.len(),
        1,
        "but it did look at the other side's index"
    );
    let full = ring_of(&[colibri_core::sync::KIND_INT], 1);
    full.ring_push(&colibri_core::value::Value::Int(1)).unwrap();
    let (out, log, _) = record(
        &h,
        "rpush",
        &[Arg::Ref(CoValue::Sync(Rc::clone(&full))), Arg::Int(2)],
    );
    assert_eq!(out, Outcome::Bool(false));
    let (l, ..) = ring_log(&full, &log);
    assert!(
        l.releases.is_empty() && l.slot_writes.is_empty(),
        "a refused push writes nothing"
    );
    // A class: one write per field of the slot, then the release.
    let pr = made(&mut h, "make_pr");
    let cr = ring_of(
        &[colibri_core::sync::KIND_INT, colibri_core::sync::KIND_FLOAT],
        2,
    );
    let (out, log, _) = record(
        &h,
        "cpush",
        &[
            Arg::Ref(CoValue::Sync(Rc::clone(&cr))),
            Arg::Ref(pr.clone()),
        ],
    );
    assert_eq!(out, Outcome::Bool(true));
    let (l, tail, _, slots) = ring_log(&cr, &log);
    assert_eq!(l.slot_writes, [slots, slots + 8]);
    assert_eq!(l.releases, [tail]);
    let (out, log, _) = record(
        &h,
        "cpop",
        &[Arg::Ref(CoValue::Sync(Rc::clone(&cr))), Arg::Ref(pr)],
    );
    assert_eq!(out, Outcome::Bool(true));
    let (l, _, head, slots) = ring_log(&cr, &log);
    assert_eq!(l.slot_reads, [slots, slots + 8]);
    assert_eq!(l.releases, [head]);
}

#[test]
fn a_ring_without_hook_mode_never_calls_the_annotations() {
    let r = ring_of(&[colibri_core::sync::KIND_INT], 4);
    // The recorder is in the table, but the code was made without `Options::tsan`.
    let setup = Setup {
        tsan_hooks: Some(RECORDER),
        ..Setup::default()
    };
    let h = Harness::build(&setup, RING_SRC, &RING_ROOTS).expect("the build");
    let (out, log, _) = record(
        &h,
        "rpush",
        &[Arg::Ref(CoValue::Sync(Rc::clone(&r))), Arg::Int(1)],
    );
    assert_eq!(out, Outcome::Bool(true));
    assert!(log.is_empty(), "production code calls no hook: {log:?}");
}

#[test]
fn the_release_mutation_leaves_the_annotation_out_and_nothing_else() {
    use super::lower::Mutation;
    let h = hooked_with(
        RING_SRC,
        &RING_ROOTS,
        Options {
            mutation: Mutation::RingNoRelease,
            ..Options::default()
        },
    );
    let r = ring_of(&[colibri_core::sync::KIND_INT], 4);
    let (out, log, _) = record(
        &h,
        "rpush",
        &[Arg::Ref(CoValue::Sync(Rc::clone(&r))), Arg::Int(5)],
    );
    assert_eq!(out, Outcome::Bool(true));
    let (l, ..) = ring_log(&r, &log);
    assert!(
        l.releases.is_empty(),
        "the release is the one thing left out"
    );
    assert_eq!(l.acquires.len(), 1);
    assert_eq!(l.slot_writes.len(), 1);
    assert_eq!(
        r.ring_pop().unwrap().map(|v| format!("{v:?}")),
        Some("Int(5)".into())
    );
}

// ---- BufferSlot (row 10 part 2) ----

/// Compiled code only reads a slot (the latch is the host's, in Rust, whose atomics TSan sees):
/// the element reads are hooked like every heap access, and there is no annotation to make.
const SLOT_SRC: &str = r#"
fn at_i(s: BufferSlot[int], i: int) -> int { return s.current()[i] }
fn flag_i(s: BufferSlot[int]) -> bool { return s.swapped() }
"#;
const SLOT_ROOTS: [&str; 2] = ["at_i", "flag_i"];

/// A slot whose current buffer, latched by the host, is the one element `cur`.
fn slot_of(cur: i64) -> Rc<colibri_core::sync::SyncHandle> {
    use colibri_core::buf::ElemKind;
    use colibri_core::sync::{Published, SlotBuf};
    let s = SlotBuf::new(ElemKind::I64);
    let one = Published::from_bytes(ElemKind::I64, &cur.to_ne_bytes()).unwrap();
    assert_eq!(s.publish(one), Ok(false));
    assert_eq!(s.latch(), Ok(true));
    colibri_core::sync::SyncHandle::slot(s)
}

fn args_of(h: &Rc<colibri_core::sync::SyncHandle>) -> [Arg; 1] {
    [Arg::Ref(CoValue::Sync(Rc::clone(h)))]
}

#[test]
fn a_slot_read_hooks_the_element_and_no_annotation() {
    let h = hooked(SLOT_SRC, &SLOT_ROOTS);
    let s = slot_of(41);
    let (out, log, _) = record(&h, "at_i", &[args_of(&s)[0].clone(), Arg::Int(0)]);
    assert_eq!(out, Outcome::Int(41));
    assert!(
        !log.iter()
            .any(|e| matches!(e, Ev::Acquire(_) | Ev::Release(_))),
        "a read takes no edge (the latch did): {log:?}"
    );
    let published = s.slot_arc().unwrap().current_shared().unwrap().unwrap();
    let elem = published.as_ptr() as usize;
    assert!(
        log.contains(&Ev::Read(8, elem)),
        "the element is read through a hook: {log:?}"
    );
    // `swapped` is a plain word of the audio side's own (the setup's latch installed a buffer).
    let (out, log, _) = record(&h, "flag_i", &args_of(&s));
    assert_eq!(out, Outcome::Bool(true));
    assert!(
        !log.iter()
            .any(|e| matches!(e, Ev::Acquire(_) | Ev::Release(_))),
        "{log:?}"
    );
}

#[test]
fn a_slot_without_hook_mode_never_calls_a_hook() {
    let setup = Setup {
        tsan_hooks: Some(RECORDER),
        ..Setup::default()
    };
    let h = Harness::build(&setup, SLOT_SRC, &SLOT_ROOTS).expect("the build");
    let s = slot_of(3);
    let (out, log, _) = record(&h, "at_i", &[args_of(&s)[0].clone(), Arg::Int(0)]);
    assert_eq!(out, Outcome::Int(3));
    assert!(log.is_empty(), "production code calls no hook: {log:?}");
}

#[test]
fn a_hook_mode_table_with_no_hooks_is_refused_not_called_through_null() {
    // The table of a hook-mode compilation with no hooks has null TSan slots that the code
    // calls: building it is refused by the slot mask of the compilation.
    let h = hooked_with(SRC, &["small_x"], Options::default());
    let none = |_: &str| None;
    match super::build_table_with(&h.compiled, &none, None) {
        Err(colibri_rt_abi::rt::TableError::NullSlot(s)) => {
            assert!(
                (colibri_rt_abi::slot::TSAN..colibri_rt_abi::slot::HOST).contains(&s),
                "slot {s}"
            )
        }
        Err(e) => panic!("another refusal: {e}"),
        Ok(_) => panic!("a hook-mode table with no hooks was accepted"),
    }
    // with the hooks it is a table
    assert!(super::build_table_with(&h.compiled, &none, Some(&RECORDER)).is_ok());
}
