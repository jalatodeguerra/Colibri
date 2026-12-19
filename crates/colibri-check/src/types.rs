//! The type language of the checker.
//!
//! [`Ty`] is shaped for the whole language (structs, enums, classes, tuples, collections,
//! `Option`/`Result`, functions, type parameters) even though only the primitive types are
//! produced today, so later slices add checking rules instead of reshaping the type.

use std::fmt;
use std::rc::Rc;

use crate::hir::TypeDef;

/// Identifies a user-defined struct, enum, class or interface: an index into
/// [`crate::hir::Program::types`].
///
/// `repr(transparent)`: a class object's type id is read as a `u32` by offset (colibri-core's
/// `value::layout::OBJ_TY`), which needs the layout of the `u32` itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(transparent)]
pub struct TypeId(pub u32);

/// The prelude `Option` enum is always the first entry of [`crate::hir::Program::types`]; its
/// variants are `none` (0) and `some` (1), so `Ty::Option(T)` values and patterns use the
/// ordinary enum machinery.
pub const OPTION_TYPE: TypeId = TypeId(0);

/// The prelude `Result[T, E]` enum follows `Option` (DESIGN §10.1); it is an ordinary generic
/// enum, so `Ty::Adt(RESULT_TYPE, [T, E])` values, patterns, equality, `Show` and
/// exhaustiveness use the enum machinery. `Result[T]` is `Result[T, Error]`.
pub const RESULT_TYPE: TypeId = TypeId(1);
/// The built-in interfaces follow `Result` in the type table, in the order of the prelude
/// source (`crate::prelude`), so their ids are constants (DESIGN §9.2, §7.4).
pub const EQ: TypeId = TypeId(2);
pub const ORD: TypeId = TypeId(3);
pub const HASH: TypeId = TypeId(4);
pub const SHOW: TypeId = TypeId(5);
pub const CLONE: TypeId = TypeId(6);
pub const DROP: TypeId = TypeId(7);
pub const ITER: TypeId = TypeId(8);
pub const ITERABLE: TypeId = TypeId(9);
pub const INTO_ERROR: TypeId = TypeId(10);
/// The built-in `Error` (DESIGN §10.1): a reference type, declared in the prelude as an
/// empty `class` so the checker treats it as one (identity equality, no fields to build).
pub const ERROR_TYPE: TypeId = TypeId(11);
/// The built-in `Coroutine[T]` (DESIGN §14.2): a reference type declared in the prelude as an
/// empty generic `class`, like `Error`. `T` is the type the coroutine's function returns
/// (what `join()` gives back).
pub const COROUTINE_TYPE: TypeId = TypeId(12);
/// The built-in `CoGroup` (DESIGN §14.2): a reference type that owns coroutines and cancels
/// them when it dies.
pub const COGROUP_TYPE: TypeId = TypeId(13);
/// The built-in `Signal` (DESIGN §14.2): a reference type coroutines wait on with `wait_for`.
pub const SIGNAL_TYPE: TypeId = TypeId(14);
/// The built-in `StrBuilder` (DESIGN §12): a reference type that builds a string by appending.
pub const STR_BUILDER_TYPE: TypeId = TypeId(15);
/// The built-in `BytesBuilder` (DESIGN §12): a reference type that builds a `Bytes` by appending.
pub const BYTES_BUILDER_TYPE: TypeId = TypeId(16);
/// The operator interfaces (DESIGN §9.2): `a + b` is `Add`, `a - b` is `Sub`, `a * b` is `Mul`,
/// `a / b` is `Div` and `-a` is `Neg`. They follow `BytesBuilder` in the prelude source.
pub const ADD: TypeId = TypeId(17);
pub const SUB: TypeId = TypeId(18);
pub const MUL: TypeId = TypeId(19);
pub const DIV: TypeId = TypeId(20);
pub const NEG: TypeId = TypeId(21);
/// The built-in `Task[T]` (DESIGN §14.1): the handle of a thread task, a reference type declared in
/// the prelude as an empty generic `class`, like `Coroutine`. `T` is what the task's function
/// returns (what `join()` gives back, inside a `Result`).
pub const TASK_TYPE: TypeId = TypeId(22);
/// The built-in `Channel[T]` (DESIGN §14.1): a queue between threads. `T` is the element type.
pub const CHANNEL_TYPE: TypeId = TypeId(23);
/// The built-in `Shared[T]` (DESIGN §14.1): a frozen value that every thread can read.
pub const SHARED_TYPE: TypeId = TypeId(24);
/// The built-in `Mutex[T]` (DESIGN §14.1): a value that threads change one at a time.
pub const MUTEX_TYPE: TypeId = TypeId(25);
/// The classes behind the lazy iterator adapters `map`, `filter` and `take`, written in Colibri
/// in the prelude (`__iter_map` and friends). They follow `Mutex` and are not for programs to
/// name.
pub const ITER_MAP_TYPE: TypeId = TypeId(26);
pub const ITER_FILTER_TYPE: TypeId = TypeId(27);
pub const ITER_TAKE_TYPE: TypeId = TypeId(28);
/// The classes of the later adapters (`zip`, `skip`, `chain`, `flat_map`, `take_while`,
/// `skip_while`) follow `__IterTake`; the last of them ends the range of adapter classes.
pub const ITER_LAST_TYPE: TypeId = TypeId(34);

