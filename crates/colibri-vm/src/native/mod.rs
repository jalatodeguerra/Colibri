//! The native tier: hot chunks compiled to machine code with Cranelift (cranelift-plan.md).
//!
//! The compiled code is a faster way to run the same chunk. It uses the VM's own frame, register
//! window and pc, and it hands the frame back to the interpreter when it meets anything it does
//! not do (an unsupported instruction, an overflow, a call to a function that is not compiled, the
//! end of a budget slice). Nothing here changes what a program means.
//!
//! # The rules this module keeps
//!
//! * **What compiled code assumes of the layout is checked, and nothing else is assumed.**
//!   Compiled code addresses three things by offset or by type:
//!   - [`NativeCtx`], `FastSlot`, [`NativeRec`] and the leaf loops' `LeafArgs` (all `repr(C)`,
//!     ours): `field!` takes each offset with `offset_of!`, checks the field's exact type at
//!     compile time and gives the access the width of that type (`abi::Field`). Scratch slots
//!     are bounds-checked when the code is made (`scratch_off`), and a chunk with more registers
//!     than slots is not compiled.
//!   - The functions it calls (the helpers of `helpers.rs`, another compiled chunk's entry): the
//!     signature of a call is made from the Rust type of the function (`abi`), never written by
//!     hand.
//!   - `Value`, `Rc` and the objects and lists in the heap: only through the probed [`layout`],
//!     which builds each shape once and reads it back through the offsets, and without a match
//!     native code is compiled with every access to a register in memory a helper's. The tag test
//!     of a register is what makes an inline read or write of a scalar sound; a register is
//!     otherwise read and written by the helpers, which test the tag. (`leaf_lower.rs`: the loops
//!     of leaf closures read and write the scalar variants of `Value` only.)
//! * **Scalars in variables.** A register whose kind the analysis proves ([`analysis`]) lives in a
//!   Cranelift variable; it is written back to the frame only when native code leaves (an exit) or
//!   calls (the arguments), and only the registers it defined and that are still live.
//! * **Three statuses.** `RETURNED` (the frame popped, its result delivered), `EXIT` (nothing of
//!   the instruction at the frame's pc was done: the interpreter runs it again) and `THROW` (a
//!   helper finished its instruction and failed: the pending `Ctl` waits in [`NativeCtx`], the
//!   frame's pc is past the instruction, and the interpreter throws it once every native frame is
//!   gone).
//! * **The budget** is a Cranelift variable while native code runs; it is stored before every
//!   helper that reads or charges it and whenever native code leaves, and a charge that would end
//!   the window exits first (the interpreter then charges it and runs the safepoint).
//! * **Panics** never cross native frames: each helper catches them, and the entry point re-raises
//!   one once the native frames are gone.
//! * **Compile memory** is not the program's: compiling runs with no memory account current.
//!
//! `unsafe` lives in this module and is commented where it is used.

/// A field that compiled code loads or stores (`abi::Field`), with what compiled code assumes of
/// it checked by the compiler: `$t` is the field's exact type (a mismatch is a type error), and
/// the width of every access is the `abi::AbiTy` of that type (a type without one is a compile
/// error), taken by `Field::load` and `Field::store`. A field whose type changes stops the build
/// here and not in the machine code. `[$t; $n]`: the first element of an array field.
macro_rules! field {
    ($s:ty, $f:ident : [$t:ty; $n:expr]) => {{
        const _: fn(&$s) -> &[$t; $n] = |s| &s.$f;
        $crate::native::abi::Field {
            off: std::mem::offset_of!($s, $f) as i32,
            ty: <$t as $crate::native::abi::AbiTy>::TY,
        }
    }};
    ($s:ty, $f:ident : $t:ty) => {{
        const _: fn(&$s) -> &$t = |s| &s.$f;
        $crate::native::abi::Field {
            off: std::mem::offset_of!($s, $f) as i32,
            ty: <$t as $crate::native::abi::AbiTy>::TY,
        }
    }};
}

mod abi;
mod analysis;
#[cfg(test)]
mod driver;
mod helpers;
mod jit;
#[cfg(target_os = "macos")]
mod jit_mac;
#[cfg(windows)]
mod jit_win;
pub(crate) mod layout;
pub(crate) mod leaf_lower;
mod lower;

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use colibri_core::ctl::Ctl;
use colibri_core::value::Value;

use crate::bytecode::{Chunk, Op};
use crate::fiber::VmFiber;
use crate::machine::Machine;

use crate::machine::{NativeMode, NativeStats};

/// Chunks with more instructions or registers than this are never compiled (register allocation
/// time grows faster than linearly).
pub(crate) const MAX_CODE: usize = 2048;
pub(crate) const MAX_REGS: usize = 256;
/// Calls and loop trips of a chunk before `auto` compiles it.
pub(crate) const THRESHOLD: u32 = 1000;
/// How many deopt exits (an unsupported instruction, a tag that was not the one expected) a
/// compiled chunk may have before it is left to the interpreter for good. Budget, slice and
/// call exits do not count: thread tasks end a slice every 4,096 steps.
const DEOPT_LIMIT: u32 = 64;
/// Compiled code per machine, in bytes: the arena reserved for it.
const CODE_CAP: usize = 8 << 20;
/// Extra compilations of one chunk that add an entry point to it.
const MAX_COMPILES: u8 = 4;

/// What native code returns to whoever entered it.
pub(crate) const EXIT: u32 = 0;
pub(crate) const THROW: u32 = 1;
pub(crate) const RETURNED: u32 = 2;

/// The entry index of the scalar entry of a compiled chunk (`NativeCode::fast`): a caller in
/// native code passes it, with the arguments in machine registers.
pub(crate) const FAST_ENTRY: u32 = 0x7fff_fffe;
/// Most parameters a chunk's scalar entry takes (the others would travel on the machine stack).
pub(crate) const MAX_FAST_PARAMS: usize = 3;

/// The machine function of a compiled chunk: the context, the entry (an index into `entries`, or
/// `FAST_ENTRY`) and the scalar entry's arguments (raw payloads, unused by the other entries).
pub(crate) type NativeFn = unsafe extern "C" fn(*mut NativeCtx, u32, i64, i64, i64) -> u32;

/// What `rt_call` returns to native code.
pub(crate) const CALL_RETURNED: u32 = 0;
pub(crate) const CALL_RERUN: u32 = 1;
pub(crate) const CALL_EXITED: u32 = 2;
pub(crate) const CALL_THREW: u32 = 3;
pub(crate) const CALL_RETURNED_SCALAR: u32 = 4;

/// The kinds a native register can have (the lattice of the analysis, without its top).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum Kind {
    Unit = 1,
    Int = 2,
    Float = 3,
    Bool = 4,
}

impl Kind {
    pub(crate) fn from_u32(k: u32) -> Option<Kind> {
        Some(match k {
            1 => Kind::Unit,
            2 => Kind::Int,
            3 => Kind::Float,
            4 => Kind::Bool,
            _ => return None,
        })
    }

    /// The kind of a value, `None` for one that native code does not hold (boxed values, the
    /// other scalars).
    #[inline]
    pub(crate) fn of(v: &Value) -> Option<Kind> {
        match v {
            Value::Unit => Some(Kind::Unit),
            Value::Int(_) => Some(Kind::Int),
            Value::Float(_) => Some(Kind::Float),
            Value::Bool(_) => Some(Kind::Bool),
            _ => None,
        }
    }

    /// The raw bits of a value of this kind.
    #[inline]
    pub(crate) fn bits(self, v: &Value) -> i64 {
        match (self, v) {
            (Kind::Int, Value::Int(x)) => *x,
            (Kind::Float, Value::Float(x)) => x.to_bits() as i64,
            (Kind::Bool, Value::Bool(b)) => i64::from(*b),
            _ => 0,
        }
    }

    /// The value of this kind that has these bits.
    #[inline]
    pub(crate) fn value(self, bits: i64) -> Value {
        match self {
            Kind::Unit => Value::Unit,
            Kind::Int => Value::Int(bits),
            Kind::Float => Value::Float(f64::from_bits(bits as u64)),
            Kind::Bool => Value::Bool(bits & 1 != 0),
        }
    }
}

