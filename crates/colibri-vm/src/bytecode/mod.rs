//! The bytecode: [`Op`], [`Chunk`], [`Site`] and a disassembler (vm-plan §2.1, §2.3).
//!
//! A chunk is the compiled form of one HIR body. Registers are addressed relative to the frame's
//! window; locals keep their HIR index (`LocalId(i)` is register `i`, parameters first) and
//! temporaries follow them. Jumps are relative to the instruction after the jump.

mod dis;
mod op;
mod site;
mod verify;

use std::cell::Cell;
use std::rc::Rc;

use colibri_check::hir::{Body, FnId};
use colibri_core::value::Value;
use colibri_syntax::Span;

pub(crate) use op::JumpSlot;
pub use op::{BufKind, ChanKind, JoinKind, Op, PauseKind, RcKind, SyncKind};
pub use site::{
    AnchorKind, GoSite, IcEntry, IcKey, IfaceSite, OpIcEntry, OperatorSite, PlaceSite, Site,
};

/// A register of the running frame.
pub type Reg = u16;

/// One range of instructions and the landing pad a panic inside it goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnwindEntry {
    /// The first instruction covered.
    pub start: u32,
    /// One past the last instruction covered.
    pub end: u32,
    /// Where the pad starts.
    pub pad: u32,
}

/// How far a skip in the dispatch loop can move `pc` beyond the step to the next instruction (an
/// operand word, a jump that a test skips, a fused instruction's two): every `skip!` of
/// `exec` is const-asserted to be at most this.
pub const MAX_SKIP: usize = 2;
/// The `Trap`s at the end of every chunk: the last real instruction is followed by enough of them
/// that its furthest skip is still inside the code.
pub const PAD: usize = MAX_SKIP + 1;

/// The compiled form of one body.
///
/// The code and the register count are private to the crate: the dispatch loop indexes the
/// registers and fetches instructions unchecked, on the strength of what `compile_body` verified
/// about exactly these (see `unchecked.rs`), and `Cell::set` is safe, so a public `code` would let
/// safe code outside the crate break that proof. These fail to compile:
///
/// ```compile_fail,E0616
/// fn f(c: &colibri_vm::bytecode::Chunk) -> usize {
///     c.code.len()
/// }
/// ```
///
/// ```compile_fail,E0616
/// fn f(c: &mut colibri_vm::bytecode::Chunk) {
///     c.nregs = 0;
/// }
/// ```
///
/// ```compile_fail,E0616
/// fn f(c: &colibri_vm::bytecode::Chunk) -> usize {
///     c.unwind.len()
/// }
/// ```
///
/// ```compile_fail,E0624
/// fn f(c: &colibri_vm::bytecode::Chunk) -> usize {
///     c.real_code().len()
/// }
/// ```
#[derive(Debug)]
pub struct Chunk {
    /// The function, for a function body (`None` for initialisers and the script).
    pub fn_id: Option<FnId>,
    /// The body: its name is in stack traces, and it says whether `self` is handed back.
    pub body: Rc<Body>,
    /// The instructions. A cell each, so that the debugger can put a `Breakpoint` in place of a
    /// `Step` while a frame runs the chunk (see `crate::debug`); nothing else writes them after
    /// the compiler is done. Private to the crate: the dispatch loop fetches from it unchecked on
    /// the strength of `verify_control` and `verify_registers`, so code outside could not be let
    /// write a `Cell` of it (`Cell::set` is safe).
    pub(crate) code: Box<[Cell<Op>]>,
    /// Parallel to `code`: the span a panic at that instruction reports (for a call, the span
    /// of the call expression).
    pub spans: Box<[Span]>,
    pub consts: Box<[Value]>,
    pub sites: Box<[Site]>,
    /// Landing pads, sorted by `start`: a panic at an instruction inside `[start, end)` continues
    /// at `pad` (vm-plan §2.4). An instruction outside every range has nothing to clean up.
    pub(crate) unwind: Box<[UnwindEntry]>,
    /// The instructions of the `defer` bodies, as `[start, end)` ranges (inlined at the normal
    /// exits, and in the landing pads): while a frame is at one, its coroutine is running
    /// deferred code. Read when a cancel arrives (`Chunk::in_defer`); nothing runs for it.
    pub defers: Box<[(u32, u32)]>,
    /// Registers of one frame: the locals, then the most temporaries alive at once. Private to the
    /// crate, like `code`: the register accesses of the dispatch loop are unchecked up to it.
    pub(crate) nregs: u16,
    pub nparams: u16,
    /// The body is the prelude's own code (a closure built-in written in Colibri): a stack trace
    /// leaves its frame out, and a panic in it is reported at the call of the built-in.
    pub hidden: bool,
    /// What a debugger needs of the chunk: only in debug mode (`Machine::set_debug`), one
    /// pointer's worth of every other chunk.
    pub debug: Option<Box<DebugInfo>>,
    /// The typed form of the body when it is a leaf (see `crate::leaf`), built once with the
    /// chunk.
    pub(crate) leaf: Option<crate::leaf::Leaf>,
    /// The length of `code` when [`Chunk::verify_control`] last accepted it, `0` when it has not (a
    /// chunk that never runs, like the shim of a host call, or code that failed). Only that
    /// function sets it, and it clears it first. The dispatch loop's unchecked fetch only runs a
    /// chunk with a non-zero value, from a pc below it.
    pub(crate) verified_len: u32,
    /// The native tier's counters and machine code for this chunk.
    #[cfg(native_tier)]
    pub(crate) native: Box<crate::native::ChunkNative>,
}

