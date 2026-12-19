//! Promotion of loop-carried class fields to registers (plan row 17, design 7.5): a pass over the
//! finished Cranelift function of each compiled function, after inlining and before Cranelift's
//! own optimiser sees it.
//!
//! # Why
//!
//! Cranelift does no register promotion: a class field that a loop reads and writes on every
//! iteration (the `z1` and `z2` of a biquad, the `phase` of an oscillator) is a load and a store
//! of the object's memory per iteration, and the loop-carried dependency goes through the store
//! to load forwarding of the CPU. That is the whole gap between the compiled shapes (b) to (d) of
//! the design's table (1.3 to 1.5x of Rust) and the shape that keeps the state in locals (1.0x).
//! Cranelift's own alias analysis does not remove it either: at a loop header it merges the
//! state of the back edge, which forgets every region.
//!
//! # What it does
//!
//! For a loop, and for every field `(class, index)` of one object that the loop accesses, the
//! pass loads the field once before the loop, carries its value in a block parameter of the loop
//! (a register), and replaces every load of it in the loop by the value of the last store on the
//! way or the value at the loop entry. **The stores stay where they are**: the memory is written
//! as the program writes it, at every iteration (a write-through promotion). That is a deliberate
//! choice, and it makes every property of the unpromoted code hold by construction, with nothing
//! to store back at an exit:
//!
//! * a **frozen** object is still never written, and the `FROZEN_WRITE` fault is raised by the
//!   same check, at the same instruction, as before: the check precedes the store and neither
//!   moves;
//! * a **fault** in the middle of a loop leaves the memory exactly as the unpromoted code leaves
//!   it (design 7.4.3 would allow the state to be unspecified after a fault, the differential
//!   runner does not compare it; this pass does not use that freedom);
//! * `break`, `return`, `continue` and every other exit of the loop find the memory up to date;
//! * the budget charges, the fault records (function, line, `aux`) and the stack of the code do
//!   not change: no instruction other than loads is removed or moved.
//!
//! The price against a deferred store is one store per write per iteration, which is off the
//! critical path (see the notes of the row for the measurement).
//!
//! # When it is sound
//!
//! A loaded value is replaced by a register only if nothing can change the field between the
//! entry of the loop and the load other than the stores the pass sees. In a loop the pass
//! refuses to touch anything at all (a *barrier*) when the loop contains
//!
//! * a call of any kind (a direct call that inlining left, a call through the run-time table:
//!   the buffer kernels, `math.gcd`, the host's shims, the hooks of hook mode), **except** a
//!   call of a pure math wrapper (see "Pure calls" below),
//! * an atomic access or a fence (`Atomic`, `ParamValues`, `Ring`),
//! * a plain access that the lowering tagged as belonging to the synchronised types
//!   ([`SYNC`]: the cells of a `BufferSlot`),
//! * a store that is none of the known kinds (below).
//!
//! The lowering tags the memory accesses it emits with alias regions (Cranelift's own mechanism,
//! used here as a side channel that survives the inliner, which merges regions by `user_id`):
//!
//! | tag | what | used for |
//! |---|---|---|
//! | `Field(class, index)` | the word of a scalar or reference field of an object of that class | the candidates |
//! | [`ELEM`] | the elements of a buffer or a slice | a store here cannot be a field |
//! | [`LIST`] | the cells and the guard of a list | a store here cannot be a field |
//! | [`SYNC`] | the cells of a `BufferSlot`, the slots of a `Ring` | a barrier |
//! | [`DISPATCH`] | the class id of the receiver of an interface call | its base is a receiver |
//! | [`PURE_CALL`] | the load of the function pointer of a pure math call | the call is no barrier |
//! | none, base is the `IoBlock` | the fault record, the budget, the tables | a store here cannot be a field |
//! | none, other | | a store here is a barrier |
//!
//! The facts the argument uses, all of the layout contract (design 7.4.6) and of the lowering:
//!
//! 1. **Every access to the value word of a class field that compiled code makes is tagged
//!    `Field` of that field** (`ObjGet`, `PlaceGet`, `PlaceSet`; a `Ring` pop writes fields too,
//!    and its store is untagged, so a barrier; the loop has atomics anyway). Loads that are
//!    untagged therefore read no promoted word, and stores that are untagged, or tagged with
//!    another kind, are either barriers or write memory that is not a class field: a different
//!    allocation (buffers, list cells, the `IoBlock`).
//! 2. **Two fields of different classes, or two different fields of one class, never overlap.**
//!    A field is a `Value` slot of its own in the object's field storage, an object has one
//!    class, and the layout of a class is fixed. So the only way two accesses tagged with
//!    different `Field` tags overlap is not at all.
//! 3. **Two accesses with the same tag may be the same word of the same object**, or of two
//!    objects of one class, and the pass cannot tell two references apart in general. It promotes
//!    a field only if **every access of that tag in the loop has the same base object, as a
//!    loop-invariant expression** (see below), the same offset and the same type. Two references
//!    to the same class in one loop (`self` and a field that holds another object of the class,
//!    two elements of a list, two parameters) therefore stop the promotion of every field of
//!    that class that both of them touch. That is the aliasing rule: promote only when no
//!    alias can be written or read through another path, else skip.
//! 4. **Compiled code never writes a reference field** (`store_payload` is for scalars only), so
//!    a load of a reference field in a loop with no store tagged with that field and no barrier
//!    yields the same value on every iteration: `self.osc` is invariant in a loop that does not
//!    store `Voice.osc`, which is what lets `self.osc.phase` be promoted.
//! 5. **Nothing but this thread runs on the graph** while compiled code is live (8.3), and the
//!    atomics, the only words shared by design, are barriers. A loop whose accesses another
//!    thread races on is a bug that hook mode reports; hook mode makes no tags and so no
//!    promotion (below).
//!
//! The *base* of a promoted field is an expression the pass can rebuild before the loop: a value
//! defined outside the loop, an addition of a constant, a `readonly` load (the field block
//! pointer of a class of more than two fields), or a load of a reference field that nothing in
//! the loop stores. Anything else (a list element, a value computed in the loop) makes the field
//! unpromotable.
//!
//! # Pure calls
//!
//! A DSP loop calls `sin` or `exp` next to its fields, and a call is a barrier, so the fields
//! of that loop stayed in memory. A call is *not* a barrier when it is a call through the
//! run-time table of one of the math wrappers that read and write no memory of the program. The
//! lowering decides, at the one place that emits them (`table_f1` and `table_f2`, for a function
//! of one or two `float`s that returns a `float`), and says so by tagging the load of the
//! function pointer out of the table with [`PURE_CALL`]. The pass looks at the callee of each
//! `call_indirect`: only an instruction whose callee is *directly* the result of a load with that
//! tag, and whose signature takes only floats and gives one float, is exempt. Anything else (a
//! `call`, a `call_indirect` of any other callee, an untagged pointer, a pointer that went through
//! an arithmetic instruction, a tagged pointer called with an address or an integer) stays a
//! barrier. The tag survives inlining like the others, so a pure call inside an inlined body is
//! still pure. Two guards keep the tag on the right slots: the lowering tags only a slot of
//! [`PURE_SLOTS`] (a test checks that list against the table the runtime fills: exactly the
//! `f64` wrappers), and the signature check above means that even a wrongly tagged call of
//! `gcd`, a kernel or a shim (each takes the `IoBlock`) would stay a barrier.
//!
//! Why such a call may not matter to a promoted field, for each of the wrappers (the list is the
//! slots `sin cos tan asin acos atan sinh cosh tanh exp exp2 ln log2 log10 cbrt trunc floor ceil
//! nearest round atan2 pow hypot fmin fmax fmod log` of `colibri_rt_abi::slot`, the ones of
//! `rt_*` in `colibri-rt-abi/src/rt.rs`):
//!
//! * the function is `extern "C" fn(f64) -> f64` or `fn(f64, f64) -> f64`: it has **no pointer
//!   argument**, and in particular it is not given the `IoBlock`, so it has no way to name the
//!   program's memory, to write a fault record or to read the budget;
//! * its body is a function of the `libm` crate (or a comparison chain, `rt_fmin`/`rt_fmax`) on
//!   the arguments: no allocation, no global, no lock, no system call. `libm`'s tables are
//!   constants it owns. The result depends on the arguments only, so it cannot depend on a
//!   promoted field except through them;
//! * it cannot fault: there is no fault code to write and the lowering emits no
//!   `complete_fault_if_any` after it. A panic cannot escape an `extern "C"` function (it would
//!   abort the process, and nothing here panics: see the module documentation of `rt.rs`), so no
//!   path leaves the loop through such a call;
//! * the memory is current anyway: the stores stay (write-through), so at the call the memory
//!   holds exactly what the unpromoted code has written there.
//!
//! # Pure calls and the target (floats across a call)
//!
//! A promoted field is a value that lives in a register across the loop, and so across the
//! call. A register that the callee may clobber (caller-saved) cannot keep it: the register
//! allocator spills it to the stack before the call and reloads it after, in every iteration. For
//! an `f64` that makes the loop-carried chain go through a stack slot instead of the object.
//! Which float registers a call leaves alone is a property of the calling convention of the
//! **target the object is built for** *as Cranelift 0.138 models it* (`isa.triple()` and its
//! default call convention, the ones of the object, never the host's), and whether a spilled
//! chain is slower or faster than the object's was measured (`bench_promotion`, shapes (f) to (h),
//! on x86-64 Linux, Windows x64 and Apple M1 machines):
//!
//! | target | float registers a call leaves alone (Cranelift) | measured | a float field across a pure call |
//! |---|---|---|---|
//! | x86-64 System V (Linux, macOS) | none | spilled: no gain, 0 to 5 % slower | not promoted (the call acts as a barrier for it) |
//! | x86-64 Windows | `xmm6`-`xmm15` (10) | kept in registers: (f) 1.14x to 1.02x of Rust | promoted |
//! | aarch64 | none: AAPCS64 keeps the low halves of `v8`-`v15`, but Cranelift treats every vector register as clobbered at a call (regalloc2 has no partial registers) | spilled, yet faster on Apple M1: (g) 2.0x to 1.5x of Rust, (f) and (h) unchanged | promoted |
//! | any other | unknown | not measured | not promoted |
//!
//! So aarch64 is on the promoting side by measurement, not by its ABI (the disassembly of an
//! aarch64 object shows every promoted float stored to a stack slot before the call and loaded
//! after it). Per iteration the promoted loop reloads a stack slot where the unpromoted one
//! reloads the field block's pointer and the field; why the Apple core gains from that and the
//! x86-64 ones measured did not was not established. Only one aarch64 core (Apple M1) was
//! measured; a Linux aarch64 core, or a Cranelift that models the callee-saved halves of
//! `v8`-`v15`, is a reason to measure again.
//!
//! Integer, `bool` and pointer-width fields live in general registers, which every target has
//! callee-saved ones of (`rbx`, `r12`-`r15` on System V, `x19`-`x28` on aarch64), so they are
//! promoted across a pure call everywhere. The decision is per field and per loop: a loop with no
//! pure call promotes as before. Where floats are promoted across a pure call, at most
//! [`FLOATS_ACROSS_CALL`] (8) of them are, in a loop that has one, in the order of their tags (a
//! deterministic choice); the rest stay in memory. On Windows x64 that leaves two of the ten
//! callee-saved `xmm` registers for the loop's own values; on aarch64 it bounds the spill
//! traffic of an iteration. A simple cap, not a model of the allocator (a loop nested in a
//! promoted one has a cap of its own).
//!
//! What is **not** pure, with the reason: `gcd` (`rt_gcd` takes the `IoBlock` and writes the
//! fault record on `OVERFLOW`: an effect the caller completes with its own function and line),
//! the buffer kernels (they write the elements of a buffer and the fault record), every host
//! shim (arbitrary code with the `IoBlock`), the `SYNC` slot range, the TSan hooks (hook mode
//! has no pass), and a `call` or a `call_indirect` that the lowering did not tag. A table whose
//! math slot holds something other than the wrapper of that slot breaks the ABI (design 7.4.5
//! fixes the contents of the math range) and the object's record.
//!
//! # Speculation
//!
//! The preheader loads every promoted field, and computes its base, whether or not the loop
//! would have reached an access of it: the load is *speculated*. That is safe for an object whose
//! class is the class of the field's tag, which every reference of compiled code is (a
//! `Kind::Obj` register holds an object of its class, never none), with two exceptions. The
//! first is **the object of a `some`**: an `Option[C]` register is the object's address or 0, and
//! a loop that tests one it did not make (`for ... { match o { some(x) => ... x.g ... } }` with
//! `o` read before the loop) reaches `x.g` only when `o` is a `some`; a load hoisted before the
//! loop would read through 0. The lowering of `Unpack` therefore gives the payload a value of its
//! own, `o | 0`, which the pass cannot rebuild before the loop (it rebuilds only the
//! additions of a constant and the loads below), and which is defined in the arm the test
//! guards: a base made in the loop is no base, and one made before the loop, outside the arm's
//! test, is one the loop is reached through (`if let some(x) = o { for ... { x.g } }` promotes as
//! any object does). The guard rests on a second fact: the pass rebuilds a `readonly` load (the field
//! block, a list header) wherever it finds it, so it relies on no `readonly` load ever being
//! marked `can_move` (which would let the optimiser hoist it past the test that guards it);
//! `lower::ro_flags` builds every one of them and asserts it in debug builds. The marker is
//! folded away by the optimiser after the pass. (The reasoning
//! lives in `Unpack` of `lower.rs`; `Mutation::OptionNoMarker` and `tests_option` show that
//! without it the field of the first shape is promoted.) The second is **the receiver of an
//! interface call**. Its arms, once inlined, access the
//! fields of every class that implements the interface through the one receiver, and only the arm
//! of the receiver's own class runs. Speculated, the arm of another class reads the receiver's
//! memory with that class's layout: past the end of a smaller object, or the inline first field
//! of an object of at most two fields taken for a field block pointer and dereferenced (a crash on
//! the audio thread when the object has no field at all: a null pointer). So the lowering tags the
//! load of the receiver's class id ([`DISPATCH`]), and a field whose base contains a receiver of
//! a dispatch in the loop is not promoted. (A receiver computed in the loop gives its arms no
//! invariant base anyway.)
//!
//! # Hook mode
//!
//! In hook mode ([`Options::tsan`](super::Options::tsan)) the lowering emits no tags and the pass
//! does not run, so the machine code is the code the TSan tests exercised. Every access there is
//! preceded by a call through the table, which is a barrier anyway: a promotion would have
//! nothing to promote, and a promoted load would take away a read that the hooks must report
//! (7.6: a read-only race must be reported). Not promoting is the honest choice.
//!
//! # The shape of the rewrite
//!
//! A fresh preheader block gets every edge into the loop header from outside the loop. It
//! computes the base of each promoted field, loads the field, and jumps to the header with the
//! values as new arguments. Every block of the loop that has two or more predecessors in the loop
//! (and the header) gets a new block parameter per promoted field; a block with one predecessor
//! inherits its predecessor's value. A load of a promoted field is replaced by the current value
//! (the instruction is removed, its result aliased), a store sets the current value, and every
//! branch inside the loop passes the value at its end. Cranelift's `remove_constant_phis` then
//! removes the parameters that never change.
//!
//! Loops are taken outermost first, so a nest of loops promotes at the outer loop where it can,
//! and an inner loop whose outer loop has a barrier is still promoted on its own.
//!
//! The tags are removed again before the function goes to Cranelift's optimiser (see
//! [`strip`]), so the optimiser sees exactly the accesses it saw before the tags existed, and a
//! build with promotion off is byte for byte the code of the row before.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use colibri_check::types::TypeId;
use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{
    Block, Function, Inst, InstBuilder, InstructionData, MemFlagsData, Opcode, Type, Value,
    ValueDef,
};
use cranelift_codegen::loop_analysis::{Loop, LoopAnalysis};

