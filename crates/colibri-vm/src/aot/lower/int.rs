//! The integer types other than `int`, and `f32`, as values of compiled code (real-time design
//! 6.2, `NarrowNum`): arithmetic, bit operations, conversions and the number methods, with the
//! same results and the same faults as `colibri_core::num`.
//!
//! **Representation.** Every integer is an `i64` in a register ([`super::Kind::Int`]): a narrow
//! type (`i8`, `i16`, `i32`, `u8`, `u16`, `u32`) holds its value sign- or zero-extended (the
//! interpreter's `Value::Int`), and a `u64` its 64 bits (`Value::U64`). The width and the sign are
//! in the instruction, so every operation here takes the [`IntTy`] of its site. An operation on a
//! type narrower than 64 bits is computed exactly in 64 bits (the product of two `u32`s is below
//! 2^64: as an unsigned number it is exact) and checked against the range of the type; `u64`, like
//! `int`, uses the overflow flags of the instruction. An `f32` is an `f32` machine value: single
//! precision operations, one rounding each, as the interpreter's.

use colibri_check::hir::{ArithOp, BitOp, NumMethod};
use colibri_check::types::IntTy;
use colibri_rt_abi::{FAULT_CONVERT, FAULT_DIV_ZERO, FAULT_INTRINSIC, FAULT_OVERFLOW};
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::types::{F32, F64, I8, I16, I32, I64};
use cranelift_codegen::ir::{InstBuilder, MemFlagsData, Value};

use super::{Em, int_range};

impl Em<'_, '_> {
    /// A value outside the range of `ty` (a type narrower than 64 bits, whose value is an exact
    /// `i64`): `x - min` is an unsigned number up to `max - min` when `x` fits, and anything else
    /// (a negative number included) is larger.
    fn outside(&mut self, x: Value, ty: IntTy) -> Value {
        let (min, max) = int_range(ty);
        let shifted = if min == 0 {
            x
        } else {
            self.b.ins().iadd_imm_s(x, min.wrapping_neg())
        };
        let span = self.b.ins().iconst(I64, max.wrapping_sub(min));
        self.b.ins().icmp(IntCC::UnsignedGreaterThan, shifted, span)
    }

    /// At the entry of a root, before anything else: a parameter of `ty` (narrower than 64 bits)
    /// is an `i64` that the host passed, and a value outside the type is the `CONVERT` fault on
    /// the line of the function's declaration. Every operation of this module takes its operands
    /// to be in the range of their type (the register form); a value that is not would give
    /// wrong results, could reach a `sdiv` of `i64::MIN` by `-1` (a hardware trap), and would
    /// leave the interpreter a `Value::Int` that its type cannot hold. A call from compiled code
    /// passes a value that is in range already, so only a root checks.
    pub fn check_root_param(&mut self, ty: IntTy, x: Value) {
        let bad = self.outside(x, ty);
        let blk = self.fault_block(FAULT_CONVERT, self.an.decl_line);
        self.fault_branch(bad, blk, &[]);
    }

    /// `x` reduced to `ty` by wrapping around (two's complement), in the register form of `ty`.
    pub(super) fn wrap_to(&mut self, ty: IntTy, x: Value) -> Value {
        let small = match ty.bits() {
            8 => I8,
            16 => I16,
            32 => I32,
            _ => return x,
        };
        let r = self.b.ins().ireduce(small, x);
        if ty.is_signed() {
            self.b.ins().sextend(I64, r)
        } else {
            self.b.ins().uextend(I64, r)
        }
    }

