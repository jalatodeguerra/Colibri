//! The kind analysis: for every instruction of a chunk reachable from its entry, the kind of
//! every register before it (real-time design 7.2).
//!
//! The types of 6.2 make the kind of every value static, but the bytecode reuses registers: one
//! register can be a list reference and, a few instructions later, an `int`. So the kinds are a
//! flow-sensitive forward dataflow over the instructions: a register is unset, has one kind, or has
//! two different kinds on different paths (`Conflict`), which is an error only if it is read.
//! Each instruction has an effect ([`Eff`]): the kinds it needs, the registers it sets and its
//! successors. An instruction the analysis does not know, a kind it cannot name or a register that
//! is read without a kind is a [`Refusal`] that names the function, the line, the pc and the op:
//! there is no fallback to anything (7.2).

use std::collections::BTreeSet;
use std::fmt;
use std::rc::Rc;

use colibri_check::hir::{
    BinOp, Builtin, CmpOp, FnId, GlobalId, HostFnId, Lit, Num, Operand, Program, TypeDefKind, UnOp,
};
use colibri_check::types::{IntTy, Ty, TypeId};
use colibri_core::buf::ElemKind;
use colibri_core::value::Value as CoValue;

use crate::bytecode::{AnchorKind, BufKind, Chunk, Op, Site, SyncKind};

pub(super) type Reg = u16;

/// What a register holds: the kinds compiled code has a machine representation for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// `()`: no value, no machine representation.
    Unit,
    /// `int`: an `i64`. Every integer type has this kind (design 6.2, `NarrowNum`): a narrow one
    /// (`i8`, `i16`, `i32`, `u8`, `u16`, `u32`) is its value sign- or zero-extended to an `i64`
    /// (the same bits as the interpreter's `Value::Int`), and a `u64` is its 64 bits (the
    /// interpreter's `Value::U64`). The width and the signedness are not in the register but in
    /// the instruction: every operation of the bytecode that is not an `int`'s own carries its
    /// type in a [`Site`], and the range checks are made there.
    Int,
    /// `float`: an `f64`.
    Float,
    /// `f32`: an `f32`, in a register, a parameter, a result, a field (the 4 bytes at
    /// `value.narrow` of its `Value`) and a list element.
    F32,
    /// `bool`: one byte, 0 or 1.
    Bool,
    /// A buffer, or a view of one, of this element type: `Buffer[T]`, `Slice[T]` and `SliceMut[T]`
    /// are one kind (the checker keeps them apart). Three machine values: the address of the
    /// first element, the length in elements, and the frozen byte (0 or 1) that refuses a write
    /// (design 3.6: a view is a `(ptr, len)` pair; the byte is what the buffer's `frozen` flag
    /// says when it was read from an object, 0 for a host view).
    Buf(ElemKind),
    /// A reference to a class object of this type: the address of the `ClassObj`.
    Obj(TypeId),
    /// An `Option[C]` of a class (design 6.2, 7.4.6): the address of the `ClassObj` of a `some`,
    /// or 0 for `none`: one machine word. `Some(c)` is any `Option[c]` the analysis has no more
    /// to say about; `None` is the value of a `none` expression, whose class the bytecode does not
    /// say (a `none` is a `none` of every class, so it is accepted where a `Option` of any class
    /// is wanted, see [`Kind::fits`]), and is also what a failed test of `some` leaves behind.
    Opt(Option<TypeId>),
    /// An `Option[C]` that a test or a `some(..)` showed to be `some`: the address of the object,
    /// never 0. The only kind that can be unpacked.
    OptSome(TypeId),
    /// A reference to a list of this element kind: the address of the `ListObj`.
    List(Box<Kind>),
    /// An interface value of this (user, non-generic) interface: the address of the class object
    /// it wraps, read through the `DynVal` where a field or an element holds one (`Value::Dyn`),
    /// so that its class is known only at run time. A call of one of its methods dispatches on the
    /// class id of that object ([`FnInfo::dyn_targets`], design 7.3). The `Self` of the body of a
    /// default method is one too: a class object of any class that implements the interface.
    Dyn(TypeId),
    /// A reference to a `Value::Sync` handle (`Atomic[T]` or `ParamValues`): the payload pointer
    /// (`*const u8`: `AtomicCell` or `AtomicArray`), unwrapped from `SyncHandle` when loaded from a
    /// field or element. It is a leaf of the graph: the only things compiled code does with it are
    /// the atomic accesses of [`Handle`] (7.4.6 and 7.4.9) and passing/returning it to host shims.
    Sync(Handle),
    /// A reference to a `Ring[T]` handle (a `Value::Sync` of kind `KIND_RING`): the payload pointer
    /// (`*const u8`: `RingBuf`), like [`Kind::Sync`]. The element says what a slot holds (7.4.6, 8.4).
    Ring(RingElem),
    /// A reference to a `BufferSlot[T]` handle (a `Value::Sync` of kind `KIND_BUFFER_SLOT`): the
    /// payload pointer (`*const u8`: `SlotBuf`), like [`Kind::Sync`]. The element type is the
    /// buffers' (8.4).
    Slot(ElemKind),
    /// An object of an `@io` class (core row 21): the hidden `io` pointer every compiled function
    /// already takes first. It takes no slot of its own in any signature or register: a function
    /// `process(self, io: Io)` is `(io, self)`, and a method call on it is a load from the
    /// block or a shim that is given the block. It is never stored (a field, a list, a module
    /// value, a result): [`Kind::Io`] is refused there with [`IO_NOT_STORED`].
    Io(TypeId),
    /// A `str` (design 6.2, 7.4.6): two machine values, the address of the first byte and the
    /// length in bytes. Strings are immutable and shared: compiled code only passes one along,
    /// compares it with `==` and `!=` through the `str_eq` slot, or reads a literal as the message of
    /// a `panic` or an `assert`. A `str` is the bytes of a literal of the object's own read-only
    /// data, or of a `Value::Str` that the graph or the const table holds (never a count).
    /// `Some(k)` says the value is the constant `k` of the function (a literal that was loaded and
    /// copied, and nothing else): what a message must be, since the object's table of literals
    /// holds the messages of the faults. `None` is any other `str`.
    Str(Option<u32>),
}

/// Which handle a [`Kind::Sync`] is: the `T` of an `Atomic[T]`, or a `ParamValues`. The numbers
/// are the handle kinds of the layout contract (`sync.kind.*`), see [`Handle::code`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Handle {
    /// `Atomic[bool]`: a cell holding 0 or 1 (any nonzero word reads as `true`).
    Bool,
    /// `Atomic[int]`.
    Int,
    /// `Atomic[float]`: the cell holds the bits.
    Float,
    /// `ParamValues`.
    Params,
}

/// The element of a [`Kind::Ring`]: a scalar, or an instance of a class whose fields are all
/// `bool`, `int` or `float` (checked when the kind is made).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RingElem {
    Bool,
    Int,
    Float,
    Obj(TypeId),
}

impl RingElem {
    /// The kind of the value a push takes and a `try_pop_or` gives (a class: the object).
    pub(super) fn value(self) -> Kind {
        match self {
            RingElem::Bool => Kind::Bool,
            RingElem::Int => Kind::Int,
            RingElem::Float => Kind::Float,
            RingElem::Obj(t) => Kind::Obj(t),
        }
    }
}

impl Handle {
    /// The handle kind number the core gives it (`colibri_core::sync::KIND_*`, the layout's
    /// `sync.kind.*`): what the activate-time walk (design 8.3) compares with the `kind` word of
    /// the handle it finds in a field of this type.
    pub(super) fn code(self) -> u32 {
        match self {
            Handle::Bool => colibri_core::sync::KIND_BOOL,
            Handle::Int => colibri_core::sync::KIND_INT,
            Handle::Float => colibri_core::sync::KIND_FLOAT,
            Handle::Params => colibri_core::sync::KIND_PARAMS,
        }
    }

    /// The handle of a kind number: the inverse of [`Handle::code`].
    fn from_code(code: u32) -> Option<Handle> {
        [Handle::Bool, Handle::Int, Handle::Float, Handle::Params]
            .into_iter()
            .find(|h| h.code() == code)
    }

    /// The kind of the value an `Atomic[T]` holds (`None` for a `ParamValues`).
    fn value(self) -> Option<Kind> {
        match self {
            Handle::Bool => Some(Kind::Bool),
            Handle::Int => Some(Kind::Int),
            Handle::Float => Some(Kind::Float),
            Handle::Params => None,
        }
    }
}

impl Kind {
    /// The class of an `Option[C]` of any of the three kinds, if it is known.
    pub(super) fn opt_class(&self) -> Option<TypeId> {
        match self {
            Kind::Opt(c) => *c,
            Kind::OptSome(c) => Some(*c),
            _ => None,
        }
    }

    /// Whether this is the kind of an `Option[C]` value (a word that is an object's address or 0).
    pub(super) fn is_opt(&self) -> bool {
        matches!(self, Kind::Opt(_) | Kind::OptSome(_))
    }

    /// Whether a value of this kind can be used where `want` is needed: the same kind, or an
    /// `Option` that the analysis knows more of (`none`, or `some`) where the plain `Option` of
    /// its class is wanted. A `none` has no class of its own and fits every `Option`.
    pub(super) fn fits(&self, want: &Kind) -> bool {
        match (self, want) {
            (a, b) if a == b => true,
            (Kind::Str(_), Kind::Str(None)) => true,
            (Kind::Opt(None), Kind::Opt(Some(_))) => true,
            (Kind::OptSome(a), Kind::Opt(Some(b))) => a == b,
            _ => false,
        }
    }