/// The tag of the memory of the synchronised types (a barrier for the pass).
pub(super) const SYNC: u32 = 1;
/// The tag of the elements of a buffer or a slice.
pub(super) const ELEM: u32 = 2;
/// The tag of the cells and the guard of a list.
pub(super) const LIST: u32 = 3;
/// The tag of the load of the class id of an interface call's receiver (its base is the
/// receiver: see "Speculation" in the module documentation).
pub(super) const DISPATCH: u32 = 4;
/// The tag of the load of the function pointer of a call to a pure math wrapper through the
/// run-time table (see "Pure calls" in the module documentation).
pub(super) const PURE_CALL: u32 = 5;
/// The most float fields promoted in one loop that has a pure call, on a target where floats are
/// promoted across one (see "Pure calls and the target").
pub(super) const FLOATS_ACROSS_CALL: usize = 8;

/// The slots of the run-time table whose wrappers are pure (see "Pure calls"): the math range
/// without `gcd`. The lowering tags a call [`PURE_CALL`] only through one of these, and a test
/// checks the list against the table the runtime fills (each is an `extern "C" fn(f64) -> f64`
/// or `fn(f64, f64) -> f64` wrapper, and no other slot is). A new slot is pure only by being
/// added here, after reading its wrapper.
pub(super) const PURE_SLOTS: [u32; 27] = {
    use colibri_rt_abi::slot::*;
    [
        SIN, COS, TAN, ASIN, ACOS, ATAN, ATAN2, SINH, COSH, TANH, EXP, EXP2, LN, LOG2, LOG10, POW,
        HYPOT, CBRT, TRUNC, FLOOR, CEIL, NEAREST, ROUND, FMIN, FMAX, LOG, FMOD,
    ]
};

