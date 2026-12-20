//! The run-time side of the [`RtTable`](crate::RtTable) (feature `rt`, real-time design 7.4.5 and
//! 7.4.7): the wrappers compiled code calls through the table, the guard that every shim runs its
//! body in, and the builder that fills a table.
//!
//! * Every math wrapper is the function of the `libm` crate of the same name, never the
//!   platform's, so the interpreter (`colibri_core::num::math`) and compiled code give the same
//!   bits on every OS. None of them can panic (they are `libm` functions, comparisons and
//!   arithmetic on `f64`, and a loop that tests its divisor).
//! * The buffer kernels (`rt_buf_*`) are the bulk operations of `Buffer`, `Slice` and `SliceMut`
//!   (real-time design 3.7): loops over raw pointers, written so that rustc vectorizes them, with
//!   the interpreter's per-element operations in the interpreter's order, so the results are
//!   bit for bit the same. They allocate nothing and cannot panic.
//! * [`guard`] is the body of a shim that can panic: a panic never unwinds into compiled frames
//!   (nothing may), it becomes the `SHIM_PANIC` fault of the block and the shim returns a neutral
//!   value.
//! * [`RtTableBuilder`] fills the slots of [`slot`](crate::slot), then the host shims of a
//!   program, and hands out a table with a stable address.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::{
    ELEM_F32, ELEM_F64, ELEM_I32, ELEM_I64, ELEM_U8, FAULT_INTRINSIC, FAULT_OVERFLOW,
    FAULT_SHIM_PANIC, IoBlock, RtShim, RtTable, ShimTy, slot,
};

// ---- the math wrappers ----

macro_rules! unary {
    ($($name:ident => $f:path),* $(,)?) => {$(
        #[doc = concat!("`", stringify!($f), "` (slot `", stringify!($name), "`).")]
        pub extern "C" fn $name(x: f64) -> f64 {
            $f(x)
        }
    )*};
}

unary! {
    rt_sin => libm::sin,
    rt_cos => libm::cos,
    rt_tan => libm::tan,
    rt_asin => libm::asin,
    rt_acos => libm::acos,
    rt_atan => libm::atan,
    rt_sinh => libm::sinh,
    rt_cosh => libm::cosh,
    rt_tanh => libm::tanh,
    rt_exp => libm::exp,
    rt_exp2 => libm::exp2,
    rt_ln => libm::log,
    rt_log2 => libm::log2,
    rt_log10 => libm::log10,
    rt_cbrt => libm::cbrt,
    rt_trunc => libm::trunc,
    rt_floor => libm::floor,
    rt_ceil => libm::ceil,
    rt_nearest => libm::rint,
    rt_round => libm::round,
}

macro_rules! binary {
    ($($name:ident => $f:path),* $(,)?) => {$(
        #[doc = concat!("`", stringify!($f), "(x, y)` (slot `", stringify!($name), "`).")]
        pub extern "C" fn $name(x: f64, y: f64) -> f64 {
            $f(x, y)
        }
    )*};
}

binary! {
    rt_atan2 => libm::atan2,
    rt_pow => libm::pow,
    rt_hypot => libm::hypot,
}

/// `math.log(x, base)`: `ln(x) / ln(base)`, as the host function computes it.
pub extern "C" fn rt_log(x: f64, base: f64) -> f64 {
    libm::log(x) / libm::log(base)
}

/// The smaller of two `float`s: a `nan` operand is ignored (`nan` only when both are, then the
/// second), and for equal zeros `-0.0` when either is negative. The language's `x.min(y)`, in
/// the interpreter too (`colibri_core::num::fmin`); written without `f64::min`, whose zero is
/// not specified.
pub extern "C" fn rt_fmin(x: f64, y: f64) -> f64 {
    if x.is_nan() {
        y
    } else if y.is_nan() || x < y {
        x
    } else if y < x {
        y
    } else if x.is_sign_negative() {
        x
    } else {
        y
    }
}

/// `x % y` of two `float`s: `fmod`, the `libm` crate's (exact, the sign of `x`; a `nan` for a zero
/// `y`, an infinite `x` or a `nan`), which is what the interpreter's `%` computes.
pub extern "C" fn rt_fmod(x: f64, y: f64) -> f64 {
    libm::fmod(x, y)
}

/// The larger of two `float`s, as [`rt_fmin`], and `+0.0` for equal zeros when either is
/// positive.
pub extern "C" fn rt_fmax(x: f64, y: f64) -> f64 {
    if x.is_nan() {
        y
    } else if y.is_nan() || x > y {
        x
    } else if y > x {
        y
    } else if x.is_sign_positive() {
        x
    } else {
        y
    }
}

/// `math.gcd(a, b)`: the greatest common divisor of the magnitudes, which faults with
/// `OVERFLOW` (in `io`, `0` returned) when it does not fit an `int` (`gcd(i64::MIN, 0)`).
///
/// # Safety
/// `io` must point to a live [`IoBlock`].
pub unsafe extern "C" fn rt_gcd(io: *mut IoBlock, a: i64, b: i64) -> i64 {
    let (mut x, mut y) = (a.unsigned_abs(), b.unsigned_abs());
    while y != 0 {
        (x, y) = (y, x % y);
    }
    match i64::try_from(x) {
        Ok(g) => g,
        Err(_) => {
            // SAFETY: the caller guarantees `io` is live and exclusive for this call.
            unsafe {
                (*io).fault.code = FAULT_OVERFLOW;
                (*io).fault.aux = 0;
            }
            0
        }
    }
}

/// `a == b` of two `str`s of compiled code, as byte strings: 1 when equal, else 0 (the `str_eq`
/// slot, design 7.4.6). It reads the two byte ranges and nothing else: no allocation, no fault, and
/// nothing that can panic (a length mismatch answers before a byte is read, and an empty string reads
/// none).
///
/// # Safety
/// `a` must be valid for reads of `a_len` bytes and `b` for `b_len` bytes (a `str`'s data and
/// length: both are, for a `str` of the graph or a literal of the object).
pub unsafe extern "C" fn rt_str_eq(a: *const u8, a_len: u64, b: *const u8, b_len: u64) -> u64 {
    if a_len != b_len {
        return 0;
    }
    if a_len == 0 || core::ptr::eq(a, b) {
        return 1;
    }
    // SAFETY: the caller guarantees both ranges are readable for their length, and they are the
    // same length here. A length that does not fit `usize` is not a length of a real `str`.
    let (x, y) = unsafe {
        let n = a_len as usize;
        (
            core::slice::from_raw_parts(a, n),
            core::slice::from_raw_parts(b, n),
        )
    };
    u64::from(x == y)
}

// ---- the buffer kernels ----
//
// Raw pointers throughout: the host may hand the same memory as input and output (a plug-in
// format's in-place processing), and a reference to it would claim it exclusive. Every access is an
// unaligned read or write, so a host that hands a view whose pointer is aligned only to the element
// is still sound (the loads compile to the same instructions on the targets). The element
// arithmetic is the interpreter's (`colibri_core::buf`): an `f32` element is widened to `f64`,
// combined there and rounded back, an `f64` one is combined as it is, and the product `src[i] * k`
// is formed before it is added.

/// The bytes of one element of `elem`, `None` for a number that is no element kind.
const fn elem_size(elem: u32) -> Option<usize> {
    match elem {
        ELEM_F32 | ELEM_I32 => Some(4),
        ELEM_F64 | ELEM_I64 => Some(8),
        ELEM_U8 => Some(1),
        _ => None,
    }
}

/// Writes the fault the kernels share: `INTRINSIC` (the refusal of a bulk operation) and `aux`.
///
/// # Safety
/// `io` must be null or point to a live [`IoBlock`].
unsafe fn buf_fault(io: *mut IoBlock, aux: i64) {
    if !io.is_null() {
        // SAFETY: the caller guarantees `io` is live and exclusive for this call.
        unsafe {
            (*io).fault.code = FAULT_INTRINSIC;
            (*io).fault.aux = aux;
        }
    }
}

/// `aux` of a length mismatch: the destination's length in the high 32 bits and the source's in
/// the low 32 (each saturated at `u32::MAX`).
fn lengths_aux(dst: u64, src: u64) -> i64 {
    let sat = |n: u64| i64::from(u32::try_from(n).unwrap_or(u32::MAX));
    (sat(dst) << 32) | sat(src)
}

/// `aux` of a call with an element kind the operation does not have (a kernel called by a
/// compiler that disagrees with this crate: the compiler checks the numbers at build time).
const BAD_ELEM: i64 = -1;

/// Every one of `n` elements at `p` becomes `v`.
///
/// # Safety
/// `p` must be valid for writes of `n` elements of `T` (any alignment).
unsafe fn fill_elems<T: Copy>(p: *mut u8, n: usize, v: T) {
    let q = p.cast::<T>();
    for i in 0..n {
        // SAFETY: `i < n`, so the element is in the block the caller guarantees.
        unsafe { q.add(i).write_unaligned(v) };
    }
}

/// `fill(v)`: every element of the `len` at `dst` becomes the value whose bits are `bits` (an
/// `f32` in the low 32 bits, an `f64` as it is, an integer truncated to the width of the
/// element, as `BufObj::fill` stores it).
///
/// # Safety
/// `io` must point to a live [`IoBlock`], and `dst` must be valid for writes of `len` elements of
/// `elem` (it may be null when `len` is 0). The caller refuses a frozen destination.
pub unsafe extern "C" fn rt_buf_fill(
    io: *mut IoBlock,
    dst: *mut u8,
    len: u64,
    elem: u32,
    bits: u64,
) {
    let n = len as usize;
    // SAFETY: the caller's promise: `n` elements at `dst`; `io` is live.
    unsafe {
        match elem {
            _ if n == 0 => {}
            ELEM_F32 => fill_elems(dst, n, f32::from_bits(bits as u32)),
            ELEM_F64 => fill_elems(dst, n, f64::from_bits(bits)),
            ELEM_I32 => fill_elems(dst, n, bits as i32),
            ELEM_I64 => fill_elems(dst, n, bits as i64),
            ELEM_U8 => fill_elems(dst, n, bits as u8),
            _ => buf_fault(io, BAD_ELEM),
        }
    }
}

