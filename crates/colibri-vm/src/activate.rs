//! `activate`: the hand-over of a processor graph to compiled code (real-time design 8.3; plan
//! row 12, parts 1 and 2).
//!
//! It is built with the `activate` feature (which `aot` includes): the walk needs no compiler. A
//! runner (a plugin's host with `activate` and without the `aot` feature) has no `Program`, and
//! activates from **the object record** the build linked into the plugin ([`activate_record`]): the
//! record carries an activation plan ([`Plan`]: the class names and field names, each field's
//! [`Expect`] or the reason its declared type is refused, the implementation table, the const
//! table) and the layout numbers the compiled code was built against, which the runner compares
//! with its own binary's before anything is walked ([`check_layout`]: the `IoBlock` abi and size,
//! then every number and the hash; a mismatch is [`Reason::Layout`]). [`activate`] is the same walk
//! over the plan of a loaded program (embedders and tests); in a test build it encodes and decodes
//! that plan and asserts the round trip, so the two paths cannot drift apart.
//!
//! **A field is refused by its declared type, up front.** The plan decides each field's promise
//! from the declared type alone, so a class that declares a field of a refused type (a `Map`, a
//! tuple, an `Option` of a non-class, a generic class, a `List[Map[..]]`) is refused by
//! [`activate`] on the first object of that class the walk reaches, even if the field holds a
//! value that would be fine today (an empty `List[Map[int, int]]` has no map in it). This is the
//! rule of design 8.3 (the check is on what compiled code may *assume* about the field, which is
//! its type), and it keeps the refusal independent of the data in the graph.
//!
//! **The const table.** Compiled code reads a module value that is not a folded literal through
//! `IoBlock.consts` ([`ConstEntry`]: a kind and one 64-bit payload). [`Activation::const_entries`]
//! is that table: the plan's consts in the order the compiler numbered them, a number by its bits
//! and a list or class object as the address of the private frozen copy this walk made (the
//! [`Activation`] owns the copy; the entry holds no reference). The embedder points
//! `IoBlock.consts` at it for as long as the activation is live.
//!
//! The Vm builds the `Processor` object graph (`make`); compiled code then reads and writes it in
//! place on the audio thread, without synchronisation, and trusts every tag, kind and borrow
//! flag (7.4, rule 1). That is sound only if nothing else can reach the graph and every field
//! holds what its declared type promises, and this module is where both are established, once, on
//! the main thread:
//!
//! 1. [`Machine::quiesce`] clears what the registers and held temporaries of the main fiber still
//!    refer to, so that the count check below can be exact. The interpreter of this branch leaves
//!    none behind after a finished call (a debug build asserts it at every `Return`), so this is
//!    the defence for the native tier, held temporaries and aborted calls.
//! 2. **The walk** goes over everything reachable from the root, iteratively, and refuses (with
//!    the path from the root, `root.voices[3].cb`) every kind the design refuses: closures, maps,
//!    sets, iterators, tasks, channels, mutexes, weak references, struct, enum and tuple values,
//!    an `Option` of a non-class payload, generic classes, and any `Value::Host`.
//! 3. **The tag check** compares every field of every class object, and every element of every
//!    list, with what its declared type promises: an [`Expect`], which [`expectation`] computes
//!    from the program alone (no compiler types), so that the runner can be given the same numbers
//!    (row 12, part 2). A `Sync` handle must have the kind [`handle_kind`] gives for the type,
//!    which is also where the compiler's kind analysis takes it from, because compiled code never
//!    reads a handle's `kind`; a `Buffer` must have the element type; a class field holds an
//!    object of exactly that class; an interface field holds a `Dyn` whose implementation is for
//!    the interface and its type arguments and (when the caller says which classes have compiled
//!    entries) for a class that has them. `Option[C]` is `none` or the unboxed `SomeObj`; the
//!    boxed form is rewritten, any other `Option` field is refused. A list reached twice is
//!    checked against both declared types: one list cannot be a `List[int]` and a `List[float]`.
//! 4. **Ownership.** Each node's strong count equals the number of references to it from inside
//!    the graph (plus the root's hold, plus the walk's own clone, which is accounted for), its
//!    weak count is zero, a list's `Rc<Guard>` has count 1, and nothing is borrowed or held. So
//!    nothing outside the graph holds a reference to any node (a stale register, a global, a
//!    callback that captured one, the debug leak tracker's weak references).
//! 5. **Private frozen copies.** A frozen object (a `const` aggregate, a `Shared` copy) is not
//!    shared with the Vm, whose header words (a frozen list's `Guard.iterations`) it writes. The
//!    walk replaces every frozen reference with a private frozen deep copy made by
//!    [`FrozenCopier`](colibri_core::frozen::FrozenCopier), which runs **no user code** (never a
//!    user `impl Clone`); one copy per source object, so aliasing is kept. The copies go through
//!    the same checks as any node. `const_roots` (the const table of part 2) are copied and
//!    checked in the same way, through the same memo. A copy of an object whose class has a
//!    `Drop` hook is refused: releasing the copy at `deactivate` would run the hook a second time
//!    for what the program sees as one value.
//! 6. Nothing is changed until every check has passed: the replacements are applied last, so a
//!    refusal leaves the graph as the Vm built it (and it is released through the Vm).
//!
//! On success the caller gets an [`Activation`], the root token: the root's address and class
//! (which selects the entry points), the const table, and the guard words of **every list in the
//! graph and every list in the copies**, recorded once the checks passed (0 for a graph list,
//! `FROZEN | 1` for a copy). After a fault, [`Activation::restore_guards`] stores those words back
//! (a compiled `for x in list` that faulted leaves the iteration hold set; zeroing would unfreeze
//! a copy), and [`Activation::deactivate`] hands the graph back to the Vm, which frees it on the
//! main thread, running every `Drop` hook there. A token that is dropped instead leaks the graph
//! (a host that drops the processor off the main thread must not free on that thread).
//!
//! This module has no `unsafe`: the walk holds `Rc` clones, not pointers, and accounts for them.

use std::collections::HashMap;
use std::fmt;
use std::rc::Rc;

use colibri_check::hir::{FieldDef, Program, TypeDefKind};
use colibri_check::types::{
    ATOMIC_TYPE, BUFFER_SLOT_TYPE, BUFFER_TYPE, FIRST_USER_TYPE, IntTy, OPTION_TYPE,
    PARAM_VALUES_TYPE, RING_TYPE, Ty, TypeId, VARIANT_NONE, VARIANT_SOME, is_slice_type,
};
use colibri_core::buf::ElemKind;
use colibri_core::dispatch::Tables;
use colibri_core::frozen::{CopyError, FrozenCopier, Refused, Step};
use colibri_core::heap::ListObj;
#[cfg(target_pointer_width = "64")]
use colibri_core::layout::{Layout, LayoutError};
use colibri_core::prelude::*;
use colibri_core::sync::{KIND_BOOL, KIND_FLOAT, KIND_INT, KIND_PARAMS, SlotHold};
use colibri_core::value::Value;
pub use colibri_rt_abi::ConstEntry;
use colibri_rt_abi::object::ObjectView;
use colibri_rt_abi::{
    CONST_BOOL, CONST_F32, CONST_FLOAT, CONST_INT, CONST_OBJ, CONST_STR, CONST_U64,
};

use crate::{Machine, QuiesceError, VmFiber};

mod plan;
#[cfg(all(test, target_pointer_width = "64"))]
mod tests;
pub use plan::{
    ClassPlan, ConstPlan, FieldPlan, ImplPlan, ImplTarget, ParamPlan, Plan, PlanError, Promise,
};

pub use colibri_rt_abi::hash::{HashMismatch, ProgramId};
pub use colibri_rt_abi::{RtShim, ShimTy};

/// The version of `colibri` that the program hash covers: this crate's, which every crate of the
/// workspace shares. The build ([`crate::aot`]) and a runner (`colibri-runtime`) both take it from
/// here, so an object made by another release is refused at `activate`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// What a runner has to compare with an object's recorded program hash (design 7.2): the bytes of
/// the pack it loaded (see [`colibri_rt_abi::hash`] for which), this build's [`VERSION`] and the
/// hash of its own layout numbers. Computed without the compiler.
///
/// # Errors
///
/// [`Reason::Layout`] if this binary has no layout contract (a target that is not 64-bit).
pub fn program_id(pack: &[u8]) -> Result<ProgramId<'_>, Reason> {
    program_id_for(pack, VERSION)
}

/// [`program_id`] for another `version` string (tests, and embedders that name their own build).
pub fn program_id_for<'a>(pack: &'a [u8], version: &'a str) -> Result<ProgramId<'a>, Reason> {
    #[cfg(target_pointer_width = "64")]
    {
        let layout = contract_layout().map_err(|e| Reason::Layout(e.to_string()))?;
        Ok(ProgramId {
            pack,
            version,
            layout_hash: layout.hash(),
        })
    }
    #[cfg(not(target_pointer_width = "64"))]
    {
        let _ = (pack, version);
        Err(Reason::Layout(
            "compiled code is for 64-bit targets; this runtime is not one".to_string(),
        ))
    }
}

/// The host's C-ABI shims by `module.name`, for the check of an object's shim table
/// ([`ActivateOptions::host_shims`]).
pub type ShimLookup<'a> = &'a dyn Fn(&str) -> Option<RtShim>;

/// What `activate` can be given besides the root.
#[derive(Default)]
pub struct ActivateOptions<'a> {
    /// `activate_record` only: accept an object built in ThreadSanitizer hook mode (a test
    /// configuration whose table needs the sanitizer's hooks). Off for every production runner.
    pub allow_hook_mode: bool,
    /// `activate_record` only: the shims the host fills the host slots of its table with, by
    /// `module.name` (the same lookup as `RtTableBuilder::with_object_shims`). Every shim in the
    /// record's shim table must be there, with the signature the code was compiled against and
    /// a function pointer; `None` is a host with no shims, which a record that calls a host
    /// function is refused by.
    pub host_shims: Option<ShimLookup<'a>>,
    /// Further values for the const table, after the plan's own (which `activate` reads from the
    /// machine's globals): each value with its declared type, for the program path only (the
    /// record path has no types to compute an expectation from). Each must be a frozen aggregate
    /// or a leaf; the copies go through the same checks as the graph and are in
    /// [`Activation::const_table`], in this order.
    pub const_roots: Vec<(Value, Ty)>,
    /// The module values the compiled call graph reads through the const table (`Compiled::consts`
    /// of the compiler, in the table's order), for the program path: `activate` reads each from
    /// the machine's globals and copies it. The record path takes them from the record.
    pub const_globals: Vec<colibri_check::hir::GlobalId>,
    /// Test hook: runs once the copies exist and before any check, with the copies. A test uses
    /// it to hold an outside reference to one (a stale register).
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub after_copies: Option<Box<dyn FnMut(&[Value]) + 'a>>,
    /// Test hook (row 14, the third TSan positive control): the walk **shares** a frozen list with
    /// the Vm instead of replacing it by a private copy, which is what design 8.3 forbids: the
    /// frozen bit and the iteration count are one word of the list's guard, and the Vm writes it
    /// whenever it iterates the list. Compiled code then reads that word on every element write,
    /// and ThreadSanitizer must report the two threads. The count check is skipped for such a list
    /// (the Vm's own references to it are not the graph's).
    #[cfg(test)]
    pub share_frozen_lists: bool,
}