    /// The kind of a register that holds `self` on one path and `other` on another, when both
    /// are an `Option` of one class (or `none`): what both are known to be.
    fn join_opt(&self, other: &Kind) -> Option<Kind> {
        if !self.is_opt() || !other.is_opt() {
            return None;
        }
        let class = match (self.opt_class(), other.opt_class()) {
            (Some(a), Some(b)) if a != b => return None,
            (Some(a), _) | (_, Some(a)) => Some(a),
            (None, None) => None,
        };
        Some(match (self, other) {
            (Kind::Opt(None), Kind::Opt(None)) => Kind::Opt(None),
            (Kind::OptSome(_), Kind::OptSome(_)) => Kind::OptSome(class.expect("a class")),
            _ => Kind::Opt(class),
        })
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Kind::Unit => f.write_str("()"),
            Kind::Int => f.write_str("int"),
            Kind::Float => f.write_str("float"),
            Kind::F32 => f.write_str("f32"),
            Kind::Bool => f.write_str("bool"),
            Kind::Buf(e) => write!(f, "a buffer of {}", e.name()),
            Kind::Obj(t) => write!(f, "a class object (type {})", t.0),
            Kind::Opt(Some(t)) => write!(f, "an `Option` of the class of type {}", t.0),
            Kind::Opt(None) => f.write_str("`none`"),
            Kind::OptSome(t) => write!(f, "a `some` of the class of type {}", t.0),
            Kind::List(e) => write!(f, "a list of {e}"),
            Kind::Dyn(t) => write!(f, "an interface value (type {})", t.0),
            Kind::Str(Some(_)) => f.write_str("a string literal"),
            Kind::Str(None) => f.write_str("a `str`"),
            Kind::Io(t) => write!(f, "an `@io` value (type {})", t.0),
            Kind::Sync(Handle::Bool) => f.write_str("an `Atomic[bool]`"),
            Kind::Sync(Handle::Int) => f.write_str("an `Atomic[int]`"),
            Kind::Sync(Handle::Float) => f.write_str("an `Atomic[float]`"),
            Kind::Sync(Handle::Params) => f.write_str("a `ParamValues`"),
            Kind::Ring(RingElem::Bool) => f.write_str("a `Ring[bool]`"),
            Kind::Ring(RingElem::Int) => f.write_str("a `Ring[int]`"),
            Kind::Ring(RingElem::Float) => f.write_str("a `Ring[float]`"),
            Kind::Ring(RingElem::Obj(t)) => write!(f, "a `Ring` of the class of type {}", t.0),
            Kind::Slot(e) => write!(f, "a `BufferSlot[{}]`", e.name()),
        }
    }
}

/// The kind of a value of type `ty`, or why compiled code has none for it.
/// The kind of a result: a buffer or a view is three machine values, and no calling convention
/// returns three in registers, so a function that returns one is refused (until results can go
/// through a struct return).
pub(super) fn ret_kind_of(p: &Program, ty: &Ty) -> Result<Kind, String> {
    match kind_of(p, ty)? {
        Kind::Io(_) => Err(format!("`{ty}` as a result: {IO_NOT_STORED}")),
        Kind::Str(_) => Err(format!(
            "`{ty}` as a result is not compiled (a `str` is two machine values, and a result of \
             two has no portable convention; pass a `str` down as an argument, or return an `int` \
             or a `bool`)"
        )),
        Kind::Buf(_) => Err(format!(
            "`{ty}` as a result is not compiled yet (a buffer or a view is three machine values; \
             a result of three needs a struct return)"
        )),
        k => Ok(k),
    }
}

/// Why an `@io` value cannot be a field, a list element, a module value or a result: it is the
/// call's `IoBlock`, which exists for the call that was handed it.
pub(super) const IO_NOT_STORED: &str = "an `@io` value is the call's `IoBlock` and exists for that call only: it is passed down as an argument, never stored in a field, a list or a module value, captured or returned";

/// The kinds of the fields of class `id`, in order, for a `Ring` of it: each a `bool`, an `int` or
/// a `float`, and at least one.
pub(super) fn ring_fields(p: &Program, id: TypeId) -> Result<Vec<Kind>, String> {
    let def = &p.types[id.0 as usize];
    let TypeDefKind::Class { fields } = &def.kind else {
        return Err(format!("a `Ring` of `{}`, which is not a class", def.name));
    };
    if id.0 < colibri_check::types::FIRST_USER_TYPE
        || !def.params.is_empty()
        || fields.is_empty()
        || fields.len() > colibri_check::types::RING_MAX_FIELDS
    {
        return Err(format!(
            "a `Ring` of `{}`: the element is a class of 1 to {} fields",
            def.name,
            colibri_check::types::RING_MAX_FIELDS
        ));
    }
    fields
        .iter()
        .map(|f| match (&f.ty, f.weak) {
            (Ty::Bool, false) => Ok(Kind::Bool),
            (Ty::Int(IntTy::I64), false) => Ok(Kind::Int),
            (Ty::Float, false) => Ok(Kind::Float),
            _ => Err(format!(
                "a `Ring` of `{}`: field `{}` is not a number or a `bool`",
                def.name, f.name
            )),
        })
        .collect()
}

pub(super) fn kind_of(p: &Program, ty: &Ty) -> Result<Kind, String> {
    Ok(match ty {
        Ty::Int(_) => Kind::Int,
        Ty::Float => Kind::Float,
        Ty::F32 => Kind::F32,
        Ty::Bool => Kind::Bool,
        Ty::Unit => Kind::Unit,
        Ty::Str => Kind::Str(None),
        Ty::Adt(id, args) if colibri_check::types::is_buffer_family(*id) => {
            // The element type is one of the five the checker allows.
            let elem = args
                .first()
                .and_then(colibri_check::types::buffer_elem_code)
                .and_then(ElemKind::from_u8);
            match elem {
                Some(e) => Kind::Buf(e),
                None => {
                    return Err(format!(
                        "`{}` has an element type that buffers do not have",
                        ty.render(&p.types)
                    ));
                }
            }
        }
        // A `Value::Sync` handle, not a class object: `ParamValues` has no type arguments and
        // would otherwise pass as `Kind::Obj`, a `ClassObj` that it is not.
        // The handle kind comes from `activate::handle_kind`, the one source of these numbers,
        // so that the walk checks a handle against the kind compiled code is built for.
        Ty::Adt(colibri_check::types::ATOMIC_TYPE | colibri_check::types::PARAM_VALUES_TYPE, _) => {
            match crate::activate::handle_kind(ty).and_then(Handle::from_code) {
                Some(h) => Kind::Sync(h),
                None => {
                    return Err(format!(
                        "`{}` is not an `Atomic` of a `bool`, an `int` or a `float`",
                        ty.render(&p.types)
                    ));
                }
            }
        }
        Ty::Adt(colibri_check::types::BUFFER_SLOT_TYPE, args) => {
            match args
                .first()
                .and_then(colibri_check::types::buffer_elem_code)
                .and_then(ElemKind::from_u8)
            {
                Some(e) => Kind::Slot(e),
                None => {
                    return Err(format!(
                        "`{}` is not a `BufferSlot` of a buffer element type",
                        ty.render(&p.types)
                    ));
                }
            }
        }
        Ty::Adt(colibri_check::types::RING_TYPE, args) => match args.as_slice() {
            [Ty::Bool] => Kind::Ring(RingElem::Bool),
            [Ty::Int(IntTy::I64)] => Kind::Ring(RingElem::Int),
            [Ty::Float] => Kind::Ring(RingElem::Float),
            [Ty::Adt(id, a)] if a.is_empty() => {
                ring_fields(p, *id)?;
                Kind::Ring(RingElem::Obj(*id))
            }
            _ => {
                return Err(format!(
                    "`{}` is not a `Ring` of a `bool`, an `int`, a `float` or a class of those",
                    ty.render(&p.types)
                ));
            }
        },
        Ty::Adt(id, args) if args.is_empty() => match &p.types[id.0 as usize].kind {
            TypeDefKind::Class { .. } => Kind::Obj(*id),
            // An io class: the value is the `io` pointer itself (an `@io @host class` of a host
            // interface, row 21), so it has no machine value of its own.
            TypeDefKind::HostClass if p.types[id.0 as usize].io_class => Kind::Io(*id),
            TypeDefKind::HostClass => {
                let name = &p.types[id.0 as usize].name;
                return Err(format!(
                    "`{name}` is a host class: a `Value::Host` is never an argument, a \
                     receiver or a node of the graph of compiled code (design 8.3); take the \
                     numbers it needs (a host class declared `@io` in its interface is the one \
                     exception: it is the call's `IoBlock`)"
                ));
            }
            _ => {
                return Err(format!(
                    "no compiled form for the type {}",
                    ty.render(&p.types)
                ));
            }
        },
        // `Option[C]` of a class and nothing else: any other `some` is boxed (design 6.2).
        Ty::Option(inner) => match &**inner {
            Ty::Adt(id, args)
                if args.is_empty()
                    && id.0 >= colibri_check::types::FIRST_USER_TYPE
                    && matches!(p.types[id.0 as usize].kind, TypeDefKind::Class { .. }) =>
            {
                Kind::Opt(Some(*id))
            }
            _ => {
                return Err(format!(
                    "no compiled form for the type {}: only an `Option` of a class has one (any \
                     other `some` is boxed)",
                    ty.render(&p.types)
                ));
            }
        },
        Ty::List(inner) => match kind_of(p, inner)? {
            Kind::Io(_) => return Err(format!("a list of `@io` values: {IO_NOT_STORED}")),
            e => Kind::List(Box::new(e)),
        },
        Ty::Dyn(id, args)
            if args.is_empty()
                && id.0 >= colibri_check::types::FIRST_USER_TYPE
                && matches!(
                    p.types.get(id.0 as usize).map(|d| &d.kind),
                    Some(TypeDefKind::Interface { .. })
                ) =>
        {
            Kind::Dyn(*id)
        }
        other => {
            return Err(format!(
                "no compiled form for the type {}",
                other.render(&p.types)
            ));
        }
    })
}

