//! Leaf closures in machine code: the loops of the list built-ins over a leaf body, compiled
//! (`crate::leaf` describes the leaf contract; this is its Cranelift form, `speed-plan.md` 1b).
//!
//! A hot leaf (`LEAF_HOT` elements seen so far, counted by `Machine::leaf_native`) gets one
//! function per built-in shape (`Mode`): the whole loop over the list's elements, with the body
//! lowered inline from the typed program of `Leaf::build`:
//!
//! ```text
//! fn(args: *mut LeafArgs) -> DONE | ABANDON | FULL
//! ```
//!
//! Per element: the tag test of each parameter the body reads, the body (checked integer
//! operations with `*_overflow`, an explicit test for a zero divisor and `MIN / -1`), and the
//! result: stored as a `Value` (map), copied when the predicate holds (filter), the index of the
//! first hit (any, all, find, find_index), or the next accumulator (fold). Whatever the interpreter
//! of `leaf.rs` abandons (an overflow, a zero divisor, an element of another kind than the body
//! reads) returns `ABANDON`, and the caller leaves the work to the generic path exactly as it
//! does when the Rust loop abandons. The loops contain no call, no allocation and no safepoint: the
//! caller has charged the budget up front, as for the Rust loop.
//!
//! Only leaves whose parameters and result are `int`, `float` or `bool` get a function: a struct
//! parameter or a result that is passed on (`Ret::Param`, `Ret::Field`) needs reference counts
//! and the layout of `Rc`, which this module does not assume. Those stay in the Rust loop.
//!
//! # The layout this relies on
//!
//! `Value` is `repr(u8)` (a `u8` tag, then the fields as `repr(C)`): `Int` and `Float` keep their
//! payload at offset 8, `Bool` at offset 1. [`layout`] checks that once, by building values and
//! reading them back through those offsets, and without a match no leaf is compiled.
//!
//! # Lifetime
//!
//! A [`LeafCode`] holds an `Rc` of the code module (`JitHandle`) its function lives in, and the
//! leaf holds the `LeafCode`; a run clones the `Rc<LeafCode>` first, so the code outlives the run
//! even if the chunk, and with it the leaf, were dropped meanwhile (it cannot be: the caller holds
//! the chunk, but the rule is kept here and not by that accident).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::OnceLock;

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::types::{F64, I8, I64};
use cranelift_codegen::ir::{
    AbiParam, Block, InstBuilder, MemFlagsData, UserFuncName, Value as IrValue,
};
use cranelift_frontend::{FunctionBuilder, Variable};
use cranelift_module::{Linkage, Module};

use super::jit::JitHandle;
use super::lower::Declined;
use crate::leaf::{Ins, Leaf, LeafResult, Param, Ret};
use crate::machine::{Machine, NativeMode};
use colibri_check::hir::Builtin;
use colibri_core::heap::ListObj;
use colibri_core::value::Value;

/// Elements a leaf has been run over (all calls together) before `auto` compiles its loops.
pub(crate) const LEAF_HOT: u64 = 4096;

/// What a loop function returns.
const DONE: u32 = 0;
const ABANDON: u32 = 1;
/// A filter keeps element `i` and its output has no room for it: the caller pushes the element
/// (`push` grows the buffer, exactly as it does in the Rust loop) and calls again from `i + 1`.
const FULL: u32 = 2;

/// The block of arguments and results of a loop function. `repr(C)`: the code addresses the
/// fields by offset.
#[repr(C)]
struct LeafArgs {
    /// The list's elements.
    items: *const Value,
    n: u64,
    /// Map: room for `n` values. Filter: room for `cap` values, written from `j`; a kept element
    /// that finds no room returns `FULL` with `i` on it, so the buffer only grows for an element
    /// that is kept (as `push` grows it).
    out: *mut Value,
    cap: u64,
    /// The next element to run (in), the element it stopped at (out): for a search, the first hit,
    /// or `n`.
    i: u64,
    /// Filter: how many values are in `out`.
    j: u64,
    /// Fold: the accumulator.
    acc: i64,
    /// What the bodies' own `Step`s charged.
    extra: u64,
}

const OFF_ITEMS: i32 = std::mem::offset_of!(LeafArgs, items) as i32;
const OFF_N: i32 = std::mem::offset_of!(LeafArgs, n) as i32;
const OFF_OUT: i32 = std::mem::offset_of!(LeafArgs, out) as i32;
const OFF_CAP: i32 = std::mem::offset_of!(LeafArgs, cap) as i32;
const OFF_I: i32 = std::mem::offset_of!(LeafArgs, i) as i32;
const OFF_J: i32 = std::mem::offset_of!(LeafArgs, j) as i32;
const OFF_ACC: i32 = std::mem::offset_of!(LeafArgs, acc) as i32;
const OFF_EXTRA: i32 = std::mem::offset_of!(LeafArgs, extra) as i32;

/// Where the parts of a `Value` are.
#[derive(Clone, Copy, Debug)]
struct Layout {
    tag_int: u8,
    tag_float: u8,
    tag_bool: u8,
}

const SIZE: i64 = std::mem::size_of::<Value>() as i64;
/// The payload of `Int` and `Float`.
const WORD: i32 = 8;
/// The payload of `Bool`.
const BYTE: i32 = 1;

/// The layout of the three scalar variants, checked by building each and reading it back through
/// the offsets the code uses. `None` when it is not what this module assumes.
fn probe() -> Option<Layout> {
    if std::mem::size_of::<Value>() != 24 || std::mem::align_of::<Value>() != 8 {
        return None;
    }
    fn tag_of(v: &Value) -> u8 {
        // SAFETY: `Value` is `repr(u8)`: the first byte of any value is its tag, initialised.
        unsafe { std::ptr::from_ref(v).cast::<u8>().read() }
    }
    fn word_of(v: &Value) -> i64 {
        // SAFETY: for `Int` and `Float` the payload is the 8 initialised bytes at offset 8 (the
        // `repr(u8)` layout is `repr(C)` of the tag and the field).
        unsafe {
            std::ptr::from_ref(v)
                .cast::<u8>()
                .add(WORD as usize)
                .cast::<i64>()
                .read()
        }
    }
    fn byte_of(v: &Value) -> u8 {
        // SAFETY: as above, for the one-byte payload of `Bool`, at offset 1.
        unsafe { std::ptr::from_ref(v).cast::<u8>().add(BYTE as usize).read() }
    }
    let int = Value::Int(0x0102_0304_0506_0708);
    let float = Value::Float(1.5);
    let (yes, no) = (Value::Bool(true), Value::Bool(false));
    let ok = word_of(&int) == 0x0102_0304_0506_0708
        && word_of(&float) == 1.5f64.to_bits() as i64
        && byte_of(&yes) == 1
        && byte_of(&no) == 0;
    let layout = Layout {
        tag_int: tag_of(&int),
        tag_float: tag_of(&float),
        tag_bool: tag_of(&yes),
    };
    let distinct = layout.tag_int != layout.tag_float
        && layout.tag_int != layout.tag_bool
        && layout.tag_float != layout.tag_bool
        && tag_of(&no) == layout.tag_bool;
    (ok && distinct).then_some(layout)
}

fn layout() -> Option<Layout> {
    static LAYOUT: OnceLock<Option<Layout>> = OnceLock::new();
    *LAYOUT.get_or_init(probe)
}

/// The shapes of loop, one function each.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    Map,
    Filter,
    /// The first element whose result is `want`: `any` and `find` want true, `all` false.
    Search {
        want: bool,
    },
    Fold,
}

impl Mode {
    fn of(which: Builtin) -> Option<Mode> {
        Some(match which {
            Builtin::ListMap => Mode::Map,
            Builtin::ListFilter => Mode::Filter,
            Builtin::ListAny | Builtin::ListFind | Builtin::ListFindIndex => {
                Mode::Search { want: true }
            }
            Builtin::ListAll => Mode::Search { want: false },
            Builtin::ListFold => Mode::Fold,
            _ => return None,
        })
    }

    fn slot(self) -> usize {
        match self {
            Mode::Map => 0,
            Mode::Filter => 1,
            Mode::Search { want: true } => 2,
            Mode::Search { want: false } => 3,
            Mode::Fold => 4,
        }
    }

    /// The parameter that holds the element.
    fn elem(self) -> usize {
        usize::from(self == Mode::Fold)
    }
}

type LeafFn = unsafe extern "C" fn(*mut LeafArgs) -> u32;

/// A compiled loop, and what keeps its machine code alive.
pub(crate) struct LeafCode {
    func: LeafFn,
    /// `None` only in the tests whose "machine code" is Rust (`mod standin`, for Miri).
    _jit: Option<Rc<JitHandle>>,
}

#[derive(Clone)]
enum Slot {
    /// Not tried.
    Cold,
    /// Declined: the leaf's shape is not one this module does, or the compiler failed.
    No,
    Ready(Rc<LeafCode>),
}

/// What a `Leaf` keeps for the native tier: how many elements it has run over, and its loops.
pub(crate) struct LeafJit {
    hot: Cell<u64>,
    slots: RefCell<[Slot; 5]>,
}