/// A native frame record: a compiled callee that was entered through the scalar entry has no VM
/// `Frame` until something looks at the frames (`materialise`). The record has what the frame
/// would be made of: the call site (the caller's pc, the result register and the window offset
/// all come from its `CallDesc`, and so does the function: its chunk is the function table's) and
/// the callee's absolute window base. `repr(C)`: native code writes the fields by offset.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct NativeRec {
    /// The address of the call site's `CallDesc`, kept alive by the caller's code.
    pub desc: usize,
    /// The callee's window base, an absolute register index.
    pub base: usize,
}

/// Records a context starts with (a nested activation takes the machine's spare buffer).
const REC_START: usize = 256;

/// The context that native code gets: raw pointers to the machine and the fiber (no Rust
/// reference lives across native code), the budget counter, and a scratch area through which
/// native code and helpers pass raw payloads. `repr(C)`: native code addresses the leading
/// fields by offset.
#[repr(C)]
pub(crate) struct NativeCtx {
    machine: *mut Machine,
    fiber: *mut VmFiber,
    /// The budget counter (`machine.core.budget.left`) for as long as native code runs: copied
    /// in when the activation begins and back when it ends (`run_native`), so that native code
    /// reads and writes it with one access. Whatever else reads the machine's counter meanwhile
    /// (`rt_check_hooks`) is given it first.
    left: i64,
    /// Whether `Drop` hooks left panics to fold (cannot change while only native code runs).
    hooks_pending: u64,
    /// The exit that the last `EXIT` or `THROW` return describes (an index into the table of
    /// the code that returned it).
    exit_idx: u64,
    /// Whether the exit that `exit_idx` names left its frame after a call that had been made (the
    /// frame is the one below the frame that was settled last: see `settle`).
    exit_after_call: u64,
    /// Test instrumentation (`native-test-env`): instructions started, the countdown to the next
    /// forced exit, and the distance between forced exits (0: none).
    insns: u64,
    stress_left: i64,
    stress_every: i64,
    /// The shadow stack of native frame records: `rec_buf` is its start, `rec_top` the next free
    /// record (native code pushes by storing there and raising it), and `rec_limit` the end of
    /// the room a push may use: the buffer's, and what the depth limit leaves
    /// (`refresh_limit`). The records are the frames above the last real one: empty means that
    /// the top frame is the VM's own.
    rec_buf: *mut NativeRec,
    rec_top: *mut NativeRec,
    rec_limit: *mut NativeRec,
    /// `fiber.regs.len()`, for the test that a callee's window is there. Native code writes
    /// registers only through helpers, which index the register file; the file never shrinks.
    regs_len: u64,
    /// The window base of the frame an activation began in (its first, a real frame), for code that
    /// was not entered through the scalar entry.
    entry_base: u64,
    /// The start of the register file (`fiber.regs`), for code that reads and writes registers in
    /// memory inline: register `r` of the frame whose window starts at `base` is the `Value` at
    /// `regs_ptr + (base + r) * 24`. The file moves when a frame is pushed (it grows), so this is
    /// made again after every helper (`guarded`, `refresh_limit`), and compiled code loads it at
    /// every access and never keeps it across a call.
    regs_ptr: *mut Value,
    /// The element buffer of one list that is held (iterated, or frozen), so that `ForListNext`
    /// reads its elements without a call: the identity of the list (the word of its `Value` that
    /// [`layout`] names, 0 for none), the buffer's start and its length. Set by `rt_hold_iter`
    /// (and by `rt_for_list_next` when it finds the list held and not noted), cleared by every
    /// `rt_unhold`; compiled code uses it only for a list register whose word is this one. See
    /// `ListObj::buffer` for why the pair stays true while the list is held.
    held_word: u64,
    held_ptr: *const Value,
    held_len: u64,
    /// Whether the layout of `Value` was probed and is the one assumed (`layout::get`): the
    /// helpers read the word of a list only then.
    layout_ok: bool,
    scratch: [i64; SCRATCH],
    // Rust only from here on.
    /// The buffer of the records (`rec_buf` points into it).
    recs: Vec<NativeRec>,
    /// The index of the frame whose exit was written back last: when a frame leaves after the
    /// call of a callee that left, the frame is the one below.
    cursor: usize,
    /// Calls of the scalar entry made in this activation.
    fast_calls: u64,
    /// Of those, the direct calls of a function to itself (`native-test-env` code only).
    self_calls: u64,
    /// What a table entry (and a call site's copy of one) must be stamped with to be current
    /// (`Machine::fast_stamp`).
    stamp: u64,
    /// The native stack positions a call may be made from: `stack_lo` up to `stack_lo +
    /// stack_span` (half the budget either side of the fiber's base). Native code tests its own
    /// stack pointer before it calls through the scalar entry.
    /// Both are set when the context is made and never written again: compiled code loads them as
    /// read-only (`lower.rs`, `call`), which stays true only while that holds.
    stack_lo: u64,
    stack_span: u64,
    /// What the frame that returned last was an entry from Rust with.
    entry_value: Option<Value>,
    /// The failure a `THROW` carries.
    pending: Option<Ctl>,
    /// A Rust panic a helper caught.
    panic: Option<Box<dyn Any + Send>>,
}

/// Payload slots of the scratch area: one per register that is written back or loaded.
pub(crate) const SCRATCH: usize = MAX_REGS;

impl NativeCtx {
    fn new(machine: &mut Machine, fiber: &mut VmFiber) -> NativeCtx {
        let hooks_pending = u64::from(!machine.core.hook_panics.is_empty());
        #[cfg(feature = "native-test-env")]
        let stress_every = i64::from(machine.native.stress_every);
        #[cfg(not(feature = "native-test-env"))]
        let stress_every = 0;
        let stamp = machine.fast_stamp();
        let half = machine.native_stack_budget / 2;
        let stack_base = fiber.stack_base;
        let stack_lo = stack_base.saturating_sub(half);
        let stack_span = stack_base.saturating_add(half) - stack_lo;
        let left = machine.core.budget.left;
        // The buffer is not the program's memory. A nested activation (the spare is taken) makes
        // its own. It is taken before `machine_ptr` is made: a use of `machine` after that would
        // invalidate the pointer (Stacked Borrows).
        let mut recs = machine.native.spare.take().unwrap_or_default();
        let machine_ptr = std::ptr::from_mut(machine);
        if recs.is_empty() {
            colibri_core::mem::unaccounted(|| recs.resize(REC_START, NativeRec::default()));
        }
        let rec_buf = recs.as_mut_ptr();
        // Before the context takes its pointer to the fiber, for the same reason.
        let regs_ptr = fiber.regs.as_mut_ptr();
        let mut ctx = NativeCtx {
            left,
            rec_buf,
            rec_top: rec_buf,
            rec_limit: rec_buf,
            regs_len: 0,
            entry_base: 0,
            regs_ptr,
            held_word: 0,
            held_ptr: std::ptr::null(),
            held_len: 0,
            layout_ok: layout::get().is_some(),
            recs,
            hooks_pending,
            machine: machine_ptr,
            fiber: std::ptr::from_mut(fiber),
            exit_idx: 0,
            exit_after_call: 0,
            insns: 0,
            stress_left: stress_every,
            stress_every,
            scratch: [0; SCRATCH],
            cursor: 0,
            fast_calls: 0,
            self_calls: 0,
            stamp,
            stack_lo: stack_lo as u64,
            stack_span: stack_span as u64,
            entry_value: None,
            pending: None,
            panic: None,
        };
        // SAFETY: the pointers of `ctx` are those of the machine and the fiber just given.
        unsafe { helpers::refresh_limit(&mut ctx) };
        ctx
    }

    #[inline]
    pub(crate) fn put(&mut self, i: usize, bits: i64) {
        self.scratch[i] = bits;
    }

    #[inline]
    pub(crate) fn get(&self, i: usize) -> i64 {
        self.scratch[i]
    }
}

/// How an entry point of compiled code starts: the registers that are loaded (and tag-checked)
/// from the frame before the code runs.
#[derive(Debug)]
pub(crate) struct EntryDesc {
    pub pc: u32,
    pub preload: Box<[(u16, Kind)]>,
    /// Deopt exits of the activations that began here; past `DEOPT_LIMIT` this entry is no longer
    /// taken (the others still are).
    pub deopts: Cell<u32>,
}

