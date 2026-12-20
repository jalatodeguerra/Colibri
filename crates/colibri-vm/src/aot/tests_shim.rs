//! Extended realtime host shims (M3 item 3.1 c): narrow/unsigned scalars (`f32`, `i8`..`u64`),
//! views (`Slice[T]`, `SliceMut[T]`, `Buffer[T]`) passed as `(ptr, len)` and returned through
//! `out: *mut RtView`, and `Value::Sync` handles (`Atomic`, `ParamValues`, `Ring`, `BufferSlot`)
//! passed and returned by payload pointer.

use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use colibri_core::buf::{BufObj, ElemKind};
use colibri_core::host::HostFault;
use colibri_core::hostheap::HostRef;
use colibri_core::sync::{
    AtomicArray, AtomicCell, KIND_BOOL, KIND_FLOAT, KIND_INT, Published, RingBuf, RingShape,
    SlotBuf, SyncHandle,
};
use colibri_core::value::Value as CoValue;
use colibri_rt_abi::object::ObjectView;
use colibri_rt_abi::rt::{RtTableBuilder, TableError, guard};
use colibri_rt_abi::{
    FAULT_FROZEN_WRITE, FAULT_INTRINSIC, FAULT_NONE, FAULT_SHIM_PANIC, IoBlock, RtAtomicBool,
    RtAtomicFloat, RtAtomicInt, RtParamValues, RtRing, RtShim, RtSlot, RtView, ShimTy,
};

use super::harness::{Arg, Harness, Outcome, Setup, host_env};
use super::{Exports, Target};
use crate::host::HostImpl;

fn shim(ptr: *const (), params: &'static [ShimTy], ret: ShimTy) -> RtShim {
    RtShim { ptr, params, ret }
}

fn buf_of<T: Copy>(elem: ElemKind, vals: &[T]) -> Rc<BufObj> {
    let bytes =
        // SAFETY: `vals` is a slice of plain `Copy` numeric values.
        unsafe { std::slice::from_raw_parts(vals.as_ptr().cast::<u8>(), std::mem::size_of_val(vals)) };
    BufObj::from_bytes(elem, bytes).expect("buffer from bytes")
}

fn read_buf<T: Copy>(b: &BufObj) -> Vec<T> {
    let bytes = b.to_bytes();
    let n = bytes.len() / std::mem::size_of::<T>();
    let mut out: Vec<T> = Vec::with_capacity(n);
    // SAFETY: `bytes` holds `n` elements of `T` in native endianness.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out.as_mut_ptr().cast::<u8>(), bytes.len());
        out.set_len(n);
    }
    out
}

fn write_buf<T: Copy>(b: &BufObj, elem: ElemKind, vals: &[T]) {
    b.copy_from(&buf_of(elem, vals)).expect("copy buffer");
}

// ---- 1. narrow and unsigned scalars (`f32`, `i8`..`u64`) ----

mod narrow_shims {
    colibri_rt_abi::rt_shim! { pub fn echo_i8(x: i8) -> i8 { x } }
    colibri_rt_abi::rt_shim! { pub fn echo_i16(x: i16) -> i16 { x } }
    colibri_rt_abi::rt_shim! { pub fn echo_i32(x: i32) -> i32 { x } }
    colibri_rt_abi::rt_shim! { pub fn echo_u8(x: u8) -> u8 { x } }
    colibri_rt_abi::rt_shim! { pub fn echo_u16(x: u16) -> u16 { x } }
    colibri_rt_abi::rt_shim! { pub fn echo_u32(x: u32) -> u32 { x } }
    colibri_rt_abi::rt_shim! { pub fn echo_u64(x: u64) -> u64 { x } }
    colibri_rt_abi::rt_shim! { pub fn echo_f32(x: f32) -> f32 { x } }

    colibri_rt_abi::rt_shim! {
        pub fn mix_narrow(a: i8, b: u8, c: i16, d: u16, e: i32, f: u32, g: f32) -> i64 {
            i64::from(a) + i64::from(b) + i64::from(c) + i64::from(d)
                + i64::from(e) + i64::from(f) + g as i64
        }
    }
}