/// Why `activate` refused.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Reason {
    /// The object record cannot be read: not a record, another format, damaged, or its
    /// activation plan is (`activate_record` only).
    Object(String),
    /// The compiled code was built for another layout than this runtime has (the numbers or
    /// their hash, the `IoBlock` abi or size): it must not run (design 7.4.6; `activate_record`
    /// only).
    Layout(String),
    /// The object was not made from the program the runner loaded, by this `colibri`, with
    /// options it accepts: its recorded program hash is not the one computed from the pack, this
    /// build's version and layout, and the options the record holds (design 7.2;
    /// `activate_record` only). A stale object, an object of another `colibri` build and an
    /// object built with other options are all this.
    Program(HashMismatch),
    /// The host's shims are not the ones the object's shim table names: one is missing, has
    /// another signature or a null function pointer (design 7.4.5; `activate_record` only).
    Shim(String),
    /// The machine is not idle (see [`Machine::quiesce`]).
    Quiesce(QuiesceError),
    /// The debug leak tracker keeps weak references to every class object.
    LeakTracker,
    /// The root is not a class object (or an interface value over one).
    RootNotAnObject { found: &'static str },
    /// The root is frozen, so compiled code could not write its fields.
    FrozenRoot,
    /// A kind of value that the graph does not allow (`closure`, `map`, `set`, `iterator`,
    /// `weak reference`, `struct value`, `enum value`, `tuple value`, `host object`, a prelude
    /// class such as `Task` or `Channel`, ...).
    Refused(String),
    /// An `Option` whose payload is not a class.
    OptionPayload,
    /// A generic class: a `ClassObj`'s type id does not carry the type arguments.
    GenericClass(String),
    /// A `Buffer` that is frozen, or under a `const` or `Shared` root: it has no frozen copy.
    Buffer,
    /// A const root that is not frozen.
    ConstNotFrozen,
    /// A value of another kind than the declared type promises.
    WrongTag {
        expected: String,
        found: &'static str,
    },
    /// An object of another class than the declared one.
    WrongClass { expected: String, found: String },
    /// A `Sync` handle whose kind is not the declared type's.
    WrongHandleKind { expected: u32, found: u32 },
    /// A `Ring` whose slots are not those of the declared element type (another number of words
    /// or another kind of word, or a scalar where a class is declared).
    WrongRingShape { expected: String, found: String },
    /// A `BufferSlot` whose audio side is held already: by another activation that has the same
    /// slot in its graph, or by a call inside it at this moment. Activation holds the audio side
    /// of every slot of the graph until `deactivate` (design 8.3), so that a copy of the handle
    /// outside the graph cannot latch, read or collect under compiled code.
    ///
    /// The flag cannot tell the two causes apart. A refusal because **a checked call is inside
    /// the side** (another thread in the middle of `latch`, `current` or `swapped` on a copy of
    /// the handle) is transient: a retry a moment later may succeed. One because **another
    /// activation holds it** lasts until that activation is deactivated (two live activations
    /// never share a slot).
    SlotInUse,
    /// A `BufferSlot` of another element type than the declared one.
    WrongSlotElem { expected: String, found: String },
    /// A handle of a type with no compiled form (an `Atomic` of something but `bool`, `int`,
    /// `float`).
    UnsupportedHandle(String),
    /// A `Buffer` of another element type.
    WrongElem {
        expected: &'static str,
        found: &'static str,
    },
    /// An interface value whose implementation is not for the field's interface, for the class
    /// it holds.
    Dyn(String),
    /// An object with another number of fields than its class declares.
    FieldCount { declared: usize, found: usize },
    /// A node is in the middle of an access (a `with`, an `update`, a field borrow).
    Borrowed,
    /// A list that is iterated or has a live place.
    Held { iterations: u32, places: u32 },
    /// A node that something outside the graph references too.
    SharedOutside { strong: usize, expected: usize },
    /// A node with a weak reference to it.
    WeakReference { weak: usize },
    /// A list whose guard is held by something else (an iteration token, a place).
    GuardShared { strong: usize, weak: usize },
    /// One list reached under two declared types (`List[int]` at one path, `List[float]` at
    /// another): compiled code would read it as both.
    ListTypes {
        here: String,
        first: String,
        first_at: String,
    },
    /// A private frozen copy of an object whose class (named) has a `Drop` hook.
    DropHook(String),
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reason::Object(why) => write!(f, "{why}"),
            Reason::Layout(why) => write!(f, "{why}"),
            Reason::Program(why) => write!(f, "{why}"),
            Reason::Shim(why) => write!(f, "{why}"),
            Reason::Quiesce(e) => write!(f, "{e}"),
            Reason::LeakTracker => write!(
                f,
                "the debug leak tracker is on: it keeps weak references to every class object; \
                 run without it"
            ),
            Reason::RootNotAnObject { found } => {
                write!(f, "the processor is {found}, not a class object")
            }
            Reason::FrozenRoot => write!(f, "the processor object is frozen"),
            Reason::Refused(what) => write!(
                f,
                "{what} cannot be part of a processor: {}",
                if what.contains("struct") || what.contains("enum") || what.contains("tuple") {
                    "copy configuration into scalar fields in `make`"
                } else if what.contains("host") {
                    "a host object is a slot of the Vm's heap that the main thread grows and \
                     empties; take the numbers it holds"
                } else {
                    "compiled code has no form for it"
                }
            ),
            Reason::OptionPayload => write!(
                f,
                "an `Option` whose payload is not a class object (only `Option[C]` of a class is \
                 supported)"
            ),
            Reason::GenericClass(name) => write!(
                f,
                "`{name}` is a generic class (an object does not carry its type arguments)"
            ),
            Reason::Buffer => write!(
                f,
                "a `Buffer` that is frozen or under a `const` or `Shared` value: a frozen buffer \
                 has no copy in phase 1"
            ),
            Reason::ConstNotFrozen => write!(f, "a const that is not frozen"),
            Reason::WrongTag { expected, found } => {
                write!(f, "holds {found}, the declared type is `{expected}`")
            }
            Reason::WrongClass { expected, found } => {
                write!(
                    f,
                    "holds an object of class `{found}`, the declared class is `{expected}`"
                )
            }
            Reason::WrongHandleKind { expected, found } => write!(
                f,
                "holds a handle of kind {found}, the declared type needs kind {expected}"
            ),
            Reason::WrongRingShape { expected, found } => write!(
                f,
                "holds a `Ring` of {found}, the declared type needs {expected}"
            ),
            Reason::SlotInUse => f.write_str(
                "holds a `BufferSlot` whose audio side is held already (another activation has it in \
                 its graph, or a call is inside it)",
            ),
            Reason::WrongSlotElem { expected, found } => write!(
                f,
                "holds a `BufferSlot` of `{found}` buffers, the declared type needs `{expected}`"
            ),
            Reason::UnsupportedHandle(ty) => {
                write!(f, "`{ty}` has no compiled form")
            }
            Reason::WrongElem { expected, found } => write!(
                f,
                "holds a buffer of `{found}`, the declared element type is `{expected}`"
            ),
            Reason::Dyn(why) => write!(f, "interface value: {why}"),
            Reason::FieldCount { declared, found } => write!(
                f,
                "the object has {found} fields, its class declares {declared}"
            ),
            Reason::Borrowed => write!(f, "is borrowed (an access is in progress)"),
            Reason::Held { iterations, places } => write!(
                f,
                "is held ({iterations} iteration(s), {places} place(s)): a list under iteration"
            ),
            Reason::SharedOutside { strong, expected } => write!(
                f,
                "has {strong} references, {expected} of them from inside the graph: something \
                 outside (a global, a callback, a register) holds it"
            ),
            Reason::WeakReference { weak } => {
                write!(f, "has {weak} weak reference(s) to it")
            }
            Reason::GuardShared { strong, weak } => write!(
                f,
                "its guard has {strong} strong and {weak} weak reference(s), not 1 and 0"
            ),
            Reason::ListTypes {
                here,
                first,
                first_at,
            } => write!(
                f,
                "the declared type is `{here}`, but the same list is also `{first}` at \
                 `{first_at}`: one list cannot be both"
            ),
            Reason::DropHook(class) => write!(
                f,
                "a frozen object of class `{class}`, which has a `Drop` hook: the graph would get \
                 a private copy, and releasing it at `deactivate` would run the hook a second time \
                 for one value; keep frozen values of this class out of the processor"
            ),
        }
    }
}

/// An `activate` that did not happen: where in the graph, and why. Nothing is live.
#[derive(Clone, Debug, PartialEq)]
pub struct ActivateError {
    /// The path from the root (`root.voices[3].cb`) or from a const root (`const[0].items`).
    pub path: String,
    pub reason: Reason,
}

impl fmt::Display for ActivateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot activate: {}: {}", self.path, self.reason)
    }
}

impl std::error::Error for ActivateError {}

// ---- what a declared type promises ----

/// What a value of a declared type must be for compiled code to use it as that type (the tag
/// check of design 8.3). [`expectation`] computes it from the program alone, with no compiler
/// types, so that part 2 of row 12 can carry it in the object for the runner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expect {
    /// `()`.
    Unit,
    /// `bool`.
    Bool,
    /// An integer type other than `u64`: a `Value::Int`.
    Int,
    /// `u64`: a `Value::U64`.
    U64,
    /// `float`.
    Float,
    /// `f32`.
    F32,
    /// `char`.
    Char,
    /// A raw pointer.
    Ptr,
    /// `str`: a shared leaf (leaf rule (a)).
    Str,
    /// `Bytes`: a shared leaf.
    Bytes,
    /// A list each of whose elements is what the inner expectation says.
    List(Box<Expect>),
    /// `Option[C]` of a non-generic class: `none`, or `some` of an object of exactly that class.
    Option(TypeId),
    /// An object of exactly this non-generic class.
    Class(TypeId),
    /// An interface value of this interface with these type arguments (as text, [`Plan::args_key`]:
    /// compared for equality with the implementation's).
    Dyn(TypeId, String),
    /// A `Buffer` of this element type.
    Buf(ElemKind),
    /// A `Sync` handle of this kind (`colibri_core::sync::KIND_*`, [`handle_kind`]).
    Handle(u32),
    /// A `Ring` handle whose slots are `count` words (plus 256 for a class element), the kind of
    /// each as two bits of `codes` (`colibri_core::sync::RingShape::decode`).
    Ring { count: u32, codes: u64 },
    /// A `BufferSlot` handle whose buffers have this element type (the number of
    /// `colibri_core::buf::ElemKind`).
    Slot(ElemKind),
    /// An object of an `@io` class (core row 21): the call's `IoBlock`. It has no value and no
    /// machine parameter, so there is nothing to check or to pass; it is promised by a parameter
    /// of an entry only (a field, a module value or a list element of this type is refused).
    Io,
}

/// The element type a `BufferSlot[T]` of type `ty` must have (design 8.4: the five buffer
/// element types), or why the type has no compiled form.
fn slot_expectation(program: &Program, ty: &Ty) -> Result<Expect, Reason> {
    let Ty::Adt(_, args) = ty else {
        return Err(Reason::UnsupportedHandle(ty.render(&program.types)));
    };
    args.first()
        .and_then(colibri_check::types::buffer_elem_code)
        .and_then(ElemKind::from_u8)
        .map(Expect::Slot)
        .ok_or_else(|| Reason::UnsupportedHandle(ty.render(&program.types)))
}