/// `copy_from(src)`: the bytes of `src` become those of `dst`, as `memmove` copies them: the
/// two may be the same memory or overlap. Faults with `INTRINSIC` (`aux` the two lengths) when
/// the lengths differ.
///
/// # Safety
/// `io` must point to a live [`IoBlock`]; `dst` must be valid for writes and `src` for reads of
/// `len` elements of `elem` (either may be null when `len` is 0).
pub unsafe extern "C" fn rt_buf_copy(
    io: *mut IoBlock,
    dst: *mut u8,
    dst_len: u64,
    src: *const u8,
    src_len: u64,
    elem: u32,
) {
    // SAFETY: `io` is live (the caller's promise).
    unsafe {
        if dst_len != src_len {
            return buf_fault(io, lengths_aux(dst_len, src_len));
        }
        let Some(bytes) = elem_size(elem).and_then(|size| (dst_len as usize).checked_mul(size))
        else {
            return buf_fault(io, BAD_ELEM);
        };
        if bytes != 0 {
            // SAFETY: both ranges are `bytes` long and valid (the caller's promise, `bytes`
            // being `len * size`), and `copy` allows them to overlap.
            core::ptr::copy(src, dst, bytes);
        }
    }
}

/// The kernels of the float element kinds. `$f` is the element type; the arithmetic is done in
/// `f64` for an `f32` element (`$w` widens, `$n` narrows) and as it is for an `f64` one.
macro_rules! float_kernels {
    ($scale:ident, $add_same:ident, $add:ident, $scale_same:ident, $scale_from:ident,
     $f:ty, $w:expr, $n:expr) => {
        /// `p[i] *= k`.
        unsafe fn $scale(p: *mut u8, n: usize, k: f64) {
            let q = p.cast::<$f>();
            for i in 0..n {
                // SAFETY: `i < n`: in the block the caller guarantees.
                unsafe {
                    let e = q.add(i);
                    e.write_unaligned($n($w(e.read_unaligned()) * k));
                }
            }
        }
        /// `p[i] += p[i] * k`: `add_from` of a buffer onto itself.
        unsafe fn $add_same(p: *mut u8, n: usize, k: f64) {
            let q = p.cast::<$f>();
            for i in 0..n {
                // SAFETY: as above.
                unsafe {
                    let e = q.add(i);
                    let x = e.read_unaligned();
                    let add = $w(x) * k;
                    e.write_unaligned($n($w(x) + add));
                }
            }
        }
        /// `d[i] += s[i] * k`, the element read before the one at the same index is written, so
        /// that the loop sees overlapping ranges the way the interpreter does.
        unsafe fn $add(d: *mut u8, s: *const u8, n: usize, k: f64) {
            let (d, s) = (d.cast::<$f>(), s.cast::<$f>());
            for i in 0..n {
                // SAFETY: as above, for both blocks.
                unsafe {
                    let add = $w(s.add(i).read_unaligned()) * k;
                    let e = d.add(i);
                    e.write_unaligned($n($w(e.read_unaligned()) + add));
                }
            }
        }
        /// `p[i] = p[i] * k`: `scale_from` of a buffer onto itself (`scale`).
        unsafe fn $scale_same(p: *mut u8, n: usize, k: f64) {
            // SAFETY: the same contract as `$scale`, which is this operation.
            unsafe { $scale(p, n, k) }
        }
        /// `d[i] = s[i] * k`.
        unsafe fn $scale_from(d: *mut u8, s: *const u8, n: usize, k: f64) {
            let (d, s) = (d.cast::<$f>(), s.cast::<$f>());
            for i in 0..n {
                // SAFETY: as above, for both blocks.
                unsafe {
                    d.add(i)
                        .write_unaligned($n($w(s.add(i).read_unaligned()) * k));
                }
            }
        }
    };
}

float_kernels!(
    scale_f32,
    add_same_f32,
    add_f32,
    scale_same_f32,
    scale_from_f32,
    f32,
    f64::from,
    |x: f64| x as f32
);
float_kernels!(
    scale_f64,
    add_same_f64,
    add_f64,
    scale_same_f64,
    scale_from_f64,
    f64,
    |x: f64| x,
    |x: f64| x
);

/// `scale(k)`: `dst[i] *= k` for every element, as a `float`, rounded back for an `f32` buffer.
/// Only the floating-point kinds have it: another kind faults with `INTRINSIC` (the checker
/// refuses the call).
///
/// # Safety
/// `io` must point to a live [`IoBlock`], and `dst` must be valid for reads and writes of `len`
/// elements of `elem` (it may be null when `len` is 0). The caller refuses a frozen destination.
pub unsafe extern "C" fn rt_buf_scale(io: *mut IoBlock, dst: *mut u8, len: u64, elem: u32, k: f64) {
    let n = len as usize;
    // SAFETY: the caller's promise.
    unsafe {
        match elem {
            ELEM_F32 | ELEM_F64 if n == 0 => {}
            ELEM_F32 => scale_f32(dst, n, k),
            ELEM_F64 => scale_f64(dst, n, k),
            _ => buf_fault(io, BAD_ELEM),
        }
    }
}

/// What `add_from` and `scale_from` check first: the lengths and the kind. `Some(n)` when `n`
/// elements are to be processed, `None` when the call is a fault (written) or has nothing to do.
///
/// # Safety
/// `io` must be null or point to a live [`IoBlock`].
unsafe fn two_blocks_checked(
    io: *mut IoBlock,
    dst_len: u64,
    src_len: u64,
    elem: u32,
) -> Option<usize> {
    if dst_len != src_len {
        // SAFETY: the caller's promise.
        unsafe { buf_fault(io, lengths_aux(dst_len, src_len)) };
        None
    } else if !matches!(elem, ELEM_F32 | ELEM_F64) {
        // SAFETY: as above.
        unsafe { buf_fault(io, BAD_ELEM) };
        None
    } else {
        Some(dst_len as usize).filter(|&n| n != 0)
    }
}

/// `add_from(src, k)`: `dst[i] += src[i] * k` for every element, computed as a `float` and rounded
/// back for an `f32` buffer. `src` may be `dst`, or overlap it: onto itself (`dst == src`) the loop
/// has one pointer, so rustc vectorizes it (the in-place processing of a plugin); between two
/// blocks it reads each source element before it writes the destination element of the same
/// index, and rustc vectorizes it behind a run-time overlap check, falling back to that order when
/// the ranges overlap. Faults with `INTRINSIC` (`aux` the two lengths) when the lengths differ, and
/// for an element kind that is not a float.
///
/// # Safety
/// `io` must point to a live [`IoBlock`]; `dst` must be valid for reads and writes and `src` for
/// reads of `len` elements of `elem` (either may be null when `len` is 0). The caller refuses a
/// frozen destination.
pub unsafe extern "C" fn rt_buf_add_from(
    io: *mut IoBlock,
    dst: *mut u8,
    dst_len: u64,
    src: *const u8,
    src_len: u64,
    elem: u32,
    k: f64,
) {
    // SAFETY: `io` is live; the blocks are valid for `n` elements (the caller's promise).
    unsafe {
        let Some(n) = two_blocks_checked(io, dst_len, src_len, elem) else {
            return;
        };
        match (elem == ELEM_F32, core::ptr::eq(dst.cast_const(), src)) {
            (true, true) => add_same_f32(dst, n, k),
            (true, false) => add_f32(dst, src, n, k),
            (false, true) => add_same_f64(dst, n, k),
            (false, false) => add_f64(dst, src, n, k),
        }
    }
}

/// `scale_from(src, k)`: `dst[i] = src[i] * k` for every element, computed as a `float` and rounded
/// back for an `f32` buffer. `src` may be `dst` (that is `scale`), or overlap it. Faults and loops
/// as [`rt_buf_add_from`].
///
/// # Safety
/// As [`rt_buf_add_from`].
pub unsafe extern "C" fn rt_buf_scale_from(
    io: *mut IoBlock,
    dst: *mut u8,
    dst_len: u64,
    src: *const u8,
    src_len: u64,
    elem: u32,
    k: f64,
) {
    // SAFETY: as in `rt_buf_add_from`.
    unsafe {
        let Some(n) = two_blocks_checked(io, dst_len, src_len, elem) else {
            return;
        };
        match (elem == ELEM_F32, core::ptr::eq(dst.cast_const(), src)) {
            (true, true) => scale_same_f32(dst, n, k),
            (true, false) => scale_from_f32(dst, src, n, k),
            (false, true) => scale_same_f64(dst, n, k),
            (false, false) => scale_from_f64(dst, src, n, k),
        }
    }
}

// ---- the shim guard ----

