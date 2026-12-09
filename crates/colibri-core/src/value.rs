//! Runtime values (ARCHITECTURE §3).
//!
//! Closures and host handles are variants of this enum, like the scalars. Strings, structs, tuples and enums
//! are reference counted, so copying a value is a pointer bump; a write goes through `Rc::make_mut`, which copies only
//! when the value is shared. That is exact value semantics (DESIGN §7.1), not an accidental
//! copy. Lists, maps, sets and class objects are reference types (DESIGN §5.3, §7.2): copying
//! the value shares the object, and equality of the `Rc` is identity.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

pub use smallvec::{Array, SmallVec};

use colibri_check::hir::FnId;
use colibri_check::types::TypeId;

pub use crate::closure::{CellObj, ClosureObj};
pub use crate::heap::{ClassObj, ListObj, MapObj, SetObj};
pub use crate::hostheap::HostRef;
pub use crate::iter::IterObj;

/// A Colibri value.
///
/// `repr(u8)`: the layout is a `u8` tag at offset 0 and then the variant's fields laid out as
/// `repr(C)` (RFC 2195), so `Int(i64)` and `Float(f64)` keep their payload at offset 8 and
/// `Bool(bool)` at offset 1. The native leaf loops (`colibri-vm`, `native/leaf_lower.rs`) read
/// and write those three variants by offset, and verify the layout once at start (`probe`).
#[derive(Clone, Debug)]
#[repr(u8)]
pub enum Value {
    Unit,
    Bool(bool),
    /// Every integer type but `u64` (`int` is 64-bit; narrower types are range-checked on
    /// operations by the width the operator carries).
    Int(i64),
    /// A `u64` (every value of that type, so `Show`, comparison and hashing need no static
    /// type; the other unsigned widths fit `Int`). ARCHITECTURE §6.
    U64(u64),
    /// A raw C pointer (`ptr[T]`, DESIGN §15.3): an address. A `ptr[T]` is never NULL; a
    /// nullable pointer is `ptr[T]?` and NULL is its `none`.
    Ptr(usize),
    Float(f64),
    /// An `f32`, rounded to single precision after every operation.
    F32(f32),
    Char(char),
    Str(Rc<str>),
    /// A `Bytes`: immutable, one byte per byte.
    Bytes(Rc<[u8]>),
    /// The buffer of a `BytesBuilder`: the field of its object, never visible to Colibri code.
    ByteBuf(Rc<RefCell<Vec<u8>>>),
    Struct(Rc<StructVal>),
    Tuple(Rc<TupleVal>),
    /// Enums are immutable (a payload is not a place), so sharing is unobservable.
    Enum(Rc<EnumVal>),
    List(Rc<ListObj>),
    Map(Rc<MapObj>),
    Set(Rc<SetObj>),
    /// A class object (reference type).
    Obj(Rc<ClassObj>),
    /// `some(obj)` of an `Option` whose payload is a class object, without the box a general
    /// `some(..)` has: the object itself, tagged. It means exactly what the boxed
    /// `Enum { OPTION, SOME, [Obj(obj)] }` means, which every consumer still accepts too
    /// ([`Value::unsugar`] turns one into the other). Only the bytecode VM makes these.
    SomeObj(Rc<ClassObj>),
    /// An object of the embedding program, held through the host heap (EMBEDDING §3). Equal
    /// when it names the same slot and generation.
    Host(Rc<HostRef>),
    /// The content of a `weak` class field; an empty `Weak` stands for a cleared reference.
    Weak(Weak<ClassObj>),
    /// An interface value: a value boxed with the implementation that dispatches its methods
    /// (DESIGN §9.2). A struct inside is copied lazily like any struct; a class is shared.
    Dyn(Rc<DynVal>),
    /// A function used as a value; the name is for `Show` (`<fn add>`).
    Fn(FnId, Rc<str>),
    /// A closure (DESIGN §6.2).
    Closure(Rc<ClosureObj>),
    /// The storage of a captured variable (never visible to Colibri code): a local whose
    /// storage is `Cell` holds one in its frame slot.
    Cell(Rc<CellObj>),
    /// `a..b` or `a..=b`.
    Range(Rc<RangeVal>),
    /// An iterator object of a built-in collection, string or range; it implements `Iter[T]`
    /// for the program (reference semantics).
    Iter(Rc<IterObj>),
}