/// The slot shape a `Ring[T]` of type `ty` must have, as the two numbers of [`Expect::Ring`], or
/// why the element type has no compiled form (design 8.4: a number, a `bool`, or a non-generic
/// class whose fields are those).
fn ring_expectation(program: &Program, ty: &Ty) -> Result<Expect, Reason> {
    let Ty::Adt(_, args) = ty else {
        return Err(Reason::UnsupportedHandle(ty.render(&program.types)));
    };
    let unsupported = || Reason::UnsupportedHandle(ty.render(&program.types));
    let code = |t: &Ty| match t {
        Ty::Bool => Some(1u64),
        Ty::Int(IntTy::I64) => Some(2),
        Ty::Float => Some(3),
        _ => None,
    };
    match args.as_slice() {
        [t] if code(t).is_some() => Ok(Expect::Ring {
            count: 1,
            codes: code(t).unwrap_or(0),
        }),
        [Ty::Adt(id, a)] if a.is_empty() && id.0 >= FIRST_USER_TYPE => {
            let def = program.types.get(id.0 as usize).ok_or_else(unsupported)?;
            let fields = def.fields();
            if !matches!(def.kind, TypeDefKind::Class { .. })
                || !def.params.is_empty()
                || fields.is_empty()
                || fields.len() > colibri_check::types::RING_MAX_FIELDS
            {
                return Err(unsupported());
            }
            let mut codes = 0u64;
            for (i, f) in fields.iter().enumerate() {
                match code(&f.ty).filter(|_| !f.weak) {
                    Some(c) => codes |= c << (2 * i),
                    None => return Err(unsupported()),
                }
            }
            Ok(Expect::Ring {
                count: fields.len() as u32 | 256,
                codes,
            })
        }
        _ => Err(unsupported()),
    }
}

/// The handle kind number (the layout contract's `sync.kind.*`: `colibri_core::sync::KIND_BOOL`,
/// `KIND_INT`, `KIND_FLOAT`, `KIND_PARAMS`) that a field, parameter or element of type `ty` must
/// hold, or `None` when `ty` is not an `Atomic[bool]`, `Atomic[int]`, `Atomic[float]` or a
/// `ParamValues`. The one source of these numbers: the compiler's kind analysis takes its handle
/// kinds from here, and compiled code never reads a handle's `kind` word (the checker typed every
/// access), so the walk compares it with this number for every handle it finds: a host that put
/// an `Atomic[bool]` where the program says `Atomic[int]` is refused instead of being read as the
/// wrong type.
pub fn handle_kind(ty: &Ty) -> Option<u32> {
    match ty {
        Ty::Adt(ATOMIC_TYPE, args) => match args.as_slice() {
            [Ty::Bool] => Some(KIND_BOOL),
            [Ty::Int(IntTy::I64)] => Some(KIND_INT),
            [Ty::Float] => Some(KIND_FLOAT),
            _ => None,
        },
        Ty::Adt(PARAM_VALUES_TYPE, _) => Some(KIND_PARAMS),
        Ty::Adt(RING_TYPE, _) => Some(colibri_core::sync::KIND_RING),
        Ty::Adt(BUFFER_SLOT_TYPE, _) => Some(colibri_core::sync::KIND_BUFFER_SLOT),
        _ => None,
    }
}

/// What a value of type `ty` must be in the graph, or why no value of that type may be part of
/// it (design 8.3: refused by the declared type, whatever the value is). A pure function of the
/// program.
pub fn expectation(program: &Program, ty: &Ty) -> Result<Expect, Reason> {
    let refused = |what: &str| Err(Reason::Refused(what.to_string()));
    let user_class = |id: TypeId| {
        program.types.get(id.0 as usize).is_some_and(|d| {
            matches!(d.kind, TypeDefKind::Class { .. })
                && id.0 >= FIRST_USER_TYPE
                && d.params.is_empty()
        })
    };
    Ok(match ty {
        Ty::Int(IntTy::U64) => Expect::U64,
        Ty::Int(_) => Expect::Int,
        Ty::Float => Expect::Float,
        Ty::F32 => Expect::F32,
        Ty::Bool => Expect::Bool,
        Ty::Char => Expect::Char,
        Ty::Unit => Expect::Unit,
        Ty::Ptr(_) => Expect::Ptr,
        Ty::Str => Expect::Str,
        Ty::Bytes => Expect::Bytes,
        Ty::List(inner) => match expectation(program, inner)? {
            Expect::Io => return refused(IO_NOT_STORED),
            e => Expect::List(Box::new(e)),
        },
        // `Option[C]` of a class, and nothing else (design 7.4.6).
        Ty::Option(inner) => match inner.as_ref() {
            Ty::Adt(cid, cargs) if cargs.is_empty() && user_class(*cid) => Expect::Option(*cid),
            _ => return Err(Reason::OptionPayload),
        },
        Ty::Dyn(iface, args) => Expect::Dyn(*iface, Plan::args_key(args)),
        Ty::Adt(id, args) if *id == BUFFER_TYPE => {
            match args
                .first()
                .and_then(colibri_check::types::buffer_elem_code)
                .and_then(ElemKind::from_u8)
            {
                Some(e) => Expect::Buf(e),
                None => return refused("a buffer of an element type buffers do not have"),
            }
        }
        Ty::Adt(id, _) if is_slice_type(*id) => return refused("a lent slice"),
        Ty::Adt(id, _) if *id == RING_TYPE => ring_expectation(program, ty)?,
        Ty::Adt(id, _) if *id == BUFFER_SLOT_TYPE => slot_expectation(program, ty)?,
        Ty::Adt(id, _) if *id == ATOMIC_TYPE || *id == PARAM_VALUES_TYPE => match handle_kind(ty) {
            Some(k) => Expect::Handle(k),
            None => return Err(Reason::UnsupportedHandle(ty.render(&program.types))),
        },
        Ty::Adt(id, args) => {
            let Some(def) = program.types.get(id.0 as usize) else {
                return refused("a value of an unknown type");
            };
            match &def.kind {
                TypeDefKind::Class { .. } if id.0 >= FIRST_USER_TYPE => {
                    if !args.is_empty() || !def.params.is_empty() {
                        return Err(Reason::GenericClass(def.name.clone()));
                    }
                    Expect::Class(*id)
                }
                TypeDefKind::Class { .. } => {
                    return refused(&format!("a `{}` (a runtime class)", def.name));
                }
                TypeDefKind::HostClass if def.io_class => Expect::Io,
                TypeDefKind::HostClass => {
                    return refused(&format!("a host object (`{}`)", def.name));
                }
                TypeDefKind::Struct { .. } => return refused("a struct value"),
                _ => return refused("an enum value"),
            }
        }
        Ty::Tuple(_) => return refused("a tuple value"),
        Ty::Map(..) => return refused("a map"),
        Ty::Set(_) => return refused("a set"),
        Ty::Fn(..) => return refused("a closure"),
        Ty::Range(_) => return refused("a range"),
        Ty::Never | Ty::Param(..) | Ty::Infer(_) | Ty::Error => {
            return refused("a value of an unresolved type");
        }
    })
}

/// Why an `@io` value is not a field, a module value or an element: it is the call's `IoBlock`.
const IO_NOT_STORED: &str =
    "an `@io` value (the call's `IoBlock`: it is a parameter, never stored)";

/// [`expectation`] for a type that is stored (a field, a module value): an `@io` value is not.
pub(crate) fn stored_expectation(program: &Program, ty: &Ty) -> Result<Expect, Reason> {
    match expectation(program, ty)? {
        Expect::Io => Err(Reason::Refused(IO_NOT_STORED.to_string())),
        e => Ok(e),
    }
}

/// What a field of a class promises: [`expectation`] of its type, and a `weak` field is refused
/// (no weak reference in the graph). The per-class field expectations are this, field by field.
pub fn field_expectation(program: &Program, field: &FieldDef) -> Result<Expect, Reason> {
    if field.weak {
        return Err(Reason::Refused("a weak reference".into()));
    }
    stored_expectation(program, &field.ty)
}

// ---- the walk ----

#[derive(Clone, Copy, Debug)]
enum Hop {
    Field(TypeId, usize),
    Index(usize),
    /// From an interface value to the object it holds: not shown.
    Inner,
}

#[derive(Clone, Copy, Debug)]
enum Origin {
    Root,
    Const(usize),
    Node(usize, Hop),
}

enum Kind {
    Obj,
    /// A list: the declared element type as written (for messages) and what it promises. A list
    /// reached again must be reached under the same promise.
    List(String, Expect),
    Dyn(TypeId),
    Buf,
    /// A boxed `some(obj)` that is rewritten to `SomeObj`.
    Boxed,
}

struct Node {
    /// The walk's own clone of the node (accounted for in the count check).
    value: Value,
    kind: Kind,
    copy: bool,
    edges: usize,
    origin: Origin,
    root: bool,
}

#[derive(Clone, Copy)]
enum SlotRef {
    None,
    Field(usize, usize),
    Elem(usize, usize),
}

struct Patch {
    slot: SlotRef,
    value: Value,
}

/// A declared type as the walk sees it: how to show it, and what it promises (or why it is
/// refused).
struct Decl {
    name: String,
    expect: Promise,
}

/// The element type of a declared `List[T]` as written, for messages (`List[int]` gives `int`).
fn list_elem_name(name: &str) -> String {
    name.strip_prefix("List[")
        .and_then(|r| r.strip_suffix(']'))
        .unwrap_or(name)
        .to_string()
}

struct Walk<'a> {
    plan: &'a Plan,
    /// The machine's dispatch tables: which classes have a `Drop` hook.
    drops: &'a Tables,
    copier: FrozenCopier,
    nodes: Vec<Node>,
    index: HashMap<usize, usize>,
    todo: Vec<usize>,
    patches: Vec<Patch>,
    /// The `BufferSlot`s the walk met, once each, with where the first was met: what the audio
    /// side latches at every block, and what the activation holds.
    slots: Vec<(std::sync::Arc<colibri_core::sync::SlotBuf>, Origin)>,
    /// The `Ring`s the walk met, once each.
    rings: Vec<std::sync::Arc<colibri_core::sync::RingBuf>>,
    /// See [`ActivateOptions::share_frozen_lists`].
    #[cfg(test)]
    share_lists: bool,
}

impl Walk<'_> {
    /// Whether `v` is a frozen list that this walk shares instead of copying (never outside the
    /// tests).
    fn shared(&self, v: &Value) -> bool {
        #[cfg(test)]
        if self.share_lists {
            return matches!(v, Value::List(l) if l.guard().is_frozen());
        }
        let _ = v;
        false
    }

    /// Whether `v` is one of the graph's private frozen copies, or a list the walk shares in its
    /// place.
    fn is_copy(&self, v: &Value) -> bool {
        self.copier.is_copy(v) || self.shared(v)
    }
}

fn addr<T: ?Sized>(rc: &Rc<T>) -> usize {
    Rc::as_ptr(rc).cast::<()>() as usize
}

fn addr_of(v: &Value) -> Option<usize> {
    match v {
        Value::Obj(o) | Value::SomeObj(o) => Some(addr(o)),
        Value::List(l) => Some(addr(l)),
        Value::Dyn(d) => Some(addr(d)),
        Value::Buf(b) => Some(addr(b)),
        Value::Enum(e) => Some(addr(e)),
        _ => None,
    }
}

fn counts(v: &Value) -> (usize, usize) {
    match v {
        Value::Obj(o) | Value::SomeObj(o) => (Rc::strong_count(o), Rc::weak_count(o)),
        Value::List(l) => (Rc::strong_count(l), Rc::weak_count(l)),
        Value::Dyn(d) => (Rc::strong_count(d), Rc::weak_count(d)),
        Value::Buf(b) => (Rc::strong_count(b), Rc::weak_count(b)),
        Value::Enum(e) => (Rc::strong_count(e), Rc::weak_count(e)),
        _ => (0, 0),
    }
}

