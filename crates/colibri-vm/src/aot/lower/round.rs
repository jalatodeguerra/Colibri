//! `floor`, `ceil`, `trunc`, `round`, `min` and `max` of floats, emitted in line (plan row 20,
//! design 4) where the result is bit for bit the one of the table's wrapper, which is the
//! interpreter's (`colibri_core::num`): the `libm` crate's `floor`, `ceil`, `trunc` and `round`
//! and the language's `min`/`max` rule. What Cranelift offers does not give that on its own:
//! `floor`, `ceil` and `trunc` are a `roundsd` only with SSE4.1 and otherwise a libcall (an
//! undefined symbol, which the gate refuses), `nearest` is ties to even, `fmin` and `fmax` give a
//! NaN where the language ignores it. So there are two ways, by target, and the table call stays
//! for every other target and for the tests that want it ([`RoundLowering::Table`]).
//!
//! # x86-64 (and any target that is not aarch64, when forced): [`RoundLowering::Bits`]
//!
//! The algorithm of the `libm` crate (musl's `floor`, `ceil`, `trunc`, and `round` as an
//! addition of half a unit in the last integer bit), on the 64 bits of the float held in an
//! integer register: no floating point operation at all, so there is no rounding mode, no
//! subnormal handling (`DAZ`/`FTZ`), no signaling-NaN quieting and no `-0.0` arithmetic to reason
//! about; the result is a function of the bits, as the wrapper's is, in every floating point
//! environment. With `e` the unbiased exponent and `m = SIG_MASK >> e` the fraction bits below
//! the integer bit (`m = 0` from `e = 52` on, which is also every NaN and infinity: they come back
//! as they are, a signaling NaN too, as `libm` returns them):
//!
//! * `trunc`: `bits & !m` for `e >= 0`; the sign alone for `|x| < 1`.
//! * `floor`: `(bits + (m if negative)) & !m`; for `|x| < 1`: `+0.0` for a positive number, `-1.0`
//!   for a negative one, `-0.0` stays. `ceil`: the same with `m` added for a positive number; for
//!   `|x| < 1`: `-0.0` for a negative number, `1.0` for a positive one, `+0.0` stays.
//! * `round` (half away from zero): `(bits + (m + 1) / 2) & !m`, the carry of the addition into
//!   the integer bits being the rounding up; for `|x| < 1`: the sign and `1.0` if the exponent
//!   is `-1` (`|x| >= 0.5`), the sign alone below that. `libm` computes `round` as
//!   `trunc(x + copysign(0.5 - 2^-54, x))`, which for a NaN is the NaN made quiet by the
//!   addition: so the quiet bit is set in a NaN here.
//!
//! The exponent field is 0 for a subnormal and zero (both `|x| < 1`: the first branch of every
//! function).
//!
//! # aarch64: [`RoundLowering::Frint`]
//!
//! `frintm`, `frintp` and `frintz` (Cranelift's `floor`, `ceil` and `trunc`, one instruction each
//! there, never a libcall: `cranelift-codegen` 0.138 `isa/aarch64/lower.isle`), which are exact
//! for every number and keep the sign of a zero. A NaN is taken from the input: `frint*` makes a
//! signaling NaN quiet where `libm` gives it back unchanged, so a compare of the input with itself
//! selects the input for a NaN. `round` is not `frinta`, which Cranelift does not expose:
//! `t = trunc(x)`, and `t + copysign(1, x)` when `|x - t| >= 0.5` (`x - t` is exact), else `t`; a NaN
//! gives `t`, which is the NaN made quiet, as `libm`'s `round` gives it, and an infinity gives its
//! own (`inf - inf` is a NaN, and the compare is false).
//!
//! # min and max
//!
//! The rule of `colibri_core::num::fmin`: a NaN operand is ignored (the second when both are),
//! equal zeros give the negative one for `min` and the positive one for `max`. Compares and
//! selects only ([`Em::float_min_max`]), on every target.

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::types::{F64, I32, I64};
use cranelift_codegen::ir::{InstBuilder, MemFlagsData, Value};
use cranelift_codegen::isa::TargetIsa;

use colibri_check::hir::MathFn;

use super::{Em, host};

/// The fraction bits of an `f64`.
const SIG_MASK: u64 = 0x000f_ffff_ffff_ffff;
/// The sign bit.
const SIGN: u64 = 1 << 63;
/// `1.0` and `-1.0`.
const ONE: u64 = 0x3ff0_0000_0000_0000;
const NEG_ONE: u64 = 0xbff0_0000_0000_0000;
/// The quiet bit of a NaN.
const QUIET: u64 = 0x0008_0000_0000_0000;
/// Everything but the sign, and the bits of infinity.
const ABS_MASK: u64 = 0x7fff_ffff_ffff_ffff;
const INF: u64 = 0x7ff0_0000_0000_0000;

/// The rounding functions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::aot) enum RoundKind {
    Floor,
    Ceil,
    Trunc,
    /// Half away from zero (`f64::round`).
    Round,
}