// A value is a tag and at most 16 bytes of payload (`Str(Rc<str>)` is a fat pointer, `Fn(FnId, Rc<str>)`
// a name and an id): 24 bytes. Nothing is stored inline beyond a scalar, so a struct such as a
// vector is a reference to its fields like any other.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Value>() == 24);
// Pointers are half as wide on wasm32, so a value is smaller there; it must never be larger.
#[cfg(not(target_pointer_width = "64"))]
const _: () = assert!(std::mem::size_of::<Value>() <= 24);
// `repr(u8)` must not cost the `Option` its niche (it is in the tag).
const _: () = assert!(std::mem::size_of::<Option<Value>>() == std::mem::size_of::<Value>());

/// The ends of a range value (`Range[int]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RangeVal {
    pub start: i64,
    pub end: i64,
    pub inclusive: bool,
}

impl RangeVal {
    /// How many integers the range holds, saturating at `u64::MAX` (the full
    /// inclusive `i64` range holds 2^64).
    #[inline]
    pub fn len(&self) -> u64 {
        let span = i128::from(self.end) - i128::from(self.start) + i128::from(self.inclusive);
        u64::try_from(span.max(0)).unwrap_or(u64::MAX)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn contains(&self, x: i64) -> bool {
        x >= self.start && (x < self.end || (self.inclusive && x == self.end))
    }
}

/// The contents of an interface value.
#[derive(Clone, Debug, PartialEq)]
pub struct DynVal {
    /// The implementation (an index into the program's `impls`).
    pub impl_id: u32,
    pub val: Value,
}

impl PartialEq for Value {
    /// Scalars, strings, structs, tuples and enums by content; reference types and weak
    /// references by identity. (Colibri's own `==` is `crate::compare::values_equal`.)
    fn eq(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::Unit, Value::Unit) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::U64(a), Value::U64(b)) => a == b,
            (Value::Ptr(a), Value::Ptr(b)) => a == b,
            (Value::Float(a), Value::Float(b)) => a == b,
            (Value::F32(a), Value::F32(b)) => a == b,
            (Value::Char(a), Value::Char(b)) => a == b,
            (Value::Str(a), Value::Str(b)) => a == b,
            (Value::Bytes(a), Value::Bytes(b)) => a == b,
            (Value::ByteBuf(a), Value::ByteBuf(b)) => Rc::ptr_eq(a, b),
            (Value::Struct(a), Value::Struct(b)) => a == b,
            (Value::Tuple(a), Value::Tuple(b)) => a == b,
            (Value::Enum(a), Value::Enum(b)) => a == b,
            (Value::List(a), Value::List(b)) => Rc::ptr_eq(a, b),
            (Value::Map(a), Value::Map(b)) => Rc::ptr_eq(a, b),
            (Value::Set(a), Value::Set(b)) => Rc::ptr_eq(a, b),
            (Value::Obj(a), Value::Obj(b)) => Rc::ptr_eq(a, b),
            (Value::SomeObj(a), Value::SomeObj(b)) => Rc::ptr_eq(a, b),
            (Value::SomeObj(_), Value::Enum(_)) | (Value::Enum(_), Value::SomeObj(_)) => {
                *self.unsugar() == *other.unsugar()
            }
            (Value::Host(a), Value::Host(b)) => a.index == b.index && a.generation == b.generation,
            (Value::Weak(a), Value::Weak(b)) => Weak::ptr_eq(a, b),
            (Value::Dyn(a), Value::Dyn(b)) => a == b,
            (Value::Fn(a, _), Value::Fn(b, _)) => a == b,
            (Value::Closure(a), Value::Closure(b)) => Rc::ptr_eq(a, b),
            (Value::Cell(a), Value::Cell(b)) => Rc::ptr_eq(a, b),
            (Value::Range(a), Value::Range(b)) => a == b,
            (Value::Iter(a), Value::Iter(b)) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }
}

