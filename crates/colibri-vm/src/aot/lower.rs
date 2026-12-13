//! The emission: one standalone Cranelift function per source function, from the bytecode and the
//! kinds of [`super::kinds`] (real-time design 7.2 and 7.4).
//!
//! The functions are `extern "C"` in the calling convention of the module's target, take
//! `io: *mut IoBlock` first and then the parameters (a `()` parameter has no machine value), and
//! return the result (nothing for `()`). They have no frame, no `Machine`, no helper call into
//! the Vm and no reference-count update: every reference they hold is a borrow (6.3).
//!
//! **Faults.** A fault writes the record [`colibri_rt_abi::Fault`] into `io.fault` and returns from
//! the function through a cold block that every faulting site of that function and line shares;
//! the function returns a zero value of its return kind. After every call the caller tests
//! `io.fault.code` and returns at once, so a fault unwinds through every compiled frame without
//! running anything (7.4.3).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use colibri_check::hir::{CmpOp, FnId, HostFnId, Lit, MathFn, Num, NumMethod, TypeDefKind};
use colibri_check::types::TypeId;
use colibri_core::value::Value as CoValue;
use colibri_rt_abi::{
    FAULT_BOUNDS, FAULT_DIV_ZERO, FAULT_FROZEN_WRITE, FAULT_HELD_LIST, FAULT_INTRINSIC,
    FAULT_OVERFLOW,
};
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::types::{F64, I8, I32, I64};
use cranelift_codegen::ir::{
    AbiParam, Block, FuncRef, InstBuilder, MemFlagsData, SigRef, Signature, Type, Value,
};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::{FunctionBuilder, Variable};

use super::contract::Contract;
use super::host::{self, Lowering, MathHost};
use super::kinds::{Eff, FnInfo, Kind, Refusal, Reg, Slot};
use crate::bytecode::Op;

/// The Cranelift type of a value of `k`, `None` for `()`.
pub(super) fn cl_type(k: &Kind) -> Option<Type> {
    match k {
        Kind::Unit => None,
        Kind::Int | Kind::Obj(_) | Kind::List(_) => Some(I64),
        Kind::Float => Some(F64),
        Kind::Bool => Some(I8),
    }
}

fn flags() -> MemFlagsData {
    MemFlagsData::trusted()
}

/// The kind of `r` before an instruction, which the analysis checked it has.
fn kind(st: &[Slot], r: Reg) -> &Kind {
    st[usize::from(r)]
        .kind()
        .unwrap_or_else(|| unreachable!("the analysis checked that r{r} has a kind"))
}

/// The class of the object in `r`, which the analysis checked.
fn class_of(st: &[Slot], r: Reg) -> TypeId {
    match kind(st, r) {
        Kind::Obj(t) => *t,
        other => unreachable!("the analysis made r{r} an object, not {other}"),
    }
}

/// Everything the emission of one function needs besides the builder.
pub(super) struct Em<'a, 'b> {
    pub b: FunctionBuilder<'b>,
    pub an: &'a FnInfo<'a>,
    pub ct: Contract,
    /// The first parameter: the address of the `IoBlock`.
    pub io: Value,
    vars: HashMap<(Reg, Type), Variable>,
    blocks: BTreeMap<usize, Block>,
    /// Returns a zero value: every fault block jumps to it.
    fault_ret: Block,
    /// One cold block per fault code and line (see [`Em::fault_block`]).
    fault_blocks: BTreeMap<(u32, u32), Block>,
    /// One cold block per line that completes a fault a run-time function wrote (see
    /// [`Em::call_table`]).
    late_blocks: BTreeMap<u32, Block>,
    funcs: &'a HashMap<FnId, FuncRef>,
    call_conv: CallConv,
    /// Where each shim's slot is: `HOST + index`.
    shims: &'a HashMap<HostFnId, u32>,
    sigs: HashMap<(Vec<Type>, Option<Type>), SigRef>,
}