/// Whether `slot` is one of [`PURE_SLOTS`].
pub(super) fn is_pure_slot(slot: u32) -> bool {
    PURE_SLOTS.contains(&slot)
}
/// The first tag of a class field.
const FIELD0: u32 = 16;

/// The tag of field `idx` of class `t`; `None` when the numbers do not fit (the access is then
/// untagged, which for a store is a barrier).
pub(super) fn field_tag(t: TypeId, idx: usize) -> Option<u32> {
    (t.0 < 1 << 19 && idx < 1 << 12).then(|| FIELD0 + ((t.0 << 12) | idx as u32))
}

/// What a run of the pass did to one function.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// The loops in which at least one field was promoted.
    pub loops: u32,
    /// The fields promoted, one per (loop, field).
    pub fields: u32,
    /// The loads that were replaced by a register.
    pub loads: u32,
}

/// The user id of the tag of an instruction's memory flags, if it has one.
fn tag_of(func: &Function, mf: cranelift_codegen::ir::MemFlags) -> Option<u32> {
    let region = func.dfg.mem_flags[mf].alias_region()?;
    Some(func.dfg.alias_regions[region].user_id)
}

/// An address the pass can rebuild before a loop (see the module documentation).
#[derive(Clone, Debug, PartialEq, Eq)]
enum Expr {
    /// A value defined outside the loop.
    Out(Value),
    /// `x + k`.
    Add(Box<Expr>, i64),
    /// A `readonly` 64-bit load at `x + offset`.
    Ro(MemFlagsData, i32, Box<Expr>),
    /// A 64-bit load of a reference field that nothing in the loop stores, at `x + offset`.
    Field(u32, i32, Box<Expr>),
}