/// What `rt_call` does for one `Call` instruction.
#[derive(Debug)]
pub(crate) struct CallDesc {
    /// The pc of the `Call`: while the callee runs, the caller's frame stands after it.
    pub pc: u32,
    pub f: u32,
    pub d: u16,
    pub base: u16,
    /// Expected scalar return `Kind` (`0` = leave in memory / unused; `1..=4` = `Kind`).
    pub ret_kind: u8,
    /// The registers at `base` and above that native code holds and the callee reads.
    pub flush: Box<[(u16, Kind)]>,
    /// The table's entry for the callee as of the last call through this site, and valid for as
    /// long as its stamp is the context's (`NativeCtx::stamp`). Only an entry whose signature is
    /// the one this call expects is kept here.
    pub cache: Cell<FastSlot>,
    /// The signature of the scalar entry this call expects (`fast_sig`), 0 when its arguments
    /// are not all held by native code (the call is then always made through `rt_call`).
    pub sig: u64,
}

/// Scalar registers flushed from `NativeCtx::scratch` into frame memory before a helper reads a
/// register slice or aggregate field list.
#[derive(Debug)]
pub(crate) struct FlushDesc {
    pub flush: Box<[(u16, Kind)]>,
}

/// What the driver does when native code returns `EXIT` or `THROW` through this exit.
#[derive(Debug)]
pub(crate) struct ExitDesc {
    /// The pc the frame goes on from (`u32::MAX`: leave it).
    pub pc: u32,
    /// An exit that counts against the chunk: a deopt (an unsupported instruction, a tag).
    pub deopt: bool,
    /// The registers to write back, in scratch order.
    pub flush: Box<[(u16, Kind)]>,
}

/// The scalar entry of a compiled function: its parameters arrive in machine registers, and its
/// result leaves through the context's first scratch slot (the frame is still the VM's: the
/// caller pushes it, the callee pops it).
#[derive(Debug)]
pub(crate) struct FastInfo {
    /// What the entry was compiled for (`fast_sig`).
    pub sig: u64,
    /// The kinds of the parameters, to compile the chunk again with the same entry.
    pub params: Vec<Kind>,
    /// Deopt exits of frames that were entered here; past `DEOPT_LIMIT` the entry is not used.
    pub deopts: Cell<u32>,
}

/// The signature of a scalar entry: the number of parameters, the kind of each, the kind of the
/// result. Callers and callees compute it separately and the table compares them on every call.
pub(crate) fn fast_sig(params: &[Kind], ret: Kind) -> u64 {
    let mut sig = params.len() as u64;
    for (i, k) in params.iter().enumerate() {
        sig |= (*k as u64) << (4 + 4 * i);
    }
    sig | (ret as u64) << 32
}

/// The kind a value of the type `ty` has, when the type says it is one native code holds.
pub(crate) fn kind_of_ty(ty: &colibri_check::types::Ty) -> Option<Kind> {
    use colibri_check::types::{IntTy, Ty};
    match ty {
        Ty::Int(IntTy::U64) => None,
        Ty::Int(_) => Some(Kind::Int),
        Ty::Float => Some(Kind::Float),
        Ty::Bool => Some(Kind::Bool),
        Ty::Unit => Some(Kind::Unit),
        _ => None,
    }
}

/// What the analysis needs to know of a function that a chunk calls.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FnSig {
    /// The parameter count: a call reads only that many registers.
    pub arity: u16,
    /// The kind the type says its result has (a prediction: the call checks it).
    pub ret: Option<Kind>,
    /// Whether the function may write back `r0` on return (`mut self` or mutable first param),
    /// excluding it from register-only fast calls.
    pub mut_r0: bool,
}

/// One entry of the table of scalar entries, indexed by function number: what a call needs to
/// push the callee's frame and enter it. `stamp` is the machine's epoch plus one when the entry
/// is valid for the program that is loaded now, and 0 when it is empty.
#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
pub(crate) struct FastSlot {
    pub stamp: u64,
    pub sig: u64,
    pub func: usize,
    /// Steps a call charges (the call's and the callee's first `Step`).
    pub steps: i64,
    /// The pc the callee's frame starts at.
    pub start: u32,
    /// The registers of the callee's window.
    pub nregs: u32,
}

// Compiled code reads a call site's `CallDesc::cache` (a `Cell<FastSlot>`) as a `FastSlot`.
const _: () = assert!(
    std::mem::size_of::<Cell<FastSlot>>() == std::mem::size_of::<FastSlot>()
        && std::mem::align_of::<Cell<FastSlot>>() == std::mem::align_of::<FastSlot>()
);

/// A compiled chunk: its machine code, and the tables that the code refers to by index or by
/// address (each descriptor is boxed, so its address is stable).
pub(crate) struct NativeCode {
    pub func: NativeFn,
    /// The scalar entry, when the chunk has one that may be used.
    pub fast: Option<FastInfo>,
    /// The number of the function that this code calls by its own machine function (a direct
    /// self-call, see `lower::SelfCall`), when it does. Such code is run only while its chunk is
    /// the function table's (`Machine::direct_self_runs`).
    pub direct_self: Option<u32>,
    #[allow(clippy::vec_box)] // the boxes keep the addresses native code holds
    pub entries: Vec<Box<EntryDesc>>,
    pub exits: Vec<ExitDesc>,
    /// Kept alive: native code holds their addresses.
    #[allow(clippy::vec_box)]
    pub _calls: Vec<Box<CallDesc>>,
    /// Kept alive: native code holds their addresses.
    #[allow(clippy::vec_box)]
    pub _flushes: Vec<Box<FlushDesc>>,
    /// Entries the compiler found not worth having (they leave at once): not asked for again.
    pub refused: RefCell<Vec<u32>>,
    /// The kinds each entry was compiled for, to compile again with one more entry.
    pub snapshots: Vec<(u32, Vec<Option<Kind>>)>,
    /// Keeps the machine code alive: the module is freed when the last chunk of its generation
    /// (and every running activation) lets go. `None` only in the driver tests, whose "native
    /// code" is Rust.
    _jit: Option<Rc<jit::JitHandle>>,
}

impl std::fmt::Debug for NativeCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "NativeCode({} entries, {} exits)",
            self.entries.len(),
            self.exits.len()
        )
    }
}

impl NativeCode {
    /// The entry index for `pc`, when the code has one and may still be entered.
    #[inline]
    pub(crate) fn entry_at(&self, pc: u32) -> Option<u32> {
        self.entries
            .iter()
            .position(|e| e.pc == pc && e.deopts.get() <= DEOPT_LIMIT)
            .map(|i| i as u32)
    }

    /// Whether the code has (or was told it should not have) an entry at `pc`, taken or not.
    fn knows(&self, pc: u32) -> bool {
        self.entries.iter().any(|e| e.pc == pc) || self.refused.borrow().contains(&pc)
    }
}

/// Where a chunk stands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Phase {
    Cold,
    /// Declined (too big, a conflict the analysis does not handle, or the compiler failed):
    /// never tried again.
    Failed,
}

/// What a chunk keeps for the native tier (`Chunk::native`). Counters are in `Cell`s, so they
/// cover closures, initialisers and the script too.
#[derive(Debug)]
pub(crate) struct ChunkNative {
    pub hot: Cell<u32>,
    pub phase: Cell<Phase>,
    pub compiles: Cell<u8>,
    pub has_code: Cell<bool>,
    /// Set once, by the call helper, when compiled code called this chunk and found no code for it
    /// (the call left native code, ran in the interpreter and came back by a new entry: far more
    /// than the call costs). `auto` then compiles the chunk even without a loop, so that the
    /// call stays in native code (`want_for_native_caller`).
    pub wanted: Cell<bool>,
    /// The tier declined the chunk in `auto` only because it has no loop, no recursion and no
    /// native caller yet (`native_may_compile`), so a native caller may reopen it
    /// (`want_for_native_caller`); not set for any other reason to decline.
    pub unprofitable: Cell<bool>,
    /// Loop/entry PCs that will never run natively again (refused, hit `DEOPT_LIMIT`, or
    /// declined after `MAX_COMPILES`), checked in O(1) without borrowing `code`.
    pub dead_pcs: Cell<[u32; 8]>,
    pub dead_len: Cell<u8>,
    pub dead_extra: RefCell<Vec<u32>>,
    pub code: RefCell<Option<Rc<NativeCode>>>,
    /// By pc, a bit set where the compiler's types say the inline path of the instruction would
    /// mostly fail (a copy of a string, the overwrite of an object whose release runs a hook:
    /// `compile::Hint`). Lowering for `auto` leaves those instructions to their helper, which
    /// `Worth` then charges as the call it is.
    pub unlikely: Box<[u64]>,
    /// By pc, a bit set of the instructions that let go of a value whose release may run a hook
    /// (`compile::Hint::Hook`): `Worth` charges them as much as an exit.
    pub hooks: Box<[u64]>,
}