/// The interface that `f` is the default body of (`default` of a method of an interface), if any.
pub(super) fn default_iface(p: &Program, f: FnId) -> Option<TypeId> {
    p.types.iter().enumerate().find_map(|(i, t)| {
        t.iface_methods()
            .iter()
            .any(|m| m.default == Some(f))
            .then_some(TypeId(i as u32))
    })
}

/// Whether `ty` is `Self`, the type parameter of an interface's default body.
pub(super) fn is_self(ty: &Ty) -> bool {
    matches!(ty, Ty::Param(_, name) if &**name == "Self")
}

/// [`kind_of`] for a type in the signature of a function that is the default body of interface
/// `self_iface`: the `Self` of the body is a [`Kind::Dyn`] of the interface. Every value of type
/// `Self` (the receiver, a parameter, the result) is an object of the receiver's class.
pub(super) fn kind_in(p: &Program, ty: &Ty, self_iface: Option<TypeId>) -> Result<Kind, String> {
    match self_iface {
        Some(i) if is_self(ty) => Ok(Kind::Dyn(i)),
        _ => kind_of(p, ty),
    }
}

/// [`ret_kind_of`] for the result of a function that may be the default body of `self_iface`.
pub(super) fn ret_kind_in(
    p: &Program,
    ty: &Ty,
    self_iface: Option<TypeId>,
) -> Result<Kind, String> {
    match self_iface {
        Some(i) if is_self(ty) => Ok(Kind::Dyn(i)),
        _ => ret_kind_of(p, ty),
    }
}

/// The implementations a call of method `method` of interface `iface` can run, by class: every
/// non-generic user class with an `impl` of the interface, and the function that `impl` has for
/// the method (the class's own, or the interface's default body). The whole program is known at
/// build time, so these are the classes the compiled dispatch tests for (design 7.3); an object
/// of any other class makes the call the `DISPATCH` fault.
pub(super) fn dyn_targets(
    p: &Program,
    iface: TypeId,
    method: u32,
) -> Result<Vec<(TypeId, FnId)>, String> {
    let mut by_class: std::collections::BTreeMap<TypeId, FnId> = Default::default();
    let name = |i: TypeId| p.types[i.0 as usize].name.clone();
    for imp in p.impls.iter().filter(|i| i.iface == iface) {
        if !imp.iface_args.is_empty() {
            return Err(format!("the generic interface `{}`", name(iface)));
        }
        let Ty::Adt(cid, args) = &imp.target else {
            // A struct, an enum or a built-in type implementing it: no object of a class is one,
            // and the pass refuses such an impl of a `@realtime` method (6.5).
            continue;
        };
        let def = &p.types[cid.0 as usize];
        if !args.is_empty()
            || !def.params.is_empty()
            || cid.0 < colibri_check::types::FIRST_USER_TYPE
            || !matches!(def.kind, TypeDefKind::Class { .. })
        {
            continue;
        }
        match imp.methods.get(method as usize) {
            Some(Some(f)) => {
                by_class.insert(*cid, *f);
            }
            _ => {
                return Err(format!(
                    "`{}` has no function for method {method} of `{}`",
                    def.name,
                    name(iface)
                ));
            }
        }
    }
    if by_class.is_empty() {
        return Err(format!(
            "no class implements `{}`: nothing for a call of its method to run",
            name(iface)
        ));
    }
    Ok(by_class.into_iter().collect())
}

/// The kind of field `idx` of class `t`.
pub(super) fn field_kind(p: &Program, t: TypeId, idx: usize) -> Result<Kind, String> {
    let TypeDefKind::Class { fields } = &p.types[t.0 as usize].kind else {
        return Err("not a class".into());
    };
    let f = fields.get(idx).ok_or("field index out of range")?;
    if f.weak {
        return Err("a weak field".into());
    }
    match kind_of(p, &f.ty)? {
        Kind::Io(_) => Err(format!("the field `{}`: {IO_NOT_STORED}", f.name)),
        k => Ok(k),
    }
}

/// The kind of an element of a buffer of `e` when it is in a register: `f32` and `float` as
/// themselves, `i32`, `int` and `u8` as an `int`.
pub(super) fn elem_kind(e: ElemKind) -> Kind {
    match e {
        ElemKind::F32 => Kind::F32,
        ElemKind::F64 => Kind::Float,
        ElemKind::I32 | ElemKind::I64 | ElemKind::U8 => Kind::Int,
    }
}

/// The range of a `TestRange` (`Site::Range`): a missing bound is open; `unsigned` for a `u64`.
pub(super) struct RangeTest<'a> {
    pub lo: Option<&'a Lit>,
    pub hi: Option<&'a Lit>,
    pub inclusive: bool,
    pub unsigned: bool,
}

/// What a register may hold at one point, on every path that reaches it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Slot {
    /// No path has written the register (the start of the function, for every register that is
    /// not a parameter).
    Unset,
    Is(Kind),
    /// A `bool` that is this value on every path: a `match` arm's literal test that failed says
    /// what the scrutinee is. It lets the analysis see that the last arm of an exhaustive `match`
    /// on a `bool` always matches, so the `Unsupported` that follows it (no arm matched) is not
    /// reached.
    Known(bool),
    /// Not one kind on every path: two kinds, or a value on one path and none on another. Fine
    /// until it is read.
    Conflict,
}

const BOOL: &Kind = &Kind::Bool;

impl Slot {
    /// The kind of the register, when it has one on every path.
    pub fn kind(&self) -> Option<&Kind> {
        match self {
            Slot::Is(k) => Some(k),
            Slot::Known(_) => Some(BOOL),
            Slot::Unset | Slot::Conflict => None,
        }
    }

    /// What the register may hold where paths with `self` and `other` meet.
    fn join(&self, other: &Slot) -> Slot {
        match (self, other) {
            (a, b) if a == b => a.clone(),
            // Two `Option`s of one class: what both are known to be (`none` and `some` are an
            // `Option`; a `none` joins any class).
            (Slot::Is(a), Slot::Is(b)) if a.join_opt(b).is_some() => {
                Slot::Is(a.join_opt(b).expect("checked"))
            }
            // Two `str`s that are not the same literal: a `str` (and no message).
            (Slot::Is(Kind::Str(_)), Slot::Is(Kind::Str(_))) => Slot::Is(Kind::Str(None)),
            // Two booleans that are not the same known value: a boolean.
            (Slot::Known(_) | Slot::Is(Kind::Bool), Slot::Known(_) | Slot::Is(Kind::Bool)) => {
                Slot::Is(Kind::Bool)
            }
            // `Unset` with a value is not that value: on the path where it was never written,
            // compiled code would read whatever its variable holds there (zero: a null pointer
            // for a reference).
            _ => Slot::Conflict,
        }
    }
}

/// A form that cannot be compiled, with where it is (a build error, never a fallback).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// The function's name.
    pub function: String,
    pub fn_id: FnId,
    /// The 1-based source line of the instruction (0 when it has none).
    pub line: u32,
    pub pc: usize,
    /// The instruction, as the disassembler prints it.
    pub op: String,
    pub reason: String,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: ", self.function)?;
        if self.line > 0 {
            write!(f, "line {}: ", self.line)?;
        }
        write!(f, "pc {} ({}): {}", self.pc, self.op, self.reason)
    }
}

impl std::error::Error for Refusal {}

/// An instruction's effect on the analysis.
pub(super) struct Eff {
    /// The registers it sets, with their new kind.
    pub defs: Vec<(Reg, Kind)>,
    /// The pcs control can continue at (none after a return).
    pub succs: Vec<usize>,
    /// What an edge says about a `bool` register: `(successor, register, value)`, after `defs`.
    pub known: Vec<(usize, Reg, bool)>,
    /// What an edge says about an `Option` register: `(successor, register, kind)`, after
    /// `defs` (a test of `some` that holds, or fails, tells which it is).
    pub refine: Vec<(usize, Reg, Kind)>,
}

/// One function: its bytecode, signature and the result of the analysis.
pub(super) struct FnInfo<'a> {
    pub prog: &'a Program,
    pub id: FnId,
    pub chunk: Rc<Chunk>,
    pub code: Vec<Op>,
    pub name: String,
    pub params: Vec<Kind>,
    pub ret: Kind,
    /// The kinds before each instruction; `None` for an unreachable one.
    pub states: Vec<Option<Vec<Slot>>>,
    pub effs: Vec<Option<Eff>>,
    /// The functions it calls.
    pub calls: BTreeSet<FnId>,
    /// For each `Unhold` that can be reached, the register of the list whose `HoldIter` it
    /// pairs with (the compiler nests the holds of a function, so the pairing is static).
    pub unholds: std::collections::BTreeMap<usize, Reg>,
    /// The module values it reads (`GetGlobal` of a reachable pc): each is folded into the code or
    /// read through the const table, which `compile_with` decides for the whole call graph.
    pub globals: BTreeSet<GlobalId>,
    /// The host functions it calls through a shim (a slot of the table numbered from
    /// `slot::HOST`).
    pub shims: BTreeSet<HostFnId>,
    /// The line of each instruction (0: none).
    pub lines: Vec<u32>,
    /// The line of the declaration (where a fault at the entry is reported).
    pub decl_line: u32,
}

fn rd(st: &[Slot], r: Reg) -> Result<&Kind, String> {
    match st.get(usize::from(r)) {
        Some(Slot::Unset) => Err(format!("r{r} is read before it holds a value")),
        Some(Slot::Conflict) => Err(format!(
            "r{r} does not hold one kind on every path that reaches the read"
        )),
        Some(slot) => Ok(slot.kind().expect("a slot with a kind")),
        None => Err(format!("r{r} is not a register of the function")),
    }
}

