//! `floor`, `ceil`, `trunc`, `round`, `min` and `max` of floats, emitted in line (plan row 20,
//! design 4) where the result is bit for bit the one of the table's wrapper, which is the
//! interpreter's (`colibri_core::num`): the `libm` crate's `floor`, `ceil`, `trunc` and `round`
//! and the language's `min`/`max` rule. What Cranelift offers does not give that on its own:
//! `floor`, `ceil` and `trunc` are a `roundsd` only with SSE4.1 and otherwise a libcall (an
//! undefined symbol, which the gate refuses), `nearest` is ties to even, `fmin` and `fmax` give a
//! NaN where the language ignores it. So there are two ways, by target, and the table call stays
//! for every other target and for the tests that want it ([`RoundLowering::Table`]).
//!
//! # x86-64 (and any target when forced by the tests): [`RoundLowering::Bits`]
//!
//! The algorithm of the `libm` crate (musl's `floor`, `ceil`, `trunc`, and `round` as an
//! addition of half a unit in the last integer bit), on the 64 bits of the float held in an
//! integer register, **with its branches**. No floating point operation is made at all, so
//! there is no rounding mode, no subnormal handling (`DAZ`/`FTZ`), no signaling-NaN quieting and
//! no `-0.0` arithmetic to reason about: the result is a function of the bits, as the wrapper's
//! is, in every floating point environment. The exponent field `be` (biased) and
//! `m = SIG_MASK >> (be - 1023)`, the fraction bits below the integer bit, give three cases:
//!
//! * `be >= 1075` (`|x| >= 2^52`, an infinity or a NaN; cold): `x` as it is, a signaling NaN too, as
//!   `libm` returns it. `round` makes a NaN quiet (`libm` computes it as
//!   `trunc(x + copysign(0.5 - 2^-54, x))`, and the addition quiets it): the quiet bit is set.
//! * `be < 1023` (`|x| < 1`, a subnormal and zeros too): a constant or `x` itself, by branches on
//!   the sign and the exponent: `trunc` is `+-0.0`; `floor` is `+0.0` for a positive number, `-1.0`
//!   for a negative one, and `-0.0` stays; `ceil` is `-0.0` for a negative number, `1.0` for a
//!   positive one, and `+0.0` stays; `round` is `+-1.0` for `be == 1022` (`|x| >= 0.5`), else
//!   `+-0.0`.
//! * otherwise: `trunc` is `bits & !m`; `floor` is `(bits + (m if negative)) & !m` (a number of
//!   larger magnitude by the carry into the integer bit, which is a no-op when the fraction is
//!   zero); `ceil` the same with `m` added for a positive number; `round` is
//!   `(bits + (m + 1) / 2) & !m`, half a unit of the integer bit added to the magnitude.
//!
//! The branches, not a branch-free select of the three, are the point: a constant result does not
//! depend on `x`, so a loop that carries the number (`phase -= phase.floor()`) does not carry the
//! latency of moving it to an integer register and back. Measured (release, x86-64, a sawtooth):
//! 4.5 ns per sample as a call of the wrapper, 4.8 as one branch-free sequence, 2.0 with the
//! branches, which is what `libm` does when rustc inlines it (1.5).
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
//! The rule of `colibri_core::num::fmin` (and `fmax`): a NaN operand is ignored (the second when
//! both are), equal zeros give the negative one for `min` and the positive one for `max`. On every
//! target, and for `f32` too, compares, selects and integer bit operations ([`Em::float_min_max`]),
//! never Cranelift's `fmin` and `fmax`:
//!
//! * a constant as the second operand that is neither zero, nor subnormal, nor a NaN
//!   (`x.min(1.0).max(-1.0)`): one compare and one select, which is `minsd` or `maxsd` on x86-64.
//!   A NaN `x` gives the constant, equal values are the same number, and there is no zero to tell
//!   apart.
//! * otherwise `a` and `b`, two compare-and-selects of that kind, `a` falling to `y` and `b` to
//!   `x` when the compare is false (a NaN, or equal). With no NaN and distinct operands `a == b`
//!   is the answer; with equal operands `a | b` (`min`) or `a & b` (`max`) of the bits on
//!   x86-64, which is the zero of the rule's sign for two zeros and the number itself otherwise,
//!   and on aarch64 `b` (which is `x`) when its sign is the one the rule wants (negative for
//!   `min`, positive for `max`) and `a` (`y`) otherwise (see below); a NaN `x` gives `a`, a NaN
//!   `y` gives `b`. The selects of the end are on integers (conditional moves, no branch on
//!   data).
//!
//! # Subnormals under `FZ` and `DAZ`
//!
//! The plugin layer sets `FTZ`/`DAZ` (x86-64) or `FZ` (aarch64) around `process` (design 3.6),
//! where a float instruction reads a subnormal operand as the zero of its sign. The integer
//! algorithm does not see it. `frintm` and `frintp` (and the widening of an `f32`) do: `floor` of
//! a negative subnormal and `ceil` of a positive one get `libm`'s `-1.0` and `1.0` from a compare
//! of the bits ([`Em::subnormal_round`]); `trunc` and `round` of a subnormal are its zero anyway.
//! So the rounding functions are there what the interpreter gives (`libm`'s, in the default
//! environment). The table's wrappers were not, in a release build: the optimizer, which assumes
//! the default environment, turns `libm`'s test of a negative number for zero into a float
//! compare (`cmpeqsd`, `fcmp`), and `floor(-tiny)` was `-tiny` there.
//! `min` and `max` compare there as every float operation does, a subnormal as a zero, as the
//! wrappers do: the result is the operand the rule picks for those zeros (aarch64's `fcsel`
//! keeps the bits, so equal operands are chosen by the sign there, not combined), or (`minsd`
//! and `maxsd` under `DAZ`) that zero itself; never bits of both operands.

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::types::{F32, F64, I32, I64};
use cranelift_codegen::ir::{InstBuilder, InstructionData, MemFlagsData, Opcode, Value, ValueDef};
use cranelift_codegen::isa::TargetIsa;