/// How the rounding functions and `min` and `max` of floats are lowered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::aot) enum RoundLowering {
    /// A call of the table's wrapper.
    #[default]
    Table,
    /// The integer algorithm on the bits (see the module documentation); x86-64.
    Bits,
    /// `frintm` and the others; aarch64.
    Frint,
}

/// Which lowering the rounding functions have, tests only: the default is the one of the target.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RoundMode {
    /// What the target gets.
    #[default]
    Auto,
    /// Every one a call of the table's wrapper, as before row 20.
    Table,
    /// The integer algorithm, on any target.
    Bits,
}

impl RoundLowering {
    /// The lowering of `isa`: aarch64 and x86-64 have one; any other target keeps the table.
    pub(in crate::aot) fn of(isa: &dyn TargetIsa) -> RoundLowering {
        let arch = isa.triple().architecture.to_string();
        if arch.starts_with("aarch64") {
            RoundLowering::Frint
        } else if arch.starts_with("x86_64") {
            RoundLowering::Bits
        } else {
            RoundLowering::Table
        }
    }

    /// The lowering for `isa` under the test option `mode`.
    #[cfg(test)]
    pub(in crate::aot) fn with_mode(isa: &dyn TargetIsa, mode: RoundMode) -> RoundLowering {
        match mode {
            RoundMode::Auto => RoundLowering::of(isa),
            RoundMode::Table => RoundLowering::Table,
            RoundMode::Bits => RoundLowering::Bits,
        }
    }
}

impl Em<'_, '_> {
    /// The table slot of the wrapper of `k`.
    fn round_slot(&self, k: RoundKind) -> u32 {
        let sl = self.ct.slots;
        match k {
            RoundKind::Floor => sl.floor,
            RoundKind::Ceil => sl.ceil,
            RoundKind::Round => sl.round,
            RoundKind::Trunc => sl.math[host::math_fn_index(MathFn::Trunc)],
        }
    }

    /// `k` of the float `x`: the libm function's bits, in line where the target has a lowering
    /// and through the table otherwise.
    pub(in crate::aot) fn float_round(&mut self, k: RoundKind, x: Value) -> Value {
        match self.round {
            RoundLowering::Table => {
                let slot = self.round_slot(k);
                self.table_f1(slot, x)
            }
            RoundLowering::Bits => self.bits_round(k, x),
            RoundLowering::Frint => self.frint_round(k, x),
        }
    }