impl Default for LeafJit {
    fn default() -> Self {
        LeafJit {
            hot: Cell::new(0),
            slots: RefCell::new([const { Slot::Cold }; 5]),
        }
    }
}

impl std::fmt::Debug for LeafJit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LeafJit(hot {})", self.hot.get())
    }
}

/// Whether the loop of `mode` can be compiled for `leaf`: scalar parameters and result, and
/// what the Rust loop would accept.
fn supported(leaf: &Leaf, mode: Mode) -> bool {
    let params = leaf.params();
    let scalar = |p: Param| matches!(p, Param::Int | Param::Float | Param::Bool);
    let nparams = leaf.nparams();
    if nparams != 1 + usize::from(mode == Mode::Fold) {
        return false;
    }
    if params[..nparams].contains(&Param::Struct) {
        return false;
    }
    if !matches!(leaf.ret(), Ret::Int | Ret::Float | Ret::Bool) {
        return false;
    }
    match mode {
        Mode::Map => true,
        // The kept elements are copied bit for bit: they must be scalars.
        Mode::Filter => leaf.ret() == Ret::Bool && scalar(params[0]),
        Mode::Search { .. } => leaf.ret() == Ret::Bool,
        Mode::Fold => matches!(
            (params[0], leaf.ret()),
            (Param::Any, _)
                | (Param::Int, Ret::Int)
                | (Param::Float, Ret::Float)
                | (Param::Bool, Ret::Bool)
        ),
    }
}

/// Compiles the loop of `mode` for `leaf`.
fn compile(
    leaf: &Leaf,
    mode: Mode,
    jit: &Rc<JitHandle>,
    lay: Layout,
) -> Result<LeafCode, Declined> {
    let mut module_ref = jit.module.borrow_mut();
    let module = module_ref.as_mut().ok_or(Declined::Full)?;
    let mut ctx = jit.ctx.borrow_mut();
    let mut fctx = jit.fctx.borrow_mut();
    ctx.clear();
    let mut sig = module.make_signature();
    sig.params.push(AbiParam::new(I64));
    sig.returns
        .push(AbiParam::new(cranelift_codegen::ir::types::I32));
    ctx.func.signature = sig.clone();
    let n = jit.counter.get();
    jit.counter.set(n + 1);
    ctx.func.name = UserFuncName::user(0, n);
    let frontend = module.target_config();
    {
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fctx);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let args = b.block_params(entry)[0];
        Lowering::new(&mut b, leaf, mode, lay, args).run();
        b.seal_all_blocks();
        b.finalize(frontend);
    }
    let id = module
        .declare_function(&format!("leaf{n}"), Linkage::Export, &sig)
        .map_err(|e| Declined::Other(e.to_string()))?;
    module.define_function(id, &mut ctx).map_err(|e| match e {
        cranelift_module::ModuleError::Allocation { .. } => Declined::Full,
        e => Declined::Other(e.to_string()),
    })?;
    module.clear_context(&mut ctx);
    module
        .finalize_definitions()
        .map_err(|e| Declined::Other(e.to_string()))?;
    let ptr = module.get_finalized_function(id);
    // SAFETY: `ptr` is the finalized function just defined with the signature of `LeafFn`
    // (`unsafe extern "C" fn(*mut LeafArgs) -> u32`); it stays valid while `jit`, kept in the
    // `LeafCode`, is alive.
    let func: LeafFn = unsafe { std::mem::transmute(ptr) };
    Ok(LeafCode {
        func,
        _jit: Some(Rc::clone(jit)),
    })
}

struct Lowering<'a, 'b> {
    b: &'a mut FunctionBuilder<'b>,
    leaf: &'a Leaf,
    mode: Mode,
    lay: Layout,
    args: IrValue,
    regs: Vec<Variable>,
    /// Loop state: the element index, the output count, the accumulator, the steps charged.
    iv: Variable,
    jv: Variable,
    accv: Variable,
    extrav: Variable,
    /// The result of the body for the element.
    resv: Variable,
    items: IrValue,
    n: IrValue,
    out: IrValue,
    cap: IrValue,
    abandon: Block,
    /// Where every `Ret` of the program goes, with the result in `resv`.
    after: Block,
}

impl<'a, 'b> Lowering<'a, 'b> {
    fn new(
        b: &'a mut FunctionBuilder<'b>,
        leaf: &'a Leaf,
        mode: Mode,
        lay: Layout,
        args: IrValue,
    ) -> Self {
        let regs = (0..leaf.nregs().max(2))
            .map(|_| b.declare_var(I64))
            .collect();
        let (iv, jv, accv, extrav, resv) = (
            b.declare_var(I64),
            b.declare_var(I64),
            b.declare_var(I64),
            b.declare_var(I64),
            b.declare_var(I64),
        );
        let abandon = b.create_block();
        let after = b.create_block();
        let items = b.ins().load(I64, MemFlagsData::trusted(), args, OFF_ITEMS);
        let n = b.ins().load(I64, MemFlagsData::trusted(), args, OFF_N);
        let out = b.ins().load(I64, MemFlagsData::trusted(), args, OFF_OUT);
        let cap = b.ins().load(I64, MemFlagsData::trusted(), args, OFF_CAP);
        Lowering {
            b,
            leaf,
            mode,
            lay,
            args,
            regs,
            iv,
            jv,
            accv,
            extrav,
            resv,
            items,
            n,
            out,
            cap,
            abandon,
            after,
        }
    }

    fn ld(&mut self, off: i32) -> IrValue {
        self.b
            .ins()
            .load(I64, MemFlagsData::trusted(), self.args, off)
    }

    fn st(&mut self, v: IrValue, off: i32) {
        self.b
            .ins()
            .store(MemFlagsData::trusted(), v, self.args, off);
    }

    fn reg(&mut self, r: u8) -> IrValue {
        let v = self.regs[usize::from(r)];
        self.b.use_var(v)
    }

    fn set(&mut self, r: u8, x: IrValue) {
        let v = self.regs[usize::from(r)];
        self.b.def_var(v, x);
    }

    fn ret(&mut self, status: u32) {
        let s = self
            .b
            .ins()
            .iconst(cranelift_codegen::ir::types::I32, i64::from(status));
        self.b.ins().return_(&[s]);
    }

    /// Writes the loop's state back for the caller and returns `status`.
    fn leave(&mut self, status: u32) {
        let (i, j, acc, extra) = (
            self.b.use_var(self.iv),
            self.b.use_var(self.jv),
            self.b.use_var(self.accv),
            self.b.use_var(self.extrav),
        );
        self.st(i, OFF_I);
        self.st(j, OFF_J);
        self.st(acc, OFF_ACC);
        self.st(extra, OFF_EXTRA);
        self.ret(status);
    }

    /// Goes on in a new block, or leaves for `abandon` when `bad` is set.
    fn guard(&mut self, bad: IrValue) {
        let cont = self.b.create_block();
        self.b.ins().brif(bad, self.abandon, &[], cont, &[]);
        self.b.switch_to_block(cont);
    }

    fn icmp_k(&mut self, cc: IntCC, x: IrValue, k: i64) -> IrValue {
        let k = self.b.ins().iconst(I64, k);
        self.b.ins().icmp(cc, x, k)
    }

    fn f(&mut self, x: IrValue) -> IrValue {
        self.b.ins().bitcast(F64, MemFlagsData::new(), x)
    }

    fn bits(&mut self, x: IrValue) -> IrValue {
        self.b.ins().bitcast(I64, MemFlagsData::new(), x)
    }

    fn flag(&mut self, c: IrValue) -> IrValue {
        self.b.ins().uextend(I64, c)
    }

