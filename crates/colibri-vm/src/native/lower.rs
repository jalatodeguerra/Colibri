//! Lowering: a verified chunk to a Cranelift function.
//!
//! The function is `extern "C" fn(ctx: *mut NativeCtx, entry: u32, a0: i64, a1: i64, a2: i64) -> u32`.
//! Every register that the analysis proves a kind of has a Cranelift variable of that kind (`Int`
//! and `Float` 64 bits, `Bool` 8); Cranelift builds the SSA form. The budget counter is one more
//! variable.
//!
//! Exits are emitted at the end, each in a cold block of its own: they store the registers the
//! analysis says are dirty and live into the context's scratch area, the budget into the
//! context's counter, the index of the exit's descriptor into the context, and return a status.

use std::collections::HashMap;
use std::rc::Rc;

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::types::{F64, I8, I32, I64};
use cranelift_codegen::ir::{
    AbiParam, Block, FuncRef, InstBuilder, MemFlagsData, SigRef, Signature, UserFuncName, Value,
};
use cranelift_frontend::{FunctionBuilder, Switch, Variable};
use cranelift_jit::JITModule;
use cranelift_module::{Linkage, Module};

use super::NativeRec;
use super::analysis::{Analysis, Reg, Slot, State, Step, Why, landing};
use super::helpers;
use super::layout::Layout;
use super::{
    CALL_EXITED, CALL_RERUN, CALL_RETURNED, CALL_RETURNED_SCALAR, CallDesc, EXIT, EntryDesc,
    ExitDesc, FAST_ENTRY, FastInfo, FlushDesc, FnSig, Kind, MAX_FAST_PARAMS, MAX_REGS, NativeCode,
    NativeCtx, NativeFn, RETURNED, THROW, fast_sig, mutates_r0, start_pc,
};
use crate::bytecode::{Chunk, Op, Site};
use crate::native::jit::JitHandle;
use colibri_check::hir::{CmpOp, Lit, Operand};
use colibri_core::value::Value as CoValue;

mod inline;

/// Why a chunk is not compiled.
#[derive(Debug)]
pub(crate) enum Declined {
    /// The code arena is full.
    Full,
    /// Compiling would not make the chunk faster (`auto` only: see [`Worth`]): the verdict is on
    /// the chunk, not on the entry that was asked for.
    NotWorth(String),
    Other(String),
}

impl From<super::analysis::Declined> for Declined {
    fn from(d: super::analysis::Declined) -> Declined {
        Declined::Other(d.0.to_string())
    }
}

/// An exit block that is emitted at the end.
struct Pending {
    block: Block,
    desc: usize,
    flush: Vec<(Reg, Kind)>,
    status: u32,
    after_call: bool,
}

/// The scalar entry a chunk is compiled with: the kinds of its parameters and of its result.
#[derive(Clone, Debug)]
pub(crate) struct FastRequest {
    pub params: Vec<Kind>,
    pub ret: Kind,
    /// The function number of the chunk being compiled (the table's entry for it is this chunk).
    pub self_fn: u32,
}

/// What a direct call of the function by itself needs, all known when it is compiled: a
/// recursive scalar function calls its own entry, so the table's entry (the machine function, the
/// chunk, the size of the window, the charge) is a constant of the call site.
#[derive(Clone, Copy)]
struct SelfCall {
    /// The function number.
    f: u32,
    /// The kinds of the scalar entry, as `fast_sig` makes a signature of them.
    sig: u64,
    /// `FastSlot::nregs` and `FastSlot::steps`.
    nregs: i64,
    steps: i64,
}

struct Sigs {
    entry: SigRef,
    load: SigRef,
    /// `load` plus the chunk the helper reads its constant or site from.
    load_chunk: SigRef,
    drop: SigRef,
    call: SigRef,
    ret: SigRef,
    ret_mem: SigRef,
    hooks: SigRef,
    push: SigRef,
    pop: SigRef,
    settle: SigRef,
    /// The machine function of a compiled chunk, for a call through its scalar entry.
    fast: SigRef,
    list_set: SigRef,
    list_set_mem: SigRef,
    get_field: SigRef,
    get_path: SigRef,
    get_global: SigRef,
    set_field: SigRef,
    field_arith: SigRef,
    map_set: SigRef,
    new_agg: SigRef,
    new_obj: SigRef,
    /// The hot helpers of boxed values take the window base of the frame as their last argument.
    load_b: SigRef,
    get_field_b: SigRef,
    store_local_b: SigRef,
    new_variant_b: SigRef,
    drop_b: SigRef,
    load_chunk_b: SigRef,
    list_get_b: SigRef,
    list_push_b: SigRef,
    for_list_b: SigRef,
    map_get_b: SigRef,
    map_get_mem_b: SigRef,
    map_set_b: SigRef,
    str_concat_b: SigRef,
}

struct Lower<'a, 'b> {
    b: FunctionBuilder<'b>,
    an: &'a Analysis<'a>,
    ctx: Value,
    /// The entry index the function was called with.
    entryv: Value,
    /// The arguments of the scalar entry.
    fast_args: [Value; MAX_FAST_PARAMS],
    /// The kind of the result, when the function has a scalar entry (a `Return` then has a way
    /// to deliver it in the context).
    fast_ret: Option<Kind>,
    /// What a call of the function by itself may do (see [`SelfCall`]) and the function itself,
    /// declared in the module before it is defined; `None` when the function has no scalar entry
    /// to call.
    self_call: Option<(SelfCall, FuncRef)>,
    /// Whether a call of the function by itself was lowered as a direct call.
    used_direct: bool,
    vars: Vec<[Variable; 3]>,
    bv: Variable,
    /// The absolute window base of the frame this function runs, for the callee's base of a
    /// call (a call site adds its own offset).
    basev: Variable,
    blocks: HashMap<usize, Block>,
    sigs: Sigs,
    exits: Vec<ExitDesc>,
    // Boxed: native code holds the descriptors' addresses, which must not move.
    #[allow(clippy::vec_box)]
    calls: Vec<Box<CallDesc>>,
    #[allow(clippy::vec_box)]
    flushes: Vec<Box<FlushDesc>>,
    pending: Vec<Pending>,
    /// How often each instruction runs, relative to the others (see [`weights`]).
    weights: Vec<u64>,
    /// Helper calls lowered so far on a path that normally runs (`helper`; one in a cold block does
    /// not count: see [`Worth`]).
    helpers: u32,
    /// Helper calls lowered so far in cold blocks.
    cold_helpers: u32,
    /// What the lowered code is worth (see [`Worth`]).
    worth: Worth,
    /// Offsets of the fields of `NativeCtx` that native code reads and writes.
    off_budget: i32,
    off_exit: i32,
    off_after: i32,
    off_stack_lo: i32,
    off_scratch: i32,
    off_hooks: i32,
    off_stamp: i32,
    off_rec_buf: i32,
    off_rec_top: i32,
    off_rec_limit: i32,
    off_regs_len: i32,
    off_entry_base: i32,
    off_regs_ptr: i32,
    off_held_word: i32,
    off_held_ptr: i32,
    off_held_len: i32,
    /// The layout of `Value` that was probed, when native code may read and write registers in
    /// memory itself (`super::layout`); without it every such access is a helper's.
    lay: Option<Layout>,
    /// Instructions lowered so far that did a real part of their work inline and call a helper
    /// only in a cold block (see [`Worth`]).
    inline_ops: u32,
    /// Whether the instruction being lowered is in a loop (`weights`): only then is it worth
    /// the machine code of an inline path (and the time to compile it) over a call of its helper.
    hot: bool,
    /// Whether the compiler's types say the inline path of the instruction being lowered would
    /// mostly do the work (`ChunkNative::inline_likely`): asked only by the instructions whose
    /// inline path works on some values only (`Lower::value_layout`). Always true when the chunk
    /// is compiled whatever it is worth (`always`, or the cost model off): then every inline path
    /// is emitted, and the tests that force compilation run each of them on every kind of value.
    likely: bool,
    /// Whether `likely` follows the compiler's hints (`auto` with its cost model).
    hints: bool,
    #[cfg_attr(not(feature = "native-test-env"), allow(dead_code))]
    instr: Instrument,
}

fn var_slot(k: Kind) -> usize {
    match k {
        Kind::Int | Kind::Unit => 0,
        Kind::Float => 1,
        Kind::Bool => 2,
    }
}

/// What the test builds ask of the compiler (`native-test-env`): code that counts the
/// instructions it starts, and code that leaves for the interpreter every few instructions.
/// Both are off in every other build.
#[derive(Clone, Copy, Default)]
#[cfg_attr(not(feature = "native-test-env"), allow(dead_code))]
pub(crate) struct Instrument {
    pub on: bool,
    pub stress: bool,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compile(
    chunk: &Rc<Chunk>,
    jit: &Rc<JitHandle>,
    entries: &[(u32, Vec<Option<Kind>>)],
    refused_before: &[u32],
    sigs: &[FnSig],
    fast: Option<&FastRequest>,
    instr: Instrument,
    lay: Option<Layout>,
    auto: bool,
) -> Result<NativeCode, Declined> {
    let mut an = Analysis::new(chunk, sigs);
    // The entries worth having, with their states.
    let mut states = Vec::new();
    let mut descs: Vec<Box<EntryDesc>> = Vec::new();
    let mut snapshots = Vec::new();
    let mut refused = refused_before.to_vec();
    for (pc, kinds) in entries {
        let (st, preload) = an.entry_state(*pc as usize, kinds);
        if !profitable(&an, *pc as usize, &st) {
            refused.push(*pc);
            continue;
        }
        states.push((*pc as usize, st));
        descs.push(Box::new(EntryDesc {
            pc: *pc,
            preload: preload.into_boxed_slice(),
            deopts: std::cell::Cell::new(0),
        }));
        snapshots.push((*pc, kinds.clone()));
    }
    // The scalar entry: its parameters arrive in variables, at the function's first instruction.
    let start = start_pc(chunk) as usize;
    let fast = fast.filter(|req| {
        let st = an.fast_entry_state(start, &req.params);
        let worth = profitable(&an, start, &st);
        if worth {
            states.push((start, st));
        }
        worth
    });
    if states.is_empty() {
        return Err(Declined::Other("no entry that is worth it".into()));
    }
    an.run(&states)?;

    let mut module_ref = jit.module.borrow_mut();
    let module: &mut JITModule = module_ref.as_mut().ok_or(Declined::Full)?;
    let mut ctx = jit.ctx.borrow_mut();
    let mut fctx = jit.fctx.borrow_mut();
    ctx.clear();
    let mut sig = module.make_signature();
    sig.params.push(AbiParam::new(I64));
    sig.params.push(AbiParam::new(I32));
    for _ in 0..MAX_FAST_PARAMS {
        sig.params.push(AbiParam::new(I64));
    }
    sig.returns.push(AbiParam::new(I32));
    ctx.func.signature = sig.clone();
    let n = jit.counter.get();
    jit.counter.set(n + 1);
    ctx.func.name = UserFuncName::user(0, n);

    // Declared before it is built: a recursive call of the function by itself names it.
    let id = module
        .declare_function(&format!("chunk{n}"), Linkage::Export, &sig)
        .map_err(|e| Declined::Other(e.to_string()))?;
    let frontend = module.target_config();
    let (exits, calls, flushes, worth, direct_self) = {
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fctx);
        let self_call = fast
            .and_then(|req| self_call_of(chunk, req, &an))
            .map(|sc| (sc, module.declare_func_in_func(id, b.func)));
        let entry_block = b.create_block();
        b.append_block_params_for_function_params(entry_block);
        b.switch_to_block(entry_block);
        let ctxv = b.block_params(entry_block)[0];
        let entryv = b.block_params(entry_block)[1];
        let fast_args = [
            b.block_params(entry_block)[2],
            b.block_params(entry_block)[3],
            b.block_params(entry_block)[4],
        ];
        let sigs = Sigs {
            entry: imp(&mut b, &sig_of(&sig, &[I64, I64], Some(I32))),
            load: imp(&mut b, &sig_of(&sig, &[I64, I32, I32], Some(I32))),
            load_chunk: imp(&mut b, &sig_of(&sig, &[I64, I32, I32, I64], Some(I32))),
            drop: imp(&mut b, &sig_of(&sig, &[I64, I32], Some(I32))),
            call: imp(&mut b, &sig_of(&sig, &[I64, I64], Some(I32))),
            ret: imp(&mut b, &sig_of(&sig, &[I64, I32, I64], Some(I32))),
            ret_mem: imp(&mut b, &sig_of(&sig, &[I64, I32, I32], Some(I32))),
            hooks: imp(&mut b, &sig_of(&sig, &[I64], Some(I32))),
            push: imp(&mut b, &sig_of(&sig, &[I64, I64], Some(I64))),
            pop: imp(&mut b, &sig_of(&sig, &[I64], Some(I32))),
            settle: imp(&mut b, &sig_of(&sig, &[I64], Some(I32))),
            fast: imp(&mut b, &sig),
            list_set: imp(
                &mut b,
                &sig_of(&sig, &[I64, I32, I64, I32, I64, I32], Some(I32)),
            ),
            list_set_mem: imp(&mut b, &sig_of(&sig, &[I64, I32, I64, I32, I32], Some(I32))),
            get_field: imp(&mut b, &sig_of(&sig, &[I64, I32, I32, I32, I32], Some(I32))),
            get_path: imp(
                &mut b,
                &sig_of(&sig, &[I64, I32, I32, I32, I32, I64], Some(I32)),
            ),
            get_global: imp(&mut b, &sig_of(&sig, &[I64, I32, I32, I32], Some(I32))),
            set_field: imp(
                &mut b,
                &sig_of(&sig, &[I64, I32, I32, I32, I64, I32], Some(I32)),
            ),
            field_arith: imp(&mut b, &sig_of(&sig, &[I64, I32, I32, I32, I64], Some(I32))),
            map_set: imp(
                &mut b,
                &sig_of(&sig, &[I64, I32, I32, I64, I32, I64, I32], Some(I32)),
            ),
            new_agg: imp(&mut b, &sig_of(&sig, &[I64, I32, I32, I64, I64], Some(I32))),
            new_obj: imp(
                &mut b,
                &sig_of(&sig, &[I64, I32, I32, I64, I64, I64], Some(I32)),
            ),
            drop_b: imp(&mut b, &sig_of(&sig, &[I64, I32, I64], Some(I32))),
            load_chunk_b: imp(&mut b, &sig_of(&sig, &[I64, I32, I32, I64, I64], Some(I32))),
            list_get_b: imp(
                &mut b,
                &sig_of(&sig, &[I64, I32, I64, I32, I32, I64], Some(I32)),
            ),
            list_push_b: imp(&mut b, &sig_of(&sig, &[I64, I32, I32, I64, I64], Some(I32))),
            for_list_b: imp(
                &mut b,
                &sig_of(&sig, &[I64, I32, I64, I32, I64, I64], Some(I32)),
            ),
            map_get_b: imp(&mut b, &sig_of(&sig, &[I64, I32, I32, I64, I64], Some(I32))),
            map_get_mem_b: imp(&mut b, &sig_of(&sig, &[I64, I32, I32, I64], Some(I32))),
            map_set_b: imp(
                &mut b,
                &sig_of(&sig, &[I64, I32, I64, I32, I64, I64], Some(I32)),
            ),
            str_concat_b: imp(
                &mut b,
                &sig_of(&sig, &[I64, I32, I32, I32, I64, I64], Some(I32)),
            ),
            load_b: imp(&mut b, &sig_of(&sig, &[I64, I32, I32, I64], Some(I32))),
            get_field_b: imp(
                &mut b,
                &sig_of(&sig, &[I64, I32, I32, I32, I32, I64], Some(I32)),
            ),
            store_local_b: imp(&mut b, &sig_of(&sig, &[I64, I32, I32, I32, I64], Some(I32))),
            new_variant_b: imp(
                &mut b,
                &sig_of(&sig, &[I64, I32, I32, I64, I64, I64], Some(I32)),
            ),
        };
        let nregs = an.nregs;
        let mut vars = Vec::with_capacity(nregs);
        for _ in 0..nregs {
            vars.push([b.declare_var(I64), b.declare_var(F64), b.declare_var(I8)]);
        }
        let bv = b.declare_var(I64);
        let basev = b.declare_var(I64);
        let mut lw = Lower {
            b,
            an: &an,
            ctx: ctxv,
            entryv,
            fast_args,
            fast_ret: fast.map(|r| r.ret),
            self_call,
            used_direct: false,
            vars,
            bv,
            basev,
            blocks: HashMap::new(),
            sigs,
            // Exit 0 is the one that leaves everything as it is (a helper that failed).
            exits: vec![ExitDesc {
                pc: u32::MAX,
                deopt: false,
                flush: Box::new([]),
            }],
            calls: Vec::new(),
            flushes: Vec::new(),
            pending: Vec::new(),
            weights: weights(chunk),
            helpers: 0,
            cold_helpers: 0,
            worth: Worth::default(),
            off_budget: std::mem::offset_of!(NativeCtx, left) as i32,
            off_exit: std::mem::offset_of!(NativeCtx, exit_idx) as i32,
            off_after: std::mem::offset_of!(NativeCtx, exit_after_call) as i32,
            off_stack_lo: std::mem::offset_of!(NativeCtx, stack_lo) as i32,
            off_scratch: std::mem::offset_of!(NativeCtx, scratch) as i32,
            off_hooks: std::mem::offset_of!(NativeCtx, hooks_pending) as i32,
            off_stamp: std::mem::offset_of!(NativeCtx, stamp) as i32,
            off_rec_buf: std::mem::offset_of!(NativeCtx, rec_buf) as i32,
            off_rec_top: std::mem::offset_of!(NativeCtx, rec_top) as i32,
            off_rec_limit: std::mem::offset_of!(NativeCtx, rec_limit) as i32,
            off_regs_len: std::mem::offset_of!(NativeCtx, regs_len) as i32,
            off_entry_base: std::mem::offset_of!(NativeCtx, entry_base) as i32,
            off_regs_ptr: std::mem::offset_of!(NativeCtx, regs_ptr) as i32,
            off_held_word: std::mem::offset_of!(NativeCtx, held_word) as i32,
            off_held_ptr: std::mem::offset_of!(NativeCtx, held_ptr) as i32,
            off_held_len: std::mem::offset_of!(NativeCtx, held_len) as i32,
            lay,
            inline_ops: 0,
            hot: false,
            likely: true,
            hints: auto,
            instr,
        };
        lw.prologue(entryv, &descs, fast.map(|r| (start, r.params.as_slice())));
        lw.body();
        lw.emit_pending();
        lw.b.seal_all_blocks();
        let direct_self = lw
            .self_call
            .as_ref()
            .filter(|_| lw.used_direct)
            .map(|(sc, _)| sc.f);
        let (exits, calls, flushes, worth) = (lw.exits, lw.calls, lw.flushes, lw.worth);
        lw.b.finalize(frontend);
        (exits, calls, flushes, worth, direct_self)
    };
    if auto && worth.gain() <= 0 {
        return Err(Declined::NotWorth(format!("{worth:?}")));
    }