/// One load or store of a field in a loop.
#[derive(Clone, Copy, Debug)]
struct Access {
    inst: Inst,
    store: bool,
    ty: Type,
    base: Value,
    off: i32,
}

/// A field to promote in one loop.
struct Plan {
    tag: u32,
    base: Expr,
    off: i32,
    ty: Type,
}

/// Whether float fields are promoted across a pure call on the target of `isa` (see "Pure calls
/// and the target"): x86-64 Windows (the floats stay in `xmm6`-`xmm15`) and aarch64 (spilled, but
/// measured faster). System V x86-64 and any target not listed: no.
pub(super) fn floats_cross_pure_calls(isa: &dyn cranelift_codegen::isa::TargetIsa) -> bool {
    use cranelift_codegen::isa::CallConv;
    let arch = isa.triple().architecture.to_string();
    if arch.starts_with("aarch64") {
        true
    } else if arch.starts_with("x86_64") {
        isa.default_call_conv() == CallConv::WindowsFastcall
    } else {
        false
    }
}

/// Runs the pass over the function of `cctx`, which holds tagged accesses (see the module
/// documentation), and removes the tags.
///
/// The builder's loops carry every variable around the loop in a block parameter, also the ones
/// that never change (the receiver `self`): Cranelift removes those constant parameters at the
/// start of its own optimiser, and the pass needs them gone to see that the receiver is the
/// same object on every iteration, so the same step runs first (it runs again, finding nothing
/// to do, when the function is compiled).
pub(super) fn run(
    cctx: &mut cranelift_codegen::Context,
    isa: &dyn cranelift_codegen::isa::TargetIsa,
) -> cranelift_codegen::CodegenResult<Stats> {
    cctx.compute_cfg();
    cctx.compute_domtree();
    cctx.eliminate_unreachable_code(isa)?;
    cctx.remove_constant_phis(isa)?;
    let floats_cross = floats_cross_pure_calls(isa);
    let func = &mut cctx.func;
    let mut stats = Stats::default();
    let mut tried: HashSet<Block> = HashSet::new();
    loop {
        let cfg = ControlFlowGraph::with_function(func);
        let dt = DominatorTree::with_function(func, &cfg);
        let mut la = LoopAnalysis::new();
        la.compute(func, &cfg, &dt);
        let mut loops: Vec<(usize, Loop)> = la
            .loops()
            .filter(|lp| !tried.contains(&la.loop_header(*lp)))
            .map(|lp| (la.loop_level(la.loop_header(lp)).level(), lp))
            .collect();
        // The outermost first, the earliest in the layout among equals.
        loops.sort_by_key(|(level, lp)| (*level, la.loop_header(*lp).as_u32()));
        let Some((_, lp)) = loops.first().copied() else {
            break;
        };
        tried.insert(la.loop_header(lp));
        if let Some(s) = promote_loop(func, &cfg, &la, lp, floats_cross) {
            stats.loops += 1;
            stats.fields += s.0;
            stats.loads += s.1;
        }
    }
    strip(func);
    // The verifier at the start of the optimiser checks the function against these.
    cctx.compute_cfg();
    cctx.compute_domtree();
    Ok(stats)
}