    fn run(mut self) {
        let leaf = self.leaf;
        let mode = self.mode;
        // Entry: the loop state from the arguments.
        for (v, off) in [
            (self.iv, OFF_I),
            (self.jv, OFF_J),
            (self.accv, OFF_ACC),
            (self.extrav, OFF_EXTRA),
        ] {
            let x = self.ld(off);
            self.b.def_var(v, x);
        }
        let zero = self.b.ins().iconst(I64, 0);
        self.b.def_var(self.resv, zero);
        for r in 0..self.regs.len() {
            let v = self.regs[r];
            self.b.def_var(v, zero);
        }
        let header = self.b.create_block();
        let body = self.b.create_block();
        let done = self.b.create_block();
        let full = self.b.create_block();
        let after = self.after;
        let next = self.b.create_block();
        self.b.ins().jump(header, &[]);

        // header: any element left?
        self.b.switch_to_block(header);
        let i = self.b.use_var(self.iv);
        let end = self
            .b
            .ins()
            .icmp(IntCC::UnsignedGreaterThanOrEqual, i, self.n);
        self.b.ins().brif(end, done, &[], body, &[]);

        // body: load the element's parameter, run the program.
        self.b.switch_to_block(body);
        let i = self.b.use_var(self.iv);
        let off = self.b.ins().imul_imm_s(i, SIZE);
        let elem = self.b.ins().iadd(self.items, off);
        let p = mode.elem();
        let want = match leaf.params()[p] {
            Param::Int => Some((self.lay.tag_int, WORD, false)),
            Param::Float => Some((self.lay.tag_float, WORD, false)),
            Param::Bool => Some((self.lay.tag_bool, BYTE, true)),
            _ => None,
        };
        if let Some((tag, at, byte)) = want {
            let t = self.b.ins().load(I8, MemFlagsData::trusted(), elem, 0);
            let bad = self.b.ins().icmp_imm_s(IntCC::NotEqual, t, i64::from(tag));
            self.guard(bad);
            let x = if byte {
                let x = self.b.ins().load(I8, MemFlagsData::trusted(), elem, at);
                self.b.ins().uextend(I64, x)
            } else {
                self.b.ins().load(I64, MemFlagsData::trusted(), elem, at)
            };
            self.set(p as u8, x);
        }
        if mode == Mode::Fold {
            let acc = self.b.use_var(self.accv);
            self.set(0, acc);
        }
        let blocks: Vec<Block> = (0..leaf.code().len())
            .map(|_| self.b.create_block())
            .collect();
        self.b.ins().jump(blocks[0], &[]);
        for (pc, ins) in leaf.code().iter().enumerate() {
            self.b.switch_to_block(blocks[pc]);
            let fall = blocks.get(pc + 1).copied().unwrap_or(self.abandon);
            if self.ins(*ins, fall, &blocks) {
                self.b.ins().jump(fall, &[]);
            }
        }
        // After the body: use the result.
        self.b.switch_to_block(after);
        let res = self.b.use_var(self.resv);
        let i = self.b.use_var(self.iv);
        match mode {
            Mode::Map => {
                let off = self.b.ins().imul_imm_s(i, SIZE);
                let slot = self.b.ins().iadd(self.out, off);
                match leaf.ret() {
                    Ret::Int => self.put(slot, self.lay.tag_int, WORD, res),
                    Ret::Float => self.put(slot, self.lay.tag_float, WORD, res),
                    _ => {
                        let truth = self.b.ins().icmp_imm_s(IntCC::NotEqual, res, 0);
                        self.put(slot, self.lay.tag_bool, BYTE, truth);
                    }
                }
                self.b.ins().jump(next, &[]);
            }
            Mode::Filter => {
                let keep = self.b.create_block();
                let store = self.b.create_block();
                let truth = self.b.ins().icmp_imm_s(IntCC::NotEqual, res, 0);
                self.b.ins().brif(truth, keep, &[], next, &[]);
                // A kept element with no room left: `FULL`, with `i` on it and its steps
                // counted; the caller pushes it. The buffer never grows for an element that is
                // not kept, so it ends as large as the Rust loop's `push`es make it.
                self.b.switch_to_block(keep);
                let j = self.b.use_var(self.jv);
                let room = self
                    .b
                    .ins()
                    .icmp(IntCC::UnsignedGreaterThanOrEqual, j, self.cap);
                self.b.ins().brif(room, full, &[], store, &[]);
                self.b.switch_to_block(store);
                let off = self.b.ins().imul_imm_s(j, SIZE);
                let slot = self.b.ins().iadd(self.out, off);
                let ioff = self.b.ins().imul_imm_s(i, SIZE);
                let elem = self.b.ins().iadd(self.items, ioff);
                // The element is a scalar of the kind the body reads: copy tag and payload.
                match leaf.params()[0] {
                    Param::Int | Param::Float => {
                        let tag = if leaf.params()[0] == Param::Int {
                            self.lay.tag_int
                        } else {
                            self.lay.tag_float
                        };
                        let w = self.b.ins().load(I64, MemFlagsData::trusted(), elem, WORD);
                        self.put(slot, tag, WORD, w);
                    }
                    _ => {
                        let w = self.b.ins().load(I8, MemFlagsData::trusted(), elem, BYTE);
                        self.put(slot, self.lay.tag_bool, BYTE, w);
                    }
                }
                let j1 = self.b.ins().iadd_imm_s(j, 1);
                self.b.def_var(self.jv, j1);
                self.b.ins().jump(next, &[]);
            }
            Mode::Search { want } => {
                let truth = self.b.ins().icmp_imm_s(IntCC::NotEqual, res, 0);
                if want {
                    self.b.ins().brif(truth, done, &[], next, &[]);
                } else {
                    self.b.ins().brif(truth, next, &[], done, &[]);
                }
            }
            Mode::Fold => {
                self.b.def_var(self.accv, res);
                self.b.ins().jump(next, &[]);
            }
        }
        // next element
        self.b.switch_to_block(next);
        let i = self.b.use_var(self.iv);
        let i1 = self.b.ins().iadd_imm_s(i, 1);
        self.b.def_var(self.iv, i1);
        self.b.ins().jump(header, &[]);

        self.b.switch_to_block(done);
        self.leave(DONE);
        self.b.switch_to_block(full);
        self.leave(FULL);
        self.b.switch_to_block(self.abandon);
        self.b.set_cold_block(self.abandon);
        self.ret(ABANDON);
    }

    /// Stores a value of one scalar variant at `slot`: its tag, and the payload `x` at `at` (an
    /// I8 for a bool, an I64 otherwise).
    fn put(&mut self, slot: IrValue, tag: u8, at: i32, x: IrValue) {
        let t = self.b.ins().iconst(I8, i64::from(tag));
        self.b.ins().store(MemFlagsData::trusted(), t, slot, 0);
        self.b.ins().store(MemFlagsData::trusted(), x, slot, at);
    }