    // Writable code memory on macOS, from the first byte placed to the last relocation.
    let _write = super::jit::WriteScope::new();
    module.define_function(id, &mut ctx).map_err(|e| match e {
        cranelift_module::ModuleError::Allocation { .. } => Declined::Full,
        e => Declined::Other(e.to_string()),
    })?;
    module.clear_context(&mut ctx);
    module
        .finalize_definitions()
        .map_err(|e| Declined::Other(e.to_string()))?;
    let ptr = module.get_finalized_function(id);
    // SAFETY: `ptr` is the finalized function that was just defined with the signature of
    // `NativeFn`; it stays valid while `jit` (kept in the returned `NativeCode`) is alive.
    let func: NativeFn = unsafe { std::mem::transmute(ptr) };
    Ok(NativeCode {
        func,
        fast: fast.map(|r| FastInfo {
            sig: fast_sig(&r.params, r.ret),
            params: r.params.clone(),
            deopts: std::cell::Cell::new(0),
        }),
        direct_self,
        entries: descs,
        exits,
        _calls: calls,
        _flushes: flushes,
        refused: std::cell::RefCell::new(refused),
        snapshots,
        _jit: Some(Rc::clone(jit)),
    })
}

/// The direct self-call of a function that has a scalar entry, when its table entry can be known
/// now: exactly what `Machine::fast_fill` would make of it, with the checks that it makes.
fn self_call_of(chunk: &Rc<Chunk>, req: &FastRequest, an: &Analysis<'_>) -> Option<SelfCall> {
    let (mut steps, mut start) = (1i64, 0u32);
    if let Op::Step { n } = chunk.code[0].get() {
        steps += i64::from(n);
        start = 1;
    }
    if start >= chunk.verified_len || chunk.hidden || chunk.debug.is_some() || mutates_r0(chunk) {
        return None;
    }
    // The table's entry for this function is this chunk (`fast_request` found it there), and its
    // signature is the one this code is compiled with.
    let f = req.self_fn;
    let sig = an.sigs.get(f as usize)?;
    if sig.mut_r0 || sig.ret != Some(req.ret) || usize::from(sig.arity) != req.params.len() {
        return None;
    }
    Some(SelfCall {
        f,
        sig: fast_sig(&req.params, req.ret),
        nregs: i64::from(chunk.nregs),
        steps,
    })
}

fn sig_of(
    base: &Signature,
    params: &[cranelift_codegen::ir::Type],
    ret: Option<cranelift_codegen::ir::Type>,
) -> Signature {
    let mut s = Signature::new(base.call_conv);
    for p in params {
        s.params.push(AbiParam::new(*p));
    }
    if let Some(r) = ret {
        s.returns.push(AbiParam::new(r));
    }
    s
}

fn imp(b: &mut FunctionBuilder<'_>, s: &Signature) -> SigRef {
    b.import_signature(s.clone())
}

/// What a chunk's compiled code is worth next to the interpreter, as instruction counts weighted
/// by how often each instruction runs (`weights`). An instruction that native code does inline
/// saves the interpreter's dispatch and its work (`SAVE` instructions of the machine); one that
/// calls a helper costs more than the interpreter's own instruction (`PENALTY`: the call, the
/// arguments, the helper's entry and its checks); one that leaves for the interpreter costs an
/// exit and a re-entry (`EXIT`). The numbers are what `callgrind` counted on the benchmarks
/// (notes of the native tier).
///
/// A helper called only in a block that the code generator lays out of line (`mark_cold`: the
/// slow path of a check, a failure) is not a call that the instruction makes when it runs: what
/// it costs is the test in front of it. An instruction whose helpers are all of that kind is a
/// `guard` (`check_hooks`: a load and a branch). It is not charged `PENALTY`. Compiled, it does
/// save the interpreter's dispatch, about what a scalar operation saves, but for now it is
/// credited nothing (`GUARD`): `PENALTY` understates the helpers of objects, and crediting `SAVE`
/// to the checks of such a loop made `objs` compile and run 12% more instructions than the
/// interpreter. `GUARD` is to go up when `PENALTY` is tuned, not before.
///
/// An instruction that lets go of a value whose last release may run a `Drop` hook (the
/// compiler's types say so: `ChunkNative::may_run_hook`) is charged `HOOK` on top of its helper:
/// from native code such a release makes real frames of the native ones and calls into the
/// interpreter for the hook, which costs about what an exit does (a loop that replaces the only
/// reference to a hooked object ran 6% more instructions compiled than interpreted when it was
/// charged as a plain call).
#[derive(Clone, Copy, Default, Debug)]
struct Worth {
    scalar_ops: u64,
    helper_calls: u64,
    guards: u64,
    exits: u64,
    hooks: u64,
}

impl Worth {
    const SAVE: i64 = 11;
    const PENALTY: i64 = 8;
    const GUARD: i64 = 0;
    const EXIT: i64 = 60;
    const HOOK: i64 = Self::EXIT;

    fn gain(&self) -> i64 {
        let clamp = |x: u64| i64::try_from(x).unwrap_or(i64::MAX / 1024);
        clamp(self.scalar_ops) * Self::SAVE + clamp(self.guards) * Self::GUARD
            - clamp(self.helper_calls) * Self::PENALTY
            - clamp(self.exits) * Self::EXIT
            - clamp(self.hooks) * Self::HOOK
    }
}

/// How often each instruction of `chunk` runs, relative to the others: 8 times as often for each
/// loop it is in (a back edge's span), at most 8^4 times.
fn weights(chunk: &Chunk) -> Vec<u64> {
    let ops: Vec<Op> = chunk.real_code().iter().map(std::cell::Cell::get).collect();
    let mut depth = vec![0u32; ops.len()];
    for pc in 0..ops.len() {
        if let Some((t, _)) = landing(&ops, pc, &ops[pc]) {
            for d in depth.iter_mut().take(pc + 1).skip(t.min(pc)) {
                *d += 1;
            }
        }
    }
    depth.into_iter().map(|d| 8u64.pow(d.min(4))).collect()
}

/// Whether native code from `pc` runs a few instructions before it first has to leave.
fn profitable(an: &Analysis<'_>, pc: usize, st: &State) -> bool {
    let (mut cur, mut st) = (pc, st.clone());
    let mut n = 0;
    for _ in 0..64 {
        if cur >= an.ops.len() {
            break;
        }
        let step = an.step(cur, &st);
        if step.exit.is_some() {
            break;
        }
        n += 1;
        match step.edges.into_iter().next() {
            Some((t, s)) => {
                cur = t;
                st = s;
            }
            None => {
                // A return: the whole body ran.
                n += 3;
                break;
            }
        }
    }
    n >= 3
}

impl<'a, 'b> Lower<'a, 'b> {
    fn var(&self, r: Reg, k: Kind) -> Variable {
        self.vars[usize::from(r)][var_slot(k)]
    }

    fn block(&mut self, pc: usize) -> Block {
        if let Some(b) = self.blocks.get(&pc) {
            return *b;
        }
        let b = self.b.create_block();
        self.blocks.insert(pc, b);
        b
    }

    fn iconst(&mut self, ty: cranelift_codegen::ir::Type, v: i64) -> Value {
        self.b.ins().iconst(ty, v)
    }

    /// The address of the chunk being compiled, for helpers that read its constants and sites.
    /// The chunk owns the code (`chunk.native`), so it outlives every call of it.
    fn chunk_ptr(&mut self) -> Value {
        let p = std::ptr::from_ref(self.an.chunk) as usize as i64;
        self.b.ins().iconst(I64, p)
    }

    // ---- reading and writing registers ----

    fn use_i(&mut self, r: Reg) -> Value {
        let v = self.var(r, Kind::Int);
        self.b.use_var(v)
    }

    fn use_f(&mut self, r: Reg) -> Value {
        let v = self.var(r, Kind::Float);
        self.b.use_var(v)
    }

    fn use_b(&mut self, r: Reg) -> Value {
        let v = self.var(r, Kind::Bool);
        self.b.use_var(v)
    }

    fn def_i(&mut self, r: Reg, val: Value) {
        let v = self.var(r, Kind::Int);
        self.b.def_var(v, val);
    }

    fn def_f(&mut self, r: Reg, val: Value) {
        let v = self.var(r, Kind::Float);
        self.b.def_var(v, val);
    }

    fn def_b(&mut self, r: Reg, val: Value) {
        let v = self.var(r, Kind::Bool);
        self.b.def_var(v, val);
    }

    /// The raw 64-bit payload of register `r` of kind `k`.
    fn payload(&mut self, r: Reg, k: Kind) -> Value {
        match k {
            Kind::Int => self.use_i(r),
            Kind::Float => {
                let f = self.use_f(r);
                self.b.ins().bitcast(I64, MemFlagsData::new(), f)
            }
            Kind::Bool => {
                let x = self.use_b(r);
                self.b.ins().uextend(I64, x)
            }
            Kind::Unit => self.iconst(I64, 0),
        }
    }

    /// Defines register `r` of kind `k` from a raw payload.
    fn def_payload(&mut self, r: Reg, k: Kind, bits: Value) {
        match k {
            Kind::Int => self.def_i(r, bits),
            Kind::Float => {
                let f = self.b.ins().bitcast(F64, MemFlagsData::new(), bits);
                self.def_f(r, f);
            }
            Kind::Bool => {
                let x = self.b.ins().ireduce(I8, bits);
                self.def_b(r, x);
            }
            Kind::Unit => {}
        }
    }

    fn scratch_off(&self, i: usize) -> i32 {
        self.off_scratch + 8 * i as i32
    }

    fn load_scratch(&mut self, i: usize) -> Value {
        let off = self.scratch_off(i);
        self.b
            .ins()
            .load(I64, MemFlagsData::trusted(), self.ctx, off)
    }

    fn store_scratch(&mut self, i: usize, v: Value) {
        let off = self.scratch_off(i);
        self.b
            .ins()
            .store(MemFlagsData::trusted(), v, self.ctx, off);
    }

    // ---- registers in memory, inline ----
    //
    // Everything here relies on the contract of `Value` (`super::layout`), which `self.lay` is
    // the probed form of, and on two facts about the frame: its window of `nregs` registers is in
    // the register file (`activate` and `rt_push` check it), and the file does not move between
    // the load of `NativeCtx::regs_ptr` and the access (no call in between: every helper ends with
    // the pointer made again). A register's index is below `nregs` (the analysis only lowers an
    // instruction whose registers are).

    /// The address of register `r` of the running frame in the register file.
    fn reg_addr(&mut self, lay: &Layout, r: Reg) -> Value {
        let regs = self
            .b
            .ins()
            .load(I64, MemFlagsData::trusted(), self.ctx, self.off_regs_ptr);
        let base = self.b.use_var(self.basev);
        let off = self.b.ins().imul_imm_s(base, lay.size);
        let at = self.b.ins().iadd(regs, off);
        self.b.ins().iadd_imm_s(at, i64::from(r) * lay.size)
    }

    /// The tag a value of kind `k` has.
    fn tag_of_kind(lay: &Layout, k: Kind) -> u8 {
        match k {
            Kind::Unit => lay.tag_unit,
            Kind::Int => lay.tag_int,
            Kind::Float => lay.tag_float,
            Kind::Bool => lay.tag_bool,
        }
    }

