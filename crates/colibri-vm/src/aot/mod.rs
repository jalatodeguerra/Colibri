//! The ahead-of-time compiler for `@realtime` code, core (real-time design 7; plan rows 7 and 11).
//!
//! It compiles the register bytecode of a call graph into standalone Cranelift functions:
//! `extern "C"`, `io: *mut IoBlock` first, no `Machine`, no frame, no helper into the Vm and no
//! reference-count update. It is a library for build time, behind the feature `aot`; the
//! `colibri` binary does not have it.
//!
//! * [`kinds`] derives the kind of every register at every instruction (a flow-sensitive
//!   dataflow, 7.2) and refuses what it cannot type: [`Refusal`] names the function, the line,
//!   the pc and the instruction. There is no fallback to an interpreter on the audio thread.
//! * [`lower`] emits the functions, scalars and control flow, checked integer arithmetic,
//!   direct calls, faults with function and line (7.4.3) and, through the layout contract
//!   ([`contract`]), class fields (a write refuses a frozen object, 7.4.2) and list elements
//!   (a write checks the guard).
//! * [`compile`] is generic over `cranelift_module::Module`. The tests use an in-process JIT
//!   module; [`emit_object`] (row 11, module `emit`) passes an object module to the same
//!   function and writes the object: one local function per source function, the `colibri_object`
//!   record (entry table, layout numbers and hash, program hash, names, fault lines; its format is
//!   `colibri_rt_abi::object`) and the unwind tables, for `x86_64` and `aarch64` ELF and `x86_64`
//!   COFF ([`Target`]). [`gate`] reads the bytes back and refuses any undefined symbol, any
//!   relocation outside the object or of a type a position-independent library cannot have (a
//!   text relocation, a thread-local access), any thread-local, any global symbol but the four
//!   exports and a missing unwind section (7.4.5); `emit_object` runs it, and the build calls
//!   [`gate::check_object`] again on the file it links. The symbol names are documented in `emit`.
//! * [`compile`] also refuses a cycle in the call graph (the stack bound of 7.4.8 needs an
//!   acyclic one), and an `Unsupported` instruction that the analysis reaches is a refusal too:
//!   nothing of the subset compiles to a run-time stand-in for a form it does not have.
//!
//! Buffers (row 8): `Buffer`, `Slice` and `SliceMut` are one kind, three machine values (address,
//! length, frozen byte), a parameter of that type is three parameters, and a buffer read from a
//! field or a list element is read once through the layout contract. An element access is the
//! bounds compare and a load or store of the element's width, `f32` widened and narrowed with
//! `fpromote` and `fdemote`; the bulk operations are calls of the kernels of `colibri-rt-abi`
//! through the table.
//!
//! The idiom vectorizer (row 8, part 2, [`lower::vector`]): a counted `for` loop of element-wise
//! float arithmetic over `f32` and `float` buffers runs four elements per step in 128-bit vectors
//! and finishes in the scalar loop; the result is the scalar loop's, bit for bit.
//!
//! **Inlining** (row 16, [`inline`]): a direct call of a small function is replaced by the callee's
//! finished Cranelift body (`Context::inline`, which `cranelift-codegen` 0.138 offers; the callees
//! are compiled first, so a small chain collapses into its root). A callee of at most
//! [`Options::inline`] instructions after its own inlining (default [`INLINE_MAX`]), at most
//! [`INLINE_GROWTH`] times that many per caller; `0` turns it off. Because the body is the callee's
//! own, a fault inside it records the callee's function, line and `aux`, the caller's test of
//! `io.fault.code` after the call stays and stops it as before, the loop budget is charged by the
//! callee's loops as before (a call is free, inlined or not), and in hook mode the callee's entry
//! and exit hooks are inside the inlined body (its entry is given the return address of the
//! function it was inlined into: an inlined body has none of its own). The static stack bound is
//! computed from the calls that are left after inlining ([`Compiled::inlined`] lists the others),
//! and the size is in the program hash ([`Options::build_options`]). What inlining does not do:
//! the per-sample cost of a method that reads and writes the fields of its receiver is the
//! store-to-load latency of those fields (design 7.5, shapes (b) to (d)), which a call does not
//! add and inlining does not remove; the promotion below does.
//!
//! **Promotion of loop-carried fields** (row 17, [`promote`]): in a loop with no call, atomic or
//! other barrier (a call of a pure math wrapper, `sin`, `floor`, `min` and the like, is no
//! barrier, row 19), a class field that the loop reads is loaded once before the loop and carried in a
//! register (the stores stay, write-through, so a fault, a `break`, a `return` and a frozen object
//! see the memory the unpromoted code leaves), when every access to that field in the loop is
//! through one loop-invariant object. Off with [`Options::promote`] and in hook mode; the flag is
//! in the program hash ([`Options::build_options`]).
//!
//! The loop budget (row 9, design 7.4.4): every `while` (and `loop`) back edge subtracts one from
//! `io.budget`, a counted `for` subtracts its trip count once, at its entry (before the vector plan
//! is consulted, so the vector and the scalar loop charge alike), and a budget that cannot pay is
//! the `BUDGET` fault with the function and the line of the loop; [`Options::budget`] turns it off.
//! The numbers the Rust layer puts in `io.budget` (`base + kf * frames + ke * events`, never below
//! `base`) are the entry's [`BudgetHint`](colibri_rt_abi::BudgetHint) in the object's record,
//! derived by [`budget`] from the loop structure of the entry's call graph (row 15) and replaceable
//! by [`BudgetPolicy::overrides`]. A `for` that is not a counted range (anything but
//! `for i in a..b`) and is not a `for x in list` charges one per back edge, as a `while` does; a
//! `for x in list` charges one per item, at the item (the interpreter's `ForListNext`). Either is one
//! per iteration, the exact count, so the guarantee is unchanged (a finite budget stops every
//! runaway loop) and no hint can weaken it; what the hint decides is only how many iterations the
//! entry is allowed.
//! Row 9
//! also lowers every conversion of the allow-list (`int`, `float`, `f32` and the integer types but
//! `u64`; `float` to an integer is the `CONVERT` fault for `nan` and out of range), every numeric
//! method the `@realtime` pass admits on `int` and `float`, `assert(cond, "literal")` and
//! `panic("literal")`: their messages are the object's table of literals, and the `aux` of the
//! fault is the index.
//!
//! `Option[C]` of a class (plan 3.1 a, design 6.2 and 7.4.6): [`kinds::Kind::Opt`], one machine
//! word that is the address of the `ClassObj` of a `some`, or 0 for `none`. A field or a list
//! element is read by its tag (`tag.some_obj`: the one form `some(obj)` has once the walk of
//! `activate` has rewritten the boxed one; any other tag is `none`), `NewVariant` makes a 0 or
//! the object's address, `TestVariant` compares with 0, and `Unpack` is the address again, which
//! only a register that a test showed to be a `some` ([`kinds::Kind::OptSome`]) may be unpacked
//! from: the analysis refines a register on the two edges of a test, and a test with one
//! possible outcome has one successor, so the end of an exhaustive `match` is never reached. A
//! `none` has no class in the bytecode ([`kinds::Kind::Opt`] of `None`) and fits every `Option`.
//! Writing an `Option` field is a write of a reference (refused, as for every reference), `==`
//! and the methods have no compiled form, and a root cannot take or give one (no caller outside
//! has a convention for it). A loop never promotes a field through the object of a `some` that it
//! tests itself (see [`promote`]).
//!
//! `Atomic[T]` and `ParamValues` (row 7c, part 2): a handle is a kind of its own ([`kinds::Kind::Sync`],
//! one machine word: the address of the `SyncHandle`, read from a field, a list element or a
//! parameter like the address of a class object). Every `Op::Sync` is inline Cranelift with no
//! symbol, libcall or table slot: one readonly load of the handle's `payload` word, then an atomic
//! access of the cell word (`sync.atomic_cell.bits`) or, for a `ParamValues`, the bounds compare
//! (`FAULT_BOUNDS`, `aux` as for a list) and the access at `cells + 8 * id`. The orderings are
//! core's at least: Cranelift's atomics are sequentially consistent (`ldar`/`stlr`/`ldaxr`+`stlxr`
//! on aarch64, `mov`+`mfence`, `xchg` and `lock` forms on x86-64), which imply the acquire, release
//! and acquire-release of `colibri_core::sync`. `fetch_add` wraps; a float is a bit cast;
//! `Atomic[bool].compare_exchange` is the interpreter's retry loop. Compiled code never reads a
//! handle's `kind` word (the checker typed every access): the activate-time walk compares it with
//! [`sync_handle_kind`] of the field's type (row 12). In hook mode (below) those atomic accesses
//! are the one kind of access that gets no hook.
//!
//! The hand-over of the object graph is [`crate::activate`] (row 12, part 1: the ownership walk,
//! the private frozen copies, the guard words). It is outside this module and needs no Cranelift,
//! so that the runner, which is built with the `activate` feature but not `aot`, can use it; its
//! expectations are a function of the program ([`crate::activate::expectation`]) and the handle
//! kinds come from [`crate::activate::handle_kind`], which [`sync_handle_kind`] and the kind
//! analysis use too. `tests_activate` is its suite (it runs compiled code), and the embedding door
//! is `colibri_runtime::Vm::activate` (and `activate_object`, from the record, for a runner that
//! has no compiler), with the `activate` feature of `colibri-runtime`.
//!
//! **Hook mode** (row 14, design 7.6; [`Options::tsan`]). ThreadSanitizer cannot see machine code
//! it did not instrument, so a plain run of compiled code proves nothing about races with the Vm
//! thread. With the option on, every function calls `__tsan_func_entry` (with its return address)
//! first and `__tsan_func_exit` before every return (a fault's common return included), and
//! every load and store of heap memory is preceded by `__tsan_read<N>` or `__tsan_write<N>`
//! (N = 1, 2, 4, 8; the vectorized loops' 128-bit accesses call `__tsan_unaligned_read16` or
//! `__tsan_unaligned_write16`, since they are aligned to their element only) on its address: class
//! fields and field blocks, the `Value` payloads that fields and list elements hold (**reads
//! too**: the spike hooked stores and pointer loads only and a race where the Vm writes what
//! compiled code reads went unreported), list headers, the guard words, buffer headers and
//! elements, and the immutable words of a sync handle. Not hooked: the `IoBlock` and the tables it
//! points at (the audio thread's own scratch, and the hooks are reached through the table), and
//! the atomic cells of `Atomic` and `ParamValues` (a plain hook before an atomic access would be
//! reported against the Vm side's atomic access of the same word, which the design shares on
//! purpose, 7.4.9; the sync accesses the Vm makes are atomics TSan sees, so a non-atomic access of
//! a cell by the Vm is still reported). The hooks are reached through the extra table slots
//! `colibri_rt_abi::slot::TSAN_*`, never a symbol, so the object still has no undefined symbol and
//! the same gate runs on it; a production table has them null and a production object has no call
//! through them (with the option off the machine code is byte for byte what it was before the
//! option existed: 1389 of the 1392 objects of the corpus hash equal across the change, and the
//! other three embed the address of a test-only probe). Hook mode is one of the build options that
//! the program hash covers ([`Options::build_options`]), so a hook-mode object's recorded hash
//! differs from a production one's, and a production runner refuses it at `activate`; the stack
//! bound counts a run-time function below every frame. `tests_tsan` checks the
//! hooks with a recording table (the exact sequence of each form, entry and exit on every path,
//! none on the block); `tests_tsan_run` (a build with `-Z sanitizer=thread` only) runs the
//! two-thread stress test and the four positive controls.
//!
//! **Module values** (row 12, part 2; design 6.2 and 7.3). A `const` whose initialiser is a
//! literal constant expression ([`fold`]: literals, `-`, `!`, `&&`, `||`, the arithmetic and
//! comparison operators over `int`, `float` and `bool`, and other such `const`s, evaluated with
//! the interpreter's own operations, so bit for bit what it computes) is a constant of the code.
//! An expression the interpreter would fail on (overflow, division by zero) is not folded: it
//! fails at load as in any program. Nor is a float operation that makes a `nan`, whose bits are
//! the build machine's, not the target's: it is read through the table. Every other module value that compiled code reads is one
//! readonly load from the const table (`io.consts`, `colibri_rt_abi::ConstEntry`, offsets from the layout
//! contract): an immutable `let` of a number or `bool`, a `const` that is a number, a `bool`, a
//! class object or a list of those. A `let mut` and a non-scalar `let` have no compiled form (the
//! compiler refuses them with the reason), and the checker refuses a `const` of any other kind
//! where `@realtime` code reads it. [`Compiled::consts`] is the table the object's plan lists, in
//! ascending id order.
//!
//! **Interface values and `Dyn` calls** (row 9, part 2; design 7.3). An interface value in a field,
//! a list element or a parameter is a [`kinds::Kind::Dyn`]: one machine word, the address of the
//! class object its `DynVal` wraps (the field's `Value` payload, the `DynVal`'s `val` payload, each
//! plus `rc.data`; the walk of `activate` checked that it is an object of a class that implements
//! the interface). A call of one of its methods compares the object's class id (`class.ty`)
//! with each class that has an `impl` of the interface, in `TypeId` order, and calls the function
//! of the arm that matches (the class's own method, or the interface's default body); every arm
//! joins in one place that tests `io.fault`. An id that none of them has is the `DISPATCH` fault
//! with the id as `aux`, never a lookup and never the interpreter. The classes are **every
//! non-generic class with an `impl` of the interface** ([`kinds::dyn_targets`]), not only the ones
//! the program builds: the program is known at build time, an implementation that does not compile
//! is a build error at its own line, and the walk needs nothing else in the object record (the
//! plan's impl table already says which class each implementation is for). A default body is one
//! compiled function whose `Self` is a [`kinds::Kind::Dyn`] of its interface: a call through
//! `Self` dispatches like any other, so the body is shared by every class that does not override it
//! (design 6.5 says "compiled per class"; the behaviour is the same and the object is smaller).
//! Every other value of type `Self` (a parameter, the result) is an object of the receiver's class
//! too: a caller that knows the class passes and gets back a class object of it, and in a dispatch
//! from the body the arm of a class passes it to that class's method as one of its own. A
//! budget hint takes the largest of the implementations' costs. `mut self` interface methods
//! (`CallIfaceInout`) and generic interfaces stay refused.
//!
//! **`defer`** (row 9, part 2; design 7.3, open question 19). The bytecode compiler puts the
//! deferred statement inline at every normal exit of its scope (the end of the block, a `return`,
//! a `break` or `continue` out of it), guarded by `SkipIfDead`, which is the interpreter's
//! "cancelled coroutine with its budget grace used up" and never holds in compiled code: so the
//! statement is ordinary code, analysed and lowered as any other, and a refusal inside it names
//! its own line. What a panic runs (the landing pads) is not reachable from the entry: a fault
//! returns at once through every frame and runs no `defer`, so the state of a faulted graph
//! differs from the interpreter's, which is why the differential runner does not compare it and
//! why the graph is not reused after a fault (design 8.3).
//!
//! **`for x in list`** (row 9, part 2; design 7.3). The interpreter's `for` holds the list's guard
//! for the whole loop (`HoldIter` takes a `GuardToken`, `Unhold` lets go of it), so that a write to
//! the list from the body, or from anything the body calls, is a panic. Compiled code does the same
//! on the guard's words, which are in the object: `HoldIter` adds one to the guard's iteration count
//! (the low half of the first word, the frozen bit above it is left alone, so a frozen list can be
//! iterated), `Unhold` takes it off, and the one load of that word that every write to a list makes
//! (`check_list_writable`) is the `HELD_LIST` fault of the line of the write, the interpreter's
//! `FROZEN_WRITE` check coming first. The bytecode nests the holds of a function, so every `Unhold`
//! (the ends of the loop, and the `break`, `continue` and `return` that leave it) is paired with its
//! `HoldIter` at build time ([`kinds::FnInfo::unholds`]); code where two paths meet holding
//! different lists is a build error. `ForListNext` compares the position register with the length
//! (the length is read again every trip, as the interpreter does), pays one step of the budget,
//! loads the element as `ListGetAt` does and goes on. A fault leaves the hold set, as it leaves
//! every other state (design 8.3): `Activation::restore_guards` stores the recorded words back. The
//! interpreter's "too many concurrent iterations" (2^31 holds of one list) cannot happen in compiled
//! code. `for mut` (the place holds, the element written back) has no compiled form.
//!
//! **`f32` and the integer types other than `int`** (row 9, part 3; design 6.2, `NarrowNum`).
//! Every integer is an `i64` register: a narrow one sign- or zero-extended, a `u64` its 64 bits;
//! the width and the sign are in each operation (`lower::int`), which checks the range of its
//! result as the interpreter does. An `f32` is a single-precision machine value, at
//! `value.narrow` in a field or an element. A root's parameter of a narrow type is an `i64` from
//! the host and is checked at the entry (`CONVERT`), and so is a `bool` parameter that is not 0 or
//! 1. Host shims take and return scalars (`int`, `float`, `bool`, `f32`, `i8`..`u64`), views
//!    (`Slice`/`SliceMut`, passed as `(ptr, len)` and returned through `out: *mut RtView`), and
//!    `Value::Sync` handles (passed and returned as their payload pointer).
//!
//! Strings (plan 3.1 b, design 6.2 and 7.4.6): a `str` is two machine values, the address of its
//! first byte and its length. A literal is read-only data of the object itself, a `const` string
//! (and a `const` list of them) is read through the const table (`CONST_STR`), a `str` field or
//! list element is read from its `Value`. `==` and `!=` call the `str_eq` slot of the runtime
//! table, which compares bytes and allocates nothing. A `str` is not a function result or a
//! root's parameter or result, and has no order, concatenation or method.
//!
//! Not yet: `==`/`is`/`hash` of handles.