/// Runs the body of a shim: `f`, and when it panics, writes the `SHIM_PANIC` fault into `io`
/// (`aux` is 0; `fn_id` and `line` are the caller's to add, as for every fault a call makes) and
/// returns `neutral`. A panic cannot unwind out of an `extern "C"` function, and must not unwind
/// through the frames compiled code made; this is the one place that stops it. A null `io` only
/// swallows the panic. The panic's payload is dropped inside a second `catch_unwind`, since its
/// destructor may panic too; a payload whose destructor panics is leaked, never unwound.
///
/// This assumes `panic = "unwind"`: under `panic = "abort"` there is nothing to catch and a panic
/// ends the process (the generated cdylib's profile requires `unwind`, and the build gate of row
/// 11 checks it, design 7.4.7).
///
/// # Safety
/// `io` must be null or point to a live [`IoBlock`] that nothing else uses during the call.
pub unsafe fn guard<R>(io: *mut IoBlock, neutral: R, f: impl FnOnce() -> R) -> R {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(payload) => {
            if let Err(again) = catch_unwind(AssertUnwindSafe(move || drop(payload))) {
                core::mem::forget(again);
            }
            if !io.is_null() {
                // SAFETY: the caller guarantees `io` is live and exclusive.
                unsafe {
                    (*io).fault.code = FAULT_SHIM_PANIC;
                    (*io).fault.aux = 0;
                }
            }
            neutral
        }
    }
}

/// A Rust type that a shim takes or returns: the scalar types of the C ABI of a host function.
/// `Default` is the neutral value a shim returns when its body panics.
pub trait ShimType: Default + Copy {
    /// The type in a [`RtShim`] description.
    const TY: ShimTy;
}
impl ShimType for f64 {
    const TY: ShimTy = ShimTy::Float;
}
impl ShimType for i64 {
    const TY: ShimTy = ShimTy::Int;
}
impl ShimType for bool {
    const TY: ShimTy = ShimTy::Bool;
}
impl ShimType for () {
    const TY: ShimTy = ShimTy::Unit;
}
impl ShimType for f32 {
    const TY: ShimTy = ShimTy::F32;
}
impl ShimType for i8 {
    const TY: ShimTy = ShimTy::I8;
}
impl ShimType for i16 {
    const TY: ShimTy = ShimTy::I16;
}
impl ShimType for i32 {
    const TY: ShimTy = ShimTy::I32;
}
impl ShimType for u8 {
    const TY: ShimTy = ShimTy::U8;
}
impl ShimType for u16 {
    const TY: ShimTy = ShimTy::U16;
}
impl ShimType for u32 {
    const TY: ShimTy = ShimTy::U32;
}
impl ShimType for u64 {
    const TY: ShimTy = ShimTy::U64;
}
impl ShimType for crate::RtAtomicBool {
    const TY: ShimTy = ShimTy::AtomicBool;
}
impl ShimType for crate::RtAtomicInt {
    const TY: ShimTy = ShimTy::AtomicInt;
}
impl ShimType for crate::RtAtomicFloat {
    const TY: ShimTy = ShimTy::AtomicFloat;
}
impl ShimType for crate::RtParamValues {
    const TY: ShimTy = ShimTy::ParamValues;
}
impl ShimType for crate::RtRing {
    const TY: ShimTy = ShimTy::Ring;
}
impl ShimType for crate::RtSlot<f32> {
    const TY: ShimTy = ShimTy::SlotF32;
}
impl ShimType for crate::RtSlot<f64> {
    const TY: ShimTy = ShimTy::SlotF64;
}
impl ShimType for crate::RtSlot<i32> {
    const TY: ShimTy = ShimTy::SlotI32;
}
impl ShimType for crate::RtSlot<i64> {
    const TY: ShimTy = ShimTy::SlotI64;
}
impl ShimType for crate::RtSlot<u8> {
    const TY: ShimTy = ShimTy::SlotU8;
}

/// Writes the shim of a realtime host function: a module `name` with `call`, the C-ABI function
/// compiled code calls (`io` first, then the parameters), and `shim()`, its [`RtShim`]
/// description for the table. The body runs in [`guard`](crate::rt::guard), so a panic is the
/// `SHIM_PANIC` fault and `call` returns the neutral value (`Default`). The body is safe code (it
/// is not inside the `unsafe` block of `call`) and does not see the block: a shim that writes a
/// fault on purpose is written by hand (`extern "C"`, `io` first, its body in [`guard`]).
///
/// ```ignore
/// colibri_rt_abi::rt_shim! {
///     pub fn gain(x: f64, k: i64) -> f64 { x * k as f64 }
/// }
/// // gain::call is the extern "C" function, gain::shim() its description.
/// ```
#[macro_export]
macro_rules! rt_shim {
    ($(#[$meta:meta])* $vis:vis fn $name:ident($($p:ident: $t:ty),* $(,)?) -> $ret:ty $body:block) => {
        $(#[$meta])*
        #[allow(unused_variables)]
        $vis mod $name {
            #[allow(unused_imports)]
            use super::*;

            /// The function compiled code calls.
            ///
            /// # Safety
            /// `io` must be null or point to a live block that nothing else uses during the call
            /// (compiled code passes its own).
            pub unsafe extern "C" fn call(io: *mut $crate::IoBlock, $($p: $t),*) -> $ret {
                let body = move || -> $ret { $body };
                // SAFETY: the caller's promise, above.
                unsafe {
                    $crate::rt::guard(io, <$ret as ::core::default::Default>::default(), body)
                }
            }

            /// The description the table is built with.
            pub fn shim() -> $crate::RtShim {
                const PARAMS: &[$crate::ShimTy] =
                    &[$(<$t as $crate::rt::ShimType>::TY),*];
                $crate::RtShim {
                    ptr: call as unsafe extern "C" fn(*mut $crate::IoBlock, $($t),*) -> $ret
                        as *const (),
                    params: PARAMS,
                    ret: <$ret as $crate::rt::ShimType>::TY,
                }
            }
        }
    };
}

// ---- the table ----

/// Why a table could not be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableError {
    /// [`RtTableBuilder::set`] of a slot of the host range, or a shim number whose slot does not
    /// fit a `u32`.
    Slot(u32),
    /// The host gave a shim whose signature is not the one the compiler used.
    Signature {
        function: String,
        wanted: String,
        got: String,
    },
    /// The host has no shim for a function the program calls.
    Missing(String),
    /// The host gave a shim whose function pointer is null.
    Null(String),
    /// The object calls a fixed slot of the table (`0..slot::HOST`) that is still null after
    /// the crate's own ranges were filled: a slot of another range, such as the TSan hooks of
    /// an object made in hook mode (call [`RtTableBuilder::with_tsan`] first), or one this
    /// crate has no function for.
    NullSlot(u32),
}

impl fmt::Display for TableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TableError::Slot(s) => write!(f, "slot {s} is not one a table may set this way"),
            TableError::Signature {
                function,
                wanted,
                got,
            } => write!(
                f,
                "the shim of `{function}` is `{got}`, the compiled code calls `{wanted}`"
            ),
            TableError::Missing(name) => write!(
                f,
                "no C-ABI shim for the realtime host function `{name}`: the host must give one \
                 (an `RtShim`, written with `colibri_rt_abi::rt_shim!`); \
                 `#[colibri::export(realtime)]` does not emit the shim of a binding's function \
                 yet (row 11 of the real-time plan, with the generated plugin library)"
            ),
            TableError::Null(name) => {
                write!(f, "the shim of `{name}` is a null function pointer")
            }
            TableError::NullSlot(slot) => write!(
                f,
                "the object calls slot {slot} of the run-time table and the table has no \
                 function there (a TSan hook of a hook-mode object is filled by `with_tsan`, \
                 before `with_object_shims`)"
            ),
        }
    }
}

impl std::error::Error for TableError {}

/// One hook of an access: `extern "C" fn(addr)`, as the sanitizer's `__tsan_read8` and friends.
pub type TsanAccess = unsafe extern "C" fn(*const u8);

/// The functions the TSan slots of a table hold (design 7.6): what `-fsanitize=thread` puts in
/// front of instrumented code. `read[i]` and `write[i]` are for accesses of 1, 2, 4, 8 and 16
/// bytes: `__tsan_read1`, `__tsan_read2`, `__tsan_read4`, `__tsan_read8` and
/// **`__tsan_unaligned_read16`** (likewise the writes). The 16-byte accesses are the vectorized
/// loops', which are aligned to their element only; `__tsan_read16` assumes 8-byte alignment and
/// would name the wrong bytes (see `slot::TSAN_UNALIGNED_READ16`).
#[derive(Clone, Copy, Debug)]
pub struct TsanHooks {
    /// `__tsan_func_entry(return address)`.
    pub func_entry: unsafe extern "C" fn(*const u8),
    /// `__tsan_func_exit()`.
    pub func_exit: unsafe extern "C" fn(),
    pub read: [TsanAccess; 5],
    pub write: [TsanAccess; 5],
    /// `__tsan_acquire(addr)`.
    pub acquire: unsafe extern "C" fn(*const u8),
    /// `__tsan_release(addr)`.
    pub release: unsafe extern "C" fn(*const u8),
}

/// A table that owns its entries: the [`RtTable`] a block points at, with a stable address.
#[derive(Debug)]
pub struct RtTableBuf {
    // Both are boxed so that moving the value moves no address the block holds.
    fns: Box<[*const ()]>,
    table: Box<RtTable>,
}

impl RtTableBuf {
    /// The pointer for `IoBlock::rt`; valid as long as the buffer lives.
    pub fn as_ptr(&self) -> *const RtTable {
        &*self.table
    }

    /// The entry of a slot (null when it was not set).
    pub fn get(&self, slot: u32) -> *const () {
        self.fns
            .get(slot as usize)
            .copied()
            .unwrap_or(core::ptr::null())
    }

    /// How many entries the table has.
    pub fn len(&self) -> usize {
        self.fns.len()
    }

    pub fn is_empty(&self) -> bool {
        self.fns.is_empty()
    }
}