// Small values keep their fields inline, so a struct, an enum value or an object is one
// allocation. The inline sizes are per kind (chosen by measurement, see the step 3
// notes): an `Option`/`Result` payload is one value, structs and objects are mostly small.
/// The fields of a struct.
pub type StructFields = SmallVec<StructInline>;
/// The payload of an enum value.
pub type Payload = SmallVec<PayloadInline>;
/// The fields of a class object.
pub type ObjFields = SmallVec<ObjInline>;
/// The inline storage of each kind.
pub type StructInline = [Value; 4];
pub type PayloadInline = [Value; 1];
pub type ObjInline = [Value; 2];

/// A payload of one value, built inline.
#[inline]
pub fn one(v: Value) -> Payload {
    let mut payload = Payload::new();
    payload.push(v);
    payload
}

/// A small vector of exactly the length of `iter`: no slack is kept for a value that lives
/// as long as its owner.
#[inline]
pub fn exact<A: smallvec::Array<Item = Value>>(
    iter: impl ExactSizeIterator<Item = Value>,
) -> SmallVec<A> {
    let mut out = SmallVec::with_capacity(iter.len());
    out.extend(iter);
    out
}

/// A struct value: its type and its fields in declaration order.
#[derive(Debug, PartialEq)]
pub struct StructVal {
    pub ty: TypeId,
    pub fields: StructFields,
}

impl Clone for StructVal {
    /// The fields are copied with the scalars inline (`Value::dup`): a struct of floats is
    /// the commonest copy-on-write there is.
    #[inline]
    fn clone(&self) -> Self {
        let mut fields = StructFields::with_capacity(self.fields.len());
        for f in &self.fields {
            fields.push(f.dup());
        }
        StructVal {
            ty: self.ty,
            fields,
        }
    }
}

/// An enum value: its type, which variant, and the variant's payload.
#[derive(Clone, Debug, PartialEq)]
pub struct EnumVal {
    pub ty: TypeId,
    pub variant: u32,
    pub payload: Payload,
}

/// The elements of a tuple value.
#[derive(Debug, PartialEq)]
pub struct TupleVal(pub Box<[Value]>);

impl Clone for TupleVal {
    #[inline]
    fn clone(&self) -> Self {
        let mut items = Vec::with_capacity(self.0.len());
        for v in &self.0 {
            items.push(v.dup());
        }
        TupleVal(items.into_boxed_slice())
    }
}

impl std::ops::Deref for TupleVal {
    type Target = [Value];

    #[inline]
    fn deref(&self) -> &[Value] {
        &self.0
    }
}

impl std::ops::DerefMut for TupleVal {
    #[inline]
    fn deref_mut(&mut self) -> &mut [Value] {
        &mut self.0
    }
}

impl Value {
    /// Whether the value is a plain scalar: no reference count, nothing to drop.
    #[inline(always)]
    pub fn is_plain(&self) -> bool {
        matches!(
            self,
            Value::Unit
                | Value::Bool(_)
                | Value::Int(_)
                | Value::U64(_)
                | Value::Ptr(_)
                | Value::Float(_)
                | Value::F32(_)
                | Value::Char(_)
        )
    }

    /// `clone`, with every plain scalar (no reference count, nothing to drop) copied inline: a
    /// register copy of an integer or a float is the commonest clone there is, and the derived
    /// one is a call that dispatches on the variant.
    #[inline(always)]
    pub fn dup(&self) -> Value {
        match self {
            Value::Int(i) => Value::Int(*i),
            Value::Float(f) => Value::Float(*f),
            Value::Bool(b) => Value::Bool(*b),
            Value::Unit => Value::Unit,
            Value::U64(n) => Value::U64(*n),
            Value::Ptr(p) => Value::Ptr(*p),
            Value::F32(f) => Value::F32(*f),
            Value::Char(c) => Value::Char(*c),
            other => other.clone(),
        }
    }
    #[inline]
    pub fn str(s: &str) -> Value {
        Value::Str(Rc::from(s))
    }

    #[inline]
    pub fn bytes(b: &[u8]) -> Value {
        Value::Bytes(Rc::from(b))
    }

    #[inline]
    pub fn range(start: i64, end: i64, inclusive: bool) -> Value {
        Value::Range(Rc::new(RangeVal {
            start,
            end,
            inclusive,
        }))
    }

    #[inline]
    pub fn tuple(items: Vec<Value>) -> Value {
        Value::Tuple(Rc::new(TupleVal(items.into_boxed_slice())))
    }