/// Whether `id` is `Add`, `Sub`, `Mul` or `Div`: an operator interface with a right-hand type
/// (`R`), which a type may implement once for each right-hand type.
pub fn is_binary_operator(id: TypeId) -> bool {
    (ADD.0..=DIV.0).contains(&id.0)
}

/// Whether `id` is one of the five operator interfaces.
pub fn is_operator(id: TypeId) -> bool {
    (ADD.0..=NEG.0).contains(&id.0)
}

/// The prelude classes that only built-in functions create: how to make one, if it can be made.
pub fn prelude_class_maker(id: TypeId) -> Option<&'static str> {
    match id {
        COROUTINE_TYPE => Some("`go f(..)`"),
        COGROUP_TYPE => Some("`CoGroup()`"),
        SIGNAL_TYPE => Some("`Signal()`"),
        TASK_TYPE => Some("`task.run(f)`"),
        CHANNEL_TYPE => Some("`Channel[T]()`"),
        SHARED_TYPE => Some("`Shared(x)`"),
        MUTEX_TYPE => Some("`Mutex(x)`"),
        STR_BUILDER_TYPE => Some("`StrBuilder()`"),
        BYTES_BUILDER_TYPE => Some("`BytesBuilder()`"),
        BUFFER_TYPE => Some("`Buffer[T](n)`"),
        SLICE_TYPE | SLICE_MUT_TYPE => Some("a `Buffer[T]` passed where a slice is expected"),
        ATOMIC_TYPE => Some("`Atomic[T](value)`"),
        PARAM_VALUES_TYPE => Some("`ParamValues(n)`"),
        RING_TYPE => Some("`Ring[T](capacity: n)`"),
        BUFFER_SLOT_TYPE => Some("`BufferSlot[T]()`"),
        _ => None,
    }
}

/// The built-in `Buffer[T]` (real-time design §3): owned numeric memory, a reference type declared in
/// the prelude as an empty generic `class`. `T` is one of `f32 float i32 int u8`. It follows the
/// last iterator adapter class, so that no id before it moves.
pub const BUFFER_TYPE: TypeId = TypeId(35);

/// The built-in `Slice[T]` (real-time design §3.1, §3.3): read-only lent numeric memory. In the
/// Vm it is the run-time object of an owned `Buffer[T]`; the difference is the type, which the
/// checker keeps second-class (see `crate::lent`). Declared in the prelude like `Buffer`.
pub const SLICE_TYPE: TypeId = TypeId(36);

/// The built-in `SliceMut[T]`: writable lent numeric memory (the same object as a `Slice`).
pub const SLICE_MUT_TYPE: TypeId = TypeId(37);

/// Whether `id` is `Slice` or `SliceMut`: the lent types.
pub fn is_slice_type(id: TypeId) -> bool {
    id == SLICE_TYPE || id == SLICE_MUT_TYPE
}

/// Whether `id` is one of the three numeric buffer types (`Buffer`, `Slice`, `SliceMut`).
pub fn is_buffer_family(id: TypeId) -> bool {
    id == BUFFER_TYPE || is_slice_type(id)
}

