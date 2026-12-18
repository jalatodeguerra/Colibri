//! Inlining of small functions (plan row 16, design 7.5): Cranelift's own inliner
//! ([`cranelift_codegen::Context::inline`]) run over the finished body of each function, with the
//! callees' bodies (already inlined themselves) as the source.
//!
//! # Why Cranelift's inliner, and not our own lowering
//!
//! The alternative is to lower the callee's bytecode into the caller's function with a register
//! window (what the M0-c prototype did in the Vm's JIT). It needs a second mode in every part of
//! the lowering that is tied to one function: the kind analysis ([`super::kinds::FnInfo`]) is per
//! function, the registers, the blocks of each pc, the fault blocks (one per code and line **of
//! one `fn_id`**), the `defer` and hold bookkeeping, the loop budget, the hook-mode entry and
//! exit, the root parameter checks. Every one of them would have to be told which function it is
//! lowering, and each is a place where an inlined body could differ from the call it replaces.
//!
//! Inlining the *finished* Cranelift function has none of that. The callee's body is the code
//! the compiler already emitted for it, so everything that is a property of the emitted code is
//! kept by construction: a fault inside the callee stores the callee's `fn_id`, line and `aux`
//! (they are constants of its fault blocks), the budget charges of its loops are its own, a
//! `return` becomes a jump to the code after the call, and the caller's test of `io.fault.code`
//! after the call stays where it was (it now finds the record the inlined fault block wrote, and
//! returns through the caller as before: no instruction of the caller runs after a fault). The
//! only thing that changes is that the call, its argument shuffling and the callee's prologue
//! and epilogue are gone and the optimizer sees both bodies.
//!
//! What the inliner offers in this version (`cranelift-codegen` 0.138): `Context::inline` takes an
//! [`Inline`] implementation that is asked at every direct `call` and answers with the callee's
//! [`cranelift_codegen::ir::Function`] or keeps the call. It remaps values, blocks, signatures,
//! constants and external names, joins every `return` at one block, and does no policy of its
//! own (no size model, no recursion check): both are ours, below.
//!
//! # The heuristic
//!
//! A direct call is inlined when
//!
//! 1. the callee has no cycle through it (the call graph is acyclic: [`super::refuse_recursion`]
//!    ran, so nothing recursive is ever offered),
//! 2. the callee's body, **after its own calls were inlined into it**, has at most
//!    [`Options::inline`](super::Options::inline) Cranelift instructions (default [`INLINE_MAX`]),
//! 3. the caller has not already taken [`INLINE_GROWTH`] times that many instructions from its
//!    callees in total.
//!
//! The callees are compiled first (post-order of the call graph), so a call chain of small
//! functions collapses into its root; because rule 2 counts the callee's inlined size, a nest of
//! small functions that adds up to a large one is not inlined, and rule 3 bounds the growth of one
//! function. The calls of a `Dyn` dispatch are direct calls, one per implementing class, and
//! follow the same rules (the arms of a small method are inlined, the dispatch stays).
//!
//! A function that is inlined everywhere is still compiled and still in the object: an entry's
//! record names its address, and the object has one function per `FnId`.
//!
//! # What the stack bound sees
//!
//! The bound is computed from what the compiled code does, not from the source's call graph:
//! [`calls_of`] reads the calls that are left in a function after inlining, and a function that
//! took a callee inherits its use of the run-time table (what the emission of each body called,
//! `table_use` in `compile_with`).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use cranelift_codegen::inline::{Inline, InlineCommand};
use cranelift_codegen::ir::{self, ExternalName, Function, Inst};
use cranelift_module::FuncId;

use colibri_check::hir::FnId;

/// The default of [`Options::inline`](super::Options::inline): the largest callee, in Cranelift
/// instructions, that is inlined. A per-sample method of a filter or an oscillator (a few field
/// loads, some float arithmetic, the stores, the fault blocks) is 40 to 60 instructions.
pub const INLINE_MAX: u16 = 160;

/// How many times [`Options::inline`](super::Options::inline) instructions one function may take
/// from its callees in total (rule 3 of the module documentation).
pub const INLINE_GROWTH: usize = 8;