    /// Lowers one instruction. `true` when control then falls through to the next.
    fn ins(&mut self, ins: Ins, fall: Block, blocks: &[Block]) -> bool {
        use IntCC::{
            Equal, NotEqual, SignedGreaterThan, SignedGreaterThanOrEqual, SignedLessThan,
            SignedLessThanOrEqual,
        };
        match ins {
            Ins::Const { d, v } => {
                let x = self.b.ins().iconst(I64, v);
                self.set(d, x);
            }
            Ins::Mov { d, a } => {
                let x = self.reg(a);
                self.set(d, x);
            }
            Ins::AddI { d, a, b } | Ins::SubI { d, a, b } | Ins::MulI { d, a, b } => {
                let (x, y) = (self.reg(a), self.reg(b));
                let (r, of) = match ins {
                    Ins::AddI { .. } => self.b.ins().sadd_overflow(x, y),
                    Ins::SubI { .. } => self.b.ins().ssub_overflow(x, y),
                    _ => self.b.ins().smul_overflow(x, y),
                };
                self.guard(of);
                self.set(d, r);
            }
            Ins::DivI { d, a, b } | Ins::RemI { d, a, b } => {
                let (x, y) = (self.reg(a), self.reg(b));
                // Zero, or `MIN / -1` (and `MIN % -1`): the interpreter's `checked_div` fails.
                let zero = self.b.ins().icmp_imm_s(Equal, y, 0);
                let min = self.b.ins().icmp_imm_s(Equal, x, i64::MIN);
                let m1 = self.b.ins().icmp_imm_s(Equal, y, -1);
                let ov = self.b.ins().band(min, m1);
                let bad = self.b.ins().bor(zero, ov);
                self.guard(bad);
                let r = if matches!(ins, Ins::DivI { .. }) {
                    self.b.ins().sdiv(x, y)
                } else {
                    self.b.ins().srem(x, y)
                };
                self.set(d, r);
            }
            Ins::AddIK { d, a, k } | Ins::MulIK { d, a, k } => {
                let x = self.reg(a);
                let k = self.b.ins().iconst(I64, k);
                let (r, of) = if matches!(ins, Ins::AddIK { .. }) {
                    self.b.ins().sadd_overflow(x, k)
                } else {
                    self.b.ins().smul_overflow(x, k)
                };
                self.guard(of);
                self.set(d, r);
            }
            Ins::DivIK { d, a, k } | Ins::RemIK { d, a, k } => {
                // `Leaf::build` builds these only for a constant that is neither 0 nor -1, so
                // neither a trap nor an overflow can happen; a program that says otherwise
                // abandons.
                if k == 0 || k == -1 {
                    self.b.ins().jump(self.abandon, &[]);
                    return false;
                }
                let x = self.reg(a);
                let k = self.b.ins().iconst(I64, k);
                let r = if matches!(ins, Ins::DivIK { .. }) {
                    self.b.ins().sdiv(x, k)
                } else {
                    self.b.ins().srem(x, k)
                };
                self.set(d, r);
            }
            Ins::EqIK { d, a, k } | Ins::NeIK { d, a, k } => {
                let x = self.reg(a);
                let cc = if matches!(ins, Ins::EqIK { .. }) {
                    Equal
                } else {
                    NotEqual
                };
                let c = self.icmp_k(cc, x, k);
                let r = self.flag(c);
                self.set(d, r);
            }
            Ins::NegI { d, a } => {
                let x = self.reg(a);
                let z = self.b.ins().iconst(I64, 0);
                let (r, of) = self.b.ins().ssub_overflow(z, x);
                self.guard(of);
                self.set(d, r);
            }
            Ins::LtI { d, a, b }
            | Ins::LeI { d, a, b }
            | Ins::EqI { d, a, b }
            | Ins::NeI { d, a, b } => {
                let (x, y) = (self.reg(a), self.reg(b));
                let cc = match ins {
                    Ins::LtI { .. } => SignedLessThan,
                    Ins::LeI { .. } => SignedLessThanOrEqual,
                    Ins::EqI { .. } => Equal,
                    _ => NotEqual,
                };
                let c = self.b.ins().icmp(cc, x, y);
                let r = self.flag(c);
                self.set(d, r);
            }
            Ins::AddF { d, a, b }
            | Ins::SubF { d, a, b }
            | Ins::MulF { d, a, b }
            | Ins::DivF { d, a, b } => {
                let (x, y) = (self.reg(a), self.reg(b));
                let (x, y) = (self.f(x), self.f(y));
                // Each operation is its own instruction (no fused multiply-add), as in Rust.
                let r = match ins {
                    Ins::AddF { .. } => self.b.ins().fadd(x, y),
                    Ins::SubF { .. } => self.b.ins().fsub(x, y),
                    Ins::MulF { .. } => self.b.ins().fmul(x, y),
                    _ => self.b.ins().fdiv(x, y),
                };
                let r = self.bits(r);
                self.set(d, r);
            }
            Ins::NegF { d, a } => {
                let x = self.reg(a);
                let x = self.f(x);
                let r = self.b.ins().fneg(x);
                let r = self.bits(r);
                self.set(d, r);
            }
            Ins::LtF { d, a, b }
            | Ins::LeF { d, a, b }
            | Ins::EqF { d, a, b }
            | Ins::NeF { d, a, b } => {
                let (x, y) = (self.reg(a), self.reg(b));
                let (x, y) = (self.f(x), self.f(y));
                let cc = match ins {
                    Ins::LtF { .. } => FloatCC::LessThan,
                    Ins::LeF { .. } => FloatCC::LessThanOrEqual,
                    Ins::EqF { .. } => FloatCC::Equal,
                    _ => FloatCC::NotEqual,
                };
                let c = self.b.ins().fcmp(cc, x, y);
                let r = self.flag(c);
                self.set(d, r);
            }
            Ins::Not { d, a } => {
                let x = self.reg(a);
                let r = self.b.ins().bxor_imm_s(x, 1);
                self.set(d, r);
            }
            // The struct readers never get here: a leaf with a struct parameter has no loop.
            Ins::FieldI { .. } | Ins::FieldF { .. } | Ins::FieldB { .. } => {
                self.b.ins().jump(self.abandon, &[]);
                return false;
            }
            Ins::Jmp { to } => {
                self.b.ins().jump(blocks[usize::from(to)], &[]);
                return false;
            }
            Ins::JmpIf { r, to } | Ins::JmpIfNot { r, to } => {
                let x = self.reg(r);
                let t = blocks[usize::from(to)];
                if matches!(ins, Ins::JmpIf { .. }) {
                    self.b.ins().brif(x, t, &[], fall, &[]);
                } else {
                    self.b.ins().brif(x, fall, &[], t, &[]);
                }
                return false;
            }
            Ins::JNotLtI { a, b, to }
            | Ins::JNotLeI { a, b, to }
            | Ins::JNotEqI { a, b, to }
            | Ins::JNotNeI { a, b, to } => {
                let (x, y) = (self.reg(a), self.reg(b));
                // Jump when the comparison fails.
                let cc = match ins {
                    Ins::JNotLtI { .. } => SignedGreaterThanOrEqual,
                    Ins::JNotLeI { .. } => SignedGreaterThan,
                    Ins::JNotEqI { .. } => NotEqual,
                    _ => Equal,
                };
                let c = self.b.ins().icmp(cc, x, y);
                self.b
                    .ins()
                    .brif(c, blocks[usize::from(to)], &[], fall, &[]);
                return false;
            }
            Ins::JNotLtK { a, k, to }
            | Ins::JNotLeK { a, k, to }
            | Ins::JNotGtK { a, k, to }
            | Ins::JNotGeK { a, k, to }
            | Ins::JNotEqK { a, k, to }
            | Ins::JNotNeK { a, k, to } => {
                let x = self.reg(a);
                let cc = match ins {
                    Ins::JNotLtK { .. } => SignedGreaterThanOrEqual,
                    Ins::JNotLeK { .. } => SignedGreaterThan,
                    Ins::JNotGtK { .. } => SignedLessThanOrEqual,
                    Ins::JNotGeK { .. } => SignedLessThan,
                    Ins::JNotEqK { .. } => NotEqual,
                    _ => Equal,
                };
                let c = self.icmp_k(cc, x, k);
                self.b
                    .ins()
                    .brif(c, blocks[usize::from(to)], &[], fall, &[]);
                return false;
            }
            Ins::Step { n } => {
                let e = self.b.use_var(self.extrav);
                let e = self.b.ins().iadd_imm_s(e, i64::from(n));
                self.b.def_var(self.extrav, e);
            }
            Ins::Ret { s } => {
                let x = self.reg(s);
                self.b.def_var(self.resv, x);
                self.b.ins().jump(self.after, &[]);
                return false;
            }
        }
        true
    }
}

impl Machine {
    /// The loop of `which` over `list` in machine code, when the native tier is on and the leaf
    /// is hot: the outer `None` when this does not apply (the Rust loop runs), the inner `None`
    /// when the run is abandoned, as `leaf_loop`.
    pub(crate) fn leaf_native(
        &mut self,
        leaf: &Leaf,
        which: Builtin,
        list: &Rc<ListObj>,
        init: Option<&Value>,
    ) -> Option<Option<(LeafResult, u64, u64)>> {
        // The same switches as the chunks' tier.
        let mode = self.native.mode;
        if mode == NativeMode::Off
            || self.native.off
            || self.native.full
            || self.debug.is_some()
            || self.rc.is_some()
            || self.profiler.is_some()
        {
            return None;
        }
        let shape = Mode::of(which)?;
        let n = list.len() as u64;
        let hot = leaf.jit.hot.get().saturating_add(n);
        leaf.jit.hot.set(hot);
        if mode == NativeMode::Auto && hot < LEAF_HOT {
            return None;
        }
        let slot = leaf.jit.slots.borrow()[shape.slot()].clone();
        let code = match slot {
            Slot::No => return None,
            Slot::Ready(code) => code,
            Slot::Cold => {
                let made = self.leaf_compile(leaf, shape);
                let mut slots = leaf.jit.slots.borrow_mut();
                match made {
                    Some(code) => {
                        slots[shape.slot()] = Slot::Ready(Rc::clone(&code));
                        code
                    }
                    None => {
                        // Not for good when the module was full: the next generation has room.
                        if !self.native.full {
                            slots[shape.slot()] = Slot::No;
                        }
                        return None;
                    }
                }
            }
        };
        let ran = run(&code, leaf, shape, which, list, init);
        if matches!(ran, Some(Some(_))) {
            self.native.stats.leaf_native += 1;
        }
        ran
    }

    /// Compiles the loop of `shape` for `leaf` into the current module, off the program's
    /// memory account. `None` when it is not supported or the compiler declined.
    fn leaf_compile(&mut self, leaf: &Leaf, shape: Mode) -> Option<Rc<LeafCode>> {
        let lay = layout()?;
        if !supported(leaf, shape) {
            return None;
        }
        let handle = self.native_jit()?;
        let result = colibri_core::mem::unaccounted(|| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                compile(leaf, shape, &handle, lay)
            }))
        });
        match result {
            Ok(Ok(code)) => {
                self.native.stats.leaf_compiled += 1;
                Some(Rc::new(code))
            }
            Ok(Err(Declined::Full)) => {
                self.native.full = true;
                None
            }
            Ok(Err(Declined::NotWorth(why) | Declined::Other(why))) => {
                self.native.last_decline = Some(why);
                None
            }
            Err(_) => {
                self.native.stats.panicked += 1;
                self.native.off = true;
                None
            }
        }
    }
}