/// The name of what a value is, for a message.
fn tag_name(v: &Value) -> &'static str {
    match v {
        Value::Unit => "`()`",
        Value::Bool(_) => "a `bool`",
        Value::Int(_) => "an integer",
        Value::U64(_) => "a `u64`",
        Value::Ptr(_) => "a pointer",
        Value::Float(_) => "a `float`",
        Value::F32(_) => "an `f32`",
        Value::Char(_) => "a `char`",
        Value::Str(_) => "a string",
        Value::Bytes(_) => "bytes",
        Value::ByteBuf(_) => "a byte builder",
        Value::Struct(_) => "a struct value",
        Value::Tuple(_) => "a tuple value",
        Value::Enum(_) => "an enum value",
        Value::List(_) => "a list",
        Value::Map(_) => "a map",
        Value::Set(_) => "a set",
        Value::Obj(_) => "an object",
        Value::SomeObj(_) => "`some(object)`",
        Value::Host(_) => "a host object",
        Value::Weak(_) => "a weak reference",
        Value::Dyn(_) => "an interface value",
        Value::Fn(..) => "a function value",
        Value::Closure(_) => "a closure",
        Value::Cell(_) => "a captured variable",
        Value::Range(_) => "a range",
        Value::Iter(_) => "an iterator",
        Value::Buf(_) => "a buffer",
        Value::Sync(_) => "a sync handle",
    }
}

/// The kinds that are refused whatever the declared type says.
fn refused_by_value(v: &Value) -> Option<&'static str> {
    Some(match v {
        Value::Struct(_) => "a struct value",
        Value::Tuple(_) => "a tuple value",
        Value::Enum(e) if e.ty != OPTION_TYPE => "an enum value",
        Value::Map(_) => "a map",
        Value::Set(_) => "a set",
        Value::Closure(_) => "a closure",
        Value::Host(_) => "a host object",
        Value::Weak(_) => "a weak reference",
        Value::Iter(_) => "an iterator",
        Value::Fn(..) => "a function value",
        _ => return None,
    })
}

fn is_boxed_some(v: &Value) -> Option<&Value> {
    match v {
        Value::Enum(e)
            if e.ty == OPTION_TYPE
                && e.variant == VARIANT_SOME
                && e.payload.len() == 1
                && matches!(e.payload[0], Value::Obj(_) | Value::SomeObj(_)) =>
        {
            Some(&e.payload[0])
        }
        _ => None,
    }
}

fn is_none(v: &Value) -> bool {
    matches!(v, Value::Enum(e) if e.ty == OPTION_TYPE && e.variant == VARIANT_NONE && e.payload.is_empty())
}

/// Whether `v` is a frozen object, list or interface value (what the walk replaces by a copy).
fn frozen_ref(v: &Value) -> bool {
    match v {
        Value::Obj(o) | Value::SomeObj(o) => o.is_frozen(),
        Value::List(l) => l.guard().is_frozen(),
        Value::Dyn(d) => matches!(&d.val, Value::Obj(o) if o.is_frozen()),
        other => {
            matches!(is_boxed_some(other), Some(Value::Obj(o) | Value::SomeObj(o)) if o.is_frozen())
        }
    }
}

impl<'a> Walk<'a> {
    fn path(&self, mut at: Origin) -> String {
        let mut parts: Vec<String> = Vec::new();
        loop {
            match at {
                Origin::Root => {
                    parts.push("root".to_string());
                    break;
                }
                Origin::Const(i) => {
                    parts.push(self.const_label(i));
                    break;
                }
                Origin::Node(n, hop) => {
                    match hop {
                        Hop::Field(ty, i) => {
                            parts.push(format!(".{}", self.field_name(ty, i)));
                        }
                        Hop::Index(i) => parts.push(format!("[{i}]")),
                        Hop::Inner => {}
                    }
                    at = self.nodes[n].origin;
                }
            }
        }
        parts.reverse();
        parts.concat()
    }

    fn field_name(&self, class: TypeId, i: usize) -> String {
        self.plan
            .classes
            .get(&class.0)
            .and_then(|c| c.fields.get(i))
            .map_or_else(|| i.to_string(), |f| f.name.clone())
    }

    /// How a const root starts a path: `const.NAME` for the plan's own, `const[i]` for the extra
    /// roots of [`ActivateOptions::const_roots`].
    fn const_label(&self, i: usize) -> String {
        match self.plan.consts.get(i) {
            Some(c) => format!("const.{}", c.name),
            None => format!("const[{}]", i - self.plan.consts.len()),
        }
    }

    fn err(&self, at: Origin, reason: Reason) -> ActivateError {
        ActivateError {
            path: self.path(at),
            reason,
        }
    }

    fn copy_err(&self, at: Origin, e: CopyError) -> ActivateError {
        // The steps of the copy continue the path of the frozen root.
        let mut path = self.path(at);
        for s in &e.path {
            match *s {
                Step::Field(ty, i) => path.push_str(&format!(".{}", self.field_name(ty, i))),
                Step::Index(i) => path.push_str(&format!("[{i}]")),
            }
        }
        let reason = match e.refused {
            Refused::Buffer => Reason::Buffer,
            Refused::Kind("option of a non-class payload") => Reason::OptionPayload,
            Refused::Kind(k) => Reason::Refused(k.to_string()),
        };
        ActivateError { path, reason }
    }

    /// A value that is not what the declared type (written `ty`) promises.
    fn mismatch(&self, at: Origin, v: &Value, ty: &str) -> ActivateError {
        let reason = match refused_by_value(v) {
            Some(what) => Reason::Refused(what.to_string()),
            None => Reason::WrongTag {
                expected: ty.to_string(),
                found: tag_name(v),
            },
        };
        self.err(at, reason)
    }

    /// Checks one value against its declared type and files it: the effective value comes back
    /// (the copy, when the value was frozen). `parent` is the node that holds it, `slot` where
    /// a replacement goes.
    fn visit(
        &mut self,
        at: Origin,
        parent: Option<usize>,
        v: &Value,
        decl: &Decl,
        slot: SlotRef,
    ) -> Result<Value, ActivateError> {
        let exp = decl.expect.clone().map_err(|r| self.err(at, r))?;
        self.visit_as(at, parent, v, &decl.name, &exp, slot)
    }

    /// [`Walk::visit`] with the expectation of `ty` already known (the elements of a list).
    fn visit_as(
        &mut self,
        at: Origin,
        parent: Option<usize>,
        v: &Value,
        ty: &str,
        exp: &Expect,
        slot: SlotRef,
    ) -> Result<Value, ActivateError> {
        let mut v = v.clone();
        if let Value::Buf(b) = &v
            && b.is_frozen()
        {
            return Err(self.err(at, Reason::Buffer));
        }
        // A frozen reference is replaced by the graph's own frozen copy, which is then checked
        // like any node.
        if frozen_ref(&v) && !self.is_copy(&v) {
            let copy = self.copier.copy(&v).map_err(|e| self.copy_err(at, e))?;
            if !matches!(slot, SlotRef::None) {
                self.patches.push(Patch {
                    slot,
                    value: copy.clone(),
                });
            }
            v = copy;
        }
        let plain = |me: &Self, ok: bool, v: &Value| -> Result<Value, ActivateError> {
            if ok {
                Ok(v.clone())
            } else {
                Err(me.mismatch(at, v, ty))
            }
        };
        match exp {
            Expect::U64 => plain(self, matches!(v, Value::U64(_)), &v),
            Expect::Int => plain(self, matches!(v, Value::Int(_)), &v),
            Expect::Float => plain(self, matches!(v, Value::Float(_)), &v),
            Expect::F32 => plain(self, matches!(v, Value::F32(_)), &v),
            Expect::Bool => plain(self, matches!(v, Value::Bool(_)), &v),
            Expect::Char => plain(self, matches!(v, Value::Char(_)), &v),
            Expect::Unit => plain(self, matches!(v, Value::Unit), &v),
            Expect::Ptr => plain(self, matches!(v, Value::Ptr(_)), &v),
            // `str` and `Bytes`: shared immutable payloads, leaf rule (a).
            Expect::Str => plain(self, matches!(v, Value::Str(_)), &v),
            Expect::Bytes => plain(self, matches!(v, Value::Bytes(_)), &v),
            Expect::List(elem) => match &v {
                Value::List(_) => self.node(
                    at,
                    parent,
                    &v,
                    Kind::List(list_elem_name(ty), (**elem).clone()),
                ),
                _ => Err(self.mismatch(at, &v, ty)),
            },
            Expect::Option(cid) => self.option(at, parent, &v, *cid, slot),
            Expect::Class(id) => self.object(at, parent, &v, ty, *id),
            Expect::Dyn(iface, args) => self.dynamic(at, parent, &v, ty, *iface, args),
            Expect::Buf(want) => {
                let Value::Buf(b) = &v else {
                    return Err(self.mismatch(at, &v, ty));
                };
                if b.elem() != *want {
                    return Err(self.err(
                        at,
                        Reason::WrongElem {
                            expected: want.name(),
                            found: b.elem().name(),
                        },
                    ));
                }
                self.node(at, parent, &v, Kind::Buf)
            }
            Expect::Handle(want) => match &v {
                Value::Sync(h) if h.kind() == *want => Ok(v.clone()),
                Value::Sync(h) => Err(self.err(
                    at,
                    Reason::WrongHandleKind {
                        expected: *want,
                        found: h.kind(),
                    },
                )),
                _ => Err(self.mismatch(at, &v, ty)),
            },
            Expect::Slot(elem) => match &v {
                Value::Sync(h) if h.kind() == colibri_core::sync::KIND_BUFFER_SLOT => {
                    match slot_elem_problem(h, *elem) {
                        None => {
                            if let Some(s) = h.slot_arc()
                                && !self
                                    .slots
                                    .iter()
                                    .any(|(t, _)| std::sync::Arc::ptr_eq(t, &s))
                            {
                                self.slots.push((s, at));
                            }
                            Ok(v.clone())
                        }
                        Some((expected, found)) => {
                            Err(self.err(at, Reason::WrongSlotElem { expected, found }))
                        }
                    }
                }
                Value::Sync(h) => Err(self.err(
                    at,
                    Reason::WrongHandleKind {
                        expected: colibri_core::sync::KIND_BUFFER_SLOT,
                        found: h.kind(),
                    },
                )),
                _ => Err(self.mismatch(at, &v, ty)),
            },
            // The plan makes an `@io` value a promise of a parameter only (`stored_expectation`),
            // so no field, element or module value is asked for one.
            Expect::Io => Err(self.mismatch(at, &v, ty)),
            Expect::Ring { count, codes } => match &v {
                Value::Sync(h) if h.kind() == colibri_core::sync::KIND_RING => {
                    match ring_shape_problem(h, *count, *codes) {
                        None => {
                            if let Some(r) = h.ring_arc()
                                && !self.rings.iter().any(|t| std::sync::Arc::ptr_eq(t, &r))
                            {
                                self.rings.push(r);
                            }
                            Ok(v.clone())
                        }
                        Some((expected, found)) => {
                            Err(self.err(at, Reason::WrongRingShape { expected, found }))
                        }
                    }
                }
                Value::Sync(h) => Err(self.err(
                    at,
                    Reason::WrongHandleKind {
                        expected: colibri_core::sync::KIND_RING,
                        found: h.kind(),
                    },
                )),
                _ => Err(self.mismatch(at, &v, ty)),
            },
        }
    }