/// The number of instructions of `f`.
pub(super) fn size(f: &Function) -> usize {
    f.layout
        .blocks()
        .map(|b| f.layout.block_insts(b).count())
        .sum()
}

/// The module function a call instruction names.
fn callee_of(f: &Function, inst: Inst) -> Option<FuncId> {
    let ir::InstructionData::Call { func_ref, .. } = f.dfg.insts[inst] else {
        return None;
    };
    match &f.dfg.ext_funcs[func_ref].name {
        ExternalName::User(r) => {
            let n = &f.params.user_named_funcs()[*r];
            (n.namespace == 0).then(|| FuncId::from_u32(n.index))
        }
        _ => None,
    }
}

/// The functions `f` still calls (a direct `call` of a function of the module), by `FuncId`: what
/// is left of its calls after inlining.
pub(super) fn calls_of(f: &Function) -> BTreeSet<FuncId> {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter_map(|i| callee_of(f, i))
        .collect()
}

/// The functions of `calls` (every function's callees) in post-order: each before everything that
/// calls it.
///
/// The graph is acyclic because [`super::refuse_recursion`] ran first; a cycle is `Err` with a
/// function on it (`(caller, callee)` of the call that closes it), a defect of the compiler, so
/// that a broken recursion check is a build error here and not a stack bound that never ends.
pub(super) fn callees_first(
    calls: &BTreeMap<FnId, BTreeSet<FnId>>,
) -> Result<Vec<FnId>, (FnId, FnId)> {
    // `seen`: on the path or finished; `finished`: in `order`. A callee that is seen and not
    // finished is on the path: the call closes a cycle.
    let mut seen: BTreeSet<FnId> = BTreeSet::new();
    let mut finished: BTreeSet<FnId> = BTreeSet::new();
    let mut order = Vec::new();
    for root in calls.keys() {
        if !seen.insert(*root) {
            continue;
        }
        let mut path = vec![(*root, calls[root].iter().copied().collect::<Vec<_>>())];
        while let Some((f, rest)) = path.last_mut() {
            let f = *f;
            match rest.pop() {
                Some(g) => {
                    if seen.insert(g) {
                        path.push((g, calls[&g].iter().copied().collect()));
                    } else if !finished.contains(&g) {
                        return Err((f, g));
                    }
                }
                None => {
                    finished.insert(f);
                    order.push(f);
                    path.pop();
                }
            }
        }
    }
    Ok(order)
}

/// The finished functions the inliner takes its callees from, and what it decided for one
/// caller.
pub(super) struct Inliner<'a> {
    /// The body of each function compiled so far (after its own inlining).
    pub bodies: &'a BTreeMap<FnId, Function>,
    /// The size of each of them.
    pub sizes: &'a BTreeMap<FnId, usize>,
    /// The function of each `FuncId` of the module.
    pub by_func: &'a HashMap<FuncId, FnId>,
    /// [`Options::inline`](super::Options::inline).
    pub max: usize,
    /// The instructions taken so far (rule 3).
    pub taken: usize,
    /// The callees that were inlined, one entry per call site.
    pub done: Vec<FnId>,
}

impl Inline for Inliner<'_> {
    fn inline(
        &mut self,
        caller: &Function,
        call_inst: Inst,
        _call_opcode: ir::Opcode,
        _callee: ir::FuncRef,
        _call_args: &[ir::Value],
    ) -> InlineCommand<'_> {
        let Some(g) = callee_of(caller, call_inst).and_then(|f| self.by_func.get(&f).copied())
        else {
            return InlineCommand::KeepCall;
        };
        let (Some(body), Some(&n)) = (self.bodies.get(&g), self.sizes.get(&g)) else {
            return InlineCommand::KeepCall;
        };
        if n > self.max || self.taken + n > self.max * INLINE_GROWTH {
            return InlineCommand::KeepCall;
        }
        self.taken += n;
        self.done.push(g);
        InlineCommand::Inline {
            callee: Cow::Borrowed(body),
            // The body is the callee's finished one: its own calls were considered already.
            visit_callee: false,
        }
    }
}