    /// The `libm` algorithm on the bits (see the module documentation).
    fn bits_round(&mut self, k: RoundKind, x: Value) -> Value {
        let ix = self.b.ins().bitcast(I64, MemFlagsData::new(), x);
        // The biased exponent, and the fraction bits under the integer bit: `m = SIG_MASK >> e`
        // for `0 <= e < 52`, and 0 for `e >= 52` (the shift is 52 for every exponent that is not
        // below 0, and the unsigned minimum takes the negative `e` to 52 too: the cases of
        // `|x| < 1` are overridden below).
        let be = self.b.ins().ushr_imm_u(ix, 52);
        let be = self.b.ins().band_imm_u(be, 0x7ff);
        let e = self.b.ins().iadd_imm_s(be, -1023);
        let top = self.b.ins().iconst(I64, 52);
        let sh = self.b.ins().umin(e, top);
        let sig = self.b.ins().iconst(I64, SIG_MASK as i64);
        let m = self.b.ins().ushr(sig, sh);
        let keep = self.b.ins().bnot(m);
        // All ones for a negative number, else 0.
        let neg = self.b.ins().sshr_imm_u(ix, 63);
        // `|x| < 1`: the exponent field is below that of 1.0.
        let below_one = self.b.ins().icmp_imm_u(IntCC::UnsignedLessThan, be, 1023);
        let zero = self.b.ins().iconst(I64, 0);
        let sign = self.b.ins().iconst(I64, SIGN as i64);
        let one = self.b.ins().iconst(I64, ONE as i64);
        let r = match k {
            RoundKind::Trunc => {
                let mid = self.b.ins().band(ix, keep);
                let small = self.b.ins().band(ix, sign);
                self.b.ins().select(below_one, small, mid)
            }
            RoundKind::Floor | RoundKind::Ceil => {
                let floor = k == RoundKind::Floor;
                // A negative number rounds down to the next integer of larger magnitude: add the
                // fraction bits, which carry into the integer bit unless they are all zero; and a
                // positive one up for `ceil`.
                let towards = if floor { neg } else { self.b.ins().bnot(neg) };
                let add = self.b.ins().band(m, towards);
                let sum = self.b.ins().iadd(ix, add);
                let mid = self.b.ins().band(sum, keep);
                let doubled = self.b.ins().ishl_imm_u(ix, 1);
                let nonzero = self.b.ins().icmp_imm_u(IntCC::NotEqual, doubled, 0);
                let small = if floor {
                    // Positive: `+0.0`; negative: `-1.0`, and `-0.0` stays.
                    let neg_one = self.b.ins().iconst(I64, NEG_ONE as i64);
                    let t = self.b.ins().select(nonzero, neg_one, ix);
                    self.b.ins().band(t, neg)
                } else {
                    // Negative: `-0.0`; positive: `1.0`, and `+0.0` stays.
                    let up = self.b.ins().select(nonzero, one, zero);
                    let is_neg = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, ix, 0);
                    self.b.ins().select(is_neg, sign, up)
                };
                self.b.ins().select(below_one, small, mid)
            }
            RoundKind::Round => {
                // Half a unit of the integer bit, which is one in the highest fraction bit.
                let inc = self.b.ins().iadd_imm_s(m, 1);
                let half = self.b.ins().ushr_imm_u(inc, 1);
                let sum = self.b.ins().iadd(ix, half);
                let mid = self.b.ins().band(sum, keep);
                // A NaN is made quiet, as the addition of `libm`'s `round` does.
                let abs = self.b.ins().band_imm_u(ix, ABS_MASK as i64);
                let is_nan = self
                    .b
                    .ins()
                    .icmp_imm_u(IntCC::UnsignedGreaterThan, abs, INF as i64);
                let quiet = self.b.ins().iconst(I64, QUIET as i64);
                let q = self.b.ins().select(is_nan, quiet, zero);
                let mid = self.b.ins().bor(mid, q);
                // `0.5 <= |x| < 1` gives the sign and 1.0, everything below it the sign alone.
                let at_least_half = self.b.ins().icmp_imm_u(IntCC::Equal, be, 1022);
                let one_or_zero = self.b.ins().select(at_least_half, one, zero);
                let sign_bit = self.b.ins().band(ix, sign);
                let small = self.b.ins().bor(sign_bit, one_or_zero);
                self.b.ins().select(below_one, small, mid)
            }
        };
        self.b.ins().bitcast(F64, MemFlagsData::new(), r)
    }

    /// The instruction of aarch64 (see the module documentation).
    fn frint_round(&mut self, k: RoundKind, x: Value) -> Value {
        if k == RoundKind::Round {
            let t = self.b.ins().trunc(x);
            let d = self.b.ins().fsub(x, t);
            let ad = self.b.ins().fabs(d);
            let half = self.b.ins().f64const(0.5);
            let far = self.b.ins().fcmp(FloatCC::GreaterThanOrEqual, ad, half);
            let one = self.b.ins().f64const(1.0);
            let away = self.b.ins().fcopysign(one, x);
            let up = self.b.ins().fadd(t, away);
            return self.b.ins().select(far, up, t);
        }
        let r = match k {
            RoundKind::Floor => self.b.ins().floor(x),
            RoundKind::Ceil => self.b.ins().ceil(x),
            _ => self.b.ins().trunc(x),
        };
        // `libm` gives a NaN back as it is; the instruction makes a signaling one quiet.
        let nan = self.b.ins().fcmp(FloatCC::Unordered, x, x);
        self.b.ins().select(nan, x, r)
    }

    /// `x.min(y)` (`min`) or `x.max(y)` of two floats (`single`: two `f32`), with the rule of
    /// `colibri_core::num::fmin` and `fmax`: selects of the operands, never a NaN made by the
    /// instruction.
    pub(in crate::aot) fn float_min_max(
        &mut self,
        min: bool,
        x: Value,
        y: Value,
        single: bool,
    ) -> Value {
        if self.round == RoundLowering::Table && !single {
            let slot = if min {
                self.ct.slots.fmin
            } else {
                self.ct.slots.fmax
            };
            return self.table_f2(slot, x, y);
        }
        let x_nan = self.b.ins().fcmp(FloatCC::Unordered, x, x);
        let y_nan = self.b.ins().fcmp(FloatCC::Unordered, y, y);
        let (first, second) = if min {
            (FloatCC::LessThan, FloatCC::GreaterThan)
        } else {
            (FloatCC::GreaterThan, FloatCC::LessThan)
        };
        let x_wins = self.b.ins().fcmp(first, x, y);
        let y_wins = self.b.ins().fcmp(second, x, y);
        let int = if single { I32 } else { I64 };
        let bits = self.b.ins().bitcast(int, MemFlagsData::new(), x);
        // Equal (or both zero): `min` keeps `x` when it is the negative one, `max` when it is not.
        let keeps_x = if min {
            self.b.ins().icmp_imm_s(IntCC::SignedLessThan, bits, 0)
        } else {
            self.b
                .ins()
                .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, bits, 0)
        };
        let tie = self.b.ins().select(keeps_x, x, y);
        let ordered = self.b.ins().select(y_wins, y, tie);
        let x_or_nan = self.b.ins().bor(y_nan, x_wins);
        let r = self.b.ins().select(x_or_nan, x, ordered);
        self.b.ins().select(x_nan, y, r)
    }
}