/// Compiled code called `chunk` and it has no code: marks it as worth compiling in `auto` (once),
/// and, when the tier declined it only for being a function with no loop and no recursion (what
/// nothing but a call from native code makes worth compiling: `ChunkNative::unprofitable`), gives
/// it another chance. A chunk declined for any other reason (too big, a debug chunk, the compiler
/// refused it) stays declined.
pub(crate) fn want_for_native_caller(chunk: &Chunk) {
    let n = &chunk.native;
    if n.wanted.replace(true) {
        return;
    }
    if n.phase.get() == Phase::Failed && n.unprofitable.replace(false) && !n.has_code.get() {
        n.phase.set(Phase::Cold);
        n.hot.set(THRESHOLD - 1);
    }
}

impl Default for ChunkNative {
    fn default() -> Self {
        ChunkNative {
            hot: Cell::new(0),
            phase: Cell::new(Phase::Cold),
            compiles: Cell::new(0),
            has_code: Cell::new(false),
            wanted: Cell::new(false),
            unprofitable: Cell::new(false),
            dead_pcs: Cell::new([0; 8]),
            dead_len: Cell::new(0),
            dead_extra: RefCell::new(Vec::new()),
            code: RefCell::new(None),
            unlikely: Box::new([]),
            hooks: Box::new([]),
        }
    }
}

impl ChunkNative {
    /// The state of a new chunk whose instructions have the hints `hints` (by pc).
    pub(crate) fn with_inline(hints: &[crate::compile::Hint]) -> ChunkNative {
        use crate::compile::Hint;
        let bits = |want: fn(Hint) -> bool| {
            let mut set = vec![0u64; hints.len().div_ceil(64)];
            for (pc, _) in hints.iter().enumerate().filter(|(_, h)| want(**h)) {
                set[pc / 64] |= 1 << (pc % 64);
            }
            set.into_boxed_slice()
        };
        ChunkNative {
            unlikely: bits(|h| h != Hint::Likely),
            hooks: bits(|h| h == Hint::Hook),
            ..ChunkNative::default()
        }
    }

    fn bit(set: &[u64], pc: usize) -> bool {
        set.get(pc / 64).is_some_and(|w| w & (1 << (pc % 64)) != 0)
    }

    /// Whether the inline path of the instruction at `pc` is worth emitting (see `unlikely`).
    pub(crate) fn inline_likely(&self, pc: usize) -> bool {
        !Self::bit(&self.unlikely, pc)
    }

    /// Whether the instruction at `pc` lets go of a value whose release may run a hook (see
    /// `hooks`).
    pub(crate) fn may_run_hook(&self, pc: usize) -> bool {
        Self::bit(&self.hooks, pc)
    }

    #[inline(always)]
    fn is_dead_pc(&self, pc: u32) -> bool {
        let len = self.dead_len.get();
        if len == 0 {
            return false;
        }
        let pcs = self.dead_pcs.get();
        let count = (len as usize).min(pcs.len());
        if pcs[..count].contains(&pc) {
            return true;
        }
        if len as usize > pcs.len() {
            return self.dead_extra.borrow().contains(&pc);
        }
        false
    }

    #[cold]
    fn mark_dead_pc(&self, pc: u32) {
        let len = self.dead_len.get() as usize;
        let mut pcs = self.dead_pcs.get();
        let count = len.min(pcs.len());
        if pcs[..count].contains(&pc) {
            return;
        }
        if len < pcs.len() {
            pcs[len] = pc;
            self.dead_pcs.set(pcs);
            self.dead_len.set((len + 1) as u8);
        } else {
            self.dead_len.set((pcs.len() + 1) as u8);
            let mut extra = self.dead_extra.borrow_mut();
            if !extra.contains(&pc) {
                extra.push(pc);
            }
        }
    }
}

/// What the machine keeps for the native tier.
pub(crate) struct NativeState {
    pub mode: NativeMode,
    /// The current generation of machine code (one module per loaded program).
    jit: Option<Rc<jit::JitHandle>>,
    /// Compilation turned itself off (the platform refused).
    off: bool,
    /// The code arena of this generation is full: a new generation (a reload) starts again.
    full: bool,
    /// Why the compiler declined the last chunk it declined (for reports and tests).
    pub last_decline: Option<String>,
    /// Whether `auto` leaves a chunk to the interpreter when compiled code would not be faster
    /// (see `lower::Worth`). On unless a test that is about something else turns it off.
    pub cost_gate: bool,
    /// Whether compiled code reads and writes registers in memory (tags, scalar payloads, the
    /// buffer of a held list) inline. On, unless a test turns it off to compare with the helpers
    /// (`set_native_inline`); it is also off when the layout probe failed (`layout::get`).
    pub inline: bool,
    /// The scalar entries of the functions of the loaded program, by function number, filled as
    /// calls ask for them (`Machine::fast_fill`) and emptied when the program changes.
    pub fast: Vec<FastSlot>,
    /// Counts the changes to what the table says (an entry's code replaced or no longer to be
    /// used, the program changed): every entry and every call site's copy made before is stale.
    pub fast_gen: u32,
    pub stats: NativeStats,
    /// A buffer of native frame records for the next activation (see `NativeCtx::recs`).
    pub spare: Option<Vec<NativeRec>>,
    /// Activations of native code that are running on this machine (a `Drop` hook's run inside a
    /// helper nests one in another). While one is, no chunk's code is replaced (`native_enter`).
    pub active: u32,
    /// Compile with the test instrumentation (an instruction counter, forced exits).
    #[cfg(feature = "native-test-env")]
    pub instrument: bool,
    /// Force an exit every this many instructions of native code (0: never).
    #[cfg(feature = "native-test-env")]
    pub stress_every: u32,
}

#[cfg(feature = "native-test-env")]
mod totals {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    pub static COMPILED: AtomicU64 = AtomicU64::new(0);
    pub static ENTRIES: AtomicU64 = AtomicU64::new(0);
    pub static EXITS: AtomicU64 = AtomicU64::new(0);
    pub static DEOPTS: AtomicU64 = AtomicU64::new(0);
    pub static DECLINED: AtomicU64 = AtomicU64::new(0);
    pub static INSNS: AtomicU64 = AtomicU64::new(0);
    pub static FAST_CALLS: AtomicU64 = AtomicU64::new(0);
    pub static SELF_CALLS: AtomicU64 = AtomicU64::new(0);
    pub static PANICKED: AtomicU64 = AtomicU64::new(0);
    pub static LEAF_COMPILED: AtomicU64 = AtomicU64::new(0);
    pub static LEAF_NATIVE: AtomicU64 = AtomicU64::new(0);
    pub static JIT_MODULES: AtomicU64 = AtomicU64::new(0);

    pub fn add(s: &super::NativeStats) {
        COMPILED.fetch_add(s.compiled, Relaxed);
        ENTRIES.fetch_add(s.entries, Relaxed);
        EXITS.fetch_add(s.exits, Relaxed);
        DEOPTS.fetch_add(s.deopts, Relaxed);
        DECLINED.fetch_add(s.declined, Relaxed);
        INSNS.fetch_add(s.insns, Relaxed);
        FAST_CALLS.fetch_add(s.fast_calls, Relaxed);
        SELF_CALLS.fetch_add(s.self_calls, Relaxed);
        PANICKED.fetch_add(s.panicked, Relaxed);
        LEAF_COMPILED.fetch_add(s.leaf_compiled, Relaxed);
        LEAF_NATIVE.fetch_add(s.leaf_native, Relaxed);
        JIT_MODULES.fetch_add(s.jit_modules, Relaxed);
    }
}

/// With `native-test-env`, every machine adds its counters to process-wide totals when it goes, so
/// that a test suite can say how much of what it ran was native.
#[cfg(feature = "native-test-env")]
impl Drop for NativeState {
    fn drop(&mut self) {
        totals::add(&self.stats);
    }
}