pub use crate::activate;
mod budget;
pub mod contract;
mod emit;
mod fold;
pub mod gate;
mod host;
mod inline;
mod kinds;
mod lower;
mod promote;
mod roots;
// The harness of the differential tests, and what runs through it outside the unit tests: the
// generated programs of the `aot-fuzz` feature (the fuzz target and the seeded test).
#[cfg(any(test, feature = "aot-fuzz"))]
mod diff;
#[cfg(feature = "aot-fuzz")]
pub use diff::fuzz_one;
#[cfg(any(test, feature = "aot-fuzz"))]
mod diff_gen;
#[cfg(any(test, feature = "aot-fuzz", feature = "aot-run"))]
mod fault_aux;
#[cfg(any(test, feature = "aot-fuzz", feature = "aot-run"))]
#[allow(unsafe_code)]
mod harness;
#[cfg(feature = "aot-run")]
#[allow(unsafe_code)]
pub mod inproc;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests_activate;
#[cfg(test)]
mod tests_bench;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests_budget;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests_buf;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests_const;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests_defer;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests_diff;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests_dyn;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests_forlist;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests_hints;
#[cfg(test)]
mod tests_inline;
#[cfg(all(test, feature = "aot-run"))]
mod tests_inproc;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests_io;
#[cfg(test)]
mod tests_narrow;
#[cfg(test)]
mod tests_num;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests_obj;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests_option;
#[cfg(test)]
mod tests_promote;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests_ring;
#[cfg(test)]
mod tests_roots;
#[cfg(test)]
mod tests_round;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests_round_bench;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests_shim;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests_slot;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests_str;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests_sync;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests_tsan;
#[cfg(all(test, colibri_tsan))]
#[allow(unsafe_code)]
mod tests_tsan_run;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests_vec;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::rc::Rc;