/// What debug mode keeps in a chunk.
#[derive(Debug)]
pub struct DebugInfo {
    /// The first instruction of each statement (a `Step`, or a `Mark` for a block's tail), in
    /// code order, with the span of the statement.
    pub stmts: Box<[(u32, Span)]>,
    /// The braced scopes, for the locals a debugger shows.
    pub scopes: Box<[ScopeInfo]>,
    /// The breakpoints put into `code` (see `crate::debug`).
    pub(crate) patches: std::cell::RefCell<Vec<Patch>>,
}

impl Chunk {
    /// Whether a frame of this chunk whose saved `pc` (the next instruction, so the one it is
    /// executing is `pc - 1`) is inside the body of a `defer`.
    pub fn in_defer(&self, pc: u32) -> bool {
        self.defers.iter().any(|&(s, e)| s < pc && pc <= e)
    }

    /// The statement table (empty unless compiled in debug mode).
    pub fn stmts(&self) -> &[(u32, Span)] {
        self.debug.as_ref().map_or(&[], |d| &d.stmts)
    }

    /// The scopes (empty unless compiled in debug mode).
    pub fn scopes(&self) -> &[ScopeInfo] {
        self.debug.as_ref().map_or(&[], |d| &d.scopes)
    }
}

/// A braced scope of a body (debug mode): its locals are in scope for the instructions in
/// `start..end`.
#[derive(Debug, Clone)]
pub struct ScopeInfo {
    pub start: u32,
    pub end: u32,
    /// Each local with the pc from which it holds a value (after its `let`, or the start of the
    /// scope for a binding that is made on entry).
    pub locals: Vec<(colibri_check::hir::LocalId, u32)>,
}

/// An instruction the debugger replaced by `Op::Breakpoint { id }`, `id` being its index in
/// `Chunk::patches`.
#[derive(Debug, Clone)]
pub(crate) struct Patch {
    pub pc: u32,
    /// What was there: a `Step` or a `Mark`.
    pub original: Op,
    /// The breakpoints (by id, see `crate::debug`) that want this instruction. When none is
    /// left the original is put back, and the entry stays for the next breakpoint here.
    pub bps: Vec<u32>,
}

impl Chunk {
    /// The instructions without the padding.
    pub(crate) fn real_code(&self) -> &[Cell<Op>] {
        let pad = self
            .code
            .iter()
            .rev()
            .take(PAD)
            .take_while(|c| matches!(c.get(), Op::Trap))
            .count();
        &self.code[..self.code.len() - pad]
    }

    /// The landing pad of the instruction at `pc`, if one covers it.
    pub fn pad_for(&self, pc: u32) -> Option<u32> {
        let i = self.unwind.partition_point(|e| e.start <= pc);
        let e = self.unwind.get(i.checked_sub(1)?)?;
        (pc < e.end).then_some(e.pad)
    }
}

#[cfg(test)]
mod tests;