fn need(st: &[Slot], r: Reg, k: &Kind) -> Result<(), String> {
    let got = rd(st, r)?;
    if got.fits(k) {
        Ok(())
    } else {
        Err(format!("r{r} is {got}, {k} is needed"))
    }
}

/// The kinds of the window of a bulk operation of buffers: the destination first, then what the
/// operation takes; `window` is the first register, whose buffer says the element type.
fn bulk_params(b: Builtin, st: &[Slot], window: Reg) -> Result<Vec<Kind>, String> {
    let el = match rd(st, window)? {
        Kind::Buf(e) => *e,
        other => return Err(format!("{b:?} of {other}")),
    };
    let float = matches!(el, ElemKind::F32 | ElemKind::F64);
    Ok(match b {
        Builtin::BufFill => vec![Kind::Buf(el), elem_kind(el)],
        Builtin::BufCopyFrom => vec![Kind::Buf(el), Kind::Buf(el)],
        Builtin::BufScale if float => vec![Kind::Buf(el), Kind::Float],
        Builtin::BufAddFrom | Builtin::BufScaleFrom if float => {
            vec![Kind::Buf(el), Kind::Buf(el), Kind::Float]
        }
        Builtin::BufScale | Builtin::BufAddFrom | Builtin::BufScaleFrom => {
            return Err(format!("{b:?} of a buffer of {}", el.name()));
        }
        other => return Err(format!("the built-in {other:?} has no compiled form")),
    })
}