use cranelift_codegen::RelocTarget;
use cranelift_codegen::ir::types::I64;
use cranelift_codegen::ir::{AbiParam, ExternalName, Signature, UserFuncName};
use cranelift_codegen::settings::{Flags, ProbestackStrategy};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{DataDescription, DataId, FuncId, Linkage, Module};

use colibri_check::hir::{FnId, GlobalId, HostFnId, Program};
use colibri_rt_abi::hash::BuildOptions;
use colibri_rt_abi::{BudgetHint, ShimTy, slot};
use colibri_syntax::Span;

pub use budget::{BUDGET_MAX, BudgetPolicy, CapNote, LoopNote, Scale};
pub use contract::{Contract, contract_layout};
pub use emit::{Emitted, EntrySpec, Exports, ObjectSpec, Target, emit_object};
pub use fold::{Folded, fold};
pub use host::MATH_HOST_FNS;
pub use inline::{INLINE_GROWTH, INLINE_MAX};
use kinds::FnInfo;
pub use kinds::Refusal;
pub use promote::Stats as PromoteStats;
pub use roots::{RootSpec, resolve_roots};

/// The handle kind number (the layout contract's `sync.kind.*`: `colibri_core::sync::KIND_BOOL`,
/// `KIND_INT`, `KIND_FLOAT`, `KIND_PARAMS`) that a field, parameter or element of type `ty` must
/// hold, or `None` when `ty` is not an `Atomic[bool]`, `Atomic[int]`, `Atomic[float]` or a
/// `ParamValues`. Compiled code does not read the `kind` word of a handle (the checker typed
/// every access); the activate-time walk (design 8.3) compares it with this number for every
/// handle it finds, so that a host that put an `Atomic[bool]` where the program says
/// `Atomic[int]` is refused instead of being read as the wrong type.
pub fn sync_handle_kind(program: &Program, ty: &colibri_check::types::Ty) -> Option<u32> {
    match kinds::kind_of(program, ty) {
        Ok(kinds::Kind::Sync(h)) => Some(h.code()),
        Ok(kinds::Kind::Ring(_)) => Some(colibri_core::sync::KIND_RING),
        Ok(kinds::Kind::Slot(_)) => Some(colibri_core::sync::KIND_BUFFER_SLOT),
        _ => None,
    }
}

use crate::compile::{CompileEnv, compile_body};

/// Why a call graph did not compile.
#[derive(Debug)]
pub enum Error {
    /// A form with no compiled form: function, line, pc and instruction are in it.
    Refused(Refusal),
    /// The layout contract does not have a number the compiler needs, or disagrees with
    /// `colibri-rt-abi`.
    Layout(String),
    /// The bytecode compiler or Cranelift failed, or the module is not set up for the compiler
    /// (see [`REQUIRED_FLAGS`]), or a function would reference a symbol of the object's own.
    Backend(String),
    /// The object breaks the zero-undefined-symbol gate (7.4.5): the compiler emitted something
    /// the contract does not allow, which is a defect of the compiler, not of the program.
    Gate(gate::GateError),
    /// The static stack bound of an entry is over the limit (design 7.4.8).
    Stack {
        function: String,
        bound: u64,
        limit: u64,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Refused(r) => write!(f, "not compilable: {r}"),
            Error::Layout(m) => write!(f, "layout contract: {m}"),
            Error::Backend(m) => write!(f, "backend: {m}"),
            Error::Gate(g) => write!(f, "{g}"),
            Error::Stack {
                function,
                bound,
                limit,
            } => write!(
                f,
                "the stack of `{function}` can reach {bound} bytes, over the limit of {limit} \
                 (design 7.4.8)"
            ),
        }
    }
}