/// The counters of all machines dropped so far in this process (`native-test-env` only; zero
/// otherwise).
#[doc(hidden)]
pub fn native_totals() -> NativeStats {
    #[cfg(feature = "native-test-env")]
    {
        use std::sync::atomic::Ordering::Relaxed;
        NativeStats {
            compiled: totals::COMPILED.load(Relaxed),
            entries: totals::ENTRIES.load(Relaxed),
            exits: totals::EXITS.load(Relaxed),
            deopts: totals::DEOPTS.load(Relaxed),
            declined: totals::DECLINED.load(Relaxed),
            insns: totals::INSNS.load(Relaxed),
            fast_calls: totals::FAST_CALLS.load(Relaxed),
            self_calls: totals::SELF_CALLS.load(Relaxed),
            panicked: totals::PANICKED.load(Relaxed),
            leaf_compiled: totals::LEAF_COMPILED.load(Relaxed),
            leaf_native: totals::LEAF_NATIVE.load(Relaxed),
            jit_modules: totals::JIT_MODULES.load(Relaxed),
        }
    }
    #[cfg(not(feature = "native-test-env"))]
    NativeStats::default()
}

impl NativeState {
    /// A machine starts with the native tier off. With the `native-test-env` feature (the test
    /// suites' only), `COLIBRI_TEST_NATIVE` (`always`, `auto` or `off`) sets the mode instead, to
    /// run everything a suite has natively. It is a test hook, not a setting: the command line
    /// has `--native` and embedders have `VmBuilder::native`; the library reads no environment
    /// variable otherwise.
    pub(crate) fn from_env() -> NativeState {
        #[cfg(feature = "native-test-env")]
        let mode = match std::env::var("COLIBRI_TEST_NATIVE").as_deref() {
            Ok("always") => NativeMode::Always,
            Ok("auto") => NativeMode::Auto,
            _ => NativeMode::Off,
        };
        #[cfg(not(feature = "native-test-env"))]
        let mode = NativeMode::Off;
        // `COLIBRI_TEST_NATIVE_STRESS=n` forces an exit every n native instructions (exit stress).
        #[cfg(feature = "native-test-env")]
        let stress_every = std::env::var("COLIBRI_TEST_NATIVE_STRESS")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0);
        NativeState {
            mode,
            jit: None,
            off: false,
            full: false,
            last_decline: None,
            cost_gate: true,
            inline: true,
            fast: Vec::new(),
            fast_gen: 0,
            stats: NativeStats::default(),
            spare: None,
            active: 0,
            // Code is instrumented when a suite asks for native code through the environment.
            #[cfg(feature = "native-test-env")]
            instrument: mode != NativeMode::Off || stress_every > 0,
            #[cfg(feature = "native-test-env")]
            stress_every,
        }
    }
}

impl NativeState {
    /// A program was loaded or patched in: its chunks belong to a new generation of code, and
    /// the old module is freed once nothing that runs it is left.
    pub(crate) fn new_generation(&mut self) {
        // Native activations never span a reload: code that runs holds records and call sites of
        // the program it began in, and calls its own function by its own machine function, and a
        // record's frame is made with the chunk that the function table holds. Checked in every
        // build (a host function has `&mut Machine` and could patch under native code); it costs
        // one compare per load or patch.
        assert_eq!(
            self.active, 0,
            "a program was loaded or patched while native code runs"
        );
        self.jit = None;
        self.full = false;
        self.forget_fast();
    }

    /// Empties the table of scalar entries: what it holds belongs to code tables that are gone.
    pub(crate) fn forget_fast(&mut self) {
        self.fast.clear();
        self.fast_gen = self.fast_gen.wrapping_add(1);
    }
}

/// What the interpreter does after it offered a frame to native code.
pub(crate) enum Enter {
    /// Not entered: go on interpreting.
    Stay,
    /// Native code returned or exited: reload the top frame.
    Resume,
    /// The entry frame of this `exec` returned this value.
    Done(Value),
    /// Throw this.
    Throw(Ctl),
}

/// Whether the chunk has a loop (a back edge).
fn has_loop(chunk: &Chunk) -> bool {
    let ops: Vec<crate::bytecode::Op> =
        chunk.real_code().iter().map(std::cell::Cell::get).collect();
    (0..ops.len()).any(|pc| analysis::landing(&ops, pc, &ops[pc]).is_some())
}

/// Whether the chunk calls itself directly (`Op::Call` targeting `chunk.fn_id`).
fn has_self_call(chunk: &Chunk) -> bool {
    let Some(self_id) = chunk.fn_id else {
        return false;
    };
    chunk.real_code().iter().any(|cell| {
        matches!(
            cell.get(),
            Op::Call { site, .. }
                if matches!(
                    chunk.sites.get(usize::from(site)),
                    Some(crate::bytecode::Site::Call(f)) if *f == self_id
                )
        )
    })
}

/// Whether `chunk` may write back `r0` to its caller on return (`mut self` or mutable first
/// parameter).
#[inline]
pub(crate) fn mutates_r0(chunk: &Chunk) -> bool {
    let body = &chunk.body;
    body.param_count > 0 && (body.mutates_self || body.locals.first().is_some_and(|l| l.mutable))
}

/// Whether an instruction is one that native code enters at (a function start or a loop head):
/// only for the counter's sake.
#[inline]
pub(crate) fn start_pc(chunk: &Chunk) -> u32 {
    u32::from(matches!(chunk.code[0].get(), Op::Step { .. }))
}

impl Machine {
    /// Sets the native tier's mode. Takes effect for chunks that run afterwards. Without the
    /// `native` feature this module is not built and the mode does nothing.
    pub fn set_native(&mut self, mode: NativeMode) {
        self.native.mode = mode;
    }

    /// Turns inline access to registers in memory off (`false`) or on, for code compiled from now
    /// on: the helpers alone must give the same results (tests compare the two).
    #[doc(hidden)]
    pub fn set_native_inline(&mut self, on: bool) {
        self.native.inline = on;
    }

    /// Turns the cost model of `auto` off (`false`) or on: tests of the hotness path use programs
    /// that the model would leave to the interpreter.
    #[doc(hidden)]
    pub fn set_native_cost_gate(&mut self, on: bool) {
        self.native.cost_gate = on;
    }

    /// Test instrumentation of code compiled from now on (`native-test-env` only): count the
    /// instructions native code starts (`NativeStats::insns`).
    #[doc(hidden)]
    #[cfg(feature = "native-test-env")]
    pub fn set_native_instrument(&mut self, on: bool) {
        self.native.instrument = on || self.native.stress_every > 0;
    }

    /// Exit stress (`native-test-env` only): native code compiled from now on leaves for the
    /// interpreter, at the instruction it is about to run, every `every` instructions (0: never),
    /// counted across the frames of one entry. Observable behaviour must not change.
    #[doc(hidden)]
    #[cfg(feature = "native-test-env")]
    pub fn set_native_stress(&mut self, every: u32) {
        self.native.stress_every = every;
        self.native.instrument |= every > 0;
    }

    /// Why the compiler declined the last chunk it declined.
    #[doc(hidden)]
    pub fn native_last_decline(&self) -> Option<&str> {
        self.native.last_decline.as_deref()
    }

    /// The counters of the native tier.
    #[doc(hidden)]
    pub fn native_stats(&self) -> NativeStats {
        self.native.stats
    }

    /// Whether the frame the loop stands in (`chunk`, at `pc`) needs `native_enter`. The common case,
    /// a chunk that is not hot yet (or never will be), costs a few loads and no store of the
    /// loop's state.
    #[inline(always)]
    pub(crate) fn native_wants(&self, chunk: &Chunk, pc: usize, back_edge: bool) -> bool {
        // A chunk the tier gave up on (the steady state of everything that stays interpreted)
        // costs one load and one branch at each call and back edge; the rest is out of line, so
        // that the dispatch loop does not carry it at every site.
        if chunk.native.phase.get() == Phase::Failed {
            return false;
        }
        self.native_wants_slow(chunk, pc, back_edge)
    }

    #[inline(never)]
    fn native_wants_slow(&self, chunk: &Chunk, pc: usize, back_edge: bool) -> bool {
        let n = &chunk.native;
        if self.native.mode == NativeMode::Off
            || self.native.off
            || self.native.full
            || self.debug.is_some()
            || self.rc.is_some()
            || self.profiler.is_some()
            || (!back_edge && pc != start_pc(chunk) as usize)
        {
            return false;
        }
        if !n.has_code.get() {
            if self.native.mode == NativeMode::Auto && n.hot.get() < THRESHOLD - 1 {
                n.hot.set(n.hot.get() + 1);
                return false;
            }
            return true;
        }
        !n.is_dead_pc(pc as u32)
    }