/// Fills the slots of a table. Slots nobody sets stay null. A host that builds its table by hand
/// (`set`, `with_math`, ...) is not checked: a null slot the code calls is a null call on the
/// audio thread. The way that is checked is [`RtTableBuilder::with_object_shims`]: it fills the
/// ranges of this crate that are still null and refuses a slot the object record says it calls
/// that is null after that ([`TableError::NullSlot`]).
#[derive(Debug)]
pub struct RtTableBuilder {
    fns: Vec<*const ()>,
}

impl Default for RtTableBuilder {
    fn default() -> Self {
        RtTableBuilder::new()
    }
}

impl RtTableBuilder {
    /// An empty table of [`slot::HOST`] entries, all null.
    pub fn new() -> RtTableBuilder {
        RtTableBuilder {
            fns: alloc::vec![core::ptr::null(); slot::HOST as usize],
        }
    }

    /// Sets one fixed slot.
    pub fn set(&mut self, slot: u32, f: *const ()) -> Result<&mut Self, TableError> {
        if slot >= slot::HOST {
            return Err(TableError::Slot(slot));
        }
        self.fns[slot as usize] = f;
        Ok(self)
    }

    /// Sets every slot of the math range (the wrappers of this module).
    pub fn with_math(&mut self) -> &mut Self {
        let u: [(u32, extern "C" fn(f64) -> f64); 20] = [
            (slot::SIN, rt_sin),
            (slot::COS, rt_cos),
            (slot::TAN, rt_tan),
            (slot::ASIN, rt_asin),
            (slot::ACOS, rt_acos),
            (slot::ATAN, rt_atan),
            (slot::SINH, rt_sinh),
            (slot::COSH, rt_cosh),
            (slot::TANH, rt_tanh),
            (slot::EXP, rt_exp),
            (slot::EXP2, rt_exp2),
            (slot::LN, rt_ln),
            (slot::LOG2, rt_log2),
            (slot::LOG10, rt_log10),
            (slot::CBRT, rt_cbrt),
            (slot::TRUNC, rt_trunc),
            (slot::FLOOR, rt_floor),
            (slot::CEIL, rt_ceil),
            (slot::NEAREST, rt_nearest),
            (slot::ROUND, rt_round),
        ];
        for (s, f) in u {
            self.fns[s as usize] = f as *const ();
        }
        let b: [(u32, extern "C" fn(f64, f64) -> f64); 7] = [
            (slot::ATAN2, rt_atan2),
            (slot::POW, rt_pow),
            (slot::HYPOT, rt_hypot),
            (slot::FMIN, rt_fmin),
            (slot::FMAX, rt_fmax),
            (slot::FMOD, rt_fmod),
            (slot::LOG, rt_log),
        ];
        for (s, f) in b {
            self.fns[s as usize] = f as *const ();
        }
        self.fns[slot::GCD as usize] =
            rt_gcd as unsafe extern "C" fn(*mut IoBlock, i64, i64) -> i64 as *const ();
        self
    }

    /// Sets every slot of the string range (`str_eq`, [`rt_str_eq`]). A host that fills its table
    /// from a record gets this from `with_object_shims` whether it calls it or not.
    pub fn with_strings(&mut self) -> &mut Self {
        type StrEq = unsafe extern "C" fn(*const u8, u64, *const u8, u64) -> u64;
        self.fns[slot::STR_EQ as usize] = rt_str_eq as StrEq as *const ();
        self
    }

    /// Sets every slot of the buffer range (the kernels of this module).
    pub fn with_buffers(&mut self) -> &mut Self {
        type Fill = unsafe extern "C" fn(*mut IoBlock, *mut u8, u64, u32, u64);
        type Copy = unsafe extern "C" fn(*mut IoBlock, *mut u8, u64, *const u8, u64, u32);
        type Scale = unsafe extern "C" fn(*mut IoBlock, *mut u8, u64, u32, f64);
        type Two = unsafe extern "C" fn(*mut IoBlock, *mut u8, u64, *const u8, u64, u32, f64);
        self.fns[slot::BUF_FILL as usize] = rt_buf_fill as Fill as *const ();
        self.fns[slot::BUF_COPY as usize] = rt_buf_copy as Copy as *const ();
        self.fns[slot::BUF_SCALE as usize] = rt_buf_scale as Scale as *const ();
        self.fns[slot::BUF_ADD_FROM as usize] = rt_buf_add_from as Two as *const ();
        self.fns[slot::BUF_SCALE_FROM as usize] = rt_buf_scale_from as Two as *const ();
        self
    }

    /// Sets the fourteen TSan slots (`slot::TSAN..slot::TSAN_END`) of a table that an object made in
    /// hook mode runs with (`Options::tsan`, design 7.6): the sanitizer's own functions in a
    /// sanitized test host, a recorder in the unit tests. A production table never calls this, so
    /// its range stays null, and a production object never calls through it.
    pub fn with_tsan(&mut self, hooks: &TsanHooks) -> &mut Self {
        self.fns[slot::TSAN_FUNC_ENTRY as usize] = hooks.func_entry as *const ();
        self.fns[slot::TSAN_FUNC_EXIT as usize] = hooks.func_exit as *const ();
        let widths = [
            (slot::TSAN_READ1, slot::TSAN_WRITE1),
            (slot::TSAN_READ2, slot::TSAN_WRITE2),
            (slot::TSAN_READ4, slot::TSAN_WRITE4),
            (slot::TSAN_READ8, slot::TSAN_WRITE8),
            (slot::TSAN_UNALIGNED_READ16, slot::TSAN_UNALIGNED_WRITE16),
        ];
        for (i, (r, w)) in widths.into_iter().enumerate() {
            self.fns[r as usize] = hooks.read[i] as *const ();
            self.fns[w as usize] = hooks.write[i] as *const ();
        }
        self.fns[slot::TSAN_ACQUIRE as usize] = hooks.acquire as *const ();
        self.fns[slot::TSAN_RELEASE as usize] = hooks.release as *const ();
        self
    }

    /// Sets the entry of host shim number `index` (slot `HOST + index`): the shim of the
    /// function called `function` (`module.name`, for the error), which must have the signature
    /// `params -> ret` the compiler used.
    pub fn host(
        &mut self,
        index: u32,
        function: &str,
        shim: &RtShim,
        params: &[ShimTy],
        ret: ShimTy,
    ) -> Result<&mut Self, TableError> {
        if shim.params != params || shim.ret != ret {
            let show = |p: &[ShimTy], r: ShimTy| alloc::format!("fn({p:?}) -> {r:?}");
            return Err(TableError::Signature {
                function: function.into(),
                wanted: show(params, ret),
                got: show(shim.params, shim.ret),
            });
        }
        if shim.ptr.is_null() {
            return Err(TableError::Null(function.into()));
        }
        let Some(at) = slot::HOST.checked_add(index) else {
            return Err(TableError::Slot(index));
        };
        let at = at as usize;
        if self.fns.len() <= at {
            self.fns.resize(at + 1, core::ptr::null());
        }
        self.fns[at] = shim.ptr;
        Ok(self)
    }

    /// Sets every host shim an object calls, from its shim table (format 5,
    /// [`crate::object`]): `shim_of` is asked for each by its `module.name` and must give one
    /// with the signature the code was compiled against. This is how a host that is not
    /// `colibri` fills the host slots, which it cannot number itself; `activate` checks the same
    /// table ([`ObjectView::check_shims`](crate::object::ObjectView::check_shims)).
    ///
    /// Every host that goes through a record also gets the fixed ranges this crate owns: a null
    /// slot of the math, buffer and string ranges is filled with this crate's own function
    /// (`with_math`, `with_buffers`, `with_strings`; one the host set is kept), so a host that
    /// called only `with_math().with_buffers()` does not leave `str_eq` null for code that
    /// compares strings. Then every fixed slot the record says the code calls (format 6,
    /// [`ObjectView::uses_slot`](crate::object::ObjectView::uses_slot)) must hold a function:
    /// one that is still null (the TSan hooks of a hook-mode object, when `with_tsan` was not
    /// called before this) is [`TableError::NullSlot`].
    pub fn with_object_shims(
        &mut self,
        object: &crate::object::ObjectView<'_>,
        shim_of: &dyn Fn(&str) -> Option<RtShim>,
    ) -> Result<&mut Self, TableError> {
        let mut own = RtTableBuilder::new();
        own.with_math().with_buffers().with_strings();
        for (lo, hi) in [
            (0, slot::MATH_END),
            (slot::BUFFER, slot::BUFFER_END),
            (slot::STR, slot::STR_END),
        ] {
            for at in lo as usize..hi as usize {
                if self.fns[at].is_null() {
                    self.fns[at] = own.fns[at];
                }
            }
        }
        for s in object.shims() {
            let shim = shim_of(s.name).ok_or_else(|| TableError::Missing(s.name.into()))?;
            let params: Vec<ShimTy> = s.params().collect();
            self.host(s.index, s.name, &shim, &params, s.ret)?;
        }
        for at in 0..slot::HOST {
            if object.uses_slot(at) && self.fns[at as usize].is_null() {
                return Err(TableError::NullSlot(at));
            }
        }
        Ok(self)
    }

    /// Refuses a fixed slot that `mask` (the slot mask of a compilation or an object record:
    /// bit `s % 64` of word `s / 64` for slot `s`) marks as called and that is null in this
    /// table ([`TableError::NullSlot`]). [`with_object_shims`](Self::with_object_shims) does
    /// this for a record; a host that compiles in process checks its own compilation with it.
    pub fn check_slots(
        &self,
        mask: &[u64; crate::object::SLOT_MASK_WORDS],
    ) -> Result<(), TableError> {
        for at in 0..slot::HOST {
            let used = mask[at as usize / 64] >> (at % 64) & 1 == 1;
            if used && self.fns[at as usize].is_null() {
                return Err(TableError::NullSlot(at));
            }
        }
        Ok(())
    }