impl std::error::Error for Error {}

impl From<Refusal> for Error {
    fn from(r: Refusal) -> Error {
        Error::Refused(r)
    }
}

/// One compiled function.
#[derive(Clone, Debug)]
pub struct Lowered {
    pub fn_id: FnId,
    pub name: String,
    /// The symbol of the function in the module.
    pub symbol: String,
    pub func: FuncId,
}

/// What [`compile`] made.
#[derive(Debug)]
pub struct Compiled {
    /// Every function of the call graph, in `FnId` order.
    pub functions: Vec<Lowered>,
    /// The line of every fault site compiled, as `(fn_id, line)`: what a `line` table of the
    /// object (row 11) is made from.
    pub fault_lines: Vec<(u32, u32)>,
    /// The realtime host functions the program calls through a shim, numbered from
    /// `slot::HOST` in the order of `HostFnId`: what [`build_table`] fills.
    pub shims: Vec<ShimUse>,
    /// The fixed slots of the run-time table (`0..slot::HOST`) that any function calls, one bit
    /// each ([`colibri_rt_abi::object`] has the layout): what the object record's slot mask holds.
    pub used_slots: [u64; colibri_rt_abi::object::SLOT_MASK_WORDS],
    /// The static stack bound (7.4.8).
    pub stack: StackReport,
    /// The messages of the `panic("literal")` and `assert(cond, "literal")` of the call graph,
    /// once each, in the order the compiler met them (`FnId` order, then program order): the
    /// `aux` of a `PANIC` or `ASSERT` fault is an index into it, and the object records it
    /// (`colibri_rt_abi::object`).
    pub literals: Vec<String>,
    /// The module values that the call graph reads through the const table (`IoBlock.consts`), in
    /// the order of its entries: every module value read that is not a literal `const`
    /// ([`fold`]), by ascending id. The object records them in its activation plan, and
    /// `activate` fills one [`ConstEntry`](colibri_rt_abi::ConstEntry) for each.
    pub consts: Vec<GlobalId>,
    /// The module values that were folded into the code, with their values.
    pub folded: Vec<(GlobalId, Folded)>,
    /// The loops the idiom vectorizer took, as `(fn_id, line)` of the loop's guard (7.5).
    pub vectorized: Vec<(u32, u32)>,
    /// The size of each function's machine code and, when [`Options::capture_unwind`] asked, its
    /// unwind info (the object emitter writes `.eh_frame`, or `.pdata` and `.xdata`, from it), in
    /// `FnId` order.
    pub code: Vec<CodeInfo>,
    /// The budget hint of every function (design 7.4.4, [`budget`]): what the Rust layer puts in
    /// `io.budget` for a call that enters the graph at that function. [`BudgetHint::UNLIMITED`]
    /// for all of them when [`Options::budget`] is off.
    pub budget: BTreeMap<FnId, BudgetHint>,
    /// The functions whose hint is at the cap ([`BudgetPolicy::max_budget`]) and why: the build
    /// warns about each entry among them.
    pub budget_capped: BTreeMap<FnId, CapNote>,
    /// The calls that were inlined ([`inline`]), as `(caller, callee)`, one entry per call site
    /// that was replaced by the callee's body, in the order the functions were compiled (callees
    /// before callers). Empty when [`Options::inline`] is 0.
    pub inlined: Vec<(FnId, FnId)>,
    /// The size of each function's body in Cranelift instructions, after the calls that were
    /// inlined into it: the number the inliner compares with [`Options::inline`].
    pub body_sizes: BTreeMap<FnId, usize>,
    /// What the promotion of loop-carried fields did ([`promote`]): per function that had a loop
    /// promoted, the loops, the fields and the loads replaced. Empty when [`Options::promote`] is
    /// off and in hook mode.
    pub promoted: BTreeMap<FnId, promote::Stats>,
}

impl Compiled {
    /// The shim table of the object record (format 5, [`colibri_rt_abi::object`]): every host
    /// function the code calls through a shim, by shim number, with the signature it was
    /// compiled against. The program hash covers it.
    pub fn shim_table(&self) -> Result<Vec<u8>, Error> {
        use colibri_rt_abi::object::{ShimSpec, encode_shim_table};
        let mut specs = Vec::new();
        for (i, s) in self.shims.iter().enumerate() {
            if Some(s.slot) != slot::HOST.checked_add(i as u32) {
                return Err(Error::Backend(format!(
                    "the shim of `{}` is at slot {}, not {}",
                    s.name,
                    s.slot,
                    u64::from(slot::HOST) + i as u64
                )));
            }
            specs.push(ShimSpec {
                name: &s.name,
                params: &s.params,
                ret: s.ret,
            });
        }
        encode_shim_table(&specs).map_err(|m| Error::Backend(format!("the shim table: {m}")))
    }
}

/// The size and the unwind info of one compiled function.
#[derive(Debug)]
pub struct CodeInfo {
    pub fn_id: FnId,
    /// The bytes of machine code.
    pub size: u32,
    /// The unwind info of the function (System V for ELF, Windows x64 for COFF), only when asked
    /// ([`Options::capture_unwind`]).
    pub unwind: Option<cranelift_codegen::isa::unwind::UnwindInfo>,
}

/// A host function that compiled code calls through the table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShimUse {
    pub host_fn: HostFnId,
    /// `module.name`.
    pub name: String,
    /// The slot in the table: `slot::HOST + index`.
    pub slot: u32,
    pub params: Vec<ShimTy>,
    pub ret: ShimTy,
}

/// The static stack bound of the compiled call graph (design 7.4.8).
///
/// Recursion is refused, so the graph of an entry is acyclic and its worst depth is the largest
/// sum of frame sizes along a path, plus [`Options::runtime_stack`] for the run-time function
/// (a wrapper or a shim) that the deepest path may be in. A frame is what Cranelift reserves
/// (spills, outgoing arguments, saved registers) plus the return address and the saved frame
/// pointer, 16 bytes. The path is through the calls that are left after inlining ([`inline`]): a
/// callee that was inlined is part of its caller's frame, and its use of the run-time table is the
/// caller's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackReport {
    /// The frame of each function, in `FnId` order.
    pub frames: Vec<(FnId, u64)>,
    /// The bound of each root, in the order given to [`compile`].
    pub roots: Vec<(FnId, u64)>,
    /// The largest frame of any function, which the build prints.
    pub largest_frame: u64,
    /// The largest bound of any root.
    pub bound: u64,
}

/// What a module must be set up with for the compiler: stack probes that are inline code
/// (`enable_probestack`, `probestack_strategy = inline`) on every target, because the default
/// strategy calls a probe function, which would be an undefined symbol (7.4.5). [`compile`]
/// refuses a module that does not have them.
pub const REQUIRED_FLAGS: [(&str, &str); 2] = [
    ("enable_probestack", "true"),
    ("probestack_strategy", "inline"),
];

/// The bytes of stack the run-time functions may use below a compiled frame, by default.
///
/// Measured by painting a stack (`the_run_time_functions_use_at_most_half_their_stack_allowance`,
/// a debug build on x86-64 Linux, whose frames are larger than a release build's): the math
/// wrappers use at most 6.7 KiB (`sin`, `cos` and `tan` of a large argument, whose reduction has
/// arrays on the stack), `rt_gcd` 1.3 KiB, and the shim guard 6.1 KiB when its body panics (the
/// unwinder, the first unwind of the process the deepest). On macOS (arm64, CI) the guard's
/// unwinding of a panic measured 20.7 KiB, the largest seen: the allowance is over three times
/// that, and the test fails if anything measures over half of it. Not counted: the panic hook, which runs before the unwinder and is the
/// embedder's (one that captures a backtrace used 23 KiB here; the plugin library's hook must not
/// capture one on the audio thread, row 11). A host shim is documented to stay under this; one
/// that needs more must not run on the audio thread.
pub const RUNTIME_STACK: u64 = 64 * 1024;

