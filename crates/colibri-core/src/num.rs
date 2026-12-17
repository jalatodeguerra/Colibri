//! Numeric semantics of every width (DESIGN §5.1; ARCHITECTURE §6).
//!
//! Integers are `Value::Int(i64)` for every type but `u64`, which is `Value::U64(u64)`. The
//! operator tells the width, so each operation widens its operands to `i128`, computes
//! exactly, and checks the result against the type's range: that is the whole of "overflow
//! traps in every mode". Functions return the text of the panic on failure.

use colibri_check::hir::{ArithOp, BitOp, MathFn, Num, NumMethod};
use colibri_check::types::IntTy;

use crate::show::{show_f32, show_float};
use crate::value::Value;

/// A numeric failure: the panic message.
pub type Trap = String;

/// The integer in `v` (of any integer type), exactly.
#[doc(hidden)]
#[inline]
pub fn int_of(v: &Value) -> Option<i128> {
    match v {
        Value::Int(i) => Some(i128::from(*i)),
        Value::U64(u) => Some(i128::from(*u)),
        _ => None,
    }
}

/// The value of integer type `ty` that is `v`; `v` must be in range.
#[inline]
pub fn make_int(ty: IntTy, v: i128) -> Value {
    debug_assert!(ty.fits(v));
    if ty == IntTy::U64 {
        Value::U64(v as u64)
    } else {
        Value::Int(v as i64)
    }
}

/// `v` as a value of `ty`, or the overflow trap.
#[inline]
fn checked(ty: IntTy, v: Option<i128>) -> Result<i128, Trap> {
    match v {
        Some(v) if ty.fits(v) => Ok(v),
        _ => Err("integer overflow".to_string()),
    }
}

/// `v` reduced to `ty` by wrapping around (two's complement).
#[inline]
fn wrap(ty: IntTy, v: i128) -> i128 {
    let bits = ty.bits();
    let unsigned = ((v as u128) & ((1u128 << bits) - 1)) as i128;
    if ty.is_signed() && unsigned >= 1i128 << (bits - 1) {
        unsigned - (1i128 << bits)
    } else {
        unsigned
    }
}

/// `a op b` on integers of type `ty`: traps on overflow and on division by zero; `/`
/// truncates toward zero and `%` takes the sign of the dividend.
#[inline]
pub fn int_arith(op: ArithOp, ty: IntTy, a: i128, b: i128) -> Result<i128, Trap> {
    match op {
        ArithOp::Add => checked(ty, a.checked_add(b)),
        ArithOp::Sub => checked(ty, a.checked_sub(b)),
        ArithOp::Mul => checked(ty, a.checked_mul(b)),
        ArithOp::Div if b == 0 => Err("division by zero".to_string()),
        ArithOp::Div => checked(ty, a.checked_div(b)),
        ArithOp::Rem if b == 0 => Err("modulo by zero".to_string()),
        // `MIN % -1` is mathematically 0 but traps, like `MIN / -1`.
        ArithOp::Rem if a == ty.min() && b == -1 => Err("integer overflow".to_string()),
        ArithOp::Rem => checked(ty, a.checked_rem(b)),
    }
}

/// `-a` on an integer of type `ty`.
#[inline]
pub(crate) fn int_neg(ty: IntTy, a: i128) -> Result<i128, Trap> {
    checked(ty, a.checked_neg())
}

/// `~a` on an integer of type `ty`.
#[inline]
pub(crate) fn int_not(ty: IntTy, a: i128) -> i128 {
    wrap(ty, !a)
}

/// `a op b` for the bitwise operators on integers of type `ty`. A shift count outside
/// `0..bits` traps; bits shifted out of `<<` are lost without a trap (a shift is a bit
/// operation, not arithmetic), and `>>` is arithmetic on signed types, logical on unsigned.
pub(crate) fn int_bit(op: BitOp, ty: IntTy, a: i128, b: i128) -> Result<i128, Trap> {
    Ok(match op {
        BitOp::And => a & b,
        BitOp::Or => a | b,
        BitOp::Xor => a ^ b,
        BitOp::Shl | BitOp::Shr => {
            if b < 0 || b >= i128::from(ty.bits()) {
                return Err(format!("shift by {b} is out of range for `{}`", ty.name()));
            }
            if op == BitOp::Shl {
                wrap(ty, a << b)
            } else {
                a >> b
            }
        }
    })
}

/// `a op b` on `f64`s (IEEE). (Public so that the ahead-of-time compiler folds a constant
/// expression with the interpreter's own operation.)
#[doc(hidden)]
#[inline]
pub fn float_arith(op: ArithOp, a: f64, b: f64) -> f64 {
    match op {
        ArithOp::Add => a + b,
        ArithOp::Sub => a - b,
        ArithOp::Mul => a * b,
        ArithOp::Div => a / b,
        // The `libm` crate's `fmod`, not the platform's (Rust's `%` calls the C library's, whose
        // NaN results differ: on Windows `inf % nan` has the sign bit set), so that every platform,
        // and code compiled ahead of time (the table's `fmod` is this one), gives the same bits.
        ArithOp::Rem => libm::fmod(a, b),
    }
}