/// Removes every alias region from the memory flags of the function's loads and stores.
pub(super) fn strip(func: &mut Function) {
    let insts: Vec<Inst> = func
        .layout
        .blocks()
        .flat_map(|b| func.layout.block_insts(b))
        .collect();
    for inst in insts {
        let mf = match &func.dfg.insts[inst] {
            InstructionData::Load { flags, .. } | InstructionData::Store { flags, .. } => *flags,
            _ => continue,
        };
        let data = func.dfg.mem_flags[mf];
        if data.alias_region().is_none() {
            continue;
        }
        let new = func
            .dfg
            .mem_flags
            .insert(data.with_alias_region(None))
            .expect("room for the flags without a region");
        match &mut func.dfg.insts[inst] {
            InstructionData::Load { flags, .. } | InstructionData::Store { flags, .. } => {
                *flags = new
            }
            _ => unreachable!(),
        }
    }
}

/// Whether `inst` is a `call_indirect` whose callee is the result of a load tagged [`PURE_CALL`]
/// and whose arguments and one result are all floats: a call of a pure math wrapper (see "Pure
/// calls" in the module documentation). The second part makes the argument of "Pure calls"
/// (no pointer goes in, so no memory can be named) a property of the instruction: a tag on the
/// pointer of a function that takes the `IoBlock` or any other address would still leave a
/// barrier.
fn is_pure_call(func: &Function, inst: Inst) -> bool {
    let InstructionData::CallIndirect {
        opcode: Opcode::CallIndirect,
        args,
        sig_ref,
    } = &func.dfg.insts[inst]
    else {
        return false;
    };
    let sig = &func.dfg.signatures[*sig_ref];
    if sig.returns.len() != 1
        || !sig
            .params
            .iter()
            .chain(&sig.returns)
            .all(|p| p.value_type.is_float())
    {
        return false;
    }
    let Some(callee) = args.as_slice(&func.dfg.value_lists).first() else {
        return false;
    };
    let callee = func.dfg.resolve_aliases(*callee);
    let ValueDef::Result(def, _) = func.dfg.value_def(callee) else {
        return false;
    };
    matches!(
        &func.dfg.insts[def],
        InstructionData::Load { opcode: Opcode::Load, flags, .. }
            if tag_of(func, *flags) == Some(PURE_CALL)
    )
}