    /// `x op y` on integers of type `ty`, which overflows or divides by zero as
    /// `colibri_core::num::int_arith` does: the `OVERFLOW` and `DIV_ZERO` faults.
    pub(super) fn int_arith(
        &mut self,
        op: ArithOp,
        ty: IntTy,
        x: Value,
        y: Value,
        pc: usize,
    ) -> Value {
        let wide = ty.bits() == 64;
        match op {
            ArithOp::Add | ArithOp::Sub | ArithOp::Mul if !wide => {
                let r = match op {
                    ArithOp::Add => self.b.ins().iadd(x, y),
                    ArithOp::Sub => self.b.ins().isub(x, y),
                    _ => self.b.ins().imul(x, y),
                };
                let bad = self.outside(r, ty);
                self.fault_if(bad, FAULT_OVERFLOW, pc, &[]);
                r
            }
            ArithOp::Add | ArithOp::Sub | ArithOp::Mul => {
                let (r, of) = match (op, ty.is_signed()) {
                    (ArithOp::Add, true) => self.b.ins().sadd_overflow(x, y),
                    (ArithOp::Sub, true) => self.b.ins().ssub_overflow(x, y),
                    (ArithOp::Add, false) => self.b.ins().uadd_overflow(x, y),
                    (ArithOp::Sub, false) => self.b.ins().usub_overflow(x, y),
                    (_, true) => self.b.ins().smul_overflow(x, y),
                    (_, false) => self.b.ins().umul_overflow(x, y),
                };
                self.fault_if(of, FAULT_OVERFLOW, pc, &[]);
                r
            }
            ArithOp::Div | ArithOp::Rem => {
                let zero = self.b.ins().icmp_imm_s(IntCC::Equal, y, 0);
                self.fault_if(zero, FAULT_DIV_ZERO, pc, &[]);
                if ty.is_signed() {
                    // `MIN / -1` and `MIN % -1` overflow.
                    let (min, _) = int_range(ty);
                    let m1 = self.b.ins().icmp_imm_s(IntCC::Equal, y, -1);
                    let at_min = self.b.ins().icmp_imm_s(IntCC::Equal, x, min);
                    let both = self.b.ins().band(m1, at_min);
                    self.fault_if(both, FAULT_OVERFLOW, pc, &[]);
                    if op == ArithOp::Div {
                        self.b.ins().sdiv(x, y)
                    } else {
                        self.b.ins().srem(x, y)
                    }
                } else if wide {
                    if op == ArithOp::Div {
                        self.b.ins().udiv(x, y)
                    } else {
                        self.b.ins().urem(x, y)
                    }
                } else if op == ArithOp::Div {
                    // Zero-extended operands are not negative: the signed divide is the same.
                    self.b.ins().sdiv(x, y)
                } else {
                    self.b.ins().srem(x, y)
                }
            }
        }
    }

    /// `x op y` for the bitwise operators on integers of type `ty` (`colibri_core::num::int_bit`):
    /// a shift count outside `0..bits` (negative, or any count of an unsigned type that large, as
    /// an unsigned number in the register) is the `INTRINSIC` fault, bits shifted out of `<<` are
    /// lost, `>>` is arithmetic on a signed type and logical on an unsigned one.
    pub(super) fn int_bit(&mut self, op: BitOp, ty: IntTy, x: Value, y: Value, pc: usize) -> Value {
        match op {
            // The sign or zero extension of the operands is the extension of the result.
            BitOp::And => self.b.ins().band(x, y),
            BitOp::Or => self.b.ins().bor(x, y),
            BitOp::Xor => self.b.ins().bxor(x, y),
            BitOp::Shl | BitOp::Shr => {
                let bad = self.b.ins().icmp_imm_u(
                    IntCC::UnsignedGreaterThanOrEqual,
                    y,
                    i64::from(ty.bits()),
                );
                self.fault_if(bad, FAULT_INTRINSIC, pc, &[]);
                if op == BitOp::Shl {
                    let r = self.b.ins().ishl(x, y);
                    self.wrap_to(ty, r)
                } else if ty.is_signed() {
                    self.b.ins().sshr(x, y)
                } else {
                    self.b.ins().ushr(x, y)
                }
            }
        }
    }