/// `a op b` on `f32`s: computed in single precision, so every result is rounded to `f32`.
#[inline]
pub(crate) fn f32_arith(op: ArithOp, a: f32, b: f32) -> f32 {
    match op {
        ArithOp::Add => a + b,
        ArithOp::Sub => a - b,
        ArithOp::Mul => a * b,
        ArithOp::Div => a / b,
        // `fmod` of the promoted pair (exact, so the remainder fits an `f32`), demoted: what code
        // compiled ahead of time computes, bit for bit, NaNs included (see `float_arith`).
        ArithOp::Rem => libm::fmod(f64::from(a), f64::from(b)) as f32,
    }
}

/// The conversion call `to(x)` for `x` of type `from` (DESIGN §5.1).
#[doc(hidden)]
pub fn convert(from: Num, to: Num, v: &Value) -> Result<Value, Trap> {
    let fits = |ty: IntTy, n: i128| -> Result<Value, Trap> {
        if ty.fits(n) {
            Ok(make_int(ty, n))
        } else {
            Err(format!("value {n} does not fit in `{}`", ty.name()))
        }
    };
    match (v, to) {
        (Value::Int(_) | Value::U64(_), Num::Int(ty)) => fits(ty, int_of(v).unwrap_or(0)),
        (Value::Int(_) | Value::U64(_), Num::Float) => {
            Ok(Value::Float(int_of(v).unwrap_or(0) as f64))
        }
        (Value::Int(_) | Value::U64(_), Num::F32) => Ok(Value::F32(int_of(v).unwrap_or(0) as f32)),
        (Value::Float(x), Num::Float) => Ok(Value::Float(*x)),
        (Value::Float(x), Num::F32) => Ok(Value::F32(*x as f32)),
        (Value::F32(x), Num::Float) => Ok(Value::Float(f64::from(*x))),
        (Value::F32(x), Num::F32) => Ok(Value::F32(*x)),
        (Value::Float(x), Num::Int(ty)) => float_to_int(*x, || show_float(*x), ty),
        (Value::F32(x), Num::Int(ty)) => float_to_int(f64::from(*x), || show_f32(*x), ty),
        _ => Err(format!(
            "cannot convert to `{}` (an ill-typed conversion from `{}`)",
            to.name(),
            from.name()
        )),
    }
}

/// A float truncated toward zero; `nan` and values outside the type trap.
fn float_to_int(x: f64, shown: impl FnOnce() -> String, ty: IntTy) -> Result<Value, Trap> {
    if x.is_nan() {
        return Err(format!("cannot convert `nan` to `{}`", ty.name()));
    }
    let t = x.trunc();
    // Both bounds are exact in `f64` (powers of two), so the comparison is exact.
    let (low, high) = (ty.min() as f64, (ty.max() + 1) as f64);
    if t >= low && t < high {
        Ok(make_int(ty, t as i128))
    } else {
        Err(format!("value {} does not fit in `{}`", shown(), ty.name()))
    }
}

/// The math function `f` of `x` (and `y`, for the binary ones: `Atan2` is `atan2(x, y)` with `x`
/// the first operand, `Pow` is `x` to the power `y`; the others ignore `y`). Every function is
/// the `libm` crate's, a pure Rust port of musl, never the platform's: the interpreter and the
/// compiled code give the same bits on every OS and CPU. Pure and total (a domain error is a
/// `nan`, an overflow an infinity), so it never panics and never allocates. Out of line on
/// purpose: the dispatch loop of the interpreter holds one call, not a `match` of nineteen arms.
#[doc(hidden)]
#[inline(never)]
pub fn math(f: MathFn, x: f64, y: f64) -> f64 {
    match f {
        MathFn::Sin => libm::sin(x),
        MathFn::Cos => libm::cos(x),
        MathFn::Tan => libm::tan(x),
        MathFn::Asin => libm::asin(x),
        MathFn::Acos => libm::acos(x),
        MathFn::Atan => libm::atan(x),
        MathFn::Atan2 => libm::atan2(x, y),
        MathFn::Sinh => libm::sinh(x),
        MathFn::Cosh => libm::cosh(x),
        MathFn::Tanh => libm::tanh(x),
        MathFn::Exp => libm::exp(x),
        MathFn::Exp2 => libm::exp2(x),
        MathFn::Ln => libm::log(x),
        MathFn::Log2 => libm::log2(x),
        MathFn::Log10 => libm::log10(x),
        MathFn::Pow => libm::pow(x, y),
        MathFn::Hypot => libm::hypot(x, y),
        MathFn::Cbrt => libm::cbrt(x),
        MathFn::Trunc => libm::trunc(x),
    }
}

