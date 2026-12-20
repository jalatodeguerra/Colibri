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

use colibri_check::hir::{
    ArithOp, BinOp, Builtin, CmpOp, FnId, GlobalId, HostFnId, Lit, MathFn, Num, NumMethod, Operand,
    TypeDefKind, UnOp,
};
use colibri_check::types::{IntTy, TypeId};
use colibri_core::buf::ElemKind;
use colibri_core::value::Value as CoValue;
use colibri_rt_abi::{
    ELEM_F32, ELEM_F64, ELEM_I32, ELEM_I64, ELEM_U8, FAULT_ASSERT, FAULT_BOUNDS, FAULT_BUDGET,
    FAULT_CONVERT, FAULT_DISPATCH, FAULT_DIV_ZERO, FAULT_FROZEN_WRITE, FAULT_HELD_LIST,
    FAULT_INTRINSIC, FAULT_OVERFLOW, FAULT_PANIC, ShimTy,
};
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::types::{F32, F64, I8, I16, I32, I64};
use cranelift_codegen::ir::{
    AbiParam, AliasRegionData, AtomicRmwOp, Block, FuncRef, GlobalValue, InstBuilder, MemFlagsData,
    SigRef, Signature, StackSlotData, StackSlotKind, Type, Value,
};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::{FunctionBuilder, Variable};

mod int;
mod round;
mod vector;

use super::promote;
use round::RoundKind;
#[cfg(test)]
pub use round::RoundMode;

use super::ConstSite;
use super::contract::Contract;
use super::fold::Folded;
use super::host::{self, Conv, IntrinsicCall, Lowering, MathHost};
use super::kinds::{
    Eff, FnInfo, Handle, Kind, RangeTest, Refusal, Reg, RingElem, Slot, ring_fields,
};
use crate::bytecode::{BufKind, Op, SyncKind};
use colibri_check::hir::IoAccessor;

/// The Cranelift types of the machine values of a value of `k`: none for `()`, three for a
/// buffer (address, length, frozen byte), two for a `str` (address, length), one for every other
/// kind.
pub(super) fn cl_types(k: &Kind) -> Vec<Type> {
    match k {
        Kind::Unit | Kind::Io(_) => vec![],
        Kind::Int
        | Kind::Obj(_)
        | Kind::Opt(_)
        | Kind::OptSome(_)
        | Kind::Dyn(_)
        | Kind::List(_)
        | Kind::Sync(_)
        | Kind::Ring(_)
        | Kind::Slot(_) => vec![I64],
        Kind::Float => vec![F64],
        Kind::F32 => vec![F32],
        Kind::Bool => vec![I8],
        Kind::Buf(_) => vec![I64, I64, I8],
        Kind::Str(_) => vec![I64, I64],
    }
}

/// The Cranelift type of a value of `k` that has exactly one machine value, `None` for `()`.
fn cl_type(k: &Kind) -> Option<Type> {
    match cl_types(k).as_slice() {
        [] => None,
        [t] => Some(*t),
        _ => unreachable!("{k} has several machine values"),
    }
}

/// The three machine values of a buffer.
#[derive(Clone, Copy)]
struct View {
    ptr: Value,
    len: Value,
    frozen: Value,
}

impl View {
    fn of(parts: &[Value]) -> View {
        match *parts {
            [ptr, len, frozen] => View { ptr, len, frozen },
            _ => unreachable!("a buffer has three machine values"),
        }
    }
}

/// The register-class mem flags of an element access: no trap (the index was checked), not
/// aligned (a host's pointer is aligned to the element by its contract, not by ours), and above
/// all neither `readonly` nor `can_move` and in no alias region: the same memory may be an input
/// and an output (design 3.3).
fn elem_flags() -> MemFlagsData {
    MemFlagsData::new().with_notrap()
}

/// The number of an element kind in the kernels' argument.
fn kernel_elem(e: ElemKind) -> u32 {
    match e {
        ElemKind::F32 => ELEM_F32,
        ElemKind::F64 => ELEM_F64,
        ElemKind::I32 => ELEM_I32,
        ElemKind::I64 => ELEM_I64,
        ElemKind::U8 => ELEM_U8,
    }
}

fn flags() -> MemFlagsData {
    MemFlagsData::trusted()
}

/// The flags of a `readonly` load (a field block, a list header, a const table entry). It is
/// never `can_move`: the promotion pass rebuilds a `readonly` load before a loop without asking
/// where it was (module documentation of `promote`, "Speculation"), which is sound only because
/// a load that the optimiser could hoist past the test guarding it is never `readonly` here.
fn ro_flags() -> MemFlagsData {
    let f = flags().with_readonly(true);
    debug_assert!(
        !f.can_move(),
        "a readonly load of the lowering is never `can_move`"
    );
    f
}

/// The bytes of an element of `el`.
fn el_size(el: ElemKind) -> i64 {
    match el {
        ElemKind::F32 | ElemKind::I32 => 4,
        ElemKind::F64 | ElemKind::I64 => 8,
        ElemKind::U8 => 1,
    }
}

/// The smallest and the largest value of an integer type that has values in a register (not
/// `u64`).
fn int_range(ty: IntTy) -> (i64, i64) {
    (ty.min() as i64, ty.max() as i64)
}

/// The signed condition of a comparison.
fn signed_cc(c: CmpOp) -> IntCC {
    match c {
        CmpOp::Eq => IntCC::Equal,
        CmpOp::Ne => IntCC::NotEqual,
        CmpOp::Lt => IntCC::SignedLessThan,
        CmpOp::Le => IntCC::SignedLessThanOrEqual,
        CmpOp::Gt => IntCC::SignedGreaterThan,
        CmpOp::Ge => IntCC::SignedGreaterThanOrEqual,
    }
}

/// The unsigned condition of a comparison (of `bool`s and `u64`s).
fn unsigned_cc(c: CmpOp) -> IntCC {
    match c {
        CmpOp::Eq => IntCC::Equal,
        CmpOp::Ne => IntCC::NotEqual,
        CmpOp::Lt => IntCC::UnsignedLessThan,
        CmpOp::Le => IntCC::UnsignedLessThanOrEqual,
        CmpOp::Gt => IntCC::UnsignedGreaterThan,
        CmpOp::Ge => IntCC::UnsignedGreaterThanOrEqual,
    }
}

/// The kind of the value an `Atomic[T]` holds.
fn kind_of_cell(h: Handle) -> Kind {
    match h {
        Handle::Bool => Kind::Bool,
        Handle::Int => Kind::Int,
        Handle::Float => Kind::Float,
        Handle::Params => unreachable!("a table has no cell"),
    }
}

/// The kind of an element in a register (see [`kinds::elem_kind`]).
fn elem_kind_of(el: ElemKind) -> Kind {
    super::kinds::elem_kind(el)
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
    vars: HashMap<(Reg, u8, Type), Variable>,
    blocks: BTreeMap<usize, Block>,
    /// Returns a zero value: every fault block jumps to it.
    fault_ret: Block,
    /// One cold block per fault code, line and `aux` (see [`Em::fault_block`]).
    fault_blocks: BTreeMap<(u32, u32, u32), Block>,
    /// One cold block per line that completes a fault a run-time function wrote (see
    /// [`Em::call_table`]).
    late_blocks: BTreeMap<u32, Block>,
    funcs: &'a HashMap<FnId, FuncRef>,
    call_conv: CallConv,
    /// Where each shim's slot is: `HOST + index`.
    shims: &'a HashMap<HostFnId, u32>,
    sigs: HashMap<(Vec<AbiParam>, Option<AbiParam>), SigRef>,
    /// The index of each message of a `panic` or an `assert` in the object's table of literals.
    literals: &'a HashMap<String, u32>,
    /// How each module value the call graph reads is read: folded, or from the const table.
    consts: &'a HashMap<GlobalId, ConstSite>,
    /// The read-only bytes of each string literal that the function loads as a `str`, as a global
    /// value of this function (the object defines the data; see `compile_with`).
    strs: &'a HashMap<String, GlobalValue>,
    /// Whether the loops charge `io.budget` (see [`Em::charge`]).
    pub budget: bool,
    /// Hook mode (design 7.6, `Options::tsan`): the sanitizer's hooks before every access of heap
    /// memory and around every function.
    pub tsan: bool,
    /// Whether the memory accesses carry the tags of the promotion pass ([`promote`]): on when the
    /// pass runs, never in hook mode.
    pub promote: bool,
    /// How `floor`, `ceil`, `trunc`, `round`, `min` and `max` of floats are lowered (see
    /// [`round`]).
    pub round: round::RoundLowering,
    /// Whether a float compare-and-select gives the operand as the compare read it, a subnormal
    /// as a zero under `DAZ` (x86-64's `minsd` and `maxsd`); `min` and `max` combine the bits
    /// of equal operands only then (see [`round`]).
    pub select_flushes: bool,
    /// Whether any call through the table was emitted (the stack bound counts the run-time
    /// functions below a frame that made one).
    pub table_used: bool,
    /// The fixed slots (`0..slot::HOST`) a call through the table named, one bit each (the
    /// layout of the object record's slot mask).
    pub slots_used: [u64; colibri_rt_abi::object::SLOT_MASK_WORDS],
    /// Whether the idiom vectorizer is on (see [`vector`]).
    pub vectorize: bool,
    /// The line of the guard of every loop that was vectorized.
    pub vectorized: Vec<u32>,
    /// Tests only (see `Options::vector_probe`).
    #[cfg(test)]
    pub vector_probe: Option<usize>,
    /// Tests only (see `Options::mutation`).
    #[cfg(test)]
    pub mutation: Mutation,
}

/// Tests only: a deliberate defect of the lowering, to show that the differential harness sees
/// one (the positive controls of design 7.6: with the operands of `SubF` swapped the harness of
/// M0-d reported 125 mismatches). [`Options::mutation`] switches one on; the default is none.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mutation {
    #[default]
    None,
    /// `a - b` of floats is `b - a`.
    SwapSubF,
    /// `a < b` of ints is `a <= b`.
    LtAsLe,
    /// A write of a scalar field is not made (the result of a call is right, the state is not).
    SkipFieldStore,
    /// A write to a frozen object is not refused.
    NoFrozenCheck,
    /// The `aux` of every fault record is one more than it should be.
    WrongAux,
    /// The line of every fault record is the next one.
    WrongLine,
    /// A `Ring` push or pop does not release its index to the other side in hook mode: the
    /// `__tsan_release` annotation is left out (the instruction is the same), so TSan sees the
    /// slot data handed over with no edge. The positive control of the ring's TSan test.
    RingNoRelease,
    /// A `Ring` push writes the slot but never publishes the index (the queue stays empty).
    RingNoPublish,
    /// A `Ring` push ignores a full ring and overwrites the oldest slot.
    RingIgnoreFull,
    /// A `BufferSlot`'s `current()` is a view of the first half of the buffer (the length
    /// halved: wrong, and still in bounds).
    SlotShortView,
    /// A `BufferSlot`'s `swapped()` answers the opposite.
    SlotSwappedInverted,
    /// The calls of the math wrappers are not tagged pure (row 19): the promotion pass sees a
    /// barrier in every one. The results do not change, the promoted fields drop: the positive
    /// control of the generator's math calls in field loops.
    MathNotPure,
    /// A test of `some` never holds (and one of `none` always does): a `some` takes the `none` arm.
    /// (Not the inverse, which would unpack 0.)
    OptionNeverSome,
    /// A field or an element of type `Option[C]` is always read as `none`.
    OptionAlwaysNone,
    /// `==` of two `str`s answers `!=`, and the other way round.
    StrEqInverted,
    /// Both `str`s of a comparison are read as long as the shorter: a prefix equals the whole.
    StrIgnoresLength,
    /// A `str` that a field or a list element holds is read one byte long.
    StrReadShort,
    /// The payload of a `some` is not marked for the promotion pass (see `Op::Unpack`): a loop
    /// that tests an `Option` that it did not make gets fields promoted through a base that may
    /// be 0.
    OptionNoMarker,
}

/// Whether `min` and `max` may combine the bits of equal operands on `isa` ([`Em::select_flushes`]).
pub(super) fn select_flushes(isa: &dyn cranelift_codegen::isa::TargetIsa) -> bool {
    round::RoundLowering::select_flushes(isa)
}