/// The number that stands for the element type `elem` of a `Buffer` (the `ElemKind` of
/// `colibri-core`: 0 `f32`, 1 `float`, 2 `i32`, 3 `int`, 4 `u8`), if a buffer can hold it.
pub fn buffer_elem_code(elem: &Ty) -> Option<u8> {
    match elem {
        Ty::F32 => Some(0),
        Ty::Float => Some(1),
        Ty::Int(IntTy::I32) => Some(2),
        Ty::Int(IntTy::I64) => Some(3),
        Ty::Int(IntTy::U8) => Some(4),
        _ => None,
    }
}

/// The built-in `Atomic[T]` (real-time design 8.4): a handle on one atomic cell that threads
/// share, `T` one of `bool`, `int` and `float`. A reference type (the handle is shared by `clone`
/// and by `=`), declared in the prelude like `Buffer`.
pub const ATOMIC_TYPE: TypeId = TypeId(38);

/// The built-in `ParamValues` (real-time design 8.4): the table of parameter values, a handle on
/// an array of atomic floats that threads share.
pub const PARAM_VALUES_TYPE: TypeId = TypeId(39);

/// The built-in `Ring[T]` (real-time design 8.4): a handle on a bounded single-producer
/// single-consumer queue that threads share, `T` a `bool`, an `int`, a `float` or a class whose
/// fields are those. A reference type, declared in the prelude like `Atomic`.
pub const RING_TYPE: TypeId = TypeId(40);

/// The built-in `BufferSlot[T]` (real-time design 8.4): a handle on a buffer swap, the main side
/// publishes a whole `Buffer[T]` and the audio side latches the newest one and reads it as a
/// `Slice[T]`. `T` is a buffer element type. A reference type, declared in the prelude like `Ring`.
pub const BUFFER_SLOT_TYPE: TypeId = TypeId(41);

/// The most fields a class has to be the element of a `Ring` (two bits of the shape word each).
pub const RING_MAX_FIELDS: usize = 30;

/// The number that stands for the element type `elem` of an `Atomic` (the `KIND_*` of
/// `colibri_core::sync`: 1 `bool`, 2 `int`, 3 `float`), if an atomic can hold it.
pub fn atomic_kind_code(elem: &Ty) -> Option<u8> {
    match elem {
        Ty::Bool => Some(1),
        Ty::Int(IntTy::I64) => Some(2),
        Ty::Float => Some(3),
        _ => None,
    }
}

/// The first id a user-defined type can have.
pub const FIRST_USER_TYPE: u32 = 42;
/// The index of `ok` in the prelude `Result`.
pub const VARIANT_OK: u32 = 0;
/// The index of `err` in the prelude `Result`.
pub const VARIANT_ERR: u32 = 1;
/// The index of `none` in the prelude `Option`.
pub const VARIANT_NONE: u32 = 0;
/// The index of `some` in the prelude `Option`.
pub const VARIANT_SOME: u32 = 1;

/// Identifies a generic type parameter. Ids are unique across the whole program, so a type
/// that mentions a parameter says which declaration it belongs to and substitution is a plain
/// lookup (never a positional guess).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ParamId(pub u32);

/// An inference variable; meaningful only within the function body that created it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TyVar(pub u32);

/// Integer widths. `int` and `i64` are the same type, [`IntTy::I64`] (like `float` and `f64`);
/// integer operations carry their width so overflow traps are static (DESIGN §5.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IntTy {
    I8,
    I16,
    I32,
    I64,
    U8,
    U16,
    U32,
    U64,
}