#[test]
fn narrow_and_unsigned_scalar_shims_preserve_sign_and_bits() {
    let body = "\
@realtime fn echo_i8(x: i8) -> i8
@realtime fn echo_i16(x: i16) -> i16
@realtime fn echo_i32(x: i32) -> i32
@realtime fn echo_u8(x: u8) -> u8
@realtime fn echo_u16(x: u16) -> u16
@realtime fn echo_u32(x: u32) -> u32
@realtime fn echo_u64(x: u64) -> u64
@realtime fn echo_f32(x: f32) -> f32
@realtime fn mix_narrow(a: i8, b: u8, c: i16, d: u16, e: i32, f: u32, g: f32) -> int
";
    let imp = |f: fn(&[CoValue]) -> Result<CoValue, HostFault>| -> HostImpl {
        Rc::new(move |_m, _f, args| f(args))
    };
    let setup = Setup {
        host: Some(host_env(body)),
        impls: vec![
            ("echo_i8", imp(|a| Ok(a[0].clone()))),
            ("echo_i16", imp(|a| Ok(a[0].clone()))),
            ("echo_i32", imp(|a| Ok(a[0].clone()))),
            ("echo_u8", imp(|a| Ok(a[0].clone()))),
            ("echo_u16", imp(|a| Ok(a[0].clone()))),
            ("echo_u32", imp(|a| Ok(a[0].clone()))),
            ("echo_u64", imp(|a| Ok(a[0].clone()))),
            ("echo_f32", imp(|a| Ok(a[0].clone()))),
            (
                "mix_narrow",
                imp(|a| {
                    let CoValue::Int(x0) = a[0] else {
                        unreachable!()
                    };
                    let CoValue::Int(x1) = a[1] else {
                        unreachable!()
                    };
                    let CoValue::Int(x2) = a[2] else {
                        unreachable!()
                    };
                    let CoValue::Int(x3) = a[3] else {
                        unreachable!()
                    };
                    let CoValue::Int(x4) = a[4] else {
                        unreachable!()
                    };
                    let CoValue::Int(x5) = a[5] else {
                        unreachable!()
                    };
                    let CoValue::F32(x6) = a[6] else {
                        unreachable!()
                    };
                    Ok(CoValue::Int(x0 + x1 + x2 + x3 + x4 + x5 + x6 as i64))
                }),
            ),
        ],
        shims: vec![
            ("echo_i8", narrow_shims::echo_i8::shim()),
            ("echo_i16", narrow_shims::echo_i16::shim()),
            ("echo_i32", narrow_shims::echo_i32::shim()),
            ("echo_u8", narrow_shims::echo_u8::shim()),
            ("echo_u16", narrow_shims::echo_u16::shim()),
            ("echo_u32", narrow_shims::echo_u32::shim()),
            ("echo_u64", narrow_shims::echo_u64::shim()),
            ("echo_f32", narrow_shims::echo_f32::shim()),
            ("mix_narrow", narrow_shims::mix_narrow::shim()),
        ],
        ..Setup::default()
    };
    let src = "\
@realtime fn f_i8(x: i8) -> int => int(echo_i8(x))
@realtime fn f_i16(x: i16) -> int => int(echo_i16(x))
@realtime fn f_i32(x: i32) -> int => int(echo_i32(x))
@realtime fn f_u8(x: u8) -> int => int(echo_u8(x))
@realtime fn f_u16(x: u16) -> int => int(echo_u16(x))
@realtime fn f_u32(x: u32) -> int => int(echo_u32(x))
@realtime fn f_u64(x: u64) -> u64 => echo_u64(x)
@realtime fn f_f32(x: f32) -> f32 => echo_f32(x)
@realtime fn f_mix(a: i8, b: u8, c: i16, d: u16, e: i32, f: u32, g: f32) -> int => mix_narrow(a, b, c, d, e, f, g)
";
    let mut h = Harness::build(
        &setup,
        src,
        &[
            "f_i8", "f_i16", "f_i32", "f_u8", "f_u16", "f_u32", "f_u64", "f_f32", "f_mix",
        ],
    )
    .unwrap_or_else(|e| panic!("{e}"));

    for v in [i8::MIN as i64, -1, 0, i8::MAX as i64] {
        assert_eq!(h.check("f_i8", &[Arg::Int(v)]), Outcome::Int(v), "i8 {v}");
    }
    for v in [i16::MIN as i64, -1, 0, i16::MAX as i64] {
        assert_eq!(h.check("f_i16", &[Arg::Int(v)]), Outcome::Int(v), "i16 {v}");
    }
    for v in [i32::MIN as i64, -1, 0, i32::MAX as i64] {
        assert_eq!(h.check("f_i32", &[Arg::Int(v)]), Outcome::Int(v), "i32 {v}");
    }
    for v in [0i64, 127, u8::MAX as i64] {
        assert_eq!(h.check("f_u8", &[Arg::Int(v)]), Outcome::Int(v), "u8 {v}");
    }
    for v in [0i64, 32767, u16::MAX as i64] {
        assert_eq!(h.check("f_u16", &[Arg::Int(v)]), Outcome::Int(v), "u16 {v}");
    }
    for v in [0i64, i32::MAX as i64, u32::MAX as i64] {
        assert_eq!(h.check("f_u32", &[Arg::Int(v)]), Outcome::Int(v), "u32 {v}");
    }
    for v in [0u64, 42, u64::MAX] {
        assert_eq!(
            h.check("f_u64", &[Arg::U64(v)]),
            Outcome::Int(v as i64),
            "u64 {v}"
        );
    }
    for v in [0.0f32, -0.0f32, 1.5f32, -42.25f32, f32::NAN] {
        let got = h.check("f_f32", &[Arg::F32(v)]);
        let Outcome::F32(bits) = got else {
            panic!("{got:?}")
        };
        if v.is_nan() {
            assert!(f32::from_bits(bits).is_nan());
        } else {
            assert_eq!(bits, v.to_bits(), "f32 {v}");
        }
    }
    assert_eq!(
        h.check(
            "f_mix",
            &[
                Arg::Int(i8::MIN as i64),
                Arg::Int(u8::MAX as i64),
                Arg::Int(i16::MIN as i64),
                Arg::Int(u16::MAX as i64),
                Arg::Int(i32::MIN as i64),
                Arg::Int(u32::MAX as i64),
                Arg::F32(12.5),
            ]
        ),
        Outcome::Int(
            i8::MIN as i64
                + u8::MAX as i64
                + i16::MIN as i64
                + u16::MAX as i64
                + i32::MIN as i64
                + u32::MAX as i64
                + 12
        )
    );
}

// ---- 2. views (`Slice[T]`, `SliceMut[T]`, `Buffer[T]`) as params and returns ----

unsafe extern "C" fn sum_f32(_io: *mut IoBlock, ptr: *const f32, len: u64) -> f64 {
    if len == 0 {
        return 0.0;
    }
    // SAFETY: valid slice passed by compiled code.
    let s = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
    s.iter().map(|&x| f64::from(x)).fold(0.0, |a, b| a + b)
}

unsafe extern "C" fn sum_f64(_io: *mut IoBlock, ptr: *const f64, len: u64) -> f64 {
    if len == 0 {
        return 0.0;
    }
    // SAFETY: valid slice passed by compiled code.
    let s = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
    s.iter().copied().fold(0.0, |a, b| a + b)
}

unsafe extern "C" fn sum_i32(_io: *mut IoBlock, ptr: *const i32, len: u64) -> i64 {
    if len == 0 {
        return 0;
    }
    // SAFETY: valid slice passed by compiled code.
    let s = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
    s.iter().map(|&x| i64::from(x)).sum()
}

unsafe extern "C" fn sum_i64(_io: *mut IoBlock, ptr: *const i64, len: u64) -> i64 {
    if len == 0 {
        return 0;
    }
    // SAFETY: valid slice passed by compiled code.
    let s = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
    s.iter().sum()
}

unsafe extern "C" fn sum_u8(_io: *mut IoBlock, ptr: *const u8, len: u64) -> i64 {
    if len == 0 {
        return 0;
    }
    // SAFETY: valid slice passed by compiled code.
    let s = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
    s.iter().map(|&x| i64::from(x)).sum()
}

unsafe extern "C" fn add_f32(_io: *mut IoBlock, ptr: *mut f32, len: u64, d: f32) {
    if len == 0 {
        return;
    }
    // SAFETY: valid mutable slice passed by compiled code.
    let s = unsafe { std::slice::from_raw_parts_mut(ptr, len as usize) };
    for x in s {
        *x += d;
    }
}

unsafe extern "C" fn add_f64(_io: *mut IoBlock, ptr: *mut f64, len: u64, d: f64) {
    if len == 0 {
        return;
    }
    // SAFETY: valid mutable slice passed by compiled code.
    let s = unsafe { std::slice::from_raw_parts_mut(ptr, len as usize) };
    for x in s {
        *x += d;
    }
}