    #[inline]
    pub fn strukt(ty: TypeId, fields: impl Into<StructFields>) -> Value {
        let mut fields = fields.into();
        fields.shrink_to_fit();
        Value::Struct(Rc::new(StructVal { ty, fields }))
    }

    #[inline]
    pub fn variant(ty: TypeId, variant: u32, payload: impl Into<Payload>) -> Value {
        let mut payload = payload.into();
        payload.shrink_to_fit();
        Value::Enum(Rc::new(EnumVal {
            ty,
            variant,
            payload,
        }))
    }

    /// [`Value::variant`] for a payload already of exactly its length (no capacity to give back).
    #[inline]
    pub fn variant_exact(ty: TypeId, variant: u32, payload: Payload) -> Value {
        Value::Enum(Rc::new(EnumVal {
            ty,
            variant,
            payload,
        }))
    }

    #[inline]
    pub fn list(items: Vec<Value>) -> Value {
        Value::List(ListObj::new(items))
    }

    /// The value with `SomeObj` spelled as the boxed enum it stands for; any other value as it is.
    /// For the walkers (`show`, comparison, hashing, cloning, conversion) that read an `Option`
    /// through its enum shape.
    #[inline]
    pub fn unsugar(&self) -> std::borrow::Cow<'_, Value> {
        match self {
            Value::SomeObj(rc) => {
                std::borrow::Cow::Owned(Value::option(Some(Value::Obj(Rc::clone(rc)))))
            }
            other => std::borrow::Cow::Borrowed(other),
        }
    }

    /// The prelude `Option`: `none`, or `some(v)`.
    #[inline]
    pub fn option(inner: Option<Value>) -> Value {
        use colibri_check::types::{OPTION_TYPE, VARIANT_NONE, VARIANT_SOME};
        match inner {
            Some(v) => Value::variant(OPTION_TYPE, VARIANT_SOME, one(v)),
            None => Value::variant(OPTION_TYPE, VARIANT_NONE, Payload::new()),
        }
    }

    /// Whether the value owns other values.
    fn is_composite(&self) -> bool {
        matches!(
            self,
            Value::Struct(_) | Value::Tuple(_) | Value::Enum(_) | Value::Dyn(_)
        )
    }
}

/// The value of a variable slot, looking through a cell.
#[inline]
pub fn unwrap_cell_ref(v: &Value) -> Value {
    match v {
        Value::Cell(c) => c.get(),
        other => other.clone(),
    }
}

/// The value a cell holds, for a variable that is handed back to its owner.
#[inline]
pub fn unwrap_cell(v: Value) -> Value {
    match v {
        Value::Cell(c) if Rc::strong_count(&c) == 1 => c.take(),
        Value::Cell(c) => c.get(),
        other => other,
    }
}

// ---- dropping deeply nested values ----
//
// A list built as `Cons(1, Cons(2, ...))` a million deep would overflow the Rust stack if its
// destructor recursed once per node. Past a modest depth, destruction switches to an explicit
// worklist.

/// How many nested destructors may run recursively before switching to the worklist.
const MAX_DROP_DEPTH: u32 = 256;