    /// `-x` on an integer of type `ty` (`colibri_core::num::int_neg`).
    pub(super) fn int_neg(&mut self, ty: IntTy, x: Value, pc: usize) -> Value {
        if ty.is_signed() && ty.bits() < 64 {
            let r = self.b.ins().ineg(x);
            let bad = self.outside(r, ty);
            self.fault_if(bad, FAULT_OVERFLOW, pc, &[]);
            r
        } else if ty.is_signed() {
            let z = self.b.ins().iconst(I64, 0);
            let (r, of) = self.b.ins().ssub_overflow(z, x);
            self.fault_if(of, FAULT_OVERFLOW, pc, &[]);
            r
        } else {
            // Only zero has a negative that is in range.
            let nonzero = self.b.ins().icmp_imm_s(IntCC::NotEqual, x, 0);
            self.fault_if(nonzero, FAULT_OVERFLOW, pc, &[]);
            x
        }
    }

    /// `~x` on an integer of type `ty` (`colibri_core::num::int_not`).
    pub(super) fn int_not(&mut self, ty: IntTy, x: Value) -> Value {
        let r = self.b.ins().bnot(x);
        if ty.is_signed() || ty.bits() == 64 {
            r
        } else {
            self.wrap_to(ty, r)
        }
    }

    /// `x % y` of two floats of type `ty` (`F64` or `F32`): `fmod`, exact, so the one in the
    /// table (the `libm` crate's) is the interpreter's `%` bit for bit; an `f32` pair is promoted
    /// (exact), and the remainder, which is exact and has the sign of `x`, is demoted (exact).
    pub(super) fn float_rem(&mut self, x: Value, y: Value, single: bool) -> Value {
        let slot = self.ct.slots.fmod;
        if single {
            let (a, b) = (self.b.ins().fpromote(F64, x), self.b.ins().fpromote(F64, y));
            let r = self.table_f2(slot, a, b);
            self.b.ins().fdemote(F32, r)
        } else {
            self.table_f2(slot, x, y)
        }
    }

    // ---- the methods ----

    /// A method of an integer type other than `int` (`colibri_core::num`, `int_method`). `args`
    /// are the receiver and the arguments.
    pub(super) fn int_method(
        &mut self,
        m: NumMethod,
        ty: IntTy,
        args: &[Value],
        pc: usize,
    ) -> Value {
        let a = args[0];
        let unsigned_wide = ty == IntTy::U64;
        match m {
            NumMethod::Abs if ty.is_signed() => {
                if ty.bits() == 64 {
                    return self.int_abs(a, pc);
                }
                let r = self.b.ins().iabs(a);
                let bad = self.outside(r, ty);
                self.fault_if(bad, FAULT_OVERFLOW, pc, &[]);
                r
            }
            NumMethod::Abs => a,
            NumMethod::Min if unsigned_wide => self.b.ins().umin(a, args[1]),
            NumMethod::Max if unsigned_wide => self.b.ins().umax(a, args[1]),
            NumMethod::Min => self.b.ins().smin(a, args[1]),
            NumMethod::Max => self.b.ins().smax(a, args[1]),
            NumMethod::Clamp => {
                let (lo, hi) = (args[1], args[2]);
                let cc = if unsigned_wide {
                    IntCC::UnsignedGreaterThan
                } else {
                    IntCC::SignedGreaterThan
                };
                let empty = self.b.ins().icmp(cc, lo, hi);
                self.fault_if(empty, FAULT_INTRINSIC, pc, &[]);
                if unsigned_wide {
                    let x = self.b.ins().umax(a, lo);
                    self.b.ins().umin(x, hi)
                } else {
                    let x = self.b.ins().smax(a, lo);
                    self.b.ins().smin(x, hi)
                }
            }
            NumMethod::WrappingAdd => {
                let r = self.b.ins().iadd(a, args[1]);
                self.wrap_to(ty, r)
            }
            NumMethod::WrappingSub => {
                let r = self.b.ins().isub(a, args[1]);
                self.wrap_to(ty, r)
            }
            NumMethod::WrappingMul => {
                let r = self.b.ins().imul(a, args[1]);
                self.wrap_to(ty, r)
            }
            NumMethod::SaturatingAdd | NumMethod::SaturatingSub | NumMethod::SaturatingMul => {
                self.int_saturating(m, ty, a, args[1])
            }
            NumMethod::Pow => self.int_pow_ty(ty, a, args[1], pc),
            other => unreachable!("the analysis refused {other:?} on {}", ty.name()),
        }
    }