unsafe extern "C" fn add_i32(_io: *mut IoBlock, ptr: *mut i32, len: u64, d: i32) {
    if len == 0 {
        return;
    }
    // SAFETY: valid mutable slice passed by compiled code.
    let s = unsafe { std::slice::from_raw_parts_mut(ptr, len as usize) };
    for x in s {
        *x += d;
    }
}

unsafe extern "C" fn add_i64(_io: *mut IoBlock, ptr: *mut i64, len: u64, d: i64) {
    if len == 0 {
        return;
    }
    // SAFETY: valid mutable slice passed by compiled code.
    let s = unsafe { std::slice::from_raw_parts_mut(ptr, len as usize) };
    for x in s {
        *x += d;
    }
}

unsafe extern "C" fn add_u8(_io: *mut IoBlock, ptr: *mut u8, len: u64, d: u8) {
    if len == 0 {
        return;
    }
    // SAFETY: valid mutable slice passed by compiled code.
    let s = unsafe { std::slice::from_raw_parts_mut(ptr, len as usize) };
    for x in s {
        *x = x.wrapping_add(d);
    }
}

unsafe extern "C" fn bump_buf_i64(_io: *mut IoBlock, ptr: *mut i64, len: u64) {
    if len == 0 {
        return;
    }
    // SAFETY: valid mutable buffer slice passed by compiled code.
    let s = unsafe { std::slice::from_raw_parts_mut(ptr, len as usize) };
    for x in s {
        *x *= 2;
    }
}

unsafe extern "C" fn ret_slice_f32(
    _io: *mut IoBlock,
    out: *mut RtView,
    ptr: *const f32,
    len: u64,
    mode: i64,
) {
    // SAFETY: `out` is a valid stack slot allocated by compiled code.
    unsafe {
        *out = match mode {
            0 => RtView {
                ptr: ptr.cast_mut().cast::<u8>(),
                len,
            },
            // Empty view with null ptr is legal.
            1 => RtView::EMPTY,
            // Invalid: null ptr with nonzero len -> FAULT_INTRINSIC.
            _ => RtView {
                ptr: std::ptr::null_mut(),
                len: 3,
            },
        };
    }
}

unsafe extern "C" fn ret_slice_mut_i64(
    _io: *mut IoBlock,
    out: *mut RtView,
    ptr: *mut i64,
    len: u64,
) {
    // SAFETY: `out` is a valid stack slot allocated by compiled code.
    unsafe {
        *out = RtView {
            ptr: ptr.cast::<u8>(),
            len,
        };
    }
}

unsafe extern "C" fn ret_slice_panic(io: *mut IoBlock, out: *mut RtView) {
    // SAFETY: `io` is live and exclusive; `out` is valid.
    unsafe {
        guard(io, (), || {
            // Write an invalid view right before panicking to prove FAULT_SHIM_PANIC wins.
            *out = RtView {
                ptr: std::ptr::null_mut(),
                len: 9,
            };
            panic!("view boom");
        });
    }
}