impl IntTy {
    /// The type's name as written in source (`int` for `I64`).
    pub fn name(self) -> &'static str {
        match self {
            IntTy::I8 => "i8",
            IntTy::I16 => "i16",
            IntTy::I32 => "i32",
            IntTy::I64 => "int",
            IntTy::U8 => "u8",
            IntTy::U16 => "u16",
            IntTy::U32 => "u32",
            IntTy::U64 => "u64",
        }
    }

    /// Every integer type, narrowest signed first.
    pub const ALL: [IntTy; 8] = [
        IntTy::I8,
        IntTy::I16,
        IntTy::I32,
        IntTy::I64,
        IntTy::U8,
        IntTy::U16,
        IntTy::U32,
        IntTy::U64,
    ];

    /// The integer type a name written in source stands for (`int` and `i64` are one type).
    pub fn from_name(name: &str) -> Option<IntTy> {
        Some(match name {
            "i8" => IntTy::I8,
            "i16" => IntTy::I16,
            "i32" => IntTy::I32,
            "int" | "i64" => IntTy::I64,
            "u8" => IntTy::U8,
            "u16" => IntTy::U16,
            "u32" => IntTy::U32,
            "u64" => IntTy::U64,
            _ => return None,
        })
    }

    /// The width in bits.
    pub fn bits(self) -> u32 {
        match self {
            IntTy::I8 | IntTy::U8 => 8,
            IntTy::I16 | IntTy::U16 => 16,
            IntTy::I32 | IntTy::U32 => 32,
            IntTy::I64 | IntTy::U64 => 64,
        }
    }

    pub fn is_signed(self) -> bool {
        matches!(self, IntTy::I8 | IntTy::I16 | IntTy::I32 | IntTy::I64)
    }

    /// The smallest value of the type.
    pub fn min(self) -> i128 {
        if self.is_signed() {
            -(1i128 << (self.bits() - 1))
        } else {
            0
        }
    }

    /// The largest value of the type.
    pub fn max(self) -> i128 {
        if self.is_signed() {
            (1i128 << (self.bits() - 1)) - 1
        } else {
            (1i128 << self.bits()) - 1
        }
    }

    /// Whether `v` is a value of the type.
    pub fn fits(self, v: i128) -> bool {
        (self.min()..=self.max()).contains(&v)
    }
}

/// A Colibri type.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Ty {
    Int(IntTy),
    /// `float` (`f64`).
    Float,
    /// `f32`; widens to `float` implicitly (DESIGN §5.1).
    F32,
    Bool,
    Char,
    Str,
    /// `Bytes`: an immutable string of bytes (DESIGN §5.1), a value like `str`.
    Bytes,
    /// `()`
    Unit,
    /// The type of `return`, `break` and `continue`; converts to every type.
    Never,
    Tuple(Vec<Ty>),
    /// A struct, enum or class with its type arguments.
    Adt(TypeId, Vec<Ty>),
    List(Box<Ty>),
    Map(Box<Ty>, Box<Ty>),
    Set(Box<Ty>),
    Option(Box<Ty>),
    Fn(Vec<Ty>, Box<Ty>),
    /// `ptr[T]`: a raw C pointer to a `T` (DESIGN §15.3). Safe code can pass, store and compare
    /// it; reading, writing and arithmetic need `unsafe`.
    Ptr(Box<Ty>),
    /// `Range[T]`: a closed or half-open range of integers, `a..b` or `a..=b` (DESIGN §5.2).
    Range(Box<Ty>),
    /// An interface used as a type: a dynamically dispatched value (DESIGN §9.2), with the
    /// interface's type arguments.
    Dyn(TypeId, Vec<Ty>),
    /// A type parameter, opaque inside the generic declaration that owns it; the name is for
    /// messages.
    Param(ParamId, Rc<str>),
    /// An inference variable, resolved through the function's [`crate::infer::InferCtx`].
    Infer(TyVar),
    /// A type that already caused a diagnostic; it unifies with everything so one mistake
    /// reports once.
    Error,
}

/// How many parts (names, type arguments, tuple elements) a type that checking builds may
/// have. Types are trees whose size is not bounded by the source (an alias or an expression
/// can double it), so checking bounds them; no type that a program writes by hand comes near
/// this.
pub(crate) const MAX_TYPE_PARTS: usize = 4096;

/// How many local variables a function (or closure) may have, how many elements a list
/// literal, and how many parts a string with `{..}` holes: the bytecode VM numbers the
/// registers of a frame with 16 bits, and a variable, an element or a part each takes one. This
/// bound is an early, readable error for the plain cases; it does not promise that a function
/// fits (the temporaries of the expressions around the counted things need registers too, and
/// the bounds add up), so the VM still reports a function that needs more than it can number,
/// as a panic that names the function.
pub const MAX_REGISTERS: usize = 60_000;

impl Ty {
    /// `int`, the default integer type.
    pub const INT: Ty = Ty::Int(IntTy::I64);

    pub fn is_error(&self) -> bool {
        matches!(self, Ty::Error)
    }

    /// The numeric type a primitive type name stands for: `int`, `i8`..`u64`, `float`, `f32`.
    pub fn numeric_by_name(name: &str) -> Option<Ty> {
        match name {
            "float" | "f64" => Some(Ty::Float),
            "f32" => Some(Ty::F32),
            _ => IntTy::from_name(name).map(Ty::Int),
        }
    }

