//! The run-time side of the [`RtTable`](crate::RtTable) (feature `rt`, real-time design 7.4.5 and
//! 7.4.7): the wrappers compiled code calls through the table, the guard that every shim runs its
//! body in, and the builder that fills a table.
//!
//! * Every math wrapper is the function of the `libm` crate of the same name, never the
//!   platform's, so the interpreter (`colibri_core::num::math`) and compiled code give the same
//!   bits on every OS. None of them can panic (they are `libm` functions, comparisons and
//!   arithmetic on `f64`, and a loop that tests its divisor).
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

use crate::{FAULT_OVERFLOW, FAULT_SHIM_PANIC, IoBlock, RtShim, RtTable, ShimTy, slot};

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
        }
    }
}

impl std::error::Error for TableError {}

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

/// Fills the slots of a table. Slots nobody sets stay null: the object records which slots it
/// uses, and `activate` refuses a table that has a null one (row 12).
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
        let b: [(u32, extern "C" fn(f64, f64) -> f64); 6] = [
            (slot::ATAN2, rt_atan2),
            (slot::POW, rt_pow),
            (slot::HYPOT, rt_hypot),
            (slot::FMIN, rt_fmin),
            (slot::FMAX, rt_fmax),
            (slot::LOG, rt_log),
        ];
        for (s, f) in b {
            self.fns[s as usize] = f as *const ();
        }
        self.fns[slot::GCD as usize] =
            rt_gcd as unsafe extern "C" fn(*mut IoBlock, i64, i64) -> i64 as *const ();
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
    use crate::{FAULT_NONE, FAULT_OVERFLOW, FAULT_SHIM_PANIC};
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
        // The ranges of later rows are empty, and so is the shim that was not set.
        for n in [slot::BUFFER, slot::SYNC, slot::TSAN, slot::HOST] {
            assert!(t.get(n).is_null(), "{n}");
        }
        assert_eq!(t.get(slot::HOST + 1), s.ptr);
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
}