    /// A value that must be an object of class `id` (a field of that class type, an `Option`
    /// payload, the object of an interface value).
    fn object(
        &mut self,
        at: Origin,
        parent: Option<usize>,
        v: &Value,
        ty: &str,
        id: TypeId,
    ) -> Result<Value, ActivateError> {
        match v {
            Value::Obj(o) => {
                if o.ty() != id {
                    return Err(self.wrong_class(at, id, o.ty()));
                }
                self.node(at, parent, v, Kind::Obj)
            }
            _ => Err(self.mismatch(at, v, ty)),
        }
    }

    fn wrong_class(&self, at: Origin, want: TypeId, got: TypeId) -> ActivateError {
        self.err(
            at,
            Reason::WrongClass {
                expected: self.plan.type_name(want),
                found: self.plan.type_name(got),
            },
        )
    }

    /// A value of an `Option[C]` (the class `cid`, checked by [`expectation`]): `none`,
    /// `SomeObj`, or the boxed `some(obj)` that is rewritten to `SomeObj`.
    fn option(
        &mut self,
        at: Origin,
        parent: Option<usize>,
        v: &Value,
        cid: TypeId,
        slot: SlotRef,
    ) -> Result<Value, ActivateError> {
        let cid = &cid;
        if is_none(v) {
            return Ok(v.clone());
        }
        let cty = self.plan.type_name(*cid);
        match v {
            Value::SomeObj(o) => {
                if o.ty() != *cid {
                    return Err(self.wrong_class(at, *cid, o.ty()));
                }
                // A class check, then the node (an `Obj` form of the same object).
                let eff = self.object_node(at, parent, o)?;
                Ok(match eff {
                    Value::Obj(c) => Value::SomeObj(c),
                    other => other,
                })
            }
            other => match is_boxed_some(other) {
                Some(Value::Obj(o) | Value::SomeObj(o)) => {
                    if o.ty() != *cid {
                        return Err(self.wrong_class(at, *cid, o.ty()));
                    }
                    // The boxed form is its own node: one reference to the payload per box, and
                    // a replacement of the slot by `SomeObj` at the end.
                    self.boxed(at, parent, other, o)?;
                    if !matches!(slot, SlotRef::None) {
                        self.patches.push(Patch {
                            slot,
                            value: Value::SomeObj(Rc::clone(o)),
                        });
                    }
                    Ok(Value::SomeObj(Rc::clone(o)))
                }
                _ => Err(self.mismatch(at, v, &cty)),
            },
        }
    }

    fn object_node(
        &mut self,
        at: Origin,
        parent: Option<usize>,
        o: &Rc<colibri_core::heap::ClassObj>,
    ) -> Result<Value, ActivateError> {
        self.node(at, parent, &Value::Obj(Rc::clone(o)), Kind::Obj)
    }

    /// A boxed `some(obj)`: a node of its own, whose payload gets one edge.
    fn boxed(
        &mut self,
        at: Origin,
        parent: Option<usize>,
        boxed: &Value,
        payload: &Rc<colibri_core::heap::ClassObj>,
    ) -> Result<usize, ActivateError> {
        let a = addr_of(boxed).unwrap_or(0);
        let count_edge = parent.is_some();
        if let Some(&i) = self.index.get(&a) {
            if count_edge {
                self.nodes[i].edges += 1;
            }
            return Ok(i);
        }
        let id = self.nodes.len();
        self.nodes.push(Node {
            value: boxed.clone(),
            kind: Kind::Boxed,
            copy: false,
            edges: usize::from(count_edge),
            origin: at,
            root: false,
        });
        self.index.insert(a, id);
        // One reference per box to the payload object.
        self.node(
            Origin::Node(id, Hop::Inner),
            Some(id),
            &Value::Obj(Rc::clone(payload)),
            Kind::Obj,
        )?;
        Ok(id)
    }

    fn dynamic(
        &mut self,
        at: Origin,
        parent: Option<usize>,
        v: &Value,
        ty: &str,
        iface: TypeId,
        args: &str,
    ) -> Result<Value, ActivateError> {
        let Value::Dyn(d) = v else {
            return Err(self.mismatch(at, v, ty));
        };
        let Some(imp) = self.plan.impls.get(d.impl_id as usize) else {
            return Err(self.err(
                at,
                Reason::Dyn(format!("implementation {} does not exist", d.impl_id)),
            ));
        };
        if imp.iface != iface || imp.iface_args != args {
            return Err(self.err(
                at,
                Reason::Dyn(format!(
                    "implementation {} is for another interface than `{ty}`",
                    d.impl_id
                )),
            ));
        }
        let Value::Obj(o) = &d.val else {
            return Err(self.err(
                at,
                Reason::Dyn(format!("it holds {}, not a class object", tag_name(&d.val))),
            ));
        };
        let cls = match imp.target {
            ImplTarget::NotClass => {
                return Err(self.err(
                    at,
                    Reason::Dyn("the implementation is not for a class".into()),
                ));
            }
            ImplTarget::GenericClass(_) => TypeId(u32::MAX),
            ImplTarget::Class(cls) => cls,
        };
        if cls.0 == u32::MAX || o.ty() != cls {
            return Err(self.err(
                at,
                Reason::Dyn(format!(
                    "the implementation is for `{}`, the value is a `{}`",
                    imp.target_name,
                    self.plan.type_name(o.ty())
                )),
            ));
        }
        self.node(at, parent, v, Kind::Dyn(cls))
    }

    /// Files a node: the first sight makes it (and queues it for expansion), every later sight
    /// is one more edge. A copy reached from the graph is not counted (the graph's reference
    /// does not exist until the replacements are applied).
    ///
    /// Every caller has checked this edge's own promise (the class of an object, the element
    /// type of a buffer, the implementation of an interface value) before it gets here; a list's
    /// elements are checked once, when it is expanded, so a list seen again must be seen under
    /// the same element promise.
    fn node(
        &mut self,
        at: Origin,
        parent: Option<usize>,
        v: &Value,
        kind: Kind,
    ) -> Result<Value, ActivateError> {
        let copy = self.is_copy(v);
        let count_edge = parent.is_some_and(|p| self.nodes[p].copy || !copy);
        let a = addr_of(v).unwrap_or(0);
        if let Some(&i) = self.index.get(&a) {
            if let (Kind::List(first_ty, first), Kind::List(here_ty, here)) =
                (&self.nodes[i].kind, &kind)
                && first != here
            {
                let list = |t: &String| format!("List[{t}]");
                return Err(self.err(
                    at,
                    Reason::ListTypes {
                        here: list(here_ty),
                        first: list(first_ty),
                        first_at: self.path(self.nodes[i].origin),
                    },
                ));
            }
            if count_edge {
                self.nodes[i].edges += 1;
            }
            return Ok(v.clone());
        }
        let id = self.nodes.len();
        let expand = !matches!(kind, Kind::Buf);
        self.nodes.push(Node {
            value: v.clone(),
            kind,
            copy,
            edges: usize::from(count_edge),
            origin: at,
            root: matches!(at, Origin::Root),
        });
        self.index.insert(a, id);
        if expand {
            self.todo.push(id);
        }
        Ok(v.clone())
    }