#[test]
fn view_shims_pass_and_return_all_elem_kinds_and_check_faults() {
    let body = "\
@realtime fn sum_f32(s: Slice[f32]) -> float
@realtime fn sum_f64(s: Slice[float]) -> float
@realtime fn sum_i32(s: Slice[i32]) -> int
@realtime fn sum_i64(s: Slice[int]) -> int
@realtime fn sum_u8(s: Slice[u8]) -> int
@realtime fn add_f32(s: SliceMut[f32], d: f32)
@realtime fn add_f64(s: SliceMut[float], d: float)
@realtime fn add_i32(s: SliceMut[i32], d: i32)
@realtime fn add_i64(s: SliceMut[int], d: int)
@realtime fn add_u8(s: SliceMut[u8], d: u8)
@realtime fn bump_buf_i64(b: Buffer[int])
@realtime fn ret_slice_f32(s: Slice[f32], mode: int) -> Slice[f32]
@realtime fn ret_slice_mut_i64(s: SliceMut[int]) -> SliceMut[int]
@realtime fn ret_slice_panic() -> Slice[f32]
";
    let read_sum = |a: &CoValue, kind: ElemKind| -> f64 {
        let CoValue::Buf(b) = a else { unreachable!() };
        match kind {
            ElemKind::F32 => read_buf::<f32>(b)
                .iter()
                .map(|&x| f64::from(x))
                .fold(0.0, |a, b| a + b),
            ElemKind::F64 => read_buf::<f64>(b).iter().copied().fold(0.0, |a, b| a + b),
            ElemKind::I32 => read_buf::<i32>(b).iter().map(|&x| x as f64).sum(),
            ElemKind::I64 => read_buf::<i64>(b).iter().map(|&x| x as f64).sum(),
            ElemKind::U8 => read_buf::<u8>(b).iter().map(|&x| x as f64).sum(),
        }
    };
    let setup = Setup {
        host: Some(host_env(body)),
        impls: vec![
            (
                "sum_f32",
                Rc::new(move |_, _, a| Ok(CoValue::Float(read_sum(&a[0], ElemKind::F32)))),
            ),
            (
                "sum_f64",
                Rc::new(move |_, _, a| Ok(CoValue::Float(read_sum(&a[0], ElemKind::F64)))),
            ),
            (
                "sum_i32",
                Rc::new(move |_, _, a| Ok(CoValue::Int(read_sum(&a[0], ElemKind::I32) as i64))),
            ),
            (
                "sum_i64",
                Rc::new(move |_, _, a| Ok(CoValue::Int(read_sum(&a[0], ElemKind::I64) as i64))),
            ),
            (
                "sum_u8",
                Rc::new(move |_, _, a| Ok(CoValue::Int(read_sum(&a[0], ElemKind::U8) as i64))),
            ),
            (
                "add_f32",
                Rc::new(|_, _, a| {
                    let (CoValue::Buf(b), CoValue::F32(d)) = (&a[0], &a[1]) else {
                        unreachable!()
                    };
                    let mut v = read_buf::<f32>(b);
                    for x in &mut v {
                        *x += d;
                    }
                    write_buf(b, ElemKind::F32, &v);
                    Ok(CoValue::Unit)
                }),
            ),
            (
                "add_f64",
                Rc::new(|_, _, a| {
                    let (CoValue::Buf(b), CoValue::Float(d)) = (&a[0], &a[1]) else {
                        unreachable!()
                    };
                    let mut v = read_buf::<f64>(b);
                    for x in &mut v {
                        *x += d;
                    }
                    write_buf(b, ElemKind::F64, &v);
                    Ok(CoValue::Unit)
                }),
            ),
            (
                "add_i32",
                Rc::new(|_, _, a| {
                    let (CoValue::Buf(b), CoValue::Int(d)) = (&a[0], &a[1]) else {
                        unreachable!()
                    };
                    let mut v = read_buf::<i32>(b);
                    for x in &mut v {
                        *x += *d as i32;
                    }
                    write_buf(b, ElemKind::I32, &v);
                    Ok(CoValue::Unit)
                }),
            ),
            (
                "add_i64",
                Rc::new(|_, _, a| {
                    let (CoValue::Buf(b), CoValue::Int(d)) = (&a[0], &a[1]) else {
                        unreachable!()
                    };
                    let mut v = read_buf::<i64>(b);
                    for x in &mut v {
                        *x += d;
                    }
                    write_buf(b, ElemKind::I64, &v);
                    Ok(CoValue::Unit)
                }),
            ),
            (
                "add_u8",
                Rc::new(|_, _, a| {
                    let (CoValue::Buf(b), CoValue::Int(d)) = (&a[0], &a[1]) else {
                        unreachable!()
                    };
                    let mut v = read_buf::<u8>(b);
                    for x in &mut v {
                        *x = x.wrapping_add(*d as u8);
                    }
                    write_buf(b, ElemKind::U8, &v);
                    Ok(CoValue::Unit)
                }),
            ),
            (
                "bump_buf_i64",
                Rc::new(|_, _, a| {
                    let CoValue::Buf(b) = &a[0] else {
                        unreachable!()
                    };
                    let mut v = read_buf::<i64>(b);
                    for x in &mut v {
                        *x *= 2;
                    }
                    write_buf(b, ElemKind::I64, &v);
                    Ok(CoValue::Unit)
                }),
            ),
            (
                "ret_slice_f32",
                Rc::new(|_, _, a| {
                    let CoValue::Int(mode) = a[1] else {
                        unreachable!()
                    };
                    match mode {
                        0 => Ok(a[0].clone()),
                        1 => Ok(CoValue::Buf(
                            BufObj::from_bytes(ElemKind::F32, &[]).unwrap(),
                        )),
                        _ => Err(HostFault::Panic("null view".into())),
                    }
                }),
            ),
            ("ret_slice_mut_i64", Rc::new(|_, _, a| Ok(a[0].clone()))),
            (
                "ret_slice_panic",
                Rc::new(|_, _, _| Err(HostFault::Panic("view boom".into()))),
            ),
        ],
        shims: vec![
            (
                "sum_f32",
                shim(sum_f32 as *const (), &[ShimTy::SliceF32], ShimTy::Float),
            ),
            (
                "sum_f64",
                shim(sum_f64 as *const (), &[ShimTy::SliceF64], ShimTy::Float),
            ),
            (
                "sum_i32",
                shim(sum_i32 as *const (), &[ShimTy::SliceI32], ShimTy::Int),
            ),
            (
                "sum_i64",
                shim(sum_i64 as *const (), &[ShimTy::SliceI64], ShimTy::Int),
            ),
            (
                "sum_u8",
                shim(sum_u8 as *const (), &[ShimTy::SliceU8], ShimTy::Int),
            ),
            (
                "add_f32",
                shim(
                    add_f32 as *const (),
                    &[ShimTy::SliceMutF32, ShimTy::F32],
                    ShimTy::Unit,
                ),
            ),
            (
                "add_f64",
                shim(
                    add_f64 as *const (),
                    &[ShimTy::SliceMutF64, ShimTy::Float],
                    ShimTy::Unit,
                ),
            ),
            (
                "add_i32",
                shim(
                    add_i32 as *const (),
                    &[ShimTy::SliceMutI32, ShimTy::I32],
                    ShimTy::Unit,
                ),
            ),
            (
                "add_i64",
                shim(
                    add_i64 as *const (),
                    &[ShimTy::SliceMutI64, ShimTy::Int],
                    ShimTy::Unit,
                ),
            ),
            (
                "add_u8",
                shim(
                    add_u8 as *const (),
                    &[ShimTy::SliceMutU8, ShimTy::U8],
                    ShimTy::Unit,
                ),
            ),
            (
                "bump_buf_i64",
                shim(
                    bump_buf_i64 as *const (),
                    &[ShimTy::SliceMutI64],
                    ShimTy::Unit,
                ),
            ),
            (
                "ret_slice_f32",
                shim(
                    ret_slice_f32 as *const (),
                    &[ShimTy::SliceF32, ShimTy::Int],
                    ShimTy::SliceF32,
                ),
            ),
            (
                "ret_slice_mut_i64",
                shim(
                    ret_slice_mut_i64 as *const (),
                    &[ShimTy::SliceMutI64],
                    ShimTy::SliceMutI64,
                ),
            ),
            (
                "ret_slice_panic",
                shim(ret_slice_panic as *const (), &[], ShimTy::SliceF32),
            ),
        ],
        ..Setup::default()
    };
    let src = "\
@realtime fn f_sum_f32(s: Slice[f32]) -> float => sum_f32(s)
@realtime fn f_sum_f64(s: Slice[float]) -> float => sum_f64(s)
@realtime fn f_sum_i32(s: Slice[i32]) -> int => sum_i32(s)
@realtime fn f_sum_i64(s: Slice[int]) -> int => sum_i64(s)
@realtime fn f_sum_u8(s: Slice[u8]) -> int => sum_u8(s)
@realtime fn f_add_f32(b: Buffer[f32], d: f32) -> float { add_f32(b, d); return sum_f32(b) }
@realtime fn f_add_f64(b: Buffer[float], d: float) -> float { add_f64(b, d); return sum_f64(b) }
@realtime fn f_add_i32(b: Buffer[i32], d: i32) -> int { add_i32(b, d); return sum_i32(b) }
@realtime fn f_add_i64(b: Buffer[int], d: int) -> int { add_i64(b, d); return sum_i64(b) }
@realtime fn f_add_u8(b: Buffer[u8], d: u8) -> int { add_u8(b, d); return sum_u8(b) }
@realtime fn f_bump_buf(b: Buffer[int]) -> int { bump_buf_i64(b); return b[0] }
@realtime fn f_ret_slice(s: Slice[f32], mode: int) -> int {
    let v = ret_slice_f32(s, mode)
    if v.len() > 0 { return int(v[0]) }
    return 0
}
@realtime fn f_ret_mut(s: SliceMut[int]) -> int {
    let v = ret_slice_mut_i64(s)
    v[0] = v[0] + 10
    return v[0]
}
@realtime fn f_ret_panic() -> int {
    let v = ret_slice_panic()
    return v.len()
}
";
    let mut h = Harness::build(
        &setup,
        src,
        &[
            "f_sum_f32",
            "f_sum_f64",
            "f_sum_i32",
            "f_sum_i64",
            "f_sum_u8",
            "f_add_f32",
            "f_add_f64",
            "f_add_i32",
            "f_add_i64",
            "f_add_u8",
            "f_bump_buf",
            "f_ret_slice",
            "f_ret_mut",
            "f_ret_panic",
        ],
    )
    .unwrap_or_else(|e| panic!("{e}"));

    assert_eq!(
        h.check(
            "f_sum_f32",
            &[Arg::Buf(buf_of(ElemKind::F32, &[1.5f32, 2.5]))]
        ),
        Outcome::Float(4.0f64.to_bits())
    );
    assert_eq!(
        h.check("f_sum_f32", &[Arg::Buf(buf_of::<f32>(ElemKind::F32, &[]))]),
        Outcome::Float(0.0f64.to_bits())
    );
    assert_eq!(
        h.check(
            "f_sum_f64",
            &[Arg::Buf(buf_of(ElemKind::F64, &[2.0f64, 3.5]))]
        ),
        Outcome::Float(5.5f64.to_bits())
    );
    assert_eq!(
        h.check(
            "f_sum_i32",
            &[Arg::Buf(buf_of(ElemKind::I32, &[-3i32, 10]))]
        ),
        Outcome::Int(7)
    );
    assert_eq!(
        h.check(
            "f_sum_i64",
            &[Arg::Buf(buf_of(ElemKind::I64, &[10i64, -4]))]
        ),
        Outcome::Int(6)
    );
    assert_eq!(
        h.check("f_sum_u8", &[Arg::Buf(buf_of(ElemKind::U8, &[1u8, 255]))]),
        Outcome::Int(256)
    );

    let b = buf_of(ElemKind::F32, &[1.0f32, 2.0]);
    let (out, io) = h.run_compiled("f_add_f32", &[Arg::Buf(Rc::clone(&b)), Arg::F32(0.5)]);
    assert_eq!(
        (out, io.fault.code),
        (Outcome::Float(4.0f64.to_bits()), FAULT_NONE)
    );
    assert_eq!(read_buf::<f32>(&b), vec![1.5, 2.5]);

    let b = buf_of(ElemKind::F64, &[1.0f64, 2.0]);
    let (out, io) = h.run_compiled("f_add_f64", &[Arg::Buf(Rc::clone(&b)), Arg::Float(1.5)]);
    assert_eq!(
        (out, io.fault.code),
        (Outcome::Float(6.0f64.to_bits()), FAULT_NONE)
    );

    let b = buf_of(ElemKind::I32, &[10i32, -5]);
    let (out, io) = h.run_compiled("f_add_i32", &[Arg::Buf(Rc::clone(&b)), Arg::Int(-2)]);
    assert_eq!((out, io.fault.code), (Outcome::Int(1), FAULT_NONE));

    let b = buf_of(ElemKind::I64, &[10i64, 20]);
    let (out, io) = h.run_compiled("f_add_i64", &[Arg::Buf(Rc::clone(&b)), Arg::Int(5)]);
    assert_eq!((out, io.fault.code), (Outcome::Int(40), FAULT_NONE));

    let b = buf_of(ElemKind::U8, &[254u8, 1]);
    let (out, io) = h.run_compiled("f_add_u8", &[Arg::Buf(Rc::clone(&b)), Arg::Int(3)]);
    assert_eq!((out, io.fault.code), (Outcome::Int(5), FAULT_NONE));

    let b = buf_of(ElemKind::I64, &[7i64, 8]);
    let (out, io) = h.run_compiled("f_bump_buf", &[Arg::Buf(Rc::clone(&b))]);
    assert_eq!((out, io.fault.code), (Outcome::Int(14), FAULT_NONE));

    // Mutable host view passed as SliceMut succeeds and writes through.
    let mut view_data = [1i64, 2, 3];
    let (out, io) = h.run_compiled(
        "f_ret_mut",
        &[Arg::View(view_data.as_mut_ptr().cast::<u8>(), 3)],
    );
    assert_eq!((out, io.fault.code), (Outcome::Int(11), FAULT_NONE));
    assert_eq!(view_data[0], 11);
    let src_mut = buf_of(ElemKind::I64, &[5i64, 6]);
    let (out, io) = h.run_compiled("f_ret_mut", &[Arg::Buf(Rc::clone(&src_mut))]);
    assert_eq!((out, io.fault.code), (Outcome::Int(15), FAULT_NONE));
    assert_eq!(read_buf::<i64>(&src_mut)[0], 15);

    // Returned Slice: valid, empty (null ptr, len 0), invalid (null ptr, nonzero len).
    let sf = buf_of(ElemKind::F32, &[9.0f32, 1.0]);
    assert_eq!(
        h.check("f_ret_slice", &[Arg::Buf(Rc::clone(&sf)), Arg::Int(0)]),
        Outcome::Int(9)
    );
    assert_eq!(
        h.check("f_ret_slice", &[Arg::Buf(Rc::clone(&sf)), Arg::Int(1)]),
        Outcome::Int(0)
    );
    let (out, io) = h.run_compiled("f_ret_slice", &[Arg::Buf(sf), Arg::Int(2)]);
    assert!(matches!(out, Outcome::Fault(f) if f.code == FAULT_INTRINSIC));
    assert_eq!(io.fault.code, FAULT_INTRINSIC);

    // Panicking view-returning shim reports FAULT_SHIM_PANIC, NOT FAULT_INTRINSIC.
    let (out, io) = h.run_compiled("f_ret_panic", &[]);
    assert!(matches!(out, Outcome::Fault(f) if f.code == FAULT_SHIM_PANIC));
    assert_eq!(io.fault.code, FAULT_SHIM_PANIC);
}