    /// A condition that is true when the value at `addr` is a plain scalar: nothing to release,
    /// so that overwriting it, or letting it go, is not a call.
    fn is_plain_at(&mut self, lay: &Layout, addr: Value) -> Value {
        let tag = self.b.ins().load(I8, MemFlagsData::trusted(), addr, 0);
        self.b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThan, tag, i64::from(lay.first_boxed))
    }

    /// Writes the unit tag over the plain scalar at `addr`: the value is `()` and the payload
    /// bytes are never read (what `*slot = Value::Unit` over a scalar does).
    fn set_unit_at(&mut self, lay: &Layout, addr: Value) {
        let unit = self.iconst(I8, i64::from(lay.tag_unit));
        self.b.ins().store(MemFlagsData::trusted(), unit, addr, 0);
    }

    /// Moves the value at `from` to `to`, whatever it is (a move changes no count), and leaves `()`
    /// at `from`. `to` holds a plain scalar, which is overwritten without a release.
    fn move_value(&mut self, lay: &Layout, from: Value, to: Value) {
        // A value is a tag and at most 16 bytes of payload: three words.
        for off in [0, 8, 16] {
            let w = self.b.ins().load(I64, MemFlagsData::trusted(), from, off);
            self.b.ins().store(MemFlagsData::trusted(), w, to, off);
        }
        self.set_unit_at(lay, from);
    }

    /// Starts `if cond { fast } else { slow }`: branches, and returns `(fast, slow, done)`. The caller
    /// fills `fast` and `slow` (each ends with a jump to `done`) and continues in `done`. `slow` is
    /// laid out of line, and its helper calls do not count towards [`Worth`], when `cold`.
    fn diamond(&mut self, cond: Value, cold: bool) -> (Block, Block, Block) {
        let (fast, slow, done) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        if cold {
            self.mark_cold(slow);
        }
        self.b.ins().brif(cond, fast, &[], slow, &[]);
        (fast, slow, done)
    }

    /// The inline trip of `ForListNext { d, a }` over a scalar item of kind `k`: when register `a`
    /// holds the list that the context notes as held (`NativeCtx::held_*`), the item at `idx` is
    /// read from the noted buffer. The end of the list goes to `end`; a trip goes to `body` with
    /// the item in `d`, the index and the budget stepped; anything else goes to `slow`, where
    /// nothing has been changed.
    ///
    /// The buffer is valid because the list is held: no operation that changes its length or may
    /// move its buffer is accepted until the hold is released (`ListObj::buffer`), and the
    /// context's note is cleared by every release made through native code. What is read is the
    /// element as it is now, its tag tested first (an element can be changed in place by a place
    /// write-back or a lend, never into a value this does not recognise as another kind).
    fn inline_list_next(
        &mut self,
        lay: &Layout,
        (a, d, k): (Reg, Reg, Kind),
        (idx, budget): (Value, Value),
        slow: Block,
        (body, end): (Block, Block),
    ) {
        let flags = MemFlagsData::trusted();
        let at = self.reg_addr(lay, a);
        let tag = self.b.ins().load(I8, flags, at, 0);
        let is_list = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, tag, i64::from(lay.tag_list));
        let c1 = self.b.create_block();
        self.b.ins().brif(is_list, c1, &[], slow, &[]);
        self.b.switch_to_block(c1);
        let word = self.b.ins().load(I64, flags, at, lay.word);
        let noted = self.b.ins().load(I64, flags, self.ctx, self.off_held_word);
        let same = self.b.ins().icmp(IntCC::Equal, word, noted);
        let c2 = self.b.create_block();
        self.b.ins().brif(same, c2, &[], slow, &[]);
        self.b.switch_to_block(c2);
        // Unsigned: a negative index is past the end, as the helper has it.
        let len = self.b.ins().load(I64, flags, self.ctx, self.off_held_len);
        let more = self.b.ins().icmp(IntCC::UnsignedLessThan, idx, len);
        let c3 = self.b.create_block();
        self.b.ins().brif(more, c3, &[], end, &[]);
        self.b.switch_to_block(c3);
        let fuel = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThan, budget, 0);
        let c4 = self.b.create_block();
        self.b.ins().brif(fuel, c4, &[], slow, &[]);
        self.b.switch_to_block(c4);
        let buf = self.b.ins().load(I64, flags, self.ctx, self.off_held_ptr);
        let off = self.b.ins().imul_imm_s(idx, lay.size);
        let elem = self.b.ins().iadd(buf, off);
        let etag = self.b.ins().load(I8, flags, elem, 0);
        let right =
            self.b
                .ins()
                .icmp_imm_s(IntCC::Equal, etag, i64::from(Self::tag_of_kind(lay, k)));
        let c5 = self.b.create_block();
        self.b.ins().brif(right, c5, &[], slow, &[]);
        self.b.switch_to_block(c5);
        match k {
            Kind::Float => {
                let v = self.b.ins().load(F64, flags, elem, lay.word);
                self.def_f(d, v);
            }
            Kind::Bool => {
                let v = self.b.ins().load(I8, flags, elem, lay.byte);
                self.def_b(d, v);
            }
            _ => {
                let v = self.b.ins().load(I64, flags, elem, lay.word);
                self.def_i(d, v);
            }
        }
        let left = self.b.ins().iadd_imm_s(budget, -1);
        self.b.def_var(self.bv, left);
        let next = self.b.ins().iadd_imm_s(idx, 1);
        self.def_i(a + 1, next);
        self.b.ins().jump(body, &[]);
    }

    // ---- the budget ----

    fn store_budget(&mut self) {
        let v = self.b.use_var(self.bv);
        self.b
            .ins()
            .store(MemFlagsData::trusted(), v, self.ctx, self.off_budget);
    }

    fn load_budget(&mut self) {
        let v = self
            .b
            .ins()
            .load(I64, MemFlagsData::trusted(), self.ctx, self.off_budget);
        self.b.def_var(self.bv, v);
    }

    // ---- exits ----

    /// The registers an exit at `pc` writes back: dirty in `st` and live at `live_pc`.
    fn flush_of(&self, st: &State, live_pc: usize) -> Vec<(Reg, Kind)> {
        let mut v = Vec::new();
        for r in 0..self.an.nregs {
            let s: Slot = st.get(r as Reg);
            if let Some(k) = s.kind()
                && s.dirty()
                && self.an.live_in[live_pc].has(r as Reg)
            {
                v.push((r as Reg, k));
            }
        }
        v
    }

    /// A cold block that leaves native code with `status`, the frame going on at `pc`.
    fn exit_block(&mut self, pc: u32, deopt: bool, flush: Vec<(Reg, Kind)>, status: u32) -> Block {
        self.exit_block_after(pc, deopt, flush, status, false)
    }

    /// An exit block; `after_call` when the frame leaves because a callee it called left.
    fn exit_block_after(
        &mut self,
        pc: u32,
        deopt: bool,
        flush: Vec<(Reg, Kind)>,
        status: u32,
        after_call: bool,
    ) -> Block {
        let block = self.b.create_block();
        self.mark_cold(block);
        let desc = self.exits.len();
        self.exits.push(ExitDesc {
            pc,
            deopt,
            flush: flush.clone().into_boxed_slice(),
        });
        self.pending.push(Pending {
            block,
            desc,
            flush,
            status,
            after_call,
        });
        block
    }

    fn emit_pending(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        for p in pending {
            self.b.switch_to_block(p.block);
            for (i, &(r, k)) in p.flush.iter().enumerate() {
                let v = self.payload(r, k);
                self.store_scratch(i, v);
            }
            self.store_budget();
            let idx = self.iconst(I64, p.desc as i64);
            self.b
                .ins()
                .store(MemFlagsData::trusted(), idx, self.ctx, self.off_exit);
            let after = self.iconst(I64, i64::from(p.after_call));
            self.b
                .ins()
                .store(MemFlagsData::trusted(), after, self.ctx, self.off_after);
            let st = self.iconst(I32, i64::from(p.status));
            self.b.ins().return_(&[st]);
        }
    }

    /// Branches to an exit at `pc` (the instruction runs again) when `cond` holds.
    fn guard(&mut self, cond: Value, pc: usize, pre: &State, deopt: bool) {
        let flush = self.flush_of(pre, pc);
        let exit = self.exit_block(pc as u32, deopt, flush, EXIT);
        let cont = self.b.create_block();
        self.b.ins().brif(cond, exit, &[], cont, &[]);
        self.b.switch_to_block(cont);
    }

    /// Leaves native code now, with the instruction at `pc` run again.
    fn exit_now(&mut self, pc: usize, pre: &State, deopt: bool) {
        let flush = self.flush_of(pre, pc);
        let exit = self.exit_block(pc as u32, deopt, flush, EXIT);
        self.b.ins().jump(exit, &[]);
    }

    /// Charges `n` steps: exits at `pc`, before anything is committed, when the window would end.
    fn charge(&mut self, n: i64, pc: usize, pre: &State) {
        let left = self.b.use_var(self.bv);
        let nb = self.b.ins().iadd_imm_s(left, -n);
        let neg = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, nb, 0);
        self.guard(neg, pc, pre, false);
        self.b.def_var(self.bv, nb);
    }

    /// The test instrumentation before the instruction at `pc`: counts it, and leaves at it when
    /// the exit stress says so (the interpreter then runs it, as for any exit at its pc). With a
    /// stress of n, an entry runs n instructions and leaves at the next one: n = 1 still runs one
    /// instruction natively, so that the exits are not all at entry pcs.
    #[cfg(feature = "native-test-env")]
    fn instrument(&mut self, pc: usize, pre: &State) {
        let off = std::mem::offset_of!(NativeCtx, insns) as i32;
        let n = self
            .b
            .ins()
            .load(I64, MemFlagsData::trusted(), self.ctx, off);
        let n = self.b.ins().iadd_imm_s(n, 1);
        self.b
            .ins()
            .store(MemFlagsData::trusted(), n, self.ctx, off);
        if self.instr.stress {
            let off_left = std::mem::offset_of!(NativeCtx, stress_left) as i32;
            let off_every = std::mem::offset_of!(NativeCtx, stress_every) as i32;
            let left = self
                .b
                .ins()
                .load(I64, MemFlagsData::trusted(), self.ctx, off_left);
            let every = self
                .b
                .ins()
                .load(I64, MemFlagsData::trusted(), self.ctx, off_every);
            let next = self.b.ins().iadd_imm_s(left, -1);
            let hit = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, next, 0);
            let keep = self.b.ins().select(hit, every, next);
            self.b
                .ins()
                .store(MemFlagsData::trusted(), keep, self.ctx, off_left);
            self.guard(hit, pc, pre, false);
        }
    }

    // ---- calls of helpers ----

    /// Marks `block` as one that normally does not run (a failure, an exit, a slow path): the code
    /// generator lays it out of line, and a helper called in it is not charged by [`Worth`].
    fn mark_cold(&mut self, block: Block) {
        self.b.set_cold_block(block);
    }

    /// Calls the helper at `addr`. A call in a cold block does not count towards [`Worth`]: what
    /// the hot path pays is the test that leads there. Cold is what the code generator was told
    /// (the layout's flag), so the count and the placement cannot disagree. Every helper call of
    /// the lowering goes through here.
    fn helper(&mut self, sig: SigRef, addr: usize, args: &[Value]) -> Value {
        if self
            .b
            .current_block()
            .is_some_and(|b| self.b.func.layout.is_cold(b))
        {
            self.cold_helpers += 1;
        } else {
            self.helpers += 1;
        }
        let f = self.b.ins().iconst(I64, addr as i64);
        let inst = self.b.ins().call_indirect(sig, f, args);
        self.b.inst_results(inst)[0]
    }

    // ---- the function ----

    fn prologue(&mut self, entry: Value, descs: &[Box<EntryDesc>], fast: Option<(usize, &[Kind])>) {
        // The scalar entry: the parameters arrive in registers (as payloads), nothing is loaded
        // from the frame.
        if let Some((start, params)) = fast {
            let blk = self.b.create_block();
            let rest = self.b.create_block();
            let is_fast = self
                .b
                .ins()
                .icmp_imm_s(IntCC::Equal, entry, i64::from(FAST_ENTRY));
            self.b.ins().brif(is_fast, blk, &[], rest, &[]);
            self.b.switch_to_block(blk);
            for (r, &k) in params.iter().enumerate() {
                if self.an.live_in[start].has(r as Reg) {
                    let a = self.fast_args[r];
                    self.def_payload(r as Reg, k, a);
                }
            }
            // The caller pushed a record for this frame: its base is the record's, and it passes
            // it, and the budget it charged for the call, in the argument slots that the
            // parameters leave free (`entry_args`); otherwise they are read where it left them.
            match base_slot(params.len()) {
                Some(i) => self.b.def_var(self.basev, self.fast_args[i]),
                None => {
                    let top =
                        self.b
                            .ins()
                            .load(I64, MemFlagsData::trusted(), self.ctx, self.off_rec_top);
                    let base = self.b.ins().load(
                        I64,
                        MemFlagsData::trusted(),
                        top,
                        std::mem::offset_of!(NativeRec, base) as i32 - REC_SIZE,
                    );
                    self.b.def_var(self.basev, base);
                }
            }
            match budget_slot(params.len()) {
                Some(i) => self.b.def_var(self.bv, self.fast_args[i]),
                None => self.load_budget(),
            }
            let t = self.block(start);
            self.b.ins().jump(t, &[]);
            self.b.switch_to_block(rest);
        }
        // The budget counter lives in a variable from here to the exit.
        self.load_budget();
        // Any other entry is of the frame the activation began in, which is a real one.
        let base = self
            .b
            .ins()
            .load(I64, MemFlagsData::trusted(), self.ctx, self.off_entry_base);
        self.b.def_var(self.basev, base);
        let mut switch = Switch::new();
        let mut stubs = Vec::new();
        for i in 0..descs.len() {
            let blk = self.b.create_block();
            switch.set_entry(i as u128, blk);
            stubs.push(blk);
        }
        let fallback = self.exit_block(u32::MAX, false, Vec::new(), EXIT);
        switch.emit(&mut self.b, entry, fallback);
        for (blk, d) in stubs.into_iter().zip(descs) {
            self.b.switch_to_block(blk);
            let desc_ptr = std::ptr::from_ref::<EntryDesc>(&**d) as usize as i64;
            let dp = self.iconst(I64, desc_ptr);
            let ctx = self.ctx;
            let ok = self.helper(
                self.sigs.entry,
                helpers::rt_entry as *const () as usize,
                &[ctx, dp],
            );
            let target_pc = d.pc as usize;
            let fail = self.exit_block(d.pc, true, Vec::new(), EXIT);
            let load = self.b.create_block();
            self.b.ins().brif(ok, load, &[], fail, &[]);
            self.b.switch_to_block(load);
            for (i, &(r, k)) in d.preload.iter().enumerate() {
                let v = self.load_scratch(i);
                self.def_payload(r, k, v);
            }
            let t = self.block(target_pc);
            self.b.ins().jump(t, &[]);
        }
    }

    fn body(&mut self) {
        let n = self.an.ops.len();
        // Where a block starts: every branch target, every entry, and every instruction after one
        // that has two ways on (or jumps unconditionally, even with zero offset).
        let mut leader = vec![false; n];
        for pc in 0..n {
            let Some(pre) = &self.an.pre[pc] else {
                continue;
            };
            let step = self.an.step(pc, pre);
            for (t, _) in &step.edges {
                if *t != pc + 1
                    || step.edges.len() > 1
                    || matches!(self.an.ops[pc], Op::Jmp { .. } | Op::Loop { .. })
                {
                    leader[*t] = true;
                }
            }
        }
        for (pc, _) in leader.iter().enumerate().filter(|(_, l)| **l) {
            self.block(pc);
        }
        // Entry blocks created by the prologue are leaders too.
        for pc in self.blocks.keys().copied().collect::<Vec<_>>() {
            leader[pc] = true;
        }
        let mut open = false;
        for pc in 0..n {
            let Some(pre) = self.an.pre[pc].clone() else {
                continue;
            };
            if leader[pc] {
                let blk = self.block(pc);
                if open {
                    self.b.ins().jump(blk, &[]);
                }
                self.b.switch_to_block(blk);
                open = true;
            }
            debug_assert!(
                open,
                "an instruction native code reaches has no block: {pc} {:?}",
                self.an.ops[pc]
            );
            let step = self.an.step(pc, &pre);
            self.hot = self.weights[pc] > 1;
            self.likely = !self.hints || self.an.chunk.native.inline_likely(pc);
            let helpers_before = self.helpers;
            let cold_before = self.cold_helpers;
            let inline_before = self.inline_ops;
            open = self.op(pc, &pre, &step);
            let w = self.weights[pc];
            if step.exit.is_some() {
                self.worth.exits += w;
            } else if matches!(self.an.ops[pc], Op::Call { .. }) {
                // `call` counts the calls that go through a helper itself.
            } else if self.helpers > helpers_before {
                self.worth.helper_calls += w * u64::from(self.helpers - helpers_before);
            } else if self.cold_helpers > cold_before && self.inline_ops == inline_before {
                self.worth.guards += w;
            } else {
                self.worth.scalar_ops += w;
            }
            if step.exit.is_none() && self.an.chunk.native.may_run_hook(pc) {
                self.worth.hooks += w;
            }
            // An instruction that falls through to a leader jumps there at the top of the next
            // iteration; one that falls through to a reachable non-leader just goes on.
            if open && !(pc + 1 < n && self.an.pre[pc + 1].is_some()) {
                // Nothing follows: the analysis guarantees this does not happen.
                let st = self.iconst(I32, i64::from(EXIT));
                self.b.ins().return_(&[st]);
                open = false;
            }
        }
    }

    /// Lowers the instruction at `pc`. Returns whether the current block is still open (control
    /// falls through to `pc + 1`).
    fn op(&mut self, pc: usize, pre: &State, step: &Step) -> bool {
        let op = self.an.ops[pc];
        if let Some(why) = step.exit {
            self.exit_now(pc, pre, matches!(why, Why::Unsupported | Why::Kind));
            return false;
        }
        #[cfg(feature = "native-test-env")]
        if self.instr.on {
            self.instrument(pc, pre);
        }
        for &(r, k) in &step.loads {
            self.load(pc, pre, r, k);
        }
        match op {
            Op::Step { n } => self.charge(i64::from(n), pc, pre),
            Op::LoadUnit { .. } => {}
            Op::LoadBool { d, b } => {
                let v = self.iconst(I8, i64::from(b));
                self.def_b(d, v);
            }
            Op::LoadInt { d, i } => {
                let v = self.iconst(I64, i64::from(i));
                self.def_i(d, v);
            }
            Op::LoadK { d, k } => match &self.an.chunk.consts[k as usize] {
                CoValue::Int(x) => {
                    let v = self.iconst(I64, *x);
                    self.def_i(d, v);
                }
                CoValue::Float(x) => {
                    let v = self.b.ins().f64const(*x);
                    self.def_f(d, v);
                }
                CoValue::Bool(x) => {
                    let v = self.iconst(I8, i64::from(*x));
                    self.def_b(d, v);
                }
                CoValue::Str(_) => {
                    let ctx = self.ctx;
                    let dr = self.iconst(I32, i64::from(d));
                    let kv = self.iconst(I32, i64::from(k));
                    let cp = self.chunk_ptr();
                    let base = self.b.use_var(self.basev);
                    let ok = self.helper(
                        self.sigs.load_chunk_b,
                        helpers::rt_load_k_mem as *const () as usize,
                        &[ctx, dr, kv, cp, base],
                    );
                    let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                    self.guard(bad, pc, pre, true);
                }
                _ => {}
            },
            Op::Copy { d, s } | Op::Move { d, s } => {
                if d != s {
                    if let Some(k) = pre.get(s).kind() {
                        let v = self.payload(s, k);
                        self.def_payload(d, k, v);
                    } else {
                        let is_move = matches!(op, Op::Move { .. });
                        // A move of anything into a register that holds a plain scalar is a bit
                        // move, with no count to change: inline. (The register is empty by the
                        // compiler's rule; a move onto something else is the helper's, out of line.)
                        // A copy counts a reference, and a drop or an overwrite may run a hook:
                        // they are the helpers', which tell a plain scalar from the rest anyway.
                        let inline = self.lay.filter(|_| is_move).map(|lay| {
                            let (to, from) = (self.reg_addr(&lay, d), self.reg_addr(&lay, s));
                            let to_plain = self.is_plain_at(&lay, to);
                            let (fast, slow, done) = self.diamond(to_plain, true);
                            self.b.switch_to_block(fast);
                            self.move_value(&lay, from, to);
                            self.b.ins().jump(done, &[]);
                            self.b.switch_to_block(slow);
                            done
                        });
                        // A copy of a plain scalar or of a counted `Rc` is a bit copy and a count up.
                        let counted = self.value_layout().filter(|_| !is_move).map(|(lay, h)| {
                            let fork = self.fork();
                            let frame = self.frame_addr(&lay);
                            let (to, from) =
                                (self.reg_in(&lay, frame, d), self.reg_in(&lay, frame, s));
                            self.dup_into((&lay, &h), from, to, fork.slow);
                            self.open_slow(&fork);
                            fork
                        });
                        let ctx = self.ctx;
                        let dr = self.iconst(I32, i64::from(d));
                        let sr = self.iconst(I32, i64::from(s));
                        let func = if is_move {
                            helpers::rt_move_mem as *const () as usize
                        } else {
                            helpers::rt_copy_mem as *const () as usize
                        };
                        let base = self.b.use_var(self.basev);
                        let ok = self.helper(self.sigs.load_b, func, &[ctx, dr, sr, base]);
                        let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                        self.guard(bad, pc, pre, true);
                        if let Some(done) = inline {
                            self.b.ins().jump(done, &[]);
                            self.b.switch_to_block(done);
                            self.inline_ops += 1;
                        }
                        if let Some(fork) = counted {
                            self.close_slow(&fork);
                        }
                    }
                }
            }
            Op::StoreLocal { l, s } => {
                if l != s {
                    let s_kind = pre
                        .get(s)
                        .kind()
                        .or_else(|| step.loads.iter().find(|x| x.0 == s).map(|x| x.1));
                    if let Some(kind) = s_kind {
                        if pre.get(l).kind().is_none() {
                            if let Some(lay) = self.lay {
                                // What is there must be a plain scalar (else the interpreter
                                // releases it): it becomes `()`, and the variable has the value.
                                let at = self.reg_addr(&lay, l);
                                let plain = self.is_plain_at(&lay, at);
                                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, plain, 0);
                                self.guard(bad, pc, pre, true);
                                self.set_unit_at(&lay, at);
                            } else {
                                let ctx = self.ctx;
                                let reg = self.iconst(I32, i64::from(l));
                                let ok = self.helper(
                                    self.sigs.drop,
                                    helpers::rt_drop as *const () as usize,
                                    &[ctx, reg],
                                );
                                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                                self.guard(bad, pc, pre, true);
                            }
                        }
                        let v = self.payload(s, kind);
                        self.def_payload(l, kind, v);
                    } else {
                        // What the local held is let go inline when that is a plain scalar or a
                        // reference that is not the last (the protocol of `inline.rs`).
                        let fork = self.value_layout().map(|(lay, h)| {
                            let fork = self.fork();
                            let frame = self.frame_addr(&lay);
                            let (to, from) =
                                (self.reg_in(&lay, frame, l), self.reg_in(&lay, frame, s));
                            self.store_local_inline((&lay, &h), (to, from), fork.slow);
                            self.open_slow(&fork);
                            fork
                        });
                        self.store_budget();
                        let ctx = self.ctx;
                        let lr = self.iconst(I32, i64::from(l));
                        let sr = self.iconst(I32, i64::from(s));
                        let pcv = self.iconst(I32, pc as i64);
                        let base = self.b.use_var(self.basev);
                        let ok = self.helper(
                            self.sigs.store_local_b,
                            helpers::rt_store_local_mem as *const () as usize,
                            &[ctx, lr, sr, pcv, base],
                        );
                        self.load_budget();
                        let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                        self.guard(bad, pc, pre, true);
                        if let Some(fork) = fork {
                            self.close_slow(&fork);
                        }
                    }
                }
            }
            Op::GetGlobal { d, g } => {
                let expected = self.an.infer_dst_kind(pc, d);
                let ctx = self.ctx;
                let gv = self.iconst(I32, i64::from(g));
                let dr = self.iconst(I32, i64::from(d));
                let ek = self.iconst(I32, expected.map_or(0, |k| k as i64));
                let ok = self.helper(
                    self.sigs.get_global,
                    helpers::rt_get_global as *const () as usize,
                    &[ctx, gv, dr, ek],
                );
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                self.guard(bad, pc, pre, true);
                if let Some(k) = expected {
                    let bits = self.load_scratch(0);
                    self.def_payload(d, k, bits);
                }
            }
            Op::ListLen { d, l } | Op::StrLen { d, s: l } => {
                let fork = self
                    .heap_layout()
                    .filter(|_| matches!(op, Op::ListLen { .. }))
                    .map(|(lay, h)| {
                        let fork = self.fork();
                        let len = self.list_len_inline((&lay, &h), l, fork.slow);
                        self.def_i(d, len);
                        self.open_slow(&fork);
                        fork
                    });
                let ctx = self.ctx;
                let reg = self.iconst(I32, i64::from(l));
                let func = if matches!(op, Op::ListLen { .. }) {
                    helpers::rt_list_len as *const () as usize
                } else {
                    helpers::rt_str_len as *const () as usize
                };
                let ok = self.helper(self.sigs.drop, func, &[ctx, reg]);
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                self.guard(bad, pc, pre, true);
                let len = self.load_scratch(0);
                self.def_i(d, len);
                if let Some(fork) = fork {
                    self.close_slow(&fork);
                }
            }
            Op::ListGetAt { d, l, i } => {
                let expected = self.an.infer_dst_kind(pc, d);
                let idx = self.use_i(i);
                let fork = self.part_layout(expected).map(|(lay, h)| {
                    let fork = self.fork();
                    let bits = self.list_get_inline((&lay, &h), (l, idx, d), expected, fork.slow);
                    if let (Some(k), Some(bits)) = (expected, bits) {
                        self.def_payload(d, k, bits);
                    }
                    self.open_slow(&fork);
                    fork
                });
                let ctx = self.ctx;
                let lr = self.iconst(I32, i64::from(l));
                let dr = self.iconst(I32, i64::from(d));
                let ek = self.iconst(I32, expected.map_or(0, |k| k as i64));
                let base = self.b.use_var(self.basev);
                let ok = self.helper(
                    self.sigs.list_get_b,
                    helpers::rt_list_get_at as *const () as usize,
                    &[ctx, lr, idx, dr, ek, base],
                );
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                self.guard(bad, pc, pre, true);
                if let Some(k) = expected {
                    let bits = self.load_scratch(0);
                    self.def_payload(d, k, bits);
                }
                if let Some(fork) = fork {
                    self.close_slow(&fork);
                }
            }
            Op::ListSetAt { l, i, v } => {
                let v_kind = pre
                    .get(v)
                    .kind()
                    .or_else(|| step.loads.iter().find(|x| x.0 == v).map(|x| x.1));
                let layout = if v_kind.is_some() {
                    self.heap_layout()
                } else {
                    self.value_layout()
                };
                if let Some((lay, h)) = layout {
                    let idx = self.use_i(i);
                    let v_kind = pre
                        .get(v)
                        .kind()
                        .or_else(|| step.loads.iter().find(|x| x.0 == v).map(|x| x.1));
                    let value = match v_kind {
                        Some(k) => Ok((k, self.payload(v, k))),
                        None => Err(v),
                    };
                    let fork = self.fork();
                    self.list_set_inline((&lay, &h), (l, idx), value, fork.slow);
                    self.open_slow(&fork);
                    self.list_set_slow(pc, pre, step, (l, i, v));
                    self.close_slow(&fork);
                } else {
                    self.list_set_slow(pc, pre, step, (l, i, v));
                }
            }
            Op::ListPush { l, v } | Op::ListPushMove { l, v } => {
                let fork = match (self.heap_layout(), pre.get(v).kind()) {
                    (Some((lay, h)), Some(k)) => {
                        let bits = self.payload(v, k);
                        let fork = self.fork();
                        self.list_push_inline((&lay, &h), l, (k, bits), fork.slow);
                        self.open_slow(&fork);
                        Some(fork)
                    }
                    _ => None,
                };
                self.list_push_slow(pc, pre, op, (l, v));
                if let Some(fork) = fork {
                    self.close_slow(&fork);
                }
            }
            Op::GetField { d, s, idx } | Op::ObjGet { d, o: s, idx } => {
                let expected = self.an.infer_dst_kind(pc, d);
                // A class object's field is read in place; a struct's is the helper's.
                let fork = self
                    .part_layout(expected)
                    .filter(|_| matches!(op, Op::ObjGet { .. }))
                    .map(|(lay, h)| {
                        let fork = self.fork();
                        let bits =
                            self.obj_get_inline((&lay, &h), (s, idx, d), expected, fork.slow);
                        if let (Some(k), Some(bits)) = (expected, bits) {
                            self.def_payload(d, k, bits);
                        }
                        self.open_slow(&fork);
                        fork
                    });
                let ctx = self.ctx;
                let sr = self.iconst(I32, i64::from(s));
                let fi = self.iconst(I32, i64::from(idx));
                let dr = self.iconst(I32, i64::from(d));
                let ek = self.iconst(I32, expected.map_or(0, |k| k as i64));
                let func = if matches!(op, Op::GetField { .. }) {
                    helpers::rt_get_field as *const () as usize
                } else {
                    helpers::rt_obj_get as *const () as usize
                };
                let base = self.b.use_var(self.basev);
                let ok = self.helper(self.sigs.get_field_b, func, &[ctx, sr, fi, dr, ek, base]);
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                self.guard(bad, pc, pre, true);
                if let Some(k) = expected {
                    let bits = self.load_scratch(0);
                    self.def_payload(d, k, bits);
                }
                if let Some(fork) = fork {
                    self.close_slow(&fork);
                }
            }
            Op::GetPath { d, s, site } => {
                let expected = self.an.infer_dst_kind(pc, d);
                let ctx = self.ctx;
                let sr = self.iconst(I32, i64::from(s));
                let sv = self.iconst(I32, i64::from(site));
                let dr = self.iconst(I32, i64::from(d));
                let ek = self.iconst(I32, expected.map_or(0, |k| k as i64));
                let cp = self.chunk_ptr();
                let ok = self.helper(
                    self.sigs.get_path,
                    helpers::rt_get_path as *const () as usize,
                    &[ctx, sr, sv, dr, ek, cp],
                );
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                self.guard(bad, pc, pre, true);
                if let Some(k) = expected {
                    let bits = self.load_scratch(0);
                    self.def_payload(d, k, bits);
                }
            }
            Op::Unpack { d, s, i } => {
                let expected = self.an.infer_dst_kind(pc, d);
                let fork = self.unpack_fast((s, i, d), expected);
                let ctx = self.ctx;
                let sr = self.iconst(I32, i64::from(s));
                let iv = self.iconst(I32, i64::from(i));
                let dr = self.iconst(I32, i64::from(d));
                let ek = self.iconst(I32, expected.map_or(0, |k| k as i64));
                let base = self.b.use_var(self.basev);
                let ok = self.helper(
                    self.sigs.get_field_b,
                    helpers::rt_unpack as *const () as usize,
                    &[ctx, sr, iv, dr, ek, base],
                );
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                self.guard(bad, pc, pre, true);
                if let Some(k) = expected {
                    let bits = self.load_scratch(0);
                    self.def_payload(d, k, bits);
                }
                if let Some(fork) = fork {
                    self.close_slow(&fork);
                }
            }
            Op::UnpackMove { l, s, i } => {
                let expected = self.an.infer_dst_kind(pc + 1, l);
                let fork = self.unpack_fast((s, i, l), expected);
                let ctx = self.ctx;
                let sr = self.iconst(I32, i64::from(s));
                let iv = self.iconst(I32, i64::from(i));
                let lr = self.iconst(I32, i64::from(l));
                let ek = self.iconst(I32, expected.map_or(0, |k| k as i64));
                let base = self.b.use_var(self.basev);
                let ok = self.helper(
                    self.sigs.get_field_b,
                    helpers::rt_unpack as *const () as usize,
                    &[ctx, sr, iv, lr, ek, base],
                );
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                self.guard(bad, pc, pre, true);
                if let Some(k) = expected {
                    let bits = self.load_scratch(0);
                    self.def_payload(l, k, bits);
                }
                if let Some(fork) = fork {
                    self.close_slow(&fork);
                }
                let next = self.block(pc + 2);
                self.b.ins().jump(next, &[]);
                return false;
            }
            Op::SetField { l, s, idx } => {
                self.store_budget();
                let ctx = self.ctx;
                let lr = self.iconst(I32, i64::from(l));
                let fi = self.iconst(I32, i64::from(idx));
                let pcv = self.iconst(I32, pc as i64);
                let ok = if let Some(k) = pre.get(s).kind() {
                    let bits = self.payload(s, k);
                    let kv = self.iconst(I32, k as i64);
                    self.helper(
                        self.sigs.set_field,
                        helpers::rt_set_field as *const () as usize,
                        &[ctx, lr, fi, kv, bits, pcv],
                    )
                } else {
                    let sr = self.iconst(I32, i64::from(s));
                    self.helper(
                        self.sigs.get_field,
                        helpers::rt_set_field_mem as *const () as usize,
                        &[ctx, lr, fi, sr, pcv],
                    )
                };
                self.load_budget();
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                self.guard(bad, pc, pre, true);
            }
            Op::FieldAddI { idx, l, b }
            | Op::FieldSubI { idx, l, b }
            | Op::FieldMulI { idx, l, b } => {
                let op_kind = match op {
                    Op::FieldAddI { .. } => 0,
                    Op::FieldSubI { .. } => 1,
                    _ => 2,
                };
                let rhs = self.use_i(b);
                let ctx = self.ctx;
                let lr = self.iconst(I32, i64::from(l));
                let fi = self.iconst(I32, i64::from(idx));
                let okind = self.iconst(I32, op_kind);
                let ok = self.helper(
                    self.sigs.field_arith,
                    helpers::rt_field_arith_i as *const () as usize,
                    &[ctx, lr, fi, okind, rhs],
                );
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                self.guard(bad, pc, pre, true);
            }
            Op::FieldAddF { idx, l, b }
            | Op::FieldSubF { idx, l, b }
            | Op::FieldMulF { idx, l, b }
            | Op::FieldDivF { idx, l, b } => {
                let op_kind = match op {
                    Op::FieldAddF { .. } => 0,
                    Op::FieldSubF { .. } => 1,
                    Op::FieldMulF { .. } => 2,
                    _ => 3,
                };
                let f = self.use_f(b);
                let rhs = self.b.ins().bitcast(I64, MemFlagsData::new(), f);
                let ctx = self.ctx;
                let lr = self.iconst(I32, i64::from(l));
                let fi = self.iconst(I32, i64::from(idx));
                let okind = self.iconst(I32, op_kind);
                let ok = self.helper(
                    self.sigs.field_arith,
                    helpers::rt_field_arith_f as *const () as usize,
                    &[ctx, lr, fi, okind, rhs],
                );
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                self.guard(bad, pc, pre, true);
            }
            Op::PlaceGet { d, a, .. } => {
                let idx = self
                    .an
                    .place_field_idx(pc)
                    .expect("PlaceGet field index checked by analysis");
                let expected = self.an.infer_dst_kind(pc + 1, d);
                let fork = self.part_layout(expected).map(|(lay, h)| {
                    let fork = self.fork();
                    let bits = self.obj_get_inline((&lay, &h), (a, idx, d), expected, fork.slow);
                    if let (Some(k), Some(bits)) = (expected, bits) {
                        self.def_payload(d, k, bits);
                    }
                    self.open_slow(&fork);
                    fork
                });
                let ctx = self.ctx;
                let ar = self.iconst(I32, i64::from(a));
                let fi = self.iconst(I32, i64::from(idx));
                let dr = self.iconst(I32, i64::from(d));
                let ek = self.iconst(I32, expected.map_or(0, |k| k as i64));
                let ok = self.helper(
                    self.sigs.get_field,
                    helpers::rt_place_get_field as *const () as usize,
                    &[ctx, ar, fi, dr, ek],
                );
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                self.guard(bad, pc, pre, true);
                if let Some(k) = expected {
                    let bits = self.load_scratch(0);
                    self.def_payload(d, k, bits);
                }
                if let Some(fork) = fork {
                    self.close_slow(&fork);
                }
                let next = self.block(pc + 2);
                self.b.ins().jump(next, &[]);
                return false;
            }
            Op::PlaceSet { a, v, .. } => {
                let idx = self
                    .an
                    .place_field_idx(pc)
                    .expect("PlaceSet field index checked by analysis");
                let layout = if pre.get(v).kind().is_some() {
                    self.heap_layout()
                } else {
                    self.value_layout()
                };
                let fork = layout.map(|(lay, h)| {
                    let value = match pre.get(v).kind() {
                        Some(k) => Ok((k, self.payload(v, k))),
                        None => Err(v),
                    };
                    let fork = self.fork();
                    self.obj_set_inline((&lay, &h), (a, idx), value, fork.slow);
                    self.open_slow(&fork);
                    fork
                });
                self.store_budget();
                let ctx = self.ctx;
                let ar = self.iconst(I32, i64::from(a));
                let fi = self.iconst(I32, i64::from(idx));
                let pcv = self.iconst(I32, pc as i64);
                let ok = if let Some(k) = pre.get(v).kind() {
                    let bits = self.payload(v, k);
                    let kv = self.iconst(I32, k as i64);
                    self.helper(
                        self.sigs.set_field,
                        helpers::rt_place_set_field as *const () as usize,
                        &[ctx, ar, fi, kv, bits, pcv],
                    )
                } else {
                    let vr = self.iconst(I32, i64::from(v));
                    self.helper(
                        self.sigs.get_field,
                        helpers::rt_place_set_field_mem as *const () as usize,
                        &[ctx, ar, fi, vr, pcv],
                    )
                };
                self.load_budget();
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                self.guard(bad, pc, pre, true);
                if let Some(fork) = fork {
                    self.close_slow(&fork);
                }
                let next = self.block(pc + 2);
                self.b.ins().jump(next, &[]);
                return false;
            }
            Op::MapGetAt { d, m, k } => {
                let expected = self.an.infer_dst_kind(pc, d);
                let ctx = self.ctx;
                let ok = if let Some(kk) = pre.get(k).kind() {
                    let k_bits = self.payload(k, kk);
                    let base = self.b.use_var(self.basev);
                    let md = self.iconst(I32, i64::from(m) | (i64::from(d) << 16));
                    let kk_ek =
                        self.iconst(I32, kk as i64 | (expected.map_or(0, |kd| kd as i64) << 8));
                    self.helper(
                        self.sigs.map_get_b,
                        helpers::rt_map_get_at as *const () as usize,
                        &[ctx, md, kk_ek, k_bits, base],
                    )
                } else {
                    let base = self.b.use_var(self.basev);
                    let md = self.iconst(I32, i64::from(m) | (i64::from(d) << 16));
                    let k_ek = self.iconst(
                        I32,
                        i64::from(k) | (expected.map_or(0, |kd| kd as i64) << 16),
                    );
                    self.helper(
                        self.sigs.map_get_mem_b,
                        helpers::rt_map_get_at_mem as *const () as usize,
                        &[ctx, md, k_ek, base],
                    )
                };
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                self.guard(bad, pc, pre, true);
                if let Some(kd) = expected {
                    let bits = self.load_scratch(0);
                    self.def_payload(d, kd, bits);
                }
            }
            Op::MapSetAt { m, k, v } | Op::MapInsert { m, k, v } => {
                self.store_budget();
                let ctx = self.ctx;
                let mr = self.iconst(I32, i64::from(m));
                let (kkv, k_arg) = match pre.get(k).kind() {
                    Some(kk) => (self.iconst(I32, kk as i64), self.payload(k, kk)),
                    None => (self.iconst(I32, 0), self.iconst(I64, i64::from(k))),
                };
                let (vkv, v_arg) = match pre.get(v).kind() {
                    Some(vk) => (self.iconst(I32, vk as i64), self.payload(v, vk)),
                    None => (self.iconst(I32, 0), self.iconst(I64, i64::from(v))),
                };
                let ok = if matches!(op, Op::MapSetAt { .. }) {
                    // Packed for the six argument registers of a call (see `rt_map_set_at`).
                    let kind_of = |r: Reg| pre.get(r).kind().map_or(0, |kd| kd as i64);
                    let (kk, vk) = (kind_of(k), kind_of(v));
                    let mk = self.iconst(I32, i64::from(m) | (kk << 16));
                    let vp = self.iconst(I32, vk | ((pc as i64) << 8));
                    let base = self.b.use_var(self.basev);
                    self.helper(
                        self.sigs.map_set_b,
                        helpers::rt_map_set_at as *const () as usize,
                        &[ctx, mk, k_arg, vp, v_arg, base],
                    )
                } else {
                    let pcv = self.iconst(I32, pc as i64);
                    self.helper(
                        self.sigs.map_set,
                        helpers::rt_map_insert as *const () as usize,
                        &[ctx, mr, kkv, k_arg, vkv, v_arg, pcv],
                    )
                };
                self.load_budget();
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                self.guard(bad, pc, pre, true);
            }
            Op::NewMap { d } => {
                let ctx = self.ctx;
                let dr = self.iconst(I32, i64::from(d));
                let ok = self.helper(
                    self.sigs.drop,
                    helpers::rt_new_map as *const () as usize,
                    &[ctx, dr],
                );
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                self.guard(bad, pc, pre, true);
            }
            Op::HoldIter { r } => {
                let ctx = self.ctx;
                let rr = self.iconst(I32, i64::from(r));
                let ok = self.helper(
                    self.sigs.drop,
                    helpers::rt_hold_iter as *const () as usize,
                    &[ctx, rr],
                );
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                self.guard(bad, pc, pre, true);
            }
            Op::Unhold => {
                let ctx = self.ctx;
                let ok = self.helper(
                    self.sigs.hooks,
                    helpers::rt_unhold as *const () as usize,
                    &[ctx],
                );
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                self.guard(bad, pc, pre, true);
            }
            Op::DropInert { r } => {
                if pre.get(r).kind().is_none() {
                    let ctx = self.ctx;
                    let rr = self.iconst(I32, i64::from(r));
                    let base = self.b.use_var(self.basev);
                    let ok = self.helper(
                        self.sigs.drop_b,
                        helpers::rt_drop_inert as *const () as usize,
                        &[ctx, rr, base],
                    );
                    let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                    self.guard(bad, pc, pre, true);
                }
            }
            Op::Drop { r } => self.drop_regs(pc, pre, r),
            Op::DropCheck { r } => {
                self.drop_regs(pc, pre, r);
                self.check_hooks(pc, pre, step);
            }
            Op::DropN { r, n } => {
                // Newest first, as the interpreter does.
                for i in (0..n).rev() {
                    self.drop_regs(pc, pre, r + i);
                }
            }
            Op::CheckHooks => self.check_hooks(pc, pre, step),
            Op::AddI { d, a, b } | Op::SubI { d, a, b } | Op::MulI { d, a, b } => {
                let (x, y) = (self.use_i(a), self.use_i(b));
                let (r, of) = match op {
                    Op::AddI { .. } => self.b.ins().sadd_overflow(x, y),
                    Op::SubI { .. } => self.b.ins().ssub_overflow(x, y),
                    _ => self.b.ins().smul_overflow(x, y),
                };
                self.guard(of, pc, pre, false);
                self.def_i(d, r);
            }
            Op::DivI { d, a, b } | Op::RemI { d, a, b } => {
                let (x, y) = (self.use_i(a), self.use_i(b));
                let zero = self.b.ins().icmp_imm_s(IntCC::Equal, y, 0);
                let min = self.b.ins().icmp_imm_s(IntCC::Equal, x, i64::MIN);
                let m1 = self.b.ins().icmp_imm_s(IntCC::Equal, y, -1);
                let ov = self.b.ins().band(min, m1);
                let bad = self.b.ins().bor(zero, ov);
                self.guard(bad, pc, pre, false);
                let r = if matches!(op, Op::DivI { .. }) {
                    self.b.ins().sdiv(x, y)
                } else {
                    self.b.ins().srem(x, y)
                };
                self.def_i(d, r);
            }
            Op::AddIK { d, a, i } | Op::MulIK { d, a, i } => {
                let x = self.use_i(a);
                let k = self.iconst(I64, i64::from(i));
                let (r, of) = if matches!(op, Op::AddIK { .. }) {
                    self.b.ins().sadd_overflow(x, k)
                } else {
                    self.b.ins().smul_overflow(x, k)
                };
                self.guard(of, pc, pre, false);
                self.def_i(d, r);
            }
            Op::DivIK { d, a, i } | Op::RemIK { d, a, i } => {
                // The compiler only emits these for a divisor that is neither 0 nor -1; a chunk
                // that says otherwise is left to the interpreter.
                let x = self.use_i(a);
                if i == 0 || i == -1 {
                    self.exit_now(pc, pre, true);
                    return false;
                }
                let k = self.iconst(I64, i64::from(i));
                let r = if matches!(op, Op::DivIK { .. }) {
                    self.b.ins().sdiv(x, k)
                } else {
                    self.b.ins().srem(x, k)
                };
                self.def_i(d, r);
            }
            Op::EqIK { d, a, i } | Op::NeIK { d, a, i } => {
                let x = self.use_i(a);
                let cc = if matches!(op, Op::EqIK { .. }) {
                    IntCC::Equal
                } else {
                    IntCC::NotEqual
                };
                let r = self.b.ins().icmp_imm_s(cc, x, i64::from(i));
                self.def_b(d, r);
            }
            Op::NegI { d, a } => {
                let x = self.use_i(a);
                let z = self.iconst(I64, 0);
                let (r, of) = self.b.ins().ssub_overflow(z, x);
                self.guard(of, pc, pre, false);
                self.def_i(d, r);
            }
            Op::LtI { d, a, b }
            | Op::LeI { d, a, b }
            | Op::EqI { d, a, b }
            | Op::NeI { d, a, b } => {
                let (x, y) = (self.use_i(a), self.use_i(b));
                let cc = match op {
                    Op::LtI { .. } => IntCC::SignedLessThan,
                    Op::LeI { .. } => IntCC::SignedLessThanOrEqual,
                    Op::EqI { .. } => IntCC::Equal,
                    _ => IntCC::NotEqual,
                };
                let r = self.b.ins().icmp(cc, x, y);
                self.def_b(d, r);
            }
            Op::AddF { d, a, b }
            | Op::SubF { d, a, b }
            | Op::MulF { d, a, b }
            | Op::DivF { d, a, b } => {
                let (x, y) = (self.use_f(a), self.use_f(b));
                // No fused multiply-add: each operation is its own instruction.
                let r = match op {
                    Op::AddF { .. } => self.b.ins().fadd(x, y),
                    Op::SubF { .. } => self.b.ins().fsub(x, y),
                    Op::MulF { .. } => self.b.ins().fmul(x, y),
                    _ => self.b.ins().fdiv(x, y),
                };
                self.def_f(d, r);
            }
            Op::NegF { d, a } => {
                let x = self.use_f(a);
                let r = self.b.ins().fneg(x);
                self.def_f(d, r);
            }
            Op::LtF { d, a, b }
            | Op::LeF { d, a, b }
            | Op::EqF { d, a, b }
            | Op::NeF { d, a, b } => {
                let (x, y) = (self.use_f(a), self.use_f(b));
                let cc = match op {
                    Op::LtF { .. } => FloatCC::LessThan,
                    Op::LeF { .. } => FloatCC::LessThanOrEqual,
                    Op::EqF { .. } => FloatCC::Equal,
                    _ => FloatCC::NotEqual,
                };
                let r = self.b.ins().fcmp(cc, x, y);
                self.def_b(d, r);
            }
            Op::Not { d, a } => {
                let x = self.use_b(a);
                let r = self.b.ins().bxor_imm_s(x, 1);
                self.def_b(d, r);
            }
            Op::Jmp { .. } => {
                let t = self.block(step.edges[0].0);
                self.b.ins().jump(t, &[]);
                return false;
            }
            Op::JmpIf { r, .. } => {
                let c = self.use_b(r);
                let (fall, taken) = (self.block(step.edges[0].0), self.block(step.edges[1].0));
                self.b.ins().brif(c, taken, &[], fall, &[]);
                return false;
            }
            Op::JmpIfNot { r, .. } => {
                let c = self.use_b(r);
                let (fall, taken) = (self.block(step.edges[0].0), self.block(step.edges[1].0));
                self.b.ins().brif(c, fall, &[], taken, &[]);
                return false;
            }
            Op::JmpNotLtI { a, b, .. }
            | Op::JmpNotLeI { a, b, .. }
            | Op::JmpNotEqI { a, b, .. }
            | Op::JmpNotNeI { a, b, .. } => {
                let (x, y) = (self.use_i(a), self.use_i(b));
                let cc = match op {
                    Op::JmpNotLtI { .. } => IntCC::SignedLessThan,
                    Op::JmpNotLeI { .. } => IntCC::SignedLessThanOrEqual,
                    Op::JmpNotEqI { .. } => IntCC::Equal,
                    _ => IntCC::NotEqual,
                };
                let c = self.b.ins().icmp(cc, x, y);
                let (fall, taken) = (self.block(step.edges[0].0), self.block(step.edges[1].0));
                self.b.ins().brif(c, fall, &[], taken, &[]);
                return false;
            }
            Op::JmpNotLtIK { a, k, .. }
            | Op::JmpNotLeIK { a, k, .. }
            | Op::JmpNotGtIK { a, k, .. }
            | Op::JmpNotGeIK { a, k, .. }
            | Op::JmpNotEqIK { a, k, .. }
            | Op::JmpNotNeIK { a, k, .. } => {
                let x = self.use_i(a);
                let cc = match op {
                    Op::JmpNotLtIK { .. } => IntCC::SignedLessThan,
                    Op::JmpNotLeIK { .. } => IntCC::SignedLessThanOrEqual,
                    Op::JmpNotGtIK { .. } => IntCC::SignedGreaterThan,
                    Op::JmpNotGeIK { .. } => IntCC::SignedGreaterThanOrEqual,
                    Op::JmpNotEqIK { .. } => IntCC::Equal,
                    _ => IntCC::NotEqual,
                };
                let c = self.b.ins().icmp_imm_s(cc, x, i64::from(k));
                let (fall, taken) = (self.block(step.edges[0].0), self.block(step.edges[1].0));
                self.b.ins().brif(c, fall, &[], taken, &[]);
                return false;
            }
            Op::Loop { .. } => {
                let (t, steps) = landing(&self.an.ops, pc, &op).expect("a back edge");
                self.charge(steps, pc, pre);
                let blk = self.block(t);
                self.b.ins().jump(blk, &[]);
                return false;
            }
            Op::ForRangeNext { i, end, .. } => {
                let (t, steps) = landing(&self.an.ops, pc, &op).expect("a back edge");
                let (x, e) = (self.use_i(i), self.use_i(end));
                // `x < e` held before the step (the loop only ran then), so this cannot wrap.
                let next = self.b.ins().iadd_imm_s(x, 1);
                let more = self.b.ins().icmp(IntCC::SignedLessThan, next, e);
                let edge = self.b.create_block();
                let done = self.b.create_block();
                self.b.ins().brif(more, edge, &[], done, &[]);
                self.b.switch_to_block(edge);
                // The budget is tested before `i` is committed: on an exit the old `i` is written
                // back and the interpreter runs the whole instruction again.
                self.charge(steps, pc, pre);
                self.def_i(i, next);
                let blk = self.block(t);
                self.b.ins().jump(blk, &[]);
                self.b.switch_to_block(done);
                self.def_i(i, next);
                let fall = self.block(pc + 1);
                self.b.ins().jump(fall, &[]);
                return false;
            }
            Op::ForRangeNextIncl { i, end, .. } => {
                let (t, steps) = landing(&self.an.ops, pc, &op).expect("a back edge");
                let (x, e) = (self.use_i(i), self.use_i(end));
                let more = self.b.ins().icmp(IntCC::NotEqual, x, e);
                let edge = self.b.create_block();
                let done = self.b.create_block();
                self.b.ins().brif(more, edge, &[], done, &[]);
                self.b.switch_to_block(edge);
                let next = self.b.ins().iadd_imm_s(x, 1);
                self.charge(steps, pc, pre);
                self.def_i(i, next);
                let blk = self.block(t);
                self.b.ins().jump(blk, &[]);
                self.b.switch_to_block(done);
                let fall = self.block(pc + 1);
                self.b.ins().jump(fall, &[]);
                return false;
            }
            Op::ForListNext { d, a } => {
                let idx = self.use_i(a + 1);
                let expected = self.an.infer_dst_kind(pc + 1, d);
                let budget = self.b.use_var(self.bv);
                // A scalar item of a list that is held and noted in the context is read from its
                // buffer, with no call. Anything else (the list is not the noted one, no budget,
                // an element of another kind) is the helper's, out of line.
                if let (Some(lay), Some(k @ (Kind::Int | Kind::Float | Kind::Bool))) =
                    (self.lay, expected)
                {
                    let slow = self.b.create_block();
                    self.mark_cold(slow);
                    let (body, end) = (self.block(pc + 2), self.block(pc + 1));
                    self.inline_list_next(&lay, (a, d, k), (idx, budget), slow, (body, end));
                    self.inline_ops += 1;
                    self.b.switch_to_block(slow);
                }
                let ctx = self.ctx;
                let ar = self.iconst(I32, i64::from(a));
                let d_ek =
                    self.iconst(I32, i64::from(d) | (expected.map_or(0, |k| k as i64) << 16));
                let base = self.b.use_var(self.basev);
                let st = self.helper(
                    self.sigs.for_list_b,
                    helpers::rt_for_list_next as *const () as usize,
                    &[ctx, ar, idx, d_ek, budget, base],
                );
                let is_item = self.b.ins().icmp_imm_s(IntCC::Equal, st, 2);
                let item_blk = self.b.create_block();
                let non_item = self.b.create_block();
                self.b.ins().brif(is_item, item_blk, &[], non_item, &[]);

                self.b.switch_to_block(item_blk);
                let nb = self.b.ins().iadd_imm_s(budget, -1);
                self.b.def_var(self.bv, nb);
                let next_idx = self.b.ins().iadd_imm_s(idx, 1);
                self.def_i(a + 1, next_idx);
                if let Some(k) = expected {
                    let bits = self.load_scratch(0);
                    self.def_payload(d, k, bits);
                }
                let body_blk = self.block(pc + 2);
                self.b.ins().jump(body_blk, &[]);

                self.b.switch_to_block(non_item);
                let is_end = self.b.ins().icmp_imm_s(IntCC::Equal, st, 1);
                let end_blk = self.block(pc + 1);
                let fail_blk = self.b.create_block();
                self.mark_cold(fail_blk);
                self.b.ins().brif(is_end, end_blk, &[], fail_blk, &[]);

                self.b.switch_to_block(fail_blk);
                let is_budget = self.b.ins().icmp_imm_s(IntCC::Equal, st, 3);
                let flush = self.flush_of(pre, pc);
                let budget_exit = self.exit_block(pc as u32, false, flush.clone(), EXIT);
                let deopt_exit = self.exit_block(pc as u32, true, flush, EXIT);
                self.b
                    .ins()
                    .brif(is_budget, budget_exit, &[], deopt_exit, &[]);
                return false;
            }
            Op::StrConcat { d, base, n } => {
                let flush_ptr = self.prepare_flush(
                    pre,
                    (usize::from(base)..usize::from(base) + usize::from(n)).map(|r| r as Reg),
                );
                self.store_budget();
                let ctx = self.ctx;
                let dr = self.iconst(I32, i64::from(d));
                let br = self.iconst(I32, i64::from(base));
                let nv = self.iconst(I32, i64::from(n));
                let base = self.b.use_var(self.basev);
                let st = self.helper(
                    self.sigs.str_concat_b,
                    helpers::rt_str_concat as *const () as usize,
                    &[ctx, dr, br, nv, flush_ptr, base],
                );
                self.load_budget();
                let is_ok = self.b.ins().icmp_imm_s(IntCC::Equal, st, 1);
                let cont = self.b.create_block();
                let fail = self.b.create_block();
                self.mark_cold(fail);
                self.b.ins().brif(is_ok, cont, &[], fail, &[]);

                self.b.switch_to_block(fail);
                let is_budget = self.b.ins().icmp_imm_s(IntCC::Equal, st, 2);
                let flush_exit = self.flush_of(pre, pc);
                let budget_exit = self.exit_block(pc as u32, false, flush_exit.clone(), EXIT);
                let deopt_exit = self.exit_block(pc as u32, true, flush_exit, EXIT);
                self.b
                    .ins()
                    .brif(is_budget, budget_exit, &[], deopt_exit, &[]);

                self.b.switch_to_block(cont);
            }
            Op::NewStruct { d, site } => {
                let regs = match self.an.chunk.sites.get(usize::from(site)) {
                    Some(Site::Struct(_, regs)) => regs.to_vec(),
                    _ => unreachable!("the analysis checked the site"),
                };
                let flush_ptr = self.prepare_flush(pre, regs);
                let ctx = self.ctx;
                let dr = self.iconst(I32, i64::from(d));
                let sv = self.iconst(I32, i64::from(site));
                let cp = self.chunk_ptr();
                let ok = self.helper(
                    self.sigs.new_agg,
                    helpers::rt_new_struct as *const () as usize,
                    &[ctx, dr, sv, flush_ptr, cp],
                );
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                self.guard(bad, pc, pre, true);
            }
            Op::NewObject { d, site } | Op::NewSomeObj { d, site } => {
                let some = matches!(op, Op::NewSomeObj { .. });
                let regs = match self.an.chunk.sites.get(usize::from(site)) {
                    Some(site) => match site.untake().0 {
                        Site::Object(_, regs) => regs.to_vec(),
                        _ => unreachable!("the analysis checked the site"),
                    },
                    None => unreachable!("the analysis checked the site"),
                };
                let flush_ptr = self.prepare_flush(pre, regs);
                let ctx = self.ctx;
                let pcv = self.iconst(I32, pc as i64);
                let cp = self.chunk_ptr();
                let base = self.b.use_var(self.basev);
                let ds = self.iconst(I32, i64::from(d) | (i64::from(site) << 16));
                let ok = self.helper(
                    self.sigs.new_obj,
                    if some {
                        helpers::rt_new_some_obj as *const () as usize
                    } else {
                        helpers::rt_new_object as *const () as usize
                    },
                    &[ctx, ds, pcv, flush_ptr, cp, base],
                );
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                self.guard(bad, pc, pre, true);
            }
            Op::NewVariant { d, site } => {
                let regs = match self.an.chunk.sites.get(usize::from(site)) {
                    Some(Site::Variant(_, _, regs)) => regs.to_vec(),
                    _ => unreachable!("the analysis checked the site"),
                };
                let flush_ptr = self.prepare_flush(pre, regs);
                let ctx = self.ctx;
                let dr = self.iconst(I32, i64::from(d));
                let sv = self.iconst(I32, i64::from(site));
                let cp = self.chunk_ptr();
                let base = self.b.use_var(self.basev);
                let ok = self.helper(
                    self.sigs.new_variant_b,
                    helpers::rt_new_variant as *const () as usize,
                    &[ctx, dr, sv, flush_ptr, cp, base],
                );
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                self.guard(bad, pc, pre, true);
            }
            Op::NewTuple { d, site } | Op::NewList { d, site } => {
                let regs = match self.an.chunk.sites.get(usize::from(site)) {
                    Some(Site::Regs(regs)) => regs.to_vec(),
                    _ => unreachable!("the analysis checked the site"),
                };
                let flush_ptr = self.prepare_flush(pre, regs);
                let ctx = self.ctx;
                let dr = self.iconst(I32, i64::from(d));
                let sv = self.iconst(I32, i64::from(site));
                let func = if matches!(op, Op::NewTuple { .. }) {
                    helpers::rt_new_tuple as *const () as usize
                } else {
                    helpers::rt_new_list as *const () as usize
                };
                let cp = self.chunk_ptr();
                let ok = self.helper(self.sigs.new_agg, func, &[ctx, dr, sv, flush_ptr, cp]);
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
                self.guard(bad, pc, pre, true);
            }
            Op::TestVariant { r, v } => {
                let ctx = self.ctx;
                let rr = self.iconst(I32, i64::from(r));
                let vv = self.iconst(I32, i64::from(v));
                let base = self.b.use_var(self.basev);
                let res = self.helper(
                    self.sigs.load_b,
                    helpers::rt_test_variant as *const () as usize,
                    &[ctx, rr, vv, base],
                );
                let bad = self.b.ins().icmp_imm_s(IntCC::Equal, res, 0);
                self.guard(bad, pc, pre, true);
                let hit = self.b.ins().icmp_imm_s(IntCC::Equal, res, 2);
                let (fail_blk, ok_blk) = (self.block(step.edges[0].0), self.block(step.edges[1].0));
                self.b.ins().brif(hit, ok_blk, &[], fail_blk, &[]);
                return false;
            }
            Op::TestInt { r, k } => {
                let x = self.use_i(r);
                let hit = self.b.ins().icmp_imm_s(IntCC::Equal, x, i64::from(k));
                let (fail_blk, ok_blk) = (self.block(step.edges[0].0), self.block(step.edges[1].0));
                self.b.ins().brif(hit, ok_blk, &[], fail_blk, &[]);
                return false;
            }
            Op::TestLit { r, site } => {
                enum Plan {
                    Int(i64),
                    Bool(bool),
                    Unit,
                    Mem,
                }
                let plan = match self.an.chunk.sites.get(usize::from(site)) {
                    Some(Site::Lit(Lit::Int(k))) => Plan::Int(*k),
                    Some(Site::Lit(Lit::Bool(b))) => Plan::Bool(*b),
                    Some(Site::Lit(Lit::Unit)) => Plan::Unit,
                    Some(Site::Lit(Lit::Str(_) | Lit::U64(_) | Lit::Char(_))) => Plan::Mem,
                    _ => unreachable!("the analysis checked the site"),
                };
                let (fail_blk, ok_blk) = (self.block(step.edges[0].0), self.block(step.edges[1].0));
                match plan {
                    Plan::Int(k) => {
                        let x = self.use_i(r);
                        let hit = self.b.ins().icmp_imm_s(IntCC::Equal, x, k);
                        self.b.ins().brif(hit, ok_blk, &[], fail_blk, &[]);
                    }
                    Plan::Bool(b) => {
                        let x = self.use_b(r);
                        let hit = self.b.ins().icmp_imm_s(IntCC::Equal, x, i64::from(b));
                        self.b.ins().brif(hit, ok_blk, &[], fail_blk, &[]);
                    }
                    Plan::Unit => {
                        self.b.ins().jump(ok_blk, &[]);
                    }
                    Plan::Mem => {
                        let ctx = self.ctx;
                        let rr = self.iconst(I32, i64::from(r));
                        let sv = self.iconst(I32, i64::from(site));
                        let cp = self.chunk_ptr();
                        let res = self.helper(
                            self.sigs.load_chunk,
                            helpers::rt_test_lit as *const () as usize,
                            &[ctx, rr, sv, cp],
                        );
                        let bad = self.b.ins().icmp_imm_s(IntCC::Equal, res, 0);
                        self.guard(bad, pc, pre, true);
                        let hit = self.b.ins().icmp_imm_s(IntCC::Equal, res, 2);
                        self.b.ins().brif(hit, ok_blk, &[], fail_blk, &[]);
                    }
                }
                return false;
            }
            Op::TestRange { r, site } => {
                enum Plan {
                    Int(Option<i64>, Option<i64>, bool),
                    Mem,
                }
                let plan = match self.an.chunk.sites.get(usize::from(site)) {
                    Some(Site::Range { lo, hi, inclusive })
                        if (lo.is_some() || hi.is_some())
                            && lo.as_ref().is_none_or(|l| matches!(l, Lit::Int(_)))
                            && hi.as_ref().is_none_or(|l| matches!(l, Lit::Int(_))) =>
                    {
                        let lo_v = match lo {
                            Some(Lit::Int(x)) => Some(*x),
                            _ => None,
                        };
                        let hi_v = match hi {
                            Some(Lit::Int(x)) => Some(*x),
                            _ => None,
                        };
                        Plan::Int(lo_v, hi_v, *inclusive)
                    }
                    Some(Site::Range { .. }) => Plan::Mem,
                    _ => unreachable!("the analysis checked the site"),
                };
                let (fail_blk, ok_blk) = (self.block(step.edges[0].0), self.block(step.edges[1].0));
                match plan {
                    Plan::Int(lo, hi, inclusive) => {
                        let x = self.use_i(r);
                        let above = lo.map(|v| {
                            self.b
                                .ins()
                                .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, x, v)
                        });
                        let below = hi.map(|v| {
                            let cc = if inclusive {
                                IntCC::SignedLessThanOrEqual
                            } else {
                                IntCC::SignedLessThan
                            };
                            self.b.ins().icmp_imm_s(cc, x, v)
                        });
                        let hit = match (above, below) {
                            (Some(a), Some(b)) => self.b.ins().band(a, b),
                            (Some(a), None) => a,
                            (None, Some(b)) => b,
                            (None, None) => unreachable!("at least one range bound present"),
                        };
                        self.b.ins().brif(hit, ok_blk, &[], fail_blk, &[]);
                    }
                    Plan::Mem => {
                        let ctx = self.ctx;
                        let rr = self.iconst(I32, i64::from(r));
                        let sv = self.iconst(I32, i64::from(site));
                        let cp = self.chunk_ptr();
                        let res = self.helper(
                            self.sigs.load_chunk,
                            helpers::rt_test_range as *const () as usize,
                            &[ctx, rr, sv, cp],
                        );
                        let bad = self.b.ins().icmp_imm_s(IntCC::Equal, res, 0);
                        self.guard(bad, pc, pre, true);
                        let hit = self.b.ins().icmp_imm_s(IntCC::Equal, res, 2);
                        self.b.ins().brif(hit, ok_blk, &[], fail_blk, &[]);
                    }
                }
                return false;
            }
            Op::Binary { d, a, b } => {
                if self.an.binary_concat_op(pc) {
                    self.store_budget();
                    let ctx = self.ctx;
                    let dr = self.iconst(I32, i64::from(d));
                    let ar = self.iconst(I32, i64::from(a));
                    let br = self.iconst(I32, i64::from(b));
                    let st = self.helper(
                        self.sigs.get_global,
                        helpers::rt_str_concat2 as *const () as usize,
                        &[ctx, dr, ar, br],
                    );
                    self.load_budget();
                    let is_ok = self.b.ins().icmp_imm_s(IntCC::Equal, st, 1);
                    let cont = self.b.create_block();
                    let fail = self.b.create_block();
                    self.mark_cold(fail);
                    self.b.ins().brif(is_ok, cont, &[], fail, &[]);

                    self.b.switch_to_block(fail);
                    let is_budget = self.b.ins().icmp_imm_s(IntCC::Equal, st, 2);
                    let flush_exit = self.flush_of(pre, pc);
                    let budget_exit = self.exit_block(pc as u32, false, flush_exit.clone(), EXIT);
                    let deopt_exit = self.exit_block(pc as u32, true, flush_exit, EXIT);
                    self.b
                        .ins()
                        .brif(is_budget, budget_exit, &[], deopt_exit, &[]);

                    self.b.switch_to_block(cont);
                    let next = self.block(pc + 2);
                    self.b.ins().jump(next, &[]);
                    return false;
                }
                let (cmp, operand) = self
                    .an
                    .binary_cmp_op(pc)
                    .expect("Binary op checked by analysis");
                match operand {
                    Operand::Bool => {
                        let (x, y) = (self.use_b(a), self.use_b(b));
                        let cc = match cmp {
                            CmpOp::Eq => IntCC::Equal,
                            CmpOp::Ne => IntCC::NotEqual,
                            CmpOp::Lt => IntCC::UnsignedLessThan,
                            CmpOp::Le => IntCC::UnsignedLessThanOrEqual,
                            CmpOp::Gt => IntCC::UnsignedGreaterThan,
                            CmpOp::Ge => IntCC::UnsignedGreaterThanOrEqual,
                        };
                        let r = self.b.ins().icmp(cc, x, y);
                        self.def_b(d, r);
                    }
                    Operand::Unit => {
                        let v = matches!(cmp, CmpOp::Eq | CmpOp::Le | CmpOp::Ge);
                        let r = self.iconst(I8, i64::from(v));
                        self.def_b(d, r);
                    }
                    Operand::Str => {
                        let op_code = match cmp {
                            CmpOp::Eq => 0,
                            CmpOp::Ne => 1,
                            CmpOp::Lt => 2,
                            CmpOp::Le => 3,
                            CmpOp::Gt => 4,
                            CmpOp::Ge => 5,
                        };
                        let ctx = self.ctx;
                        let ar = self.iconst(I32, i64::from(a));
                        let br = self.iconst(I32, i64::from(b));
                        let cc = self.iconst(I32, op_code);
                        let res = self.helper(
                            self.sigs.get_global,
                            helpers::rt_str_cmp as *const () as usize,
                            &[ctx, ar, br, cc],
                        );
                        let bad = self.b.ins().icmp_imm_s(IntCC::Equal, res, 0);
                        self.guard(bad, pc, pre, true);
                        let bval = self.b.ins().icmp_imm_s(IntCC::Equal, res, 2);
                        self.def_b(d, bval);
                    }
                    _ => unreachable!("unsupported Binary operand"),
                }
                let next = self.block(pc + 2);
                self.b.ins().jump(next, &[]);
                return false;
            }
            Op::Call { d, base, site } => {
                let Some(Site::Call(f)) = self.an.chunk.sites.get(usize::from(site)) else {
                    unreachable!("the analysis checked the site")
                };
                self.call(pc, pre, d, base, f.0);
            }
            Op::Return { s } | Op::ReturnCopy { s } => {
                let copy = matches!(op, Op::ReturnCopy { .. });
                if let Some(rk) = self.fast_ret {
                    let fast_blk = self.b.create_block();
                    let regular = self.b.create_block();
                    let entry = self.entryv;
                    let is_fast =
                        self.b
                            .ins()
                            .icmp_imm_s(IntCC::Equal, entry, i64::from(FAST_ENTRY));
                    self.b.ins().brif(is_fast, fast_blk, &[], regular, &[]);
                    self.b.switch_to_block(fast_blk);
                    self.fast_return(pc, pre, Some(s), rk);
                    self.b.switch_to_block(regular);
                }
                self.flush_r0_before_return(pre);
                self.store_budget();
                let ctx = self.ctx;
                let st = if let Some(k) = pre
                    .get(s)
                    .kind()
                    .or_else(|| step.loads.iter().find(|l| l.0 == s).map(|l| l.1))
                {
                    let payload = self.payload(s, k);
                    let kind = self.iconst(I32, k as i64);
                    self.helper(
                        self.sigs.ret,
                        helpers::rt_return as *const () as usize,
                        &[ctx, kind, payload],
                    )
                } else {
                    let r = self.iconst(I32, i64::from(s));
                    let c = self.iconst(I32, i64::from(copy));
                    self.helper(
                        self.sigs.ret_mem,
                        helpers::rt_return_mem as *const () as usize,
                        &[ctx, r, c],
                    )
                };
                self.b.ins().return_(&[st]);
                return false;
            }
            Op::ReturnUnit => {
                if let Some(rk) = self.fast_ret {
                    let fast_blk = self.b.create_block();
                    let regular = self.b.create_block();
                    let entry = self.entryv;
                    let is_fast =
                        self.b
                            .ins()
                            .icmp_imm_s(IntCC::Equal, entry, i64::from(FAST_ENTRY));
                    self.b.ins().brif(is_fast, fast_blk, &[], regular, &[]);
                    self.b.switch_to_block(fast_blk);
                    self.fast_return(pc, pre, None, rk);
                    self.b.switch_to_block(regular);
                }
                self.flush_r0_before_return(pre);
                self.store_budget();
                let ctx = self.ctx;
                let kind = self.iconst(I32, Kind::Unit as i64);
                let zero = self.iconst(I64, 0);
                let st = self.helper(
                    self.sigs.ret,
                    helpers::rt_return as *const () as usize,
                    &[ctx, kind, zero],
                );
                self.b.ins().return_(&[st]);
                return false;
            }
            _ => unreachable!("the analysis made {op:?} an exit"),
        }
        true
    }

    /// The inline attempt of `Unpack` and `UnpackMove` (`inline.rs`), with its slow path opened;
    /// the caller emits the helper and closes it.
    fn unpack_fast(
        &mut self,
        (s, i, d): (Reg, u16, Reg),
        expected: Option<Kind>,
    ) -> Option<inline::Fork> {
        let (lay, h) = self.part_layout(expected)?;
        let fork = self.fork();
        let bits = self.unpack_inline((&lay, &h), (s, i, d), expected, fork.slow);
        if let (Some(k), Some(bits)) = (expected, bits) {
            self.def_payload(d, k, bits);
        }
        self.open_slow(&fork);
        Some(fork)
    }

    /// The helper's `ListSetAt`: also the slow path of the inline one.
    fn list_set_slow(&mut self, pc: usize, pre: &State, step: &Step, (l, i, v): (Reg, Reg, Reg)) {
        self.store_budget();
        let idx = self.use_i(i);
        let ctx = self.ctx;
        let lr = self.iconst(I32, i64::from(l));
        let pcv = self.iconst(I32, pc as i64);
        let v_kind = pre
            .get(v)
            .kind()
            .or_else(|| step.loads.iter().find(|x| x.0 == v).map(|x| x.1));
        let ok = if let Some(k) = v_kind {
            let bits = self.payload(v, k);
            let kv = self.iconst(I32, k as i64);
            self.helper(
                self.sigs.list_set,
                helpers::rt_list_set_at as *const () as usize,
                &[ctx, lr, idx, kv, bits, pcv],
            )
        } else {
            let vr = self.iconst(I32, i64::from(v));
            self.helper(
                self.sigs.list_set_mem,
                helpers::rt_list_set_at_mem as *const () as usize,
                &[ctx, lr, idx, vr, pcv],
            )
        };
        self.load_budget();
        let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
        self.guard(bad, pc, pre, true);
    }

    /// The helper's `ListPush` and `ListPushMove`: also the slow path of the inline one.
    fn list_push_slow(&mut self, pc: usize, pre: &State, op: Op, (l, v): (Reg, Reg)) {
        let ctx = self.ctx;
        let lr = self.iconst(I32, i64::from(l));
        let ok = if let Some(k) = pre.get(v).kind() {
            let bits = self.payload(v, k);
            let kv = self.iconst(I32, k as i64);
            let base = self.b.use_var(self.basev);
            self.helper(
                self.sigs.list_push_b,
                helpers::rt_list_push as *const () as usize,
                &[ctx, lr, kv, bits, base],
            )
        } else {
            let vr = self.iconst(I32, i64::from(v));
            let func = if matches!(op, Op::ListPushMove { .. }) {
                helpers::rt_list_push_move_mem as *const () as usize
            } else {
                helpers::rt_list_push_mem as *const () as usize
            };
            self.helper(self.sigs.load, func, &[ctx, lr, vr])
        };
        let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
        self.guard(bad, pc, pre, true);
    }

    /// Flushes dirty scalar `r0` to `fiber.regs[base + 0]` before returning when the chunk may
    /// write back `r0` to its caller (`mut self` or mutable first parameter).
    fn flush_r0_before_return(&mut self, pre: &State) {
        if mutates_r0(self.an.chunk) && self.an.nregs > 0 {
            let s0 = pre.get(0);
            if let Some(k0) = s0.kind()
                && s0.dirty()
            {
                let ctx = self.ctx;
                let payload0 = self.payload(0, k0);
                let kind0 = self.iconst(I32, k0 as i64);
                let _ = self.helper(
                    self.sigs.ret,
                    helpers::rt_flush_r0 as *const () as usize,
                    &[ctx, kind0, payload0],
                );
            }
        }
    }

    /// Loads register `r` of kind `k` from the frame, and leaves native code at `pc` when the tag
    /// is another.
    fn load(&mut self, pc: usize, pre: &State, r: Reg, k: Kind) {
        if let Some(lay) = self.lay {
            // The tag test and the payload load, with no call: a mismatch leaves native code
            // as the helper's answer 0 does.
            let at = self.reg_addr(&lay, r);
            let tag = self.b.ins().load(I8, MemFlagsData::trusted(), at, 0);
            let bad = self.b.ins().icmp_imm_s(
                IntCC::NotEqual,
                tag,
                i64::from(Self::tag_of_kind(&lay, k)),
            );
            self.guard(bad, pc, pre, true);
            match k {
                Kind::Int => {
                    let v = self
                        .b
                        .ins()
                        .load(I64, MemFlagsData::trusted(), at, lay.word);
                    self.def_i(r, v);
                }
                Kind::Float => {
                    let v = self
                        .b
                        .ins()
                        .load(F64, MemFlagsData::trusted(), at, lay.word);
                    self.def_f(r, v);
                }
                Kind::Bool => {
                    let v = self.b.ins().load(I8, MemFlagsData::trusted(), at, lay.byte);
                    self.def_b(r, v);
                }
                Kind::Unit => {}
            }
            return;
        }
        let ctx = self.ctx;
        let reg = self.iconst(I32, i64::from(r));
        let kind = self.iconst(I32, k as i64);
        let ok = self.helper(
            self.sigs.load,
            helpers::rt_load as *const () as usize,
            &[ctx, reg, kind],
        );
        let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
        self.guard(bad, pc, pre, true);
        let v = self.load_scratch(0);
        self.def_payload(r, k, v);
    }

    /// A drop of register `r`: free when native code holds it, or releases frame memory and syncs
    /// budget/hooks when it is in memory.
    fn drop_regs(&mut self, pc: usize, pre: &State, r: Reg) {
        if pre.get(r).kind().is_some() {
            return;
        }
        // A plain scalar, or a reference that is not the last, is let go inline.
        let fork = self.value_layout().map(|(lay, h)| {
            let fork = self.fork();
            let frame = self.frame_addr(&lay);
            let at = self.reg_in(&lay, frame, r);
            self.drop_inline((&lay, &h), at, fork.slow);
            self.open_slow(&fork);
            fork
        });
        self.store_budget();
        let ctx = self.ctx;
        let reg = self.iconst(I32, i64::from(r));
        let pcv = self.iconst(I32, pc as i64);
        let base = self.b.use_var(self.basev);
        let ok = self.helper(
            self.sigs.load_b,
            helpers::rt_drop_release as *const () as usize,
            &[ctx, reg, pcv, base],
        );
        self.load_budget();
        let bad = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 0);
        self.guard(bad, pc, pre, true);
        if let Some(fork) = fork {
            self.close_slow(&fork);
        }
    }

    /// The statement-end check for panics of `Drop` hooks: native code cannot make one, so only
    /// when some were pending at entry is a helper called, and then it may fail.
    fn check_hooks(&mut self, pc: usize, pre: &State, step: &Step) {
        let pending = self
            .b
            .ins()
            .load(I64, MemFlagsData::trusted(), self.ctx, self.off_hooks);
        let slow = self.b.create_block();
        self.mark_cold(slow);
        let cont = self.b.create_block();
        self.b.ins().brif(pending, slow, &[], cont, &[]);
        self.b.switch_to_block(slow);
        self.store_budget();
        let ctx = self.ctx;
        let st = self.helper(
            self.sigs.hooks,
            helpers::rt_check_hooks as *const () as usize,
            &[ctx],
        );
        self.load_budget();
        let failed = self.b.ins().icmp_imm_s(IntCC::NotEqual, st, 0);
        // The instruction finished and failed: the frame goes on past it.
        let post = step.edges.first().map_or(pre, |e| &e.1);
        // Every dirty register is written back, live at `pc + 1` or not: the landing pad of this
        // instruction may read one that the normal path overwrites before reading it.
        let flush: Vec<(Reg, Kind)> = (0..self.an.nregs)
            .filter_map(|r| {
                let s = post.get(r as Reg);
                s.kind().filter(|_| s.dirty()).map(|k| (r as Reg, k))
            })
            .collect();
        let throw = self.exit_block((pc + 1) as u32, false, flush, THROW);
        self.b.ins().brif(failed, throw, &[], cont, &[]);
        self.b.switch_to_block(cont);
    }

    /// Stores dirty scalar registers from `regs` into `NativeCtx::scratch` and returns a pointer
    /// to a boxed [`FlushDesc`] (or `0` when no register needed flushing).
    fn prepare_flush(&mut self, pre: &State, regs: impl IntoIterator<Item = Reg>) -> Value {
        let mut flush = Vec::new();
        for r in regs {
            let s = pre.get(r);
            if let Some(k) = s.kind()
                && s.dirty()
                && !flush.iter().any(|&(x, _)| x == r)
            {
                flush.push((r, k));
            }
        }
        if flush.is_empty() {
            return self.iconst(I64, 0);
        }
        for (i, &(r, k)) in flush.iter().enumerate() {
            let v = self.payload(r, k);
            self.store_scratch(i, v);
        }
        let desc = Box::new(FlushDesc {
            flush: flush.into_boxed_slice(),
        });
        let ptr = std::ptr::from_ref::<FlushDesc>(&*desc) as usize as i64;
        self.flushes.push(desc);
        self.iconst(I64, ptr)
    }

    /// `Return` in a function entered through its scalar entry: the result (`s`, or `()` when
    /// `None`) goes to the context's first scratch slot, and the frame is popped by a helper
    /// that writes nothing to the register file. A result that is not of the kind the entry
    /// promised (it never is, for checked code) leaves at the return, to be made by the
    /// interpreter. Ends the current block.
    fn fast_return(&mut self, pc: usize, pre: &State, s: Option<Reg>, rk: Kind) {
        match s {
            Some(s) => match pre.get(s).kind() {
                Some(k) if k == rk => {
                    let v = self.payload(s, k);
                    self.store_scratch(0, v);
                }
                Some(_) => {
                    self.exit_now(pc, pre, true);
                    return;
                }
                None => {
                    // In memory: tag-tested, like every value that enters native code.
                    self.load(pc, pre, s, rk);
                    let v = self.payload(s, rk);
                    self.store_scratch(0, v);
                }
            },
            None if rk != Kind::Unit => {
                self.exit_now(pc, pre, true);
                return;
            }
            None => {}
        }
        self.store_budget();
        let ctx = self.ctx;
        // The frame is a record (nothing looked at the frames since the call): drop it. When it
        // was made into a real frame, the helper pops that.
        let top = self
            .b
            .ins()
            .load(I64, MemFlagsData::trusted(), ctx, self.off_rec_top);
        let buf = self
            .b
            .ins()
            .load(I64, MemFlagsData::trusted(), ctx, self.off_rec_buf);
        let recorded = self.b.create_block();
        let real = self.b.create_block();
        self.mark_cold(real);
        let has = self.b.ins().icmp(IntCC::NotEqual, top, buf);
        self.b.ins().brif(has, recorded, &[], real, &[]);
        self.b.switch_to_block(recorded);
        let below = self.b.ins().iadd_imm_s(top, -i64::from(REC_SIZE));
        self.b
            .ins()
            .store(MemFlagsData::trusted(), below, ctx, self.off_rec_top);
        let done = self.iconst(I32, i64::from(RETURNED));
        self.b.ins().return_(&[done]);
        self.b.switch_to_block(real);
        let st = self.helper(
            self.sigs.pop,
            helpers::rt_pop_fast as *const () as usize,
            &[ctx],
        );
        self.b.ins().return_(&[st]);
    }

    /// The push of a call through the scalar entry: when the site's cached entry is current and
    /// the record buffer, the callee's window and the budget have room, writes the native frame
    /// record (what `rt_push` does in Rust), charges the call, and gives the address of the
    /// callee's machine function; anything else is `rt_push`'s to decide (it returns 0 when the
    /// call is not to be made this way, 1 when it panicked).
    ///
    /// With `direct` (a function that calls itself) the entry is a constant of the site, so
    /// there is no cache to read and no stamp to compare: the same checks of room and budget, and
    /// the same record, and then the call of the function by itself, whose status goes to
    /// `direct.post`. Only the other way (`rt_push`) gives an address.
    fn push_record(
        &mut self,
        desc_ptr: i64,
        cache_ptr: i64,
        desc_base: i64,
        direct: Option<Direct<'_>>,
    ) -> (Value, Value, Value) {
        use super::FastSlot;
        let ctx = self.ctx;
        let slow = self.b.create_block();
        self.mark_cold(slow);
        let join = self.b.create_block();
        // The entry's address (or 0 or 1), the callee's window base and the budget it starts with.
        for _ in 0..3 {
            self.b.append_block_param(join, I64);
        }
        let cache = self.iconst(I64, cache_ptr);
        let flags = MemFlagsData::trusted();
        if direct.is_none() {
            // The entry belongs to the program and the table that this activation was made for.
            let stamp = self.b.ins().load(
                I64,
                flags,
                cache,
                std::mem::offset_of!(FastSlot, stamp) as i32,
            );
            let current = self.b.ins().load(I64, flags, ctx, self.off_stamp);
            let next = self.b.create_block();
            let stale = self.b.ins().icmp(IntCC::NotEqual, stamp, current);
            self.b.ins().brif(stale, slow, &[], next, &[]);
            self.b.switch_to_block(next);
        }
        // Room in the record buffer (and under the depth limit).
        let top = self.b.ins().load(I64, flags, ctx, self.off_rec_top);
        let limit = self.b.ins().load(I64, flags, ctx, self.off_rec_limit);
        let full = self
            .b
            .ins()
            .icmp(IntCC::UnsignedGreaterThanOrEqual, top, limit);
        let next = self.b.create_block();
        self.b.ins().brif(full, slow, &[], next, &[]);
        self.b.switch_to_block(next);
        // The callee's window is in the register file.
        let base = self.b.use_var(self.basev);
        let new_base = self.b.ins().iadd_imm_s(base, desc_base);
        let need = match &direct {
            Some(d) => self.b.ins().iadd_imm_s(new_base, d.sc.nregs),
            None => {
                let nregs = self.b.ins().load(
                    I32,
                    flags,
                    cache,
                    std::mem::offset_of!(FastSlot, nregs) as i32,
                );
                let nregs = self.b.ins().uextend(I64, nregs);
                self.b.ins().iadd(new_base, nregs)
            }
        };
        let have = self.b.ins().load(I64, flags, ctx, self.off_regs_len);
        let short = self.b.ins().icmp(IntCC::UnsignedGreaterThan, need, have);
        let next = self.b.create_block();
        self.b.ins().brif(short, slow, &[], next, &[]);
        self.b.switch_to_block(next);
        // The charge: the budget must pay for the call and the callee's first step.
        let left = self.b.use_var(self.bv);
        let after = match &direct {
            Some(d) => self.b.ins().iadd_imm_s(left, -d.sc.steps),
            None => {
                let steps = self.b.ins().load(
                    I64,
                    flags,
                    cache,
                    std::mem::offset_of!(FastSlot, steps) as i32,
                );
                self.b.ins().isub(left, steps)
            }
        };
        let broke = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, after, 0);
        let next = self.b.create_block();
        self.b.ins().brif(broke, slow, &[], next, &[]);
        self.b.switch_to_block(next);
        // The record.
        let func = match &direct {
            Some(_) => None,
            None => Some(self.b.ins().load(
                I64,
                flags,
                cache,
                std::mem::offset_of!(FastSlot, func) as i32,
            )),
        };
        let dp = self.iconst(I64, desc_ptr);
        self.b
            .ins()
            .store(flags, dp, top, std::mem::offset_of!(NativeRec, desc) as i32);
        self.b.ins().store(
            flags,
            new_base,
            top,
            std::mem::offset_of!(NativeRec, base) as i32,
        );
        let above = self.b.ins().iadd_imm_s(top, i64::from(REC_SIZE));
        self.b.ins().store(flags, above, ctx, self.off_rec_top);
        // The callee starts from the charged counter.
        self.b.ins().store(flags, after, ctx, self.off_budget);
        #[cfg(feature = "native-test-env")]
        {
            let off = std::mem::offset_of!(NativeCtx, fast_calls) as i32;
            let n = self.b.ins().load(I64, flags, ctx, off);
            let n = self.b.ins().iadd_imm_s(n, 1);
            self.b.ins().store(flags, n, ctx, off);
        }
        match (direct, func) {
            (Some(d), _) => {
                #[cfg(feature = "native-test-env")]
                {
                    let off = std::mem::offset_of!(NativeCtx, self_calls) as i32;
                    let n = self.b.ins().load(I64, flags, ctx, off);
                    let n = self.b.ins().iadd_imm_s(n, 1);
                    self.b.ins().store(flags, n, ctx, off);
                }
                let entry = self.iconst(I32, i64::from(FAST_ENTRY));
                let a = entry_args(d.args, d.arity, new_base, after);
                let inst = self.b.ins().call(d.func, &[ctx, entry, a[0], a[1], a[2]]);
                let st = self.b.inst_results(inst)[0];
                self.b.ins().jump(d.post, &[st.into()]);
            }
            (None, Some(func)) => {
                self.b
                    .ins()
                    .jump(join, &[func.into(), new_base.into(), after.into()]);
            }
            (None, None) => unreachable!("a push through the table has the entry's address"),
        }
        // Everything else: the helper.
        self.b.switch_to_block(slow);
        self.store_budget();
        let dp = self.iconst(I64, desc_ptr);
        let fp = self.helper(
            self.sigs.push,
            helpers::rt_push as *const () as usize,
            &[ctx, dp],
        );
        // As the helper made it: the window is the caller's base and the call's offset, and the
        // budget is what it left in the context.
        let base = self.b.use_var(self.basev);
        let new_base = self.b.ins().iadd_imm_s(base, desc_base);
        let left = self.b.ins().load(I64, flags, ctx, self.off_budget);
        self.b
            .ins()
            .jump(join, &[fp.into(), new_base.into(), left.into()]);
        self.b.switch_to_block(join);
        let p = self.b.block_params(join);
        (p[0], p[1], p[2])
    }

    fn call(&mut self, pc: usize, pre: &State, d: Reg, base: Reg, f: u32) {
        let fsig = self.an.sigs.get(f as usize).copied();
        // The kind the result is expected to have (the analysis defined `d` with it), and whether
        // anything reads it.
        let kret = fsig.and_then(|s| s.ret);
        let mut_r0 = fsig.is_some_and(|s| s.mut_r0);
        let arity = fsig.map_or(0, |s| usize::from(s.arity));
        let ret_kind = self.an.call_ret_kind(pc, d, f);
        // A call through the scalar entry needs every argument in a variable, and must not
        // write back `r0` on return (`mut self` / mutable first parameter callers read
        // `fiber.regs[callee_base + 0]`).
        let fast = if mut_r0 {
            None
        } else {
            kret.and_then(|rk| {
                if arity > MAX_FAST_PARAMS || usize::from(base) + arity > self.an.nregs {
                    return None;
                }
                let mut args = Vec::new();
                for i in 0..arity {
                    let r = base + i as Reg;
                    args.push((r, pre.get(r).kind()?));
                }
                let kinds: Vec<Kind> = args.iter().map(|a| a.1).collect();
                Some((fast_sig(&kinds, rk), args))
            })
        };
        if fast.is_some() {
            self.worth.scalar_ops += self.weights[pc];
        } else {
            self.worth.helper_calls += 2 * self.weights[pc];
        }
        // What the callee reads: the dirty registers from `base` up.
        let mut flush = Vec::new();
        for r in usize::from(base)..self.an.nregs {
            let s = pre.get(r as Reg);
            if let Some(k) = s.kind()
                && s.dirty()
            {
                flush.push((r as Reg, k));
            }
        }
        // Every dirty register below the window, from the state before the call: the landing pad of
        // the call may read one that the normal path redefines before reading it (a `defer`).
        let after: Vec<(Reg, Kind)> = (0..usize::from(base).min(self.an.nregs))
            .filter_map(|r| {
                let s = pre.get(r as Reg);
                s.kind().filter(|_| s.dirty()).map(|k| (r as Reg, k))
            })
            .collect();
        let desc = Box::new(CallDesc {
            pc: pc as u32,
            f,
            d,
            base,
            ret_kind: ret_kind.map_or(0, |k| k as u8),
            flush: flush.clone().into_boxed_slice(),
            cache: std::cell::Cell::new(super::FastSlot::default()),
            sig: fast.as_ref().map_or(0, |f| f.0),
        });
        let desc_ptr = std::ptr::from_ref::<CallDesc>(&*desc) as usize as i64;
        let cache_ptr = std::ptr::from_ref(&desc.cache) as usize as i64;
        let desc_base = i64::from(base);
        self.calls.push(desc);
        let join = self.b.create_block();
        // The callee left its frame for the interpreter, or threw: this frame goes on after the
        // call, and does not write back what is at or above the callee's window.
        let exited = self.exit_block_after((pc + 1) as u32, false, after.clone(), EXIT, true);
        let threw = self.exit_block_after((pc + 1) as u32, false, after.clone(), THROW, true);
        let slow = self.b.create_block();
        let ctx = self.ctx;

        if let (Some((_, args)), Some(rk)) = (&fast, kret) {
            let mut vals = Vec::new();
            for &(r, k) in args {
                vals.push(self.payload(r, k));
            }
            // The entry reads only the arguments it has: the others are a value that is in a
            // register already (a constant would be kept in a stack slot across the call).
            let pad = vals.first().copied().unwrap_or(ctx);
            while vals.len() < MAX_FAST_PARAMS {
                vals.push(pad);
            }
            // The native stack: a call is made only from within half the budget either side of
            // where the fiber began, as `rt_call` tests; beyond it the interpreter goes on with
            // heap frames.
            // `stack_lo` and `stack_span` are set when the context is made and never written
            // again, so these two loads are read-only and the sites of one function share them.
            // (Nothing else in the context is: the optimiser may not move or merge those.)
            let sp = self.b.ins().get_stack_pointer(I64);
            let lo = self.b.ins().load(
                I64,
                MemFlagsData::trusted().with_readonly(true),
                ctx,
                self.off_stack_lo,
            );
            let span = self.b.ins().load(
                I64,
                MemFlagsData::trusted().with_readonly(true),
                ctx,
                std::mem::offset_of!(NativeCtx, stack_span) as i32,
            );
            let off = self.b.ins().isub(sp, lo);
            let near = self.b.ins().icmp(IntCC::UnsignedGreaterThan, off, span);
            let room = self.b.create_block();
            let refused = self.b.create_block();
            let post = self.b.create_block();
            self.b.append_block_param(post, I32);
            self.mark_cold(refused);
            let fp_slot = self.b.create_block();
            for _ in 0..3 {
                self.b.append_block_param(fp_slot, I64);
            }
            let zero = self.iconst(I64, 0);
            self.b.ins().brif(
                near,
                fp_slot,
                &[zero.into(), zero.into(), zero.into()],
                room,
                &[],
            );
            self.b.switch_to_block(room);
            // A call of the function by itself is made directly when the site's arguments are
            // what its scalar entry takes.
            let direct = match (&self.self_call, &fast) {
                (Some((sc, func)), Some((fsig, _))) if sc.f == f && sc.sig == *fsig => {
                    Some(Direct {
                        sc: *sc,
                        func: *func,
                        args: &vals,
                        arity,
                        post,
                    })
                }
                _ => None,
            };
            self.used_direct |= direct.is_some();
            let (fp, nb, bud) = self.push_record(desc_ptr, cache_ptr, desc_base, direct);
            self.b
                .ins()
                .jump(fp_slot, &[fp.into(), nb.into(), bud.into()]);
            self.b.switch_to_block(fp_slot);
            let (fp, nb, bud) = {
                let p = self.b.block_params(fp_slot);
                (p[0], p[1], p[2])
            };
            let go = self.b.create_block();
            let usable = self.b.ins().icmp_imm_s(IntCC::UnsignedGreaterThan, fp, 1);
            self.b.ins().brif(usable, go, &[], refused, &[]);

            self.b.switch_to_block(go);
            let entry = self.iconst(I32, i64::from(FAST_ENTRY));
            let a = entry_args(&vals, arity, nb, bud);
            let inst =
                self.b
                    .ins()
                    .call_indirect(self.sigs.fast, fp, &[ctx, entry, a[0], a[1], a[2]]);
            let st = self.b.inst_results(inst)[0];
            self.b.ins().jump(post, &[st.into()]);

            self.b.switch_to_block(post);
            let st = self.b.block_params(post)[0];
            // The callee charged the budget (and so did what it called).
            self.load_budget();
            let returned = self.b.create_block();
            let left = self.b.create_block();
            self.mark_cold(left);
            let ok = self
                .b
                .ins()
                .icmp_imm_s(IntCC::Equal, st, i64::from(RETURNED));
            self.b.ins().brif(ok, returned, &[], left, &[]);

            self.b.switch_to_block(returned);
            if ret_kind.is_some() {
                let v = self.load_scratch(0);
                self.def_payload(d, rk, v);
            }
            self.b.ins().jump(join, &[]);

            // The callee left or threw, with its registers still in the context: it is written
            // into its frame before this one's go out.
            self.b.switch_to_block(left);
            let _ = self.helper(
                self.sigs.settle,
                helpers::rt_settle as *const () as usize,
                &[ctx],
            );
            let is_exit = self.b.ins().icmp_imm_s(IntCC::Equal, st, i64::from(EXIT));
            self.b.ins().brif(is_exit, exited, &[], threw, &[]);

            // Not made (0), or a helper panicked (1).
            self.b.switch_to_block(refused);
            let panicked = self.b.ins().icmp_imm_s(IntCC::Equal, fp, 1);
            let fail = self.exit_block(u32::MAX, false, Vec::new(), THROW);
            self.b.ins().brif(panicked, fail, &[], slow, &[]);
        } else {
            self.b.ins().jump(slow, &[]);
        }

        // The call through the frame helpers: the interpreter's own entry of the callee.
        self.b.switch_to_block(slow);
        for (i, &(r, k)) in flush.iter().enumerate() {
            let v = self.payload(r, k);
            self.store_scratch(i, v);
        }
        self.store_budget();
        let dp = self.iconst(I64, desc_ptr);
        let st = self.helper(
            self.sigs.call,
            helpers::rt_call as *const () as usize,
            &[ctx, dp],
        );
        // The callee charged the budget (and so did what it called).
        self.load_budget();
        let cont = self.b.create_block();
        let ok_code = if ret_kind.is_some() {
            CALL_RETURNED_SCALAR
        } else {
            CALL_RETURNED
        };
        let is_ret = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, st, i64::from(ok_code));
        let other = self.b.create_block();
        self.mark_cold(other);
        self.b.ins().brif(is_ret, cont, &[], other, &[]);
        self.b.switch_to_block(other);
        // Not made: nothing happened, the call runs again in the interpreter.
        let rerun_flush = self.flush_of(pre, pc);
        let rerun = self.exit_block(pc as u32, false, rerun_flush, EXIT);
        let is_rerun = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, st, i64::from(CALL_RERUN));
        let more = self.b.create_block();
        self.mark_cold(more);
        self.b.ins().brif(is_rerun, rerun, &[], more, &[]);
        self.b.switch_to_block(more);
        if ret_kind.is_some() {
            // The callee returned cleanly, but the return value's tag did not match `ret_kind`:
            // deopt at `pc + 1`, leaving `fiber.regs[caller_base + d]` untouched.
            let is_mismatch = self
                .b
                .ins()
                .icmp_imm_s(IntCC::Equal, st, i64::from(CALL_RETURNED));
            let after_mismatch: Vec<(Reg, Kind)> = after
                .iter()
                .copied()
                .filter(|&(r, _)| r != d && self.an.live_in.get(pc + 1).is_some_and(|l| l.has(r)))
                .collect();
            let mismatch = self.exit_block((pc + 1) as u32, true, after_mismatch, EXIT);
            let uncaught = self.b.create_block();
            self.mark_cold(uncaught);
            self.b.ins().brif(is_mismatch, mismatch, &[], uncaught, &[]);
            self.b.switch_to_block(uncaught);
        }
        let is_exit = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, st, i64::from(CALL_EXITED));
        self.b.ins().brif(is_exit, exited, &[], threw, &[]);

        // Made: the scalar result is already in `scratch[0]` when `ret_kind` is `Some`.
        self.b.switch_to_block(cont);
        if let Some(rk) = ret_kind
            && rk != Kind::Unit
        {
            let v = self.load_scratch(0);
            self.def_payload(d, rk, v);
        }
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(join);
    }
}