fn is_atomic(op: Opcode) -> bool {
    matches!(
        op,
        Opcode::AtomicLoad
            | Opcode::AtomicStore
            | Opcode::AtomicRmw
            | Opcode::AtomicCas
            | Opcode::Fence
    )
}

/// The constant of an `iconst`, if `v` is one.
fn iconst_of(func: &Function, v: Value) -> Option<i64> {
    let v = func.dfg.resolve_aliases(v);
    let ValueDef::Result(inst, _) = func.dfg.value_def(v) else {
        return None;
    };
    match func.dfg.insts[inst] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(imm.bits()),
        _ => None,
    }
}

/// The scan of one loop.
struct Scan<'a> {
    func: &'a Function,
    in_loop: &'a HashSet<Block>,
    /// The first parameter of the entry block: the address of the `IoBlock`.
    io: Value,
    /// Something in the loop that stops every promotion in it.
    barrier: bool,
    /// A pure call in the loop (not a barrier, but see "Pure calls and the target").
    pure_call: bool,
    accesses: BTreeMap<u32, Vec<Access>>,
    /// The tags stored in the loop.
    stored: BTreeSet<u32>,
    /// The receivers of the interface calls in the loop (the bases of the [`DISPATCH`] loads).
    receivers: Vec<Value>,
}