#[test]
fn frozen_slice_passed_to_slicemut_shim_faults_frozen_write() {
    static CALLED: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn touch_f32(_io: *mut IoBlock, _ptr: *mut f32, _len: u64) {
        CALLED.fetch_add(1, Ordering::Relaxed);
    }

    let body = "@realtime fn touch(s: SliceMut[f32])\n";
    let setup = Setup {
        host: Some(host_env(body)),
        impls: vec![("touch", Rc::new(|_, _, _| Ok(CoValue::Unit)))],
        shims: vec![(
            "touch",
            shim(touch_f32 as *const (), &[ShimTy::SliceMutF32], ShimTy::Unit),
        )],
        ..Setup::default()
    };
    let src = "@realtime fn f(b: Buffer[f32]) { touch(b) }\n";
    let h = Harness::build(&setup, src, &["f"]).unwrap_or_else(|e| panic!("{e}"));

    let before = CALLED.load(Ordering::Relaxed);
    let unfrozen = buf_of(ElemKind::F32, &[1.0f32, 2.0]);
    let (_, io) = h.run_compiled("f", &[Arg::Buf(unfrozen)]);
    assert_eq!(io.fault.code, FAULT_NONE);
    let after_ok = CALLED.load(Ordering::Relaxed);
    assert_eq!(after_ok, before + 1);

    let frozen = buf_of(ElemKind::F32, &[1.0f32, 2.0]);
    colibri_core::heap::freeze_deep(&CoValue::Buf(Rc::clone(&frozen)));
    let (out, io) = h.run_compiled("f", &[Arg::Buf(Rc::clone(&frozen))]);
    assert!(matches!(out, Outcome::Fault(f) if f.code == FAULT_FROZEN_WRITE));
    assert_eq!(io.fault.code, FAULT_FROZEN_WRITE);
    assert_eq!(CALLED.load(Ordering::Relaxed), after_ok);
}