/// Runs a compiled loop over `list`: the result, the calls it made and the steps the bodies
/// charged, as `Machine::leaf_loop` gives them.
fn run(
    code: &Rc<LeafCode>,
    leaf: &Leaf,
    shape: Mode,
    which: Builtin,
    list: &Rc<ListObj>,
    init: Option<&Value>,
) -> Option<Option<(LeafResult, u64, u64)>> {
    // The machine code is kept alive by this run, whatever happens to the leaf.
    let code = Rc::clone(code);
    // The loop holds the list as the prelude's `for` does.
    let _hold = list.iter_hold();
    Some(list.with(|items| {
        let n = items.len();
        let mut args = LeafArgs {
            items: items.as_ptr(),
            n: n as u64,
            out: std::ptr::null_mut(),
            cap: 0,
            i: 0,
            j: 0,
            acc: 0,
            extra: 0,
        };
        let call = |args: &mut LeafArgs| -> u32 {
            // SAFETY: `code.func` is the loop compiled for this leaf and `shape`, kept alive by
            // `code`; `args` is a valid `LeafArgs` whose `items` points at `n` initialised
            // values that nothing changes while the list is held, and whose `out` has room for
            // the values the loop writes (`cap`, or `n` for a map).
            unsafe { (code.func)(std::ptr::from_mut(args)) }
        };
        let finish = |args: &LeafArgs, calls: u64, v: LeafResult| Some((v, calls, args.extra));
        match shape {
            Mode::Map => {
                let mut out: Vec<Value> = Vec::with_capacity(n);
                args.out = out.as_mut_ptr();
                args.cap = n as u64;
                if call(&mut args) != DONE {
                    return None;
                }
                // SAFETY: the loop stored a scalar value in each of the first `n` slots, the
                // capacity.
                unsafe { out.set_len(n) };
                finish(
                    &args,
                    n as u64,
                    LeafResult::Value(Value::List(ListObj::new(out))),
                )
            }
            Mode::Filter => {
                let mut out: Vec<Value> = Vec::new();
                loop {
                    args.out = out.as_mut_ptr();
                    args.cap = out.capacity() as u64;
                    match call(&mut args) {
                        DONE => break,
                        FULL => {
                            // SAFETY: the loop stored a scalar value in each of the first `j`
                            // slots.
                            unsafe { out.set_len(args.j as usize) };
                            // Element `i` is kept and found no room: pushed here, so the buffer
                            // grows when and as the Rust loop's `push` grows it. (The loop
                            // checked that it is a scalar of the kind the body reads.)
                            let i = args.i as usize;
                            out.push(items[i].dup());
                            args.i += 1;
                            args.j += 1;
                        }
                        _ => return None,
                    }
                }
                // SAFETY: as above.
                unsafe { out.set_len(args.j as usize) };
                finish(
                    &args,
                    n as u64,
                    LeafResult::Value(Value::List(ListObj::new(out))),
                )
            }
            Mode::Search { .. } => {
                if call(&mut args) != DONE {
                    return None;
                }
                let at = args.i as usize;
                let hit = at < n;
                let calls = if hit { at as u64 + 1 } else { n as u64 };
                let result = match which {
                    Builtin::ListAny => LeafResult::Value(Value::Bool(hit)),
                    Builtin::ListAll => LeafResult::Value(Value::Bool(!hit)),
                    Builtin::ListFind => LeafResult::Option(hit.then(|| items[at].dup())),
                    _ => LeafResult::Option(hit.then_some(Value::Int(at as i64))),
                };
                finish(&args, calls, result)
            }
            Mode::Fold => {
                let acc = match (leaf.ret(), init?) {
                    (Ret::Int, Value::Int(x)) => *x,
                    (Ret::Float, Value::Float(x)) => x.to_bits() as i64,
                    (Ret::Bool, Value::Bool(x)) => i64::from(*x),
                    _ => return None,
                };
                args.acc = acc;
                if call(&mut args) != DONE {
                    return None;
                }
                let v = match leaf.ret() {
                    Ret::Int => Value::Int(args.acc),
                    Ret::Float => Value::Float(f64::from_bits(args.acc as u64)),
                    _ => Value::Bool(args.acc != 0),
                };
                finish(&args, n as u64, LeafResult::Value(v))
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::leaf::leaf_of_body;

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum L {
        Ints,
        Floats,
        Bools,
    }

    /// The lists a body is run over: the edges of its element type, a bad element in the
    /// middle, before and after a hit, and lists long enough that a filter has to ask for room
    /// more than once.
    fn lists(kind: L) -> Vec<Vec<Value>> {
        let mut out: Vec<Vec<Value>> = vec![vec![]];
        match kind {
            L::Ints => {
                let edge: Vec<i64> = vec![
                    i64::MIN,
                    i64::MIN + 1,
                    -4_611_686_018_427_387_904,
                    -3,
                    -2,
                    -1,
                    0,
                    1,
                    2,
                    3,
                    4,
                    5,
                    9,
                    4_611_686_018_427_387_904,
                    i64::MAX - 1,
                    i64::MAX,
                ];
                out.push(vec![Value::Int(0)]);
                out.push(vec![Value::Int(7)]);
                out.push([1, 2, 3, 4, 5, 6, 7, 8, 9, 10].map(Value::Int).to_vec());
                out.push(edge.iter().copied().map(Value::Int).collect());
                // Every edge on its own: the failing element is the only one.
                for e in edge {
                    out.push(vec![Value::Int(1), Value::Int(e), Value::Int(2)]);
                }
                // An element of another kind, in the middle, first, last, and after a hit.
                out.push(vec![Value::Int(1), Value::Float(2.0), Value::Int(3)]);
                out.push(vec![Value::Float(1.0), Value::Int(2)]);
                out.push(vec![Value::Int(1), Value::Int(2), Value::Bool(true)]);
                out.push(vec![Value::Int(8), Value::Int(9), Value::Str("a".into())]);
                out.push(vec![Value::Int(1), Value::Unit, Value::Int(100)]);
                // Long: the output of a filter grows several times.
                out.push((0..1000).map(Value::Int).collect());
                out.push((0..1000).map(|i| Value::Int(i * 7 - 300)).collect());
            }
            L::Floats => {
                let edge = [
                    1.5,
                    -2.0,
                    0.0,
                    -0.0,
                    0.5,
                    8.0,
                    f64::NAN,
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                    f64::MAX,
                    f64::MIN_POSITIVE,
                    1e-310,
                ];
                out.push(edge.map(Value::Float).to_vec());
                for e in edge {
                    out.push(vec![Value::Float(1.0), Value::Float(e), Value::Float(2.0)]);
                }
                out.push(vec![Value::Float(1.0), Value::Int(2), Value::Float(3.0)]);
                out.push(vec![
                    Value::Float(2.5),
                    Value::Float(3.5),
                    Value::Bool(false),
                ]);
                out.push(
                    (0..700)
                        .map(|i| Value::Float(f64::from(i) * 0.25 - 40.0))
                        .collect(),
                );
            }
            L::Bools => {
                out.push(vec![Value::Bool(true)]);
                out.push([true, false, true, true, false].map(Value::Bool).to_vec());
                out.push(vec![Value::Bool(true), Value::Int(1), Value::Bool(false)]);
                out.push((0..600).map(|i| Value::Bool(i % 3 == 0)).collect());
            }
        }
        out
    }

    fn init_of(leaf: &Leaf) -> Vec<Option<Value>> {
        match leaf.ret() {
            Ret::Int => [0, 1, -1, i64::MAX, i64::MIN, 7]
                .map(|x| Some(Value::Int(x)))
                .to_vec(),
            Ret::Float => [0.0, 1.5, f64::NAN, -0.0]
                .map(|x| Some(Value::Float(x)))
                .to_vec(),
            _ => vec![Some(Value::Bool(true)), Some(Value::Bool(false))],
        }
    }

    /// A value as text with everything in it: the lists' elements (their `Debug` shows only the
    /// length) and the bits of floats (a NaN, `-0.0`).
    fn show(v: &Value) -> String {
        match v {
            Value::Float(x) => format!("Float({:#018x})", x.to_bits()),
            Value::List(l) => format!(
                "[{}]",
                l.snapshot().iter().map(show).collect::<Vec<_>>().join(", ")
            ),
            other => format!("{other:?}"),
        }
    }

    fn show_run(r: &Option<(LeafResult, u64, u64)>) -> String {
        match r {
            None => "abandoned".to_string(),
            Some((res, calls, extra)) => {
                let res = match res {
                    // A list result with the capacity of its buffer: what the program's memory
                    // account is charged must not depend on the tier (a filter's output grows
                    // as `push` grows it, never further).
                    LeafResult::Value(v @ Value::List(l)) => {
                        let items = l.replace_all(Vec::new());
                        let cap = items.capacity();
                        l.replace_all(items);
                        format!("{} (capacity {cap})", show(v))
                    }
                    LeafResult::Value(v) => show(v),
                    LeafResult::Option(None) => "none".to_string(),
                    LeafResult::Option(Some(v)) => format!("some {}", show(v)),
                };
                format!("{res}; {calls} calls; {extra} steps")
            }
        }
    }

    /// What the two loops make of `list`: the Rust loop is the reference.
    fn both(
        code: &Rc<LeafCode>,
        leaf: &Leaf,
        shape: Mode,
        which: Builtin,
        list: &[Value],
        init: &Option<Value>,
    ) -> (String, String) {
        let l = ListObj::new(list.to_vec());
        let rust = Machine::leaf_loop(&l, leaf, which, init.clone());
        let native = run(code, leaf, shape, which, &l, init.as_ref()).expect("a run");
        (show_run(&rust), show_run(&native))
    }

    /// (builtin, the call, the element kind, whether the leaf has a compiled loop).
    const BODIES: &[(Builtin, &str, L, bool)] = &[
        (Builtin::ListMap, "xs.map(fn(x) => x * 2)", L::Ints, true),
        (Builtin::ListMap, "xs.map(fn(x) => x)", L::Ints, false),
        (Builtin::ListMap, "xs.map(fn(x) => x + 1)", L::Ints, true),
        (Builtin::ListMap, "xs.map(fn(x) => x - 3)", L::Ints, true),
        (Builtin::ListMap, "xs.map(fn(x) => x * x)", L::Ints, true),
        (Builtin::ListMap, "xs.map(fn(x) => x / 2)", L::Ints, true),
        (Builtin::ListMap, "xs.map(fn(x) => x % 4)", L::Ints, true),
        (Builtin::ListMap, "xs.map(fn(x) => x / -3)", L::Ints, true),
        (Builtin::ListMap, "xs.map(fn(x) => x % -4)", L::Ints, true),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => x / (x - 1))",
            L::Ints,
            true,
        ),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => x % (x + 1))",
            L::Ints,
            true,
        ),
        (Builtin::ListMap, "xs.map(fn(x) => x / x)", L::Ints, true),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => if x < 3 { x } else { 0 - x })",
            L::Ints,
            true,
        ),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => if x <= 3 { x } else { 0 - x })",
            L::Ints,
            true,
        ),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => if x >= 3 { x } else { 0 - x })",
            L::Ints,
            true,
        ),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => if x == 3 { x } else { 0 - x })",
            L::Ints,
            true,
        ),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => if x != 3 { x } else { 0 - x })",
            L::Ints,
            true,
        ),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => if x < x + 1 { 1 } else { 2 })",
            L::Ints,
            true,
        ),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => if x <= x - 1 { 1 } else { 2 })",
            L::Ints,
            true,
        ),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => if x == x * 2 { 1 } else { 2 })",
            L::Ints,
            true,
        ),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => if x != x / 2 { 1 } else { 2 })",
            L::Ints,
            true,
        ),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => if x > x / 2 { 1 } else { 2 })",
            L::Ints,
            true,
        ),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => if x >= x % 4 { 1 } else { 2 })",
            L::Ints,
            true,
        ),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => x / (x / x * -1))",
            L::Ints,
            true,
        ),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => x % (x / x * -1))",
            L::Ints,
            true,
        ),
        (
            Builtin::ListFold,
            "xs.fold(0, fn(a, x) => a / (x * 0 - 1))",
            L::Ints,
            true,
        ),
        (
            Builtin::ListFold,
            "xs.fold(5, fn(a, x) => (x - a) % (x * 0 - 1))",
            L::Ints,
            true,
        ),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => (x - 1) % x)",
            L::Ints,
            true,
        ),
        (Builtin::ListMap, "xs.map(fn(x) => -x)", L::Ints, true),
        (Builtin::ListMap, "xs.map(fn(x) => -x + 1)", L::Ints, true),
        (Builtin::ListMap, "xs.map(fn(x) => x > 3)", L::Ints, true),
        (Builtin::ListMap, "xs.map(fn(x) => x <= 3)", L::Ints, true),
        (Builtin::ListMap, "xs.map(fn(x) => x == 3)", L::Ints, true),
        (Builtin::ListMap, "xs.map(fn(x) => x != 3)", L::Ints, true),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => x < x + 1)",
            L::Ints,
            true,
        ),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => x / 2 + x % 3)",
            L::Ints,
            true,
        ),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => if x > 3 { x } else { 0 - x })",
            L::Ints,
            true,
        ),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => x > 2 && x < 6 || x == 9)",
            L::Ints,
            true,
        ),
        (
            Builtin::ListMap,
            "xs.map(fn(x) { let y = x * x
            return y + 1 })",
            L::Ints,
            true,
        ),
        (Builtin::ListMap, "xs.map(fn(x) => 5)", L::Ints, true),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => 5 * 7 - 4)",
            L::Ints,
            true,
        ),
        (
            Builtin::ListMap,
            "xs.map(fn(x) => x * 3000000000 + 3000000000)",
            L::Ints,
            true,
        ),
        (
            Builtin::ListFilter,
            "xs.filter(fn(x) => x % 2 == 1)",
            L::Ints,
            true,
        ),
        (
            Builtin::ListFilter,
            "xs.filter(fn(x) => x % 3 == 0)",
            L::Ints,
            true,
        ),
        (
            Builtin::ListFilter,
            "xs.filter(fn(x) => x > 3)",
            L::Ints,
            true,
        ),
        (
            Builtin::ListFilter,
            "xs.filter(fn(x) => x >= 3 && x != 5)",
            L::Ints,
            true,
        ),
        (
            Builtin::ListFilter,
            "xs.filter(fn(x) => x + 1 == 5)",
            L::Ints,
            true,
        ),
        (
            Builtin::ListFilter,
            "xs.filter(fn(x) => x * 2 != 8)",
            L::Ints,
            true,
        ),
        (
            Builtin::ListFilter,
            "xs.filter(fn(x) => x / 2 == 2)",
            L::Ints,
            true,
        ),
        (
            Builtin::ListFilter,
            "xs.filter(fn(x) => x % 4 == -3)",
            L::Ints,
            true,
        ),
        (
            Builtin::ListFilter,
            "xs.filter(fn(x) => true)",
            L::Ints,
            false,
        ),
        (
            Builtin::ListFilter,
            "xs.filter(fn(x) => false)",
            L::Ints,
            false,
        ),
        (
            Builtin::ListFilter,
            "xs.filter(fn(x) { if x > 3 {
                return true
            }
            return x == 1 })",
            L::Ints,
            true,
        ),
        (
            Builtin::ListAny,
            "xs.any(fn(x) => x * 3 == 12)",
            L::Ints,
            true,
        ),
        (Builtin::ListAny, "xs.any(fn(x) => x > 100)", L::Ints, true),
        (Builtin::ListAny, "xs.any(fn(x) => x == 9)", L::Ints, true),
        (Builtin::ListAll, "xs.all(fn(x) => x > 0)", L::Ints, true),
        (Builtin::ListAll, "xs.all(fn(x) => x < 6)", L::Ints, true),
        (
            Builtin::ListAll,
            "xs.all(fn(x) => x % 2 == 0)",
            L::Ints,
            true,
        ),
        (
            Builtin::ListFind,
            "xs.find(fn(x) => x % 3 == 2)",
            L::Ints,
            true,
        ),
        (Builtin::ListFind, "xs.find(fn(x) => x > 40)", L::Ints, true),
        (
            Builtin::ListFind,
            "xs.find(fn(x) { let sq = x * x
            return sq > 30 })",
            L::Ints,
            true,
        ),
        (
            Builtin::ListFindIndex,
            "xs.find_index(fn(x) => x > 4)",
            L::Ints,
            true,
        ),
        (
            Builtin::ListFindIndex,
            "xs.find_index(fn(x) => x == 0)",
            L::Ints,
            true,
        ),
        (
            Builtin::ListFold,
            "xs.fold(0, fn(a, x) => a + x)",
            L::Ints,
            true,
        ),
        (
            Builtin::ListFold,
            "xs.fold(1, fn(a, x) => a * (x + 1))",
            L::Ints,
            true,
        ),
        (
            Builtin::ListFold,
            "xs.fold(0, fn(a, x) => a - x)",
            L::Ints,
            true,
        ),
        (
            Builtin::ListFold,
            "xs.fold(0, fn(a, x) => a / (x + 1))",
            L::Ints,
            true,
        ),
        (
            Builtin::ListFold,
            "xs.fold(0, fn(a, x) => a % (x + 2))",
            L::Ints,
            true,
        ),
        (
            Builtin::ListFold,
            "xs.fold(0, fn(a, x) => if x > a { x } else { a })",
            L::Ints,
            true,
        ),
        (
            Builtin::ListFold,
            "xs.fold(0, fn(a, x) => x)",
            L::Ints,
            false,
        ),
        (
            Builtin::ListFold,
            "xs.fold(0, fn(a, x) { let t = a + x
            if t > 20 {
                return t - 20
            }
            return t })",
            L::Ints,
            true,
        ),
        (
            Builtin::ListMap,
            "[1.5].map(fn(x) => x * 2.0 - 1.0)",
            L::Floats,
            true,
        ),
        (
            Builtin::ListMap,
            "[1.5].map(fn(x) => x / 0.0)",
            L::Floats,
            true,
        ),
        (
            Builtin::ListMap,
            "[1.5].map(fn(x) => x / x)",
            L::Floats,
            true,
        ),
        (Builtin::ListMap, "[1.5].map(fn(x) => -x)", L::Floats, true),
        (
            Builtin::ListMap,
            "[1.5].map(fn(x) => x + x * x - 1.0)",
            L::Floats,
            true,
        ),
        (
            Builtin::ListMap,
            "[1.5].map(fn(x) => x < 1.5)",
            L::Floats,
            true,
        ),
        (
            Builtin::ListMap,
            "[1.5].map(fn(x) => x <= 1.5)",
            L::Floats,
            true,
        ),
        (
            Builtin::ListMap,
            "[1.5].map(fn(x) => x == x)",
            L::Floats,
            true,
        ),
        (
            Builtin::ListMap,
            "[1.5].map(fn(x) => x != x)",
            L::Floats,
            true,
        ),
        (
            Builtin::ListMap,
            "[1.5].map(fn(x) => x > 0.5)",
            L::Floats,
            true,
        ),
        (
            Builtin::ListMap,
            "[1.5].map(fn(x) => x >= 0.5)",
            L::Floats,
            true,
        ),
        (
            Builtin::ListFilter,
            "[1.5].filter(fn(x) => x > 0.0)",
            L::Floats,
            true,
        ),
        (
            Builtin::ListFilter,
            "[1.5].filter(fn(x) => x != x)",
            L::Floats,
            true,
        ),
        (
            Builtin::ListFilter,
            "[1.5].filter(fn(x) => x < 1.0 || x > 7.0)",
            L::Floats,
            true,
        ),
        (
            Builtin::ListAny,
            "[1.5].any(fn(x) => x != x)",
            L::Floats,
            true,
        ),
        (
            Builtin::ListAll,
            "[1.5].all(fn(x) => x == x)",
            L::Floats,
            true,
        ),
        (
            Builtin::ListFind,
            "[1.5].find(fn(x) => x > 100.0)",
            L::Floats,
            true,
        ),
        (
            Builtin::ListFindIndex,
            "[1.5].find_index(fn(x) => x < 0.0)",
            L::Floats,
            true,
        ),
        (
            Builtin::ListFold,
            "[1.5].fold(0.0, fn(a, x) => a + x * x)",
            L::Floats,
            true,
        ),
        (
            Builtin::ListFold,
            "[1.5].fold(0.0, fn(a, x) => if x > a { x } else { a })",
            L::Floats,
            true,
        ),
        (Builtin::ListMap, "[true].map(fn(b) => !b)", L::Bools, true),
        (
            Builtin::ListMap,
            "[true].map(fn(b) => b && true)",
            L::Bools,
            true,
        ),
        (
            Builtin::ListFilter,
            "[true].filter(fn(b) => b)",
            L::Bools,
            false,
        ),
        (
            Builtin::ListFilter,
            "[true].filter(fn(b) => !b)",
            L::Bools,
            true,
        ),
        (Builtin::ListAll, "[true].all(fn(b) => b)", L::Bools, false),
        (Builtin::ListAny, "[true].any(fn(b) => !b)", L::Bools, true),
        (
            Builtin::ListFindIndex,
            "[true].find_index(fn(b) => !b)",
            L::Bools,
            true,
        ),
        (
            Builtin::ListFold,
            "[true].fold(0, fn(n, b) => if b { n + 1 } else { n })",
            L::Bools,
            true,
        ),
    ];

    #[test]
    fn the_compiled_loops_do_what_the_rust_loops_do() {
        let Some(lay) = layout() else {
            panic!("the layout of Value is not the one the loops assume");
        };
        let jit = Rc::new(JitHandle::new().expect("a code module"));
        let (mut runs, mut compiled) = (0, 0);
        for &(which, call, kind, native) in BODIES {
            let leaf = leaf_of_body(call).unwrap_or_else(|| panic!("a leaf: {call}"));
            let shape = Mode::of(which).unwrap();
            assert_eq!(supported(&leaf, shape), native, "{call}");
            if !native {
                continue;
            }
            let code = Rc::new(compile(&leaf, shape, &jit, lay).unwrap_or_else(|d| {
                panic!("{call} not compiled: {d:?}");
            }));
            compiled += 1;
            let inits = if shape == Mode::Fold {
                init_of(&leaf)
            } else {
                vec![None]
            };
            for list in lists(kind) {
                for init in &inits {
                    let (rust, nat) = both(&code, &leaf, shape, which, &list, init);
                    assert_eq!(rust, nat, "{call} over {list:?} from {init:?}");
                    runs += 1;
                }
            }
        }
        // The table is not a formality.
        assert!(
            compiled >= 90 && runs >= 3200,
            "{compiled} loops, {runs} runs"
        );
    }

    /// A fold whose initial value is not of the kind the body returns is abandoned, as in the
    /// Rust loop; so is a body whose accumulator parameter is not the result's kind.
    #[test]
    fn a_fold_with_the_wrong_kind_of_start_is_abandoned_by_both() {
        let lay = layout().unwrap();
        let jit = Rc::new(JitHandle::new().unwrap());
        let call = "xs.fold(0, fn(a, x) => a + x)";
        let leaf = leaf_of_body(call).unwrap();
        let code = Rc::new(compile(&leaf, Mode::Fold, &jit, lay).unwrap());
        for init in [
            Some(Value::Float(1.0)),
            Some(Value::Bool(true)),
            Some(Value::Unit),
            None,
        ] {
            let list = vec![Value::Int(1), Value::Int(2)];
            let (rust, nat) = both(&code, &leaf, Mode::Fold, Builtin::ListFold, &list, &init);
            assert_eq!(rust, "abandoned", "{init:?}");
            assert_eq!(nat, "abandoned", "{init:?}");
        }
    }

    /// Bodies the loops do not take: a struct parameter, a result that is passed on, a
    /// filter over elements that are not scalars.
    #[test]
    fn leaves_that_need_reference_counts_have_no_loop() {
        let no = |which, call: &str| {
            let leaf = leaf_of_body(call).unwrap_or_else(|| panic!("a leaf: {call}"));
            assert!(!supported(&leaf, Mode::of(which).unwrap()), "{call}");
        };
        no(Builtin::ListMap, "ps.map(fn(p) => p.x * 2.0)");
        no(Builtin::ListMap, "ps.map(fn(p) => p.n + 1)");
        no(Builtin::ListMap, "ps.map(fn(p) => p.name)");
        no(Builtin::ListMap, "ps.map(fn(p) => p)");
        no(Builtin::ListFilter, "ps.filter(fn(p) => p.on)");
        no(Builtin::ListFind, "ps.find(fn(p) => p.on)");
        no(Builtin::ListFold, "ps.fold(0, fn(a, p) => a + p.n)");
        // Elements that are not scalars cannot be copied bit for bit.
        no(Builtin::ListFilter, "[\"a\"].filter(fn(s) => true)");
        // But a search or a map does not copy them.
        let leaf = leaf_of_body("[\"a\"].find(fn(s) => true)").unwrap();
        assert!(supported(&leaf, Mode::Search { want: true }));
        let leaf = leaf_of_body("[\"a\"].map(fn(s) => 1)").unwrap();
        assert!(supported(&leaf, Mode::Map));
    }

    #[test]
    fn a_search_or_a_map_that_does_not_read_the_element_takes_any_element() {
        let lay = layout().unwrap();
        let jit = Rc::new(JitHandle::new().unwrap());
        for (which, call) in [
            (Builtin::ListMap, "[\"a\"].map(fn(s) => 1)"),
            (Builtin::ListFind, "[\"a\"].find(fn(s) => true)"),
            (Builtin::ListFindIndex, "[\"a\"].find_index(fn(s) => false)"),
            (Builtin::ListAny, "[\"a\"].any(fn(s) => true)"),
            (Builtin::ListAll, "[\"a\"].all(fn(s) => true)"),
        ] {
            let leaf = leaf_of_body(call).unwrap();
            let shape = Mode::of(which).unwrap();
            let code = Rc::new(compile(&leaf, shape, &jit, lay).unwrap());
            let list = vec![
                Value::Str("x".into()),
                Value::Int(3),
                Value::List(ListObj::new(vec![Value::Int(1)])),
            ];
            let (rust, nat) = both(&code, &leaf, shape, which, &list, &None);
            assert_eq!(rust, nat, "{call}");
            assert_ne!(rust, "abandoned", "{call}");
        }
    }

    /// The machine code outlives everything but the `LeafCode`: the module is freed with the
    /// last of them, and not before.
    #[test]
    fn the_code_lives_as_long_as_a_holder_of_it() {
        let lay = layout().unwrap();
        let jit = Rc::new(JitHandle::new().unwrap());
        assert_eq!(Rc::strong_count(&jit), 1);
        let leaf = leaf_of_body("xs.map(fn(x) => x * 2)").unwrap();
        let code = Rc::new(compile(&leaf, Mode::Map, &jit, lay).unwrap());
        assert_eq!(Rc::strong_count(&jit), 2, "the code holds its module");
        // The generation ends: the machine lets go of its handle, the code still runs.
        drop(jit);
        let list = ListObj::new((0..100).map(Value::Int).collect());
        let again = Rc::clone(&code);
        drop(code);
        let ran = run(&again, &leaf, Mode::Map, Builtin::ListMap, &list, None);
        let Some(Some((LeafResult::Value(Value::List(out)), 100, 0))) = ran else {
            panic!("{ran:?}")
        };
        assert_eq!(
            out.snapshot()
                .iter()
                .map(|v| match v {
                    Value::Int(i) => *i,
                    _ => -1,
                })
                .sum::<i64>(),
            99 * 100
        );
    }

    /// Many distinct leaves in one module, every one run after all were compiled: nothing of an
    /// earlier function is disturbed by a later one.
    #[test]
    fn many_distinct_leaves_share_a_module() {
        let lay = layout().unwrap();
        let jit = Rc::new(JitHandle::new().unwrap());
        let mut made = Vec::new();
        for k in 2..120i64 {
            for (which, call) in [
                (Builtin::ListMap, format!("xs.map(fn(x) => x * {k} + {k})")),
                (
                    Builtin::ListFilter,
                    format!("xs.filter(fn(x) => x % {k} == 1)"),
                ),
                (Builtin::ListAny, format!("xs.any(fn(x) => x == {k})")),
                (
                    Builtin::ListFold,
                    format!("xs.fold({k}, fn(a, x) => a + x * {k})"),
                ),
            ] {
                let leaf = leaf_of_body(&call).unwrap();
                let shape = Mode::of(which).unwrap();
                let code = Rc::new(compile(&leaf, shape, &jit, lay).unwrap());
                made.push((which, shape, leaf, code, call));
            }
        }
        let list = ListObj::new((0..500).map(Value::Int).collect());
        let mut n = 0;
        for (which, shape, leaf, code, call) in &made {
            let init = (*which == Builtin::ListFold).then(|| Value::Int(5));
            let rust = Machine::leaf_loop(&list, leaf, *which, init.clone());
            let nat = run(code, leaf, *shape, *which, &list, init.as_ref()).unwrap();
            assert_eq!(show_run(&rust), show_run(&nat), "{call}");
            n += 1;
        }
        assert_eq!(n, 118 * 4);
    }
}