/// `x.min(y)` on `float`s, as the language defines it: a `nan` operand is ignored (`nan` only
/// when both are, then `y`'s), and for equal zeros the result is `-0.0` when either is negative.
/// Rust's `f64::min` leaves the zero unspecified (it differs between a call that is inlined and
/// one that is not, and between x86 and ARM), so the rule is written out: the compiled code's
/// wrapper (`colibri_rt_abi::rt::rt_fmin`) is the same expression, and a test compares them.
#[doc(hidden)]
pub fn fmin(x: f64, y: f64) -> f64 {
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

/// `x.max(y)` on `float`s: as [`fmin`], and `+0.0` for equal zeros when either is positive.
#[doc(hidden)]
pub fn fmax(x: f64, y: f64) -> f64 {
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

/// [`fmin`] on `f32`.
fn fmin32(x: f32, y: f32) -> f32 {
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

/// [`fmax`] on `f32`.
fn fmax32(x: f32, y: f32) -> f32 {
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

/// `x.method(args)` on a number of type `num`; `args[0]` is the receiver. `none` is the
/// engine's shared `none` ([`crate::state::Core::none`]): a `checked_*` that fails gives it
/// back, without an allocation.
#[doc(hidden)]
pub fn method(m: NumMethod, num: Num, args: &[Value], none: &Value) -> Result<Value, Trap> {
    match num {
        Num::Int(ty) => int_method(m, ty, args, none),
        Num::Float => {
            let x = float_arg(args, 0)?;
            Ok(match m {
                NumMethod::Abs => Value::Float(x.abs()),
                NumMethod::Sqrt => Value::Float(x.sqrt()),
                // The `libm` crate's, as compiled code calls them (design 4): Rust's `f64::floor`
                // is the platform's (`frintm` on aarch64 quiets a signaling NaN, `libm` keeps it).
                NumMethod::Floor => Value::Float(libm::floor(x)),
                NumMethod::Ceil => Value::Float(libm::ceil(x)),
                NumMethod::Round => Value::Float(libm::round(x)),
                NumMethod::Min => Value::Float(fmin(x, float_arg(args, 1)?)),
                NumMethod::Max => Value::Float(fmax(x, float_arg(args, 1)?)),
                NumMethod::Clamp => {
                    let lo = float_arg(args, 1)?;
                    let hi = float_arg(args, 2)?;
                    if lo > hi || lo.is_nan() || hi.is_nan() {
                        return Err(format!("clamp: the range {lo}..{hi} is empty"));
                    }
                    Value::Float(x.clamp(lo, hi))
                }
                NumMethod::IsNan => Value::Bool(x.is_nan()),
                _ => return Err("an ill-typed float method".to_string()),
            })
        }
        Num::F32 => {
            let x = match args.first() {
                Some(Value::F32(x)) => *x,
                _ => return Err("an ill-typed f32 method".to_string()),
            };
            let f32_arg = |i: usize| match args.get(i) {
                Some(Value::F32(y)) => Ok(*y),
                _ => Err("an ill-typed f32 method".to_string()),
            };
            Ok(match m {
                NumMethod::Abs => Value::F32(x.abs()),
                NumMethod::Sqrt => Value::F32(x.sqrt()),
                // The `libm` crate's, as for `float` (the platform's `f32::floor` and the others
                // differ in what they do with a signaling `nan`), and as compiled code does.
                NumMethod::Floor => Value::F32(libm::floorf(x)),
                NumMethod::Ceil => Value::F32(libm::ceilf(x)),
                NumMethod::Round => Value::F32(libm::roundf(x)),
                NumMethod::Min => Value::F32(fmin32(x, f32_arg(1)?)),
                NumMethod::Max => Value::F32(fmax32(x, f32_arg(1)?)),
                NumMethod::Clamp => {
                    let lo = f32_arg(1)?;
                    let hi = f32_arg(2)?;
                    if lo > hi || lo.is_nan() || hi.is_nan() {
                        return Err(format!("clamp: the range {lo}..{hi} is empty"));
                    }
                    Value::F32(x.clamp(lo, hi))
                }
                NumMethod::IsNan => Value::Bool(x.is_nan()),
                _ => return Err("an ill-typed f32 method".to_string()),
            })
        }
    }
}

fn float_arg(args: &[Value], i: usize) -> Result<f64, Trap> {
    match args.get(i) {
        Some(Value::Float(x)) => Ok(*x),
        _ => Err("an ill-typed float method".to_string()),
    }
}

fn int_method(m: NumMethod, ty: IntTy, args: &[Value], none: &Value) -> Result<Value, Trap> {
    let ill = || "an ill-typed integer method".to_string();
    let a = args.first().and_then(int_of).ok_or_else(ill)?;
    let b = args.get(1).and_then(int_of);
    let other = || b.ok_or_else(ill);
    let make = |n: i128| Ok(make_int(ty, n));
    let wrapping = |n: i128| Ok(make_int(ty, wrap(ty, n)));
    // Only a `u64` product can leave `i128`, and then it is far above the type's maximum.
    let saturating = |n: Option<i128>| {
        let n = n.unwrap_or(ty.max());
        Ok(make_int(ty, n.clamp(ty.min(), ty.max())))
    };
    let option = |n: Option<i128>| {
        Ok(match n.filter(|n| ty.fits(*n)) {
            // `some(n)` is a boxed enum value; `none` is the shared one.
            Some(n) => Value::option(Some(make_int(ty, n))),
            None => none.clone(),
        })
    };
    match m {
        NumMethod::WrappingAdd => wrapping(a.wrapping_add(other()?)),
        NumMethod::WrappingSub => wrapping(a.wrapping_sub(other()?)),
        NumMethod::WrappingMul => wrapping(a.wrapping_mul(other()?)),
        NumMethod::CheckedAdd => option(a.checked_add(other()?)),
        NumMethod::CheckedSub => option(a.checked_sub(other()?)),
        NumMethod::CheckedMul => option(a.checked_mul(other()?)),
        NumMethod::CheckedDiv => {
            let b = other()?;
            option(if b == 0 { None } else { a.checked_div(b) })
        }
        NumMethod::SaturatingAdd => saturating(a.checked_add(other()?)),
        NumMethod::SaturatingSub => saturating(a.checked_sub(other()?)),
        NumMethod::SaturatingMul => saturating(a.checked_mul(other()?)),
        NumMethod::Abs => make(checked(ty, a.checked_abs())?),
        NumMethod::Min => make(a.min(other()?)),
        NumMethod::Max => make(a.max(other()?)),
        NumMethod::Clamp => {
            let lo = other()?;
            let hi = args.get(2).and_then(int_of).ok_or_else(ill)?;
            if lo > hi {
                return Err(format!("clamp: the range {lo}..{hi} is empty"));
            }
            make(a.clamp(lo, hi))
        }
        NumMethod::Pow => {
            let exp = other()?;
            if exp < 0 {
                return Err(format!("negative exponent {exp} in `pow`"));
            }
            make(int_pow(ty, a, exp)?)
        }
        _ => Err(ill()),
    }
}

/// `a` to the power `exp` (not negative), trapping when the result leaves `ty`.
fn int_pow(ty: IntTy, a: i128, exp: i128) -> Result<i128, Trap> {
    match a {
        0 => return Ok(i128::from(exp == 0)),
        1 => return Ok(1),
        -1 => return Ok(if exp % 2 == 0 { 1 } else { -1 }),
        _ => {}
    }
    // |a| >= 2, so more than 127 factors cannot fit any type.
    if exp > 127 {
        return Err("integer overflow".to_string());
    }
    let mut result = 1i128;
    for _ in 0..exp {
        result = checked(ty, result.checked_mul(a))?;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `method` with a fresh `none`.
    fn method(m: NumMethod, num: Num, args: &[Value]) -> Result<Value, Trap> {
        super::method(m, num, args, &Value::option(None))
    }

    /// `%` on floats is the `libm` crate's `fmod` on every platform: a finite pair gives the
    /// exact remainder, and `inf % nan` is the NaN of the operands, not the sign-bit NaN the
    /// Windows C library returns (which code compiled ahead of time would not match).
    #[test]
    fn float_remainder_is_libm_fmod_on_every_platform() {
        assert_eq!(float_arith(ArithOp::Rem, 7.5, -2.0), 1.5);
        assert_eq!(float_arith(ArithOp::Rem, -7.5, 2.0), -1.5);
        assert_eq!(f32_arith(ArithOp::Rem, 7.5, -2.0), 1.5);
        assert_eq!(f32_arith(ArithOp::Rem, -0.1, 0.03), -0.1f32 % 0.03f32);
        let d = float_arith(ArithOp::Rem, f64::INFINITY, f64::NAN);
        assert_eq!(d.to_bits(), libm::fmod(f64::INFINITY, f64::NAN).to_bits());
        assert!(d.is_nan() && !d.is_sign_negative());
        let s = f32_arith(ArithOp::Rem, f32::INFINITY, f32::NAN);
        assert!(s.is_nan() && !s.is_sign_negative());
        assert!(float_arith(ArithOp::Rem, 1.0, 0.0).is_nan());
    }

    #[test]
    fn arithmetic_traps_at_the_width_of_the_type() {
        assert!(int_arith(ArithOp::Add, IntTy::U8, 255, 1).is_err());
        assert_eq!(int_arith(ArithOp::Add, IntTy::U8, 254, 1), Ok(255));
        assert!(int_arith(ArithOp::Div, IntTy::I32, i128::from(i32::MIN), -1).is_err());
        assert!(int_arith(ArithOp::Rem, IntTy::I32, i128::from(i32::MIN), -1).is_err());
        assert_eq!(int_arith(ArithOp::Rem, IntTy::I32, -7, 3), Ok(-1));
        assert_eq!(int_arith(ArithOp::Div, IntTy::I32, -7, 2), Ok(-3));
        assert!(
            int_arith(
                ArithOp::Mul,
                IntTy::U64,
                i128::from(u64::MAX),
                i128::from(u64::MAX)
            )
            .is_err()
        );
    }

    #[test]
    fn shifts_check_the_count_and_drop_bits() {
        assert_eq!(
            int_bit(BitOp::Shl, IntTy::U8, 0b1000_0001, 1),
            Ok(0b0000_0010)
        );
        assert_eq!(int_bit(BitOp::Shl, IntTy::I8, 64, 1), Ok(-128));
        assert_eq!(int_bit(BitOp::Shr, IntTy::I8, -128, 7), Ok(-1));
        assert_eq!(int_bit(BitOp::Shr, IntTy::U8, 128, 7), Ok(1));
        assert!(int_bit(BitOp::Shl, IntTy::U8, 1, 8).is_err());
        assert!(int_bit(BitOp::Shr, IntTy::I64, 1, -1).is_err());
        assert_eq!(int_not(IntTy::U8, 0), 255);
        assert_eq!(int_not(IntTy::I8, 0), -1);
    }

    #[test]
    fn conversions_check_the_range() {
        let u8_ = Num::Int(IntTy::U8);
        assert!(convert(Num::INT, u8_, &Value::Int(300)).is_err());
        assert_eq!(
            convert(Num::INT, u8_, &Value::Int(255)),
            Ok(Value::Int(255))
        );
        assert!(convert(Num::Float, u8_, &Value::Float(-1.0)).is_err());
        assert_eq!(
            convert(Num::Float, u8_, &Value::Float(-0.5)),
            Ok(Value::Int(0))
        );
        assert!(convert(Num::Float, Num::INT, &Value::Float(f64::NAN)).is_err());
        assert!(convert(Num::Float, Num::INT, &Value::Float(9.3e18)).is_err());
        assert_eq!(
            convert(Num::Float, Num::Int(IntTy::U64), &Value::Float(1.0e19)),
            Ok(Value::U64(10_000_000_000_000_000_000))
        );
    }

    #[test]
    fn a_failed_checked_operation_gives_back_the_shared_none() {
        let none = Value::option(None);
        let args = [Value::Int(250), Value::Int(10)];
        let u8_ = Num::Int(IntTy::U8);
        let failed = super::method(NumMethod::CheckedAdd, u8_, &args, &none).unwrap();
        let (Value::Enum(a), Value::Enum(b)) = (&failed, &none) else {
            panic!("`none` is an enum value");
        };
        assert!(std::rc::Rc::ptr_eq(a, b), "no new `none`");
        let ok = super::method(
            NumMethod::CheckedAdd,
            u8_,
            &[Value::Int(1), Value::Int(2)],
            &none,
        )
        .unwrap();
        assert_eq!(ok, Value::option(Some(Value::Int(3))));
    }

    #[test]
    fn wrapping_and_saturating() {
        let args = [Value::Int(250), Value::Int(10)];
        let u8_ = Num::Int(IntTy::U8);
        assert_eq!(
            method(NumMethod::WrappingAdd, u8_, &args),
            Ok(Value::Int(4))
        );
        assert_eq!(
            method(NumMethod::SaturatingAdd, u8_, &args),
            Ok(Value::Int(255))
        );
        assert_eq!(
            method(NumMethod::CheckedAdd, u8_, &args),
            Ok(Value::option(None))
        );
        let sub = [Value::Int(5), Value::Int(10)];
        assert_eq!(
            method(NumMethod::SaturatingSub, u8_, &sub),
            Ok(Value::Int(0))
        );
        assert_eq!(
            method(NumMethod::WrappingSub, u8_, &sub),
            Ok(Value::Int(251))
        );
    }

    #[test]
    fn clamp_handles_ranges_traps_and_nans() {
        assert_eq!(
            method(
                NumMethod::Clamp,
                Num::INT,
                &[Value::Int(5), Value::Int(0), Value::Int(10)]
            ),
            Ok(Value::Int(5))
        );
        assert_eq!(
            method(
                NumMethod::Clamp,
                Num::INT,
                &[Value::Int(-3), Value::Int(0), Value::Int(10)]
            ),
            Ok(Value::Int(0))
        );
        assert_eq!(
            method(
                NumMethod::Clamp,
                Num::INT,
                &[Value::Int(25), Value::Int(0), Value::Int(10)]
            ),
            Ok(Value::Int(10))
        );
        assert_eq!(
            method(
                NumMethod::Clamp,
                Num::Int(IntTy::U64),
                &[Value::U64(u64::MAX), Value::U64(10), Value::U64(100)]
            ),
            Ok(Value::U64(100))
        );
        assert!(
            method(
                NumMethod::Clamp,
                Num::INT,
                &[Value::Int(5), Value::Int(10), Value::Int(0)]
            )
            .is_err()
        );

        assert_eq!(
            method(
                NumMethod::Clamp,
                Num::Float,
                &[Value::Float(1.5), Value::Float(0.0), Value::Float(1.0)]
            ),
            Ok(Value::Float(1.0))
        );
        assert_eq!(
            method(
                NumMethod::Clamp,
                Num::Float,
                &[Value::Float(-0.5), Value::Float(0.0), Value::Float(1.0)]
            ),
            Ok(Value::Float(0.0))
        );
        match method(
            NumMethod::Clamp,
            Num::Float,
            &[Value::Float(f64::NAN), Value::Float(0.0), Value::Float(1.0)],
        ) {
            Ok(Value::Float(v)) => assert!(v.is_nan()),
            other => panic!("expected NaN, got {other:?}"),
        }
        assert!(
            method(
                NumMethod::Clamp,
                Num::Float,
                &[Value::Float(0.5), Value::Float(2.0), Value::Float(1.0)]
            )
            .is_err()
        );
        assert!(
            method(
                NumMethod::Clamp,
                Num::Float,
                &[Value::Float(0.5), Value::Float(f64::NAN), Value::Float(1.0)]
            )
            .is_err()
        );
        assert!(
            method(
                NumMethod::Clamp,
                Num::Float,
                &[Value::Float(0.5), Value::Float(0.0), Value::Float(f64::NAN)]
            )
            .is_err()
        );

        assert_eq!(
            method(
                NumMethod::Clamp,
                Num::F32,
                &[Value::F32(3.5), Value::F32(1.0), Value::F32(2.0)]
            ),
            Ok(Value::F32(2.0))
        );
        assert!(
            method(
                NumMethod::Clamp,
                Num::F32,
                &[Value::F32(1.0), Value::F32(2.0), Value::F32(1.0)]
            )
            .is_err()
        );
    }
    /// The edge values every float function is run over: not-a-number, infinities, both zeros,
    /// subnormals, the neighbours of 1, exact integers, 2^52 (above it every float is an
    /// integer), halves, and ties.
    /// NaNs by their bits: quiet and signaling, both signs, with and without a payload.
    const NAN_BITS: [u64; 6] = [
        0x7ff8_0000_0000_0000,
        0xfff8_0000_0000_0000,
        0x7ff8_0000_0000_beef,
        0x7ff0_0000_0000_0001,
        0xfff0_0000_0000_beef,
        0x7ff4_0000_0000_0000,
    ];

    const EDGE: &[f64] = &[
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        0.0,
        -0.0,
        5e-324,
        -5e-324,
        2.2250738585072014e-308,
        f64::MIN_POSITIVE / 2.0,
        1e-300,
        0.1,
        0.49999999999999994,
        0.5,
        -0.5,
        1.0,
        -1.0,
        1.0000000000000002,
        0.9999999999999999,
        1.5,
        -1.5,
        2.0,
        2.5,
        -2.5,
        3.0,
        10.0,
        -10.0,
        std::f64::consts::PI,
        710.0,
        -745.0,
        4503599627370495.5,
        4503599627370496.0,
        4503599627370497.0,
        -4503599627370496.0,
        9007199254740993.0,
        1e300,
        -1e300,
        f64::MAX,
        f64::MIN,
    ];

    fn same(a: f64, b: f64) -> bool {
        a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan())
    }

    /// Each function against the `libm` function of its name, listed here on its own (not by
    /// calling `math`), over every pair of edge values: a function mapped to the wrong one, a
    /// binary one with its operands swapped, and a unary one that reads the second operand all
    /// show up.
    #[test]
    fn every_math_function_is_the_libm_function_over_edge_values() {
        type Unary = fn(f64) -> f64;
        type Binary = fn(f64, f64) -> f64;
        let unary: [(MathFn, Unary); 16] = [
            (MathFn::Sin, libm::sin),
            (MathFn::Cos, libm::cos),
            (MathFn::Tan, libm::tan),
            (MathFn::Asin, libm::asin),
            (MathFn::Acos, libm::acos),
            (MathFn::Atan, libm::atan),
            (MathFn::Sinh, libm::sinh),
            (MathFn::Cosh, libm::cosh),
            (MathFn::Tanh, libm::tanh),
            (MathFn::Exp, libm::exp),
            (MathFn::Exp2, libm::exp2),
            (MathFn::Ln, libm::log),
            (MathFn::Log2, libm::log2),
            (MathFn::Log10, libm::log10),
            (MathFn::Cbrt, libm::cbrt),
            (MathFn::Trunc, libm::trunc),
        ];
        let binary: [(MathFn, Binary); 3] = [
            (MathFn::Atan2, libm::atan2),
            (MathFn::Pow, libm::pow),
            (MathFn::Hypot, libm::hypot),
        ];
        assert_eq!(unary.len() + binary.len(), MathFn::ALL.len());
        for (f, reference) in unary {
            assert_eq!(f.arity(), 1, "{f:?}");
            for &x in EDGE {
                // The second operand is ignored: give it a different value each time.
                for &y in &[0.0, 2.5, f64::NAN] {
                    let got = math(f, x, y);
                    assert!(
                        same(got, reference(x)),
                        "{f:?}({x:e}, ignored {y:e}) = {got:e}"
                    );
                }
            }
        }
        for (f, reference) in binary {
            assert_eq!(f.arity(), 2, "{f:?}");
            for &x in EDGE {
                for &y in EDGE {
                    let got = math(f, x, y);
                    assert!(same(got, reference(x, y)), "{f:?}({x:e}, {y:e}) = {got:e}");
                }
            }
        }
    }

    /// The values the functions must give, written as mathematics and not as `libm` calls: a
    /// `libm` that changed under the pin, or a table that mapped two functions to each other,
    /// would show here.
    #[test]
    fn math_functions_give_the_known_values() {
        let one = |f, x| math(f, x, f64::NAN);
        assert_eq!(one(MathFn::Sin, 0.0).to_bits(), 0.0f64.to_bits());
        assert_eq!(one(MathFn::Sin, -0.0).to_bits(), (-0.0f64).to_bits());
        assert_eq!(one(MathFn::Cos, 0.0), 1.0);
        assert_eq!(one(MathFn::Tan, 0.0), 0.0);
        assert_eq!(one(MathFn::Asin, 1.0), std::f64::consts::FRAC_PI_2);
        assert_eq!(one(MathFn::Acos, 1.0), 0.0);
        assert_eq!(one(MathFn::Acos, -1.0), std::f64::consts::PI);
        assert_eq!(one(MathFn::Atan, 1.0), std::f64::consts::FRAC_PI_4);
        assert_eq!(math(MathFn::Atan2, 1.0, 0.0), std::f64::consts::FRAC_PI_2);
        assert_eq!(math(MathFn::Atan2, 0.0, -1.0), std::f64::consts::PI);
        assert_eq!(math(MathFn::Atan2, -0.0, -1.0), -std::f64::consts::PI);
        assert_eq!(one(MathFn::Sinh, 0.0), 0.0);
        assert_eq!(one(MathFn::Cosh, 0.0), 1.0);
        assert_eq!(one(MathFn::Tanh, f64::INFINITY), 1.0);
        assert_eq!(one(MathFn::Tanh, f64::NEG_INFINITY), -1.0);
        assert_eq!(one(MathFn::Exp, 0.0), 1.0);
        assert_eq!(one(MathFn::Exp, f64::NEG_INFINITY), 0.0);
        assert_eq!(one(MathFn::Exp, 710.0), f64::INFINITY);
        assert_eq!(one(MathFn::Exp2, 10.0), 1024.0);
        assert_eq!(one(MathFn::Exp2, -1.0), 0.5);
        assert_eq!(one(MathFn::Ln, 1.0), 0.0);
        assert_eq!(one(MathFn::Ln, 0.0), f64::NEG_INFINITY);
        assert!(one(MathFn::Ln, -1.0).is_nan());
        assert_eq!(one(MathFn::Log2, 8.0), 3.0);
        assert_eq!(one(MathFn::Log10, 1000.0), 3.0);
        assert_eq!(math(MathFn::Pow, 2.0, 10.0), 1024.0);
        assert_eq!(math(MathFn::Pow, 10.0, -2.0), 0.01);
        assert_eq!(math(MathFn::Pow, f64::NAN, 0.0), 1.0);
        assert_eq!(math(MathFn::Pow, 1.0, f64::NAN), 1.0);
        assert!(math(MathFn::Pow, -8.0, 1.0 / 3.0).is_nan());
        assert_eq!(math(MathFn::Hypot, 3.0, 4.0), 5.0);
        assert_eq!(math(MathFn::Hypot, f64::NAN, f64::INFINITY), f64::INFINITY);
        assert_eq!(one(MathFn::Cbrt, 27.0), 3.0);
        assert_eq!(one(MathFn::Cbrt, -8.0), -2.0);
        assert_eq!(one(MathFn::Trunc, 2.9), 2.0);
        assert_eq!(one(MathFn::Trunc, -2.9), -2.0);
        // Argument order of the binary ones: `atan2(y, x)`, `x.pow(y)`.
        assert_ne!(math(MathFn::Atan2, 1.0, 2.0), math(MathFn::Atan2, 2.0, 1.0));
        assert_ne!(math(MathFn::Pow, 2.0, 3.0), math(MathFn::Pow, 3.0, 2.0));
    }

    fn float_method(m: NumMethod, args: &[f64]) -> f64 {
        let args: Vec<Value> = args.iter().map(|&x| Value::Float(x)).collect();
        match method(m, Num::Float, &args) {
            Ok(Value::Float(x)) => x,
            other => panic!("{m:?}{args:?} gave {other:?}"),
        }
    }

    /// `min` and `max` of floats ignore a `nan` operand and give `-0.0` (`min`) or `+0.0` (`max`)
    /// for equal zeros, whichever order they come in: the rule the compiled code's wrappers
    /// share (design 4). Rust's own `f64::min` leaves the zero open.
    #[test]
    fn float_min_and_max_have_a_rule_for_zeros_and_nans() {
        let (z, nz) = (0.0f64, -0.0f64);
        for (a, b) in [(z, nz), (nz, z), (nz, nz)] {
            assert!(same(fmin(a, b), nz), "min({a:?}, {b:?})");
            assert!(
                same(float_method(NumMethod::Min, &[a, b]), nz),
                "{a:?}.min({b:?})"
            );
        }
        assert!(same(fmin(z, z), z));
        for (a, b) in [(z, nz), (nz, z), (z, z)] {
            assert!(same(fmax(a, b), z), "max({a:?}, {b:?})");
            assert!(
                same(float_method(NumMethod::Max, &[a, b]), z),
                "{a:?}.max({b:?})"
            );
        }
        assert!(same(fmax(nz, nz), nz));
        // A `nan` is ignored, in either place; both: `nan`.
        for &x in EDGE {
            assert!(
                same(fmin(f64::NAN, x), x) && same(fmin(x, f64::NAN), x),
                "{x:e}"
            );
            assert!(
                same(fmax(f64::NAN, x), x) && same(fmax(x, f64::NAN), x),
                "{x:e}"
            );
        }
        // Every pair: the smaller or the larger, never the other.
        for &x in EDGE {
            for &y in EDGE {
                if x.is_nan() || y.is_nan() {
                    continue;
                }
                let (lo, hi) = (fmin(x, y), fmax(x, y));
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
        // The same on `f32`.
        let h = float_method_f32;
        assert_eq!(h(NumMethod::Min, 0.0, -0.0).to_bits(), (-0.0f32).to_bits());
        assert_eq!(h(NumMethod::Min, -0.0, 0.0).to_bits(), (-0.0f32).to_bits());
        assert_eq!(h(NumMethod::Max, -0.0, 0.0).to_bits(), 0.0f32.to_bits());
        assert_eq!(h(NumMethod::Max, 0.0, -0.0).to_bits(), 0.0f32.to_bits());
        assert_eq!(h(NumMethod::Min, f32::NAN, 2.0), 2.0);
        assert_eq!(h(NumMethod::Max, 3.0, f32::NAN), 3.0);
    }

    fn float_method_f32(m: NumMethod, a: f32, b: f32) -> f32 {
        match method(m, Num::F32, &[Value::F32(a), Value::F32(b)]) {
            Ok(Value::F32(r)) => r,
            other => panic!("{other:?}"),
        }
    }

    /// A NaN keeps its bits through the rounding methods exactly as through the `libm` crate's
    /// functions, which compiled code calls: a signaling NaN too, which Rust's `f64::floor`
    /// quiets on aarch64 (`frintm`) and `libm` returns as it is.
    #[test]
    fn rounding_a_nan_gives_the_bits_libm_gives() {
        type Unary = fn(f64) -> f64;
        let rounding: [(NumMethod, Unary); 3] = [
            (NumMethod::Floor, libm::floor),
            (NumMethod::Ceil, libm::ceil),
            (NumMethod::Round, libm::round),
        ];
        for (m, libm_fn) in rounding {
            for bits in NAN_BITS {
                let x = f64::from_bits(bits);
                assert_eq!(
                    float_method(m, &[x]).to_bits(),
                    libm_fn(x).to_bits(),
                    "{m:?}({bits:#x})"
                );
            }
        }
    }

    /// The rounding methods are the `libm` crate's functions, which compiled code calls too, and
    /// they are what Rust's `f64` ones are on every value but a signaling NaN (design 4:
    /// documented in the guide). `min` and `max` are Rust's except for the sign of a zero
    /// (`float_min_and_max_have_a_rule_for_zeros_and_nans`).
    #[test]
    fn rounding_min_and_max_follow_f64_over_edge_values() {
        type Unary = fn(f64) -> f64;
        let rounding: [(NumMethod, Unary, Unary); 3] = [
            (NumMethod::Floor, f64::floor, libm::floor),
            (NumMethod::Ceil, f64::ceil, libm::ceil),
            (NumMethod::Round, f64::round, libm::round),
        ];
        for (m, std_fn, libm_fn) in rounding {
            for &x in EDGE {
                let got = float_method(m, &[x]);
                assert!(same(got, std_fn(x)), "{m:?}({x:e}) = {got:e}");
                assert!(same(got, libm_fn(x)), "{m:?}({x:e}) = {got:e} against libm");
            }
        }
        for &x in EDGE {
            assert!(
                same(math(MathFn::Trunc, x, 0.0), f64::trunc(x)),
                "trunc({x:e})"
            );
        }
        // Signed zeros and halves: the sign of a zero result is part of the value.
        let bits = |f: fn(f64) -> f64, x: f64| f(x).to_bits();
        assert_eq!(bits(f64::floor, -0.0), (-0.0f64).to_bits());
        assert_eq!(bits(f64::ceil, -0.0), (-0.0f64).to_bits());
        assert_eq!(
            float_method(NumMethod::Floor, &[-0.0]).to_bits(),
            (-0.0f64).to_bits()
        );
        assert_eq!(
            float_method(NumMethod::Ceil, &[-0.0]).to_bits(),
            (-0.0f64).to_bits()
        );
        assert_eq!(
            float_method(NumMethod::Ceil, &[-0.5]).to_bits(),
            (-0.0f64).to_bits()
        );
        assert_eq!(float_method(NumMethod::Floor, &[-0.5]), -1.0);
        assert_eq!(
            float_method(NumMethod::Floor, &[0.5]).to_bits(),
            0.0f64.to_bits()
        );
        assert_eq!(float_method(NumMethod::Ceil, &[0.5]), 1.0);
        assert_eq!(
            math(MathFn::Trunc, -0.5, 0.0).to_bits(),
            (-0.0f64).to_bits()
        );
        assert_eq!(
            math(MathFn::Trunc, -0.0, 0.0).to_bits(),
            (-0.0f64).to_bits()
        );
        assert_eq!(math(MathFn::Trunc, 0.5, 0.0).to_bits(), 0.0f64.to_bits());
        assert_eq!(
            float_method(NumMethod::Round, &[-0.4]).to_bits(),
            (-0.0f64).to_bits()
        );
        // Ties go away from zero (not to even), and the largest float below one half is not a tie.
        assert_eq!(float_method(NumMethod::Round, &[0.5]), 1.0);
        assert_eq!(float_method(NumMethod::Round, &[-0.5]), -1.0);
        assert_eq!(float_method(NumMethod::Round, &[1.5]), 2.0);
        assert_eq!(float_method(NumMethod::Round, &[2.5]), 3.0);
        assert_eq!(float_method(NumMethod::Round, &[-2.5]), -3.0);
        assert_eq!(float_method(NumMethod::Round, &[0.49999999999999994]), 0.0);
        // From 2^52 up every float is an integer: nothing changes, nothing is added.
        for x in [
            4503599627370496.0,
            4503599627370497.0,
            9007199254740993.0,
            f64::MAX,
        ] {
            for m in [NumMethod::Floor, NumMethod::Ceil, NumMethod::Round] {
                assert_eq!(float_method(m, &[x]), x, "{m:?}({x:e})");
                assert_eq!(float_method(m, &[-x]), -x, "{m:?}({:e})", -x);
            }
            assert_eq!(math(MathFn::Trunc, x, 0.0), x);
        }
        // `min` and `max` ignore one not-a-number operand, and give not-a-number for two.
        for m in [NumMethod::Min, NumMethod::Max] {
            assert_eq!(float_method(m, &[f64::NAN, 1.5]), 1.5, "{m:?}");
            assert_eq!(float_method(m, &[1.5, f64::NAN]), 1.5, "{m:?}");
            assert!(float_method(m, &[f64::NAN, f64::NAN]).is_nan(), "{m:?}");
            assert_eq!(
                float_method(m, &[f64::NEG_INFINITY, f64::NAN]),
                f64::NEG_INFINITY
            );
        }
        assert_eq!(float_method(NumMethod::Min, &[1.0, 2.0]), 1.0);
        assert_eq!(float_method(NumMethod::Max, &[1.0, 2.0]), 2.0);
        assert_eq!(
            float_method(NumMethod::Min, &[-1.0, f64::NEG_INFINITY]),
            f64::NEG_INFINITY
        );
        assert_eq!(
            float_method(NumMethod::Max, &[-1.0, f64::INFINITY]),
            f64::INFINITY
        );
        for &x in EDGE {
            for &y in EDGE {
                assert!(
                    same(float_method(NumMethod::Min, &[x, y]), x.min(y)) || (x == y),
                    "min"
                );
                assert!(
                    same(float_method(NumMethod::Max, &[x, y]), x.max(y)) || (x == y),
                    "max"
                );
            }
        }
    }
}