// ---- 3. `Value::Sync` handles as params and return values ----

unsafe extern "C" fn atom_inc_i(_io: *mut IoBlock, h: RtAtomicInt, by: i64) -> i64 {
    // SAFETY: `h.0` points to a live `AtomicCell` passed by compiled code.
    let cell = unsafe { &*(h.0.cast::<AtomicCell>()) };
    cell.bits.fetch_add(by as u64, Ordering::AcqRel) as i64 + by
}

unsafe extern "C" fn atom_read_b(_io: *mut IoBlock, h: RtAtomicBool) -> bool {
    // SAFETY: `h.0` points to a live `AtomicCell`.
    let cell = unsafe { &*(h.0.cast::<AtomicCell>()) };
    cell.bits.load(Ordering::Acquire) != 0
}

unsafe extern "C" fn atom_read_f(_io: *mut IoBlock, h: RtAtomicFloat) -> f64 {
    // SAFETY: `h.0` points to a live `AtomicCell`.
    let cell = unsafe { &*(h.0.cast::<AtomicCell>()) };
    f64::from_bits(cell.bits.load(Ordering::Acquire))
}

unsafe extern "C" fn params_get_0(_io: *mut IoBlock, h: RtParamValues) -> f64 {
    // SAFETY: `h.0` points to a live `AtomicArray`.
    let arr = unsafe { &*(h.0.cast::<AtomicArray>()) };
    arr.get(0).unwrap_or(0.0)
}

unsafe extern "C" fn ring_len_shim(_io: *mut IoBlock, h: RtRing) -> i64 {
    // SAFETY: `h.0` points to a live `RingBuf`.
    let ring = unsafe { &*(h.0.cast::<RingBuf>()) };
    ring.len() as i64
}

unsafe extern "C" fn slot_len_shim(_io: *mut IoBlock, h: RtSlot<f32>) -> i64 {
    // SAFETY: `h.0` points to a live `SlotBuf`.
    let slot = unsafe { &*(h.0.cast::<SlotBuf>()) };
    // SAFETY: called exclusively outside `latch`.
    unsafe { slot.current_raw().1 as i64 }
}

unsafe extern "C" fn ret_atom_i(_io: *mut IoBlock, h: RtAtomicInt, null_it: bool) -> RtAtomicInt {
    if null_it {
        RtAtomicInt(std::ptr::null())
    } else {
        h
    }
}

unsafe extern "C" fn ret_atom_panic(io: *mut IoBlock, _h: RtAtomicInt) -> RtAtomicInt {
    // SAFETY: `io` is live and exclusive.
    unsafe { guard(io, RtAtomicInt(std::ptr::null()), || panic!("sync boom")) }
}

unsafe extern "C" fn ret_params(_io: *mut IoBlock, h: RtParamValues) -> RtParamValues {
    h
}

unsafe extern "C" fn ret_ring(_io: *mut IoBlock, h: RtRing) -> RtRing {
    h
}

unsafe extern "C" fn ret_slot_f32(_io: *mut IoBlock, h: RtSlot<f32>) -> RtSlot<f32> {
    h
}