/// The default limit of the stack bound: a conservative audio-thread stack (`[realtime] stack`
/// in `colibri.toml`, row 11).
pub const STACK_LIMIT: u64 = 256 * 1024;

/// How [`compile_with`] checks the stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    /// A bound over this is [`Error::Stack`].
    pub stack_limit: u64,
    /// The stack the run-time functions below a compiled frame may use.
    pub runtime_stack: u64,
    /// Whether compiled loops charge `io.budget` (design 7.4.4): a decrement on every `while`
    /// back edge and one charge of the trip count at the entry of a counted `for`; exhaustion is
    /// the `BUDGET` fault. On by default; off, no loop touches the block's budget, the
    /// entries record [`BudgetHint::UNLIMITED`] and the program hash differs. `colibri build-rt`
    /// sets it (`--no-budget`); the `[realtime] budget` key of `colibri.toml` is the host
    /// package's.
    pub budget: bool,
    /// Whether the idiom vectorizer runs (7.5): on by default; the tests switch it off to have
    /// the scalar loop to compare with.
    pub vectorize: bool,
    /// The largest callee, in Cranelift instructions (after its own inlining), that the compiler
    /// inlines at a direct call (plan row 16, [`inline`]); 0 turns inlining off, which the tests
    /// do to have the calls to compare with. A build option: the bytes of the object differ with
    /// it, so it is in the program hash ([`Options::build_options`]).
    pub inline: u16,
    /// Whether the compiler promotes loop-carried class fields to registers (plan row 17,
    /// [`promote`]). On by default; the tests switch it off to have the unpromoted code to
    /// compare with, and `colibri build-rt --no-promote` does. A build option: the bytes of the
    /// object differ with it, so it is in the program hash ([`Options::build_options`]). Hook
    /// mode ([`Options::tsan`]) never promotes, whatever this says, and records it as off.
    pub promote: bool,
    /// Hook mode for ThreadSanitizer (design 7.6, row 14): every compiled function calls
    /// `__tsan_func_entry` (with its return address) first and `__tsan_func_exit` before every
    /// return, and every load and store of heap memory is preceded by `__tsan_read<N>` or
    /// `__tsan_write<N>` on its address, all through the extra `RtTable` slots `slot::TSAN_*`
    /// (never a symbol: the object still has none). TSan cannot see uninstrumented machine code,
    /// so without the hooks a "clean" run proves nothing. **A test configuration only**: a
    /// production table has those slots null, so the object this makes is not for it; the
    /// recorded program hash of such an object differs ([`Options::build_options`] covers it), and
    /// a production runner refuses it at `activate`.
    /// Off, the machine code is byte for byte what it was before the option existed (measured
    /// once over the corpus when the option was added; see the module documentation).
    pub tsan: bool,
    /// How the budget hints of the entries are derived ([`BudgetPolicy`]); read only when
    /// `budget` is on.
    pub budget_policy: BudgetPolicy,
    /// Whether the object is for a plugin built with the debug audit of the allocator (design
    /// 6.4). The code is the same; the program hash differs, so that the two kinds of build are
    /// never mistaken for each other.
    pub rt_audit: bool,
    /// The linkage of the compiled functions: `Export` (the default, what an in-process module
    /// looks them up by) or `Local` (an object, which exports its tables only: [`emit_object`]
    /// sets it).
    pub function_linkage: Linkage,
    /// Whether [`Compiled::code`] holds the unwind info of each function (set by
    /// [`emit_object`], which writes the unwind sections of the object from it).
    pub capture_unwind: bool,
    /// Tests only: the address of a `u64` that every step of a vector loop adds one to, to show
    /// that the vector loop runs (and how often).
    #[cfg(test)]
    pub vector_probe: Option<usize>,
    /// Tests only: a deliberate defect of the lowering (the positive controls of the differential
    /// runner, `tests_diff`).
    #[cfg(test)]
    pub mutation: lower::Mutation,
    /// Tests only: how `floor`, `ceil`, `trunc`, `round`, `min` and `max` of floats are lowered
    /// (plan row 20): by default what the target gets (in line), or the table's wrappers (what
    /// row 19 and before did), or the integer algorithm on any target. Not in the program hash:
    /// the production compiler has no such switch (the version string separates the compilers).
    #[cfg(test)]
    pub round: lower::RoundMode,
}

impl Options {
    /// The options that go into the program hash and the object record (design 7.2): every one
    /// that changes the bytes of the object or what its code means. Hook mode is one of them, so
    /// a hook-mode object records a different hash from a production one with no masking; the
    /// stack and limit options that only decide whether the build is refused are not. The record
    /// says what ran, not what was asked: `promote` is recorded as `promote && !tsan`, because
    /// hook mode skips the pass. (A hook-mode object made before this has `promote` set and a
    /// hash that covers it; it still decodes and checks against its own record, and is a test
    /// object that is rebuilt with the tests, so its hash changing is no compatibility concern.)
    pub fn build_options(&self) -> BuildOptions {
        BuildOptions {
            budget: self.budget,
            vectorize: self.vectorize,
            inline: self.inline,
            // What ran: hook mode never promotes, so two hook-mode builds that differ only in
            // `promote` are the same code and record the same options and hash.
            promote: self.promote && !self.tsan,
            tsan: self.tsan,
            rt_audit: self.rt_audit,
            runtime_stack: self.runtime_stack,
            policy: self.budget_policy.digest(),
        }
    }

    /// The program hash for the `pack` bytes ([`colibri_rt_abi::hash`]) and this `colibri`
    /// `version`, with these options, the `shims` table of the code ([`Compiled::shim_table`])
    /// and this binary's layout numbers. The runner computes the same without the compiler
    /// ([`crate::activate::program_id`], with the options and the shim table its record holds).
    pub fn program_hash(
        &self,
        pack: &[u8],
        version: &str,
        shims: &[u8],
    ) -> Result<[u8; 32], Error> {
        let layout = contract_layout().map_err(|e| Error::Layout(e.to_string()))?;
        Ok(colibri_rt_abi::hash::program_hash(
            pack,
            version,
            layout.hash(),
            &self.build_options(),
            shims,
        ))
    }
}

impl Default for Options {
    fn default() -> Options {
        Options {
            stack_limit: STACK_LIMIT,
            runtime_stack: RUNTIME_STACK,
            budget: true,
            vectorize: true,
            inline: INLINE_MAX,
            promote: true,
            tsan: false,
            budget_policy: BudgetPolicy::default(),
            rt_audit: false,
            function_linkage: Linkage::Export,
            capture_unwind: false,
            #[cfg(test)]
            vector_probe: None,
            #[cfg(test)]
            mutation: lower::Mutation::None,
            #[cfg(test)]
            round: lower::RoundMode::Auto,
        }
    }
}

/// The table a `Compiled` needs, for the host's shims by name: the math wrappers and the buffer kernels, then every shim
/// the program calls, checked against the signature the compiler used and refused if null.
/// `shim_of` is asked for each host function by its `module.name` (`host.gain`, `std.fs.read`).
pub fn build_table(
    compiled: &Compiled,
    shim_of: &dyn Fn(&str) -> Option<colibri_rt_abi::RtShim>,
) -> Result<colibri_rt_abi::rt::RtTableBuf, colibri_rt_abi::rt::TableError> {
    build_table_with(compiled, shim_of, None)
}

