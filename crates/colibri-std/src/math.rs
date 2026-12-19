//! `math`: constants and functions on `int` and `float`.
//!
//! Everything that is not an exact IEEE 754 operation (`sin`, `exp`, `ln`, `pow`, ...) is
//! computed by the `libm` crate, a pure Rust port of musl's C library, so a program prints the
//! same digits on every platform. The rounding functions (`floor`, `ceil`, `round`, `trunc` and
//! the `trunc` of `fract`) are exact, and are the `libm` crate's too: compiled `@realtime` code
//! calls the same functions, and Rust's own are the platform's, which differ from them on the bits
//! of a signaling NaN. `sqrt` and the arithmetic are IEEE 754 operations, the same instruction in
//! both.

use colibri_runtime::{Ctx, Error, Vm};

use crate::realtime;

pub(crate) fn register(vm: &mut Vm) -> Result<(), Error> {
    let mut m = vm.std_module("math");
    m.register_const_float("PI", std::f64::consts::PI)?;
    m.register_const_float("TAU", std::f64::consts::TAU)?;
    m.register_const_float("E", std::f64::consts::E)?;
    m.register_const_float("SQRT2", std::f64::consts::SQRT_2)?;
    m.register_const_float("LN2", std::f64::consts::LN_2)?;
    m.register_const_float("LN10", std::f64::consts::LN_10)?;

    // The functions that are VM operations (`@op(name)` in the interface, so that a call in a
    // program is the instruction, not a host call; real-time design section 4). The function
    // stays registered for embedders that call it by name, and is the same `libm` function the
    // instruction calls (`colibri_core::num::math`).
    macro_rules! ops {
        ($($name:literal => $f:expr),* $(,)?) => {$(
            m.register_fn_named($name, ["x"], |x: f64| -> f64 { $f(x) })?.op($name)?;
        )*};
    }
    ops! {
        "sin" => libm::sin, "cos" => libm::cos, "tan" => libm::tan,
        "asin" => libm::asin, "acos" => libm::acos, "atan" => libm::atan,
        "sinh" => libm::sinh, "cosh" => libm::cosh, "tanh" => libm::tanh,
        "exp" => libm::exp, "exp2" => libm::exp2,
        "ln" => libm::log, "log2" => libm::log2, "log10" => libm::log10,
        "cbrt" => libm::cbrt, "trunc" => libm::trunc,
    }

    // One argument, one float result: the exact IEEE operations, and the small helpers. Every
    // function that is not a VM operation is marked `realtime`: it neither allocates nor blocks,
    // so `@realtime` code may call it (the compiler lowers each through the runtime table, real-time
    // design 7.4.5). The ones that check their arguments (`clamp`, `abs`, `floor_div`, ...) fail
    // there as the operators do, with a fault (design 6.6: `INTRINSIC`, `OVERFLOW`, `DIV_ZERO`).
    macro_rules! unary {
        ($($name:literal => $f:expr),* $(,)?) => {$(
            realtime(m.register_fn_named($name, ["x"], |x: f64| -> f64 { $f(x) }))?;
        )*};
    }
    unary! {
        "sqrt" => f64::sqrt, "floor" => libm::floor, "ceil" => libm::ceil,
        "round" => libm::round,
        "fract" => |x: f64| x - libm::trunc(x),
        "radians" => |degrees: f64| degrees * (std::f64::consts::PI / 180.0),
        "degrees" => |radians: f64| radians * (180.0 / std::f64::consts::PI),
        "signf" => |x: f64| if x.is_nan() || x == 0.0 { x } else { x.signum() },
    }

    m.register_fn_named("atan2", ["y", "x"], |y: f64, x: f64| libm::atan2(y, x))?
        .op("atan2")?;
    m.register_fn_named("pow", ["x", "y"], |x: f64, y: f64| libm::pow(x, y))?
        .op("pow")?;
    m.register_fn_named("hypot", ["x", "y"], |x: f64, y: f64| libm::hypot(x, y))?
        .op("hypot")?;
    realtime(
        m.register_fn_named("log", ["x", "base"], |x: f64, base: f64| {
            libm::log(x) / libm::log(base)
        }),
    )?;
    realtime(
        m.register_fn_named("lerp", ["a", "b", "t"], |a: f64, b: f64, t: f64| {
            a + (b - a) * t
        }),
    )?;
    realtime(m.register_fn_named("is_nan", ["x"], |x: f64| x.is_nan()))?;
    realtime(m.register_fn_named("is_finite", ["x"], |x: f64| x.is_finite()))?;
    realtime(m.register_fn_named(
        "clampf",
        ["x", "lo", "hi"],
        |cx: &mut Ctx, x: f64, lo: f64, hi: f64| {
            if lo > hi || lo.is_nan() || hi.is_nan() {
                cx.raise(format!("clampf: the range {lo}..{hi} is empty"));
            }
            x.clamp(lo, hi)
        },
    ))?;

    // Integers.
    realtime(m.register_fn_named("min", ["a", "b"], |a: i64, b: i64| a.min(b)))?;
    realtime(m.register_fn_named("max", ["a", "b"], |a: i64, b: i64| a.max(b)))?;
    realtime(m.register_fn_named(
        "clamp",
        ["x", "lo", "hi"],
        |cx: &mut Ctx, x: i64, lo: i64, hi: i64| {
            if lo > hi {
                cx.raise(format!("clamp: the range {lo}..{hi} is empty"));
            }
            x.clamp(lo, hi)
        },
    ))?;
    realtime(m.register_fn_named("abs", ["x"], |cx: &mut Ctx, x: i64| {
        x.checked_abs()
            .unwrap_or_else(|| cx.raise("integer overflow"))
    }))?;
    realtime(m.register_fn_named("sign", ["x"], |x: i64| x.signum()))?;
    realtime(
        m.register_fn_named("floor_div", ["a", "b"], |cx: &mut Ctx, a: i64, b: i64| {
            if b == 0 {
                cx.raise("division by zero");
            }
            let Some(q) = a.checked_div(b) else {
                cx.raise("integer overflow");
            };
            // Rust truncates toward zero; Python floors, so step down when the signs differ and
            // there is a remainder.
            if a % b != 0 && ((a < 0) != (b < 0)) {
                q - 1
            } else {
                q
            }
        }),
    )?;
    realtime(
        m.register_fn_named("floor_mod", ["a", "b"], |cx: &mut Ctx, a: i64, b: i64| {
            if b == 0 {
                cx.raise("modulo by zero");
            }
            let Some(r) = a.checked_rem(b) else {
                // `i64::MIN % -1` is zero in the mathematics; Rust calls it overflow.
                return 0;
            };
            if r != 0 && ((r < 0) != (b < 0)) {
                r + b
            } else {
                r
            }
        }),
    )?;
    realtime(
        m.register_fn_named("gcd", ["a", "b"], |cx: &mut Ctx, a: i64, b: i64| {
            let (mut x, mut y) = (a.unsigned_abs(), b.unsigned_abs());
            while y != 0 {
                (x, y) = (y, x % y);
            }
            i64::try_from(x).unwrap_or_else(|_| cx.raise("integer overflow"))
        }),
    )?;
    // The bits of an IEEE 754 number, exactly (`nan` payloads and `-0.0` included).
    realtime(m.register_fn_named("to_bits", ["x"], |x: f64| x.to_bits()))?;
    realtime(m.register_fn_named("from_bits", ["bits"], f64::from_bits))?;
    realtime(m.register_fn_named("f32_to_bits", ["x"], |x: f32| x.to_bits()))?;
    realtime(m.register_fn_named("f32_from_bits", ["bits"], f32::from_bits))?;
    Ok(())
}