    /// Whether the type is an integer or a float type.
    pub fn is_number(&self) -> bool {
        matches!(self, Ty::Int(_) | Ty::Float | Ty::F32)
    }
}

impl Ty {
    /// Replaces type parameters by the types `map` gives them.
    pub fn subst(&self, map: &[(ParamId, Ty)]) -> Ty {
        if map.is_empty() {
            return self.clone();
        }
        let go = |t: &Ty| t.subst(map);
        match self {
            Ty::Param(p, _) => map
                .iter()
                .find(|(q, _)| q == p)
                .map_or_else(|| self.clone(), |(_, t)| t.clone()),
            Ty::Tuple(ts) => Ty::Tuple(ts.iter().map(go).collect()),
            Ty::Adt(id, ts) => Ty::Adt(*id, ts.iter().map(go).collect()),
            Ty::Dyn(id, ts) => Ty::Dyn(*id, ts.iter().map(go).collect()),
            Ty::List(t) => Ty::List(Box::new(go(t))),
            Ty::Set(t) => Ty::Set(Box::new(go(t))),
            Ty::Option(t) => Ty::Option(Box::new(go(t))),
            Ty::Range(t) => Ty::Range(Box::new(go(t))),
            Ty::Ptr(t) => Ty::Ptr(Box::new(go(t))),
            Ty::Map(k, v) => Ty::Map(Box::new(go(k)), Box::new(go(v))),
            Ty::Fn(ps, r) => Ty::Fn(ps.iter().map(go).collect(), Box::new(go(r))),
            _ => self.clone(),
        }
    }

    /// How many parts (names, type arguments, tuple elements) the type has, counted up to
    /// `cap`: a type parameter listed in `params` counts as the parts of the type it stands
    /// for, so this is the size of [`Ty::subst`] without building it.
    pub(crate) fn parts_up_to(&self, params: &[(ParamId, usize)], cap: usize) -> usize {
        let mut count = 0usize;
        let mut stack = vec![self];
        while let Some(t) = stack.pop() {
            if count >= cap {
                return cap;
            }
            match t {
                Ty::Param(p, _) => {
                    count += params.iter().find(|(q, _)| q == p).map_or(1, |&(_, n)| n);
                }
                Ty::Tuple(ts) | Ty::Adt(_, ts) | Ty::Dyn(_, ts) => {
                    count += 1;
                    stack.extend(ts);
                }
                Ty::List(x) | Ty::Set(x) | Ty::Option(x) | Ty::Range(x) | Ty::Ptr(x) => {
                    count += 1;
                    stack.push(x);
                }
                Ty::Map(k, v) => {
                    count += 1;
                    stack.extend([&**k, &**v]);
                }
                Ty::Fn(ps, r) => {
                    count += 1;
                    stack.extend(ps);
                    stack.push(r);
                }
                _ => count += 1,
            }
        }
        count.min(cap)
    }

    /// Whether the type mentions a type parameter.
    pub fn has_param(&self) -> bool {
        match self {
            Ty::Param(..) => true,
            Ty::Tuple(ts) | Ty::Adt(_, ts) | Ty::Dyn(_, ts) => ts.iter().any(Ty::has_param),
            Ty::List(t) | Ty::Set(t) | Ty::Option(t) | Ty::Range(t) | Ty::Ptr(t) => t.has_param(),
            Ty::Map(a, b) => a.has_param() || b.has_param(),
            Ty::Fn(ps, r) => ps.iter().any(Ty::has_param) || r.has_param(),
            _ => false,
        }
    }

    /// The type as written in source, with user-defined types shown by name. (`Display` has no
    /// access to the program's types and shows them as `type#N`.)
    pub fn render(&self, types: &[TypeDef]) -> String {
        Shown { ty: self, types }.to_string()
    }
}

/// The `T` of `Result[T, Error]`'s arguments, when the error type is the built-in `Error`.
fn default_error(args: &[Ty]) -> Option<&Ty> {
    match args {
        [ok, Ty::Adt(e, a)] if *e == ERROR_TYPE && a.is_empty() => Some(ok),
        _ => None,
    }
}

/// A type together with the names of the user-defined types it may mention.
struct Shown<'a> {
    ty: &'a Ty,
    types: &'a [TypeDef],
}

impl fmt::Display for Ty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Shown {
            ty: self,
            types: &[],
        }
        .fmt(f)
    }
}