    /// The table, with a stable address.
    pub fn finish(self) -> RtTableBuf {
        let fns = self.fns.into_boxed_slice();
        let table = Box::new(RtTable {
            n: fns.len() as u32,
            fns: fns.as_ptr(),
        });
        RtTableBuf { fns, table }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FAULT_INTRINSIC, FAULT_NONE, FAULT_OVERFLOW, FAULT_SHIM_PANIC};
    use alloc::string::ToString;

    const EDGES: &[f64] = &[
        0.0,
        -0.0,
        5e-324,
        -5e-324,
        2.2250738585072014e-308,
        0.1,
        0.5,
        -0.5,
        1.0,
        -1.0,
        1.5,
        2.5,
        -2.5,
        1e300,
        4503599627370496.0,
        f64::MAX,
        f64::MIN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
    ];

    fn same(a: f64, b: f64) -> bool {
        a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan())
    }

    /// Every wrapper is the `libm` function it names, over the edge values.
    #[test]
    #[allow(clippy::type_complexity)]
    fn the_wrappers_are_the_libm_functions() {
        let unary: [(&str, extern "C" fn(f64) -> f64, fn(f64) -> f64); 20] = [
            ("sin", rt_sin, libm::sin),
            ("cos", rt_cos, libm::cos),
            ("tan", rt_tan, libm::tan),
            ("asin", rt_asin, libm::asin),
            ("acos", rt_acos, libm::acos),
            ("atan", rt_atan, libm::atan),
            ("sinh", rt_sinh, libm::sinh),
            ("cosh", rt_cosh, libm::cosh),
            ("tanh", rt_tanh, libm::tanh),
            ("exp", rt_exp, libm::exp),
            ("exp2", rt_exp2, libm::exp2),
            ("ln", rt_ln, libm::log),
            ("log2", rt_log2, libm::log2),
            ("log10", rt_log10, libm::log10),
            ("cbrt", rt_cbrt, libm::cbrt),
            ("trunc", rt_trunc, libm::trunc),
            ("floor", rt_floor, libm::floor),
            ("ceil", rt_ceil, libm::ceil),
            ("nearest", rt_nearest, libm::rint),
            ("round", rt_round, libm::round),
        ];
        for (name, wrapper, reference) in unary {
            for &x in EDGES {
                assert!(same(wrapper(x), reference(x)), "{name}({x:e})");
            }
        }
        let binary: [(&str, extern "C" fn(f64, f64) -> f64, fn(f64, f64) -> f64); 3] = [
            ("atan2", rt_atan2, libm::atan2),
            ("pow", rt_pow, libm::pow),
            ("hypot", rt_hypot, libm::hypot),
        ];
        for (name, wrapper, reference) in binary {
            for &x in EDGES {
                for &y in EDGES {
                    assert!(same(wrapper(x, y), reference(x, y)), "{name}({x:e}, {y:e})");
                }
            }
        }
        for &x in EDGES {
            for &y in EDGES {
                let want = libm::log(x) / libm::log(y);
                assert!(same(rt_log(x, y), want), "log({x:e}, {y:e})");
            }
        }
    }

    /// The rounding wrappers are exact where Rust's are: halves, ties, signs of zero.
    #[test]
    fn rounding_is_exact_and_keeps_the_sign_of_zero() {
        assert_eq!(rt_floor(-0.0).to_bits(), (-0.0f64).to_bits());
        assert_eq!(rt_ceil(-0.5).to_bits(), (-0.0f64).to_bits());
        assert_eq!(rt_trunc(-0.5).to_bits(), (-0.0f64).to_bits());
        assert_eq!(rt_round(2.5), 3.0);
        assert_eq!(rt_round(-2.5), -3.0);
        assert_eq!(rt_round(0.49999999999999994), 0.0);
        assert_eq!(rt_nearest(2.5), 2.0);
        assert_eq!(rt_nearest(3.5), 4.0);
        for &x in EDGES {
            assert!(same(rt_floor(x), x.floor()), "floor({x:e})");
            assert!(same(rt_ceil(x), x.ceil()), "ceil({x:e})");
            assert!(same(rt_round(x), x.round()), "round({x:e})");
            assert!(same(rt_trunc(x), x.trunc()), "trunc({x:e})");
        }
    }

    /// The rule of `min` and `max` (design 4): a `nan` operand is ignored, equal zeros give
    /// `-0.0` for `min` and `+0.0` for `max` in either order.
    #[test]
    fn min_and_max_ignore_a_nan_and_order_the_zeros() {
        let (z, nz) = (0.0f64, -0.0f64);
        for (a, b) in [(z, nz), (nz, z), (nz, nz)] {
            assert_eq!(rt_fmin(a, b).to_bits(), nz.to_bits(), "min({a:?}, {b:?})");
        }
        assert_eq!(rt_fmin(z, z).to_bits(), z.to_bits());
        for (a, b) in [(z, nz), (nz, z), (z, z)] {
            assert_eq!(rt_fmax(a, b).to_bits(), z.to_bits(), "max({a:?}, {b:?})");
        }
        assert_eq!(rt_fmax(nz, nz).to_bits(), nz.to_bits());
        for &x in EDGES {
            assert!(
                same(rt_fmin(f64::NAN, x), x) && same(rt_fmin(x, f64::NAN), x),
                "{x:e}"
            );
            assert!(
                same(rt_fmax(f64::NAN, x), x) && same(rt_fmax(x, f64::NAN), x),
                "{x:e}"
            );
            for &y in EDGES {
                if x.is_nan() || y.is_nan() {
                    continue;
                }
                let (lo, hi) = (rt_fmin(x, y), rt_fmax(x, y));
                assert!(
                    lo <= x && lo <= y && (lo == x || lo == y),
                    "min({x:e}, {y:e})"
                );
                assert!(
                    hi >= x && hi >= y && (hi == x || hi == y),
                    "max({x:e}, {y:e})"
                );
            }
        }
    }

    #[test]
    fn gcd_is_the_magnitude_and_faults_when_it_does_not_fit() {
        let mut io = IoBlock::empty();
        // SAFETY: `io` is a live block, used by this thread only.
        unsafe {
            assert_eq!(rt_gcd(&mut io, 12, -18), 6);
            assert_eq!(rt_gcd(&mut io, 0, 0), 0);
            assert_eq!(rt_gcd(&mut io, i64::MIN, 4), 4);
            assert_eq!(io.fault.code, FAULT_NONE);
            assert_eq!(rt_gcd(&mut io, i64::MIN, 0), 0);
        }
        assert_eq!(io.fault.code, FAULT_OVERFLOW);
        let mut io = IoBlock::empty();
        // SAFETY: as above.
        unsafe { rt_gcd(&mut io, i64::MIN, i64::MIN) };
        assert_eq!(io.fault.code, FAULT_OVERFLOW);
    }

    /// A panic in a shim never leaves it: it is the `SHIM_PANIC` fault of the block and the shim
    /// returns the neutral value.
    #[test]
    fn a_panic_in_a_shim_is_a_fault_and_does_not_unwind() {
        let mut io = IoBlock::empty();
        let hook = std::panic::take_hook();
        std::panic::set_hook(alloc::boxed::Box::new(|_| {}));
        // SAFETY: `io` is a live block, used by this thread only.
        let r = unsafe { guard(&mut io, -1i64, || -> i64 { panic!("a shim failed") }) };
        // SAFETY: as above.
        let ok = unsafe { guard(&mut io, -1i64, || 7i64) };
        // SAFETY: a null block only swallows the panic.
        let none = unsafe { guard(core::ptr::null_mut(), 5i64, || -> i64 { panic!("x") }) };
        std::panic::set_hook(hook);
        assert_eq!(r, -1);
        assert_eq!(ok, 7);
        assert_eq!(none, 5);
        assert_eq!(io.fault.code, FAULT_SHIM_PANIC);
    }

    /// The `str_eq` slot: equal bytes, a different byte at each position, a different length (a
    /// prefix in both directions), the empty string, one string read twice, multi-byte text, and
    /// the table builder's `with_strings` fills the string range and nothing else.
    #[test]
    fn str_eq_compares_bytes_and_nothing_else() {
        let eq = |a: &[u8], b: &[u8]| {
            // SAFETY: both slices are live for the call.
            unsafe { rt_str_eq(a.as_ptr(), a.len() as u64, b.as_ptr(), b.len() as u64) }
        };
        assert_eq!(eq(b"abc", b"abc"), 1);
        assert_eq!(
            eq(b"abc", b"abc".to_vec().as_slice()),
            1,
            "another address, the same bytes"
        );
        for at in 0..3 {
            let mut other = *b"abc";
            other[at] ^= 1;
            assert_eq!(eq(b"abc", &other), 0, "byte {at}");
        }
        assert_eq!(eq(b"abc", b"ab"), 0);
        assert_eq!(eq(b"ab", b"abc"), 0);
        assert_eq!(eq(b"", b""), 1);
        assert_eq!(eq(b"", b"a"), 0);
        assert_eq!(eq(b"a", b""), 0);
        let long = [b'x'; 1000];
        let mut longer = long;
        assert_eq!(eq(&long, &longer), 1);
        longer[999] = b'y';
        assert_eq!(eq(&long, &longer), 0, "the last byte of a long string");
        assert_eq!(eq("héllo".as_bytes(), "héllo".as_bytes()), 1);
        assert_eq!(eq("héllo".as_bytes(), "héllp".as_bytes()), 0);
        // An empty string reads no byte: a dangling pointer is fine for it.
        // SAFETY: a length of 0 is never dereferenced.
        let empty = unsafe { rt_str_eq(core::ptr::dangling(), 0, core::ptr::null(), 0) };
        assert_eq!(empty, 1);
        // Different lengths answer before a byte is read: pointers that are not readable are fine.
        // SAFETY: nothing is read when the lengths differ.
        let apart = unsafe { rt_str_eq(core::ptr::dangling(), 1, core::ptr::dangling(), 2) };
        assert_eq!(apart, 0);
        let mut b = RtTableBuilder::new();
        b.with_strings();
        let t = b.finish();
        for n in 0..slot::HOST {
            assert_eq!(!t.get(n).is_null(), n == slot::STR_EQ, "slot {n}");
        }
    }

    #[test]
    fn the_builder_fills_the_math_range_and_numbers_the_shims_from_host() {
        extern "C" fn shim(_io: *mut IoBlock, x: f64) -> f64 {
            x
        }
        let s = RtShim {
            ptr: shim as extern "C" fn(*mut IoBlock, f64) -> f64 as *const (),
            params: &[ShimTy::Float],
            ret: ShimTy::Float,
        };
        let mut b = RtTableBuilder::new();
        b.with_math();
        b.host(1, "m.f", &s, &[ShimTy::Float], ShimTy::Float)
            .unwrap();
        let t = b.finish();
        for n in 0..slot::MATH_END {
            assert!(!t.get(n).is_null(), "slot {}", slot::name(n).unwrap());
        }
        // The ranges of later rows are empty (the buffer kernels are `with_buffers`), and so is
        // the shim that was not set.
        for n in [slot::BUFFER, slot::SYNC, slot::TSAN, slot::STR, slot::HOST] {
            assert!(t.get(n).is_null(), "{n}");
        }
        assert_eq!(t.get(slot::HOST + 1), s.ptr);
        // `with_tsan` fills the fourteen hook slots and nothing else.
        unsafe extern "C" fn enter(_: *const u8) {}
        unsafe extern "C" fn leave() {}
        unsafe extern "C" fn acc(_: *const u8) {}
        let mut b = RtTableBuilder::new();
        b.with_tsan(&TsanHooks {
            func_entry: enter,
            func_exit: leave,
            read: [acc; 5],
            write: [acc; 5],
            acquire: acc,
            release: acc,
        });
        let hooked = b.finish();
        for n in slot::TSAN..slot::TSAN_END {
            assert!(!hooked.get(n).is_null(), "hook slot {n}");
        }
        assert!(hooked.get(slot::TSAN_END).is_null());
        assert!(hooked.get(slot::TSAN - 1).is_null());
        assert_eq!(hooked.get(slot::TSAN_FUNC_ENTRY), enter as *const ());
        assert_eq!(hooked.get(slot::TSAN_FUNC_EXIT), leave as *const ());
        // SAFETY: the table is live and boxed, so its address is stable.
        let table = unsafe { &*t.as_ptr() };
        assert_eq!(table.n as usize, t.len());
        assert_eq!(table.fns, t.fns.as_ptr());
        // A wrong signature is refused, naming the function.
        let mut b = RtTableBuilder::new();
        let err = b
            .host(0, "m.f", &s, &[ShimTy::Int], ShimTy::Float)
            .unwrap_err();
        assert!(matches!(err, TableError::Signature { .. }));
        assert!(err.to_string().contains("m.f"), "{err}");
        assert!(b.set(slot::HOST, core::ptr::null()).is_err());
    }

    // ---- the buffer kernels ----

    /// Edge values of an `f64` element, NaNs of different payloads and signs among them.
    const F64_EDGES: [f64; 14] = [
        0.0,
        -0.0,
        1.0,
        -2.5,
        0.1,
        1e300,
        -1e300,
        5e-324,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
        f64::from_bits(0x7ff4_0000_0000_0007),
        f64::from_bits(0xfff8_0000_0000_0003),
        f64::MAX,
    ];

    /// The same, for an `f32` element (a signalling NaN and a payload among them).
    const F32_EDGES: [f32; 12] = [
        0.0,
        -0.0,
        1.0,
        -2.5,
        0.1,
        3e38,
        1e-45,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NAN,
        f32::from_bits(0x7fa0_0005),
        f32::from_bits(0xffc0_0009),
    ];

    fn bytes_of<T: Copy>(v: &[T]) -> alloc::vec::Vec<u8> {
        let n = core::mem::size_of_val(v);
        // SAFETY: `v` is `n` bytes of plain numbers.
        unsafe { core::slice::from_raw_parts(v.as_ptr().cast::<u8>(), n) }.to_vec()
    }

    /// Runs a kernel and returns the fault code it left in the block.
    fn faulted(f: impl FnOnce(*mut IoBlock)) -> (u32, i64) {
        let mut io = IoBlock::empty();
        f(&mut io);
        (io.fault.code, io.fault.aux)
    }

    #[test]
    fn fill_writes_the_value_at_the_width_of_the_element() {
        let mut io = IoBlock::empty();
        let mut f = [0u8; 4 * 5];
        let mut d = [0u8; 8 * 3];
        let mut i = [0u8; 4 * 3];
        let mut l = [0u8; 8 * 3];
        let mut u = [0u8; 5];
        // SAFETY: each block holds the `len` elements of its kind, and `io` is live.
        unsafe {
            let sig = f32::from_bits(0x7fa0_0005);
            rt_buf_fill(
                &mut io,
                f.as_mut_ptr(),
                5,
                ELEM_F32,
                u64::from(sig.to_bits()),
            );
            rt_buf_fill(&mut io, d.as_mut_ptr(), 3, ELEM_F64, (-0.0f64).to_bits());
            rt_buf_fill(
                &mut io,
                i.as_mut_ptr(),
                3,
                ELEM_I32,
                (-5i64) as u64 | 1 << 40,
            );
            rt_buf_fill(&mut io, l.as_mut_ptr(), 3, ELEM_I64, i64::MIN as u64);
            rt_buf_fill(&mut io, u.as_mut_ptr(), 5, ELEM_U8, 0x1234);
        }
        assert_eq!(
            f,
            bytes_of(&[0x7fa0_0005u32; 5])[..],
            "f32 bits, signalling NaN kept"
        );
        assert_eq!(d, bytes_of(&[(-0.0f64).to_bits(); 3])[..]);
        assert_eq!(
            i,
            bytes_of(&[-5i32; 3])[..],
            "an integer is truncated to the width"
        );
        assert_eq!(l, bytes_of(&[i64::MIN; 3])[..]);
        assert_eq!(u, [0x34; 5]);
        assert_eq!(io.fault.code, FAULT_NONE);
    }

    #[test]
    fn a_kernel_on_an_empty_view_touches_no_pointer() {
        let (null, nullc) = (core::ptr::null_mut::<u8>(), core::ptr::null::<u8>());
        for elem in [ELEM_F32, ELEM_F64, ELEM_I32, ELEM_I64, ELEM_U8] {
            let got = faulted(|io| {
                // SAFETY: a length of 0 needs no valid pointer; `io` is live.
                unsafe {
                    rt_buf_fill(io, null, 0, elem, 7);
                    rt_buf_copy(io, null, 0, nullc, 0, elem);
                }
            });
            assert_eq!(got, (FAULT_NONE, 0), "{elem}");
        }
        for elem in [ELEM_F32, ELEM_F64] {
            let got = faulted(|io| {
                // SAFETY: as above.
                unsafe {
                    rt_buf_scale(io, null, 0, elem, 2.0);
                    rt_buf_add_from(io, null, 0, nullc, 0, elem, 2.0);
                    rt_buf_scale_from(io, null, 0, nullc, 0, elem, 2.0);
                }
            });
            assert_eq!(got, (FAULT_NONE, 0), "{elem}");
        }
    }

    /// The reference of a float kernel: the interpreter's per-element operation, one element at
    /// a time, through a copy of the source, so that it does not depend on the loop's order.
    fn reference<T: Copy>(dst: &[T], src: &[T], op: impl Fn(T, T) -> T) -> alloc::vec::Vec<T> {
        dst.iter().zip(src).map(|(d, s)| op(*d, *s)).collect()
    }

    /// A float of an element kind, for [`agree`].
    trait Elem: Copy + core::fmt::Debug {
        fn bits(self) -> u64;
        fn nan(self) -> bool;
    }
    impl Elem for f64 {
        fn bits(self) -> u64 {
            self.to_bits()
        }
        fn nan(self) -> bool {
            self.is_nan()
        }
    }
    impl Elem for f32 {
        fn bits(self) -> u64 {
            u64::from(self.to_bits())
        }
        fn nan(self) -> bool {
            self.is_nan()
        }
    }

    /// Whether every element of `got` is the one of `want`: bit for bit, NaN payloads included,
    /// except where two of the operands of the element (the elements of `operands` at its index,
    /// and `k`) are NaNs: an operation on two NaNs gives the payload of one of them, which one
    /// being unspecified (the hardware's choice and the operand order the code generator picks),
    /// so there only the class is compared.
    fn agree<T: Elem>(got: &[T], want: &[T], operands: &[&[T]], k: f64) -> bool {
        got.len() == want.len()
            && got.iter().zip(want).enumerate().all(|(i, (g, w))| {
                let nans = operands.iter().filter(|o| o[i].nan()).count() + usize::from(k.is_nan());
                g.bits() == w.bits() || (nans >= 2 && g.nan() && w.nan())
            })
    }

    #[test]
    fn agree_compares_the_class_only_of_a_nan_made_from_two() {
        let (a, b) = (f64::NAN, f64::from_bits(0x7ff8_0000_0000_0003));
        assert!(agree(&[a], &[b], &[&[a]], f64::NAN));
        assert!(!agree(&[a], &[b], &[&[a]], 1.0));
        assert!(!agree(&[a], &[1.0], &[&[a]], f64::NAN));
        assert!(agree(&[2.0f32], &[2.0], &[&[f32::NAN]], 0.0));
    }

    #[test]
    fn the_float_kernels_compute_the_interpreters_element_operations() {
        let mut io = IoBlock::empty();
        for k in [0.5, -0.0, 3.0, f64::NAN, f64::INFINITY, 1e-310] {
            // f64
            let src = F64_EDGES;
            let mut dst = F64_EDGES;
            dst.reverse();
            let want_scale = dst.map(|d| d * k);
            let want_add = reference(&dst, &src, |d, s| d + s * k);
            let want_from = src.map(|s| s * k);
            let (mut a, mut b, mut c) = (dst, dst, dst);
            // SAFETY: the arrays hold the `len` elements; `io` is live.
            unsafe {
                let n = src.len() as u64;
                rt_buf_scale(&mut io, a.as_mut_ptr().cast(), n, ELEM_F64, k);
                rt_buf_add_from(
                    &mut io,
                    b.as_mut_ptr().cast(),
                    n,
                    src.as_ptr().cast(),
                    n,
                    ELEM_F64,
                    k,
                );
                rt_buf_scale_from(
                    &mut io,
                    c.as_mut_ptr().cast(),
                    n,
                    src.as_ptr().cast(),
                    n,
                    ELEM_F64,
                    k,
                );
            }
            // A NaN keeps the payload that the hardware's operation gives it: the same
            // operation, so the same bits, unless two NaNs meet (see `agree`).
            assert!(agree(&a, &want_scale, &[&dst], k), "f64 scale {k}: {a:?}");
            assert!(
                agree(&b, &want_add, &[&dst, &src], k),
                "f64 add_from {k}: {b:?}"
            );
            assert!(
                agree(&c, &want_from, &[&src], k),
                "f64 scale_from {k}: {c:?}"
            );
            // f32: computed as f64 and rounded back
            let src = F32_EDGES;
            let mut dst = F32_EDGES;
            dst.reverse();
            let want_scale = dst.map(|d| (f64::from(d) * k) as f32);
            let want_add = reference(&dst, &src, |d, s| (f64::from(d) + f64::from(s) * k) as f32);
            let want_from = src.map(|s| (f64::from(s) * k) as f32);
            let (mut a, mut b, mut c) = (dst, dst, dst);
            // SAFETY: as above.
            unsafe {
                let n = src.len() as u64;
                rt_buf_scale(&mut io, a.as_mut_ptr().cast(), n, ELEM_F32, k);
                rt_buf_add_from(
                    &mut io,
                    b.as_mut_ptr().cast(),
                    n,
                    src.as_ptr().cast(),
                    n,
                    ELEM_F32,
                    k,
                );
                rt_buf_scale_from(
                    &mut io,
                    c.as_mut_ptr().cast(),
                    n,
                    src.as_ptr().cast(),
                    n,
                    ELEM_F32,
                    k,
                );
            }
            assert!(agree(&a, &want_scale, &[&dst], k), "f32 scale {k}: {a:?}");
            assert!(
                agree(&b, &want_add, &[&dst, &src], k),
                "f32 add_from {k}: {b:?}"
            );
            assert!(
                agree(&c, &want_from, &[&src], k),
                "f32 scale_from {k}: {c:?}"
            );
        }
        assert_eq!(io.fault.code, FAULT_NONE);
    }

    #[test]
    fn a_buffer_onto_itself_is_the_elementwise_operation() {
        let mut io = IoBlock::empty();
        for k in [0.5, -1.25, f64::NAN] {
            let mut a = F32_EDGES;
            let mut b = F32_EDGES;
            let mut c = F32_EDGES;
            let mut d = F64_EDGES;
            let mut e = F64_EDGES;
            let want_add = F32_EDGES.map(|x| (f64::from(x) + f64::from(x) * k) as f32);
            let want_scale = F32_EDGES.map(|x| (f64::from(x) * k) as f32);
            let want_add64 = F64_EDGES.map(|x| x + x * k);
            let want_scale64 = F64_EDGES.map(|x| x * k);
            // SAFETY: the two pointers of each call name the same live array; `io` is live.
            unsafe {
                let (pa, pb, pc) = (a.as_mut_ptr(), b.as_mut_ptr(), c.as_mut_ptr());
                let n = a.len() as u64;
                rt_buf_add_from(
                    &mut io,
                    pa.cast(),
                    n,
                    pa.cast_const().cast(),
                    n,
                    ELEM_F32,
                    k,
                );
                rt_buf_scale_from(
                    &mut io,
                    pb.cast(),
                    n,
                    pb.cast_const().cast(),
                    n,
                    ELEM_F32,
                    k,
                );
                rt_buf_scale(&mut io, pc.cast(), n, ELEM_F32, k);
                let (pd, pe) = (d.as_mut_ptr(), e.as_mut_ptr());
                let n = d.len() as u64;
                rt_buf_add_from(
                    &mut io,
                    pd.cast(),
                    n,
                    pd.cast_const().cast(),
                    n,
                    ELEM_F64,
                    k,
                );
                rt_buf_scale_from(
                    &mut io,
                    pe.cast(),
                    n,
                    pe.cast_const().cast(),
                    n,
                    ELEM_F64,
                    k,
                );
            }
            // Onto itself, `x + x * k` has the element twice among its operands.
            let (x32, x64) = (&F32_EDGES[..], &F64_EDGES[..]);
            assert!(
                agree(&a, &want_add, &[x32, x32], k),
                "f32 add onto itself {k}"
            );
            assert!(
                agree(&b, &want_scale, &[x32], k),
                "f32 scale_from onto itself {k}"
            );
            assert!(agree(&c, &want_scale, &[x32], k), "f32 scale {k}");
            assert!(
                agree(&d, &want_add64, &[x64, x64], k),
                "f64 add onto itself {k}"
            );
            assert!(
                agree(&e, &want_scale64, &[x64], k),
                "f64 scale_from onto itself {k}"
            );
        }
    }

    /// `copy` is `memmove`: overlapping ranges in either direction give what a copy through a
    /// temporary gives. The test copies a window of one array over another window of it.
    #[test]
    fn copy_has_memmove_semantics_for_overlapping_views() {
        let mut io = IoBlock::empty();
        for (from, to, n) in [
            (0usize, 3usize, 9usize),
            (3, 0, 9),
            (0, 1, 15),
            (1, 0, 15),
            (2, 2, 7),
        ] {
            let init: [i32; 24] = core::array::from_fn(|i| i as i32 * 7 + 1);
            let mut a = init;
            let mut want = init;
            let tmp: alloc::vec::Vec<i32> = init[from..from + n].to_vec();
            want[to..to + n].copy_from_slice(&tmp);
            let base = a.as_mut_ptr();
            // SAFETY: both windows lie inside `a`, which is live; they overlap on purpose.
            unsafe {
                rt_buf_copy(
                    &mut io,
                    base.add(to).cast(),
                    n as u64,
                    base.add(from).cast_const().cast(),
                    n as u64,
                    ELEM_I32,
                );
            }
            assert_eq!(a, want, "{from} -> {to} ({n})");
        }
        // The same memory, a no-op; copy of bytes keeps every NaN payload.
        let mut f = F32_EDGES;
        let before = bytes_of(&f);
        let p = f.as_mut_ptr();
        // SAFETY: `p` names the live array twice.
        unsafe {
            rt_buf_copy(&mut io, p.cast(), 12, p.cast_const().cast(), 12, ELEM_F32);
        }
        assert_eq!(bytes_of(&f), before);
        assert_eq!(io.fault.code, FAULT_NONE);
    }

    /// Two views that overlap without being the same: each source element is read before the
    /// destination element of the same index is written, forward, as the interpreter's loop does.
    #[test]
    fn partly_overlapping_views_are_processed_forward_one_element_at_a_time() {
        let mut io = IoBlock::empty();
        let init: [f64; 12] = core::array::from_fn(|i| (i as f64 + 1.0) * 0.75);
        for shift in 1..4usize {
            let n = init.len() - shift;
            // dst starts `shift` elements after src: a write to dst[i] is a later read of src[i + shift].
            let mut want = init;
            for i in 0..n {
                let s = want[i];
                want[shift + i] += s * 2.0;
            }
            let mut a = init;
            let base = a.as_mut_ptr();
            // SAFETY: both windows lie inside `a`; `io` is live.
            unsafe {
                rt_buf_add_from(
                    &mut io,
                    base.add(shift).cast(),
                    n as u64,
                    base.cast_const().cast(),
                    n as u64,
                    ELEM_F64,
                    2.0,
                );
            }
            assert_eq!(bytes_of(&a), bytes_of(&want), "add_from shifted by {shift}");
            let mut want = init;
            for i in 0..n {
                want[shift + i] = want[i] * 0.5;
            }
            let mut a = init;
            let base = a.as_mut_ptr();
            // SAFETY: as above.
            unsafe {
                rt_buf_scale_from(
                    &mut io,
                    base.add(shift).cast(),
                    n as u64,
                    base.cast_const().cast(),
                    n as u64,
                    ELEM_F64,
                    0.5,
                );
            }
            assert_eq!(
                bytes_of(&a),
                bytes_of(&want),
                "scale_from shifted by {shift}"
            );
        }
    }

    #[test]
    fn a_length_mismatch_or_a_wrong_kind_is_an_intrinsic_fault_that_changes_nothing() {
        let src = [1.0f64; 5];
        let mut dst = [9.0f64; 4];
        let before = dst;
        type Op = unsafe fn(*mut IoBlock, *mut f64, *const f64);
        // SAFETY: the pointers name live arrays of at least the lengths given; the kernels check
        // the lengths first and touch nothing when they differ.
        let ops: [(&str, i64, Op); 3] = [
            ("copy", lengths_aux(4, 5), |io, d, s| unsafe {
                rt_buf_copy(io, d.cast(), 4, s.cast(), 5, ELEM_F64)
            }),
            ("add_from", lengths_aux(4, 5), |io, d, s| unsafe {
                rt_buf_add_from(io, d.cast(), 4, s.cast(), 5, ELEM_F64, 1.0)
            }),
            ("scale_from", lengths_aux(4, 5), |io, d, s| unsafe {
                rt_buf_scale_from(io, d.cast(), 4, s.cast(), 5, ELEM_F64, 1.0)
            }),
        ];
        for (name, aux, f) in ops {
            let got = faulted(|io| {
                // SAFETY: as above.
                unsafe { f(io, dst.as_mut_ptr(), src.as_ptr()) }
            });
            assert_eq!(got, (FAULT_INTRINSIC, aux), "{name}");
            assert_eq!(dst, before, "{name} wrote before it checked");
        }
        assert_eq!(lengths_aux(4, 5), (4 << 32) | 5);
        assert_eq!(
            lengths_aux(u64::MAX, 1 << 40),
            (i64::from(u32::MAX) << 32) | i64::from(u32::MAX)
        );
        // An element kind a float operation does not have, and a number that is no kind at all.
        let mut bytes = [0u8; 16];
        for elem in [ELEM_I32, ELEM_I64, ELEM_U8, 99] {
            let p = bytes.as_mut_ptr();
            let got = faulted(|io| {
                // SAFETY: 16 live bytes cover two elements of every kind.
                unsafe {
                    rt_buf_scale(io, p, 2, elem, 2.0);
                    rt_buf_add_from(io, p, 2, p.cast_const(), 2, elem, 2.0);
                    rt_buf_scale_from(io, p, 2, p.cast_const(), 2, elem, 2.0);
                }
            });
            assert_eq!(got, (FAULT_INTRINSIC, -1), "{elem}");
            assert_eq!(bytes, [0u8; 16]);
        }
        let got = faulted(|io| {
            // SAFETY: as above.
            unsafe { rt_buf_fill(io, bytes.as_mut_ptr(), 2, 99, 1) }
        });
        assert_eq!(got, (FAULT_INTRINSIC, -1));
        let got = faulted(|io| {
            // SAFETY: as above.
            unsafe { rt_buf_copy(io, bytes.as_mut_ptr(), 2, bytes.as_ptr(), 2, 99) }
        });
        assert_eq!(got, (FAULT_INTRINSIC, -1));
    }

    #[test]
    fn the_table_builder_fills_the_buffer_range_and_only_it() {
        let mut b = RtTableBuilder::new();
        b.with_buffers();
        let t = b.finish();
        for n in slot::BUFFER..slot::BUFFER_END {
            assert!(!t.get(n).is_null(), "{n}");
        }
        for n in (0..slot::BUFFER).chain(slot::BUFFER_END..slot::HOST) {
            assert!(t.get(n).is_null(), "{n}");
        }
        type Fill = unsafe extern "C" fn(*mut IoBlock, *mut u8, u64, u32, u64);
        assert_eq!(t.get(slot::BUF_FILL), rt_buf_fill as Fill as *const ());
    }

    crate::rt_shim! {
        fn scaled(x: f64, k: i64) -> f64 { x * k as f64 }
    }
    crate::rt_shim! {
        fn bad(a: i64, flag: bool) -> i64 {
            if flag {
                std::panic::resume_unwind(Box::new("a shim of the test"));
            }
            a
        }
    }
    crate::rt_shim! {
        fn nothing(a: i64) -> () { let _ = a; }
    }

    #[test]
    fn a_shim_macro_writes_the_c_function_and_its_description() {
        let s = scaled::shim();
        assert_eq!(
            (s.params, s.ret),
            (&[ShimTy::Float, ShimTy::Int][..], ShimTy::Float)
        );
        assert_eq!(
            s.ptr,
            scaled::call as unsafe extern "C" fn(*mut IoBlock, f64, i64) -> f64 as *const ()
        );
        let mut io = IoBlock::empty();
        // SAFETY: `io` is a live block, used by this thread only.
        assert_eq!(unsafe { scaled::call(&mut io, 1.5, 4) }, 6.0);
        assert_eq!(io.fault.code, FAULT_NONE);
        assert_eq!(nothing::shim().ret, ShimTy::Unit);
        assert_eq!(bad::shim().params, &[ShimTy::Int, ShimTy::Bool][..]);
        // A panic is the fault and the neutral value, not an unwind out of `call`.
        // SAFETY: as above.
        assert_eq!(unsafe { bad::call(&mut io, 7, false) }, 7);
        assert_eq!(io.fault.code, FAULT_NONE);
        // SAFETY: as above.
        assert_eq!(unsafe { bad::call(&mut io, 7, true) }, 0);
        assert_eq!(io.fault.code, FAULT_SHIM_PANIC);
    }

    /// The payload of a panic whose destructor panics again.
    struct Bomb;
    impl Drop for Bomb {
        fn drop(&mut self) {
            std::panic::resume_unwind(Box::new("the payload's own destructor"));
        }
    }

    /// The payload of the caught panic is dropped inside the guard too: a destructor that panics
    /// does not unwind out of the shim (that would abort the host, or unwind into compiled code).
    #[test]
    fn a_payload_whose_destructor_panics_does_not_leave_the_guard() {
        let mut io = IoBlock::empty();
        // SAFETY: `io` is a live block, used by this thread only.
        let r = unsafe {
            guard(&mut io, -1i64, || -> i64 {
                std::panic::resume_unwind(Box::new(Bomb))
            })
        };
        assert_eq!(r, -1);
        assert_eq!(io.fault.code, FAULT_SHIM_PANIC);
    }

    /// A shim with a null function pointer is refused when the table is built, never called.
    #[test]
    fn a_null_shim_is_refused() {
        let s = RtShim {
            ptr: core::ptr::null(),
            params: &[],
            ret: ShimTy::Unit,
        };
        let mut b = RtTableBuilder::new();
        let err = b.host(0, "m.f", &s, &[], ShimTy::Unit).unwrap_err();
        assert_eq!(err, TableError::Null("m.f".into()));
        assert!(err.to_string().contains("null"), "{err}");
        let ok = RtShim {
            ptr: scaled::shim().ptr,
            params: &[],
            ret: ShimTy::Unit,
        };
        assert_eq!(
            b.host(u32::MAX, "m.g", &ok, &[], ShimTy::Unit).unwrap_err(),
            TableError::Slot(u32::MAX)
        );
    }

    #[test]
    fn rt_shim_supports_narrow_scalars_and_handles() {
        use crate::{RtAtomicInt, RtParamValues, RtRing, RtSlot};
        rt_shim! {
            fn narrow(a: i8, b: u8, c: i16, d: u16, e: i32, f: u32, g: u64, h: f32) -> i32 {
                if a == -1 && b == 255 && c == -2 && d == 65535 && e == -3 && f == u32::MAX && g == u64::MAX {
                    h as i32
                } else {
                    -99
                }
            }
        }
        rt_shim! {
            fn pick_handle(
                a: crate::RtAtomicInt,
                _p: crate::RtParamValues,
                _r: crate::RtRing,
                _s: crate::RtSlot<f32>,
                boom: bool
            ) -> crate::RtAtomicInt {
                if boom {
                    panic!("handle boom");
                }
                a
            }
        }
        assert_eq!(
            narrow::shim().params,
            &[
                ShimTy::I8,
                ShimTy::U8,
                ShimTy::I16,
                ShimTy::U16,
                ShimTy::I32,
                ShimTy::U32,
                ShimTy::U64,
                ShimTy::F32
            ][..]
        );
        assert_eq!(narrow::shim().ret, ShimTy::I32);
        let mut io = IoBlock::empty();
        // SAFETY: `io` is live and exclusive.
        let r = unsafe { narrow::call(&mut io, -1, 255, -2, 65535, -3, u32::MAX, u64::MAX, 42.5) };
        assert_eq!((r, io.fault.code), (42, FAULT_NONE));

        let sentinel = 0x1234usize as *const u8;
        assert_eq!(
            pick_handle::shim().params,
            &[
                ShimTy::AtomicInt,
                ShimTy::ParamValues,
                ShimTy::Ring,
                ShimTy::SlotF32,
                ShimTy::Bool
            ][..]
        );
        assert_eq!(pick_handle::shim().ret, ShimTy::AtomicInt);
        // SAFETY: `io` is live and exclusive; handles are not dereferenced.
        let ok = unsafe {
            pick_handle::call(
                &mut io,
                RtAtomicInt(sentinel),
                RtParamValues(core::ptr::null()),
                RtRing(core::ptr::null()),
                RtSlot::new(core::ptr::null()),
                false,
            )
        };
        assert_eq!((ok.0, io.fault.code), (sentinel, FAULT_NONE));
        // SAFETY: as above.
        let bad = unsafe {
            pick_handle::call(
                &mut io,
                RtAtomicInt(sentinel),
                RtParamValues(core::ptr::null()),
                RtRing(core::ptr::null()),
                RtSlot::new(core::ptr::null()),
                true,
            )
        };
        assert!(bad.0.is_null());
        assert_eq!(io.fault.code, FAULT_SHIM_PANIC);
    }
}