impl<'a, 'b> Em<'a, 'b> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        b: FunctionBuilder<'b>,
        an: &'a FnInfo<'a>,
        ct: Contract,
        io: Value,
        fault_ret: Block,
        funcs: &'a HashMap<FnId, FuncRef>,
        call_conv: CallConv,
        shims: &'a HashMap<HostFnId, u32>,
    ) -> Self {
        Em {
            b,
            an,
            ct,
            io,
            vars: HashMap::new(),
            blocks: BTreeMap::new(),
            fault_ret,
            fault_blocks: BTreeMap::new(),
            late_blocks: BTreeMap::new(),
            funcs,
            call_conv,
            shims,
            sigs: HashMap::new(),
        }
    }

    fn var(&mut self, r: Reg, ty: Type) -> Variable {
        if let Some(v) = self.vars.get(&(r, ty)) {
            return *v;
        }
        let v = self.b.declare_var(ty);
        self.vars.insert((r, ty), v);
        v
    }

    /// Binds a parameter to its register.
    pub fn bind_param(&mut self, r: Reg, k: &Kind, v: Value) {
        if let Some(t) = cl_type(k) {
            let var = self.var(r, t);
            self.b.def_var(var, v);
        }
    }

    fn get(&mut self, st: &[Slot], r: Reg) -> Value {
        let t = cl_type(kind(st, r)).expect("a value kind");
        let v = self.var(r, t);
        self.b.use_var(v)
    }

    fn set(&mut self, r: Reg, k: &Kind, val: Value) {
        if let Some(t) = cl_type(k) {
            let v = self.var(r, t);
            self.b.def_var(v, val);
        }
    }

    fn block(&self, pc: usize) -> Block {
        self.blocks[&pc]
    }

    // ---- faults ----

    /// The cold block that records a fault of `code` at `line` and returns; one per code and
    /// line of the function. A `BOUNDS` block takes the index and the length and makes `aux` of
    /// them itself, so that the path that does not fault pays nothing for it; every other block
    /// takes nothing (its `aux` is 0).
    fn fault_block(&mut self, code: u32, line: u32) -> Block {
        if let Some(b) = self.fault_blocks.get(&(code, line)) {
            return *b;
        }
        let b = self.b.create_block();
        if code == FAULT_BOUNDS {
            self.b.append_block_param(b, I64);
            self.b.append_block_param(b, I64);
        }
        self.b.set_cold_block(b);
        self.fault_blocks.insert((code, line), b);
        b
    }

    /// `if cond { fault } else { continue }` with the fault at instruction `pc` (`args` are those
    /// of its fault block); the builder is left in the continuation.
    fn fault_if(&mut self, cond: Value, code: u32, pc: usize, args: &[Value]) {
        let blk = self.fault_block(code, self.an.lines[pc]);
        let args: Vec<_> = args.iter().map(|&v| v.into()).collect();
        let cont = self.b.create_block();
        self.b.ins().brif(cond, blk, &args, cont, &[]);
        self.b.switch_to_block(cont);
    }

    /// `aux` of a bounds fault: the length in the high 32 bits (at most `u32::MAX`) and, in the
    /// low 32 bits, the index as an `i32`, saturated (an index beyond the `i32` range reads as
    /// `i32::MIN` or `i32::MAX`, never as an index in range).
    fn bounds_aux(&mut self, index: Value, len: Value) -> Value {
        let lo = self.b.ins().iconst(I64, i64::from(i32::MIN));
        let hi = self.b.ins().iconst(I64, i64::from(i32::MAX));
        let ix = self.b.ins().smax(index, lo);
        let ix = self.b.ins().smin(ix, hi);
        let ix = self.b.ins().band_imm_u(ix, i64::from(u32::MAX));
        let most = self.b.ins().iconst(I64, i64::from(u32::MAX));
        let len = self.b.ins().umin(len, most);
        let len = self.b.ins().ishl_imm_u(len, 32);
        self.b.ins().bor(len, ix)
    }

    /// Fills the fault blocks and the return block (after the last instruction).
    pub fn finish_faults(&mut self) -> Vec<u32> {
        self.b.switch_to_block(self.fault_ret);
        match cl_type(&self.an.ret) {
            None => {
                self.b.ins().return_(&[]);
            }
            Some(t) if t.is_float() => {
                let z = self.b.ins().f64const(0.0);
                self.b.ins().return_(&[z]);
            }
            Some(t) => {
                let z = self.b.ins().iconst(t, 0);
                self.b.ins().return_(&[z]);
            }
        }
        let blocks: Vec<((u32, u32), Block)> =
            self.fault_blocks.iter().map(|(k, v)| (*k, *v)).collect();
        for ((code, line), blk) in blocks {
            self.b.switch_to_block(blk);
            let aux = match *self.b.block_params(blk) {
                [index, len] => self.bounds_aux(index, len),
                _ => self.b.ins().iconst(I64, 0),
            };
            let ct = self.ct;
            let fn_id = self.b.ins().iconst(I32, i64::from(self.an.id.0));
            let line_v = self.b.ins().iconst(I32, i64::from(line));
            let code_v = self.b.ins().iconst(I32, i64::from(code));
            self.b
                .ins()
                .store(flags(), fn_id, self.io, ct.io_fault + ct.io_fault_fn_id);
            self.b
                .ins()
                .store(flags(), line_v, self.io, ct.io_fault + ct.io_fault_line);
            self.b
                .ins()
                .store(flags(), aux, self.io, ct.io_fault + ct.io_fault_aux);
            // The code last: it is what the callers test.
            self.b
                .ins()
                .store(flags(), code_v, self.io, ct.io_fault + ct.io_fault_code);
            self.b.ins().jump(self.fault_ret, &[]);
        }
        // The faults a run-time function wrote (`code` and `aux` are in the block already): the
        // function and the line are this one's.
        let late: Vec<(u32, Block)> = self.late_blocks.iter().map(|(k, v)| (*k, *v)).collect();
        for (line, blk) in &late {
            self.b.switch_to_block(*blk);
            let ct = self.ct;
            let fn_id = self.b.ins().iconst(I32, i64::from(self.an.id.0));
            let line_v = self.b.ins().iconst(I32, i64::from(*line));
            self.b
                .ins()
                .store(flags(), fn_id, self.io, ct.io_fault + ct.io_fault_fn_id);
            self.b
                .ins()
                .store(flags(), line_v, self.io, ct.io_fault + ct.io_fault_line);
            self.b.ins().jump(self.fault_ret, &[]);
        }
        self.fault_blocks
            .keys()
            .map(|(_, line)| *line)
            .chain(late.iter().map(|(line, _)| *line))
            .collect()
    }

    // ---- the run-time table ----

    /// Calls the function in slot `slot` of the `RtTable` of the block (`io.rt`, 7.4.5): the
    /// table and its entries are fixed for the whole call, so their loads are read-only.
    fn call_table(
        &mut self,
        slot: u32,
        params: &[Type],
        ret: Option<Type>,
        args: &[Value],
    ) -> Option<Value> {
        let ro = flags().with_readonly(true);
        let ct = self.ct;
        let rt = self.b.ins().load(I64, ro, self.io, ct.io_rt);
        let fns = self.b.ins().load(I64, ro, rt, ct.rt_fns);
        let f = self.b.ins().load(
            I64,
            ro,
            fns,
            i32::try_from(slot * 8).expect("a slot number"),
        );
        let key = (params.to_vec(), ret);
        let sig = match self.sigs.get(&key) {
            Some(s) => *s,
            None => {
                let mut sig = Signature::new(self.call_conv);
                // A `bool` is one byte; the C ABIs of the targets let the callee assume the
                // caller widened it (to 32 bits on SysV and AAPCS64), so it is zero-extended.
                sig.params.extend(params.iter().map(|t| {
                    if *t == I8 {
                        AbiParam::new(*t).uext()
                    } else {
                        AbiParam::new(*t)
                    }
                }));
                sig.returns.extend(ret.map(AbiParam::new));
                let r = self.b.import_signature(sig);
                self.sigs.insert(key, r);
                r
            }
        };
        let inst = self.b.ins().call_indirect(sig, f, args);
        self.b.inst_results(inst).first().copied()
    }

    /// After a call of a run-time function that may fault: a fault code in the block (the function
    /// wrote the code and `aux`) is completed with this function and line and returned through.
    fn complete_fault_if_any(&mut self, pc: usize) {
        let ct = self.ct;
        let code = self
            .b
            .ins()
            .load(I32, flags(), self.io, ct.io_fault + ct.io_fault_code);
        let line = self.an.lines[pc];
        let late = match self.late_blocks.get(&line) {
            Some(b) => *b,
            None => {
                let b = self.b.create_block();
                self.b.set_cold_block(b);
                self.late_blocks.insert(line, b);
                b
            }
        };
        let cont = self.b.create_block();
        self.b.ins().brif(code, late, &[], cont, &[]);
        self.b.switch_to_block(cont);
    }

    /// A pure one-argument run-time function (`f64 -> f64`).
    fn table_f1(&mut self, slot: u32, x: Value) -> Value {
        self.call_table(slot, &[F64], Some(F64), &[x])
            .expect("a result")
    }

    fn table_f2(&mut self, slot: u32, x: Value, y: Value) -> Value {
        self.call_table(slot, &[F64, F64], Some(F64), &[x, y])
            .expect("a result")
    }

    // ---- numbers: the operations that host functions and methods share ----

    /// `lo > hi || lo is nan || hi is nan` is an empty range: the `INTRINSIC` fault; then Rust's
    /// `f64::clamp` (a `nan` `x` stays one, a zero keeps its sign).
    fn float_clamp(&mut self, x: Value, lo: Value, hi: Value, pc: usize) -> Value {
        let gt = self.b.ins().fcmp(FloatCC::GreaterThan, lo, hi);
        let nlo = self.b.ins().fcmp(FloatCC::Unordered, lo, lo);
        let nhi = self.b.ins().fcmp(FloatCC::Unordered, hi, hi);
        let bad = self.b.ins().bor(gt, nlo);
        let bad = self.b.ins().bor(bad, nhi);
        self.fault_if(bad, FAULT_INTRINSIC, pc, &[]);
        let below = self.b.ins().fcmp(FloatCC::LessThan, x, lo);
        let x = self.b.ins().select(below, lo, x);
        let above = self.b.ins().fcmp(FloatCC::GreaterThan, x, hi);
        self.b.ins().select(above, hi, x)
    }

    fn int_clamp(&mut self, x: Value, lo: Value, hi: Value, pc: usize) -> Value {
        let empty = self.b.ins().icmp(IntCC::SignedGreaterThan, lo, hi);
        self.fault_if(empty, FAULT_INTRINSIC, pc, &[]);
        let x = self.b.ins().smax(x, lo);
        self.b.ins().smin(x, hi)
    }

    /// `abs` of an `int`: the smallest one overflows.
    fn int_abs(&mut self, x: Value, pc: usize) -> Value {
        let min = self.b.ins().icmp_imm_s(IntCC::Equal, x, i64::MIN);
        self.fault_if(min, FAULT_OVERFLOW, pc, &[]);
        self.b.ins().iabs(x)
    }

    /// `math.floor_div(a, b)`: the quotient rounded down.
    fn floor_div(&mut self, a: Value, b: Value, pc: usize) -> Value {
        let zero = self.b.ins().icmp_imm_s(IntCC::Equal, b, 0);
        self.fault_if(zero, FAULT_DIV_ZERO, pc, &[]);
        let m1 = self.b.ins().icmp_imm_s(IntCC::Equal, b, -1);
        let min = self.b.ins().icmp_imm_s(IntCC::Equal, a, i64::MIN);
        let both = self.b.ins().band(m1, min);
        self.fault_if(both, FAULT_OVERFLOW, pc, &[]);
        let q = self.b.ins().sdiv(a, b);
        let r = self.b.ins().srem(a, b);
        let has_r = self.b.ins().icmp_imm_s(IntCC::NotEqual, r, 0);
        let an = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, a, 0);
        let bn = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, b, 0);
        let differ = self.b.ins().bxor(an, bn);
        let down = self.b.ins().band(has_r, differ);
        let down = self.b.ins().uextend(I64, down);
        self.b.ins().isub(q, down)
    }

    /// `math.floor_mod(a, b)`: the remainder with the sign of `b`; `MIN % -1` is `0`.
    fn floor_mod(&mut self, a: Value, b: Value, pc: usize) -> Value {
        let zero = self.b.ins().icmp_imm_s(IntCC::Equal, b, 0);
        self.fault_if(zero, FAULT_DIV_ZERO, pc, &[]);
        // `x % -1` is 0 for every `x`: divide by 1 instead, so `MIN % -1` never reaches the
        // hardware divide.
        let m1 = self.b.ins().icmp_imm_s(IntCC::Equal, b, -1);
        let one = self.b.ins().iconst(I64, 1);
        let d = self.b.ins().select(m1, one, b);
        let r = self.b.ins().srem(a, d);
        let has_r = self.b.ins().icmp_imm_s(IntCC::NotEqual, r, 0);
        let rn = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, r, 0);
        let bn = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, b, 0);
        let differ = self.b.ins().bxor(rn, bn);
        let adjust = self.b.ins().band(has_r, differ);
        let shifted = self.b.ins().iadd(r, b);
        self.b.ins().select(adjust, shifted, r)
    }

    /// A function of the `math` module (`args` are its operands, in order).
    fn math_host(&mut self, m: MathHost, args: &[Value], pc: usize) -> Value {
        let sl = self.ct.slots;
        let a = args[0];
        match m {
            MathHost::Sqrt => self.b.ins().sqrt(a),
            MathHost::Floor => self.table_f1(sl.floor, a),
            MathHost::Ceil => self.table_f1(sl.ceil, a),
            MathHost::Round => self.table_f1(sl.round, a),
            MathHost::Fract => {
                let t = self.table_f1(sl.math[host::math_fn_index(MathFn::Trunc)], a);
                self.b.ins().fsub(a, t)
            }
            MathHost::Radians => {
                let k = self.b.ins().f64const(std::f64::consts::PI / 180.0);
                self.b.ins().fmul(a, k)
            }
            MathHost::Degrees => {
                let k = self.b.ins().f64const(180.0 / std::f64::consts::PI);
                self.b.ins().fmul(a, k)
            }
            MathHost::Signf => {
                // `nan` and zero stay as they are; every other value is `+-1.0`.
                let nan = self.b.ins().fcmp(FloatCC::Unordered, a, a);
                let z = self.b.ins().f64const(0.0);
                let zero = self.b.ins().fcmp(FloatCC::Equal, a, z);
                let keep = self.b.ins().bor(nan, zero);
                let one = self.b.ins().f64const(1.0);
                let signed = self.b.ins().fcopysign(one, a);
                self.b.ins().select(keep, a, signed)
            }
            MathHost::Log => self.table_f2(sl.log, a, args[1]),
            MathHost::Lerp => {
                let d = self.b.ins().fsub(args[1], a);
                let t = self.b.ins().fmul(d, args[2]);
                self.b.ins().fadd(a, t)
            }
            MathHost::IsNan => self.b.ins().fcmp(FloatCC::Unordered, a, a),
            MathHost::IsFinite => {
                let abs = self.b.ins().fabs(a);
                let inf = self.b.ins().f64const(f64::INFINITY);
                self.b.ins().fcmp(FloatCC::LessThan, abs, inf)
            }
            MathHost::Clampf => self.float_clamp(a, args[1], args[2], pc),
            MathHost::IMin => self.b.ins().smin(a, args[1]),
            MathHost::IMax => self.b.ins().smax(a, args[1]),
            MathHost::IClamp => self.int_clamp(a, args[1], args[2], pc),
            MathHost::IAbs => self.int_abs(a, pc),
            MathHost::ISign => {
                let pos = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThan, a, 0);
                let neg = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, a, 0);
                let pos = self.b.ins().uextend(I64, pos);
                let neg = self.b.ins().uextend(I64, neg);
                self.b.ins().isub(pos, neg)
            }
            MathHost::FloorDiv => self.floor_div(a, args[1], pc),
            MathHost::FloorMod => self.floor_mod(a, args[1], pc),
            MathHost::Gcd => {
                let r = self
                    .call_table(sl.gcd, &[I64, I64, I64], Some(I64), &[self.io, a, args[1]])
                    .expect("a result");
                self.complete_fault_if_any(pc);
                r
            }
        }
    }

    /// A numeric method; the operands are the receiver and the arguments.
    fn num_method(&mut self, m: NumMethod, num: Num, args: &[Value], pc: usize) -> Value {
        let sl = self.ct.slots;
        let a = args[0];
        if num == Num::Float {
            return match m {
                NumMethod::Abs => self.b.ins().fabs(a),
                NumMethod::Sqrt => self.b.ins().sqrt(a),
                NumMethod::Floor => self.table_f1(sl.floor, a),
                NumMethod::Ceil => self.table_f1(sl.ceil, a),
                NumMethod::Round => self.table_f1(sl.round, a),
                NumMethod::IsNan => self.b.ins().fcmp(FloatCC::Unordered, a, a),
                NumMethod::Min => self.table_f2(sl.fmin, a, args[1]),
                NumMethod::Max => self.table_f2(sl.fmax, a, args[1]),
                NumMethod::Clamp => self.float_clamp(a, args[1], args[2], pc),
                other => unreachable!("the analysis refused {other:?} on a float"),
            };
        }
        match m {
            NumMethod::Abs => self.int_abs(a, pc),
            NumMethod::Min => self.b.ins().smin(a, args[1]),
            NumMethod::Max => self.b.ins().smax(a, args[1]),
            NumMethod::Clamp => self.int_clamp(a, args[1], args[2], pc),
            NumMethod::WrappingAdd => self.b.ins().iadd(a, args[1]),
            NumMethod::WrappingSub => self.b.ins().isub(a, args[1]),
            NumMethod::WrappingMul => self.b.ins().imul(a, args[1]),
            other => unreachable!("the analysis refused {other:?} on an int"),
        }
    }

    // ---- objects and lists ----

    /// The address of the `Value` of field `idx` of a `t`: a base and an offset.
    fn field_addr(&mut self, o: Value, t: TypeId, idx: usize) -> (Value, i32) {
        let TypeDefKind::Class { fields } = &self.an.prog.types[t.0 as usize].kind else {
            unreachable!("the analysis made it a class")
        };
        let ct = self.ct;
        if ct.fields_inline(fields.len()) {
            (o, ct.class_fields + idx as i32 * ct.value_size)
        } else {
            let block = self
                .b
                .ins()
                .load(I64, flags().with_readonly(true), o, ct.class_fields);
            (block, idx as i32 * ct.value_size)
        }
    }

    /// Reads the `Value` at `base + off` into `d` as a value of kind `k` (nothing for `()`, which
    /// has no machine value). A reference is the address of its object: the pointer the `Value`
    /// holds, plus `rc.data`.
    fn load_payload(&mut self, d: Reg, k: &Kind, base: Value, off: i32) {
        let ct = self.ct;
        let v = match k {
            Kind::Float => self.b.ins().load(F64, flags(), base, off + ct.value_word),
            Kind::Int => self.b.ins().load(I64, flags(), base, off + ct.value_word),
            Kind::Bool => self.b.ins().load(I8, flags(), base, off + ct.value_byte),
            Kind::Obj(_) | Kind::List(_) => {
                let w = self.b.ins().load(I64, flags(), base, off + ct.value_word);
                self.b.ins().iadd_imm_s(w, i64::from(ct.rc_data))
            }
            Kind::Unit => return,
        };
        self.set(d, k, v);
    }

    /// Writes the payload of the scalar `Value` at `base + off`; its tag is already that of the
    /// kind (a scalar replaces a scalar of the same type).
    fn store_payload(&mut self, k: &Kind, base: Value, off: i32, v: Value) {
        let ct = self.ct;
        let at = match k {
            Kind::Float | Kind::Int => off + ct.value_word,
            Kind::Bool => off + ct.value_byte,
            _ => unreachable!("only scalars are written"),
        };
        self.b.ins().store(flags(), v, base, at);
    }

    /// `index >= len` (unsigned: a negative index is out of range too) is a bounds fault.
    fn check_bounds(&mut self, ix: Value, len: Value, pc: usize) {
        let oob = self
            .b
            .ins()
            .icmp(IntCC::UnsignedGreaterThanOrEqual, ix, len);
        self.fault_if(oob, FAULT_BOUNDS, pc, &[ix, len]);
    }

    /// Refuses a write to a list that is frozen or held: one load of the guard's two counters,
    /// zero when the list may be written. The cold path tells the frozen bit from a hold, in the
    /// order of `Guard::violation` (frozen first).
    fn check_list_writable(&mut self, list: Value, pc: usize) {
        let ct = self.ct;
        let g = self.b.ins().load(I64, flags(), list, ct.list_guard);
        let words = self
            .b
            .ins()
            .load(I64, flags(), g, ct.rc_data + ct.guard_iterations);
        let (cold, cont) = (self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(cold);
        self.b.ins().brif(words, cold, &[], cont, &[]);
        self.b.switch_to_block(cold);
        let iterations = self.b.ins().ireduce(I32, words);
        let frozen = self
            .b
            .ins()
            .band_imm_u(iterations, i64::from(ct.guard_frozen_mask));
        let fz = self.fault_block(FAULT_FROZEN_WRITE, self.an.lines[pc]);
        let held = self.fault_block(FAULT_HELD_LIST, self.an.lines[pc]);
        self.b.ins().brif(frozen, fz, &[], held, &[]);
        self.b.switch_to_block(cont);
    }

    // ---- the blocks ----

    /// Creates a block for every instruction control can arrive at other than by falling
    /// through from the one before.
    pub fn make_blocks(&mut self) {
        let an = self.an;
        let mut leaders = BTreeSet::new();
        for (pc, eff) in an.effs.iter().enumerate() {
            let Some(eff) = eff else { continue };
            let jumps = matches!(an.code[pc], Op::Jmp { .. } | Op::Loop { .. });
            if jumps || eff.succs.as_slice() != [pc + 1] {
                leaders.extend(eff.succs.iter().copied());
            }
        }
        for pc in leaders {
            let blk = self.b.create_block();
            self.blocks.insert(pc, blk);
        }
    }

    /// Emits every reachable instruction in order.
    pub fn emit_all(&mut self) -> Result<(), Refusal> {
        let an = self.an;
        let mut terminated = false;
        for pc in 0..an.code.len() {
            let (Some(st), Some(eff)) = (&an.states[pc], &an.effs[pc]) else {
                continue;
            };
            if let Some(blk) = self.blocks.get(&pc).copied() {
                if !terminated {
                    self.b.ins().jump(blk, &[]);
                }
                self.b.switch_to_block(blk);
            } else if terminated {
                return Err(an.refusal(pc, "reached, but no jump leads to it".into()));
            }
            let ended = self.emit(pc, st, eff).map_err(|e| an.refusal(pc, e))?;
            terminated = ended || eff.succs.is_empty();
        }
        Ok(())
    }

    /// Emits instruction `pc`; true when it ended the block.
    fn emit(&mut self, pc: usize, st: &[Slot], eff: &Eff) -> Result<bool, String> {
        let op = self.an.code[pc];
        let jt = |off: i64| (pc as i64 + 1 + off) as usize;
        macro_rules! fbin {
            ($d:expr, $a:expr, $b:expr, $f:ident) => {{
                let x = self.get(st, $a);
                let y = self.get(st, $b);
                let v = self.b.ins().$f(x, y);
                self.set($d, &Kind::Float, v);
            }};
        }
        macro_rules! checked {
            ($d:expr, $x:expr, $y:expr, $f:ident) => {{
                let (v, of) = self.b.ins().$f($x, $y);
                self.fault_if(of, FAULT_OVERFLOW, pc, &[]);
                self.set($d, &Kind::Int, v);
            }};
        }
        macro_rules! icmp {
            ($d:expr, $a:expr, $b:expr, $cc:expr) => {{
                let x = self.get(st, $a);
                let y = self.get(st, $b);
                let v = self.b.ins().icmp($cc, x, y);
                self.set($d, &Kind::Bool, v);
            }};
        }
        macro_rules! fcmp {
            ($d:expr, $a:expr, $b:expr, $cc:expr) => {{
                let x = self.get(st, $a);
                let y = self.get(st, $b);
                let v = self.b.ins().fcmp($cc, x, y);
                self.set($d, &Kind::Bool, v);
            }};
        }
        // Jumps unless `cc(a, y)` holds.
        macro_rules! jmp_not {
            ($y:expr, $a:expr, $cc:expr, $off:expr) => {{
                let x = self.get(st, $a);
                let y = $y;
                let c = self.b.ins().icmp($cc, x, y);
                let (t, f) = (self.block(jt(i64::from($off))), self.block(pc + 1));
                self.b.ins().brif(c, f, &[], t, &[]);
                return Ok(true);
            }};
        }
        match op {
            Op::Step { .. }
            | Op::Mark
            | Op::CheckHooks
            | Op::FoldHooks
            | Op::DropCheck { .. }
            | Op::Drop { .. }
            | Op::DropInert { .. }
            | Op::DropN { .. }
            | Op::LoadUnit { .. } => {}
            Op::Loop { off, .. } | Op::Jmp { off } => {
                let t = self.block(jt(i64::from(off)));
                self.b.ins().jump(t, &[]);
                return Ok(true);
            }
            Op::LoadBool { d, b } => {
                let v = self.b.ins().iconst(I8, i64::from(b));
                self.set(d, &Kind::Bool, v);
            }
            Op::LoadInt { d, i } => {
                let v = self.b.ins().iconst(I64, i64::from(i));
                self.set(d, &Kind::Int, v);
            }
            Op::LoadK { d, k } => match &self.an.chunk.consts[k as usize] {
                CoValue::Int(i) => {
                    let v = self.b.ins().iconst(I64, *i);
                    self.set(d, &Kind::Int, v);
                }
                CoValue::Float(f) => {
                    let v = self.b.ins().f64const(*f);
                    self.set(d, &Kind::Float, v);
                }
                CoValue::Bool(x) => {
                    let v = self.b.ins().iconst(I8, i64::from(*x));
                    self.set(d, &Kind::Bool, v);
                }
                other => return Err(format!("a constant {other:?}")),
            },
            Op::Copy { d, s } | Op::Move { d, s } | Op::StoreLocal { l: d, s } => {
                let k = kind(st, s).clone();
                if cl_type(&k).is_some() {
                    let v = self.get(st, s);
                    self.set(d, &k, v);
                }
            }
            Op::AddI { d, a, b } => {
                let (x, y) = (self.get(st, a), self.get(st, b));
                checked!(d, x, y, sadd_overflow)
            }
            Op::SubI { d, a, b } => {
                let (x, y) = (self.get(st, a), self.get(st, b));
                checked!(d, x, y, ssub_overflow)
            }
            Op::MulI { d, a, b } => {
                let (x, y) = (self.get(st, a), self.get(st, b));
                checked!(d, x, y, smul_overflow)
            }
            Op::AddIK { d, a, i } => {
                let x = self.get(st, a);
                let k = self.b.ins().iconst(I64, i64::from(i));
                checked!(d, x, k, sadd_overflow)
            }
            Op::MulIK { d, a, i } => {
                let x = self.get(st, a);
                let k = self.b.ins().iconst(I64, i64::from(i));
                checked!(d, x, k, smul_overflow)
            }
            Op::NegI { d, a } => {
                let x = self.get(st, a);
                let z = self.b.ins().iconst(I64, 0);
                checked!(d, z, x, ssub_overflow)
            }
            // The compiler emits these only for a divisor that is neither 0 nor -1.
            Op::DivIK { d, a, i } | Op::RemIK { d, a, i } => {
                let x = self.get(st, a);
                let k = self.b.ins().iconst(I64, i64::from(i));
                let v = if matches!(op, Op::DivIK { .. }) {
                    self.b.ins().sdiv(x, k)
                } else {
                    self.b.ins().srem(x, k)
                };
                self.set(d, &Kind::Int, v);
            }
            Op::DivI { d, a, b } | Op::RemI { d, a, b } => {
                let x = self.get(st, a);
                let y = self.get(st, b);
                let zero = self.b.ins().icmp_imm_s(IntCC::Equal, y, 0);
                self.fault_if(zero, FAULT_DIV_ZERO, pc, &[]);
                // `MIN / -1` and `MIN % -1` overflow in the interpreter.
                let m1 = self.b.ins().icmp_imm_s(IntCC::Equal, y, -1);
                let min = self.b.ins().icmp_imm_s(IntCC::Equal, x, i64::MIN);
                let both = self.b.ins().band(m1, min);
                self.fault_if(both, FAULT_OVERFLOW, pc, &[]);
                let v = if matches!(op, Op::DivI { .. }) {
                    self.b.ins().sdiv(x, y)
                } else {
                    self.b.ins().srem(x, y)
                };
                self.set(d, &Kind::Int, v);
            }
            Op::EqIK { d, a, i } => {
                let x = self.get(st, a);
                let v = self.b.ins().icmp_imm_s(IntCC::Equal, x, i64::from(i));
                self.set(d, &Kind::Bool, v);
            }
            Op::NeIK { d, a, i } => {
                let x = self.get(st, a);
                let v = self.b.ins().icmp_imm_s(IntCC::NotEqual, x, i64::from(i));
                self.set(d, &Kind::Bool, v);
            }
            Op::LtI { d, a, b } => icmp!(d, a, b, IntCC::SignedLessThan),
            Op::LeI { d, a, b } => icmp!(d, a, b, IntCC::SignedLessThanOrEqual),
            Op::EqI { d, a, b } => icmp!(d, a, b, IntCC::Equal),
            Op::NeI { d, a, b } => icmp!(d, a, b, IntCC::NotEqual),
            // A comparison of two `bool`s (0 or 1: `false < true`), which the bytecode compiler
            // leaves to the generic operator.
            Op::Binary { d, a, b } => {
                let cc = match self.an.bool_compare(pc)? {
                    CmpOp::Eq => IntCC::Equal,
                    CmpOp::Ne => IntCC::NotEqual,
                    CmpOp::Lt => IntCC::UnsignedLessThan,
                    CmpOp::Le => IntCC::UnsignedLessThanOrEqual,
                    CmpOp::Gt => IntCC::UnsignedGreaterThan,
                    CmpOp::Ge => IntCC::UnsignedGreaterThanOrEqual,
                };
                let (x, y) = (self.get(st, a), self.get(st, b));
                let v = self.b.ins().icmp(cc, x, y);
                self.set(d, &Kind::Bool, v);
            }
            Op::AddF { d, a, b } => fbin!(d, a, b, fadd),
            Op::SubF { d, a, b } => fbin!(d, a, b, fsub),
            Op::MulF { d, a, b } => fbin!(d, a, b, fmul),
            Op::DivF { d, a, b } => fbin!(d, a, b, fdiv),
            Op::NegF { d, a } => {
                let x = self.get(st, a);
                let v = self.b.ins().fneg(x);
                self.set(d, &Kind::Float, v);
            }
            Op::LtF { d, a, b } => fcmp!(d, a, b, FloatCC::LessThan),
            Op::LeF { d, a, b } => fcmp!(d, a, b, FloatCC::LessThanOrEqual),
            Op::EqF { d, a, b } => fcmp!(d, a, b, FloatCC::Equal),
            Op::NeF { d, a, b } => fcmp!(d, a, b, FloatCC::NotEqual),
            Op::Not { d, a } => {
                let x = self.get(st, a);
                let v = self.b.ins().bxor_imm_s(x, 1);
                self.set(d, &Kind::Bool, v);
            }
            Op::JmpIf { r, off } => {
                let c = self.get(st, r);
                let (t, f) = (self.block(jt(i64::from(off))), self.block(pc + 1));
                self.b.ins().brif(c, t, &[], f, &[]);
                return Ok(true);
            }
            Op::JmpIfNot { r, off } => {
                let c = self.get(st, r);
                let (t, f) = (self.block(jt(i64::from(off))), self.block(pc + 1));
                self.b.ins().brif(c, f, &[], t, &[]);
                return Ok(true);
            }
            Op::JmpNotLtI { a, b, off } => jmp_not!(self.get(st, b), a, IntCC::SignedLessThan, off),
            Op::JmpNotLeI { a, b, off } => {
                jmp_not!(self.get(st, b), a, IntCC::SignedLessThanOrEqual, off)
            }
            Op::JmpNotEqI { a, b, off } => jmp_not!(self.get(st, b), a, IntCC::Equal, off),
            Op::JmpNotNeI { a, b, off } => jmp_not!(self.get(st, b), a, IntCC::NotEqual, off),
            Op::JmpNotLtIK { a, k, off } => {
                jmp_not!(
                    self.b.ins().iconst(I64, i64::from(k)),
                    a,
                    IntCC::SignedLessThan,
                    off
                )
            }
            Op::JmpNotLeIK { a, k, off } => {
                jmp_not!(
                    self.b.ins().iconst(I64, i64::from(k)),
                    a,
                    IntCC::SignedLessThanOrEqual,
                    off
                )
            }
            Op::JmpNotGtIK { a, k, off } => {
                jmp_not!(
                    self.b.ins().iconst(I64, i64::from(k)),
                    a,
                    IntCC::SignedGreaterThan,
                    off
                )
            }
            Op::JmpNotGeIK { a, k, off } => {
                jmp_not!(
                    self.b.ins().iconst(I64, i64::from(k)),
                    a,
                    IntCC::SignedGreaterThanOrEqual,
                    off
                )
            }
            Op::JmpNotEqIK { a, k, off } => {
                jmp_not!(self.b.ins().iconst(I64, i64::from(k)), a, IntCC::Equal, off)
            }
            Op::JmpNotNeIK { a, k, off } => {
                jmp_not!(
                    self.b.ins().iconst(I64, i64::from(k)),
                    a,
                    IntCC::NotEqual,
                    off
                )
            }
            Op::ForRangeNext { i, end, off, .. } => {
                // `i < end` held before the step, so `i + 1` cannot overflow.
                let x = self.get(st, i);
                let e = self.get(st, end);
                let n = self.b.ins().iadd_imm_s(x, 1);
                self.set(i, &Kind::Int, n);
                let c = self.b.ins().icmp(IntCC::SignedLessThan, n, e);
                let (t, f) = (self.block(jt(i64::from(off))), self.block(pc + 1));
                self.b.ins().brif(c, t, &[], f, &[]);
                return Ok(true);
            }
            Op::ForRangeNextIncl { i, end, off, .. } => {
                // An inclusive range must not step past its end (it may be `i64::MAX`): at the
                // end the counter stays where it is, as in the interpreter, and the wrapped sum
                // is not used.
                let x = self.get(st, i);
                let e = self.get(st, end);
                let done = self.b.ins().icmp(IntCC::Equal, x, e);
                let step = self.b.ins().iadd_imm_s(x, 1);
                let n = self.b.ins().select(done, x, step);
                self.set(i, &Kind::Int, n);
                let (t, f) = (self.block(jt(i64::from(off))), self.block(pc + 1));
                self.b.ins().brif(done, f, &[], t, &[]);
                return Ok(true);
            }
            Op::TestInt { r, k } => {
                let x = self.get(st, r);
                let c = self.b.ins().icmp_imm_s(IntCC::Equal, x, i64::from(k));
                let (pass, fail) = (self.block(eff.succs[0]), self.block(eff.succs[1]));
                self.b.ins().brif(c, pass, &[], fail, &[]);
                return Ok(true);
            }
            Op::TestLit { r, site } => {
                // A test whose outcome the analysis knows (a `bool` that an earlier arm tested)
                // has one successor: the next instruction, or the arm after the `Jmp`.
                if let [to] = eff.succs[..] {
                    if to == pc + 1 {
                        return Ok(false);
                    }
                    let t = self.block(to);
                    self.b.ins().jump(t, &[]);
                    return Ok(true);
                }
                let x = self.get(st, r);
                let c = match self.an.test_lit(site)? {
                    Lit::Bool(b) => self.b.ins().icmp_imm_s(IntCC::Equal, x, i64::from(*b)),
                    Lit::Int(i) => self.b.ins().icmp_imm_s(IntCC::Equal, x, *i),
                    other => return Err(format!("a pattern on the literal {other:?}")),
                };
                let (pass, fail) = (self.block(eff.succs[0]), self.block(eff.succs[1]));
                self.b.ins().brif(c, pass, &[], fail, &[]);
                return Ok(true);
            }
            Op::Call { d, base, site } => {
                let f = self.an.call_site(site)?;
                let callee = &self.an.prog.fns[f.0 as usize];
                let mut args = vec![self.io];
                for k in 0..callee.sig.params.len() {
                    let r = base + k as u16;
                    if cl_type(kind(st, r)).is_some() {
                        args.push(self.get(st, r));
                    }
                }
                let fr = self.funcs[&f];
                let inst = self.b.ins().call(fr, &args);
                let res = self.b.inst_results(inst).to_vec();
                if let Some(v) = res.first() {
                    let ret = &eff.defs.last().expect("the result's kind").1;
                    self.set(d, ret, *v);
                }
                let ct = self.ct;
                let code = self
                    .b
                    .ins()
                    .load(I32, flags(), self.io, ct.io_fault + ct.io_fault_code);
                let cont = self.b.create_block();
                self.b.ins().brif(code, self.fault_ret, &[], cont, &[]);
                self.b.switch_to_block(cont);
            }
            Op::Return { s } | Op::ReturnCopy { s } => {
                if cl_type(&self.an.ret).is_some() {
                    let v = self.get(st, s);
                    self.b.ins().return_(&[v]);
                } else {
                    self.b.ins().return_(&[]);
                }
                return Ok(true);
            }
            Op::ReturnUnit => {
                self.b.ins().return_(&[]);
                return Ok(true);
            }
            Op::ListLen { d, l } => {
                let p = self.get(st, l);
                let n = self.b.ins().load(I64, flags(), p, self.ct.list_len);
                self.set(d, &Kind::Int, n);
            }
            Op::ListGetAt { d, l, i } => {
                let p = self.get(st, l);
                let ix = self.get(st, i);
                let len = self.b.ins().load(I64, flags(), p, self.ct.list_len);
                self.check_bounds(ix, len, pc);
                let buf = self.b.ins().load(I64, flags(), p, self.ct.list_ptr);
                let a = self.b.ins().imul_imm_s(ix, i64::from(self.ct.value_size));
                let addr = self.b.ins().iadd(buf, a);
                let k = eff.defs[0].1.clone();
                self.load_payload(d, &k, addr, 0);
            }
            Op::ListSetAt { l, i, v } => {
                let p = self.get(st, l);
                let ix = self.get(st, i);
                let val = self.get(st, v);
                let k = kind(st, v).clone();
                // The guard first, then the index, as `ListObj::assign` does.
                self.check_list_writable(p, pc);
                let len = self.b.ins().load(I64, flags(), p, self.ct.list_len);
                self.check_bounds(ix, len, pc);
                let buf = self.b.ins().load(I64, flags(), p, self.ct.list_ptr);
                let a = self.b.ins().imul_imm_s(ix, i64::from(self.ct.value_size));
                let addr = self.b.ins().iadd(buf, a);
                self.store_payload(&k, addr, 0, val);
            }
            Op::ObjGet { d, o, idx } => {
                let t = class_of(st, o);
                let ov = self.get(st, o);
                let (base, off) = self.field_addr(ov, t, usize::from(idx));
                let k = eff.defs[0].1.clone();
                self.load_payload(d, &k, base, off);
            }
            Op::PlaceGet { d, a, .. } => {
                let idx = self.an.field_place(pc)?;
                let t = class_of(st, a);
                let ov = self.get(st, a);
                let (base, off) = self.field_addr(ov, t, idx);
                let k = eff.defs[0].1.clone();
                self.load_payload(d, &k, base, off);
            }
            Op::PlaceSet { a, v, .. } => {
                let idx = self.an.field_place(pc)?;
                let t = class_of(st, a);
                let k = kind(st, v).clone();
                let ov = self.get(st, a);
                let val = self.get(st, v);
                // A frozen object (a `const`, or the copy of a `Shared`) refuses every write.
                let fz = self.b.ins().load(I8, flags(), ov, self.ct.class_frozen);
                self.fault_if(fz, FAULT_FROZEN_WRITE, pc, &[]);
                let (base, off) = self.field_addr(ov, t, idx);
                self.store_payload(&k, base, off, val);
            }
            Op::Math { f, d, a, b } => {
                let slot = self.ct.slots.math[host::math_fn_index(f)];
                let x = self.get(st, a);
                let v = if f.arity() == 2 {
                    let y = self.get(st, b);
                    self.table_f2(slot, x, y)
                } else {
                    self.table_f1(slot, x)
                };
                self.set(d, &Kind::Float, v);
            }
            Op::CallHost { d, base, site } => {
                let call = host::host_call(self.an.prog, &self.an.chunk, site)?;
                let mut args = Vec::new();
                for k in 0..call.params.len() {
                    args.push(self.get(st, base + k as u16));
                }
                match call.lowering {
                    Lowering::Math(m) => {
                        let v = self.math_host(m, &args, pc);
                        self.set(d, &call.ret, v);
                    }
                    Lowering::Shim => {
                        let slot = self.ct.slots.host + self.shims[&call.id];
                        let mut params = vec![I64];
                        params.extend(call.params.iter().filter_map(cl_type));
                        let mut all = vec![self.io];
                        all.extend(args);
                        let r = self.call_table(slot, &params, cl_type(&call.ret), &all);
                        if let Some(v) = r {
                            self.set(d, &call.ret, v);
                        }
                        self.complete_fault_if_any(pc);
                    }
                }
            }
            Op::Intrinsic { d, base, site } => {
                let call = host::num_call(&self.an.chunk, site)?;
                let mut args = Vec::new();
                for k in 0..call.params.len() {
                    args.push(self.get(st, base + k as u16));
                }
                let v = self.num_method(call.m, call.num, &args, pc);
                self.set(d, &call.ret, v);
            }
            other => return Err(format!("this instruction has no compiled form: {other:?}")),
        }
        Ok(false)
    }
}

/// Whether a function of the `math` module is lowered through the table (and so adds the run-time
/// functions' stack to the bound).
pub(super) fn math_host_uses_table(m: MathHost) -> bool {
    matches!(
        m,
        MathHost::Floor
            | MathHost::Ceil
            | MathHost::Round
            | MathHost::Fract
            | MathHost::Log
            | MathHost::Gcd
    )
}

/// The same for a numeric method.
pub(super) fn num_method_uses_table(m: NumMethod, num: Num) -> bool {
    num == Num::Float
        && matches!(
            m,
            NumMethod::Floor | NumMethod::Ceil | NumMethod::Round | NumMethod::Min | NumMethod::Max
        )
}