/// The glue around the machine code, with Rust standing in for the code (Miri cannot run
/// generated code): the output buffers, the filter's resumption after `FULL`, abandoning, and
/// what the caller does with each result.
#[cfg(test)]
mod standin {
    use super::*;

    /// The loop of `x * 3` in Rust over the arguments, in the shape of `mode`: what the compiled
    /// code does, writing values through `out` and the counters through `args`.
    fn stand_in(mode: Mode, args: &mut LeafArgs, hit: impl Fn(i64) -> bool) -> u32 {
        // SAFETY: the caller made `items` point at `n` initialised values and `out` at room
        // for what the mode writes (`cap`, or `n` for a map).
        let items = unsafe { std::slice::from_raw_parts(args.items, args.n as usize) };
        while (args.i as usize) < items.len() {
            let Value::Int(x) = items[args.i as usize] else {
                return ABANDON;
            };
            let Some(r) = x.checked_mul(3) else {
                return ABANDON;
            };
            match mode {
                Mode::Map => {
                    // SAFETY: slot `i < n <= cap` of the buffer.
                    unsafe { args.out.add(args.i as usize).write(Value::Int(r)) };
                }
                Mode::Filter => {
                    if hit(r) {
                        if args.j >= args.cap {
                            return FULL;
                        }
                        // SAFETY: slot `j < cap`.
                        unsafe { args.out.add(args.j as usize).write(Value::Int(x)) };
                        args.j += 1;
                    }
                }
                Mode::Search { want } => {
                    if hit(r) == want {
                        return DONE;
                    }
                }
                Mode::Fold => args.acc = args.acc.wrapping_add(r),
            }
            args.i += 1;
        }
        DONE
    }