use colibri_check::hir::MathFn;

use super::{Em, host};

/// The fraction bits of an `f64`.
const SIG_MASK: u64 = 0x000f_ffff_ffff_ffff;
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

    /// Whether the compare-and-selects of `min` and `max` give an operand as the compare read it
    /// (a subnormal as a zero under `DAZ`): x86-64, where they are `minsd` and `maxsd`
    /// (`Em::select_flushes`).
    pub(in crate::aot) fn select_flushes(isa: &dyn TargetIsa) -> bool {
        isa.triple().architecture.to_string().starts_with("x86_64")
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

    /// The `libm` algorithm on the bits with its branches (see the module documentation).
    fn bits_round(&mut self, k: RoundKind, x: Value) -> Value {
        let ix = self.b.ins().bitcast(I64, MemFlagsData::new(), x);
        let be = self.b.ins().ushr_imm_u(ix, 52);
        let be = self.b.ins().band_imm_u(be, 0x7ff);
        let (big, chk, small, mid, done) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.b.append_block_param(done, F64);
        self.b.set_cold_block(big);
        let huge = self
            .b
            .ins()
            .icmp_imm_u(IntCC::UnsignedGreaterThanOrEqual, be, 1075);
        self.b.ins().brif(huge, big, &[], chk, &[]);
        // `|x| >= 2^52`, an infinity or a NaN: as it is (`round` makes a NaN quiet).
        self.b.switch_to_block(big);
        let r = if k == RoundKind::Round {
            let abs = self.b.ins().band_imm_u(ix, ABS_MASK as i64);
            let is_nan = self
                .b
                .ins()
                .icmp_imm_u(IntCC::UnsignedGreaterThan, abs, INF as i64);
            let quieted = self.b.ins().bor_imm_s(ix, QUIET as i64);
            let r = self.b.ins().select(is_nan, quieted, ix);
            self.b.ins().bitcast(F64, MemFlagsData::new(), r)
        } else {
            x
        };
        self.b.ins().jump(done, &[r.into()]);
        self.b.switch_to_block(chk);
        let below_one = self.b.ins().icmp_imm_u(IntCC::UnsignedLessThan, be, 1023);
        self.b.ins().brif(below_one, small, &[], mid, &[]);
        // `|x| < 1`: the result is a constant (or `x` itself), chosen by branches on the sign and
        // the exponent, as `libm` does: a data dependence on the number would be a latency of
        // the movs and selects in a loop that carries the number (a sawtooth), and the branch is
        // as predictable as the loop.
        self.b.switch_to_block(small);
        let neg = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, ix, 0);
        let c = |em: &mut Self, v: f64| em.b.ins().f64const(v);
        match k {
            RoundKind::Trunc => {
                let (pz, nz) = (c(self, 0.0), c(self, -0.0));
                self.b
                    .ins()
                    .brif(neg, done, &[nz.into()], done, &[pz.into()]);
            }
            RoundKind::Floor => {
                // Positive: `+0.0`; negative: `-1.0`, and `-0.0` stays.
                let pz = c(self, 0.0);
                let negative = self.b.create_block();
                self.b.ins().brif(neg, negative, &[], done, &[pz.into()]);
                self.b.switch_to_block(negative);
                let doubled = self.b.ins().ishl_imm_u(ix, 1);
                let nonzero = self.b.ins().icmp_imm_u(IntCC::NotEqual, doubled, 0);
                let m1 = c(self, -1.0);
                self.b
                    .ins()
                    .brif(nonzero, done, &[m1.into()], done, &[x.into()]);
            }
            RoundKind::Ceil => {
                // Negative: `-0.0`; positive: `1.0`, and `+0.0` stays.
                let nz = c(self, -0.0);
                let positive = self.b.create_block();
                self.b.ins().brif(neg, done, &[nz.into()], positive, &[]);
                self.b.switch_to_block(positive);
                let doubled = self.b.ins().ishl_imm_u(ix, 1);
                let nonzero = self.b.ins().icmp_imm_u(IntCC::NotEqual, doubled, 0);
                let p1 = c(self, 1.0);
                self.b
                    .ins()
                    .brif(nonzero, done, &[p1.into()], done, &[x.into()]);
            }
            RoundKind::Round => {
                // `0.5 <= |x| < 1` gives the sign and 1.0, everything below it the sign alone.
                let half = self.b.create_block();
                let at_least_half = self.b.ins().icmp_imm_u(IntCC::Equal, be, 1022);
                let (pz, nz) = (c(self, 0.0), c(self, -0.0));
                let zero = self.b.create_block();
                self.b.ins().brif(at_least_half, half, &[], zero, &[]);
                self.b.switch_to_block(zero);
                self.b
                    .ins()
                    .brif(neg, done, &[nz.into()], done, &[pz.into()]);
                self.b.switch_to_block(half);
                let (p1, m1) = (c(self, 1.0), c(self, -1.0));
                self.b
                    .ins()
                    .brif(neg, done, &[m1.into()], done, &[p1.into()]);
            }
        }
        // `1 <= |x| < 2^52`: the fraction bits are `m = SIG_MASK >> e`.
        self.b.switch_to_block(mid);
        let e = self.b.ins().iadd_imm_s(be, -1023);
        let sig = self.b.ins().iconst(I64, SIG_MASK as i64);
        let m = self.b.ins().ushr(sig, e);
        let keep = self.b.ins().bnot(m);
        let r = match k {
            RoundKind::Trunc => self.b.ins().band(ix, keep),
            RoundKind::Floor | RoundKind::Ceil => {
                let neg = self.b.ins().sshr_imm_u(ix, 63);
                let towards = if k == RoundKind::Floor {
                    neg
                } else {
                    self.b.ins().bnot(neg)
                };
                let add = self.b.ins().band(m, towards);
                let sum = self.b.ins().iadd(ix, add);
                self.b.ins().band(sum, keep)
            }
            RoundKind::Round => {
                let inc = self.b.ins().iadd_imm_s(m, 1);
                let half = self.b.ins().ushr_imm_u(inc, 1);
                let sum = self.b.ins().iadd(ix, half);
                self.b.ins().band(sum, keep)
            }
        };
        let r = self.b.ins().bitcast(F64, MemFlagsData::new(), r);
        self.b.ins().jump(done, &[r.into()]);
        self.b.switch_to_block(done);
        self.b.block_params(done)[0]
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
        // Under `FZ`, which the plugin layer sets around `process` (design 3.6), the instruction
        // reads a subnormal as a zero: `floor(-tiny)` would be `-0.0`, not `libm`'s `-1.0`.
        let ix = self.b.ins().bitcast(I64, MemFlagsData::new(), x);
        let r = self.subnormal_round(k, ix, false, r);
        // `libm` gives a NaN back as it is; the instruction makes a signaling one quiet.
        let nan = self.b.ins().fcmp(FloatCC::Unordered, x, x);
        self.b.ins().select(nan, x, r)
    }

    /// `r`, the result of `floor` or `ceil` of the float whose bits are `ix` (`single`: an `f32`
    /// in an `I32`, and `r` an `f32`) computed by float instructions, with `libm`'s result for a
    /// subnormal: `floor` of a negative one is `-1.0` and `ceil` of a positive one `1.0`.
    /// Float instructions read a subnormal as a zero of its sign under `FZ` (aarch64) and `DAZ`
    /// (x86-64), which the plugin layer sets around `process` (design 3.6), and so does the
    /// widening of an `f32`; `libm`'s algorithm is on the bits. `trunc` and `round` of a subnormal are
    /// that zero anyway. A compare of the bits, which is off the path of the result's data.
    pub(in crate::aot) fn subnormal_round(
        &mut self,
        k: RoundKind,
        ix: Value,
        single: bool,
        r: Value,
    ) -> Value {
        let floor = match k {
            RoundKind::Floor => true,
            RoundKind::Ceil => false,
            RoundKind::Trunc | RoundKind::Round => return r,
        };
        let one = if floor { -1.0 } else { 1.0 };
        // The subnormals of the sign that rounds away from zero are `lowest..lowest + sig` (`sig`
        // the fraction mask): `ix - lowest < sig`, unsigned.
        let (minus_lowest, sig, one) = if single {
            let lowest: u32 = if floor { 0x8000_0001 } else { 1 };
            (
                i64::from(lowest.wrapping_neg() as i32),
                0x007f_ffff,
                self.b.ins().f32const(one as f32),
            )
        } else {
            let lowest: u64 = if floor { 1 << 63 | 1 } else { 1 };
            (
                lowest.wrapping_neg() as i64,
                SIG_MASK as i64,
                self.b.ins().f64const(one),
            )
        };
        let off = self.b.ins().iadd_imm_s(ix, minus_lowest);
        let tiny = self.b.ins().icmp_imm_u(IntCC::UnsignedLessThan, off, sig);
        self.b.ins().select(tiny, one, r)
    }

    /// Whether `v` is the result of a float constant that is neither zero, nor subnormal, nor a
    /// NaN (a subnormal one would be a zero to the compare under `DAZ` and `FZ`, design 3.6).
    fn nonzero_constant(&self, v: Value, single: bool) -> bool {
        let dfg = &self.b.func.dfg;
        let v = dfg.resolve_aliases(v);
        let ValueDef::Result(inst, _) = dfg.value_def(v) else {
            return false;
        };
        match (single, &dfg.insts[inst]) {
            (
                false,
                InstructionData::UnaryIeee64 {
                    opcode: Opcode::F64const,
                    imm,
                },
            ) => {
                let c = f64::from_bits(imm.bits());
                c.is_normal() || c.is_infinite()
            }
            (
                true,
                InstructionData::UnaryIeee32 {
                    opcode: Opcode::F32const,
                    imm,
                },
            ) => {
                let c = f32::from_bits(imm.bits());
                c.is_normal() || c.is_infinite()
            }
            _ => false,
        }
    }

    /// `min`/`max` as two pseudo-min instructions and an integer combination: `a` is the one
    /// that gives `y` when the compare is false (a NaN, or equal), `b` the one that gives `x`.
    fn min_max_pair(&mut self, min: bool, x: Value, y: Value, single: bool) -> Value {
        let (a, b) = if min {
            let xy = self.b.ins().fcmp(FloatCC::LessThan, x, y);
            let yx = self.b.ins().fcmp(FloatCC::LessThan, y, x);
            (self.b.ins().select(xy, x, y), self.b.ins().select(yx, y, x))
        } else {
            let xy = self.b.ins().fcmp(FloatCC::LessThan, x, y);
            let yx = self.b.ins().fcmp(FloatCC::LessThan, y, x);
            (self.b.ins().select(yx, x, y), self.b.ins().select(xy, y, x))
        };
        let int = if single { I32 } else { I64 };
        let ia = self.b.ins().bitcast(int, MemFlagsData::new(), a);
        let ib = self.b.ins().bitcast(int, MemFlagsData::new(), b);
        // Equal operands: `a | b` (`min`) or `a & b` (`max`) is the zero of the rule's sign for
        // two zeros and the number itself otherwise. Where a compare reads a subnormal as a
        // zero (`DAZ`, `FZ`: design 3.6) two different subnormals are equal too: x86-64's
        // `minsd` and `maxsd` give them as the zeros they were read as, so the combination is
        // still a zero of the rule's sign, but aarch64's `fcsel` gives their bits, which `|`
        // would mix: there `x` (which is `b`) when it has the sign the rule wants, else `y`
        // (`a`), one more instruction (8 % of a clip on x86-64, where it is not needed).
        let both = match (self.select_flushes, min) {
            (true, true) => self.b.ins().bor(ia, ib),
            (true, false) => self.b.ins().band(ia, ib),
            (false, _) => {
                let x_negative = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, ib, 0);
                if min {
                    self.b.ins().select(x_negative, ib, ia)
                } else {
                    self.b.ins().select(x_negative, ia, ib)
                }
            }
        };
        let x_nan = self.b.ins().fcmp(FloatCC::Unordered, x, x);
        let y_nan = self.b.ins().fcmp(FloatCC::Unordered, y, y);
        let r = self.b.ins().select(y_nan, ib, both);
        let r = self.b.ins().select(x_nan, ia, r);
        self.b
            .ins()
            .bitcast(if single { F32 } else { F64 }, MemFlagsData::new(), r)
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
        // A number that is neither zero, nor subnormal, nor a NaN as the second operand
        // (`x.min(1.0).max(-1.0)`, the clip of a sample): a NaN `x` gives the constant, equal values are the same number, and
        // there is no zero to tell apart: one compare and one select (`minsd` or `maxsd` on x86-64,
        // `fcsel` on aarch64). (A constant receiver is a loop-carried value to the builder, which
        // the lowering does not see through: the general sequence.)
        if self.nonzero_constant(y, single) {
            let c = if min {
                self.b.ins().fcmp(FloatCC::LessThan, x, y)
            } else {
                self.b.ins().fcmp(FloatCC::LessThan, y, x)
            };
            return self.b.ins().select(c, x, y);
        }
        self.min_max_pair(min, x, y, single)
    }
}