impl fmt::Display for Shown<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let types = self.types;
        fn shown<'a>(ty: &'a Ty, types: &'a [TypeDef]) -> Shown<'a> {
            Shown { ty, types }
        }
        let list = |f: &mut fmt::Formatter<'_>, tys: &[Ty]| -> fmt::Result {
            for (i, ty) in tys.iter().enumerate() {
                if i > 0 {
                    f.write_str(", ")?;
                }
                write!(f, "{}", shown(ty, types))?;
            }
            Ok(())
        };
        match self.ty {
            Ty::Int(i) => f.write_str(i.name()),
            Ty::Float => f.write_str("float"),
            Ty::F32 => f.write_str("f32"),
            Ty::Bool => f.write_str("bool"),
            Ty::Char => f.write_str("char"),
            Ty::Str => f.write_str("str"),
            Ty::Bytes => f.write_str("Bytes"),
            Ty::Unit => f.write_str("()"),
            Ty::Never => f.write_str("!"),
            Ty::Tuple(tys) => {
                f.write_str("(")?;
                list(f, tys)?;
                if tys.len() == 1 {
                    f.write_str(",")?;
                }
                f.write_str(")")
            }
            // `Result[T, Error]` is written `Result[T]`.
            Ty::Adt(id, args) if *id == RESULT_TYPE && default_error(args).is_some() => {
                let ok = default_error(args).unwrap_or(&Ty::Error);
                write!(f, "Result[{}]", shown(ok, types))
            }
            Ty::Adt(id, args) | Ty::Dyn(id, args) => {
                match types.get(id.0 as usize) {
                    Some(def) => f.write_str(&def.display_name())?,
                    None => write!(f, "type#{}", id.0)?,
                }
                if !args.is_empty() {
                    f.write_str("[")?;
                    list(f, args)?;
                    f.write_str("]")?;
                }
                Ok(())
            }
            Ty::List(t) => write!(f, "List[{}]", shown(t, types)),
            Ty::Map(k, v) => write!(f, "Map[{}, {}]", shown(k, types), shown(v, types)),
            Ty::Set(t) => write!(f, "Set[{}]", shown(t, types)),
            Ty::Option(t) => write!(f, "{}?", shown(t, types)),
            Ty::Range(t) => write!(f, "Range[{}]", shown(t, types)),
            Ty::Ptr(t) => write!(f, "ptr[{}]", shown(t, types)),
            Ty::Fn(params, ret) => {
                f.write_str("fn(")?;
                list(f, params)?;
                f.write_str(")")?;
                if **ret != Ty::Unit {
                    write!(f, " -> {}", shown(ret, types))?;
                }
                Ok(())
            }
            Ty::Param(_, name) => f.write_str(name),
            Ty::Infer(_) => f.write_str("_"),
            Ty::Error => f.write_str("{error}"),
        }
    }
}

/// A function's signature as the host sees it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FnSig {
    pub params: Vec<Ty>,
    pub ret: Ty,
}

impl FnSig {
    /// The signature as written in source, with user-defined types shown by name.
    pub fn render(&self, types: &[TypeDef]) -> String {
        Ty::Fn(self.params.clone(), Box::new(self.ret.clone())).render(types)
    }
}

impl fmt::Display for FnSig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}",
            Ty::Fn(self.params.clone(), Box::new(self.ret.clone()))
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_follows_source_syntax() {
        assert_eq!(Ty::INT.to_string(), "int");
        assert_eq!(Ty::Unit.to_string(), "()");
        assert_eq!(Ty::Tuple(vec![Ty::Int(IntTy::I64)]).to_string(), "(int,)");
        assert_eq!(
            Ty::Tuple(vec![Ty::Float, Ty::Str]).to_string(),
            "(float, str)"
        );
        assert_eq!(Ty::Option(Box::new(Ty::Bool)).to_string(), "bool?");
        assert_eq!(
            Ty::Map(Box::new(Ty::Str), Box::new(Ty::List(Box::new(Ty::INT)))).to_string(),
            "Map[str, List[int]]"
        );
        let sig = FnSig {
            params: vec![Ty::INT, Ty::INT],
            ret: Ty::INT,
        };
        assert_eq!(sig.to_string(), "fn(int, int) -> int");
        let unit = FnSig {
            params: vec![],
            ret: Ty::Unit,
        };
        assert_eq!(unit.to_string(), "fn()");
    }
}