    unsafe extern "C" fn map(a: *mut LeafArgs) -> u32 {
        // SAFETY: `run` passes a valid exclusive pointer.
        stand_in(Mode::Map, unsafe { &mut *a }, |_| false)
    }
    unsafe extern "C" fn filter(a: *mut LeafArgs) -> u32 {
        // SAFETY: as above.
        stand_in(Mode::Filter, unsafe { &mut *a }, |r| r % 2 == 0)
    }
    unsafe extern "C" fn any(a: *mut LeafArgs) -> u32 {
        // SAFETY: as above.
        stand_in(Mode::Search { want: true }, unsafe { &mut *a }, |r| r > 20)
    }
    unsafe extern "C" fn fold(a: *mut LeafArgs) -> u32 {
        // SAFETY: as above.
        stand_in(Mode::Fold, unsafe { &mut *a }, |_| false)
    }

    fn code(f: unsafe extern "C" fn(*mut LeafArgs) -> u32) -> Rc<LeafCode> {
        Rc::new(LeafCode {
            func: f,
            _jit: None,
        })
    }

    fn ints(n: i64) -> Rc<ListObj> {
        ListObj::new((0..n).map(Value::Int).collect())
    }

    fn items(v: &Value) -> Vec<i64> {
        let Value::List(l) = v else { panic!("{v:?}") };
        l.snapshot()
            .iter()
            .map(|v| match v {
                Value::Int(i) => *i,
                other => panic!("{other:?}"),
            })
            .collect()
    }