    fn expand(&mut self, id: usize) -> Result<(), ActivateError> {
        let value = self.nodes[id].value.clone();
        match (&self.nodes[id].kind, &value) {
            (Kind::Obj, Value::Obj(o)) => {
                let cls = o.ty();
                let plan = self.plan;
                let Some(ClassPlan { fields: declared }) = plan.classes.get(&cls.0) else {
                    return Err(self.err(
                        self.nodes[id].origin,
                        Reason::Refused("a non-class object".into()),
                    ));
                };
                if declared.len() != o.field_count() {
                    return Err(self.err(
                        self.nodes[id].origin,
                        Reason::FieldCount {
                            declared: declared.len(),
                            found: o.field_count(),
                        },
                    ));
                }
                let values = o.snapshot();
                for (i, (fv, f)) in values.iter().zip(declared.iter()).enumerate() {
                    let at = Origin::Node(id, Hop::Field(cls, i));
                    let exp = f.expect.clone().map_err(|r| self.err(at, r))?;
                    self.visit_as(at, Some(id), fv, &f.ty, &exp, SlotRef::Field(id, i))?;
                }
            }
            (Kind::List(elem_ty, elem), Value::List(l)) => {
                let (elem_ty, elem) = (elem_ty.clone(), elem.clone());
                let n = l.len();
                // Lists of scalars (a 48,000-element buffer of samples in a `List[float]`) are
                // checked in place, with no clone per element.
                if let Some(ok) = scalar_elems(l, &elem) {
                    if let Some(bad) = ok {
                        let at = Origin::Node(id, Hop::Index(bad));
                        let v = l.at(bad).unwrap_or(Value::Unit);
                        return Err(self.mismatch(at, &v, &elem_ty));
                    }
                } else {
                    let values = l.snapshot();
                    for (i, ev) in values.iter().enumerate() {
                        let at = Origin::Node(id, Hop::Index(i));
                        self.visit_as(at, Some(id), ev, &elem_ty, &elem, SlotRef::Elem(id, i))?;
                    }
                    debug_assert_eq!(values.len(), n);
                }
            }
            (Kind::Dyn(cls), Value::Dyn(d)) => {
                let inner = Decl {
                    name: self.plan.type_name(*cls),
                    expect: Ok(Expect::Class(*cls)),
                };
                let at = Origin::Node(id, Hop::Inner);
                self.visit(at, Some(id), &d.val, &inner, SlotRef::None)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// The state and count checks of every node, once all of them are known: first that nothing
    /// is borrowed or held, then that nothing outside the graph references any node.
    fn check_nodes(&self, const_table: &[Value]) -> Result<(), ActivateError> {
        for node in &self.nodes {
            let at = node.origin;
            match &node.value {
                Value::Obj(o) => {
                    // Decision of row 12: a copy must not run a hook the source runs too.
                    if node.copy && self.drops.has_drop_hook(o.ty()) {
                        let name = self.plan.type_name(o.ty());
                        return Err(self.err(at, Reason::DropHook(name)));
                    }
                    if o.is_borrowed() {
                        return Err(self.err(at, Reason::Borrowed));
                    }
                }
                Value::List(l) => {
                    if l.is_borrowed() {
                        return Err(self.err(at, Reason::Borrowed));
                    }
                    let (gs, gw) = l.guard_refs();
                    if (gs, gw) != (1, 0) {
                        return Err(self.err(
                            at,
                            Reason::GuardShared {
                                strong: gs,
                                weak: gw,
                            },
                        ));
                    }
                    let (iterations, places) = l.guard().words();
                    // A graph list is idle; a copy is frozen and holds nothing else.
                    let idle = if node.copy {
                        l.guard().is_frozen() && iterations == FROZEN_ONE && places == 0
                    } else {
                        iterations == 0 && places == 0
                    };
                    if !idle {
                        return Err(self.err(at, Reason::Held { iterations, places }));
                    }
                }
                _ => {}
            }
        }
        // References that exist now and are part of the graph once it is handed over: the clone
        // in each pending replacement is the graph slot's reference to come, and the const table's
        // values are its own.
        let mut pending: HashMap<usize, usize> = HashMap::new();
        for v in self.patches.iter().map(|p| &p.value).chain(const_table) {
            if let Some(a) = addr_of(v) {
                *pending.entry(a).or_default() += 1;
            }
        }
        for node in &self.nodes {
            // A list the test shares is the Vm's: its count is not the graph's to check.
            if self.shared(&node.value) {
                continue;
            }
            let (strong, weak) = counts(&node.value);
            // The walk's own clone, the root's hold, the instance's hold of a copy.
            let extra = 1
                + usize::from(node.root)
                + usize::from(node.copy)
                + pending
                    .get(&addr_of(&node.value).unwrap_or(0))
                    .copied()
                    .unwrap_or(0);
            let expected = node.edges + extra;
            if strong != expected {
                return Err(self.err(
                    node.origin,
                    Reason::SharedOutside {
                        strong: strong - 1,
                        expected: expected - 1,
                    },
                ));
            }
            if weak != 0 {
                return Err(self.err(node.origin, Reason::WeakReference { weak }));
            }
        }
        Ok(())
    }
}

/// What a frozen list's `iterations` word is: `FROZEN | 1` (`Guard::freeze`).
const FROZEN_ONE: u32 = (1 << 31) | 1;

/// `None` when the list's element type is not a plain scalar (go through the general walk);
/// otherwise `Some(None)` if every element has the scalar's tag, or `Some(Some(i))` with the
/// first that has not.
fn scalar_elems(l: &Rc<ListObj>, elem: &Expect) -> Option<Option<usize>> {
    let ok: fn(&Value) -> bool = match elem {
        Expect::U64 => |v| matches!(v, Value::U64(_)),
        Expect::Int => |v| matches!(v, Value::Int(_)),
        Expect::Float => |v| matches!(v, Value::Float(_)),
        Expect::F32 => |v| matches!(v, Value::F32(_)),
        Expect::Bool => |v| matches!(v, Value::Bool(_)),
        Expect::Char => |v| matches!(v, Value::Char(_)),
        _ => return None,
    };
    Some(l.with(|xs| xs.iter().position(|v| !ok(v))))
}

// ---- the entry point and the token ----

/// One recorded guard: the list and the two words it had when the checks passed.
struct GuardRecord {
    list: Rc<ListObj>,
    words: (u32, u32),
}

/// What an [`Activation`] owns while the graph is live.
struct Live {
    root: Value,
    copies: Vec<Value>,
    const_table: Vec<Value>,
    /// The table of `IoBlock.consts`: one entry per value of `const_table`, in the same order.
    /// The block points into this vector, whose buffer does not move while the token lives.
    const_entries: Vec<ConstEntry>,
    guards: Vec<GuardRecord>,
    /// The graph's buffer slots, their audio sides held (see [`Activation::slots`]).
    slots: Vec<SlotHold>,
    /// The graph's rings (see [`Activation::rings`]).
    rings: Vec<std::sync::Arc<colibri_core::sync::RingBuf>>,
    /// What the replacements took out of the graph (the frozen sources, the boxed `Option`s):
    /// released at `deactivate`, so that no `Drop` hook runs between `quiesce` and the hand-over.
    displaced: Vec<Value>,
}

/// The root token that `activate` returns and `deactivate` consumes (design 8.3, "Result").
///
/// While it lives the graph belongs to compiled code: the Vm must not read, write, clone or drop
/// any object of it. The token is `!Send` (it owns `Rc`s) and lives on the main thread; the audio
/// side takes [`Activation::root_addr`], a plain number.
///
/// Dropping a token that was not [deactivated](Activation::deactivate) **leaks** the graph: a host
/// that drops the processor on another thread must not free on it (design 8.3, "Frees happen on
/// the main thread only").
pub struct Activation {
    live: Option<Live>,
    root_type: TypeId,
    root_addr: usize,
    faulted: bool,
    stats: ActivationStats,
}

/// What an activation found, for logs and tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActivationStats {
    /// Nodes of the graph and of the copies (objects, lists, buffers, interface values, boxed
    /// options).
    pub nodes: usize,
    /// Private frozen copies made (objects, lists and interface values).
    pub copies: usize,
    /// Lists whose guard words were recorded.
    pub lists: usize,
    /// References replaced (a frozen reference by its copy, a boxed `Option` by `SomeObj`).
    pub replaced: usize,
}

impl Activation {
    /// The address of the root class object (what compiled entry points are called with).
    /// `None` after [`Activation::mark_faulted`]: a faulted graph is not reused (design 8.3).
    pub fn root_addr(&self) -> Option<usize> {
        (!self.faulted).then_some(self.root_addr)
    }

    /// The root object's class: it selects the entry points of the object's entry table.
    pub fn root_type(&self) -> TypeId {
        self.root_type
    }

    /// The root `Value` (to build call arguments from, in tests and by the layer).
    pub fn root(&self) -> Option<&Value> {
        self.live.as_ref().map(|l| &l.root)
    }

    /// The const table: the frozen copies of [`ActivateOptions::const_roots`], in order (a leaf
    /// is its own copy).
    pub fn const_table(&self) -> &[Value] {
        self.live.as_ref().map_or(&[], |l| &l.const_table)
    }

    /// The const table as compiled code reads it (`IoBlock.consts` points at the first entry):
    /// one [`ConstEntry`] per value of [`Activation::const_table`], in order. A scalar carries its
    /// bits; a list or a class object carries the address of its private frozen copy, which this
    /// token owns (the entry holds no reference). The slice is valid until `deactivate`.
    pub fn const_entries(&self) -> &[ConstEntry] {
        self.live.as_ref().map_or(&[], |l| &l.const_entries)
    }

    /// The `BufferSlot`s the walk met, once each (design 8.3: "the walk records every
    /// `BufferSlot`"): the list the audio side latches before every block.
    ///
    /// **Each slot's audio side is held** from the activation until [`Activation::deactivate`]
    /// (design 8.3): the checked audio-side calls of the slot (the interpreter's `latch`,
    /// `current` and `swapped` on any copy of the handle that is not in the graph, a stashed
    /// module global, the host's own [`SlotBuf::latch`]) fail busy, so that nothing but the audio
    /// thread's compiled code reads the current buffer and nothing can latch it away and
    /// collect it under that code. The audio side's calls are those of [`SlotHold`] (`unsafe`: only
    /// between entries, never while compiled code runs on the graph). A slot
    /// that is in two graphs is held by the first activation, and the second is refused
    /// ([`Reason::SlotInUse`]). A token that is dropped without `deactivate` (it leaks the
    /// graph) leaves the sides held.
    pub fn slots(&self) -> &[SlotHold] {
        self.live.as_ref().map_or(&[], |l| &l.slots)
    }

    /// The `Ring`s the walk met, once each. The walk cannot tell which end compiled code uses,
    /// so none is held here: a host that knows takes [`RingBuf::hold_end`] of the end the
    /// processor uses and keeps the guard until it deactivates, so that the interpreter's use
    /// of that end (any copy of the handle outside the graph) fails busy.
    pub fn rings(&self) -> &[std::sync::Arc<colibri_core::sync::RingBuf>] {
        self.live.as_ref().map_or(&[], |l| &l.rings)
    }

    /// Every private frozen copy, in the order they were made.
    pub fn copies(&self) -> &[Value] {
        self.live.as_ref().map_or(&[], |l| &l.copies)
    }

    pub fn stats(&self) -> ActivationStats {
        self.stats
    }

    /// The guard words recorded for every list, with the list.
    pub fn recorded_guards(&self) -> impl Iterator<Item = (&Rc<ListObj>, (u32, u32))> {
        self.live
            .iter()
            .flat_map(|l| l.guards.iter().map(|g| (&g.list, g.words)))
    }

    /// Records that a fault happened: the graph is not reused, and [`Activation::root_addr`]
    /// stops giving its address. The layer calls it when `process` reports a fault.
    pub fn mark_faulted(&mut self) {
        self.faulted = true;
    }

    /// Whether [`Activation::mark_faulted`] was called.
    pub fn is_faulted(&self) -> bool {
        self.faulted
    }

    /// Stores the recorded guard words back into every list (design 8.3, "A fault"): a compiled
    /// `for x in list` that faulted leaves the list's iteration hold set, and a later `Drop` hook
    /// that writes the list would panic with "modified during iteration"; and a private frozen
    /// copy must stay frozen, which zeroing its guard would undo. A plain store per list: call it
    /// on the main thread after the audio thread stopped. `deactivate` calls it too.
    pub fn restore_guards(&self) {
        if let Some(live) = &self.live {
            for g in &live.guards {
                g.list.guard().restore_words(g.words);
            }
        }
    }

    /// Hands the graph back to the Vm: restores the guard words, then releases the root, the
    /// copies and what the replacements took out, on this thread, running every `Drop` hook
    /// (design 8.3, "Frees happen on the main thread only"). The machine must be idle.
    pub fn deactivate(mut self, machine: &mut Machine) {
        self.restore_guards();
        let Some(live) = self.live.take() else {
            return;
        };
        let Live {
            root,
            copies,
            const_table,
            const_entries,
            guards,
            slots,
            rings,
            displaced,
        } = live;
        // The extra references first, so that the root's release is the last one of the graph.
        // The holds of the slots go with them: from here the interpreter may use the slots again.
        drop(guards);
        drop(slots);
        drop(rings);
        drop(const_table);
        drop(const_entries);
        if machine.refused {
            // As `release_globals`: after a refusal no program code runs, so nothing is released.
            std::mem::forget((root, copies, displaced));
            return;
        }
        machine.release_in_entry(root);
        for v in copies.into_iter().chain(displaced) {
            machine.release_in_entry(v);
        }
    }
}

impl Drop for Activation {
    fn drop(&mut self) {
        // Not deactivated: leak, never free on whatever thread this is.
        if let Some(live) = self.live.take() {
            std::mem::forget(live);
        }
    }
}

impl fmt::Debug for Activation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Activation")
            .field("root_type", &self.root_type)
            .field("faulted", &self.faulted)
            .field("stats", &self.stats)
            .finish()
    }
}

/// Hands `root`, the `Processor` object `make` returned (a class object, or an interface value
/// over one), to compiled code: see the module documentation for what is checked. The caller has
/// dropped its own values that refer to the graph (`cfg`, the `Link`). This is the **program
/// path**: the expectations come from `program` ([`Plan::from_program`]); the runner, which has
/// no program, uses [`activate_record`].
///
/// **On `Err` nothing is live**: the graph has not been changed, and it was released through the
/// machine (`root` is consumed either way).
pub fn activate(
    machine: &mut Machine,
    fiber: &mut VmFiber,
    program: &Program,
    root: Value,
    mut opts: ActivateOptions<'_>,
) -> Result<Activation, ActivateError> {
    // The embedder's list of module values (`Compiled::consts`): an id the program does not have
    // is refused like a record's plan that names one, never an index out of range.
    if let Some(g) = opts
        .const_globals
        .iter()
        .find(|g| g.0 as usize >= program.globals.len())
    {
        let err = ActivateError {
            path: format!("const#{}", g.0),
            reason: Reason::Object(format!(
                "module value #{} is not one of the program's {} module values",
                g.0,
                program.globals.len()
            )),
        };
        machine.release_in_entry(root);
        for (v, _) in std::mem::take(&mut opts.const_roots) {
            machine.release_in_entry(v);
        }
        return Err(err);
    }
    let plan = Plan::from_program(program, &opts.const_globals);
    // Test builds run every program path activation on the plan as the record carries it, so the
    // two paths are compared on every program the tests use (and the whole suite exercises the
    // decoder): the walk below sees only a `Plan`.
    #[cfg(test)]
    let plan = {
        let back = Plan::decode(&plan.encode()).expect("a plan decodes what it encoded");
        assert_eq!(back, plan, "the record's plan is not the program's");
        back
    };
    let extra: Vec<(Value, Decl)> = std::mem::take(&mut opts.const_roots)
        .into_iter()
        .map(|(v, ty)| {
            let decl = Decl {
                name: ty.render(&program.types),
                expect: expectation(program, &ty),
            };
            (v, decl)
        })
        .collect();
    activate_plan(machine, fiber, &plan, root, extra, opts)
}