thread_local! {
    static DROP_DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// Destroys the children of a struct or enum that is being dropped.
#[inline]
fn drop_children<A: smallvec::Array<Item = Value>>(children: &mut SmallVec<A>) {
    if !children.iter().any(Value::is_composite) {
        return;
    }
    drop_deep(std::mem::take(children));
}

/// The part of [`drop_children`] (and `TupleVal` / `DynVal` drops) for children that own
/// composites.
#[cold]
fn drop_deep<I: IntoIterator<Item = Value>>(children: I) {
    let depth = DROP_DEPTH.with(Cell::get);
    if depth < MAX_DROP_DEPTH {
        DROP_DEPTH.with(|d| d.set(depth + 1));
        drop(children);
        DROP_DEPTH.with(|d| d.set(depth));
        return;
    }
    let mut work: Vec<Value> = children.into_iter().collect();
    while let Some(value) = work.pop() {
        dismantle(value, &mut work);
    }
}

/// Moves the children of `value` onto `work` when it is the last owner, then drops the (now
/// shallow) value.
fn dismantle(mut value: Value, work: &mut Vec<Value>) {
    let mut take = |items: &mut [Value]| {
        work.extend(
            items
                .iter_mut()
                .filter(|v| v.is_composite())
                .map(|v| std::mem::replace(v, Value::Unit)),
        );
    };
    match &mut value {
        Value::Struct(rc) => {
            if let Some(s) = Rc::get_mut(rc) {
                take(&mut s.fields);
            }
        }
        Value::Enum(rc) => {
            if let Some(e) = Rc::get_mut(rc) {
                take(&mut e.payload);
            }
        }
        Value::Tuple(rc) => {
            if let Some(items) = Rc::get_mut(rc) {
                take(items);
            }
        }
        Value::Dyn(rc) => {
            if let Some(d) = Rc::get_mut(rc)
                && d.val.is_composite()
            {
                work.push(std::mem::replace(&mut d.val, Value::Unit));
            }
        }
        _ => {}
    }
}

impl Drop for StructVal {
    fn drop(&mut self) {
        drop_children(&mut self.fields);
    }
}

impl Drop for EnumVal {
    fn drop(&mut self) {
        drop_children(&mut self.payload);
    }
}

impl Drop for TupleVal {
    fn drop(&mut self) {
        if self.0.iter().any(Value::is_composite) {
            drop_deep(Vec::from(std::mem::take(&mut self.0)));
        }
    }
}

impl Drop for DynVal {
    fn drop(&mut self) {
        if self.val.is_composite() {
            drop_deep(Some(std::mem::replace(&mut self.val, Value::Unit)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chain a million values deep, built and dropped without recursing a million times.
    #[test]
    fn dropping_a_very_deep_value_does_not_overflow_the_stack() {
        let mut list = Value::variant(TypeId(0), 0, Vec::new());
        for i in 0..1_000_000 {
            list = Value::variant(TypeId(0), 1, vec![Value::Int(i), list]);
        }
        drop(list);
    }

    #[test]
    fn nested_tuples_and_structs_drop_too() {
        let mut v = Value::Unit;
        for _ in 0..200_000 {
            v = Value::tuple(vec![Value::strukt(TypeId(0), vec![v])]);
        }
        drop(v);
    }

    #[test]
    fn dropping_a_very_deep_tuple_chain_does_not_overflow_the_stack() {
        let mut v = Value::Unit;
        for _ in 0..20_000 {
            v = Value::tuple(vec![v]);
        }
        drop(v);
    }

    #[test]
    fn dropping_a_very_deep_dyn_chain_does_not_overflow_the_stack() {
        let mut v = Value::Unit;
        for i in 0..20_000 {
            v = Value::Dyn(Rc::new(DynVal { impl_id: i, val: v }));
        }
        drop(v);
    }

    #[test]
    fn a_shared_value_survives_the_drop_of_one_owner() {
        let inner = Value::strukt(TypeId(0), vec![Value::Int(1)]);
        let outer = Value::tuple(vec![inner.clone(), inner.clone()]);
        drop(outer);
        assert!(matches!(inner, Value::Struct(_)));
    }

    #[test]
    fn make_mut_on_a_shared_struct_copies_it_once() {
        let inner = Value::str("kept");
        let a = Value::strukt(TypeId(0), vec![Value::Int(1), inner.clone()]);
        let Value::Struct(mut one) = a.clone() else {
            unreachable!()
        };
        let Value::Struct(shared) = &a else {
            unreachable!()
        };
        let Value::Str(text) = &inner else {
            unreachable!()
        };
        // `inner`, and the field of `a`.
        assert_eq!(Rc::strong_count(text), 2);
        Rc::make_mut(&mut one).fields[0] = Value::Int(2);
        // The copy holds the string too (one more reference); the original is untouched.
        assert_eq!(Rc::strong_count(text), 3);
        assert_eq!(Rc::strong_count(shared), 1);
        assert_eq!(shared.fields[0], Value::Int(1));
        assert_eq!(one.fields[0], Value::Int(2));
        // Now unshared: a second write does not copy again.
        Rc::make_mut(&mut one).fields[0] = Value::Int(3);
        assert_eq!(Rc::strong_count(text), 3);
    }
}