/// [`build_table`] with the TSan slots filled from `hooks`, for the table of an object made in
/// hook mode ([`Options::tsan`]); `None` leaves them null, which is what a production table has.
pub fn build_table_with(
    compiled: &Compiled,
    shim_of: &dyn Fn(&str) -> Option<colibri_rt_abi::RtShim>,
    hooks: Option<&colibri_rt_abi::rt::TsanHooks>,
) -> Result<colibri_rt_abi::rt::RtTableBuf, colibri_rt_abi::rt::TableError> {
    Ok(table_builder(compiled, shim_of, hooks)?.finish())
}

/// [`build_table_with`] before it is finished, for a test that swaps a slot.
pub(crate) fn table_builder(
    compiled: &Compiled,
    shim_of: &dyn Fn(&str) -> Option<colibri_rt_abi::RtShim>,
    hooks: Option<&colibri_rt_abi::rt::TsanHooks>,
) -> Result<colibri_rt_abi::rt::RtTableBuilder, colibri_rt_abi::rt::TableError> {
    use colibri_rt_abi::rt::{RtTableBuilder, TableError};
    let mut b = RtTableBuilder::new();
    b.with_math().with_buffers().with_strings();
    if let Some(h) = hooks {
        b.with_tsan(h);
    }
    for s in &compiled.shims {
        let shim = shim_of(&s.name).ok_or_else(|| TableError::Missing(s.name.clone()))?;
        b.host(s.slot - slot::HOST, &s.name, &shim, &s.params, s.ret)?;
    }
    // a slot the code calls that is still null (a TSan hook of a hook-mode compilation with no
    // `hooks`) is refused here, not called through null
    b.check_slots(&compiled.used_slots)?;
    Ok(b)
}

/// How compiled code reads a module value (see [`Compiled::consts`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum ConstSite {
    /// A literal `const`: a constant of the code.
    Fold(Folded),
    /// An entry of the const table.
    Table(u32),
}

/// The symbol of function `id`: `colibri_f<id>_<name>` with every non-alphanumeric byte of the
/// name replaced by `_`.
pub fn symbol_of(id: FnId, name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("colibri_f{}_{clean}", id.0)
}

fn signature(module: &dyn Module, an: &FnInfo) -> Signature {
    let mut sig = module.make_signature();
    sig.params.push(AbiParam::new(I64));
    for p in &an.params {
        sig.params
            .extend(lower::cl_types(p).into_iter().map(AbiParam::new));
    }
    sig.returns
        .extend(lower::cl_types(&an.ret).into_iter().map(AbiParam::new));
    sig
}

/// Refuses a cycle in the call graph, mutual recursion included: the stack bound of compiled code
/// is the deepest path through an acyclic graph (7.4.8). The `@realtime` pass refuses recursion
/// too; this is the compiler's own check, because the bound depends on it. The refusal is at the
/// call that closes the cycle.
fn refuse_recursion(ans: &BTreeMap<FnId, FnInfo>) -> Result<(), Refusal> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mark {
        /// On the path of the search.
        Open,
        /// Every function under it has been searched.
        Done,
    }
    let callees = |f: &FnId| -> Vec<FnId> { ans[f].calls.iter().rev().copied().collect() };
    let mut marks: HashMap<FnId, Mark> = HashMap::new();
    for root in ans.keys() {
        if marks.contains_key(root) {
            continue;
        }
        // The path from `root`, each function with the callees it has left to search.
        let mut path = vec![(*root, callees(root))];
        marks.insert(*root, Mark::Open);
        while let Some((f, rest)) = path.last_mut() {
            let f = *f;
            let Some(g) = rest.pop() else {
                marks.insert(f, Mark::Done);
                path.pop();
                continue;
            };
            match marks.get(&g) {
                Some(Mark::Done) => {}
                Some(Mark::Open) => {
                    let from = path
                        .iter()
                        .position(|(h, _)| *h == g)
                        .expect("an open function is on the path");
                    let cycle: Vec<&str> = path[from..]
                        .iter()
                        .map(|(h, _)| ans[h].name.as_str())
                        .chain([ans[&g].name.as_str()])
                        .collect();
                    let an = &ans[&f];
                    return Err(an.refusal(
                        an.call_pc(g),
                        format!(
                            "recursion ({}): compiled code needs an acyclic call graph for its \
                             stack bound",
                            cycle.join(" -> ")
                        ),
                    ));
                }
                None => {
                    marks.insert(g, Mark::Open);
                    path.push((g, callees(&g)));
                }
            }
        }
    }
    Ok(())
}

/// The module's flags must have inline stack probes (see [`REQUIRED_FLAGS`]).
fn check_flags(flags: &Flags) -> Result<(), Error> {
    if !flags.enable_probestack() || flags.probestack_strategy() != ProbestackStrategy::Inline {
        return Err(Error::Backend(
            "the module must be set up with `enable_probestack = true` and `probestack_strategy \
             = inline` (aot::REQUIRED_FLAGS): the default strategy calls a probe function, an \
             undefined symbol of the object (design 7.4.5)"
                .into(),
        ));
    }
    Ok(())
}

/// Refuses a function whose machine code references anything but the compiled functions of the
/// module (`own`, by `FuncId`): a Cranelift libcall (`floor` without SSE4.1, a probe function,
/// `memcpy`, ...), a function or data object the module imports, or any other symbol is one the
/// object does not define, and so one the zero-undefined-symbol gate (7.4.5) rejects. The table is
/// how compiled code reaches the runtime; nothing else may be named.
#[cfg(test)]
fn check_symbols(
    name: &str,
    cctx: &cranelift_codegen::Context,
    own: &dyn Fn(FuncId) -> bool,
) -> Result<(), Error> {
    check_symbols_and_data(name, cctx, own, &|_| false)
}

/// [`check_symbols`], where the machine code may also name the data objects `own_data` accepts: the
/// read-only bytes of the string literals that the module defines itself (a data object that the
/// module defines is a symbol of the object, not an undefined one).
fn check_symbols_and_data(
    name: &str,
    cctx: &cranelift_codegen::Context,
    own: &dyn Fn(FuncId) -> bool,
    own_data: &dyn Fn(DataId) -> bool,
) -> Result<(), Error> {
    let Some(code) = cctx.compiled_code() else {
        return Err(Error::Backend(format!("{name}: no compiled code")));
    };
    for r in code.buffer.relocs() {
        let target = match &r.target {
            RelocTarget::Label(_) => continue,
            RelocTarget::ExternalName(ExternalName::User(user)) => {
                // `cranelift-module` names a function of the module `(0, FuncId)` and a data
                // object `(1, DataId)`.
                let n = &cctx.func.params.user_named_funcs()[*user];
                if n.namespace == 0 && own(FuncId::from_u32(n.index)) {
                    continue;
                }
                if n.namespace == 1 && own_data(DataId::from_u32(n.index)) {
                    continue;
                }
                format!("{n:?}")
            }
            RelocTarget::ExternalName(other) => format!("{other:?}"),
        };
        return Err(Error::Backend(format!(
            "{name}: the machine code references {target}, a symbol outside the compiled \
             functions of the module (design 7.4.5: compiled code reaches the runtime only \
             through the table)"
        )));
    }
    Ok(())
}