/// [`activate`] for a runner that has the object record and no program (design 8.3 and 7.4.6):
/// the expectations are the record's activation plan, and the record must be one this runtime
/// can run **and one that was made from the program the runner loaded**. Refused, with the root
/// released as always: a record that is not one ([`Reason::Object`]: not a record, another
/// format, damaged, or a plan that does not decode), compiled for another `IoBlock` abi or size,
/// or another layout than the running binary's ([`Reason::Layout`]: the numbers and their hash,
/// design 7.4.6), or whose recorded program hash is not `program`'s ([`Reason::Program`]: a stale
/// object, another `colibri`, other build options, design 7.2). `object` is the record
/// ([`colibri_rt_abi::object`]): the bytes of the symbol `colibri_object`, of the known size the
/// linked static has (read with the safe [`ObjectView::parse`]); `program` is [`program_id`] of
/// the pack the runner loaded.
pub fn activate_record(
    machine: &mut Machine,
    fiber: &mut VmFiber,
    object: &[u8],
    program: &ProgramId<'_>,
    root: Value,
    opts: ActivateOptions<'_>,
) -> Result<Activation, ActivateError> {
    let refuse = |reason| ActivateError {
        path: "object".to_string(),
        reason,
    };
    let plan = if opts.const_roots.is_empty() {
        read_record(object, program, opts.allow_hook_mode, opts.host_shims).map_err(refuse)
    } else {
        Err(refuse(Reason::Object(
            "extra const roots have a declared type, which only the program path can compute an \
             expectation for"
                .into(),
        )))
    };
    match plan {
        Ok(plan) => activate_plan(machine, fiber, &plan, root, Vec::new(), opts),
        Err(e) => {
            machine.release_in_entry(root);
            Err(e)
        }
    }
}

/// The activation plan of an object record (checked with [`ObjectView::parse`]): what a runner
/// keeps to check the arguments of an entry ([`check_handle_param`]).
pub fn plan_of_record(object: &[u8]) -> Result<Plan, Reason> {
    let view = ObjectView::parse(object).map_err(|e| Reason::Object(e.to_string()))?;
    Plan::decode(view.plan()).map_err(|e| Reason::Object(e.to_string()))
}

/// Checks the record (the layout first, which names the number that differs, then the program
/// hash, which covers the shim table, then the host's shims against that table) and decodes its
/// plan.
fn read_record(
    object: &[u8],
    program: &ProgramId<'_>,
    allow_hook_mode: bool,
    host_shims: Option<ShimLookup<'_>>,
) -> Result<Plan, Reason> {
    let view = ObjectView::parse(object).map_err(|e| Reason::Object(e.to_string()))?;
    check_layout(view.io_abi(), view.layout_bytes(), view.layout_hash())?;
    view.check_program(program, allow_hook_mode)
        .map_err(Reason::Program)?;
    view.check_shims(host_shims.unwrap_or(&|_| None))
        .map_err(|e| Reason::Shim(e.to_string()))?;
    Plan::decode(view.plan()).map_err(|e| Reason::Object(e.to_string()))
}

/// The layout of the running binary with the `io.*` entries of [`colibri_rt_abi`] pushed after the
/// core's, in the order [`colibri_rt_abi::layout_numbers`] gives: the numbers an object records
/// (`colibri_layout`) and `activate` compares.
#[cfg(target_pointer_width = "64")]
pub fn contract_layout() -> Result<Layout, LayoutError> {
    let mut l = Layout::running()?.clone();
    for (name, value) in colibri_rt_abi::layout_numbers() {
        l.push(format!("io.{name}"), value)?;
    }
    Ok(l)
}

/// Whether compiled code that recorded `io_abi`, the layout numbers `layout` (the bytes of
/// [`Layout::to_bytes`]) and their hash `hash` can run against this binary (design 7.4.6): the
/// `IoBlock` abi and size first (a block of another shape is read at wrong offsets by every
/// function), then the numbers and their hash, which name the first one that differs (the `Rc`
/// distance `rc.data` that the probe measured in the running binary among them). The loader
/// calls it for the symbols `colibri_layout` and `colibri_layout_hash` too, and the build runs
/// the same comparison against the runtime it links.
#[cfg(target_pointer_width = "64")]
pub fn check_layout(io_abi: u32, layout: &[u8], hash: u64) -> Result<(), Reason> {
    let mismatch = |what: String| Err(Reason::Layout(what));
    if io_abi != colibri_rt_abi::IOBLOCK_ABI {
        return mismatch(format!(
            "the compiled code was built for IoBlock abi {io_abi}, this runtime has {}",
            colibri_rt_abi::IOBLOCK_ABI
        ));
    }
    let running = contract_layout().map_err(|e| Reason::Layout(e.to_string()))?;
    let recorded = Layout::from_bytes(layout).map_err(|e| Reason::Layout(e.to_string()))?;
    let (abi, size) = (recorded.get("io.abi"), recorded.get("io.size"));
    let (run_abi, run_size) = (
        u64::from(colibri_rt_abi::IOBLOCK_ABI),
        core::mem::size_of::<colibri_rt_abi::IoBlock>() as u64,
    );
    if abi != Some(run_abi) || size != Some(run_size) {
        return mismatch(format!(
            "the compiled code was built for an IoBlock of abi {} and size {}, this runtime's is \
             abi {run_abi}, size {run_size}",
            abi.map_or("?".to_string(), |a| a.to_string()),
            size.map_or("?".to_string(), |a| a.to_string()),
        ));
    }
    recorded
        .compare_with_hash(hash, &running)
        .map_err(|e| Reason::Layout(e.to_string()))
}

/// On a target that is not 64-bit (the web runner) there is no compiled code and no layout
/// contract: every record is for another layout.
#[cfg(not(target_pointer_width = "64"))]
pub fn check_layout(_io_abi: u32, _layout: &[u8], _hash: u64) -> Result<(), Reason> {
    Err(Reason::Layout(
        "compiled code is for 64-bit targets; this runtime is not one".to_string(),
    ))
}

/// The walk over a plan, whichever path made it. `extra` are further const roots (the program
/// path's [`ActivateOptions::const_roots`]), after the plan's own.
fn activate_plan(
    machine: &mut Machine,
    fiber: &mut VmFiber,
    plan: &Plan,
    root: Value,
    extra: Vec<(Value, Decl)>,
    opts: ActivateOptions<'_>,
) -> Result<Activation, ActivateError> {
    // The const roots are the Vm's values like the root: released through the machine, never
    // dropped by Rust (an object may only die through `release`), and on success not before
    // `deactivate` (no Colibri code runs between `quiesce` and the hand-over).
    let mut consts: Vec<(Value, Decl)> = Vec::with_capacity(plan.consts.len() + extra.len());
    for (i, c) in plan.consts.iter().enumerate() {
        // A script-level `let` that has not run yet holds nothing a plan may copy (the load did
        // not finish, or the machine is a worker's).
        let pending = machine
            .uninit
            .get(c.global as usize)
            .is_some_and(|u| u.is_some());
        match machine.globals.get(c.global as usize).filter(|_| !pending) {
            Some(v) => consts.push((
                v.dup(),
                Decl {
                    name: c.ty.clone(),
                    expect: c.expect.clone(),
                },
            )),
            None => {
                machine.release_in_entry(root);
                for (v, _) in consts.into_iter().chain(extra) {
                    machine.release_in_entry(v);
                }
                return Err(ActivateError {
                    path: format!("const.{}", plan.consts[i].name),
                    reason: Reason::Object(if pending {
                        format!(
                            "module value `{}` is not initialised: the module has not finished \
                             loading",
                            plan.consts[i].name
                        )
                    } else {
                        format!(
                            "the plan names module value #{}, which the program does not have",
                            c.global
                        )
                    }),
                });
            }
        }
    }
    consts.extend(extra);
    match try_activate(machine, fiber, plan, &root, &consts, opts) {
        Ok(mut parts) => {
            parts.displaced.extend(consts.into_iter().map(|(v, _)| v));
            Ok(parts.into_activation(root))
        }
        Err(e) => {
            machine.release_in_entry(root);
            for (v, _) in consts {
                machine.release_in_entry(v);
            }
            Err(e)
        }
    }
}

/// What the walk made, before the token owns it.
struct Parts {
    copies: Vec<Value>,
    const_table: Vec<Value>,
    const_entries: Vec<ConstEntry>,
    guards: Vec<GuardRecord>,
    slots: Vec<SlotHold>,
    rings: Vec<std::sync::Arc<colibri_core::sync::RingBuf>>,
    displaced: Vec<Value>,
    root_type: TypeId,
    root_addr: usize,
    stats: ActivationStats,
}

impl Parts {
    fn into_activation(self, root: Value) -> Activation {
        Activation {
            live: Some(Live {
                root,
                copies: self.copies,
                const_table: self.const_table,
                const_entries: self.const_entries,
                guards: self.guards,
                slots: self.slots,
                rings: self.rings,
                displaced: self.displaced,
            }),
            root_type: self.root_type,
            root_addr: self.root_addr,
            faulted: false,
            stats: self.stats,
        }
    }
}

fn try_activate(
    machine: &mut Machine,
    fiber: &mut VmFiber,
    plan: &Plan,
    root: &Value,
    consts: &[(Value, Decl)],
    #[cfg_attr(not(test), allow(unused_mut))] mut opts: ActivateOptions<'_>,
) -> Result<Parts, ActivateError> {
    let fail = |reason| ActivateError {
        path: "root".to_string(),
        reason,
    };
    if machine.core.leaks.is_some() {
        return Err(fail(Reason::LeakTracker));
    }
    // Clears the stale registers, so that the count check can be exact.
    machine
        .quiesce(fiber)
        .map_err(|e| fail(Reason::Quiesce(e)))?;
    let (root_decl, class) = match root {
        Value::Obj(o) => (
            Decl {
                name: plan.type_name(o.ty()),
                expect: Ok(Expect::Class(o.ty())),
            },
            o.ty(),
        ),
        Value::Dyn(d) => {
            let imp = plan.impls.get(d.impl_id as usize);
            match (imp, &d.val) {
                (Some(imp), Value::Obj(o)) => (
                    Decl {
                        name: plan.type_name(imp.iface),
                        expect: Ok(Expect::Dyn(imp.iface, imp.iface_args.clone())),
                    },
                    o.ty(),
                ),
                _ => {
                    return Err(fail(Reason::RootNotAnObject {
                        found: "an interface value that does not hold a class object",
                    }));
                }
            }
        }
        other => {
            return Err(fail(Reason::RootNotAnObject {
                found: tag_name(other),
            }));
        }
    };
    if frozen_ref(root) {
        return Err(fail(Reason::FrozenRoot));
    }
    let root_addr = match root {
        Value::Obj(o) => addr(o),
        Value::Dyn(d) => match &d.val {
            Value::Obj(o) => addr(o),
            _ => 0,
        },
        _ => 0,
    };
    let mut walk = Walk {
        plan,
        drops: &machine.core.dispatch,
        copier: FrozenCopier::new(),
        nodes: Vec::new(),
        index: HashMap::new(),
        todo: Vec::new(),
        patches: Vec::new(),
        slots: Vec::new(),
        rings: Vec::new(),
        #[cfg(test)]
        share_lists: opts.share_frozen_lists,
    };
    let result = walk_all(&mut walk, root, &root_decl, consts, &mut opts);
    match result {
        Ok((const_table, const_entries)) => {
            // The last thing that can refuse, before anything is replaced: the audio side of every
            // slot. A hold taken is released when the vector drops, so a refusal leaves no flag.
            let mut holds = Vec::with_capacity(walk.slots.len());
            let mut refusal = None;
            for (s, at) in &walk.slots {
                match s.hold_audio() {
                    Ok(h) => holds.push(h),
                    Err(_) => {
                        refusal = Some(walk.err(*at, Reason::SlotInUse));
                        break;
                    }
                }
            }
            match refusal {
                None => Ok(finish(
                    walk,
                    holds,
                    const_table,
                    const_entries,
                    class,
                    root_addr,
                )),
                Some(e) => {
                    drop(holds);
                    abandon(walk);
                    Err(e)
                }
            }
        }
        Err(e) => {
            abandon(walk);
            Err(e)
        }
    }
}