    /// Offers the top frame, which stands at a function start or has just taken a loop's back
    /// edge, to native code: counts, compiles when hot, and runs it when it can.
    #[inline(never)]
    pub(crate) fn native_enter(&mut self, fiber: &mut VmFiber, back_edge: bool) -> Enter {
        let (chunk, pc) = {
            let top = fiber.frames.last().expect("a frame");
            (Rc::clone(&top.chunk), top.pc)
        };
        if chunk.native.phase.get() == Phase::Failed {
            return Enter::Stay;
        }
        let mode = self.native.mode;
        if mode == NativeMode::Off
            || self.native.off
            || self.native.full
            || self.debug.is_some()
            || self.rc.is_some()
            || self.profiler.is_some()
            || (!back_edge && pc != start_pc(&chunk))
        {
            return Enter::Stay;
        }
        let n = &chunk.native;
        let code = n.code.borrow().clone();
        if let Some(code) = &code {
            // Code that calls its own function by its own machine function is for the program it
            // was compiled in: a frame of a chunk that a reload replaced (a parked coroutine's)
            // goes on in the interpreter, whose calls of that function run the new body.
            if !self.direct_self_runs(&chunk, code) {
                n.mark_dead_pc(pc);
                return Enter::Stay;
            }
            if let Some(entry) = code.entry_at(pc) {
                return self.run_native(fiber, code, entry);
            }
            // An entry that was refused, or that deopts too often, is not asked for again.
            if code.knows(pc) {
                n.mark_dead_pc(pc);
                return Enter::Stay;
            }
        }
        // Code that may be running below this interpreter (it runs inside a helper of an activation
        // that is live: a `Drop` hook) is not compiled again now. A callee entered through the
        // scalar entry holds no count of its code, so the code would be freed under it (its call
        // sites, exits and flushes are descriptors of that code), and its exits are read from the
        // chunk's code. The entry is asked for again when no activation is live.
        if code.is_some() && self.native.active > 0 {
            return Enter::Stay;
        }
        // Hotness: calls and back edges of the chunk.
        let hot = n.hot.get().saturating_add(1);
        n.hot.set(hot);
        if mode == NativeMode::Auto && hot < THRESHOLD {
            return Enter::Stay;
        }
        if n.compiles.get() >= MAX_COMPILES {
            n.mark_dead_pc(pc);
            return Enter::Stay;
        }
        // Compiling is not the program's work: what it allocates (the analysis, the descriptors,
        // the module) is outside the program's memory account, so that when it happens cannot
        // decide whether a program stays under its limit.
        let tier_up = colibri_core::mem::unaccounted(|| {
            if self.profiler.is_some() {
                // Not a verdict on the chunk: the profiler may be gone when it is hot again.
                return None;
            }
            if !self.native_may_compile(&chunk) {
                n.phase.set(Phase::Failed);
                // Declined only for what a native caller can change?
                n.unprofitable.set(self.native_can_compile(&chunk));
                self.native.stats.declined += 1;
                return None;
            }
            n.compiles.set(n.compiles.get() + 1);
            match self.native_compile(fiber, &chunk, pc, code.as_deref()) {
                Some(new) => {
                    let new = Rc::new(new);
                    // The code the table cached is replaced by this one.
                    if code.as_deref().is_some_and(|c| c.fast.is_some()) {
                        self.fast_stale();
                    }
                    *n.code.borrow_mut() = Some(Rc::clone(&new));
                    n.has_code.set(true);
                    Some(new)
                }
                None => {
                    self.native.stats.declined += 1;
                    match &code {
                        // The code we have keeps what it has; this entry is not worth one.
                        Some(c) => {
                            c.refused.borrow_mut().push(pc);
                            n.mark_dead_pc(pc);
                        }
                        None => n.phase.set(Phase::Failed),
                    }
                    None
                }
            }
        });
        match tier_up
            .as_ref()
            .and_then(|c| c.entry_at(pc).map(|e| (c, e)))
        {
            Some((code, entry)) => self.run_native(fiber, code, entry),
            None => {
                if let Some(c) = &tier_up
                    && c.knows(pc)
                {
                    n.mark_dead_pc(pc);
                }
                Enter::Stay
            }
        }
    }

    /// Whether `code` of `chunk` may be entered from the interpreter now. Code that makes direct
    /// self-calls (`NativeCode::direct_self`) may when `chunk` is still the table's chunk of its
    /// function, which a reload or a patch changes: the interpreter's call of that function from
    /// the old frame runs the new body, so the old code must not call itself. (Every other call of
    /// compiled code goes through the table, which is the new program's.) Nothing but this entry
    /// runs code of an older program: a callee is the table's.
    fn direct_self_runs(&self, chunk: &Rc<Chunk>, code: &NativeCode) -> bool {
        match code.direct_self {
            None => true,
            Some(f) => self
                .fns
                .get(f as usize)
                .and_then(|s| s.chunk.get())
                .is_some_and(|c| Rc::ptr_eq(c, chunk)),
        }
    }