impl Scan<'_> {
    fn run(&mut self, blocks: &[Block]) {
        let f = self.func;
        for b in blocks {
            for inst in f.layout.block_insts(*b) {
                match &f.dfg.insts[inst] {
                    InstructionData::Load {
                        opcode: Opcode::Load,
                        flags,
                        arg,
                        offset,
                    } => match tag_of(f, *flags) {
                        Some(SYNC) => self.barrier = true,
                        Some(DISPATCH) => self.receivers.push(*arg),
                        Some(t) if t >= FIELD0 => {
                            let r = f.dfg.first_result(inst);
                            self.add(t, inst, false, f.dfg.value_type(r), *arg, (*offset).into());
                        }
                        _ => {}
                    },
                    InstructionData::Store {
                        opcode: Opcode::Store,
                        flags,
                        args,
                        offset,
                    } => match tag_of(f, *flags) {
                        Some(ELEM | LIST) => {}
                        Some(t) if t >= FIELD0 => {
                            self.stored.insert(t);
                            self.add(
                                t,
                                inst,
                                true,
                                f.dfg.value_type(args[0]),
                                args[1],
                                (*offset).into(),
                            );
                        }
                        Some(_) => self.barrier = true,
                        None => {
                            // The fault record, the budget: the `IoBlock`'s own memory.
                            if f.dfg.resolve_aliases(args[1]) != self.io {
                                self.barrier = true;
                            }
                        }
                    },
                    d => {
                        let op = d.opcode();
                        if op == Opcode::CallIndirect && is_pure_call(f, inst) {
                            // No memory of the program is read or written, no fault.
                            self.pure_call = true;
                        } else if op.is_call() || is_atomic(op) || op.can_store() {
                            self.barrier = true;
                        }
                    }
                }
            }
        }
    }

    fn add(&mut self, tag: u32, inst: Inst, store: bool, ty: Type, base: Value, off: i32) {
        let base = self.func.dfg.resolve_aliases(base);
        self.accesses.entry(tag).or_default().push(Access {
            inst,
            store,
            ty,
            base,
            off,
        });
    }

    /// The address expression of `v`, if it is the same on every iteration of the loop and can be
    /// rebuilt before it.
    fn expr(&self, v: Value) -> Option<Expr> {
        let f = self.func;
        let v = f.dfg.resolve_aliases(v);
        let inst = match f.dfg.value_def(v) {
            ValueDef::Param(b, _) => {
                return (!self.in_loop.contains(&b)).then_some(Expr::Out(v));
            }
            ValueDef::Result(inst, _) => inst,
            ValueDef::Union(..) => return None,
        };
        let b = f.layout.inst_block(inst)?;
        if !self.in_loop.contains(&b) {
            return Some(Expr::Out(v));
        }
        match &f.dfg.insts[inst] {
            InstructionData::Binary {
                opcode: Opcode::Iadd,
                args,
            } => {
                if let Some(k) = iconst_of(f, args[1]) {
                    Some(Expr::Add(Box::new(self.expr(args[0])?), k))
                } else if let Some(k) = iconst_of(f, args[0]) {
                    Some(Expr::Add(Box::new(self.expr(args[1])?), k))
                } else {
                    None
                }
            }
            InstructionData::Load {
                opcode: Opcode::Load,
                flags,
                arg,
                offset,
            } if f.dfg.value_type(v) == cranelift_codegen::ir::types::I64 => {
                let data = f.dfg.mem_flags[*flags];
                let off: i32 = (*offset).into();
                if data.readonly() {
                    return Some(Expr::Ro(
                        data.with_alias_region(None),
                        off,
                        Box::new(self.expr(*arg)?),
                    ));
                }
                match tag_of(f, *flags) {
                    Some(t) if t >= FIELD0 && !self.stored.contains(&t) => {
                        Some(Expr::Field(t, off, Box::new(self.expr(*arg)?)))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

impl Expr {
    /// Whether `e` is `self` or a part of it.
    fn contains(&self, e: &Expr) -> bool {
        self == e
            || match self {
                Expr::Out(_) => false,
                Expr::Add(x, _) | Expr::Ro(_, _, x) | Expr::Field(_, _, x) => x.contains(e),
            }
    }
}

/// Rebuilds `e` at the cursor.
fn emit(pos: &mut FuncCursor, e: &Expr) -> Value {
    match e {
        Expr::Out(v) => *v,
        Expr::Add(x, k) => {
            let x = emit(pos, x);
            pos.ins().iadd_imm_s(x, *k)
        }
        Expr::Ro(fl, off, x) => {
            let x = emit(pos, x);
            pos.ins()
                .load(cranelift_codegen::ir::types::I64, *fl, x, *off)
        }
        Expr::Field(_, off, x) => {
            let x = emit(pos, x);
            pos.ins().load(
                cranelift_codegen::ir::types::I64,
                MemFlagsData::trusted(),
                x,
                *off,
            )
        }
    }
}

/// The blocks of the loop in reverse post-order from the header (every block of the loop is
/// reached, since the loop is a natural loop).
fn reverse_post_order(func: &Function, header: Block, in_loop: &HashSet<Block>) -> Vec<Block> {
    let succs = |b: Block| -> Vec<Block> {
        let Some(last) = func.layout.last_inst(b) else {
            return Vec::new();
        };
        func.dfg.insts[last]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            .iter()
            .map(|bc| bc.block(&func.dfg.value_lists))
            .filter(|d| in_loop.contains(d))
            .collect()
    };
    let mut seen: HashSet<Block> = HashSet::new();
    let mut post = Vec::new();
    seen.insert(header);
    let mut path: Vec<(Block, Vec<Block>)> = vec![(header, succs(header))];
    while let Some((b, rest)) = path.last_mut() {
        let b = *b;
        match rest.pop() {
            Some(s) => {
                if seen.insert(s) {
                    path.push((s, succs(s)));
                }
            }
            None => {
                post.push(b);
                path.pop();
            }
        }
    }
    post.reverse();
    post
}

/// Promotes the fields of one loop that can be; `Some((fields, loads))` if it changed anything.
fn promote_loop(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    la: &LoopAnalysis,
    lp: Loop,
    floats_cross: bool,
) -> Option<(u32, u32)> {
    let header = la.loop_header(lp);
    if func.layout.entry_block() == Some(header) {
        return None;
    }
    let blocks: Vec<Block> = func
        .layout
        .blocks()
        .filter(|b| la.is_in_loop(*b, lp))
        .collect();
    let in_loop: HashSet<Block> = blocks.iter().copied().collect();
    // A natural loop with one entry: nothing jumps into the middle of it.
    for b in &blocks {
        if *b != header && cfg.pred_iter(*b).any(|p| !in_loop.contains(&p.block)) {
            return None;
        }
    }
    if !cfg.pred_iter(header).any(|p| !in_loop.contains(&p.block)) {
        return None;
    }
    let entry = func.layout.entry_block()?;
    let io = func
        .dfg
        .resolve_aliases(*func.dfg.block_params(entry).first()?);
    let mut scan = Scan {
        func,
        in_loop: &in_loop,
        io,
        barrier: false,
        pure_call: false,
        accesses: BTreeMap::new(),
        stored: BTreeSet::new(),
        receivers: Vec::new(),
    };
    scan.run(&blocks);
    if scan.barrier {
        return None;
    }
    // The receivers of the dispatches of the loop that are the same object on every iteration:
    // no field reached through one is loaded before the loop (see "Speculation" above).
    let receivers: Vec<Expr> = scan
        .receivers
        .iter()
        .filter_map(|r| scan.expr(*r))
        .collect();
    // The fields that can be promoted: one base, one offset, one type, a loop-invariant base,
    // and at least one load.
    let mut plans: Vec<Plan> = Vec::new();
    for (tag, accs) in &scan.accesses {
        if accs.iter().all(|a| a.store) {
            continue;
        }
        let first = accs[0];
        // A float held across a pure call: only where the target gains from it.
        if scan.pure_call && first.ty.is_float() && !floats_cross {
            continue;
        }
        if accs.iter().any(|a| a.off != first.off || a.ty != first.ty) {
            continue;
        }
        let Some(base) = scan.expr(first.base) else {
            continue;
        };
        if receivers.iter().any(|r| base.contains(r)) {
            continue;
        }
        if accs
            .iter()
            .any(|a| scan.expr(a.base).as_ref() != Some(&base))
        {
            continue;
        }
        plans.push(Plan {
            tag: *tag,
            base,
            off: first.off,
            ty: first.ty,
        });
    }
    if scan.pure_call && floats_cross {
        let mut floats = 0;
        plans.retain(|p| {
            if !p.ty.is_float() {
                return true;
            }
            floats += 1;
            floats <= FLOATS_ACROSS_CALL
        });
    }
    if plans.is_empty() {
        return None;
    }
    // Which instruction is an access of which plan.
    let by_tag: HashMap<u32, usize> = plans.iter().enumerate().map(|(i, p)| (p.tag, i)).collect();
    let mut site: HashMap<Inst, (usize, bool)> = HashMap::new();
    for (tag, accs) in &scan.accesses {
        if let Some(&p) = by_tag.get(tag) {
            for a in accs {
                site.insert(a.inst, (p, a.store));
            }
        }
    }

    // The preheader: every edge into the header from outside the loop goes through it.
    let ph = func.dfg.make_block();
    func.layout.insert_block(ph, header);
    let header_params: Vec<Type> = func
        .dfg
        .block_params(header)
        .iter()
        .map(|v| func.dfg.value_type(*v))
        .collect();
    for ty in &header_params {
        func.dfg.append_block_param(ph, *ty);
    }
    let outside: Vec<Inst> = cfg
        .pred_iter(header)
        .filter(|p| !in_loop.contains(&p.block))
        .map(|p| p.inst)
        .collect();
    for inst in outside {
        let dfg = &mut func.dfg;
        let dests =
            dfg.insts[inst].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables);
        for bc in dests {
            if bc.block(&dfg.value_lists) == header {
                bc.set_block(ph, &mut dfg.value_lists);
            }
        }
    }
    {
        let mut pos = FuncCursor::new(func).at_bottom(ph);
        let mut args: Vec<Value> = pos.func.dfg.block_params(ph).to_vec();
        for p in &plans {
            let base = emit(&mut pos, &p.base);
            let init = pos.ins().load(p.ty, MemFlagsData::trusted(), base, p.off);
            args.push(init);
        }
        let args: Vec<cranelift_codegen::ir::BlockArg> = args.into_iter().map(Into::into).collect();
        pos.ins().jump(header, &args);
    }

    // The incoming edges of every block of the loop, to know which need parameters.
    let mut edges: HashMap<Block, usize> = HashMap::new();
    for b in &blocks {
        if let Some(last) = func.layout.last_inst(*b) {
            for bc in func.dfg.insts[last]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                let d = bc.block(&func.dfg.value_lists);
                if in_loop.contains(&d) {
                    *edges.entry(d).or_default() += 1;
                }
            }
        }
    }
    let order = reverse_post_order(func, header, &in_loop);
    let mut has_params: HashSet<Block> = HashSet::new();
    let mut exit: HashMap<Block, Vec<Value>> = HashMap::new();
    let mut loads = 0;
    for b in &order {
        let b = *b;
        let mut cur: Vec<Value> = if b == header || edges.get(&b).copied().unwrap_or(0) >= 2 {
            has_params.insert(b);
            plans
                .iter()
                .map(|p| func.dfg.append_block_param(b, p.ty))
                .collect()
        } else {
            // One predecessor, which comes first in the order (this is not the header).
            let pred = cfg
                .pred_iter(b)
                .map(|p| p.block)
                .next()
                .expect("a block of the loop has a predecessor");
            exit[&pred].clone()
        };
        let insts: Vec<Inst> = func.layout.block_insts(b).collect();
        for inst in insts {
            let Some(&(p, store)) = site.get(&inst) else {
                continue;
            };
            if store {
                let v = match &func.dfg.insts[inst] {
                    InstructionData::Store { args, .. } => args[0],
                    _ => unreachable!("a store"),
                };
                cur[p] = func.dfg.resolve_aliases(v);
            } else {
                let r = func.dfg.first_result(inst);
                func.layout.remove_inst(inst);
                func.dfg.detach_inst_results(inst);
                func.dfg.change_to_alias(r, cur[p]);
                loads += 1;
            }
        }
        exit.insert(b, cur);
    }
    // The values at the end of each block go to the parameters of the blocks it branches to.
    for b in &order {
        let Some(last) = func.layout.last_inst(*b) else {
            continue;
        };
        let vals = exit[b].clone();
        let dfg = &mut func.dfg;
        let dests =
            dfg.insts[last].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables);
        for bc in dests {
            if has_params.contains(&bc.block(&dfg.value_lists)) {
                for v in &vals {
                    bc.append_argument(*v, &mut dfg.value_lists);
                }
            }
        }
    }
    Some((plans.len() as u32, loads))
}