/// The walk is refused: nothing was replaced, the private copies go.
fn abandon(walk: Walk<'_>) {
    let Walk {
        copier,
        nodes,
        patches,
        ..
    } = walk;
    drop(patches);
    drop(nodes);
    copier.abandon();
}

/// The entry of a const table value. A `str` is the address of its `Value` in the table (the
/// table's buffer does not move while the activation lives, and compiled code reads the string
/// from it as it reads a field). A value the table cannot carry (a `none`, a buffer): compiled
/// code has no form for it, and the compiler never puts one in the table of an object, so such an
/// entry is left unreadable (`kind` `u32::MAX`, no payload).
fn const_entry(v: &Value) -> ConstEntry {
    let (kind, payload) = match v {
        Value::Int(i) => (CONST_INT, *i as u64),
        Value::U64(u) => (CONST_U64, *u),
        Value::Float(f) => (CONST_FLOAT, f.to_bits()),
        Value::F32(f) => (CONST_F32, u64::from(f.to_bits())),
        Value::Bool(b) => (CONST_BOOL, u64::from(*b)),
        Value::Obj(o) | Value::SomeObj(o) => (CONST_OBJ, addr(o) as u64),
        Value::List(l) => (CONST_OBJ, addr(l) as u64),
        Value::Str(_) => (CONST_STR, std::ptr::from_ref(v) as usize as u64),
        _ => (u32::MAX, 0),
    };
    ConstEntry { kind, payload }
}

type ConstTable = (Vec<Value>, Vec<ConstEntry>);

fn walk_all(
    walk: &mut Walk<'_>,
    root: &Value,
    root_decl: &Decl,
    consts: &[(Value, Decl)],
    #[cfg_attr(not(test), allow(unused_variables))] opts: &mut ActivateOptions<'_>,
) -> Result<ConstTable, ActivateError> {
    walk.visit(Origin::Root, None, root, root_decl, SlotRef::None)?;
    let mut const_table = Vec::new();
    for (i, (v, decl)) in consts.iter().enumerate() {
        let at = Origin::Const(i);
        let eff = walk.visit(at, None, v, decl, SlotRef::None)?;
        let aggregate = addr_of(&eff).is_some();
        if matches!(eff, Value::Buf(_)) {
            return Err(walk.err(at, Reason::Buffer));
        }
        if aggregate && !walk.is_copy(&eff) && !is_none(&eff) {
            return Err(walk.err(at, Reason::ConstNotFrozen));
        }
        const_table.push(eff);
    }
    while let Some(id) = walk.todo.pop() {
        walk.expand(id)?;
    }
    #[cfg(test)]
    if let Some(hook) = opts.after_copies.as_mut() {
        hook(walk.copier.copies());
    }
    walk.check_nodes(&const_table)?;
    let entries = const_table.iter().map(const_entry).collect();
    Ok((const_table, entries))
}

/// Every check passed: applies the replacements and records the guard words.
fn finish(
    walk: Walk<'_>,
    slots: Vec<SlotHold>,
    const_table: Vec<Value>,
    const_entries: Vec<ConstEntry>,
    class: TypeId,
    root_addr: usize,
) -> Parts {
    let Walk {
        copier,
        nodes,
        patches,
        rings,
        ..
    } = walk;
    let mut displaced = Vec::new();
    let replaced = patches.len();
    // Every slot was read by the walk, from a node it checked: an index in range of an object or
    // a list that nothing borrows. A replacement that did not land would leave the Vm's frozen
    // object in the graph, shared with compiled code, so it is an invariant, not a refusal.
    for Patch { slot, value } in patches {
        let new_at = addr_of(&value);
        let old = match (slot, slot_node(&nodes, slot)) {
            (SlotRef::Field(_, i), Some(Value::Obj(o))) => o
                .set_field(i, value)
                .expect("activate: a field the walk checked"),
            (SlotRef::Elem(_, i), Some(Value::List(l))) => l
                .write_back(i as i64, value)
                .expect("activate: an element the walk checked"),
            _ => unreachable!("activate: a replacement for a slot that is not in the graph"),
        };
        keep_displaced(&mut displaced, old, new_at);
    }
    let guards: Vec<GuardRecord> = nodes
        .iter()
        .filter_map(|n| match &n.value {
            Value::List(l) => Some(GuardRecord {
                words: l.guard().words(),
                list: Rc::clone(l),
            }),
            _ => None,
        })
        .collect();
    let stats = ActivationStats {
        nodes: nodes.len(),
        copies: copier.copies().len(),
        lists: guards.len(),
        replaced,
    };
    drop(nodes);
    Parts {
        copies: copier.into_copies(),
        const_table,
        const_entries,
        guards,
        slots,
        rings,
        displaced,
        root_type: class,
        root_addr,
        stats,
    }
}

fn slot_node(nodes: &[Node], slot: SlotRef) -> Option<&Value> {
    match slot {
        SlotRef::Field(n, _) | SlotRef::Elem(n, _) => nodes.get(n).map(|node| &node.value),
        SlotRef::None => None,
    }
}

/// What a replacement took out of the graph (`new_at`: the address of what replaced it). A boxed
/// `some(obj)` replaced by `SomeObj` of the same object is dropped at once: the box is a node the
/// walk still holds, and its payload has another owner, the `SomeObj`. Anything else is kept until
/// `deactivate` releases it through the machine: a frozen source, or the box of a frozen source
/// (replaced by `SomeObj` of the copy), may be the last reference to a frozen object, which may
/// only die through `release` and may have a `Drop` hook, and no Colibri code runs between
/// `quiesce` and the hand-over.
fn keep_displaced(displaced: &mut Vec<Value>, old: Value, new_at: Option<usize>) {
    let same_payload = new_at.is_some() && is_boxed_some(&old).and_then(addr_of) == new_at;
    if !same_payload {
        displaced.push(old);
    }
}

/// `None` when the buffers of the slot in `h` have the element type `want`; else the two types.
fn slot_elem_problem(
    h: &colibri_core::sync::SyncHandle,
    want: ElemKind,
) -> Option<(String, String)> {
    match h.slot_arc().map(|s| s.elem()) {
        Some(have) if have == want => None,
        have => Some((
            want.name().to_string(),
            have.map_or_else(|| "no slot".to_string(), |e| e.name().to_string()),
        )),
    }
}

/// `None` when the slots of the ring in `h` are what [`Expect::Ring`] says; else the two shapes,
/// as text.
fn ring_shape_problem(
    h: &colibri_core::sync::SyncHandle,
    count: u32,
    codes: u64,
) -> Option<(String, String)> {
    use colibri_core::sync::RingShape;
    let describe = |s: &RingShape| {
        let words: Vec<&str> = s
            .kinds()
            .map(|k| match k {
                1 => "bool",
                2 => "int",
                _ => "float",
            })
            .collect();
        format!(
            "{} of ({})",
            if s.is_class() { "a class" } else { "a scalar" },
            words.join(", ")
        )
    };
    let want = RingShape::decode(i64::from(count), codes as i64);
    let have = h.ring_arc().map(|r| r.shape().clone());
    match (want, have) {
        (Some(w), Some(f)) if w == f => None,
        (w, f) => Some((
            w.map_or_else(|| "a damaged shape".to_string(), |w| describe(&w)),
            f.map_or_else(|| "no queue".to_string(), |f| describe(&f)),
        )),
    }
}

/// The handle check for a parameter of an entry point: a `Sync` handle that the host passes at
/// the call (an `Atomic`, a `ParamValues`) must have the kind its declared type needs, because
/// compiled code never reads `kind` (design 7.4.1). The graph's own handles are checked by
/// `activate`; this is for the arguments, which are not part of the graph.
///
/// The declared type comes from the activation plan ([`Plan::entries`], which the build records
/// for every entry of the object), so a runner without the program or the compiler makes the same
/// check: `fn_id` is the entry function and `index` the position of the parameter in its
/// signature. A function or parameter the plan does not have is refused ([`Reason::Object`]), and
/// so is a parameter that is not a handle ([`Reason::UnsupportedHandle`]).
pub fn check_handle_param(
    plan: &Plan,
    fn_id: u32,
    index: usize,
    v: &Value,
) -> Result<(), ActivateError> {
    let fail = |reason| ActivateError {
        path: "argument".to_string(),
        reason,
    };
    let Some(param) = plan.entries.get(&fn_id).and_then(|ps| ps.get(index)) else {
        return Err(fail(Reason::Object(format!(
            "the object has no parameter {index} of function {fn_id} (the plan lists the \
             parameters of its entries only)"
        ))));
    };
    let want = match &param.expect {
        Ok(Expect::Handle(k)) => *k,
        Ok(Expect::Slot(elem)) => {
            return match v {
                Value::Sync(h) if h.kind() == colibri_core::sync::KIND_BUFFER_SLOT => {
                    match slot_elem_problem(h, *elem) {
                        None => Ok(()),
                        Some((expected, found)) => {
                            Err(fail(Reason::WrongSlotElem { expected, found }))
                        }
                    }
                }
                Value::Sync(h) => Err(fail(Reason::WrongHandleKind {
                    expected: colibri_core::sync::KIND_BUFFER_SLOT,
                    found: h.kind(),
                })),
                other => Err(fail(Reason::WrongTag {
                    expected: param.ty.clone(),
                    found: tag_name(other),
                })),
            };
        }
        Ok(Expect::Ring { count, codes }) => {
            return match v {
                Value::Sync(h) if h.kind() == colibri_core::sync::KIND_RING => {
                    match ring_shape_problem(h, *count, *codes) {
                        None => Ok(()),
                        Some((expected, found)) => {
                            Err(fail(Reason::WrongRingShape { expected, found }))
                        }
                    }
                }
                Value::Sync(h) => Err(fail(Reason::WrongHandleKind {
                    expected: colibri_core::sync::KIND_RING,
                    found: h.kind(),
                })),
                other => Err(fail(Reason::WrongTag {
                    expected: param.ty.clone(),
                    found: tag_name(other),
                })),
            };
        }
        // An `@io` parameter has no value: the call's `IoBlock` is the argument, so there is
        // nothing to check.
        Ok(Expect::Io) => return Ok(()),
        Ok(_) => return Err(fail(Reason::UnsupportedHandle(param.ty.clone()))),
        Err(reason) => return Err(fail(reason.clone())),
    };
    match v {
        Value::Sync(h) if h.kind() == want => Ok(()),
        Value::Sync(h) => Err(fail(Reason::WrongHandleKind {
            expected: want,
            found: h.kind(),
        })),
        other => Err(fail(Reason::WrongTag {
            expected: param.ty.clone(),
            found: tag_name(other),
        })),
    }
}