/// How the rounding functions and `min` and `max` of floats are lowered for `isa` under `options`.
pub(super) fn round_lowering(
    isa: &dyn cranelift_codegen::isa::TargetIsa,
    #[allow(unused_variables)] options: &super::Options,
) -> round::RoundLowering {
    #[cfg(test)]
    return round::RoundLowering::with_mode(isa, options.round);
    #[cfg(not(test))]
    round::RoundLowering::of(isa)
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
        literals: &'a HashMap<String, u32>,
        consts: &'a HashMap<GlobalId, ConstSite>,
        strs: &'a HashMap<String, GlobalValue>,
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
            literals,
            consts,
            strs,
            budget: true,
            tsan: false,
            promote: false,
            round: round::RoundLowering::Table,
            select_flushes: false,
            table_used: false,
            slots_used: [0; colibri_rt_abi::object::SLOT_MASK_WORDS],
            vectorize: true,
            vectorized: Vec::new(),
            #[cfg(test)]
            vector_probe: None,
            #[cfg(test)]
            mutation: Mutation::None,
        }
    }

    /// `fl` tagged for the promotion pass with `tag` (an alias region, see [`super::promote`]);
    /// `fl` itself when the pass is off or there is no tag.
    pub(super) fn tagged(&mut self, fl: MemFlagsData, tag: Option<u32>) -> MemFlagsData {
        let Some(user_id) = tag.filter(|_| self.promote) else {
            return fl;
        };
        let region = self.b.func.dfg.alias_regions.insert(AliasRegionData {
            user_id,
            description: "colibri promote".into(),
        });
        fl.with_alias_region(Some(region))
    }

    /// The flags of an access to field `idx` of class `t`.
    fn field_flags(&mut self, t: TypeId, idx: usize) -> MemFlagsData {
        self.tagged(flags(), promote::field_tag(t, idx))
    }

    /// The flags of an access to the cells or the guard of a list.
    fn list_flags(&mut self) -> MemFlagsData {
        self.tagged(flags(), Some(promote::LIST))
    }

    /// The flags of an access to the elements of a buffer.
    pub(super) fn elem_flags(&mut self) -> MemFlagsData {
        self.tagged(elem_flags(), Some(promote::ELEM))
    }

    /// The flags of an access to the cells of a `BufferSlot`.
    fn sync_flags(&mut self) -> MemFlagsData {
        self.tagged(flags(), Some(promote::SYNC))
    }

    /// A load of heap memory (what the Vm can also reach: class fields, field blocks, list headers
    /// and elements, guard words, buffer headers and elements, sync payload words). In hook mode
    /// ([`Em::tsan`]) it is preceded by the sanitizer's `__tsan_read<N>` through the table, as
    /// `-fsanitize=thread` precedes every access of instrumented code (design 7.6); otherwise it
    /// is the load, and nothing else. Loads of the `IoBlock`, its tables (the const table, the
    /// `RtTable`) and the atomic words of `Atomic`/`ParamValues` go through `self.b` directly:
    /// see [`Em::hook`].
    fn ld(&mut self, ty: Type, fl: MemFlagsData, base: Value, off: i32) -> Value {
        self.hook(false, ty.bytes(), base, off);
        self.b.ins().load(ty, fl, base, off)
    }

    /// A store to heap memory, hooked like [`Em::ld`].
    fn st(&mut self, fl: MemFlagsData, v: Value, base: Value, off: i32) {
        let ty = self.b.func.dfg.value_type(v);
        self.hook(true, ty.bytes(), base, off);
        self.b.ins().store(fl, v, base, off);
    }

    /// In hook mode: the call of `__tsan_read<bytes>` or `__tsan_write<bytes>` on `base + off`
    /// (for 16 bytes, `__tsan_unaligned_read16`/`write16`: a vector access is aligned to its
    /// element only; every narrower access is at a multiple of its size).
    ///
    /// Not hooked, on purpose: (1) the `IoBlock` and the tables it points at (const table,
    /// `RtTable`): the audio thread's own scratch and tables that nothing writes while the graph
    /// is live (the hooks are reached through the table, so hooking the table would recurse);
    /// (2) the stack of compiled code (spills; no load of it is a Cranelift `load` of ours);
    /// (3) the **atomic** accesses of `Atomic` and `ParamValues` cells, which are `atomic_*`
    /// instructions: a plain `__tsan_read8` before an atomic load would be reported against the
    /// Vm thread's atomic store of the same cell, a race that is not one (7.4.9: these are the
    /// words the two sides share by design, through atomics only). TSan sees the Vm side's
    /// atomics through its own instrumentation and has nothing to compare an invisible atomic
    /// with, so a bug that makes the Vm touch a cell non-atomically is still reported (the
    /// stress test has the Vm side use only the atomic API). The plain loads of a handle's
    /// `payload` word and of an array's `len` and `cells` ARE hooked (they are immutable words).
    fn hook(&mut self, write: bool, bytes: u32, base: Value, off: i32) {
        if !self.tsan {
            return;
        }
        let at = match bytes {
            1 => 0,
            2 => 1,
            4 => 2,
            8 => 3,
            16 => 4,
            n => unreachable!("an access of {n} bytes"),
        };
        let slot = if write {
            self.ct.slots.tsan_write[at]
        } else {
            self.ct.slots.tsan_read[at]
        };
        let addr = if off == 0 {
            base
        } else {
            self.b.ins().iadd_imm_s(base, i64::from(off))
        };
        self.call_table(slot, &[I64], None, &[addr]);
    }

    /// In hook mode: `__tsan_func_exit` before a `return`.
    fn ret(&mut self, vals: &[Value]) {
        if self.tsan {
            let slot = self.ct.slots.tsan_func_exit;
            self.call_table(slot, &[], None, &[]);
        }
        self.b.ins().return_(vals);
    }

    /// In hook mode, at the entry of the function: `__tsan_func_entry(return address)`.
    pub fn tsan_entry(&mut self) {
        if self.tsan {
            let ra = self.b.ins().get_return_address(I64);
            let slot = self.ct.slots.tsan_func_entry;
            self.call_table(slot, &[I64], None, &[ra]);
        }
    }

    /// The variable of machine value number `part` of register `r`.
    fn var(&mut self, r: Reg, part: u8, ty: Type) -> Variable {
        if let Some(v) = self.vars.get(&(r, part, ty)) {
            return *v;
        }
        let v = self.b.declare_var(ty);
        self.vars.insert((r, part, ty), v);
        v
    }

    /// Binds a parameter to its register: `vals` are its machine values.
    pub fn bind_param(&mut self, r: Reg, k: &Kind, vals: &[Value]) {
        self.set_parts(r, k, vals);
    }

    /// The machine values of register `r`, which the analysis checked holds a value.
    fn get_parts(&mut self, st: &[Slot], r: Reg) -> Vec<Value> {
        let types = cl_types(kind(st, r));
        types
            .into_iter()
            .enumerate()
            .map(|(i, t)| {
                let v = self.var(r, i as u8, t);
                self.b.use_var(v)
            })
            .collect()
    }

    /// Sets the machine values of register `r`, which holds a value of kind `k`.
    fn set_parts(&mut self, r: Reg, k: &Kind, vals: &[Value]) {
        for (i, (t, val)) in cl_types(k).into_iter().zip(vals).enumerate() {
            let v = self.var(r, i as u8, t);
            self.b.def_var(v, *val);
        }
    }

    /// The one machine value of register `r`.
    fn get(&mut self, st: &[Slot], r: Reg) -> Value {
        let [v] = self.get_parts(st, r)[..] else {
            unreachable!("r{r} has no single machine value")
        };
        v
    }

    fn set(&mut self, r: Reg, k: &Kind, val: Value) {
        if cl_type(k).is_some() {
            self.set_parts(r, k, &[val]);
        }
    }

    /// The view in register `r`.
    fn view(&mut self, st: &[Slot], r: Reg) -> View {
        View::of(&self.get_parts(st, r))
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
        self.fault_block_aux(code, line, 0)
    }

    /// [`Em::fault_block`] with a constant `aux` (the index of a message): one block per value.
    fn fault_block_aux(&mut self, code: u32, line: u32, aux: u32) -> Block {
        if let Some(b) = self.fault_blocks.get(&(code, line, aux)) {
            return *b;
        }
        let b = self.b.create_block();
        if code == FAULT_BOUNDS {
            self.b.append_block_param(b, I64);
            self.b.append_block_param(b, I64);
        } else if code == FAULT_DISPATCH {
            // The class id of the receiver is the `aux`.
            self.b.append_block_param(b, I64);
        }
        self.b.set_cold_block(b);
        self.fault_blocks.insert((code, line, aux), b);
        b
    }

    /// `if cond { fault } else { continue }` with the fault at instruction `pc` (`args` are those
    /// of its fault block); the builder is left in the continuation.
    fn fault_if(&mut self, cond: Value, code: u32, pc: usize, args: &[Value]) {
        let blk = self.fault_block(code, self.an.lines[pc]);
        self.fault_branch(cond, blk, args);
    }

    /// [`Em::fault_if`] for a fault whose `aux` is the constant `aux`.
    fn fault_if_aux(&mut self, cond: Value, code: u32, pc: usize, aux: u32) {
        let blk = self.fault_block_aux(code, self.an.lines[pc], aux);
        self.fault_branch(cond, blk, &[]);
    }

    fn fault_branch(&mut self, cond: Value, blk: Block, args: &[Value]) {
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
        let zeros: Vec<Value> = cl_types(&self.an.ret)
            .into_iter()
            .map(|t| match t {
                F64 => self.b.ins().f64const(0.0),
                F32 => self.b.ins().f32const(0.0),
                t => self.b.ins().iconst(t, 0),
            })
            .collect();
        self.ret(&zeros);
        let blocks: Vec<((u32, u32, u32), Block)> =
            self.fault_blocks.iter().map(|(k, v)| (*k, *v)).collect();
        for ((code, line, aux_const), blk) in blocks {
            self.b.switch_to_block(blk);
            let aux = match *self.b.block_params(blk) {
                [index, len] => self.bounds_aux(index, len),
                [class] => class,
                _ => self.b.ins().iconst(I64, i64::from(aux_const)),
            };
            #[cfg(test)]
            let (aux, line) = match self.mutation {
                Mutation::WrongAux => (self.b.ins().iadd_imm_s(aux, 1), line),
                Mutation::WrongLine => (aux, line + 1),
                _ => (aux, line),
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
            #[cfg(test)]
            let line = &(*line + u32::from(self.mutation == Mutation::WrongLine));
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
            .map(|(_, line, _)| *line)
            .chain(late.iter().map(|(line, _)| *line))
            .collect()
    }

    /// `-x` of a float, an `f32` or a vector of either: the sign bit flipped (`bxor` with `-0.0`
    /// in every lane). That is what `fneg` does and what the interpreter's `-x` does, bit for bit,
    /// NaNs included. It is not `fneg` itself because Cranelift's optimiser rewrites
    /// `fmul(fneg x, fneg y)` to `fmul(x, y)` (`fmul_fneg_fneg`): the same number, not the same
    /// NaN (the product of a NaN carries that operand's sign, so `(-a) * (-b)` with `a` a NaN is
    /// `-NaN` in the interpreter and on the hardware, and `a * b` is `+NaN`). Inlining makes that
    /// pattern out of any helper that negates (`neg(a) * neg(b)`). `bxor` of a float is one
    /// `xorps`/`xorpd` with a constant on x86-64 (what `fneg` is there) and one `eor` on aarch64.
    pub(super) fn float_neg(&mut self, x: Value) -> Value {
        let ty = self.b.func.dfg.value_type(x);
        let sign = if ty.lane_type() == F32 {
            self.b.ins().f32const(-0.0f32)
        } else {
            self.b.ins().f64const(-0.0)
        };
        let mask = if ty.is_vector() {
            self.b.ins().splat(ty, sign)
        } else {
            sign
        };
        self.b.ins().bxor(x, mask)
    }

    // ---- calls through an interface ----

    /// A call of an interface method on a receiver whose class is known at run time (design 7.3):
    /// the class id of the receiver's object, compared with each class that implements the
    /// interface in turn (a chain, in `TypeId` order), and a direct call of that class's function.
    /// An id that none of them has is the `DISPATCH` fault, with the id as `aux`: compiled code
    /// has no fallback and no lookup. Every arm jumps to one join with the result, which checks
    /// `io.fault` once, like the direct call.
    fn dyn_call(
        &mut self,
        pc: usize,
        st: &[Slot],
        eff: &Eff,
        d: Reg,
        base: Reg,
        site: u16,
    ) -> Result<(), String> {
        let (iface, method, argc) = self.an.iface_site(site)?;
        let targets = super::kinds::dyn_targets(self.an.prog, iface, method)?;
        let ret = eff.defs.last().expect("the result's kind").1.clone();
        let recv = self.get(st, base);
        let ct = self.ct;
        // Tagged: the pass must not load the fields of an arm before the loop (`promote`,
        // "Speculation").
        let fl = self.tagged(flags(), Some(promote::DISPATCH));
        let class = self.ld(I32, fl, recv, ct.class_ty);
        let mut args = vec![self.io, recv];
        for k in 1..argc {
            args.extend(self.get_parts(st, base + k));
        }
        let join = self.b.create_block();
        for t in cl_types(&ret) {
            self.b.append_block_param(join, t);
        }
        for (cls, f) in targets {
            let hit = self
                .b
                .ins()
                .icmp_imm_u(IntCC::Equal, class, i64::from(cls.0));
            let (arm, next) = (self.b.create_block(), self.b.create_block());
            self.b.ins().brif(hit, arm, &[], next, &[]);
            self.b.switch_to_block(arm);
            let fr = self.funcs[&f];
            let inst = self.b.ins().call(fr, &args);
            let res: Vec<_> = self
                .b
                .inst_results(inst)
                .iter()
                .map(|&v| v.into())
                .collect();
            self.b.ins().jump(join, &res);
            self.b.switch_to_block(next);
        }
        let id = self.b.ins().uextend(I64, class);
        let blk = self.fault_block(FAULT_DISPATCH, self.an.lines[pc]);
        self.b.ins().jump(blk, &[id.into()]);
        self.b.switch_to_block(join);
        let res = self.b.block_params(join).to_vec();
        self.set_parts(d, &ret, &res);
        let code = self
            .b
            .ins()
            .load(I32, flags(), self.io, ct.io_fault + ct.io_fault_code);
        let cont = self.b.create_block();
        self.b.ins().brif(code, self.fault_ret, &[], cont, &[]);
        self.b.switch_to_block(cont);
        Ok(())
    }

    // ---- module values ----

    /// `d = global g` (real-time design 7.3): a folded `const` is a constant of the code; any
    /// other value is one load from the const table, `io.consts[i].payload`, at the offsets of
    /// the layout contract. A number is the bits of the entry, and a list or a class object is the
    /// address of the private frozen copy that `activate` made (the entry holds no reference; the
    /// instance does). The table and its entries never change while the graph is live, so the
    /// loads are read-only. Nothing is a symbol or a call.
    fn get_global(&mut self, pc: usize, d: Reg, g: u32) -> Result<(), String> {
        let id = GlobalId(g);
        let site = *self
            .consts
            .get(&id)
            .ok_or_else(|| format!("module value {g} has no site (compiler defect)"))?;
        let kind = self.an.effs[pc]
            .as_ref()
            .and_then(|e| e.defs.first())
            .map(|(_, k)| k.clone())
            .ok_or("a module read without its kind (compiler defect)")?;
        // A `str`: the entry's payload is the address of the instance's `Value::Str`, read as a
        // field is. (It is never folded: `fold` has no string.)
        if let (Kind::Str(_), ConstSite::Table(i)) = (&kind, site) {
            let ct = self.ct;
            let ro = ro_flags();
            let table = self.b.ins().load(I64, ro, self.io, ct.io_consts);
            let off = i64::from(i) * i64::from(ct.const_size) + i64::from(ct.const_payload);
            let off = i32::try_from(off).map_err(|_| "the const table is too long".to_string())?;
            let at = self.b.ins().load(I64, ro, table, off);
            self.load_payload(d, &kind, at, 0, flags());
            return Ok(());
        }
        let v = match site {
            ConstSite::Fold(Folded::Int(i)) => self.b.ins().iconst(I64, i),
            ConstSite::Fold(Folded::Float(f)) => self.b.ins().f64const(f),
            ConstSite::Fold(Folded::Bool(x)) => self.b.ins().iconst(I8, i64::from(x)),
            ConstSite::Table(i) => {
                let ct = self.ct;
                let ro = ro_flags();
                let table = self.b.ins().load(I64, ro, self.io, ct.io_consts);
                let off = i64::from(i) * i64::from(ct.const_size) + i64::from(ct.const_payload);
                let off =
                    i32::try_from(off).map_err(|_| "the const table is too long".to_string())?;
                let ty = cl_type(&kind).ok_or("a module value of no machine type")?;
                self.b.ins().load(ty, ro, table, off)
            }
        };
        self.set(d, &kind, v);
        Ok(())
    }

    // ---- the io accessors ----

    /// A load of a `u32` field of the block (or of an array element) as an `int`: zero-extended.
    fn io_u32(&mut self, off: i32) -> Value {
        let v = self.b.ins().load(I32, ro_flags(), self.io, off);
        self.b.ins().uextend(I64, v)
    }

    /// The array that the pointer at `off` of the block points at, at element `ix` of `size`
    /// bytes, as the address of the element. The pointer is the host's, valid for the call.
    fn io_elem_addr(&mut self, off: i32, ix: Value, size: i64) -> Value {
        let base = self.b.ins().load(I64, ro_flags(), self.io, off);
        let scaled = self.b.ins().imul_imm_s(ix, size);
        self.b.ins().iadd(base, scaled)
    }

    /// The accessor of an io class's method, inline (design 3.6, core row 21): a load from the
    /// block, after the compare of the index with the count it is bounded by where there is one.
    /// `args` are the machine values of the arguments after the receiver (the index). An index
    /// at or past the count (unsigned: a negative index too) is the `BOUNDS` fault of this
    /// function and line, with the count as the length.
    fn io_accessor(&mut self, acc: IoAccessor, args: &[Value], d: Reg, ret: &Kind, pc: usize) {
        let f = self.ct.io_in;
        let ro = ro_flags();
        let v = match acc {
            IoAccessor::Frames => self.io_u32(f.frames),
            IoAccessor::InChannels => self.io_u32(f.in_channels),
            IoAccessor::OutChannels => self.io_u32(f.out_channels),
            IoAccessor::SideChannels => self.io_u32(f.side_channels),
            IoAccessor::EventCount => self.io_u32(f.event_count),
            IoAccessor::TransportValid => self.io_u32(f.transport_valid),
            IoAccessor::SigNum => self.io_u32(f.sig_num),
            IoAccessor::SigDen => self.io_u32(f.sig_den),
            IoAccessor::Tempo => self.b.ins().load(F64, ro, self.io, f.tempo),
            IoAccessor::BeatPosition => self.b.ins().load(F64, ro, self.io, f.beat_position),
            IoAccessor::BarStart => self.b.ins().load(F64, ro, self.io, f.bar_start),
            IoAccessor::Input | IoAccessor::Sidechain | IoAccessor::Output => {
                let (count, array) = match acc {
                    IoAccessor::Input => (f.in_channels, f.inputs),
                    IoAccessor::Sidechain => (f.side_channels, f.sidechain),
                    _ => (f.out_channels, f.outputs),
                };
                let c = args[0];
                let len = self.io_u32(count);
                self.check_bounds(c, len, pc);
                let at = self.io_elem_addr(array, c, 8);
                let ptr = self.b.ins().load(I64, flags(), at, 0);
                let frames = self.io_u32(f.frames);
                let frozen = self.b.ins().iconst(I8, 0);
                self.set_parts(d, ret, &[ptr, frames, frozen]);
                return;
            }
            IoAccessor::IsConstant => {
                let c = args[0];
                let len = self.io_u32(f.in_channels);
                self.check_bounds(c, len, pc);
                let mask = self.b.ins().load(I64, ro, self.io, f.constant_in);
                let bit = self.b.ins().ushr(mask, c);
                let bit = self.b.ins().band_imm_u(bit, 1);
                // `ushr` takes the shift modulo 64: a channel past the 64th would read bit
                // `c % 64`. Only the first 64 channels can be constant.
                let c_lt_64 = self.b.ins().icmp_imm_u(IntCC::UnsignedLessThan, c, 64);
                let c_lt_64 = self.b.ins().uextend(I64, c_lt_64);
                let bit = self.b.ins().band(bit, c_lt_64);
                self.b.ins().ireduce(I8, bit)
            }
            IoAccessor::EventKind
            | IoAccessor::EventTime
            | IoAccessor::EventId
            | IoAccessor::EventChan
            | IoAccessor::EventValue => {
                let i = args[0];
                let len = self.io_u32(f.event_count);
                self.check_bounds(i, len, pc);
                match acc {
                    IoAccessor::EventKind => {
                        let at = self.io_elem_addr(f.event_kind, i, 1);
                        let x = self.b.ins().load(I8, flags(), at, 0);
                        self.b.ins().uextend(I64, x)
                    }
                    IoAccessor::EventTime => {
                        let at = self.io_elem_addr(f.event_time, i, 4);
                        let x = self.b.ins().load(I32, flags(), at, 0);
                        self.b.ins().uextend(I64, x)
                    }
                    IoAccessor::EventId | IoAccessor::EventChan => {
                        let off = if acc == IoAccessor::EventId {
                            f.event_id
                        } else {
                            f.event_chan
                        };
                        let at = self.io_elem_addr(off, i, 4);
                        let x = self.b.ins().load(I32, flags(), at, 0);
                        self.b.ins().sextend(I64, x)
                    }
                    _ => {
                        let at = self.io_elem_addr(f.event_value, i, 8);
                        self.b.ins().load(F64, flags(), at, 0)
                    }
                }
            }
        };
        self.set(d, ret, v);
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
        self.call_table_as(slot, params, ret, args, false)
    }

    /// [`Em::call_table`]; with `pure` the load of the function pointer is tagged for the
    /// promotion pass as the callee of a pure math wrapper (see "Pure calls" in [`promote`]).
    fn call_table_as(
        &mut self,
        slot: u32,
        params: &[Type],
        ret: Option<Type>,
        args: &[Value],
        pure: bool,
    ) -> Option<Value> {
        // A `bool` is one byte; the C ABIs of the targets let the callee assume the caller widened
        // it (to 32 bits on SysV and AAPCS64), so it is zero-extended.
        let abi_params: Vec<AbiParam> = params
            .iter()
            .map(|t| {
                if *t == I8 {
                    AbiParam::new(*t).uext()
                } else {
                    AbiParam::new(*t)
                }
            })
            .collect();
        let abi_ret = ret.map(AbiParam::new);
        self.call_table_abi(slot, &abi_params, abi_ret, args, pure)
    }

    /// Calls a slot in the `RtTable` using explicit `AbiParam` extensions (preserving the
    /// distinction between signed `sext` and unsigned `uext` narrow C scalars in the cache key).
    fn call_table_abi(
        &mut self,
        slot: u32,
        params: &[AbiParam],
        ret: Option<AbiParam>,
        args: &[Value],
        pure: bool,
    ) -> Option<Value> {
        // Only a slot of a pure wrapper is ever tagged, whatever the caller says.
        debug_assert!(
            !pure || promote::is_pure_slot(slot),
            "slot {slot} is not a pure math wrapper"
        );
        let pure = pure && promote::is_pure_slot(slot);
        #[cfg(test)]
        let pure = pure && self.mutation != Mutation::MathNotPure;
        self.table_used = true;
        if slot < colibri_rt_abi::slot::HOST {
            self.slots_used[slot as usize / 64] |= 1 << (slot % 64);
        }
        let ro = ro_flags();
        let ct = self.ct;
        let rt = self.b.ins().load(I64, ro, self.io, ct.io_rt);
        let fns = self.b.ins().load(I64, ro, rt, ct.rt_fns);
        let at = self.tagged(ro, pure.then_some(promote::PURE_CALL));
        let f = self.b.ins().load(
            I64,
            at,
            fns,
            i32::try_from(slot * 8).expect("a slot number"),
        );
        let key = (params.to_vec(), ret);
        let sig = match self.sigs.get(&key) {
            Some(s) => *s,
            None => {
                let mut sig = Signature::new(self.call_conv);
                sig.params.extend_from_slice(params);
                sig.returns.extend(ret);
                let r = self.b.import_signature(sig);
                self.sigs.insert(key, r);
                r
            }
        };
        let inst = self.b.ins().call_indirect(sig, f, args);
        self.b.inst_results(inst).first().copied()
    }

    /// Lowers a `Lowering::Shim` call through the host slot table (`slot::HOST + index`),
    /// supporting narrow scalars (`sext`/`uext`), `(ptr, len)` views (and `out: *mut RtView` for
    /// view returns), and `Value::Sync` payload pointers.
    fn call_shim(&mut self, st: &[Slot], call: &host::HostCall, d: Reg, base: Reg, pc: usize) {
        let slot = self.ct.slots.host + self.shims[&call.id];
        let mut abi_params = vec![AbiParam::new(I64)];
        let mut all = vec![self.io];
        let ret_view_slot = if call.shim_ret.is_view() {
            let ss = self.b.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                16,
                3,
            ));
            let z = self.b.ins().iconst(I64, 0);
            self.b.ins().stack_store(I64, z, ss, 0);
            self.b.ins().stack_store(I64, z, ss, 8);
            let out_ptr = self.b.ins().stack_addr(I64, ss, 0);
            abi_params.push(AbiParam::new(I64));
            all.push(out_ptr);
            Some(ss)
        } else {
            None
        };
        let skip = usize::from(matches!(call.params.first(), Some(Kind::Io(_))));
        for (idx, &sty) in call.shim_params.iter().enumerate() {
            let r = base + (idx + skip) as u16;
            match sty {
                ShimTy::Int | ShimTy::U64 => {
                    let parts = self.get_parts(st, r);
                    abi_params.push(AbiParam::new(I64));
                    all.push(parts[0]);
                }
                ShimTy::Float => {
                    let parts = self.get_parts(st, r);
                    abi_params.push(AbiParam::new(F64));
                    all.push(parts[0]);
                }
                ShimTy::F32 => {
                    let parts = self.get_parts(st, r);
                    abi_params.push(AbiParam::new(F32));
                    all.push(parts[0]);
                }
                ShimTy::Bool => {
                    let parts = self.get_parts(st, r);
                    abi_params.push(AbiParam::new(I8).uext());
                    all.push(parts[0]);
                }
                ShimTy::I8 => {
                    let parts = self.get_parts(st, r);
                    abi_params.push(AbiParam::new(I8).sext());
                    all.push(self.b.ins().ireduce(I8, parts[0]));
                }
                ShimTy::I16 => {
                    let parts = self.get_parts(st, r);
                    abi_params.push(AbiParam::new(I16).sext());
                    all.push(self.b.ins().ireduce(I16, parts[0]));
                }
                ShimTy::I32 => {
                    let parts = self.get_parts(st, r);
                    abi_params.push(AbiParam::new(I32).sext());
                    all.push(self.b.ins().ireduce(I32, parts[0]));
                }
                ShimTy::U8 => {
                    let parts = self.get_parts(st, r);
                    abi_params.push(AbiParam::new(I8).uext());
                    all.push(self.b.ins().ireduce(I8, parts[0]));
                }
                ShimTy::U16 => {
                    let parts = self.get_parts(st, r);
                    abi_params.push(AbiParam::new(I16).uext());
                    all.push(self.b.ins().ireduce(I16, parts[0]));
                }
                ShimTy::U32 => {
                    let parts = self.get_parts(st, r);
                    abi_params.push(AbiParam::new(I32).uext());
                    all.push(self.b.ins().ireduce(I32, parts[0]));
                }
                ShimTy::SliceF32
                | ShimTy::SliceF64
                | ShimTy::SliceI32
                | ShimTy::SliceI64
                | ShimTy::SliceU8 => {
                    let v = self.view(st, r);
                    abi_params.push(AbiParam::new(I64));
                    abi_params.push(AbiParam::new(I64));
                    all.push(v.ptr);
                    all.push(v.len);
                }
                ShimTy::SliceMutF32
                | ShimTy::SliceMutF64
                | ShimTy::SliceMutI32
                | ShimTy::SliceMutI64
                | ShimTy::SliceMutU8 => {
                    let v = self.view(st, r);
                    self.fault_if(v.frozen, FAULT_FROZEN_WRITE, pc, &[]);
                    abi_params.push(AbiParam::new(I64));
                    abi_params.push(AbiParam::new(I64));
                    all.push(v.ptr);
                    all.push(v.len);
                }
                ShimTy::AtomicBool
                | ShimTy::AtomicInt
                | ShimTy::AtomicFloat
                | ShimTy::ParamValues
                | ShimTy::Ring
                | ShimTy::SlotF32
                | ShimTy::SlotF64
                | ShimTy::SlotI32
                | ShimTy::SlotI64
                | ShimTy::SlotU8 => {
                    let parts = self.get_parts(st, r);
                    abi_params.push(AbiParam::new(I64));
                    all.push(parts[0]);
                }
                ShimTy::Unit => unreachable!("Unit is not a shim parameter"),
            }
        }
        let abi_ret = match call.shim_ret {
            ShimTy::Unit => None,
            sty if sty.is_view() => None,
            ShimTy::Int | ShimTy::U64 => Some(AbiParam::new(I64)),
            ShimTy::Float => Some(AbiParam::new(F64)),
            ShimTy::F32 => Some(AbiParam::new(F32)),
            ShimTy::Bool => Some(AbiParam::new(I8).uext()),
            ShimTy::I8 => Some(AbiParam::new(I8).sext()),
            ShimTy::I16 => Some(AbiParam::new(I16).sext()),
            ShimTy::I32 => Some(AbiParam::new(I32).sext()),
            ShimTy::U8 => Some(AbiParam::new(I8).uext()),
            ShimTy::U16 => Some(AbiParam::new(I16).uext()),
            ShimTy::U32 => Some(AbiParam::new(I32).uext()),
            sty if sty.is_handle() => Some(AbiParam::new(I64)),
            _ => unreachable!("covered all ShimTy variants"),
        };
        let r = self.call_table_abi(slot, &abi_params, abi_ret, &all, false);
        // Check for a shim fault (e.g. `FAULT_SHIM_PANIC` written by `rt::guard`) FIRST, before
        // validating the returned view or handle pointer, so a panic fault is never masked by
        // `FAULT_INTRINSIC`.
        self.complete_fault_if_any(pc);
        if let Some(ss) = ret_view_slot {
            let ptr = self.b.ins().stack_load(I64, I64, ss, 0);
            let len = self.b.ins().stack_load(I64, I64, ss, 8);
            let ptr_null = self.b.ins().icmp_imm_u(IntCC::Equal, ptr, 0);
            let len_nz = self.b.ins().icmp_imm_u(IntCC::NotEqual, len, 0);
            let bad = self.b.ins().band(ptr_null, len_nz);
            self.fault_if(bad, FAULT_INTRINSIC, pc, &[]);
            let frozen = self
                .b
                .ins()
                .iconst(I8, i64::from(!call.shim_ret.is_mut_view()));
            self.set_parts(d, &call.ret, &[ptr, len, frozen]);
        } else if let Some(v) = r {
            let val = match call.shim_ret {
                ShimTy::I8 | ShimTy::I16 | ShimTy::I32 => self.b.ins().sextend(I64, v),
                ShimTy::U8 | ShimTy::U16 | ShimTy::U32 => self.b.ins().uextend(I64, v),
                sty if sty.is_handle() => {
                    let is_null = self.b.ins().icmp_imm_u(IntCC::Equal, v, 0);
                    self.fault_if(is_null, FAULT_INTRINSIC, pc, &[]);
                    v
                }
                _ => v,
            };
            self.set(d, &call.ret, val);
        }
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

    /// `a == b` (or `a != b`) of two `str`s, each `[address, length]`: two strings of different
    /// lengths are different, which is one inline compare; only a pair of equal lengths calls the
    /// `str_eq` slot, which compares the bytes. The slot reads memory the Vm does not write
    /// while the graph is live and cannot fault, but it is not a pure wrapper: the promotion pass
    /// treats it as any other call of the table.
    fn str_eq(&mut self, eq: bool, a: &[Value], b: &[Value]) -> Value {
        let slot = self.ct.slots.str_eq;
        let (a_len, b_len) = (a[1], b[1]);
        #[cfg(test)]
        let (a_len, b_len) = if self.mutation == Mutation::StrIgnoresLength {
            // Both are read as long as the shorter: a prefix is "equal", and no byte past the
            // shorter string is read.
            let m = self.b.ins().umin(a_len, b_len);
            (m, m)
        } else {
            (a_len, b_len)
        };
        let same = self.b.ins().icmp(IntCC::Equal, a_len, b_len);
        let (call, join) = (self.b.create_block(), self.b.create_block());
        self.b.append_block_param(join, I64);
        let zero = self.b.ins().iconst(I64, 0);
        self.b.ins().brif(same, call, &[], join, &[zero.into()]);
        self.b.switch_to_block(call);
        let r = self
            .call_table(
                slot,
                &[I64, I64, I64, I64],
                Some(I64),
                &[a[0], a_len, b[0], b_len],
            )
            .expect("a result");
        self.b.ins().jump(join, &[r.into()]);
        self.b.switch_to_block(join);
        let r = self.b.block_params(join)[0];
        #[cfg(test)]
        let eq = eq != (self.mutation == Mutation::StrEqInverted);
        let cc = if eq { IntCC::NotEqual } else { IntCC::Equal };
        self.b.ins().icmp_imm_s(cc, r, 0)
    }

    /// A pure one-argument run-time function (`f64 -> f64`): a math wrapper, which reads and
    /// writes no memory and cannot fault, so the promotion pass does not treat the call as a
    /// barrier. This and [`Em::table_f2`] are the only callers that say `pure`.
    fn table_f1(&mut self, slot: u32, x: Value) -> Value {
        self.call_table_as(slot, &[F64], Some(F64), &[x], true)
            .expect("a result")
    }

    /// The same for two arguments (`(f64, f64) -> f64`).
    fn table_f2(&mut self, slot: u32, x: Value, y: Value) -> Value {
        self.call_table_as(slot, &[F64, F64], Some(F64), &[x, y], true)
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

    /// The index in the table of literals of the message of the `panic` or `assert` at `pc`.
    fn message_index(&self, pc: usize) -> Result<u32, String> {
        self.an
            .message_at(pc)
            .and_then(|text| self.literals.get(text))
            .copied()
            .ok_or_else(|| "a message that is not a string literal".to_string())
    }

    // ---- the loop budget (design 7.4.4) ----

    /// Pays `n` (a positive number of back edges or iterations) out of `io.budget`: when the
    /// budget is less than `n` it is the `BUDGET` fault of this instruction's line, and nothing is
    /// taken; otherwise `n` is subtracted. A compare and a subtract: the budget never wraps, so a
    /// budget of `i64::MAX` is as good as none.
    fn charge(&mut self, n: Value, pc: usize) {
        let ct = self.ct;
        let have = self.b.ins().load(I64, flags(), self.io, ct.io_budget);
        let short = self.b.ins().icmp(IntCC::SignedLessThan, have, n);
        self.fault_if(short, FAULT_BUDGET, pc, &[]);
        let left = self.b.ins().isub(have, n);
        self.b.ins().store(flags(), left, self.io, ct.io_budget);
    }

    /// The back edge of a `while` or a `loop`: one step.
    fn charge_back_edge(&mut self, pc: usize) {
        if self.budget {
            let one = self.b.ins().iconst(I64, 1);
            self.charge(one, pc);
        }
    }

    /// The iterations of a counted `for` that passed its guard (`i < end`, or `i <= end` for an
    /// inclusive range): `end - i`, plus one when inclusive, saturated at `i64::MAX` (a range wider
    /// than that cannot be paid for by any budget but an unlimited one).
    fn trip_count(&mut self, i: Value, end: Value, inclusive: bool) -> Value {
        let max = self.b.ins().iconst(I64, i64::MAX);
        let (d, of) = self.b.ins().ssub_overflow(end, i);
        let d = self.b.ins().select(of, max, d);
        if !inclusive {
            return d;
        }
        let one = self.b.ins().iconst(I64, 1);
        let (d1, of1) = self.b.ins().sadd_overflow(d, one);
        self.b.ins().select(of1, max, d1)
    }

    /// The guard of a counted `for` that is not vectorized (`JmpNotLtI`, or `JmpNotLeI` for an
    /// inclusive range, see [`FnInfo::counted_for`]): when the loop is entered, its trip count is
    /// charged once, and the back edge (`ForRangeNext`) charges nothing. The charge is on the path
    /// into the loop, so a loop that is not entered costs nothing.
    fn counted_guard(&mut self, pc: usize, x: Value, y: Value, inclusive: bool, off: i16) {
        let cc = if inclusive {
            IntCC::SignedLessThanOrEqual
        } else {
            IntCC::SignedLessThan
        };
        let c = self.b.ins().icmp(cc, x, y);
        let (exit, body) = (
            self.block((pc as i64 + 1 + i64::from(off)) as usize),
            self.block(pc + 1),
        );
        let enter = self.b.create_block();
        self.b.ins().brif(c, enter, &[], exit, &[]);
        self.b.switch_to_block(enter);
        let n = self.trip_count(x, y, inclusive);
        self.charge(n, pc);
        self.b.ins().jump(body, &[]);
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
            MathHost::Floor => self.float_round(RoundKind::Floor, a),
            MathHost::Ceil => self.float_round(RoundKind::Ceil, a),
            MathHost::Round => self.float_round(RoundKind::Round, a),
            MathHost::Fract => {
                let t = self.float_round(RoundKind::Trunc, a);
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
            // The bits of the number, exactly (`nan` payloads included): a move between
            // register files, no arithmetic.
            // Exact only while Cranelift's `enable_nan_canonicalization` stays off (it is by default).
            MathHost::ToBits => self.b.ins().bitcast(I64, MemFlagsData::new(), a),
            MathHost::FromBits => self.b.ins().bitcast(F64, MemFlagsData::new(), a),
            MathHost::F32ToBits => {
                let bits = self.b.ins().bitcast(I32, MemFlagsData::new(), a);
                self.b.ins().uextend(I64, bits)
            }
            MathHost::F32FromBits => {
                let bits = self.b.ins().ireduce(I32, a);
                self.b.ins().bitcast(F32, MemFlagsData::new(), bits)
            }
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
        let a = args[0];
        match num {
            Num::F32 => return self.f32_method(m, args, pc),
            Num::Int(ty) if ty != IntTy::I64 => return self.int_method(m, ty, args, pc),
            _ => {}
        }
        if num == Num::Float {
            return match m {
                NumMethod::Abs => self.b.ins().fabs(a),
                NumMethod::Sqrt => self.b.ins().sqrt(a),
                NumMethod::Floor => self.float_round(RoundKind::Floor, a),
                NumMethod::Ceil => self.float_round(RoundKind::Ceil, a),
                NumMethod::Round => self.float_round(RoundKind::Round, a),
                NumMethod::IsNan => self.b.ins().fcmp(FloatCC::Unordered, a, a),
                NumMethod::Min => self.float_min_max(true, a, args[1], false),
                NumMethod::Max => self.float_min_max(false, a, args[1], false),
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
            NumMethod::SaturatingAdd => {
                let (v, of) = self.b.ins().sadd_overflow(a, args[1]);
                // Both operands have the sign of the overflow.
                self.saturate(of, v, a)
            }
            NumMethod::SaturatingSub => {
                let (v, of) = self.b.ins().ssub_overflow(a, args[1]);
                // The operands differ in sign, and the result has the minuend's.
                self.saturate(of, v, a)
            }
            NumMethod::SaturatingMul => {
                let (v, of) = self.b.ins().smul_overflow(a, args[1]);
                let sign = self.b.ins().bxor(a, args[1]);
                self.saturate(of, v, sign)
            }
            NumMethod::Pow => self.int_pow(a, args[1], pc),
            other => unreachable!("the analysis refused {other:?} on an int"),
        }
    }

    /// `v` unless `of`; then `i64::MIN` if `sign` is negative, `i64::MAX` if not.
    fn saturate(&mut self, of: Value, v: Value, sign: Value) -> Value {
        let min = self.b.ins().iconst(I64, i64::MIN);
        let max = self.b.ins().iconst(I64, i64::MAX);
        let neg = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, sign, 0);
        let sat = self.b.ins().select(neg, min, max);
        self.b.ins().select(of, sat, v)
    }

    /// `a.pow(n)` on `int`: a negative `n` is the `INTRINSIC` fault, a result that leaves `i64`
    /// the `OVERFLOW` fault (as the interpreter's `int_pow`). `0`, `1` and `-1` have a closed
    /// form (their exponent may be huge); any other base overflows within 64 factors, so the
    /// loop of one checked multiplication per factor runs at most 64 times before it faults.
    fn int_pow(&mut self, a: Value, n: Value, pc: usize) -> Value {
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
        // `a` is -1, 0 or 1 when `a + 1` is at most 2 as an unsigned number.
        let up = self.b.ins().iadd_imm_s(a, 1);
        let small = self
            .b
            .ins()
            .icmp_imm_u(IntCC::UnsignedLessThanOrEqual, up, 2);
        let one = self.b.ins().iconst(I64, 1);
        self.b
            .ins()
            .brif(small, special, &[], head, &[n.into(), one.into()]);
        // The closed forms: `0^n` is 1 for `n == 0` and 0 after it, `1^n` is 1, `(-1)^n` is 1
        // for an even `n` and -1 for an odd one.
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
        // The factors: `acc * a`, `k` times.
        self.b.switch_to_block(head);
        let (k, acc) = (self.b.block_params(head)[0], self.b.block_params(head)[1]);
        let more = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThan, k, 0);
        self.b.ins().brif(more, body, &[], done, &[acc.into()]);
        self.b.switch_to_block(body);
        let (v, of) = self.b.ins().smul_overflow(acc, a);
        self.fault_if(of, FAULT_OVERFLOW, pc, &[]);
        let k = self.b.ins().iadd_imm_s(k, -1);
        self.b.ins().jump(head, &[k.into(), v.into()]);
        self.b.switch_to_block(done);
        self.b.block_params(done)[0]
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
            let block = self.ld(I64, ro_flags(), o, ct.class_fields);
            (block, idx as i32 * ct.value_size)
        }
    }

    /// Reads the `Value` at `base + off` into `d` as a value of kind `k` (nothing for `()`, which
    /// has no machine value). A reference is the address of its object: the pointer the `Value`
    /// holds, plus `rc.data`.
    fn load_payload(&mut self, d: Reg, k: &Kind, base: Value, off: i32, wfl: MemFlagsData) {
        let ct = self.ct;
        let v = match k {
            Kind::Float => self.ld(F64, wfl, base, off + ct.value_word),
            Kind::Int => self.ld(I64, wfl, base, off + ct.value_word),
            Kind::F32 => self.ld(F32, wfl, base, off + ct.value_narrow),
            Kind::Bool => self.ld(I8, wfl, base, off + ct.value_byte),
            Kind::Obj(_) | Kind::List(_) => {
                let w = self.ld(I64, wfl, base, off + ct.value_word);
                self.b.ins().iadd_imm_s(w, i64::from(ct.rc_data))
            }
            // A `Value::Sync` handle (`Atomic`, `ParamValues`, `Ring`, `BufferSlot`): unwrap the
            // `SyncHandle` once at load time so the register holds the payload pointer directly
            // (matching what realtime host shims pass and return).
            Kind::Sync(_) | Kind::Ring(_) | Kind::Slot(_) => {
                let w = self.ld(I64, wfl, base, off + ct.value_word);
                let h = self.b.ins().iadd_imm_s(w, i64::from(ct.rc_data));
                self.ld(I64, ro_flags(), h, ct.sync_payload)
            }
            // An `Option[C]`: `some(obj)` is the object itself with the tag `some_obj`, and a
            // `none` any other tag (the walk of `activate` left no other form, 7.4.6). The
            // register holds the object's address, or 0.
            Kind::Opt(_) | Kind::OptSome(_) => {
                let tag = self.ld(I8, flags(), base, off + ct.value_tag);
                let w = self.ld(I64, wfl, base, off + ct.value_word);
                let obj = self.b.ins().iadd_imm_s(w, i64::from(ct.rc_data));
                #[cfg(test)]
                let want = if self.mutation == Mutation::OptionAlwaysNone {
                    ct.tag_some_obj.wrapping_add(1)
                } else {
                    ct.tag_some_obj
                };
                #[cfg(not(test))]
                let want = ct.tag_some_obj;
                let some = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(want));
                let none = self.b.ins().iconst(I64, 0);
                self.b.ins().select(some, obj, none)
            }
            // An interface value: the object of its `DynVal`, then the class object that its
            // `val` holds (the walk checked that it is one, of a class that implements the
            // interface, 8.3); the register holds the class object's address.
            Kind::Dyn(_) => {
                let w = self.ld(I64, wfl, base, off + ct.value_word);
                let dynv = self.b.ins().iadd_imm_s(w, i64::from(ct.rc_data));
                let inner = self.ld(I64, flags(), dynv, ct.dyn_val + ct.value_word);
                self.b.ins().iadd_imm_s(inner, i64::from(ct.rc_data))
            }
            // A buffer: the object the `Value` holds, and its address, length and frozen byte
            // at the published offsets. A buffer of the graph cannot change them while it is
            // live (design 3.6), so one read serves every access through the register.
            Kind::Buf(_) => {
                let w = self.ld(I64, wfl, base, off + ct.value_word);
                let obj = self.b.ins().iadd_imm_s(w, i64::from(ct.rc_data));
                let ptr = self.ld(I64, flags(), obj, ct.buf_ptr);
                let len = self.ld(I64, flags(), obj, ct.buf_len);
                let frozen = self.ld(I8, flags(), obj, ct.buf_frozen);
                self.set_parts(d, k, &[ptr, len, frozen]);
                return;
            }
            // A `str`: the `Rc<str>` pointer the `Value` holds plus `str.data` is the first byte
            // (the same word as `value.word`), and the length is a word of its own. The walk (or
            // the const table) checked that the `Value` is a `Str`; its bytes never change.
            Kind::Str(_) => {
                let w = self.ld(I64, wfl, base, off + ct.str_ptr);
                let data = self.b.ins().iadd_imm_s(w, i64::from(ct.str_data));
                let len = self.ld(I64, flags(), base, off + ct.str_len);
                #[cfg(test)]
                let len = if self.mutation == Mutation::StrReadShort {
                    self.b.ins().iconst(I64, 1)
                } else {
                    len
                };
                self.set_parts(d, &Kind::Str(None), &[data, len]);
                return;
            }
            Kind::Unit | Kind::Io(_) => return,
        };
        self.set(d, k, v);
    }

    /// Writes the payload of the scalar `Value` at `base + off`; its tag is already that of the
    /// kind (a scalar replaces a scalar of the same type).
    fn store_payload(&mut self, k: &Kind, base: Value, off: i32, v: Value, fl: MemFlagsData) {
        let ct = self.ct;
        let at = match k {
            Kind::Float | Kind::Int => off + ct.value_word,
            Kind::F32 => off + ct.value_narrow,
            Kind::Bool => off + ct.value_byte,
            _ => unreachable!("only scalars are written"),
        };
        self.st(fl, v, base, at);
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
        let g = self.ld(I64, flags(), list, ct.list_guard);
        let words = self.ld(I64, flags(), g, ct.rc_data + ct.guard_iterations);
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

    /// Adds `by` (1 or -1) to the iteration count of the list's guard: the low half of the word
    /// `check_list_writable` reads, whose top bit is the frozen mark.
    fn guard_count(&mut self, list: Value, by: i64) {
        let ct = self.ct;
        let g = self.ld(I64, flags(), list, ct.list_guard);
        let at = ct.rc_data + ct.guard_iterations;
        let n = self.ld(I32, flags(), g, at);
        let k = self.b.ins().iconst(I32, by);
        let n = self.b.ins().iadd(n, k);
        let fl = self.list_flags();
        self.st(fl, n, g, at);
    }

    // ---- the `Atomic` and `ParamValues` handles ----

    /// The address of cell `ix` of the array at `payload`, after the bounds compare: `ix >= len`
    /// (unsigned, so a negative id too) is the `BOUNDS` fault with the id and the length, as the
    /// interpreter's `parameter N out of bounds for ParamValues of length L`. `len` and `cells`
    /// never change once the array is made, hence `readonly`.
    fn param_cell(&mut self, payload: Value, ix: Value, pc: usize) -> Value {
        let ct = self.ct;
        let ro = ro_flags();
        let len = self.ld(I64, ro, payload, ct.sync_array_len);
        self.check_bounds(ix, len, pc);
        let cells = self.ld(I64, ro, payload, ct.sync_array_cells);
        let off = self.b.ins().ishl_imm_u(ix, 3);
        self.b.ins().iadd(cells, off)
    }

    /// The bits that an `Atomic[T]` stores for `v` (`colibri_core::sync::to_bits`): a `bool` as 0
    /// or 1, an `int` as itself and a `float` by `f64::to_bits` (a bit cast: a NaN payload and
    /// `-0.0` stay as they are).
    fn cell_bits(&mut self, handle: Handle, v: Value) -> Value {
        match handle {
            Handle::Bool => self.b.ins().uextend(I64, v),
            Handle::Int => v,
            Handle::Float => self.b.ins().bitcast(I64, MemFlagsData::new(), v),
            Handle::Params => unreachable!("a table has no cell"),
        }
    }

    /// The value that cell bits are (`colibri_core::sync::from_bits`): a `bool` is true for any
    /// nonzero word.
    fn cell_value(&mut self, handle: Handle, bits: Value) -> Value {
        match handle {
            Handle::Bool => self.b.ins().icmp_imm_u(IntCC::NotEqual, bits, 0),
            Handle::Int => bits,
            Handle::Float => self.b.ins().bitcast(F64, MemFlagsData::new(), bits),
            Handle::Params => unreachable!("a table has no cell"),
        }
    }

    /// `h.compare_exchange(expected, new)` of an `Atomic[int]` or `Atomic[bool]` on the word at
    /// `addr`: whether the cell held `expected` and now holds `new`, as `bool`.
    ///
    /// An `int` is one compare-and-swap. A `bool` is the interpreter's loop
    /// (`SyncHandle::compare_exchange`): the cell may hold a nonzero word other than 1 (a host
    /// filled it), which `load` reads as `true`, so a failure that saw another nonzero word while
    /// `true` was expected tries again with the word it saw; a cell that holds 0 or 1 takes one
    /// attempt. Lock-free, and a loop only while another thread keeps changing such a cell.
    fn compare_exchange(&mut self, handle: Handle, addr: Value, e: Value, n: Value) -> Value {
        let word = |s: &mut Self, v| s.cell_bits(handle, v);
        let (e, n) = (word(self, e), word(self, n));
        let head = self.b.create_block();
        let done = self.b.create_block();
        self.b.append_block_param(head, I64);
        self.b.append_block_param(done, I8);
        self.b.ins().jump(head, &[e.into()]);
        self.b.switch_to_block(head);
        let current = self.b.block_params(head)[0];
        let seen = self.b.ins().atomic_cas(flags(), addr, current, n);
        let swapped = self.b.ins().icmp(IntCC::Equal, seen, current);
        if handle == Handle::Bool {
            let again = self.b.create_block();
            let no = self.b.create_block();
            // Another `true`: `true` was expected (`e != 0`) and the cell held a nonzero word.
            let seen_true = self.b.ins().icmp_imm_u(IntCC::NotEqual, seen, 0);
            let want_true = self.b.ins().icmp_imm_u(IntCC::NotEqual, e, 0);
            let retry = self.b.ins().band(seen_true, want_true);
            let ok = self.b.create_block();
            self.b.ins().brif(swapped, ok, &[], again, &[]);
            self.b.switch_to_block(ok);
            let one = self.b.ins().iconst(I8, 1);
            self.b.ins().jump(done, &[one.into()]);
            self.b.switch_to_block(again);
            self.b.ins().brif(retry, head, &[seen.into()], no, &[]);
            self.b.switch_to_block(no);
            let zero = self.b.ins().iconst(I8, 0);
            self.b.ins().jump(done, &[zero.into()]);
        } else {
            self.b.ins().jump(done, &[swapped.into()]);
        }
        self.b.switch_to_block(done);
        self.b.block_params(done)[0]
    }

    /// `Op::Sync`: the methods of an `Atomic[T]` and a `ParamValues` (design 8.4), inline atomic
    /// instructions with no call and no symbol. The handle's payload address is one load, a cell
    /// is an access at `bits`, a parameter is `cells + 8 * id` after the bounds compare.
    ///
    /// **Orderings.** The interpreter's core (`colibri_core::sync`) uses `Acquire` for `load` and
    /// `ParamValues.get`, `Release` for `store` and `set`, `AcqRel` for `swap`, `fetch_add` and
    /// `compare_exchange` (failure `Acquire`). Cranelift's atomic instructions
    /// (`atomic_load`, `atomic_store`, `atomic_rmw`, `atomic_cas`) have no ordering of their own:
    /// each is sequentially consistent, which implies every one of those (the same instruction
    /// on x86-64 for the loads and read-modify-writes, `ldar`/`stlr`/`ldaxr`+`stlxr` or the
    /// `lse` forms on aarch64). So compiled code may order more than the core promises and never
    /// less; the cost of the stronger store on x86-64 is the `mfence` after its `mov`.
    fn sync_op(
        &mut self,
        pc: usize,
        st: &[Slot],
        sk: SyncKind,
        regs: [Reg; 3],
    ) -> Result<(), String> {
        let [x, h, a] = regs;
        let Kind::Sync(handle) = *kind(st, h) else {
            unreachable!("the analysis made r{h} a handle")
        };
        let payload = self.get(st, h);
        // The word of a cell (unused by the table's methods).
        let cell = self
            .b
            .ins()
            .iadd_imm_s(payload, i64::from(self.ct.sync_cell_bits));
        match sk {
            SyncKind::Load => {
                let bits = self.b.ins().atomic_load(I64, flags(), cell);
                let v = self.cell_value(handle, bits);
                let k = kind_of_cell(handle);
                self.set(x, &k, v);
            }
            SyncKind::Store => {
                let v = self.get(st, a);
                let bits = self.cell_bits(handle, v);
                self.b.ins().atomic_store(flags(), bits, cell);
            }
            SyncKind::Swap => {
                let v = self.get(st, a);
                let bits = self.cell_bits(handle, v);
                let old = self
                    .b
                    .ins()
                    .atomic_rmw(I64, flags(), AtomicRmwOp::Xchg, cell, bits);
                let v = self.cell_value(handle, old);
                self.set(x, &kind_of_cell(handle), v);
            }
            SyncKind::FetchAdd => {
                // `Add` wraps, as the interpreter's `fetch_add` does.
                let d = self.get(st, a);
                let old = self
                    .b
                    .ins()
                    .atomic_rmw(I64, flags(), AtomicRmwOp::Add, cell, d);
                self.set(x, &Kind::Int, old);
            }
            SyncKind::CompareExchange => {
                let e = self.get(st, a);
                let n = self.get(st, a + 1);
                let r = self.compare_exchange(handle, cell, e, n);
                self.set(x, &Kind::Bool, r);
            }
            SyncKind::ParamGet => {
                let ix = self.get(st, a);
                let addr = self.param_cell(payload, ix, pc);
                let bits = self.b.ins().atomic_load(I64, flags(), addr);
                let v = self.b.ins().bitcast(F64, MemFlagsData::new(), bits);
                self.set(x, &Kind::Float, v);
            }
            SyncKind::ParamSet => {
                let ix = self.get(st, a);
                let v = self.get(st, a + 1);
                let addr = self.param_cell(payload, ix, pc);
                let bits = self.b.ins().bitcast(I64, MemFlagsData::new(), v);
                self.b.ins().atomic_store(flags(), bits, addr);
            }
            SyncKind::RingPush | SyncKind::RingPopInto | SyncKind::RingPopOr => {
                unreachable!("a ring operation is lowered by `ring_op`")
            }
            SyncKind::SlotPublish
            | SyncKind::SlotCollect
            | SyncKind::SlotLatch
            | SyncKind::SlotCurrent
            | SyncKind::SlotSwapped => {
                unreachable!("a buffer slot operation is lowered by `slot_op`")
            }
            SyncKind::ParamLen => {
                let len = self.ld(I64, ro_flags(), payload, self.ct.sync_array_len);
                self.set(x, &Kind::Int, len);
            }
        }
        Ok(())
    }

    // ---- Ring[T] ----

    /// In hook mode: `__tsan_acquire(addr)` after an atomic load of a ring index, or
    /// `__tsan_release(addr)` before an atomic store of one. The atomic instructions are
    /// invisible to TSan (see [`Em::hook`]), and the ring publishes plain slot data through
    /// them, so the edge is told to the sanitizer by hand; the Vm side's real atomics on the same
    /// addresses pair with it.
    fn tsan_edge(&mut self, acquire: bool, addr: Value) {
        if !self.tsan {
            return;
        }
        #[cfg(test)]
        if !acquire && self.mutation == Mutation::RingNoRelease {
            return;
        }
        let slot = if acquire {
            self.ct.slots.tsan_acquire
        } else {
            self.ct.slots.tsan_release
        };
        self.call_table(slot, &[I64], None, &[addr]);
    }

    /// The address of the slot for index `i` (the first word of it).
    fn ring_slot(&mut self, payload: Value, i: Value, nfields: usize) -> Value {
        let ro = ro_flags();
        let mask = self.ld(I64, ro, payload, self.ct.ring_mask);
        let slots = self.ld(I64, ro, payload, self.ct.ring_slots);
        let at = self.b.ins().band(i, mask);
        let off = self.b.ins().imul_imm_s(at, 8 * nfields as i64);
        self.b.ins().iadd(slots, off)
    }

    /// `Op::Sync` of a `Ring`: the SPSC protocol of `colibri_core::sync::RingBuf::push_raw` and
    /// `pop_raw`, inline. The indices are atomic accesses (sequentially consistent in Cranelift,
    /// which implies the release/acquire the protocol needs), the slot words plain loads and
    /// stores (hooked in hook mode, like every heap access).
    ///
    /// ```text
    /// push: t = tail; h = head (acquire); t - h >= cap -> false;
    ///       slot[t & mask] = fields; tail = t + 1 (release); true
    /// pop:  h = head; t = tail (acquire); h == t -> false (try_pop_or: the default);
    ///       fields = slot[h & mask]; head = h + 1 (release); true
    /// ```
    /// A class element is written word by word (`bool` as 0 or 1, `float` as its bits) into the
    /// slot and back; `try_pop_into` checks the frozen byte of the target first, as every write of
    /// a field does, and before it takes anything.
    fn ring_op(
        &mut self,
        pc: usize,
        st: &[Slot],
        sk: SyncKind,
        regs: [Reg; 3],
    ) -> Result<(), String> {
        let [x, h, a] = regs;
        let Kind::Ring(elem) = *kind(st, h) else {
            unreachable!("the analysis made r{h} a ring")
        };
        let ct = self.ct;
        let (class, fields): (Option<TypeId>, Vec<Kind>) = match elem {
            RingElem::Obj(t) => (Some(t), ring_fields(self.an.prog, t)?),
            e => (None, vec![e.value()]),
        };
        let payload = self.get(st, h);
        let tail_at = self.b.ins().iadd_imm_s(payload, i64::from(ct.ring_tail));
        let head_at = self.b.ins().iadd_imm_s(payload, i64::from(ct.ring_head));
        let push = sk == SyncKind::RingPush;
        // The result: a `bool`, or the element of `try_pop_or`.
        let result_kind = if sk == SyncKind::RingPopOr {
            elem.value()
        } else {
            Kind::Bool
        };
        let rty = cl_type(&result_kind).expect("a ring result has a machine value");
        let done = self.b.create_block();
        self.b.append_block_param(done, rty);
        if sk == SyncKind::RingPopInto {
            let o = self.get(st, a);
            let fz = self.ld(I8, flags(), o, ct.class_frozen);
            self.fault_if(fz, FAULT_FROZEN_WRITE, pc, &[]);
        }
        // `mine` is the index this side owns, `other` the one it reads from the other side.
        let (mine_at, other_at) = if push {
            (tail_at, head_at)
        } else {
            (head_at, tail_at)
        };
        let mine = self.b.ins().atomic_load(I64, flags(), mine_at);
        let other = self.b.ins().atomic_load(I64, flags(), other_at);
        self.tsan_edge(true, other_at);
        let blocked = if push {
            let used = self.b.ins().isub(mine, other);
            let cap = self.ld(I64, ro_flags(), payload, ct.ring_cap);
            let full = self
                .b
                .ins()
                .icmp(IntCC::UnsignedGreaterThanOrEqual, used, cap);
            #[cfg(test)]
            let full = if self.mutation == Mutation::RingIgnoreFull {
                self.b.ins().iconst(I8, 0)
            } else {
                full
            };
            full
        } else {
            self.b.ins().icmp(IntCC::Equal, mine, other)
        };
        let go = self.b.create_block();
        let stop = self.b.create_block();
        self.b.ins().brif(blocked, stop, &[], go, &[]);
        // Full or empty: `false`, or the default of `try_pop_or`.
        self.b.switch_to_block(stop);
        let none = if sk == SyncKind::RingPopOr {
            self.get(st, a)
        } else {
            self.b.ins().iconst(I8, 0)
        };
        self.b.ins().jump(done, &[none.into()]);
        self.b.switch_to_block(go);
        let slot = self.ring_slot(payload, mine, fields.len());
        let mut popped = None;
        for (i, k) in fields.iter().enumerate() {
            let at = 8 * i as i32;
            if push {
                let word = match (class, k) {
                    (Some(t), _) => {
                        let o = self.get(st, a);
                        let (base, off) = self.field_addr(o, t, i);
                        match k {
                            Kind::Int => self.ld(I64, flags(), base, off + ct.value_word),
                            Kind::Float => self.ld(F64, flags(), base, off + ct.value_word),
                            _ => {
                                let b = self.ld(I8, flags(), base, off + ct.value_byte);
                                self.b.ins().uextend(I64, b)
                            }
                        }
                    }
                    (None, Kind::Bool) => {
                        let v = self.get(st, a);
                        self.b.ins().uextend(I64, v)
                    }
                    (None, _) => self.get(st, a),
                };
                self.st(flags(), word, slot, at);
            } else {
                let word = match k {
                    Kind::Float => self.ld(F64, flags(), slot, at),
                    Kind::Int => self.ld(I64, flags(), slot, at),
                    _ => {
                        let w = self.ld(I64, flags(), slot, at);
                        self.b.ins().icmp_imm_u(IntCC::NotEqual, w, 0)
                    }
                };
                if let Some(t) = class {
                    let o = self.get(st, a);
                    let (base, off) = self.field_addr(o, t, i);
                    self.store_payload(k, base, off, word, flags());
                } else {
                    popped = Some(word);
                }
            }
        }
        self.tsan_edge(false, mine_at);
        let next = self.b.ins().iadd_imm_s(mine, 1);
        #[cfg(test)]
        let publish = !(push && self.mutation == Mutation::RingNoPublish);
        #[cfg(not(test))]
        let publish = true;
        if publish {
            self.b.ins().atomic_store(flags(), next, mine_at);
        }
        let ok = match popped {
            Some(v) => v,
            None => self.b.ins().iconst(I8, 1),
        };
        self.b.ins().jump(done, &[ok.into()]);
        self.b.switch_to_block(done);
        let r = self.b.block_params(done)[0];
        self.set(x, &result_kind, r);
        Ok(())
    }

    // ---- BufferSlot[T] ----

    /// `Op::Sync` of a `BufferSlot`, the audio side's reads: `swapped()` and `current()` are
    /// plain loads of the words that the host's latch wrote on this thread before the call
    /// (`colibri_core::sync::SlotBuf::latch`; design 8.4: the latch is the Rust layer's, once per
    /// block, never inside compiled code). No allocation, no atomic access and nothing for TSan:
    /// the edges are the latch's own atomics, in Rust. `latch`, `publish` and `collect` have no
    /// compiled form (the analysis refuses them).
    fn slot_op(&mut self, st: &[Slot], sk: SyncKind, x: Reg, h: Reg) -> Result<(), String> {
        let Kind::Slot(elem) = *kind(st, h) else {
            unreachable!("the analysis made r{h} a buffer slot")
        };
        let ct = self.ct;
        let payload = self.get(st, h);
        match sk {
            SyncKind::SlotSwapped => {
                let fl = self.sync_flags();
                let w = self.ld(I64, fl, payload, ct.slot_swapped);
                #[cfg(test)]
                let cc = if self.mutation == Mutation::SlotSwappedInverted {
                    IntCC::Equal
                } else {
                    IntCC::NotEqual
                };
                #[cfg(not(test))]
                let cc = IntCC::NotEqual;
                let b = self.b.ins().icmp_imm_u(cc, w, 0);
                self.set(x, &Kind::Bool, b);
            }
            SyncKind::SlotCurrent => {
                // The pair the latch left: the same view for the whole call (the buffer is not
                // given back before the next latch, which is after the call). The frozen byte is
                // 1: it is a `Slice`.
                let fl = self.sync_flags();
                let ptr = self.ld(I64, fl, payload, ct.slot_cur_ptr);
                let len = self.ld(I64, fl, payload, ct.slot_cur_len);
                #[cfg(test)]
                let len = if self.mutation == Mutation::SlotShortView {
                    self.b.ins().ushr_imm_u(len, 1)
                } else {
                    len
                };
                let frozen = self.b.ins().iconst(I8, 1);
                self.set_parts(x, &Kind::Buf(elem), &[ptr, len, frozen]);
            }
            _ => {
                return Err(
                    "the latch and the main thread's half of a buffer slot have no compiled form"
                        .into(),
                );
            }
        }
        Ok(())
    }

    // ---- buffers ----

    /// The address of element `ix` of a view of `el` (the index is in range).
    fn elem_addr(&mut self, v: View, ix: Value, el: ElemKind) -> Value {
        let off = self.b.ins().imul_imm_s(ix, el_size(el));
        self.b.ins().iadd(v.ptr, off)
    }

    /// `b[i]`, `b[i] = x`, `b.len()` (`Op::Buf`): the bounds compare, then a load or store of the
    /// element's width. A write checks the frozen byte first, then the index, as `BufObj::set`
    /// does. `f32` is widened with `fpromote` (`BufGetW`) and narrowed with `fdemote`
    /// (`BufSetN`), the instructions of `as f64` and `as f32`.
    fn buf_op(
        &mut self,
        pc: usize,
        st: &[Slot],
        bk: BufKind,
        regs: [Reg; 3],
    ) -> Result<(), String> {
        let [x, b, i] = regs;
        let Kind::Buf(el) = *kind(st, b) else {
            return Err("a buffer instruction on a value that is not a buffer".into());
        };
        let v = self.view(st, b);
        if bk == BufKind::BufLen {
            self.set(x, &Kind::Int, v.len);
            return Ok(());
        }
        let ix = self.get(st, i);
        let writes = matches!(bk, BufKind::BufSet | BufKind::BufSetN);
        if writes {
            self.fault_if(v.frozen, FAULT_FROZEN_WRITE, pc, &[]);
        }
        self.check_bounds(ix, v.len, pc);
        let addr = self.elem_addr(v, ix, el);
        let fl = self.elem_flags();
        if writes {
            let val = self.get(st, x);
            let val = match (bk, el) {
                (BufKind::BufSetN, _) => self.b.ins().fdemote(F32, val),
                (_, ElemKind::I32) => self.b.ins().ireduce(I32, val),
                (_, ElemKind::U8) => self.b.ins().ireduce(I8, val),
                _ => val,
            };
            self.st(fl, val, addr, 0);
            return Ok(());
        }
        let loaded = match el {
            ElemKind::F32 => self.ld(F32, fl, addr, 0),
            ElemKind::F64 => self.ld(F64, fl, addr, 0),
            ElemKind::I32 => {
                let w = self.ld(I32, fl, addr, 0);
                self.b.ins().sextend(I64, w)
            }
            ElemKind::I64 => self.ld(I64, fl, addr, 0),
            ElemKind::U8 => {
                let w = self.ld(I8, fl, addr, 0);
                self.b.ins().uextend(I64, w)
            }
        };
        if bk == BufKind::BufGetW {
            let wide = self.b.ins().fpromote(F64, loaded);
            self.set(x, &Kind::Float, wide);
        } else {
            self.set(x, &elem_kind_of(el), loaded);
        }
        Ok(())
    }

    /// A bulk operation: a call of a kernel through the table, after the frozen check of the
    /// destination (the interpreter checks it first, then the lengths, which the kernel does).
    /// The kernel may fault (the lengths differ): the call is followed by the test of the block.
    fn bulk(&mut self, pc: usize, st: &[Slot], which: Builtin, window: Reg) -> Result<(), String> {
        let Kind::Buf(el) = *kind(st, window) else {
            return Err("a bulk operation on a value that is not a buffer".into());
        };
        let sl = self.ct.slots;
        let dst = self.view(st, window);
        self.fault_if(dst.frozen, FAULT_FROZEN_WRITE, pc, &[]);
        let elem = self.b.ins().iconst(I32, i64::from(kernel_elem(el)));
        let arg = |k: u16| window + k;
        let io = self.io;
        match which {
            Builtin::BufFill => {
                let x = self.get(st, arg(1));
                // The bits of the value: an `f32` in the low 32 bits.
                let bits = match el {
                    ElemKind::F32 => {
                        let w = self.b.ins().bitcast(I32, MemFlagsData::new(), x);
                        self.b.ins().uextend(I64, w)
                    }
                    ElemKind::F64 => self.b.ins().bitcast(I64, MemFlagsData::new(), x),
                    _ => x,
                };
                self.call_table(
                    sl.buf_fill,
                    &[I64, I64, I64, I32, I64],
                    None,
                    &[io, dst.ptr, dst.len, elem, bits],
                );
            }
            Builtin::BufScale => {
                let k = self.get(st, arg(1));
                self.call_table(
                    sl.buf_scale,
                    &[I64, I64, I64, I32, F64],
                    None,
                    &[io, dst.ptr, dst.len, elem, k],
                );
            }
            Builtin::BufCopyFrom => {
                let src = self.view(st, arg(1));
                self.call_table(
                    sl.buf_copy,
                    &[I64, I64, I64, I64, I64, I32],
                    None,
                    &[io, dst.ptr, dst.len, src.ptr, src.len, elem],
                );
            }
            Builtin::BufAddFrom | Builtin::BufScaleFrom => {
                let src = self.view(st, arg(1));
                let k = self.get(st, arg(2));
                let slot = if which == Builtin::BufAddFrom {
                    sl.buf_add_from
                } else {
                    sl.buf_scale_from
                };
                self.call_table(
                    slot,
                    &[I64, I64, I64, I64, I64, I32, F64],
                    None,
                    &[io, dst.ptr, dst.len, src.ptr, src.len, elem, k],
                );
            }
            other => return Err(format!("the built-in {other:?} has no compiled form")),
        }
        self.complete_fault_if_any(pc);
        Ok(())
    }

    /// A conversion (see [`Conv`]).
    fn convert(&mut self, how: Conv, x: Value, pc: usize) -> Value {
        match how {
            Conv::Same => x,
            Conv::F32ToFloat => self.b.ins().fpromote(F64, x),
            Conv::FloatToF32 => self.b.ins().fdemote(F32, x),
            Conv::IntToFloat => self.b.ins().fcvt_from_sint(F64, x),
            Conv::IntToF32 => self.b.ins().fcvt_from_sint(F32, x),
            Conv::IntToInt(ty) => {
                // `x` fits when `x - min` is an unsigned number up to `max - min`.
                let (min, max) = int_range(ty);
                let shifted = self.b.ins().iadd_imm_s(x, min.wrapping_neg());
                let span = self.b.ins().iconst(I64, max.wrapping_sub(min));
                let bad = self.b.ins().icmp(IntCC::UnsignedGreaterThan, shifted, span);
                self.fault_if(bad, FAULT_CONVERT, pc, &[]);
                x
            }
            Conv::IntToU64 => {
                let neg = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, x, 0);
                self.fault_if(neg, FAULT_CONVERT, pc, &[]);
                x
            }
            Conv::U64ToInt(ty) => {
                let (_, max) = int_range(ty);
                let over = self.b.ins().icmp_imm_u(IntCC::UnsignedGreaterThan, x, max);
                self.fault_if(over, FAULT_CONVERT, pc, &[]);
                x
            }
            Conv::U64ToFloat => self.b.ins().fcvt_from_uint(F64, x),
            Conv::U64ToF32 => self.b.ins().fcvt_from_uint(F32, x),
            Conv::FloatToInt(ty) => self.float_to_int(x, ty, pc),
            Conv::F32ToInt(ty) => {
                let wide = self.b.ins().fpromote(F64, x);
                self.float_to_int(wide, ty, pc)
            }
        }
    }

    /// `ty(x)` of a `float`: truncated toward zero, and the `CONVERT` fault for `nan` and for a
    /// value outside the type. The interpreter's test is `trunc(x) >= min && trunc(x) < max + 1`,
    /// both bounds exact in `f64`; without the `trunc` (a libcall on the SSE2 baseline) it is
    /// `x > min - 1` for the types narrower than 64 bits (`min - 1` is exact there: an integer
    /// above `x` has the same truncation as `min` or more) and `x >= min` for `int` (`-2^63 - 1`
    /// is not an `f64`, and no `f64` lies between it and `-2^63`), and `x < max + 1` for all. A
    /// `nan` is false in every compare, so it faults with the rest. The conversion that follows
    /// is the saturating one: in range it is the truncation, and it never traps.
    fn float_to_int(&mut self, x: Value, ty: IntTy, pc: usize) -> Value {
        let min = ty.min() as f64;
        let above = (ty.max() + 1) as f64;
        let low = if ty == IntTy::I64 {
            let k = self.b.ins().f64const(min);
            self.b.ins().fcmp(FloatCC::GreaterThanOrEqual, x, k)
        } else {
            let k = self.b.ins().f64const(min - 1.0);
            self.b.ins().fcmp(FloatCC::GreaterThan, x, k)
        };
        let k = self.b.ins().f64const(above);
        let high = self.b.ins().fcmp(FloatCC::LessThan, x, k);
        let ok = self.b.ins().band(low, high);
        let bad = self.b.ins().bxor_imm_s(ok, 1);
        self.fault_if(bad, FAULT_CONVERT, pc, &[]);
        if ty == IntTy::U64 {
            self.b.ins().fcvt_to_uint_sat(I64, x)
        } else {
            self.b.ins().fcvt_to_sint_sat(I64, x)
        }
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
            | Op::SkipIfDead { .. }
            | Op::DropCheck { .. }
            | Op::Drop { .. }
            | Op::DropInert { .. }
            | Op::DropN { .. }
            | Op::LoadUnit { .. } => {}
            Op::Loop { off, .. } | Op::Jmp { off } => {
                // A back edge pays one step of the budget.
                if matches!(op, Op::Loop { .. }) {
                    self.charge_back_edge(pc);
                }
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
                CoValue::U64(u) => {
                    let v = self.b.ins().iconst(I64, *u as i64);
                    self.set(d, &Kind::Int, v);
                }
                CoValue::Float(f) => {
                    let v = self.b.ins().f64const(*f);
                    self.set(d, &Kind::Float, v);
                }
                CoValue::F32(f) => {
                    let v = self.b.ins().f32const(*f);
                    self.set(d, &Kind::F32, v);
                }
                CoValue::Bool(x) => {
                    let v = self.b.ins().iconst(I8, i64::from(*x));
                    self.set(d, &Kind::Bool, v);
                }
                // A string: the object's own bytes of the literal and its length. (A message of a
                // `panic` or an `assert` reads the register's constant, never these values, and
                // the optimiser drops them.)
                CoValue::Str(text) => {
                    let gv = *self
                        .strs
                        .get(&**text)
                        .ok_or("a string literal without data (compiler defect)")?;
                    let ptr = self.b.ins().symbol_value(I64, gv);
                    let len = self.b.ins().iconst(I64, text.len() as i64);
                    self.set_parts(d, &Kind::Str(Some(k)), &[ptr, len]);
                }
                other => return Err(format!("a constant {other:?}")),
            },
            Op::GetGlobal { d, g } | Op::GetGlobalChecked { d, g } => self.get_global(pc, d, g)?,
            Op::Copy { d, s } | Op::Move { d, s } | Op::StoreLocal { l: d, s } => {
                let k = kind(st, s).clone();
                let vals = self.get_parts(st, s);
                self.set_parts(d, &k, &vals);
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
            Op::LtI { d, a, b } => {
                #[cfg(test)]
                let cc = match self.mutation {
                    Mutation::LtAsLe => IntCC::SignedLessThanOrEqual,
                    _ => IntCC::SignedLessThan,
                };
                #[cfg(not(test))]
                let cc = IntCC::SignedLessThan;
                icmp!(d, a, b, cc)
            }
            Op::LeI { d, a, b } => icmp!(d, a, b, IntCC::SignedLessThanOrEqual),
            Op::EqI { d, a, b } => icmp!(d, a, b, IntCC::Equal),
            Op::NeI { d, a, b } => icmp!(d, a, b, IntCC::NotEqual),
            // The operators the bytecode compiler leaves to the generic instruction: a comparison
            // of two `bool`s (0 or 1: `false < true`), of two `f32`s or two `u64`s, the arithmetic
            // of every type but `int` and `float` (and a `float`'s `%`), and the bit operations.
            Op::Binary { d, a, b } => {
                // Two `str`s: equal bytes, through the `str_eq` slot. The shim answers 1 or 0;
                // the lengths are compared first, inline, so that two strings of different
                // lengths never leave the function.
                if let BinOp::Cmp(c @ (CmpOp::Eq | CmpOp::Ne), Operand::Str) =
                    self.an.binary_op(pc)?
                {
                    let (x, y) = (self.get_parts(st, a), self.get_parts(st, b));
                    let v = self.str_eq(c == CmpOp::Eq, &x, &y);
                    self.set(d, &Kind::Bool, v);
                    return Ok(false);
                }
                let (x, y) = (self.get(st, a), self.get(st, b));
                match self.an.binary_op(pc)? {
                    BinOp::Cmp(c, Operand::Bool) => {
                        let v = self.b.ins().icmp(unsigned_cc(c), x, y);
                        self.set(d, &Kind::Bool, v);
                    }
                    BinOp::Cmp(c, Operand::Int(ty)) => {
                        let cc = if ty.is_signed() || ty.bits() < 64 {
                            signed_cc(c)
                        } else {
                            unsigned_cc(c)
                        };
                        let v = self.b.ins().icmp(cc, x, y);
                        self.set(d, &Kind::Bool, v);
                    }
                    BinOp::Cmp(c, Operand::F32) => {
                        // Rust's operators on `f32`: false for every compare with a `nan`, but `!=`.
                        let cc = match c {
                            CmpOp::Eq => FloatCC::Equal,
                            CmpOp::Ne => FloatCC::NotEqual,
                            CmpOp::Lt => FloatCC::LessThan,
                            CmpOp::Le => FloatCC::LessThanOrEqual,
                            CmpOp::Gt => FloatCC::GreaterThan,
                            CmpOp::Ge => FloatCC::GreaterThanOrEqual,
                        };
                        let v = self.b.ins().fcmp(cc, x, y);
                        self.set(d, &Kind::Bool, v);
                    }
                    BinOp::Arith(op, Num::Int(ty)) => {
                        let v = self.int_arith(op, ty, x, y, pc);
                        self.set(d, &Kind::Int, v);
                    }
                    BinOp::Arith(op, Num::F32) => {
                        let v = match op {
                            ArithOp::Add => self.b.ins().fadd(x, y),
                            ArithOp::Sub => self.b.ins().fsub(x, y),
                            ArithOp::Mul => self.b.ins().fmul(x, y),
                            ArithOp::Div => self.b.ins().fdiv(x, y),
                            ArithOp::Rem => self.float_rem(x, y, true),
                        };
                        self.set(d, &Kind::F32, v);
                    }
                    BinOp::Arith(ArithOp::Rem, Num::Float) => {
                        let v = self.float_rem(x, y, false);
                        self.set(d, &Kind::Float, v);
                    }
                    BinOp::Bit(op, ty) => {
                        let v = self.int_bit(op, ty, x, y, pc);
                        self.set(d, &Kind::Int, v);
                    }
                    other => return Err(format!("the operator {other:?}")),
                }
            }
            Op::Unary { d, a, site } => {
                let x = self.get(st, a);
                match self.an.unary_op(site)? {
                    UnOp::Neg(Num::Int(ty)) => {
                        let v = self.int_neg(ty, x, pc);
                        self.set(d, &Kind::Int, v);
                    }
                    UnOp::BitNot(ty) => {
                        let v = self.int_not(ty, x);
                        self.set(d, &Kind::Int, v);
                    }
                    UnOp::Neg(Num::F32) => {
                        let v = self.float_neg(x);
                        self.set(d, &Kind::F32, v);
                    }
                    UnOp::Neg(Num::Float) => {
                        let v = self.float_neg(x);
                        self.set(d, &Kind::Float, v);
                    }
                    other => return Err(format!("the operator {other:?}")),
                }
            }
            Op::AddF { d, a, b } => fbin!(d, a, b, fadd),
            Op::SubF { d, a, b } => {
                #[cfg(test)]
                let (a, b) = if self.mutation == Mutation::SwapSubF {
                    (b, a)
                } else {
                    (a, b)
                };
                fbin!(d, a, b, fsub)
            }
            Op::MulF { d, a, b } => fbin!(d, a, b, fmul),
            Op::DivF { d, a, b } => fbin!(d, a, b, fdiv),
            Op::NegF { d, a } => {
                let x = self.get(st, a);
                let v = self.float_neg(x);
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
            Op::JmpNotLtI { a, b, off } => {
                // The budget of a counted `for` is its trip count, paid once as the loop is
                // entered: before the vector plan takes over, so the vector loop and the scalar
                // loop that finishes it are charged the same (and neither charges on its back
                // edge).
                let counted = self.budget && self.an.counted_for(pc).is_some();
                // A counted loop of the vectorizer's idiom enters the scalar loop through the
                // vector loop.
                if let Some(plan) = self.vector_plan(pc) {
                    let x = self.get(st, a);
                    let y = self.get(st, b);
                    let c = self.b.ins().icmp(IntCC::SignedLessThan, x, y);
                    let (t, f) = (self.block(jt(i64::from(off))), self.block(pc + 1));
                    let pre = self.b.create_block();
                    self.b.ins().brif(c, pre, &[], t, &[]);
                    self.b.switch_to_block(pre);
                    if counted {
                        let n = self.trip_count(x, y, false);
                        self.charge(n, pc);
                    }
                    self.emit_vector(pc, st, &plan, f);
                    return Ok(true);
                }
                if counted {
                    let (x, y) = (self.get(st, a), self.get(st, b));
                    self.counted_guard(pc, x, y, false, off);
                    return Ok(true);
                }
                jmp_not!(self.get(st, b), a, IntCC::SignedLessThan, off)
            }
            Op::JmpNotLeI { a, b, off } => {
                if self.budget && self.an.counted_for(pc).is_some() {
                    let (x, y) = (self.get(st, a), self.get(st, b));
                    self.counted_guard(pc, x, y, true, off);
                    return Ok(true);
                }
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
            // `none` is 0 and `some(object)` the object's address (design 6.2, 7.4.6).
            Op::NewVariant { d, .. } => {
                let (k, v) = match eff.defs[0].1.clone() {
                    k @ Kind::OptSome(_) => {
                        let Op::NewVariant { site, .. } = op else {
                            unreachable!()
                        };
                        let Some(crate::bytecode::Site::Variant(_, _, regs)) =
                            self.an.chunk.sites.get(usize::from(site))
                        else {
                            unreachable!("the analysis read the site")
                        };
                        (k, self.get(st, regs[0]))
                    }
                    k => (k, self.b.ins().iconst(I64, 0)),
                };
                self.set(d, &k, v);
            }
            // The test of an `Option`: the word is the object's address or 0. A test whose
            // outcome the analysis knows has one successor (as a known `bool` has).
            Op::TestVariant { r, v } => {
                if let [to] = eff.succs[..] {
                    if to == pc + 1 {
                        return Ok(false);
                    }
                    let t = self.block(to);
                    self.b.ins().jump(t, &[]);
                    return Ok(true);
                }
                let x = self.get(st, r);
                let c = if v == colibri_check::types::VARIANT_SOME {
                    self.b.ins().icmp_imm_s(IntCC::NotEqual, x, 0)
                } else {
                    self.b.ins().icmp_imm_s(IntCC::Equal, x, 0)
                };
                #[cfg(test)]
                let c = if self.mutation == Mutation::OptionNeverSome {
                    let never = v == colibri_check::types::VARIANT_SOME;
                    self.b.ins().iconst(I8, i64::from(!never))
                } else {
                    c
                };
                let (pass, fail) = (self.block(eff.succs[0]), self.block(eff.succs[1]));
                self.b.ins().brif(c, pass, &[], fail, &[]);
                return Ok(true);
            }
            // The object of a `some`: the same address, but a value of its own that the promotion
            // pass cannot rebuild before a loop (see `promote.rs`, "Speculation"): the `or` is
            // the marker, and the optimiser folds it away after the pass.
            Op::Unpack { d, s, .. } | Op::UnpackMove { l: d, s, .. } => {
                let x = self.get(st, s);
                #[cfg(test)]
                let marked = self.mutation != Mutation::OptionNoMarker;
                #[cfg(not(test))]
                let marked = true;
                let obj = if marked {
                    let zero = self.b.ins().iconst(I64, 0);
                    self.b.ins().bor(x, zero)
                } else {
                    x
                };
                let k = eff.defs[0].1.clone();
                self.set(d, &k, obj);
                if matches!(op, Op::UnpackMove { .. }) {
                    let t = self.block(pc + 2);
                    self.b.ins().jump(t, &[]);
                    return Ok(true);
                }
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
                    Lit::U64(u) => self.b.ins().icmp_imm_s(IntCC::Equal, x, *u as i64),
                    other => return Err(format!("a pattern on the literal {other:?}")),
                };
                let (pass, fail) = (self.block(eff.succs[0]), self.block(eff.succs[1]));
                self.b.ins().brif(c, pass, &[], fail, &[]);
                return Ok(true);
            }
            Op::TestRange { r, site } => {
                // `lo <= x` and `x < hi` (`x <= hi` for `..=`), each end that is there, as the
                // interpreter's `range_matches`: signed for the types whose register holds the
                // value (`i64` and every narrower type, in the register form), unsigned for a
                // `u64`, whose register holds its 64 bits. Both are exact: the bounds the checker
                // lets through are in the scrutinee's type.
                let x = self.get(st, r);
                let RangeTest {
                    lo,
                    hi,
                    inclusive,
                    unsigned,
                } = self.an.test_range(site)?;
                let bound = |l: &Lit| match l {
                    Lit::Int(i) => Ok(*i),
                    Lit::U64(u) => Ok(*u as i64),
                    other => Err(format!("a range pattern on the literal {other:?}")),
                };
                let (above, below) = if unsigned {
                    (
                        IntCC::UnsignedGreaterThanOrEqual,
                        if inclusive {
                            IntCC::UnsignedLessThanOrEqual
                        } else {
                            IntCC::UnsignedLessThan
                        },
                    )
                } else {
                    (
                        IntCC::SignedGreaterThanOrEqual,
                        if inclusive {
                            IntCC::SignedLessThanOrEqual
                        } else {
                            IntCC::SignedLessThan
                        },
                    )
                };
                let mut hit = None;
                for (end, cc) in [(lo, above), (hi, below)] {
                    let Some(end) = end else { continue };
                    let k = self.b.ins().iconst(I64, bound(end)?);
                    let c = self.b.ins().icmp(cc, x, k);
                    hit = Some(match hit {
                        Some(h) => self.b.ins().band(h, c),
                        None => c,
                    });
                }
                // `..` alone is a wildcard, which the checker does not make a range.
                let Some(hit) = hit else {
                    return Err("a range pattern with no bound".into());
                };
                let (pass, fail) = (self.block(eff.succs[0]), self.block(eff.succs[1]));
                self.b.ins().brif(hit, pass, &[], fail, &[]);
                return Ok(true);
            }
            Op::Call { d, base, site } => {
                let f = self.an.call_site(site)?;
                let callee = &self.an.prog.fns[f.0 as usize];
                let mut args = vec![self.io];
                for k in 0..callee.sig.params.len() {
                    args.extend(self.get_parts(st, base + k as u16));
                }
                let fr = self.funcs[&f];
                let inst = self.b.ins().call(fr, &args);
                let res = self.b.inst_results(inst).to_vec();
                let ret = eff.defs.last().expect("the result's kind").1.clone();
                self.set_parts(d, &ret, &res);
                let ct = self.ct;
                let code = self
                    .b
                    .ins()
                    .load(I32, flags(), self.io, ct.io_fault + ct.io_fault_code);
                let cont = self.b.create_block();
                self.b.ins().brif(code, self.fault_ret, &[], cont, &[]);
                self.b.switch_to_block(cont);
            }
            Op::CallDyn { d, base, site } | Op::CallBound { d, base, site } => {
                self.dyn_call(pc, st, eff, d, base, site)?;
            }
            Op::Return { s } | Op::ReturnCopy { s } => {
                let vals = if cl_types(&self.an.ret).is_empty() {
                    vec![]
                } else {
                    self.get_parts(st, s)
                };
                self.ret(&vals);
                return Ok(true);
            }
            Op::ReturnUnit => {
                self.ret(&[]);
                return Ok(true);
            }
            // `for x in list`: the guard's iteration count goes up for the whole loop, so a write
            // to the list in the body is the held-list fault (`check_list_writable`); the frozen
            // bit above the count is left alone, as `GuardToken` does (a frozen list may be
            // iterated). The count cannot reach the interpreter's "too many concurrent
            // iterations" (2^31 holds of one list) in compiled code: every hold is a live frame
            // or a loop of one.
            Op::HoldIter { r } => {
                let p = self.get(st, r);
                self.guard_count(p, 1);
            }
            Op::Unhold => {
                let r = self.an.unholds[&pc];
                let p = self.get(st, r);
                self.guard_count(p, -1);
            }
            // The next item: in range, one step of the budget and the element (as `ListGetAt`,
            // the index is in range by the compare), the position up by one, and the jump over
            // the `Jmp` that leaves the loop; out of range, that `Jmp`.
            Op::ForListNext { d, a } => {
                let p = self.get(st, a);
                let pos = self.get(st, a + 1);
                let len = self.ld(I64, flags(), p, self.ct.list_len);
                let more = self.b.ins().icmp(IntCC::UnsignedLessThan, pos, len);
                let (item, done) = (self.block(pc + 2), self.block(pc + 1));
                let take = self.b.create_block();
                self.b.ins().brif(more, take, &[], done, &[]);
                self.b.switch_to_block(take);
                if self.budget {
                    let one = self.b.ins().iconst(I64, 1);
                    self.charge(one, pc);
                }
                let buf = self.ld(I64, flags(), p, self.ct.list_ptr);
                let off = self.b.ins().imul_imm_s(pos, i64::from(self.ct.value_size));
                let addr = self.b.ins().iadd(buf, off);
                let k = eff.defs[0].1.clone();
                self.load_payload(d, &k, addr, 0, flags());
                let one = self.b.ins().iconst(I64, 1);
                let next = self.b.ins().iadd(pos, one);
                self.set(a + 1, &Kind::Int, next);
                self.b.ins().jump(item, &[]);
                return Ok(true);
            }
            Op::ListLen { d, l } => {
                let p = self.get(st, l);
                let n = self.ld(I64, flags(), p, self.ct.list_len);
                self.set(d, &Kind::Int, n);
            }
            Op::ListGetAt { d, l, i } => {
                let p = self.get(st, l);
                let ix = self.get(st, i);
                let len = self.ld(I64, flags(), p, self.ct.list_len);
                self.check_bounds(ix, len, pc);
                let buf = self.ld(I64, flags(), p, self.ct.list_ptr);
                let a = self.b.ins().imul_imm_s(ix, i64::from(self.ct.value_size));
                let addr = self.b.ins().iadd(buf, a);
                let k = eff.defs[0].1.clone();
                self.load_payload(d, &k, addr, 0, flags());
            }
            Op::ListSetAt { l, i, v } => {
                let p = self.get(st, l);
                let ix = self.get(st, i);
                let val = self.get(st, v);
                let k = kind(st, v).clone();
                // The guard first, then the index, as `ListObj::assign` does.
                self.check_list_writable(p, pc);
                let len = self.ld(I64, flags(), p, self.ct.list_len);
                self.check_bounds(ix, len, pc);
                let buf = self.ld(I64, flags(), p, self.ct.list_ptr);
                let a = self.b.ins().imul_imm_s(ix, i64::from(self.ct.value_size));
                let addr = self.b.ins().iadd(buf, a);
                let fl = self.list_flags();
                self.store_payload(&k, addr, 0, val, fl);
            }
            Op::ObjGet { d, o, idx } => {
                let t = class_of(st, o);
                let ov = self.get(st, o);
                let (base, off) = self.field_addr(ov, t, usize::from(idx));
                let k = eff.defs[0].1.clone();
                let fl = self.field_flags(t, usize::from(idx));
                self.load_payload(d, &k, base, off, fl);
            }
            Op::PlaceGet { d, a, .. } => {
                let idx = self.an.field_place(pc)?;
                let t = class_of(st, a);
                let ov = self.get(st, a);
                let (base, off) = self.field_addr(ov, t, idx);
                let k = eff.defs[0].1.clone();
                let fl = self.field_flags(t, idx);
                self.load_payload(d, &k, base, off, fl);
            }
            Op::PlaceSet { a, v, .. } => {
                let idx = self.an.field_place(pc)?;
                let t = class_of(st, a);
                let k = kind(st, v).clone();
                let ov = self.get(st, a);
                let val = self.get(st, v);
                // A frozen object (a `const`, or the copy of a `Shared`) refuses every write.
                #[cfg(test)]
                let checked = self.mutation != Mutation::NoFrozenCheck;
                #[cfg(not(test))]
                let checked = true;
                if checked {
                    let fz = self.ld(I8, flags(), ov, self.ct.class_frozen);
                    self.fault_if(fz, FAULT_FROZEN_WRITE, pc, &[]);
                }
                let (base, off) = self.field_addr(ov, t, idx);
                #[cfg(test)]
                if self.mutation == Mutation::SkipFieldStore {
                    return Ok(false);
                }
                let fl = self.field_flags(t, idx);
                self.store_payload(&k, base, off, val, fl);
            }
            Op::Math { f, d, a, b } => {
                let slot = self.ct.slots.math[host::math_fn_index(f)];
                let x = self.get(st, a);
                let v = if f.arity() == 2 {
                    let y = self.get(st, b);
                    self.table_f2(slot, x, y)
                } else if f == MathFn::Trunc {
                    self.float_round(RoundKind::Trunc, x)
                } else {
                    self.table_f1(slot, x)
                };
                self.set(d, &Kind::Float, v);
            }
            Op::CallHost { d, base, site } => {
                let call = host::host_call(self.an.prog, &self.an.chunk, site)?;
                match call.lowering {
                    Lowering::Math(m) => {
                        let mut args = Vec::new();
                        for k in 0..call.params.len() {
                            args.extend(self.get_parts(st, base + k as u16));
                        }
                        let v = self.math_host(m, &args, pc);
                        self.set(d, &call.ret, v);
                    }
                    Lowering::Io(acc) => {
                        // An `@io` receiver has no machine value (it is `self.io`).
                        let mut args = Vec::new();
                        for k in 0..call.params.len() {
                            args.extend(self.get_parts(st, base + k as u16));
                        }
                        self.io_accessor(acc, &args, d, &call.ret, pc);
                    }
                    Lowering::Shim => self.call_shim(st, &call, d, base, pc),
                }
            }
            Op::Intrinsic { d, base, site } => match host::intrinsic_call(&self.an.chunk, site)? {
                IntrinsicCall::Num(call) => {
                    let mut args = Vec::new();
                    for k in 0..call.params.len() {
                        args.push(self.get(st, base + k as u16));
                    }
                    let v = self.num_method(call.m, call.num, &args, pc);
                    self.set(d, &call.ret, v);
                }
                IntrinsicCall::Convert(call) => {
                    let x = self.get(st, base);
                    let v = self.convert(call.how, x, pc);
                    self.set(d, &call.ret, v);
                }
                IntrinsicCall::Panic => {
                    let at = self.message_index(pc)?;
                    let blk = self.fault_block_aux(FAULT_PANIC, self.an.lines[pc], at);
                    self.b.ins().jump(blk, &[]);
                    return Ok(true);
                }
                IntrinsicCall::Assert => {
                    let at = self.message_index(pc)?;
                    let cond = self.get(st, base);
                    let failed = self.b.ins().bxor_imm_s(cond, 1);
                    self.fault_if_aux(failed, FAULT_ASSERT, pc, at);
                }
            },
            Op::Coerce { d, s, .. } => {
                let x = self.get(st, s);
                let v = self.b.ins().fpromote(F64, x);
                self.set(d, &Kind::Float, v);
            }
            Op::Buf { kind: bk, x, b, i } => self.buf_op(pc, st, bk, [x, b, i])?,
            Op::Sync {
                kind: sk @ (SyncKind::RingPush | SyncKind::RingPopInto | SyncKind::RingPopOr),
                x,
                h,
                a,
            } => self.ring_op(pc, st, sk, [x, h, a])?,
            Op::Sync {
                kind:
                    sk @ (SyncKind::SlotPublish
                    | SyncKind::SlotCollect
                    | SyncKind::SlotLatch
                    | SyncKind::SlotCurrent
                    | SyncKind::SlotSwapped),
                x,
                h,
                ..
            } => self.slot_op(st, sk, x, h)?,
            Op::Sync { kind: sk, x, h, a } => self.sync_op(pc, st, sk, [x, h, a])?,
            Op::Builtin { base, site, .. } => {
                let (which, _) = host::builtin_site(&self.an.chunk, site)?;
                self.bulk(pc, st, which, base)?;
            }
            other => return Err(format!("this instruction has no compiled form: {other:?}")),
        }
        Ok(false)
    }
}