#[test]
fn sync_handle_shims_pass_and_return_payload_pointers() {
    let body = "\
@realtime fn atom_inc_i(a: Atomic[int], by: int) -> int
@realtime fn atom_read_b(a: Atomic[bool]) -> bool
@realtime fn atom_read_f(a: Atomic[float]) -> float
@realtime fn params_get_0(p: ParamValues) -> float
@realtime fn ring_len_shim(r: Ring[int]) -> int
@realtime fn slot_len_shim(s: BufferSlot[f32]) -> int
@realtime fn ret_atom_i(a: Atomic[int], null_it: bool) -> Atomic[int]
@realtime fn ret_atom_panic(a: Atomic[int]) -> Atomic[int]
@realtime fn ret_params(p: ParamValues) -> ParamValues
@realtime fn ret_ring(r: Ring[int]) -> Ring[int]
@realtime fn ret_slot_f32(s: BufferSlot[f32]) -> BufferSlot[f32]
";
    let setup = Setup {
        host: Some(host_env(body)),
        impls: vec![
            (
                "atom_inc_i",
                Rc::new(|_, _, a| {
                    let (CoValue::Sync(h), CoValue::Int(by)) = (&a[0], &a[1]) else {
                        unreachable!()
                    };
                    let old =
                        h.cell_arc()
                            .unwrap()
                            .bits
                            .fetch_add(*by as u64, Ordering::AcqRel) as i64;
                    Ok(CoValue::Int(old + by))
                }),
            ),
            (
                "atom_read_b",
                Rc::new(|_, _, a| {
                    let CoValue::Sync(h) = &a[0] else {
                        unreachable!()
                    };
                    Ok(CoValue::Bool(
                        h.cell_arc().unwrap().bits.load(Ordering::Acquire) != 0,
                    ))
                }),
            ),
            (
                "atom_read_f",
                Rc::new(|_, _, a| {
                    let CoValue::Sync(h) = &a[0] else {
                        unreachable!()
                    };
                    Ok(CoValue::Float(f64::from_bits(
                        h.cell_arc().unwrap().bits.load(Ordering::Acquire),
                    )))
                }),
            ),
            (
                "params_get_0",
                Rc::new(|_, _, a| {
                    let CoValue::Sync(h) = &a[0] else {
                        unreachable!()
                    };
                    Ok(CoValue::Float(h.array_arc().unwrap().get(0).unwrap_or(0.0)))
                }),
            ),
            (
                "ring_len_shim",
                Rc::new(|_, _, a| {
                    let CoValue::Sync(h) = &a[0] else {
                        unreachable!()
                    };
                    Ok(CoValue::Int(h.ring_arc().unwrap().len() as i64))
                }),
            ),
            (
                "slot_len_shim",
                Rc::new(|_, _, a| {
                    let CoValue::Sync(h) = &a[0] else {
                        unreachable!()
                    };
                    Ok(CoValue::Int(
                        h.slot_arc()
                            .unwrap()
                            .current_shared()
                            .unwrap()
                            .map_or(0, |b| b.len()) as i64,
                    ))
                }),
            ),
            ("ret_atom_i", Rc::new(|_, _, a| Ok(a[0].clone()))),
            (
                "ret_atom_panic",
                Rc::new(|_, _, _| Err(HostFault::Panic("sync boom".into()))),
            ),
            ("ret_params", Rc::new(|_, _, a| Ok(a[0].clone()))),
            ("ret_ring", Rc::new(|_, _, a| Ok(a[0].clone()))),
            ("ret_slot_f32", Rc::new(|_, _, a| Ok(a[0].clone()))),
        ],
        shims: vec![
            (
                "atom_inc_i",
                shim(
                    atom_inc_i as *const (),
                    &[ShimTy::AtomicInt, ShimTy::Int],
                    ShimTy::Int,
                ),
            ),
            (
                "atom_read_b",
                shim(
                    atom_read_b as *const (),
                    &[ShimTy::AtomicBool],
                    ShimTy::Bool,
                ),
            ),
            (
                "atom_read_f",
                shim(
                    atom_read_f as *const (),
                    &[ShimTy::AtomicFloat],
                    ShimTy::Float,
                ),
            ),
            (
                "params_get_0",
                shim(
                    params_get_0 as *const (),
                    &[ShimTy::ParamValues],
                    ShimTy::Float,
                ),
            ),
            (
                "ring_len_shim",
                shim(ring_len_shim as *const (), &[ShimTy::Ring], ShimTy::Int),
            ),
            (
                "slot_len_shim",
                shim(slot_len_shim as *const (), &[ShimTy::SlotF32], ShimTy::Int),
            ),
            (
                "ret_atom_i",
                shim(
                    ret_atom_i as *const (),
                    &[ShimTy::AtomicInt, ShimTy::Bool],
                    ShimTy::AtomicInt,
                ),
            ),
            (
                "ret_atom_panic",
                shim(
                    ret_atom_panic as *const (),
                    &[ShimTy::AtomicInt],
                    ShimTy::AtomicInt,
                ),
            ),
            (
                "ret_params",
                shim(
                    ret_params as *const (),
                    &[ShimTy::ParamValues],
                    ShimTy::ParamValues,
                ),
            ),
            (
                "ret_ring",
                shim(ret_ring as *const (), &[ShimTy::Ring], ShimTy::Ring),
            ),
            (
                "ret_slot_f32",
                shim(
                    ret_slot_f32 as *const (),
                    &[ShimTy::SlotF32],
                    ShimTy::SlotF32,
                ),
            ),
        ],
        ..Setup::default()
    };
    let src = "\
@realtime fn f_atom_i(a: Atomic[int], by: int) -> int => atom_inc_i(a, by)
@realtime fn f_atom_b(a: Atomic[bool]) -> bool => atom_read_b(a)
@realtime fn f_atom_f(a: Atomic[float]) -> float => atom_read_f(a)
@realtime fn f_params(p: ParamValues) -> float => params_get_0(p)
@realtime fn f_ring(r: Ring[int]) -> int => ring_len_shim(r)
@realtime fn f_slot(s: BufferSlot[f32]) -> int => slot_len_shim(s)
@realtime fn f_ret_atom(a: Atomic[int], null_it: bool) -> int => ret_atom_i(a, null_it).load()
@realtime fn f_ret_atom_panic(a: Atomic[int]) -> int => ret_atom_panic(a).load()
@realtime fn f_ret_params(p: ParamValues) -> float => ret_params(p).get(0)
@realtime fn f_ret_ring(r: Ring[int]) -> int {
    let r2 = ret_ring(r)
    if r2.try_push_from(77) { return r2.try_pop_or(-1) }
    return -2
}
@realtime fn f_ret_slot(s: BufferSlot[f32]) -> float {
    let s2 = ret_slot_f32(s)
    return float(s2.current()[0])
}
";
    let mut h = Harness::build(
        &setup,
        src,
        &[
            "f_atom_i",
            "f_atom_b",
            "f_atom_f",
            "f_params",
            "f_ring",
            "f_slot",
            "f_ret_atom",
            "f_ret_atom_panic",
            "f_ret_params",
            "f_ret_ring",
            "f_ret_slot",
        ],
    )
    .unwrap_or_else(|e| panic!("{e}"));

    let ai = SyncHandle::atomic(KIND_INT, AtomicCell::new(10)).unwrap();
    let (out, io) = h.run_compiled(
        "f_atom_i",
        &[Arg::Ref(CoValue::Sync(Rc::clone(&ai))), Arg::Int(5)],
    );
    assert_eq!((out, io.fault.code), (Outcome::Int(15), FAULT_NONE));
    assert_eq!(ai.cell_arc().unwrap().bits.load(Ordering::Acquire), 15);
    assert_eq!(
        h.check(
            "f_ret_atom",
            &[Arg::Ref(CoValue::Sync(Rc::clone(&ai))), Arg::Bool(false)]
        ),
        Outcome::Int(15)
    );
    let (out, io) = h.run_compiled(
        "f_ret_atom",
        &[Arg::Ref(CoValue::Sync(Rc::clone(&ai))), Arg::Bool(true)],
    );
    assert!(matches!(out, Outcome::Fault(f) if f.code == FAULT_INTRINSIC));
    assert_eq!(io.fault.code, FAULT_INTRINSIC);
    let (out, io) = h.run_compiled("f_ret_atom_panic", &[Arg::Ref(CoValue::Sync(ai))]);
    assert!(matches!(out, Outcome::Fault(f) if f.code == FAULT_SHIM_PANIC));
    assert_eq!(io.fault.code, FAULT_SHIM_PANIC);

    let ab = SyncHandle::atomic(KIND_BOOL, AtomicCell::new(1)).unwrap();
    assert_eq!(
        h.check("f_atom_b", &[Arg::Ref(CoValue::Sync(ab))]),
        Outcome::Bool(true)
    );
    let af = SyncHandle::atomic(KIND_FLOAT, AtomicCell::new(2.25f64.to_bits())).unwrap();
    assert_eq!(
        h.check("f_atom_f", &[Arg::Ref(CoValue::Sync(af))]),
        Outcome::Float(2.25f64.to_bits())
    );

    let pv = SyncHandle::params(AtomicArray::from_values(&[3.5, 4.5]));
    assert_eq!(
        h.check("f_params", &[Arg::Ref(CoValue::Sync(Rc::clone(&pv)))]),
        Outcome::Float(3.5f64.to_bits())
    );
    assert_eq!(
        h.check("f_ret_params", &[Arg::Ref(CoValue::Sync(pv))]),
        Outcome::Float(3.5f64.to_bits())
    );

    let ring = SyncHandle::ring(RingBuf::new(4, RingShape::scalar(KIND_INT).unwrap()).unwrap());
    assert_eq!(
        h.check("f_ring", &[Arg::Ref(CoValue::Sync(Rc::clone(&ring)))]),
        Outcome::Int(0)
    );
    assert_eq!(
        h.check("f_ret_ring", &[Arg::Ref(CoValue::Sync(ring))]),
        Outcome::Int(77)
    );

    let slot_buf = SlotBuf::new(ElemKind::F32);
    let vals = [6.5f32, 7.5f32];
    // SAFETY: `vals` is a plain slice of `f32` values.
    let bytes = unsafe {
        std::slice::from_raw_parts(vals.as_ptr().cast::<u8>(), std::mem::size_of_val(&vals))
    };
    slot_buf
        .publish(Published::from_bytes(ElemKind::F32, bytes).unwrap())
        .unwrap();
    slot_buf.latch().unwrap();
    let slot = SyncHandle::slot(slot_buf);
    assert_eq!(
        h.check("f_slot", &[Arg::Ref(CoValue::Sync(Rc::clone(&slot)))]),
        Outcome::Int(2)
    );
    assert_eq!(
        h.check("f_ret_slot", &[Arg::Ref(CoValue::Sync(slot))]),
        Outcome::Float(6.5f64.to_bits())
    );
}