    /// What the stand-ins compute is `x * 3` over ints: a leaf of one `int` parameter and an
    /// `int` result (loading a compiled one costs Miri minutes).
    fn the_leaf() -> Leaf {
        Leaf::stub(1, [Param::Int, Param::Any], Ret::Int)
    }

    /// The probe of `Value`'s layout reads only initialised bytes (Miri checks the reads) and
    /// finds the layout the loops assume.
    #[test]
    fn the_layout_probe_finds_the_assumed_layout() {
        let lay = probe().expect("the layout the loops assume");
        assert_ne!(lay.tag_int, lay.tag_float);
    }

    #[test]
    fn a_map_fills_the_buffer_it_was_given() {
        let leaf = the_leaf();
        for n in [0, 1, 5, 100] {
            let out = run(
                &code(map),
                &leaf,
                Mode::Map,
                Builtin::ListMap,
                &ints(n),
                None,
            );
            let Some(Some((LeafResult::Value(v), calls, 0))) = out else {
                panic!("{out:?}")
            };
            assert_eq!(calls, n as u64);
            assert_eq!(items(&v), (0..n).map(|x| x * 3).collect::<Vec<_>>());
        }
    }

    #[test]
    fn a_filter_asks_for_room_and_goes_on_where_it_stopped() {
        let leaf = the_leaf();
        for n in [0, 1, 2, 3, 4, 5, 9, 64, 500] {
            let out = run(
                &code(filter),
                &leaf,
                Mode::Filter,
                Builtin::ListFilter,
                &ints(n),
                None,
            );
            let Some(Some((LeafResult::Value(v), calls, 0))) = out else {
                panic!("{out:?}")
            };
            assert_eq!(calls, n as u64);
            // `x * 3` is even when `x` is.
            assert_eq!(items(&v), (0..n).filter(|x| x % 2 == 0).collect::<Vec<_>>());
            // The buffer grew as `push` grows it, and only for kept elements.
            let mut pushed = Vec::new();
            for x in (0..n).filter(|x| x % 2 == 0) {
                pushed.push(Value::Int(x));
            }
            let Value::List(l) = &v else { unreachable!() };
            let kept = l.replace_all(Vec::new());
            assert_eq!(kept.capacity(), pushed.capacity(), "{n}");
        }
    }

    #[test]
    fn an_abandoned_run_leaves_nothing_behind() {
        let leaf = the_leaf();
        let list = ListObj::new(vec![
            Value::Int(1),
            Value::Int(2),
            Value::Int(i64::MAX),
            Value::Int(4),
        ]);
        for (f, shape, which) in [
            (
                map as unsafe extern "C" fn(*mut LeafArgs) -> u32,
                Mode::Map,
                Builtin::ListMap,
            ),
            (filter, Mode::Filter, Builtin::ListFilter),
            (fold, Mode::Fold, Builtin::ListFold),
        ] {
            let init = Value::Int(0);
            let out = run(&code(f), &leaf, shape, which, &list, Some(&init));
            assert!(matches!(out, Some(None)), "{shape:?}: {out:?}");
        }
        // The list is whole and no longer held.
        assert_eq!(list.len(), 4);
        assert!(list.push(Value::Int(5)).is_ok());
    }

    unsafe extern "C" fn all(a: *mut LeafArgs) -> u32 {
        // SAFETY: as above.
        stand_in(Mode::Search { want: false }, unsafe { &mut *a }, |r| {
            r <= 20
        })
    }

    #[test]
    fn a_search_says_where_it_stopped() {
        let leaf = the_leaf();
        let list = ints(20);
        let any_shape = Mode::Search { want: true };
        // `x * 3 > 20` first holds at x = 7, the eighth element.
        let out = run(&code(any), &leaf, any_shape, Builtin::ListAny, &list, None);
        let Some(Some((LeafResult::Value(Value::Bool(true)), 8, 0))) = out else {
            panic!("{out:?}")
        };
        let out = run(&code(any), &leaf, any_shape, Builtin::ListFind, &list, None);
        let Some(Some((LeafResult::Option(Some(Value::Int(7))), 8, 0))) = out else {
            panic!("{out:?}")
        };
        let out = run(
            &code(any),
            &leaf,
            any_shape,
            Builtin::ListFindIndex,
            &list,
            None,
        );
        let Some(Some((LeafResult::Option(Some(Value::Int(7))), 8, 0))) = out else {
            panic!("{out:?}")
        };
        // `all(x * 3 <= 20)` fails at the same element.
        let out = run(
            &code(all),
            &leaf,
            Mode::Search { want: false },
            Builtin::ListAll,
            &list,
            None,
        );
        let Some(Some((LeafResult::Value(Value::Bool(false)), 8, 0))) = out else {
            panic!("{out:?}")
        };
        // Nothing found: every element was run.
        let out = run(
            &code(any),
            &leaf,
            any_shape,
            Builtin::ListFind,
            &ints(5),
            None,
        );
        let Some(Some((LeafResult::Option(None), 5, 0))) = out else {
            panic!("{out:?}")
        };
        let out = run(
            &code(all),
            &leaf,
            Mode::Search { want: false },
            Builtin::ListAll,
            &ints(5),
            None,
        );
        let Some(Some((LeafResult::Value(Value::Bool(true)), 5, 0))) = out else {
            panic!("{out:?}")
        };
    }

    #[test]
    fn a_fold_carries_its_accumulator() {
        let leaf = the_leaf();
        let out = run(
            &code(fold),
            &leaf,
            Mode::Fold,
            Builtin::ListFold,
            &ints(10),
            Some(&Value::Int(100)),
        );
        let Some(Some((LeafResult::Value(Value::Int(235)), 10, 0))) = out else {
            panic!("{out:?}")
        };
    }
}