    /// The code module of the current generation, made when there is none. `None` when the
    /// platform refuses (the tier is then off for good).
    pub(crate) fn native_jit(&mut self) -> Option<Rc<jit::JitHandle>> {
        if self.native.jit.is_none() {
            let handle = colibri_core::mem::unaccounted(|| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(jit::JitHandle::new)).ok()
            });
            match handle {
                Some(Ok(h)) => {
                    self.native.stats.jit_modules += 1;
                    self.native.jit = Some(Rc::new(h));
                }
                _ => {
                    self.native.off = true;
                    return None;
                }
            }
        }
        self.native.jit.clone()
    }

    /// Whether `chunk` may be compiled at all.
    fn native_may_compile(&self, chunk: &Chunk) -> bool {
        self.native_can_compile(chunk)
            // A call from native code goes through a helper that costs more than the
            // interpreter's own call, and so does every entry from the interpreter: only a loop,
            // a recursive self-call or a callee that compiled code has called earns its compile
            // when the tier decides by itself (`always` is for tests). The last one is what keeps
            // a compiled loop that calls a small function from leaving native code at every call.
            && (self.native.mode != NativeMode::Auto
                || has_loop(chunk)
                || has_self_call(chunk)
                || chunk.native.wanted.get())
    }

    /// What `native_may_compile` asks apart from the profit: whether the chunk could be compiled
    /// in any mode.
    fn native_can_compile(&self, chunk: &Chunk) -> bool {
        chunk.verified_len != 0
            && chunk.debug.is_none()
            && !chunk.hidden
            && self.debug.is_none()
            && self.rc.is_none()
            && chunk.code.len() <= MAX_CODE
            && usize::from(chunk.nregs) <= MAX_REGS
    }

    /// Compiles `chunk` with an entry at `pc` (and at its function start), plus the entries of
    /// `previous` when the chunk is compiled again to add one. Runs with no memory account
    /// current: what the compiler allocates is not the program's.
    fn native_compile(
        &mut self,
        fiber: &VmFiber,
        chunk: &Rc<Chunk>,
        pc: u32,
        previous: Option<&NativeCode>,
    ) -> Option<NativeCode> {
        let top = fiber.frames.last()?;
        let base = top.base as usize;
        let window = &fiber.regs[base..base + usize::from(chunk.nregs)];
        let kinds: Vec<Option<Kind>> = window.iter().map(Kind::of).collect();
        let mut entries: Vec<(u32, Vec<Option<Kind>>)> = Vec::new();
        if let Some(p) = previous {
            entries.extend(p.snapshots.iter().cloned());
        }
        // Only the entry that is asked for, with the kinds the frame has at it: the function
        // start gets its own entry when a call asks for it (a parameter that a loop moved out of
        // has other kinds in the loop than it has at the start).
        if !entries.iter().any(|(p, _)| *p == pc) {
            entries.push((pc, kinds));
        }
        let refused: Vec<u32> = previous.map_or_else(Vec::new, |p| p.refused.borrow().clone());
        self.native_jit()?;
        let handle = Rc::clone(self.native.jit.as_ref()?);
        let sigs: Vec<FnSig> = self
            .fns
            .iter()
            .map(|s| FnSig {
                arity: u16::try_from(s.body.param_count).unwrap_or(u16::MAX),
                ret: kind_of_ty(&s.body.ret),
                mut_r0: s.body.param_count > 0
                    && (s.body.mutates_self || s.body.locals.first().is_some_and(|l| l.mutable)),
            })
            .collect();
        let fast = self.fast_request(chunk, pc, &entries, previous);
        #[cfg(feature = "native-test-env")]
        let instr = lower::Instrument {
            on: self.native.instrument,
            stress: self.native.stress_every > 0,
        };
        #[cfg(not(feature = "native-test-env"))]
        let instr = lower::Instrument::default();
        let result = colibri_core::mem::unaccounted(|| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                lower::compile(
                    chunk,
                    &handle,
                    &entries,
                    &refused,
                    &sigs,
                    fast.as_ref(),
                    instr,
                    // The layout of `Value` that inline access to registers in memory needs;
                    // none, and every such access is a helper's.
                    layout::get().filter(|_| self.native.inline),
                    self.native.mode == NativeMode::Auto && self.native.cost_gate,
                )
            }))
        });
        match result {
            Ok(Ok(code)) => {
                self.native.stats.compiled += 1;
                Some(code)
            }
            Ok(Err(lower::Declined::Full)) => {
                self.native.full = true;
                None
            }
            Ok(Err(lower::Declined::NotWorth(why))) => {
                self.native.last_decline = Some(format!("not worth compiling: {why}"));
                None
            }
            Ok(Err(lower::Declined::Other(why))) => {
                self.native.last_decline = Some(why);
                None
            }
            Err(_) => {
                // The compiler or the code loader panicked (the cache flush of an aarch64
                // sandbox, say): no native code for this machine.
                self.native.stats.panicked += 1;
                self.native.off = true;
                None
            }
        }
    }

    /// What the scalar entry of `chunk` would be, when it is a function that may have one: a
    /// plain function of up to `MAX_FAST_PARAMS` parameters whose parameters and result are of
    /// kinds native code holds. The parameters' kinds are those the frame has at a function
    /// start, or those of the entry that a recompile already carries.
    fn fast_request(
        &self,
        chunk: &Rc<Chunk>,
        pc: u32,
        entries: &[(u32, Vec<Option<Kind>>)],
        previous: Option<&NativeCode>,
    ) -> Option<lower::FastRequest> {
        let nparams = usize::from(chunk.nparams);
        if nparams > MAX_FAST_PARAMS || mutates_r0(chunk) {
            return None;
        }
        let f = self
            .fns
            .iter()
            .position(|s| s.chunk.get().is_some_and(|c| Rc::ptr_eq(c, chunk)))?;
        let body = &self.fns[f].body;
        let ret = kind_of_ty(&body.ret)?;
        let params: Vec<Kind> = match previous.and_then(|p| p.fast.as_ref()) {
            Some(info) => info.params.clone(),
            None if pc == start_pc(chunk) => {
                let (_, kinds) = entries.iter().find(|(p, _)| *p == pc)?;
                kinds
                    .get(..nparams)?
                    .iter()
                    .copied()
                    .collect::<Option<Vec<_>>>()?
            }
            None => return None,
        };
        Some(lower::FastRequest {
            params,
            ret,
            self_fn: f as u32,
        })
    }

    /// The table's entry for function `f`, made from its compiled chunk when it is not there
    /// (or is from another program). `None` when the function has no scalar entry that may be
    /// used: not compiled, no entry, or too many deopts.
    pub(crate) fn fast_fill(&mut self, f: usize) -> Option<FastSlot> {
        let stamp = self.fast_stamp();
        let slot = {
            let chunk = self.fns.get(f)?.chunk.get()?;
            let code = chunk.native.code.borrow();
            let code = code.as_ref()?;
            let info = code.fast.as_ref()?;
            let (mut steps, mut start) = (1i64, 0u32);
            if let Op::Step { n } = chunk.code[0].get() {
                steps += i64::from(n);
                start = 1;
            }
            if info.deopts.get() > DEOPT_LIMIT
                || start >= chunk.verified_len
                || chunk.hidden
                || chunk.debug.is_some()
                || mutates_r0(chunk)
            {
                return None;
            }
            FastSlot {
                stamp,
                sig: info.sig,
                func: code.func as usize,
                steps,
                start,
                nregs: u32::from(chunk.nregs),
            }
        };
        if self.native.fast.len() < self.fns.len() {
            self.native.fast.resize(self.fns.len(), FastSlot::default());
        }
        self.native.fast[f] = slot;
        Some(slot)
    }

    /// What a table entry has to match to be current: the epoch of the loaded program and the
    /// count of changes to the table. Never 0, which an empty entry has.
    #[inline]
    pub(crate) fn fast_stamp(&self) -> u64 {
        (1 << 63) | (u64::from(self.epoch) << 32) | u64::from(self.native.fast_gen)
    }

    /// Something the table says is no longer so (the code of an entry was replaced, or may not be
    /// entered any more): every entry, and every call site's copy of one, is made again when
    /// next asked for.
    pub(crate) fn fast_stale(&mut self) {
        self.native.fast_gen = self.native.fast_gen.wrapping_add(1);
    }

    /// Runs native code for the top frame from entry `entry`.
    fn run_native(&mut self, fiber: &mut VmFiber, code: &Rc<NativeCode>, entry: u32) -> Enter {
        self.native.stats.entries += 1;
        let code = Rc::clone(code);
        // Counted before the context takes its pointer to the machine.
        self.native.active += 1;
        let mut ctx = NativeCtx::new(self, fiber);
        let status = activate(&mut ctx, &code, entry);
        self.native.active -= 1;
        self.core.budget.left = ctx.left;
        self.native.stats.insns += ctx.insns;
        self.native.stats.fast_calls += ctx.fast_calls;
        self.native.stats.self_calls += ctx.self_calls;
        debug_assert!(
            ctx.rec_top == ctx.rec_buf,
            "an activation ended with native frame records that were not settled"
        );
        self.native.spare = Some(std::mem::take(&mut ctx.recs));
        // A panic a helper caught is re-raised whatever the status says (a failing tag check
        // reports a plain `EXIT`).
        if let Some(p) = ctx.panic.take() {
            self.native.stats.exits += 1;
            std::panic::resume_unwind(p);
        }
        match status {
            RETURNED => match ctx.entry_value.take() {
                Some(v) => Enter::Done(v),
                None => Enter::Resume,
            },
            THROW => {
                self.native.stats.exits += 1;
                match ctx.pending.take() {
                    Some(ctl) => Enter::Throw(ctl),
                    None => Enter::Resume,
                }
            }
            _ => {
                self.native.stats.exits += 1;
                Enter::Resume
            }
        }
    }
}

/// Runs the compiled code of the top frame of `ctx.fiber`, and, when it leaves with `EXIT` or
/// `THROW`, writes back what it held and sets the frame's pc (the frame that was on top when the
/// activation began, which is not the top one when a callee exited).
pub(crate) fn activate(ctx: &mut NativeCtx, code: &NativeCode, entry: u32) -> u32 {
    // SAFETY: `ctx.fiber` points at the fiber of the `exec` that is running native code; nothing
    // else uses it while native code runs.
    let frame_idx = unsafe { (*ctx.fiber).frames.len() - 1 };
    // SAFETY: `ctx.fiber` is valid for as long as `ctx` is used (native-01), and no other
    // reference to the fiber is live: the caller's are not used while `activate` runs.
    ctx.entry_base = u64::from(unsafe { &*ctx.fiber }.frames[frame_idx].base);
    // Compiled code reads and writes the registers of its frame in memory without a bounds check
    // (`lower.rs`, `reg_addr`): the window is there, as every frame push makes it, and the file
    // never shrinks while native code runs. Checked once per activation, in every build; a callee
    // entered through the scalar entry has its window checked by the push (`rt_push`).
    {
        // SAFETY: as for the read of `frames` above; the shared reference ends with this block.
        let fiber = unsafe { &*ctx.fiber };
        let frame = &fiber.frames[frame_idx];
        assert!(
            frame.base as usize + usize::from(frame.chunk.nregs) <= fiber.regs.len(),
            "native code entered a frame whose registers are not all in the register file"
        );
    }
    // SAFETY: `code.func` is the machine function of `code`, which the caller holds (an `Rc` of
    // it, or the chunk's own: `run_native`, `rt_call`), and so does the machine code's module
    // (`_jit`). `ctx` is the context of this activation, whose pointers are valid for as long as
    // it is used (native-01: the invariant of `NativeCtx`). `entry` is an index into
    // `code.entries` (the callers take it from `entry_at`); any other index is sent by the
    // function's own switch to its fallback exit, which leaves the frame as it is.
    let status = unsafe { (code.func)(std::ptr::from_mut(ctx), entry, 0, 0, 0) };
    if status == RETURNED {
        return RETURNED;
    }
    // Records left over would be frames missing from the stack: every way out settles them (a
    // callee that left is settled by its caller), so this is only a net.
    helpers::materialise(ctx);
    // SAFETY: `ctx.machine` and `ctx.fiber` are valid (native-01) and distinct objects. Compiled
    // code has returned, so nothing else uses them, and `materialise` above made its own
    // references before these.
    let (machine, fiber) = unsafe { (&mut *ctx.machine, &mut *ctx.fiber) };
    let deopts = &code.entries[entry as usize].deopts;
    write_back(ctx, machine, fiber, code, frame_idx, deopts);
    if deopts.get() > DEOPT_LIMIT {
        fiber.frames[frame_idx]
            .chunk
            .native
            .mark_dead_pc(code.entries[entry as usize].pc);
    }
    status
}

