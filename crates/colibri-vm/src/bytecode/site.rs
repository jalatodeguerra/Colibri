//! Instruction side-tables: [`Site`], [`PlaceSite`], and inline caches.

use std::cell::Cell;
use std::rc::Rc;

use colibri_check::hir::{
    BinOp, Capture, Coercion, FnId, FormatSpec, HostFnId, Intrinsic, Lit, TypeKey, UnOp, ValueProj,
};
use colibri_check::types::{Ty, TypeId};

use super::Reg;

/// Where a place starts, for the instructions that read and write places.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnchorKind {
    /// A local that is a plain slot: register `a`.
    Local,
    /// A local that lives in a cell: the cell is in register `a`.
    Cell,
    Global(u32),
    /// A field of the class object in `a`.
    Field(u16),
    /// The element of the list in `a` at the index in `b`.
    Elem,
    /// The entry of the map in `a` for the key in `b`.
    Entry,
    /// The element of the `Buffer` in `a` at the index in `b`: read and written by `BufGet` and
    /// `BufSet`, never through a [`PlaceSite`] (its path is always empty).
    Buf,
}

/// A place: its anchor, the path of struct and tuple projections inside it, and the text that
/// guard messages call the collection.
#[derive(Debug, Clone)]
pub struct PlaceSite {
    pub anchor: AnchorKind,
    pub path: Box<[ValueProj]>,
    pub name: Rc<str>,
    /// A write from user code is refused while the collection is held; the write-back of a place
    /// that holds the guard itself is not.
    pub guarded: bool,
}

/// What an instruction needs beyond its operands.
#[derive(Debug, Clone)]
pub enum Site {
    Place(Box<PlaceSite>),
    /// A collection's name for a guard message.
    Name(Rc<str>),
    /// The registers whose values a constructor clones, in order, and what it builds.
    Struct(TypeId, Box<[Reg]>),
    Object(TypeId, Box<[Reg]>),
    Variant(TypeId, u32, Box<[Reg]>),
    Regs(Box<[Reg]>),
    /// An `Object` site (of `NewObject` or `NewSomeObj`; no other instruction reads a `Take`)
    /// whose register number `.1` of the list is not cloned but taken: the register is left
    /// empty. Only for a local that the statement overwrites right after the constructor
    /// (`head = some(Node { next: head })`), see `FnCompiler::take_slot`. `Site::untake` splits
    /// the two.
    Take(Box<Site>, u16),
    Path(Box<[ValueProj]>),
    Binary(BinOp),
    Unary(UnOp),
    Call(FnId),
    /// A call of a function of the prelude; `work` is the built-in whose native version this
    /// stands for, which charges one step for each element of its receiver (`work_of`).
    Hidden {
        f: FnId,
        work: Option<colibri_check::hir::Builtin>,
    },
    /// A host function, how many arguments it takes and the type arguments of the call.
    Host(HostFnId, u16, Box<[Ty]>),
    Format(Box<FormatSpec>),
    Intrinsic {
        which: Intrinsic,
        argc: u16,
    },
    F32ToFloat,
    Coerce(Coercion),
    /// A closure: the lifted function and what it captures.
    Closure {
        f: FnId,
        captures: Box<[Capture]>,
    },
    /// An interface method call, with its inline cache.
    Iface(Box<IfaceSite>),
    /// An operator call through a bound, with its inline cache.
    Operator(Box<OperatorSite>),
    /// A literal pattern.
    Lit(Lit),
    /// A range pattern; a missing bound is open. `unsigned`: the scrutinee is a `u64` (its
    /// register holds the 64 bits, so compiled code must compare them unsigned; the bounds are
    /// the literals as the checker left them, a non-negative `Lit::Int` or a `Lit::U64`).
    Range {
        lo: Option<Lit>,
        hi: Option<Lit>,
        inclusive: bool,
        unsigned: bool,
    },
    Unsupported(String),
    /// `go`: the callee and how many values the window holds (a group first, when there is one).
    Go(Box<GoSite>),
}

/// What `go` starts.
#[derive(Debug, Clone)]
pub struct GoSite {
    pub callee: colibri_check::hir::Callee,
    pub type_args: Vec<Ty>,
    /// The values of the window, the group included.
    pub argc: u16,
    /// The first value is the `CoGroup` that owns the new coroutine.
    pub grouped: bool,
}

/// What an interface call site remembers: the implementation and method found for one kind of
/// receiver, valid for one load of the program (`epoch`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IcEntry {
    pub epoch: u32,
    pub key: IcKey,
    pub target: Option<FnId>,
}

/// The receiver a cache entry is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IcKey {
    /// An interface value with this implementation.
    Impl(u32),
    /// A value of this runtime type (a call through a bound).
    Type(TypeKey),
}

/// An interface method call: the 4-entry polymorphic inline cache lives in the chunk's site, so it
/// dies with the chunk, and its entries name the load of the program they were made for, so a
/// chunk that a running frame keeps across a patch never uses an entry of the old tables.
#[derive(Debug, Clone)]
pub struct IfaceSite {
    pub iface: TypeId,
    pub method: u32,
    pub argc: u16,
    pub cache: [Cell<Option<IcEntry>>; 4],
    pub next: Cell<u8>,
}

impl IfaceSite {
    pub fn new(iface: TypeId, method: u32, argc: u16) -> Self {
        IfaceSite {
            iface,
            method,
            argc,
            cache: [const { Cell::new(None) }; 4],
            next: Cell::new(0),
        }
    }

    #[inline]
    pub fn lookup(&self, epoch: u32, key: IcKey) -> Option<Option<FnId>> {
        for slot in &self.cache {
            if let Some(entry) = slot.get()
                && entry.epoch == epoch
                && entry.key == key
            {
                return Some(entry.target);
            }
        }
        None
    }

    #[inline]
    pub fn insert(&self, entry: IcEntry) {
        for slot in &self.cache {
            if let Some(existing) = slot.get()
                && existing.key == entry.key
            {
                slot.set(Some(entry));
                return;
            }
        }
        for slot in &self.cache {
            match slot.get() {
                None => {
                    slot.set(Some(entry));
                    return;
                }
                Some(existing) if existing.epoch != entry.epoch => {
                    slot.set(Some(entry));
                    return;
                }
                _ => {}
            }
        }
        let idx = usize::from(self.next.get()) & 3;
        self.cache[idx].set(Some(entry));
        self.next.set(((idx + 1) & 3) as u8);
    }
}

/// What an operator call site remembers: the function found for one pair of operand type heads,
/// valid for one load of the program (`epoch`). `target == None` caches a built-in primitive
/// operator (`int + int`, `-int`, `str + str`, etc.).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpIcEntry {
    pub epoch: u32,
    pub left: TypeKey,
    pub right: Option<TypeKey>,
    pub target: Option<FnId>,
}

/// An operator call through a bound, with a monomorphic inline cache.
#[derive(Debug, Clone)]
pub struct OperatorSite {
    pub iface: TypeId,
    pub rhs: Option<TypeKey>,
    pub argc: u16,
    pub cache: Cell<Option<OpIcEntry>>,
}

impl Site {
    /// The constructor site and the position (in its register list) of the register it takes,
    /// if any. For every other site, the site itself.
    #[inline]
    pub fn untake(&self) -> (&Site, Option<usize>) {
        match self {
            Site::Take(inner, at) => (inner, Some(usize::from(*at))),
            other => (other, None),
        }
    }
}