/// The largest sum of frames over a path of the (acyclic) call graph of each root.
///
/// `calls` and `table` say what each function does **after inlining** (the calls it still
/// makes, and whether it or anything inlined into it calls through the table): a callee that was
/// inlined is part of its caller's frame, and is no longer a frame below it.
fn stack_report(
    ans: &BTreeMap<FnId, FnInfo>,
    calls: &BTreeMap<FnId, BTreeSet<FnId>>,
    table: &BTreeMap<FnId, bool>,
    frames: &BTreeMap<FnId, u64>,
    roots: &[FnId],
    runtime_stack: u64,
    tsan: bool,
) -> StackReport {
    // Post-order over the acyclic graph, so that every callee has its bound before its caller.
    let mut bound: HashMap<FnId, u64> = HashMap::new();
    for root in ans.keys() {
        let mut path = vec![(*root, calls[root].iter().copied().collect::<Vec<_>>())];
        while let Some((f, rest)) = path.last_mut() {
            let f = *f;
            if let Some(g) = rest.pop() {
                if !bound.contains_key(&g) {
                    path.push((g, calls[&g].iter().copied().collect()));
                }
                continue;
            }
            let below = calls[&f]
                .iter()
                .map(|c| bound[c])
                .max()
                .unwrap_or(0)
                .max(if table[&f] || tsan { runtime_stack } else { 0 });
            bound.insert(f, frames[&f] + below);
            path.pop();
        }
    }
    let roots: Vec<(FnId, u64)> = roots.iter().map(|r| (*r, bound[r])).collect();
    StackReport {
        frames: frames.iter().map(|(f, b)| (*f, *b)).collect(),
        largest_frame: frames.values().copied().max().unwrap_or(0),
        bound: roots.iter().map(|(_, b)| *b).max().unwrap_or(0),
        roots,
    }
}

/// Compiles `roots` and everything they call into `module`, with the default [`Options`].
pub fn compile<M: Module>(
    module: &mut M,
    prog: &Program,
    roots: &[FnId],
    line_of: &dyn Fn(Span) -> u32,
) -> Result<Compiled, Error> {
    compile_with(module, prog, roots, line_of, &Options::default())
}