    /// `x.saturating_add(y)` and the other two, on a type other than `int`.
    fn int_saturating(&mut self, m: NumMethod, ty: IntTy, a: Value, b: Value) -> Value {
        if ty == IntTy::U64 {
            let (v, of, to) = match m {
                NumMethod::SaturatingAdd => {
                    let (v, of) = self.b.ins().uadd_overflow(a, b);
                    (v, of, -1)
                }
                NumMethod::SaturatingSub => {
                    let (v, of) = self.b.ins().usub_overflow(a, b);
                    (v, of, 0)
                }
                _ => {
                    let (v, of) = self.b.ins().umul_overflow(a, b);
                    (v, of, -1)
                }
            };
            let sat = self.b.ins().iconst(I64, to);
            return self.b.ins().select(of, sat, v);
        }
        let (min, max) = int_range(ty);
        let (lo, hi) = (self.b.ins().iconst(I64, min), self.b.ins().iconst(I64, max));
        match (m, ty.is_signed()) {
            // An unsigned product of two `u32`s is below 2^64 and exact as an unsigned number.
            (NumMethod::SaturatingMul, false) => {
                let r = self.b.ins().imul(a, b);
                self.b.ins().umin(r, hi)
            }
            (NumMethod::SaturatingAdd, _) => {
                let r = self.b.ins().iadd(a, b);
                let r = self.b.ins().smin(r, hi);
                self.b.ins().smax(r, lo)
            }
            (NumMethod::SaturatingSub, _) => {
                let r = self.b.ins().isub(a, b);
                let r = self.b.ins().smin(r, hi);
                self.b.ins().smax(r, lo)
            }
            _ => {
                let r = self.b.ins().imul(a, b);
                let r = self.b.ins().smin(r, hi);
                self.b.ins().smax(r, lo)
            }
        }
    }