// ---- 4. `@io` class method shim with extended types ----

unsafe extern "C" fn io_scale_and_store(
    _io: *mut IoBlock,
    ptr: *const f32,
    len: u64,
    gain: f32,
    dst: RtAtomicInt,
) -> i8 {
    let mut sum = 0.0f32;
    if len > 0 {
        // SAFETY: valid slice from compiled code.
        let s = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
        for &x in s {
            sum += x * gain;
        }
    }
    // SAFETY: `dst.0` points to a live `AtomicCell`.
    let cell = unsafe { &*(dst.0.cast::<AtomicCell>()) };
    cell.bits.store((sum as i64) as u64, Ordering::Release);
    (sum as i64) as i8
}

#[test]
fn io_class_method_shim_skips_receiver_and_handles_extended_types() {
    let body = "\
@io @host class Io {}
impl Io {
    @realtime fn scale_store(self, s: Slice[f32], gain: f32, dst: Atomic[int]) -> i8
}
";
    let setup = Setup {
        host: Some(host_env(body)),
        impls: vec![(
            "Io.scale_store",
            Rc::new(|_, _, a| {
                let (CoValue::Buf(b), CoValue::F32(gain), CoValue::Sync(h)) = (&a[1], &a[2], &a[3])
                else {
                    unreachable!()
                };
                let sum: f32 = read_buf::<f32>(b).iter().map(|&x| x * gain).sum();
                h.cell_arc()
                    .unwrap()
                    .bits
                    .store((sum as i64) as u64, Ordering::Release);
                Ok(CoValue::Int((sum as i64 as i8) as i64))
            }),
        )],
        shims: vec![(
            "scale_store",
            shim(
                io_scale_and_store as *const (),
                &[ShimTy::SliceF32, ShimTy::F32, ShimTy::AtomicInt],
                ShimTy::I8,
            ),
        )],
        ..Setup::default()
    };
    let src = "\
@realtime fn f(io: Io, s: Slice[f32], gain: f32, dst: Atomic[int]) -> int => int(io.scale_store(s, gain, dst))
";
    let h = Harness::build(&setup, src, &["f"]).unwrap_or_else(|e| panic!("{e}"));
    let io_val = CoValue::Host(Rc::new(HostRef {
        ty: colibri_check::types::TypeId(0),
        index: 0,
        generation: 0,
    }));
    let buf = buf_of(ElemKind::F32, &[-4.0f32, -3.0]);
    let atom = SyncHandle::atomic(KIND_INT, AtomicCell::new(0)).unwrap();
    let (out, blk) = h.run_compiled(
        "f",
        &[
            Arg::Io(io_val),
            Arg::Buf(buf),
            Arg::F32(2.0),
            Arg::Ref(CoValue::Sync(Rc::clone(&atom))),
        ],
    );
    assert_eq!((out, blk.fault.code), (Outcome::Int(-14), FAULT_NONE));
    assert_eq!(
        atom.cell_arc().unwrap().bits.load(Ordering::Acquire) as i64,
        -14
    );

    // Confirm the emitted object record preserves the extended shim signature and rejects mismatches.
    for target in Target::ALL {
        let e = super::tests_obj::emit(&h, target, &["f"], Exports::Hidden);
        let file = object::File::parse(&*e.bytes).unwrap();
        let blob = super::tests_obj::blob_of(&file);
        let view = ObjectView::parse(&blob).expect("parse object record");
        let right = |name: &str| {
            (name == "host.Io.scale_store").then_some(shim(
                io_scale_and_store as *const (),
                &[ShimTy::SliceF32, ShimTy::F32, ShimTy::AtomicInt],
                ShimTy::I8,
            ))
        };
        assert!(
            RtTableBuilder::new()
                .with_object_shims(&view, &right)
                .is_ok(),
            "{target:?}"
        );
        let wrong = |name: &str| {
            (name == "host.Io.scale_store").then_some(shim(
                io_scale_and_store as *const (),
                &[ShimTy::SliceF32, ShimTy::F32, ShimTy::AtomicInt],
                ShimTy::U8,
            ))
        };
        assert!(
            matches!(
                RtTableBuilder::new().with_object_shims(&view, &wrong),
                Err(TableError::Signature { .. })
            ),
            "{target:?}"
        );
    }
}