/// Writes the registers that the exit `ctx.exit_idx` of `code` names into frame `frame_idx`, sets
/// the frame's pc, and counts a deopt on `deopts`. The frame is the one that ran `code`.
pub(crate) fn write_back(
    ctx: &mut NativeCtx,
    machine: &mut Machine,
    fiber: &mut VmFiber,
    code: &NativeCode,
    frame_idx: usize,
    deopts: &Cell<u32>,
) {
    let desc = &code.exits[ctx.exit_idx as usize];
    let base = fiber.frames[frame_idx].base as usize;
    for (i, &(reg, kind)) in desc.flush.iter().enumerate() {
        Machine::put_reg(fiber, base + usize::from(reg), kind.value(ctx.get(i)));
    }
    if desc.pc != u32::MAX {
        fiber.frames[frame_idx].pc = desc.pc;
    }
    if desc.deopt {
        machine.native.stats.deopts += 1;
        deopts.set(deopts.get() + 1);
    }
    ctx.cursor = frame_idx;
}

#[cfg(test)]
mod tests {
    use super::*;
    use colibri_check::hir::Block;
    use colibri_check::types::Ty;
    use colibri_syntax::{FileId, Span};

    fn dummy_chunk() -> Chunk {
        let span = Span::new(FileId(0), 0, 0);
        let body = Rc::new(colibri_check::hir::Body {
            name: "test".to_string(),
            span,
            param_count: 0,
            locals: Vec::new(),
            block: Block {
                locals: Vec::new(),
                stmts: Vec::new(),
                tail: None,
                ty: Ty::Unit,
                span,
            },
            ret: Ty::Unit,
            mutates_self: false,
            captures: Vec::new(),
        });
        Chunk {
            fn_id: None,
            body,
            code: Box::new([Cell::new(Op::ReturnUnit)]),
            spans: Box::new([span]),
            consts: Box::new([]),
            sites: Box::new([]),
            unwind: Box::new([]),
            defers: Box::new([]),
            nregs: 1,
            nparams: 0,
            hidden: false,
            debug: None,
            leaf: None,
            verified_len: 1,
            native: Box::default(),
        }
    }

    /// The code module is freed (`JitHandle::drop`, `free_memory`) when its last holder goes: a
    /// reload ends the machine's hold (`new_generation`), but a chunk of the old generation that is
    /// still alive keeps its code, so the machine code is not unmapped under it. That is the fact
    /// the `SAFETY` comment of `JitHandle::drop` rests on (with: a running activation holds the
    /// `Rc<NativeCode>` of its code).
    #[test]
    fn a_module_lives_while_a_chunk_of_its_generation_holds_code_in_it() {
        const SRC: &str = "fn spin(n: int) -> int {
    let mut s = 0
    for i in 0..n {
        s += i
    }
    return s
}
fn main() { print(spin(10)) }
";
        let (program, _) = crate::source::check_source(SRC).expect("the program checks");
        let mut machine = Machine::new(Box::new(std::io::sink()), 1_000_000);
        machine.set_native(NativeMode::Always);
        machine.load(&program);
        let spin = program.fn_by_name("spin").expect("spin");
        let mut fiber = crate::fiber::VmFiber::new();
        let got = machine
            .call(&mut fiber, spin, vec![Value::Int(100)])
            .expect("runs");
        assert_eq!(got, Value::Int(4950));
        let chunk = machine
            .chunk_of(spin)
            .expect("a function")
            .expect("a chunk");
        assert!(
            chunk.native.code.borrow().is_some(),
            "the loop was compiled (this test needs machine code)"
        );
        let module = Rc::downgrade(machine.native.jit.as_ref().expect("a module"));
        machine.load(&program);
        assert!(
            machine.native.jit.is_none(),
            "the machine let go of the old module"
        );
        assert!(
            module.upgrade().is_some(),
            "a chunk that holds code in the module keeps it alive"
        );
        drop(chunk);
        assert!(
            module.upgrade().is_none(),
            "the module goes with the last chunk that held its code"
        );
        // The new generation compiles again, into a module of its own.
        let got = machine
            .call(&mut fiber, spin, vec![Value::Int(100)])
            .expect("runs");
        assert_eq!(got, Value::Int(4950));
        assert!(machine.native.jit.is_some());
    }

    #[test]
    fn a_chunk_with_more_registers_than_the_scratch_area_is_not_compiled() {
        let mut chunk = dummy_chunk();
        chunk.nregs = u16::try_from(MAX_REGS + 1).unwrap();
        let chunk = Rc::new(chunk);
        let jit = Rc::new(jit::JitHandle::new().expect("a code arena"));
        let sigs = [];
        let declined = lower::compile(
            &chunk,
            &jit,
            &[(0, Vec::new())],
            &[],
            &sigs,
            None,
            Default::default(),
            None,
            false,
        )
        .expect_err("declined");
        match declined {
            lower::Declined::Other(why) => assert!(why.contains("scratch"), "{why}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn native_wants_respects_dead_pcs_even_past_inline_cap() {
        let chunk = dummy_chunk();
        chunk.native.has_code.set(true);
        for pc in 0..12 {
            assert!(!chunk.native.is_dead_pc(pc));
            chunk.native.mark_dead_pc(pc);
            assert!(chunk.native.is_dead_pc(pc));
        }
        assert!(!chunk.native.is_dead_pc(99));
    }

    #[test]
    fn native_wants_skips_when_profiler_or_dead_pc() {
        let mut machine = Machine::new(Box::new(std::io::sink()), 64);
        machine.set_native(NativeMode::Always);
        let chunk = dummy_chunk();

        assert!(machine.native_wants(&chunk, 0, false));

        chunk.native.has_code.set(true);
        chunk.native.mark_dead_pc(10);
        assert!(!machine.native_wants(&chunk, 10, true));
        assert!(machine.native_wants(&chunk, 11, true));

        machine.start_profile(crate::profile::ProfileWeight::Steps);
        assert!(!machine.native_wants(&chunk, 0, false));
        assert!(!machine.native_wants(&chunk, 11, true));
    }

    #[test]
    fn native_may_compile_in_auto_accepts_self_recursive_chunks() {
        use crate::bytecode::Site;
        use colibri_check::hir::FnId;

        let mut machine = Machine::new(Box::new(std::io::sink()), 64);
        machine.set_native(NativeMode::Auto);

        // Non-looping, non-recursive chunk is declined in Auto.
        let plain = dummy_chunk();
        assert!(!has_self_call(&plain));
        assert!(!machine.native_may_compile(&plain));

        // Chunk calling another function is still declined in Auto.
        let mut non_self = dummy_chunk();
        non_self.fn_id = Some(FnId(1));
        non_self.code = Box::new([
            Cell::new(Op::Call {
                d: 0,
                base: 0,
                site: 0,
            }),
            Cell::new(Op::ReturnUnit),
        ]);
        non_self.spans = Box::new([Span::new(FileId(0), 0, 0); 2]);
        non_self.sites = Box::new([Site::Call(FnId(2))]);
        non_self.verified_len = 2;
        assert!(!has_self_call(&non_self));
        assert!(!machine.native_may_compile(&non_self));

        // Self-recursive chunk is accepted in Auto.
        let mut self_rec = dummy_chunk();
        self_rec.fn_id = Some(FnId(1));
        self_rec.code = Box::new([
            Cell::new(Op::Call {
                d: 0,
                base: 0,
                site: 0,
            }),
            Cell::new(Op::ReturnUnit),
        ]);
        self_rec.spans = Box::new([Span::new(FileId(0), 0, 0); 2]);
        self_rec.sites = Box::new([Site::Call(FnId(1))]);
        self_rec.verified_len = 2;
        assert!(has_self_call(&self_rec));
        assert!(machine.native_may_compile(&self_rec));
    }
}