impl<'a> FnInfo<'a> {
    /// Reads the signature of `id` and its chunk. A function that has no compiled form (a host
    /// function, a generic one, `mut self`, a `defer`) is refused here.
    pub fn new(
        prog: &'a Program,
        id: FnId,
        chunk: Rc<Chunk>,
        line_of: &dyn Fn(colibri_syntax::Span) -> u32,
    ) -> Result<FnInfo<'a>, Refusal> {
        let def = &prog.fns[id.0 as usize];
        let refuse = |reason: String| Refusal {
            function: def.name.clone(),
            fn_id: id,
            line: line_of(def.span),
            pc: 0,
            op: "entry".to_string(),
            reason,
        };
        if def.host.is_some() {
            return Err(refuse("a host function has no compiled form".into()));
        }
        let self_iface = default_iface(prog, id);
        if def.type_params > 1 || (def.type_params == 1 && self_iface.is_none()) {
            return Err(refuse(
                "a generic function (no `Bound` calls or generic code in phase 1)".into(),
            ));
        }
        if def.body.mutates_self {
            return Err(refuse(
                "a `mut self` method (the receiver is handed back)".into(),
            ));
        }
        if !def.body.captures.is_empty() {
            return Err(refuse("a closure body".into()));
        }
        let mut params = Vec::new();
        for (i, p) in def.sig.params.iter().enumerate() {
            params.push(
                kind_in(prog, p, self_iface).map_err(|e| refuse(format!("parameter {i}: {e}")))?,
            );
        }
        let ret = ret_kind_in(prog, &def.sig.ret, self_iface)
            .map_err(|e| refuse(format!("return type: {e}")))?;
        let code: Vec<Op> = chunk.real_code().iter().map(std::cell::Cell::get).collect();
        let lines = (0..code.len())
            .map(|pc| chunk.spans.get(pc).map_or(0, |s| line_of(*s)))
            .collect();
        Ok(FnInfo {
            prog,
            id,
            chunk,
            code,
            name: def.name.clone(),
            params,
            ret,
            states: Vec::new(),
            effs: Vec::new(),
            calls: BTreeSet::new(),
            unholds: std::collections::BTreeMap::new(),
            globals: BTreeSet::new(),
            shims: BTreeSet::new(),
            lines,
            decl_line: line_of(def.span),
        })
    }

    /// What only a root must satisfy: it is called from outside, and an `Option[C]` or a `str` has
    /// no convention there (no host hands an object's address or 0, or a string's data and length,
    /// over: a root takes the object that holds it as a field, or the numbers it needs).
    pub fn check_root(&self) -> Result<(), Refusal> {
        let what = |k: &Kind| k.is_opt() || matches!(k, Kind::Str(_));
        let name = |k: &Kind| if k.is_opt() { "an `Option`" } else { "a `str`" };
        let found = self
            .params
            .iter()
            .position(what)
            .map(|i| (format!("parameter {i}"), name(&self.params[i])))
            .or_else(|| what(&self.ret).then(|| ("its result".to_string(), name(&self.ret))));
        match found {
            Some((w, n)) => Err(Refusal {
                function: self.name.clone(),
                fn_id: self.id,
                line: self.decl_line,
                pc: 0,
                op: "entry".to_string(),
                reason: format!(
                    "{w} of a root is {n}: a root is called from outside, which has no way to \
                     hand one over (pass the object that holds it)"
                ),
            }),
            None => Ok(()),
        }
    }

    pub fn refusal(&self, pc: usize, reason: String) -> Refusal {
        Refusal {
            function: self.name.clone(),
            fn_id: self.id,
            line: self.lines.get(pc).copied().unwrap_or(0),
            pc,
            op: self
                .code
                .get(pc)
                .map_or_else(|| "end".to_string(), |o| format!("{o:?}")),
            reason,
        }
    }

    /// The site word that follows the instruction at `pc` (`Site` of the places and `Binary`).
    fn site_after(&self, pc: usize) -> Result<&Site, String> {
        match self.code.get(pc + 1) {
            Some(Op::Site { site }) => self
                .chunk
                .sites
                .get(usize::from(*site))
                .ok_or_else(|| "site out of range".to_string()),
            _ => Err("the site word is missing".into()),
        }
    }

    /// The field that the place after `pc` names, for a field of a class with an empty path.
    pub fn field_place(&self, pc: usize) -> Result<usize, String> {
        match self.site_after(pc)? {
            Site::Place(ps) => match (&ps.anchor, ps.path.is_empty()) {
                (AnchorKind::Field(i), true) => Ok(usize::from(*i)),
                _ => Err(format!(
                    "a place that is not a field of a class ({:?})",
                    ps.anchor
                )),
            },
            _ => Err("a place instruction without a place site".into()),
        }
    }

    /// The kind of module value `g`, or why it has no compiled form: a `let mut` is refused, an
    /// immutable `let` is read only as a scalar (an immutable `let` does not freeze its
    /// contents), and a `const` has the kind of its type if that is a scalar, a class object or a
    /// list of those (a buffer, a handle, an `Option` have no form as a const; a string has one only
    /// as a `const`).
    fn global_kind(&self, g: u32) -> Result<Kind, String> {
        let def = self
            .prog
            .globals
            .get(g as usize)
            .ok_or_else(|| format!("module value {g} does not exist"))?;
        if def.mutable {
            return Err(format!(
                "a read of the module-level `let mut` `{}` (it would be state shared with the \
                 Vm: pass the processor as an argument)",
                def.name
            ));
        }
        let k = kind_of(self.prog, &def.ty)
            .map_err(|e| format!("the module value `{}`: {e}", def.name))?;
        if matches!(k, Kind::Io(_)) {
            return Err(format!("the module value `{}`: {IO_NOT_STORED}", def.name));
        }
        let scalar = matches!(k, Kind::Int | Kind::Float | Kind::F32 | Kind::Bool);
        let ok = match &k {
            _ if scalar => true,
            // A `const` string is read through the const table (its entry is the address of the
            // `Value::Str` the instance keeps); an immutable `let` of one is not frozen
            // data, and has no form.
            Kind::Obj(_) | Kind::Str(_) => def.constant,
            Kind::List(inner) => {
                def.constant
                    && matches!(
                        **inner,
                        Kind::Int
                            | Kind::Float
                            | Kind::F32
                            | Kind::Bool
                            | Kind::Obj(_)
                            | Kind::Str(_)
                            | Kind::List(_)
                    )
            }
            _ => false,
        };
        if ok {
            Ok(k)
        } else {
            Err(format!(
                "the module value `{}` of type `{}` has no compiled form (a `const` may be a number, \
                 a `bool`, a string, a class object or a list of those; an immutable `let` only a \
                 number or a `bool`)",
                def.name,
                def.ty.render(&self.prog.types)
            ))
        }
    }

    /// The operator of the `Binary` at `pc`: the bytecode compiler emits a typed instruction for
    /// the arithmetic and the comparisons of `int`s and `float`s (`binary_regs`), and this
    /// generic one for the rest. Compiled code has a form for the arithmetic of the other integer
    /// types and of `f32` (and a `float`'s `%`), the bit operations, and the comparisons of two
    /// `bool`s, two `f32`s and two `u64`s; the others (strings, user operators, `is`,
    /// structural comparisons) have none.
    pub fn binary_op(&self, pc: usize) -> Result<BinOp, String> {
        match self.site_after(pc)? {
            Site::Binary(op) => Ok(*op),
            _ => Err("an operator instruction without its operator".into()),
        }
    }

    /// The operator of the `Unary` at `site`.
    pub fn unary_op(&self, site: u16) -> Result<UnOp, String> {
        match self.chunk.sites.get(usize::from(site)) {
            Some(Site::Unary(op)) => Ok(*op),
            _ => Err("a unary operation without its operator".into()),
        }
    }

    /// The interface, the method and the number of values (receiver included) of the interface
    /// call site `site`.
    pub fn iface_site(&self, site: u16) -> Result<(TypeId, u32, u16), String> {
        match self.chunk.sites.get(usize::from(site)) {
            Some(Site::Iface(s)) => Ok((s.iface, s.method, s.argc)),
            _ => Err("an interface call without its site".into()),
        }
    }

    pub fn call_site(&self, site: u16) -> Result<FnId, String> {
        match self.chunk.sites.get(usize::from(site)) {
            Some(Site::Call(f)) => Ok(*f),
            Some(Site::Host(..)) => Err("a host function is called through `CallHost`".into()),
            Some(other) => Err(format!(
                "a call that is not a direct call of a function: {other:?}"
            )),
            None => Err("site out of range".into()),
        }
    }

    /// The pc of the first reachable call of `callee` (0 when there is none).
    pub fn call_pc(&self, callee: FnId) -> usize {
        (0..self.code.len())
            .find(|&pc| {
                self.states[pc].is_some()
                    && match self.code[pc] {
                        Op::Call { site, .. } => self.call_site(site).ok() == Some(callee),
                        // A call through an interface can run any implementation of the method.
                        Op::CallDyn { site, .. } | Op::CallBound { site, .. } => self
                            .iface_site(site)
                            .and_then(|(i, m, _)| dyn_targets(self.prog, i, m))
                            .is_ok_and(|ts| ts.iter().any(|&(_, f)| f == callee)),
                        _ => false,
                    }
            })
            .unwrap_or(0)
    }

    /// Whether the guard at `h` opens a counted `for` loop over a range (`JmpNotLtI`, or
    /// `JmpNotLeI` for `a..=b`, that jumps past a `ForRangeNext` of the same registers whose back
    /// edge goes to the loop's head, the instruction after the guard, or past the `Step` that
    /// opens it): `Some(inclusive)`. What the bytecode compiler makes of `for i in a..b` and
    /// nothing else: an `if` or a `while` has no such back edge.
    pub fn counted_for(&self, h: usize) -> Option<bool> {
        let (a, b, off, inclusive) = match self.code[h] {
            Op::JmpNotLtI { a, b, off } => (a, b, off, false),
            Op::JmpNotLeI { a, b, off } => (a, b, off, true),
            _ => return None,
        };
        let exit = usize::try_from(h as i64 + 1 + i64::from(off)).ok()?;
        let last = exit.checked_sub(1)?;
        let (i, end, back) = match (self.code.get(last)?, inclusive) {
            (Op::ForRangeNext { i, end, off, .. }, false)
            | (Op::ForRangeNextIncl { i, end, off, .. }, true) => (*i, *end, *off),
            _ => return None,
        };
        // `resolve_back_edges` lands a back edge past the `Step` at the head. The vectorizer
        // takes the same two places, so every loop it takes is a counted one (its charge is the
        // guard's).
        let to = last as i64 + 1 + i64::from(back);
        (i == a && end == b && (to == h as i64 + 1 || to == h as i64 + 2)).then_some(inclusive)
    }

    /// The distinct texts of the string literals this function loads on a reachable path: the
    /// bytes the object holds in its own read-only data, for a literal that is used as a `str`.
    pub fn str_texts(&self) -> BTreeSet<&str> {
        (0..self.code.len())
            .filter(|&pc| self.states[pc].is_some())
            .filter_map(|pc| match self.code[pc] {
                Op::LoadK { k, .. } => self.literal_text(k),
                _ => None,
            })
            .collect()
    }

    /// The text of the string constant `k`.
    pub fn literal_text(&self, k: u32) -> Option<&str> {
        match self.chunk.consts.get(k as usize) {
            Some(CoValue::Str(s)) => Some(s),
            _ => None,
        }
    }

    /// The message of the `panic` or `assert` at `pc`: the string literal in its argument window.
    pub fn message_at(&self, pc: usize) -> Option<&str> {
        let Op::Intrinsic { base, site, .. } = self.code[pc] else {
            return None;
        };
        let at = match super::host::intrinsic_call(&self.chunk, site).ok()? {
            super::host::IntrinsicCall::Panic => base,
            super::host::IntrinsicCall::Assert => base + 1,
            _ => return None,
        };
        match self.states[pc].as_ref()?.get(usize::from(at))? {
            Slot::Is(Kind::Str(Some(k))) => self.literal_text(*k),
            _ => None,
        }
    }

    /// The literal a `TestLit` tests against.
    pub fn test_lit(&self, site: u16) -> Result<&Lit, String> {
        match self.chunk.sites.get(usize::from(site)) {
            Some(Site::Lit(l)) => Ok(l),
            _ => Err("a literal test without its literal".into()),
        }
    }

    /// The bounds a `TestRange` tests against.
    pub fn test_range(&self, site: u16) -> Result<RangeTest<'_>, String> {
        match self.chunk.sites.get(usize::from(site)) {
            Some(Site::Range {
                lo,
                hi,
                inclusive,
                unsigned,
            }) => Ok(RangeTest {
                lo: lo.as_ref(),
                hi: hi.as_ref(),
                inclusive: *inclusive,
                unsigned: *unsigned,
            }),
            _ => Err("a range test without its range".into()),
        }
    }

    /// Pairs every reachable `Unhold` with the `HoldIter` it lets go of: the holds of a function
    /// are a stack (`break`, `continue` and `return` let go of the ones they leave, in order), so
    /// a forward pass over the reached code with the list registers held at each point finds it.
    /// Two paths that arrive with different holds, or an `Unhold` with none, are refused.
    fn pair_holds(&mut self) -> Result<(), Refusal> {
        let mut at: Vec<Option<Vec<Reg>>> = vec![None; self.code.len()];
        at[0] = Some(Vec::new());
        let mut work = vec![0usize];
        while let Some(pc) = work.pop() {
            let mut held = at[pc].clone().expect("a reached pc has its holds");
            match self.code[pc] {
                Op::HoldIter { r } => held.push(r),
                Op::Unhold => {
                    let Some(r) = held.pop() else {
                        return Err(self.refusal(pc, "a release of a hold that is not held".into()));
                    };
                    if !matches!(
                        self.states[pc].as_ref().map(|s| &s[usize::from(r)]),
                        Some(Slot::Is(Kind::List(_)))
                    ) {
                        return Err(self.refusal(
                            pc,
                            "a hold released after its list register was reused".into(),
                        ));
                    }
                    self.unholds.insert(pc, r);
                }
                _ => {}
            }
            let succs = self.effs[pc]
                .as_ref()
                .map(|e| e.succs.clone())
                .unwrap_or_default();
            for s in succs {
                match &at[s] {
                    None => {
                        at[s] = Some(held.clone());
                        work.push(s);
                    }
                    Some(old) if *old != held => {
                        return Err(
                            self.refusal(s, "paths that meet holding different lists".into())
                        );
                    }
                    Some(_) => {}
                }
            }
        }
        Ok(())
    }

    /// The element kind of a list register, for `ListGetAt` and `ListSetAt`.
    fn element(st: &[Slot], l: Reg) -> Result<Kind, String> {
        match rd(st, l)? {
            Kind::List(e) => Ok((**e).clone()),
            other => Err(format!("an element access of {other}")),
        }
    }

    /// The kinds an [`Op::Sync`] needs and the one it gives (design 8.4): the handle in `h` says
    /// the type of the value, so a mismatch of the bytecode is a refusal, not a guess. A `Store`
    /// and a `set` give nothing (`x` is the handle's own register).
    fn sync_effect(
        &self,
        st: &[Slot],
        kind: SyncKind,
        x: Reg,
        h: Reg,
        a: Reg,
        defs: &mut Vec<(Reg, Kind)>,
    ) -> Result<(), String> {
        let Kind::Sync(handle) = *rd(st, h)? else {
            return Err(format!("{kind:?} of {}", rd(st, h)?));
        };
        let value = handle.value();
        let atomic = |what: &str| {
            value
                .clone()
                .ok_or_else(|| format!("{what} of {}", Kind::Sync(handle)))
        };
        let table = |what: &str| {
            if handle == Handle::Params {
                Ok(())
            } else {
                Err(format!("{what} of {}", Kind::Sync(handle)))
            }
        };
        match kind {
            SyncKind::Load => defs.push((x, atomic("`load`")?)),
            SyncKind::Store => need(st, a, &atomic("`store`")?)?,
            SyncKind::Swap => {
                let v = atomic("`swap`")?;
                need(st, a, &v)?;
                defs.push((x, v));
            }
            SyncKind::FetchAdd => {
                if handle != Handle::Int {
                    return Err(format!("`fetch_add` of {}", Kind::Sync(handle)));
                }
                need(st, a, &Kind::Int)?;
                defs.push((x, Kind::Int));
            }
            SyncKind::CompareExchange => {
                if !matches!(handle, Handle::Int | Handle::Bool) {
                    return Err(format!("`compare_exchange` of {}", Kind::Sync(handle)));
                }
                let v = atomic("`compare_exchange`")?;
                need(st, a, &v)?;
                need(st, a + 1, &v)?;
                defs.push((x, Kind::Bool));
            }
            SyncKind::ParamGet => {
                table("`get`")?;
                need(st, a, &Kind::Int)?;
                defs.push((x, Kind::Float));
            }
            SyncKind::ParamSet => {
                table("`set`")?;
                need(st, a, &Kind::Int)?;
                need(st, a + 1, &Kind::Float)?;
            }
            SyncKind::ParamLen => {
                table("`len`")?;
                defs.push((x, Kind::Int));
            }
            SyncKind::RingPush
            | SyncKind::RingPopInto
            | SyncKind::RingPopOr
            | SyncKind::SlotPublish
            | SyncKind::SlotCollect
            | SyncKind::SlotLatch
            | SyncKind::SlotCurrent
            | SyncKind::SlotSwapped => {
                return Err(format!("{kind:?} of {}", Kind::Sync(handle)));
            }
        }
        Ok(())
    }

    /// The kinds of the ring operations (`RingPush`, `RingPopInto`, `RingPopOr`): the ring in `h`
    /// says the element; the argument is that element (or the object to write into) and the
    /// result a `bool`, or for `try_pop_or` the element.
    fn ring_effect(
        &self,
        st: &[Slot],
        kind: SyncKind,
        x: Reg,
        h: Reg,
        a: Reg,
        defs: &mut Vec<(Reg, Kind)>,
    ) -> Result<(), String> {
        let Kind::Ring(elem) = *rd(st, h)? else {
            return Err(format!("{kind:?} of {}", rd(st, h)?));
        };
        match (kind, elem) {
            (SyncKind::RingPush, e) => {
                need(st, a, &e.value())?;
                defs.push((x, Kind::Bool));
            }
            (SyncKind::RingPopInto, RingElem::Obj(t)) => {
                need(st, a, &Kind::Obj(t))?;
                defs.push((x, Kind::Bool));
            }
            (SyncKind::RingPopOr, e) if !matches!(e, RingElem::Obj(_)) => {
                need(st, a, &e.value())?;
                defs.push((x, e.value()));
            }
            _ => return Err(format!("{kind:?} of {}", Kind::Ring(elem))),
        }
        Ok(())
    }

    /// The kinds of the `BufferSlot` reads that compiled code runs (`current`, `swapped`): the
    /// slot in `h` says the element type of the view. `publish` and `collect` are the main
    /// thread's and `latch` is the host's (design 8.4: once per block, before the compiled call,
    /// so that no slice from `current()` outlives the buffer it names): no compiled form.
    fn slot_effect(
        &self,
        st: &[Slot],
        kind: SyncKind,
        x: Reg,
        h: Reg,
        defs: &mut Vec<(Reg, Kind)>,
    ) -> Result<(), String> {
        let Kind::Slot(elem) = *rd(st, h)? else {
            return Err(format!("{kind:?} of {}", rd(st, h)?));
        };
        match kind {
            SyncKind::SlotSwapped => defs.push((x, Kind::Bool)),
            SyncKind::SlotCurrent => defs.push((x, Kind::Buf(elem))),
            SyncKind::SlotLatch => {
                return Err(format!(
                    "{kind:?} of {}: the host latches before the block",
                    Kind::Slot(elem)
                ));
            }
            _ => {
                return Err(format!(
                    "{kind:?} of {}: it is the main thread's half of the swap",
                    Kind::Slot(elem)
                ));
            }
        }
        Ok(())
    }

    fn effect(&self, pc: usize, st: &[Slot]) -> Result<Eff, String> {
        use Kind::{Bool, Float, Int, Unit};
        let op = self.code[pc];
        let next = pc + 1;
        let jt = |off: i64| (pc as i64 + 1 + off) as usize;
        let mut defs: Vec<(Reg, Kind)> = Vec::new();
        let mut succs = vec![next];
        let mut known = Vec::new();
        let mut refine: Vec<(usize, Reg, Kind)> = Vec::new();
        macro_rules! bin {
            ($d:expr, $a:expr, $b:expr, $k:expr, $r:expr) => {{
                need(st, $a, &$k)?;
                need(st, $b, &$k)?;
                defs.push(($d, $r));
            }};
        }
        match op {
            Op::Step { .. } | Op::Mark | Op::CheckHooks | Op::FoldHooks => {}
            // The deferred statement of a `defer`, which the bytecode compiler put inline at every
            // normal exit of its scope: its code is ordinary code of the function. What guards it
            // is the interpreter's budget grace (`SkipIfDead`, a coroutine that was cancelled):
            // compiled code has none, so the statement always runs and there is nothing to skip.
            // The landing pads (what a panic runs) are not reachable from the entry: a fault
            // returns at once and no `defer` runs on it (design 7.3, open question 19).
            Op::SkipIfDead { .. } => {}
            // A back edge: the lowering charges the budget (`Em::charge`).
            Op::Loop { off, .. } => succs = vec![jt(i64::from(off))],
            Op::DropCheck { r } | Op::Drop { r } | Op::DropInert { r } => defs.push((r, Unit)),
            Op::DropN { r, n } => {
                for i in 0..n {
                    defs.push((r + i, Unit));
                }
            }
            Op::LoadUnit { d } => defs.push((d, Unit)),
            Op::LoadBool { d, .. } => defs.push((d, Bool)),
            Op::LoadInt { d, .. } => defs.push((d, Int)),
            Op::LoadK { d, k } => match self.chunk.consts.get(k as usize) {
                Some(CoValue::Int(_) | CoValue::U64(_)) => defs.push((d, Int)),
                Some(CoValue::Float(_)) => defs.push((d, Float)),
                Some(CoValue::F32(_)) => defs.push((d, Kind::F32)),
                Some(CoValue::Bool(_)) => defs.push((d, Bool)),
                Some(CoValue::Str(_)) => defs.push((d, Kind::Str(Some(k)))),
                Some(other) => {
                    return Err(format!(
                        "a constant of a kind with no compiled form: {other:?}"
                    ));
                }
                None => return Err("constant out of range".into()),
            },
            Op::Copy { d, s } => defs.push((d, rd(st, s)?.clone())),
            Op::Move { d, s } => {
                let k = rd(st, s)?.clone();
                defs.push((s, Unit));
                defs.push((d, k));
            }
            Op::StoreLocal { l, s } => {
                let k = rd(st, s)?.clone();
                defs.push((s, Unit));
                defs.push((l, k));
            }
            Op::AddI { d, a, b } | Op::SubI { d, a, b } | Op::MulI { d, a, b } => {
                bin!(d, a, b, Int, Int)
            }
            Op::DivI { d, a, b } | Op::RemI { d, a, b } => bin!(d, a, b, Int, Int),
            Op::AddIK { d, a, .. }
            | Op::MulIK { d, a, .. }
            | Op::DivIK { d, a, .. }
            | Op::RemIK { d, a, .. }
            | Op::NegI { d, a } => {
                need(st, a, &Int)?;
                defs.push((d, Int));
            }
            Op::EqIK { d, a, .. } | Op::NeIK { d, a, .. } => {
                need(st, a, &Int)?;
                defs.push((d, Bool));
            }
            Op::LtI { d, a, b }
            | Op::LeI { d, a, b }
            | Op::EqI { d, a, b }
            | Op::NeI { d, a, b } => {
                bin!(d, a, b, Int, Bool)
            }
            Op::AddF { d, a, b }
            | Op::SubF { d, a, b }
            | Op::MulF { d, a, b }
            | Op::DivF { d, a, b } => {
                bin!(d, a, b, Float, Float)
            }
            Op::NegF { d, a } => {
                need(st, a, &Float)?;
                defs.push((d, Float));
            }
            Op::LtF { d, a, b }
            | Op::LeF { d, a, b }
            | Op::EqF { d, a, b }
            | Op::NeF { d, a, b } => {
                bin!(d, a, b, Float, Bool)
            }
            Op::Not { d, a } => {
                need(st, a, &Bool)?;
                defs.push((d, Bool));
            }
            Op::Binary { d, a, b } => {
                let (ka, kb, out) = match self.binary_op(pc)? {
                    BinOp::Cmp(_, Operand::Bool) => (Bool, Bool, Bool),
                    BinOp::Cmp(_, Operand::F32) => (Kind::F32, Kind::F32, Bool),
                    BinOp::Cmp(_, Operand::Int(_)) => (Int, Int, Bool),
                    // `==` and `!=` of two `str`s: the bytes, through `str_eq`. (An order of
                    // strings is not one of the forms of the allow-list.)
                    BinOp::Cmp(CmpOp::Eq | CmpOp::Ne, Operand::Str) => {
                        (Kind::Str(None), Kind::Str(None), Bool)
                    }
                    BinOp::Arith(_, Num::Int(_)) => (Int, Int, Int),
                    BinOp::Arith(_, Num::F32) => (Kind::F32, Kind::F32, Kind::F32),
                    BinOp::Arith(_, Num::Float) => (Float, Float, Float),
                    // The count of a shift is an integer of any type.
                    BinOp::Bit(..) => (Int, Int, Int),
                    other => return Err(format!("the operator {other:?}")),
                };
                need(st, a, &ka)?;
                need(st, b, &kb)?;
                defs.push((d, out));
                succs = vec![pc + 2];
            }
            Op::Unary { d, a, site } => {
                let (ka, out) = match self.unary_op(site)? {
                    UnOp::Neg(Num::Int(_)) | UnOp::BitNot(_) => (Int, Int),
                    UnOp::Neg(Num::F32) => (Kind::F32, Kind::F32),
                    UnOp::Neg(Num::Float) => (Float, Float),
                    other => return Err(format!("the operator {other:?}")),
                };
                need(st, a, &ka)?;
                defs.push((d, out));
            }
            Op::Jmp { off } => succs = vec![jt(i64::from(off))],
            Op::JmpIf { r, off } | Op::JmpIfNot { r, off } => {
                need(st, r, &Bool)?;
                succs = vec![next, jt(i64::from(off))];
            }
            Op::JmpNotLtI { a, b, off }
            | Op::JmpNotLeI { a, b, off }
            | Op::JmpNotEqI { a, b, off }
            | Op::JmpNotNeI { a, b, off } => {
                need(st, a, &Int)?;
                need(st, b, &Int)?;
                succs = vec![next, jt(i64::from(off))];
            }
            Op::JmpNotLtIK { a, off, .. }
            | Op::JmpNotLeIK { a, off, .. }
            | Op::JmpNotGtIK { a, off, .. }
            | Op::JmpNotGeIK { a, off, .. }
            | Op::JmpNotEqIK { a, off, .. }
            | Op::JmpNotNeIK { a, off, .. } => {
                need(st, a, &Int)?;
                succs = vec![next, jt(i64::from(off))];
            }
            Op::ForRangeNext { i, end, off, .. } | Op::ForRangeNextIncl { i, end, off, .. } => {
                need(st, i, &Int)?;
                need(st, end, &Int)?;
                succs = vec![next, jt(i64::from(off))];
            }
            // A test is followed by a `Jmp` to where a failed test goes; one that holds skips it.
            Op::TestInt { r, .. } => {
                need(st, r, &Int)?;
                succs = vec![pc + 2, next];
            }
            Op::TestLit { r, site } => match self.test_lit(site)? {
                Lit::Bool(b) => {
                    need(st, r, &Bool)?;
                    // A test of a value already known has one outcome; otherwise each edge
                    // knows the value.
                    succs = match st[usize::from(r)] {
                        Slot::Known(v) if v == *b => vec![pc + 2],
                        Slot::Known(_) => vec![next],
                        _ => {
                            known = vec![(pc + 2, r, *b), (next, r, !*b)];
                            vec![pc + 2, next]
                        }
                    };
                }
                Lit::Int(_) | Lit::U64(_) => {
                    need(st, r, &Int)?;
                    succs = vec![pc + 2, next];
                }
                other => return Err(format!("a pattern on the literal {other:?}")),
            },
            // A range pattern of an integer type, like `TestInt`: a hit skips the `Jmp`. (A range
            // of `char`s never gets here: `Kind` has no `char`, so its scrutinee is refused.)
            Op::TestRange { r, .. } => {
                need(st, r, &Int)?;
                succs = vec![pc + 2, next];
            }
            // `none` and `some(object)`: the `Option[C]` of a class, an object's address or 0
            // (design 6.2). Any other enum value allocates and has no compiled form.
            Op::NewVariant { d, site } => match self.chunk.sites.get(usize::from(site)) {
                Some(Site::Variant(ty, variant, regs))
                    if *ty == colibri_check::types::OPTION_TYPE =>
                {
                    match (*variant, &**regs) {
                        (colibri_check::types::VARIANT_NONE, []) => defs.push((d, Kind::Opt(None))),
                        (colibri_check::types::VARIANT_SOME, [r]) => match rd(st, *r)? {
                            Kind::Obj(c) => defs.push((d, Kind::OptSome(*c))),
                            other => {
                                return Err(format!(
                                    "`some` of {other}: only `some(object)` has a compiled form \
                                     (any other `some` is boxed)"
                                ));
                            }
                        },
                        _ => return Err("an `Option` variant with another payload".into()),
                    }
                }
                _ => {
                    return Err("an enum value other than `none` and `some(object)` (it \
                                allocates)"
                        .into());
                }
            },
            // A test is followed by a `Jmp` to where a failed test goes; one that holds skips it.
            // The test of an `Option[C]` says which it is on each edge: the register is then
            // `some` (and can be unpacked) or `none`, and a test whose outcome is known has one
            // successor, so the end of an exhaustive `match` (`Unsupported`) is not reached.
            Op::TestVariant { r, v } => {
                use colibri_check::types::{VARIANT_NONE, VARIANT_SOME};
                let got = rd(st, r)?.clone();
                if !got.is_opt() || !(v == VARIANT_NONE || v == VARIANT_SOME) {
                    return Err(format!("a variant test of {got} for variant {v}"));
                }
                let is_none = |k: &Kind| matches!(k, Kind::Opt(None));
                let (can_hit, can_miss) = match (&got, v == VARIANT_SOME) {
                    (k, true) if is_none(k) => (false, true),
                    (k, false) if is_none(k) => (true, false),
                    (Kind::OptSome(_), true) => (true, false),
                    (Kind::OptSome(_), false) => (false, true),
                    _ => (true, true),
                };
                let class = got.opt_class();
                let (on_hit, on_miss) = if v == VARIANT_SOME {
                    (class.map(Kind::OptSome), Some(Kind::Opt(None)))
                } else {
                    (Some(Kind::Opt(None)), class.map(Kind::OptSome))
                };
                succs = Vec::new();
                if can_hit {
                    succs.push(pc + 2);
                    refine.extend(on_hit.map(|k| (pc + 2, r, k)));
                }
                if can_miss {
                    succs.push(next);
                    refine.extend(on_miss.map(|k| (next, r, k)));
                }
            }
            // The object in a `some`, which a test has shown is one: the same address. (The
            // second form is the first and the `Move` after it, which it skips.)
            Op::Unpack { d, s, i } | Op::UnpackMove { l: d, s, i } => {
                let got = rd(st, s)?.clone();
                match got {
                    Kind::OptSome(c) if i == 0 => defs.push((d, Kind::Obj(c))),
                    other => {
                        return Err(format!(
                            "an unpack of part {i} of {other}: only the object of a `some` that a \
                             test found has a compiled form"
                        ));
                    }
                }
                if matches!(op, Op::UnpackMove { .. }) {
                    succs = vec![pc + 2];
                }
            }
            // What the bytecode compiler could not compile, or the end of a `match` or a
            // pattern that the checker proved cannot be reached. Reached here, it is a build
            // error: compiled code has no fallback (7.2), and a fault would stand for a form
            // the compiler does not have.
            Op::Unsupported { site } => {
                return Err(match self.chunk.sites.get(usize::from(site)) {
                    Some(Site::Unsupported(what)) => format!("{what} (reachable here)"),
                    _ => "an unsupported form".into(),
                });
            }
            Op::Call { d, base, site } => {
                let f = self.call_site(site)?;
                let callee = &self.prog.fns[f.0 as usize];
                if callee.host.is_some() {
                    return Err(format!("a call of the host function {}", callee.name));
                }
                let own = default_iface(self.prog, f);
                for (k, pty) in callee.sig.params.iter().enumerate() {
                    let want = kind_in(self.prog, pty, own)
                        .map_err(|e| format!("{}: {e}", callee.name))?;
                    let got = rd(st, base + k as u16)?;
                    // A class object is a fine `Self` for a default body (one body for every
                    // class, dispatching on the class id): the receiver, or any other value of
                    // type `Self`, which the checker made an object of the receiver's class.
                    let dyn_self = own.is_some() && is_self(pty) && matches!(got, Kind::Obj(_));
                    if !got.fits(&want) && !dyn_self {
                        return Err(format!(
                            "argument {k} of the call to {} is {got}, {want} is needed",
                            callee.name
                        ));
                    }
                }
                // The call window and every register above it belong to the callee: none of
                // them holds a value of this function afterwards (the native tier's analysis
                // says the same, `defs_from`).
                // A result of type `Self` is an object of the receiver's class: the caller's
                // kind of the receiver (as a body compiled for that class would return it).
                let ret = if own.is_some() && is_self(&callee.sig.ret) {
                    rd(st, base)?.clone()
                } else {
                    ret_kind_of(self.prog, &callee.sig.ret)?
                };
                for r in base..self.chunk.nregs {
                    defs.push((r, Unit));
                }
                defs.push((d, ret));
            }
            Op::CallDyn { d, base, site } | Op::CallBound { d, base, site } => {
                let (iface, method, argc) = self.iface_site(site)?;
                match rd(st, base)? {
                    Kind::Dyn(i) if *i == iface => {}
                    other => {
                        return Err(format!(
                            "a call of an interface method on {other}: only a value of the \
                             interface itself (a field or an element of an interface type, or \
                             the `Self` of a default body) is dispatched"
                        ));
                    }
                }
                let the_iface = Kind::Dyn(iface);
                // Each implementation's result kind, with its class.
                let mut rets: Vec<(TypeId, Kind)> = Vec::new();
                for (cls, f) in dyn_targets(self.prog, iface, method)? {
                    let callee = &self.prog.fns[f.0 as usize];
                    if callee.host.is_some() || callee.sig.params.len() != usize::from(argc) {
                        return Err(format!(
                            "{} does not take the {argc} values of the call",
                            callee.name
                        ));
                    }
                    let own = default_iface(self.prog, f);
                    for (k, pty) in callee.sig.params.iter().enumerate().skip(1) {
                        let want = kind_in(self.prog, pty, own)
                            .map_err(|e| format!("{}: {e}", callee.name))?;
                        let got = rd(st, base + k as u16)?;
                        // A value of type `Self` in a default body (an interface value of the
                        // interface here) is an object of the receiver's class, so of this arm's:
                        // what the class's own method takes for a `Self` of the interface.
                        let self_arg = *got == the_iface && want == Kind::Obj(cls);
                        if !got.fits(&want) && !self_arg {
                            return Err(format!(
                                "argument {k} of the call to {} is {got}, {want} is needed",
                                callee.name
                            ));
                        }
                    }
                    let r = ret_kind_in(self.prog, &callee.sig.ret, own)
                        .map_err(|e| format!("{}: {e}", callee.name))?;
                    rets.push((cls, r));
                }
                // One result kind: the same for every implementation, or a result of type `Self`
                // (the default body's, or an object of each arm's own class), which is an object
                // of the receiver's class, an interface value of the interface.
                let first = rets.first().expect("at least one target").1.clone();
                let ret = if rets.iter().all(|(_, r)| *r == first) {
                    first
                } else if rets
                    .iter()
                    .all(|(cls, r)| *r == the_iface || *r == Kind::Obj(*cls))
                {
                    the_iface
                } else {
                    let other = rets.iter().map(|(_, r)| r).find(|r| **r != first);
                    return Err(format!(
                        "the implementations return {first} and {}: one result kind",
                        other.expect("two kinds")
                    ));
                };
                for r in base..self.chunk.nregs {
                    defs.push((r, Unit));
                }
                defs.push((d, ret));
            }
            Op::Math { f, d, a, b } => {
                need(st, a, &Float)?;
                if f.arity() == 2 {
                    need(st, b, &Float)?;
                }
                defs.push((d, Float));
            }
            Op::CallHost { d, base, site } => {
                let call = super::host::host_call(self.prog, &self.chunk, site)?;
                for (k, want) in call.params.iter().enumerate() {
                    need(st, base + k as u16, want)
                        .map_err(|e| format!("argument {k} of {}: {e}", call.name))?;
                }
                defs.push((d, call.ret));
            }
            Op::Intrinsic { d, base, site } => {
                let call = super::host::intrinsic_call(&self.chunk, site)?;
                let (params, ret) = call.signature();
                for (k, want) in params.iter().enumerate() {
                    // A message is a string literal, whichever one: the object's table of literals
                    // holds it, so a `str` that is not known to be one literal has no message.
                    if matches!(want, Kind::Str(Some(_))) {
                        if matches!(rd(st, base + k as u16)?, Kind::Str(Some(_))) {
                            continue;
                        }
                        return Err(format!(
                            "r{} is {}, a string literal is needed (a message is a literal, not \
                             a `str` that is computed or passed in)",
                            base + k as u16,
                            rd(st, base + k as u16)?
                        ));
                    }
                    need(st, base + k as u16, want)?;
                }
                // The intrinsic consumes its arguments (scalars: nothing to release).
                for k in 0..params.len() as u16 {
                    defs.push((base + k, Unit));
                }
                defs.push((d, ret));
                // A panic does not return.
                if matches!(call, super::host::IntrinsicCall::Panic) {
                    succs = vec![];
                }
            }
            Op::Coerce { d, s, site } => {
                if !matches!(
                    self.chunk.sites.get(usize::from(site)),
                    Some(Site::F32ToFloat)
                ) {
                    return Err("a coercion other than `f32` to `float`".into());
                }
                need(st, s, &Kind::F32)?;
                defs.push((d, Float));
            }
            Op::Buf { kind, x, b, i } => {
                let Kind::Buf(el) = rd(st, b)? else {
                    return Err(format!("{kind:?} of {}", rd(st, b)?));
                };
                let el = *el;
                if kind == BufKind::BufLen {
                    defs.push((x, Int));
                } else {
                    need(st, i, &Int)?;
                    match kind {
                        BufKind::BufGet => defs.push((x, elem_kind(el))),
                        BufKind::BufGetW | BufKind::BufSetN if el != ElemKind::F32 => {
                            return Err(format!("{kind:?} of a buffer of {}", el.name()));
                        }
                        BufKind::BufGetW => defs.push((x, Float)),
                        BufKind::BufSet => need(st, x, &elem_kind(el))?,
                        BufKind::BufSetN => need(st, x, &Float)?,
                        BufKind::BufLen => unreachable!("handled above"),
                    }
                }
            }
            Op::Sync {
                kind: kind @ (SyncKind::RingPush | SyncKind::RingPopInto | SyncKind::RingPopOr),
                x,
                h,
                a,
            } => self.ring_effect(st, kind, x, h, a, &mut defs)?,
            Op::Sync {
                kind:
                    kind @ (SyncKind::SlotPublish
                    | SyncKind::SlotCollect
                    | SyncKind::SlotLatch
                    | SyncKind::SlotCurrent
                    | SyncKind::SlotSwapped),
                x,
                h,
                ..
            } => self.slot_effect(st, kind, x, h, &mut defs)?,
            Op::Sync { kind, x, h, a } => self.sync_effect(st, kind, x, h, a, &mut defs)?,
            Op::Builtin { d, base, site } => {
                let (b, argc) = super::host::builtin_site(&self.chunk, site)?;
                let want = bulk_params(b, st, base)?;
                if usize::from(argc) != want.len() {
                    return Err(format!("{b:?} with {argc} arguments"));
                }
                for (k, w) in want.iter().enumerate() {
                    need(st, base + k as u16, w)?;
                }
                // The built-in works on references of its own: the window stays as it is for the
                // caller to drop (nothing to drop for a view).
                defs.push((d, Unit));
            }
            Op::Return { s } | Op::ReturnCopy { s } => {
                let got = rd(st, s)?;
                if !got.fits(&self.ret) {
                    return Err(format!("returns {got}, declared {}", self.ret));
                }
                succs = vec![];
            }
            Op::ReturnUnit => {
                if self.ret != Unit {
                    return Err(format!("returns `()`, declared {}", self.ret));
                }
                succs = vec![];
            }
            // A module value: a literal `const` is folded into the code, any other `const` and an
            // immutable `let` of a scalar type is read from the const table that `activate` fills
            // (real-time design 7.3). The kind is that of the declared type.
            Op::GetGlobal { d, g } | Op::GetGlobalChecked { d, g } => {
                defs.push((d, self.global_kind(g)?))
            }
            // The loop over a list (`for x in list`): the guard is held for the whole loop, the
            // position is the register after the list, and a trip pays one step of the budget.
            // `for mut` (the place holds) has no compiled form.
            Op::HoldIter { r } => {
                Self::element(st, r)?;
                need(st, r + 1, &Int)?;
            }
            Op::ForListNext { d, a } => {
                let el = Self::element(st, a)?;
                need(st, a + 1, &Int)?;
                defs.push((d, el));
                succs = vec![pc + 2, pc + 1];
            }
            Op::Unhold => {}
            Op::ListLen { d, l } => {
                Self::element(st, l)?;
                defs.push((d, Int));
            }
            Op::ListGetAt { d, l, i } => {
                need(st, i, &Int)?;
                defs.push((d, Self::element(st, l)?));
            }
            Op::ListSetAt { l, i, v } => {
                need(st, i, &Int)?;
                let el = Self::element(st, l)?;
                if !matches!(el, Int | Float | Kind::F32 | Bool) {
                    return Err(format!(
                        "a write of {el} into a list (a reference write may free)"
                    ));
                }
                need(st, v, &el)?;
                defs.push((v, Unit));
            }
            Op::ObjGet { d, o, idx } => {
                let Kind::Obj(t) = rd(st, o)? else {
                    return Err(format!("a field read of {}", rd(st, o)?));
                };
                defs.push((d, field_kind(self.prog, *t, usize::from(idx))?));
            }
            Op::PlaceGet { d, a, .. } => {
                let idx = self.field_place(pc)?;
                let Kind::Obj(t) = rd(st, a)? else {
                    return Err(format!("a field read of {}", rd(st, a)?));
                };
                defs.push((d, field_kind(self.prog, *t, idx)?));
                succs = vec![pc + 2];
            }
            Op::PlaceSet { a, v, .. } => {
                let idx = self.field_place(pc)?;
                let Kind::Obj(t) = rd(st, a)? else {
                    return Err(format!("a field write of {}", rd(st, a)?));
                };
                let want = field_kind(self.prog, *t, idx)?;
                if !matches!(want, Int | Float | Kind::F32 | Bool) {
                    return Err(format!(
                        "a write of a {want} field (a reference write may free)"
                    ));
                }
                need(st, v, &want)?;
                defs.push((v, Unit));
                succs = vec![pc + 2];
            }
            other => return Err(format!("this instruction has no compiled form: {other:?}")),
        }
        Ok(Eff {
            defs,
            succs,
            known,
            refine,
        })
    }

    /// Runs the dataflow to a fixed point, fills `states`, `effs` and `calls`.
    pub fn analyse(&mut self) -> Result<(), Refusal> {
        let nregs = usize::from(self.chunk.nregs);
        if self.params.len() > nregs {
            return Err(self.refusal(0, "more parameters than registers".into()));
        }
        let mut entry = vec![Slot::Unset; nregs];
        for (i, p) in self.params.iter().enumerate() {
            entry[i] = Slot::Is(p.clone());
        }
        self.states = vec![None; self.code.len()];
        self.effs = (0..self.code.len()).map(|_| None).collect();
        if self.code.is_empty() {
            return Err(self.refusal(0, "an empty body".into()));
        }
        self.states[0] = Some(entry);
        let mut work = vec![0usize];
        while let Some(pc) = work.pop() {
            let st = self.states[pc].clone().expect("a reached pc has a state");
            let eff = self.effect(pc, &st).map_err(|e| self.refusal(pc, e))?;
            let mut out = st;
            for (r, k) in &eff.defs {
                out[usize::from(*r)] = Slot::Is(k.clone());
            }
            for &s in &eff.succs {
                if s >= self.code.len() {
                    return Err(self.refusal(pc, "control runs off the end of the code".into()));
                }
                let mut edge = out.clone();
                for &(to, r, v) in &eff.known {
                    if to == s {
                        edge[usize::from(r)] = Slot::Known(v);
                    }
                }
                for (to, r, k) in &eff.refine {
                    if *to == s {
                        edge[usize::from(*r)] = Slot::Is(k.clone());
                    }
                }
                match &mut self.states[s] {
                    None => {
                        self.states[s] = Some(edge);
                        work.push(s);
                    }
                    Some(old) => {
                        let mut changed = false;
                        for (o, n) in old.iter_mut().zip(&edge) {
                            let joined = o.join(n);
                            if *o != joined {
                                *o = joined;
                                changed = true;
                            }
                        }
                        if changed {
                            work.push(s);
                        }
                    }
                }
            }
            self.effs[pc] = Some(eff);
        }
        self.pair_holds()?;
        for pc in 0..self.code.len() {
            if self.states[pc].is_none() {
                continue;
            }
            match self.code[pc] {
                Op::Call { site, .. } => {
                    let f = self.call_site(site).map_err(|e| self.refusal(pc, e))?;
                    self.calls.insert(f);
                }
                Op::CallHost { site, .. } => {
                    let call = super::host::host_call(self.prog, &self.chunk, site)
                        .map_err(|e| self.refusal(pc, e))?;
                    match call.lowering {
                        super::host::Lowering::Shim => {
                            self.shims.insert(call.id);
                        }
                        super::host::Lowering::Math(_) | super::host::Lowering::Io(_) => {}
                    }
                }
                Op::CallDyn { site, .. } | Op::CallBound { site, .. } => {
                    let (iface, method, _) =
                        self.iface_site(site).map_err(|e| self.refusal(pc, e))?;
                    let targets =
                        dyn_targets(self.prog, iface, method).map_err(|e| self.refusal(pc, e))?;
                    self.calls.extend(targets.into_iter().map(|(_, f)| f));
                }
                Op::GetGlobal { g, .. } | Op::GetGlobalChecked { g, .. } => {
                    self.globals.insert(GlobalId(g));
                }
                _ => {}
            }
        }
        Ok(())
    }
}