/// Compiles `roots` and everything they call into `module`.
///
/// `line_of` maps a span of the program to its 1-based source line (0 for a span of no file the
/// caller knows), for the refusals and the fault records. A form outside the subset is
/// [`Error::Refused`] and nothing is defined in the module for it. The module must have the
/// [`REQUIRED_FLAGS`]; the stack bound of every root must be within `options.stack_limit`.
pub fn compile_with<M: Module>(
    module: &mut M,
    prog: &Program,
    roots: &[FnId],
    line_of: &dyn Fn(Span) -> u32,
    options: &Options,
) -> Result<Compiled, Error> {
    check_flags(module.isa().flags())?;
    let ct = Contract::running().map_err(Error::Layout)?;
    let env = CompileEnv::for_program(prog);
    // 1. Analyse the call graph from the roots.
    let mut ans: BTreeMap<FnId, FnInfo> = BTreeMap::new();
    let mut queue: Vec<FnId> = roots.to_vec();
    while let Some(f) = queue.pop() {
        if ans.contains_key(&f) {
            continue;
        }
        let def = prog
            .fns
            .get(f.0 as usize)
            .ok_or_else(|| Error::Backend(format!("function {} does not exist", f.0)))?;
        let chunk = compile_body(&def.body, Some(f), &env)
            .map_err(|m| Error::Backend(format!("{}: {m}", def.name)))?;
        let mut an = FnInfo::new(prog, f, Rc::new(chunk), line_of)?;
        if roots.contains(&f) {
            an.check_root()?;
        }
        an.analyse()?;
        queue.extend(an.calls.iter().copied());
        ans.insert(f, an);
    }
    refuse_recursion(&ans)?;
    let (budget, budget_capped) = if options.budget {
        let e = budget::estimate(&ans, prog, &options.budget_policy);
        (e.hints, e.capped)
    } else {
        (
            ans.keys().map(|f| (*f, BudgetHint::UNLIMITED)).collect(),
            BTreeMap::new(),
        )
    };
    // The module values the call graph reads: a literal `const` is folded into the code, every
    // other one is an entry of the const table, numbered by ascending id.
    let read: BTreeSet<GlobalId> = ans
        .values()
        .flat_map(|a| a.globals.iter().copied())
        .collect();
    let mut sites: HashMap<GlobalId, ConstSite> = HashMap::new();
    let (mut consts, mut folded) = (Vec::new(), Vec::new());
    for g in read {
        match fold(prog, g) {
            Some(v) => {
                sites.insert(g, ConstSite::Fold(v));
                folded.push((g, v));
            }
            None => {
                sites.insert(g, ConstSite::Table(consts.len() as u32));
                consts.push(g);
            }
        }
    }
    // The host functions called through a shim, numbered in the order of their ids.
    let shim_ids: BTreeSet<HostFnId> = ans.values().flat_map(|a| a.shims.iter().copied()).collect();
    let shim_index: HashMap<HostFnId, u32> = shim_ids
        .iter()
        .enumerate()
        .map(|(i, id)| (*id, i as u32))
        .collect();
    let shims: Vec<ShimUse> = shim_ids
        .iter()
        .map(|id| host::shim_use(prog, *id, ct.slots.host + shim_index[id]))
        .collect();
    // 2. Declare every function, so that calls can name each other.
    let mut ids: HashMap<FnId, FuncId> = HashMap::new();
    let mut functions = Vec::new();
    for (f, an) in &ans {
        let sig = signature(module, an);
        let symbol = symbol_of(*f, &an.name);
        let id = module
            .declare_function(&symbol, options.function_linkage, &sig)
            .map_err(|e| Error::Backend(e.to_string()))?;
        ids.insert(*f, id);
        functions.push(Lowered {
            fn_id: *f,
            name: an.name.clone(),
            symbol,
            func: id,
        });
    }
    // The only symbols the machine code may name (`check_symbols`).
    let own: BTreeSet<FuncId> = ids.values().copied().collect();
    // The messages of the faults that carry one, numbered once for the whole graph.
    let mut literals: Vec<String> = Vec::new();
    let mut literal_index: HashMap<String, u32> = HashMap::new();
    for an in ans.values() {
        for pc in 0..an.code.len() {
            if let Some(text) = an.message_at(pc)
                && !literal_index.contains_key(text)
            {
                literal_index.insert(text.to_string(), literals.len() as u32);
                literals.push(text.to_string());
            }
        }
    }
    // The string literals that functions load as `str`s: the bytes are data of the module (read
    // only, local to the object, with a zero after them so that no data object is empty), and the
    // code takes their address (design 7.4.6: a `str` passed along is a `(ptr, len)`).
    let mut str_texts: BTreeSet<String> = BTreeSet::new();
    for an in ans.values() {
        str_texts.extend(an.str_texts().into_iter().map(str::to_string));
    }
    let mut str_data: BTreeMap<String, DataId> = BTreeMap::new();
    for (i, text) in str_texts.iter().enumerate() {
        let id = module
            .declare_data(&format!("colibri_str_{i}"), Linkage::Local, false, false)
            .map_err(|e| Error::Backend(e.to_string()))?;
        let mut desc = DataDescription::new();
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        desc.define(bytes.into_boxed_slice());
        module
            .define_data(id, &desc)
            .map_err(|e| Error::Backend(e.to_string()))?;
        str_data.insert(text.clone(), id);
    }
    let own_data: BTreeSet<DataId> = str_data.values().copied().collect();
    // 3. Emit. First the body of every function, callees before callers, so that a caller can
    // take its callees' finished bodies ([`inline`]); then the functions are defined in `FnId`
    // order (the order of the object's tables).
    let frontend = module.target_config();
    let mut cctx = module.make_context();
    let mut fctx = FunctionBuilderContext::new();
    let mut fault_lines = Vec::new();
    let mut vectorized_by: BTreeMap<FnId, Vec<u32>> = BTreeMap::new();
    let by_func: HashMap<FuncId, FnId> = ids.iter().map(|(f, id)| (*id, *f)).collect();
    let graph: BTreeMap<FnId, BTreeSet<FnId>> =
        ans.iter().map(|(f, a)| (*f, a.calls.clone())).collect();
    let mut bodies: BTreeMap<FnId, cranelift_codegen::ir::Function> = BTreeMap::new();
    let mut sizes: BTreeMap<FnId, usize> = BTreeMap::new();
    // What each function does after inlining, for the stack bound: the calls it still makes and
    // whether it (or something inlined into it) calls through the table.
    let mut calls_left: BTreeMap<FnId, BTreeSet<FnId>> = BTreeMap::new();
    let mut table_use: BTreeMap<FnId, bool> = BTreeMap::new();
    let mut used_slots = [0u64; colibri_rt_abi::object::SLOT_MASK_WORDS];
    let mut inlined: Vec<(FnId, FnId)> = Vec::new();
    let order = inline::callees_first(&graph).map_err(|(f, g)| {
        Error::Backend(format!(
            "{} calls {} on a cycle of the call graph, which the compiler should have refused \
             (compiler defect)",
            ans[&f].name, ans[&g].name
        ))
    })?;
    for f in order {
        let an = &ans[&f];
        cctx.clear();
        cctx.func.signature = signature(module, an);
        cctx.func.name = UserFuncName::user(0, f.0);
        let call_conv = cctx.func.signature.call_conv;
        let mut funcs = HashMap::new();
        for c in &an.calls {
            funcs.insert(*c, module.declare_func_in_func(ids[c], &mut cctx.func));
        }
        let mut strs = HashMap::new();
        for text in an.str_texts() {
            strs.insert(
                text.to_string(),
                module.declare_data_in_func(str_data[text], &mut cctx.func),
            );
        }
        // Whether the emitted code calls through the table: what the stack bound counts.
        let table_called;
        {
            let mut b = FunctionBuilder::new(&mut cctx.func, &mut fctx);
            let entry = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.switch_to_block(entry);
            let params: Vec<_> = b.block_params(entry).to_vec();
            let fault_ret = b.create_block();
            let mut em = lower::Em::new(
                b,
                an,
                ct,
                params[0],
                fault_ret,
                &funcs,
                call_conv,
                &shim_index,
                &literal_index,
                &sites,
                &strs,
            );
            let mut pi = 1;
            // The parameters whose type has fewer values than its machine word: the integer types
            // narrower than 64 bits (an `i64` the host passes), and `bool` (`None`, a byte).
            let mut narrow = Vec::new();
            for (i, p) in an.params.iter().enumerate() {
                let n = lower::cl_types(p).len();
                em.bind_param(i as u16, p, &params[pi..pi + n]);
                match prog.fns[f.0 as usize].sig.params.get(i) {
                    Some(colibri_check::types::Ty::Int(t)) if t.bits() < 64 => {
                        narrow.push((Some(*t), params[pi]));
                    }
                    Some(colibri_check::types::Ty::Bool) => narrow.push((None, params[pi])),
                    _ => {}
                }
                pi += n;
            }
            em.vectorize = options.vectorize;
            em.budget = options.budget;
            em.tsan = options.tsan;
            em.promote = options.promote && !options.tsan;
            em.round = lower::round_lowering(module.isa(), options);
            em.select_flushes = lower::select_flushes(module.isa());
            em.tsan_entry();
            if roots.contains(&f) {
                for (t, v) in narrow {
                    match t {
                        Some(t) => em.check_root_param(t, v),
                        None => em.check_root_bool(v),
                    }
                }
            }
            #[cfg(test)]
            {
                em.vector_probe = options.vector_probe;
                em.mutation = options.mutation;
            }
            em.make_blocks();
            em.emit_all()?;
            vectorized_by.insert(f, em.vectorized.clone());
            fault_lines.extend(em.finish_faults().into_iter().map(|l| (f.0, l)));
            table_called = em.table_used;
            for (u, w) in used_slots.iter_mut().zip(em.slots_used) {
                *u |= w;
            }
            em.b.seal_all_blocks();
            em.b.finalize(frontend);
        }
        // Inlining: the callees' finished bodies into this one.
        let mut table = table_called;
        let mut took = Vec::new();
        if options.inline > 0 && !an.calls.is_empty() {
            let mut inliner = inline::Inliner {
                bodies: &bodies,
                sizes: &sizes,
                by_func: &by_func,
                max: usize::from(options.inline),
                taken: 0,
                done: Vec::new(),
            };
            cctx.inline(&mut inliner)
                .map_err(|e| Error::Backend(format!("{}: inlining: {e:?}", an.name)))?;
            took = inliner.done;
        }
        for g in &took {
            table |= table_use[g];
            inlined.push((f, *g));
        }
        calls_left.insert(
            f,
            inline::calls_of(&cctx.func)
                .into_iter()
                .map(|id| by_func[&id])
                .collect(),
        );
        table_use.insert(f, table);
        sizes.insert(f, inline::size(&cctx.func));
        bodies.insert(f, cctx.func.clone());
    }
    let mut frames: BTreeMap<FnId, u64> = BTreeMap::new();
    let mut code: Vec<CodeInfo> = Vec::new();
    let mut promoted: BTreeMap<FnId, promote::Stats> = BTreeMap::new();
    for (f, an) in &ans {
        cctx.clear();
        cctx.func = bodies.remove(f).expect("every function was built");
        // Promotion runs over the finished body, after the callees were inlined into it (the
        // bodies kept for the inliner are the unpromoted ones, so the sizes and the inlining do
        // not depend on it).
        if options.promote && !options.tsan {
            let stats = promote::run(&mut cctx, module.isa())
                .map_err(|e| Error::Backend(format!("{}: promotion: {e:?}", an.name)))?;
            if stats != promote::Stats::default() {
                promoted.insert(*f, stats);
            }
        }
        module
            .define_function(ids[f], &mut cctx)
            .map_err(|e| Error::Backend(format!("{}: {e:?}", an.name)))?;
        check_symbols_and_data(&an.name, &cctx, &|id| own.contains(&id), &|id| {
            own_data.contains(&id)
        })?;
        let layout = cctx
            .compiled_code()
            .and_then(|c| c.buffer.frame_layout())
            .ok_or_else(|| Error::Backend(format!("{}: no frame layout", an.name)))?;
        // From the bottom of the frame to the frame pointer, and the saved frame pointer and the
        // return address above it.
        frames.insert(*f, u64::from(layout.frame_to_fp_offset) + 16);
        let compiled_code = cctx
            .compiled_code()
            .ok_or_else(|| Error::Backend(format!("{}: no compiled code", an.name)))?;
        let size = compiled_code.code_info().total_size;
        let unwind = if options.capture_unwind {
            compiled_code
                .create_unwind_info(module.isa())
                .map_err(|e| Error::Backend(format!("{}: unwind info: {e}", an.name)))?
        } else {
            None
        };
        code.push(CodeInfo {
            fn_id: *f,
            size,
            unwind,
        });
        module.clear_context(&mut cctx);
    }
    let vectorized: Vec<(u32, u32)> = vectorized_by
        .iter()
        .flat_map(|(f, ls)| ls.iter().map(|l| (f.0, *l)))
        .collect();
    fault_lines.sort_unstable();
    fault_lines.dedup();
    let stack = stack_report(
        &ans,
        &calls_left,
        &table_use,
        &frames,
        roots,
        options.runtime_stack,
        options.tsan,
    );
    for (r, bound) in &stack.roots {
        if *bound > options.stack_limit {
            return Err(Error::Stack {
                function: ans[r].name.clone(),
                bound: *bound,
                limit: options.stack_limit,
            });
        }
    }
    Ok(Compiled {
        functions,
        fault_lines,
        shims,
        used_slots,
        stack,
        literals,
        consts,
        folded,
        vectorized,
        code,
        budget,
        budget_capped,
        inlined,
        body_sizes: sizes,
        promoted,
    })
}