/// The argument slot of the scalar entry in which a caller passes the callee's window base, when
/// the parameters leave one free.
fn base_slot(params: usize) -> Option<usize> {
    (params < MAX_FAST_PARAMS).then_some(params)
}

/// The slot in which it passes the budget the callee starts with (after the call's charge), when
/// two are free.
fn budget_slot(params: usize) -> Option<usize> {
    (params + 1 < MAX_FAST_PARAMS).then_some(params + 1)
}

/// The three argument slots of a call through the scalar entry: the `arity` parameters, then the
/// callee's window base and the budget it starts with in the slots they leave free (the entry
/// reads them there and not from the context; it reads only the slots it has, so the others are
/// `vals`' padding).
fn entry_args(vals: &[Value], arity: usize, base: Value, budget: Value) -> [Value; 3] {
    let mut args = [vals[0], vals[1], vals[2]];
    if let Some(i) = base_slot(arity) {
        args[i] = base;
    }
    if let Some(i) = budget_slot(arity) {
        args[i] = budget;
    }
    args
}

/// A direct call of the function by itself (`push_record`).
struct Direct<'a> {
    sc: SelfCall,
    func: FuncRef,
    /// The scalar entry's arguments (three, padded).
    args: &'a [Value],
    /// The parameters among them.
    arity: usize,
    /// Where the callee's status goes.
    post: Block,
}

const _: () = assert!(MAX_REGS <= 1024);

/// The size of a native frame record.
const REC_SIZE: i32 = std::mem::size_of::<NativeRec>() as i32;