    /// `a.pow(n)` on a type other than `int` (`colibri_core::num`, `int_pow`): a negative `n` is
    /// the `INTRINSIC` fault, a result outside the type the `OVERFLOW` fault. `0` and `1` (and
    /// `-1`, of a signed type) have a closed form, as the exponent may be huge; any other base
    /// leaves the type within 64 factors.
    fn int_pow_ty(&mut self, ty: IntTy, a: Value, n: Value, pc: usize) -> Value {
        let negative = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, n, 0);
        self.fault_if(negative, FAULT_INTRINSIC, pc, &[]);
        let (head, body, done, special) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.b.append_block_param(head, I64);
        self.b.append_block_param(head, I64);
        self.b.append_block_param(done, I64);
        let one = self.b.ins().iconst(I64, 1);
        let small = if ty.is_signed() {
            // `a` is -1, 0 or 1 when `a + 1` is at most 2 as an unsigned number.
            let up = self.b.ins().iadd_imm_s(a, 1);
            self.b
                .ins()
                .icmp_imm_u(IntCC::UnsignedLessThanOrEqual, up, 2)
        } else {
            self.b
                .ins()
                .icmp_imm_u(IntCC::UnsignedLessThanOrEqual, a, 1)
        };
        self.b
            .ins()
            .brif(small, special, &[], head, &[n.into(), one.into()]);
        self.b.switch_to_block(special);
        let n_zero = self.b.ins().icmp_imm_s(IntCC::Equal, n, 0);
        let n_zero = self.b.ins().uextend(I64, n_zero);
        let odd = self.b.ins().band_imm_u(n, 1);
        let twice = self.b.ins().ishl_imm_u(odd, 1);
        let sign = self.b.ins().isub(one, twice);
        let a_zero = self.b.ins().icmp_imm_s(IntCC::Equal, a, 0);
        let a_one = self.b.ins().icmp_imm_s(IntCC::Equal, a, 1);
        let r = self.b.ins().select(a_one, one, sign);
        let r = self.b.ins().select(a_zero, n_zero, r);
        self.b.ins().jump(done, &[r.into()]);
        self.b.switch_to_block(head);
        let (k, acc) = (self.b.block_params(head)[0], self.b.block_params(head)[1]);
        let more = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThan, k, 0);
        self.b.ins().brif(more, body, &[], done, &[acc.into()]);
        self.b.switch_to_block(body);
        let v = self.int_arith(ArithOp::Mul, ty, acc, a, pc);
        let k = self.b.ins().iadd_imm_s(k, -1);
        self.b.ins().jump(head, &[k.into(), v.into()]);
        self.b.switch_to_block(done);
        self.b.block_params(done)[0]
    }

    /// `x.min(y)` and `x.max(y)` of two `f32`s, as `colibri_core::num`'s `fmin32` and `fmax32`
    /// (a `nan` operand is ignored, the other is the result as it is; for equal zeros the one that
    /// has the sign the method wants), in selects of the operands themselves: the widening that
    /// the `float` functions of the table would need makes a signaling `nan` quiet.
    fn f32_min_max(&mut self, min: bool, x: Value, y: Value) -> Value {
        let x_nan = self.b.ins().fcmp(FloatCC::Unordered, x, x);
        let y_nan = self.b.ins().fcmp(FloatCC::Unordered, y, y);
        let (first, second) = if min {
            (FloatCC::LessThan, FloatCC::GreaterThan)
        } else {
            (FloatCC::GreaterThan, FloatCC::LessThan)
        };
        let x_wins = self.b.ins().fcmp(first, x, y);
        let y_wins = self.b.ins().fcmp(second, x, y);
        let bits = self.b.ins().bitcast(I32, MemFlagsData::new(), x);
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

    /// A method of an `f32` (`colibri_core::num::method`): the operations that are exact in single
    /// precision are the instruction (`abs`, `sqrt`, a compare); `floor`, `ceil` and `round` go
    /// through the table's `f64` functions (the argument widened, the result, which is exact,
    /// narrowed) for a number, and give the `nan` back as `libm::floorf` and the others do;
    /// `min` and `max` are selects of the operands.
    pub(super) fn f32_method(&mut self, m: NumMethod, args: &[Value], pc: usize) -> Value {
        let sl = self.ct.slots;
        let a = args[0];
        match m {
            NumMethod::Abs => self.b.ins().fabs(a),
            NumMethod::Sqrt => self.b.ins().sqrt(a),
            NumMethod::IsNan => self.b.ins().fcmp(FloatCC::Unordered, a, a),
            NumMethod::Clamp => self.float_clamp(a, args[1], args[2], pc),
            NumMethod::Floor | NumMethod::Ceil | NumMethod::Round => {
                let slot = match m {
                    NumMethod::Floor => sl.floor,
                    NumMethod::Ceil => sl.ceil,
                    _ => sl.round,
                };
                let wide = self.b.ins().fpromote(F64, a);
                let r = self.table_f1(slot, wide);
                let r = self.b.ins().fdemote(F32, r);
                // A `nan` does not go through the widening (which would make a signaling one
                // quiet): `libm::floorf` and `ceilf` give it back as it is, `roundf` makes it
                // quiet (it adds a half to it).
                let nan = self.b.ins().fcmp(FloatCC::Unordered, a, a);
                let kept = if m == NumMethod::Round {
                    let bits = self.b.ins().bitcast(I32, MemFlagsData::new(), a);
                    let quiet = self.b.ins().bor_imm_s(bits, 0x0040_0000);
                    self.b.ins().bitcast(F32, MemFlagsData::new(), quiet)
                } else {
                    a
                };
                self.b.ins().select(nan, kept, r)
            }
            NumMethod::Min | NumMethod::Max => self.f32_min_max(m == NumMethod::Min, a, args[1]),
            other => unreachable!("the analysis refused {other:?} on an f32"),
        }
    }
}
