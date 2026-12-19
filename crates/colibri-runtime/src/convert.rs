//! Moving values between Rust and Colibri (EMBEDDING §0 A, §6).
//!
//! [`IntoColibri`] builds a Colibri value from a Rust one, [`FromColibri`] reads one by
//! reference (the interpreter stays the owner of heap objects, so they die through its
//! `release`, where `Drop` hooks run). Both take a [`Cx`] because a host type needs the
//! interpreter's type table, and both describe their Colibri type to a [`TypeRegistry`], which
//! is how a function signature becomes interface text and how `get_fn` checks a Rust signature
//! against a script's.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Display;
use std::hash::Hash;

use colibri_check::types::{TypeId, VARIANT_NONE, VARIANT_OK, VARIANT_SOME};
use colibri_core::value::Value as Inner;

use crate::ctx::Cx;
use crate::error::Error;
use crate::types::{TypeDesc, TypeRegistry};

/// A Colibri value in flight between Rust and a script. Opaque: convert with
/// [`IntoColibri`] and [`FromColibri`]; implementations for host types take it apart with
/// [`Value::field`] and [`Value::variant_index`] and build one with [`Cx::new_struct`].
#[derive(Clone)]
// `Value::slice_of` depends on this: it reads a slice of the engine's values as a slice of these.
#[repr(transparent)]
pub struct Value(pub(crate) Inner);

impl Value {
    /// The values of the engine as the host sees them, without copying.
    #[allow(unsafe_code)] // the one `unsafe` block, the layout cast below
    pub(crate) fn slice_of(inner: &[Inner]) -> &[Value] {
        // SAFETY: `Value` is `repr(transparent)` over `Inner`, so a slice of one has the layout
        // of a slice of the other, with the same alignment and length; the result borrows
        // `inner`, so it lives no longer, and `Value` has no invariant that `Inner` lacks.
        unsafe { &*(std::ptr::from_ref(inner) as *const [Value]) }
    }
}

/// Prints the same for an optional object whichever engine made it (the VM keeps one without its
/// `Option` box; this shows the box).
impl std::fmt::Debug for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Value").field(&*self.0.unsugar()).finish()
    }
}

impl Value {
    /// The `i`th field of a struct value.
    pub fn field(&self, i: usize) -> Option<Value> {
        match &self.0 {
            Inner::Struct(s) => s.fields.get(i).cloned().map(Value),
            _ => None,
        }
    }

    /// The index of the variant of an enum value.
    pub fn variant_index(&self) -> Option<u32> {
        match &*self.0.unsugar() {
            Inner::Enum(e) => Some(e.variant),
            _ => None,
        }
    }

    /// The `i`th payload field of an enum value.
    pub fn variant_field(&self, i: usize) -> Option<Value> {
        match &*self.0.unsugar() {
            Inner::Enum(e) => e.payload.get(i).cloned().map(Value),
            _ => None,
        }
    }

    /// The number of payload fields on an enum value.
    pub fn variant_payload_len(&self) -> Option<usize> {
        match &*self.0.unsugar() {
            Inner::Enum(e) => Some(e.payload.len()),
            _ => None,
        }
    }

    /// Enters one level of `FromColibri` recursion, failing cleanly when the depth limit is
    /// exceeded (used by `#[colibri::export(value)]` generated implementations).
    #[doc(hidden)]
    pub fn enter_convert_depth() -> Result<impl Drop, Error> {
        enter_convert_depth()
    }
}

/// What a [`Value`] holds, one level deep: the shape a host function that works on any type
/// (a serializer, `json.encode`) looks at. Collections and fields come out as values again.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum ValueKind {
    Unit,
    Bool(bool),
    /// Every integer type but `u64`.
    Int(i64),
    U64(u64),
    Float(f64),
    F32(f32),
    Char(char),
    Str(String),
    /// A `Bytes` value.
    Bytes(Vec<u8>),
    /// A `struct` value: its type and its fields in declaration order.
    Struct {
        ty: TypeId,
        fields: Vec<Value>,
    },
    Tuple(Vec<Value>),
    /// An enum value (`Option` and `Result` included): its type, the index of the variant and
    /// its payload.
    Enum {
        ty: TypeId,
        variant: u32,
        payload: Vec<Value>,
    },
    List(Vec<Value>),
    /// The entries in insertion order.
    Map(Vec<(Value, Value)>),
    Set(Vec<Value>),
    /// A class object, a function, a host object or anything else that has no plain data.
    Other,
}

impl Value {
    pub fn unit() -> Value {
        Value(Inner::Unit)
    }

    pub fn bool(v: bool) -> Value {
        Value(Inner::Bool(v))
    }

    /// An `int`, or a value of any integer type other than `u64` that fits an `i64`.
    pub fn int(v: i64) -> Value {
        Value(Inner::Int(v))
    }

    pub fn u64(v: u64) -> Value {
        Value(Inner::U64(v))
    }

    pub fn float(v: f64) -> Value {
        Value(Inner::Float(v))
    }

    pub fn f32(v: f32) -> Value {
        Value(Inner::F32(v))
    }

    pub fn char(v: char) -> Value {
        Value(Inner::Char(v))
    }

    pub fn str(v: &str) -> Value {
        Value(Inner::str(v))
    }

    /// A `Bytes` with these bytes.
    pub fn bytes(v: &[u8]) -> Value {
        Value(Inner::bytes(v))
    }

    pub fn list(items: Vec<Value>) -> Value {
        Value(Inner::list(items.into_iter().map(|v| v.0).collect()))
    }

    /// A `Map` with these entries in order (a repeated key keeps the last value).
    pub fn map(entries: Vec<(Value, Value)>) -> Value {
        Value(colibri_core::host::map_value(
            entries.into_iter().map(|(k, v)| (k.0, v.0)).collect(),
        ))
    }

    pub fn tuple(items: Vec<Value>) -> Value {
        Value(Inner::tuple(items.into_iter().map(|v| v.0).collect()))
    }

    /// `some(v)` or `none`.
    pub fn option(inner: Option<Value>) -> Value {
        Value(Inner::option(inner.map(|v| v.0)))
    }

    /// A struct of type `ty` with its fields in declaration order (see [`Ctx::type_defs`]).
    pub fn new_struct(ty: TypeId, fields: Vec<Value>) -> Value {
        Value(Inner::strukt(
            ty,
            colibri_core::value::exact(fields.into_iter().map(|v| v.0)),
        ))
    }

    /// A value of the enum `ty`: its `variant`th variant with a payload.
    pub fn new_enum(ty: TypeId, variant: u32, payload: Vec<Value>) -> Value {
        Value(Inner::variant(
            ty,
            variant,
            colibri_core::value::exact(payload.into_iter().map(|v| v.0)),
        ))
    }

    /// `ok(v)` of `Result[T]`.
    pub fn ok(v: Value) -> Value {
        Value(colibri_core::host::ok_variant(v.0))
    }

    /// `err(e)` of `Result[T]`, with an `Error` made from the message.
    pub fn err(message: &str) -> Value {
        Value(colibri_core::host::err_variant(
            colibri_core::host::error_value(message),
        ))
    }

    /// What the value holds. Collections are copied out (the elements are shared).
    pub fn kind(&self) -> ValueKind {
        let wrap = |items: Vec<Inner>| items.into_iter().map(Value).collect::<Vec<_>>();
        match &*self.0.unsugar() {
            Inner::Unit => ValueKind::Unit,
            Inner::Bool(v) => ValueKind::Bool(*v),
            Inner::Int(v) => ValueKind::Int(*v),
            Inner::U64(v) => ValueKind::U64(*v),
            Inner::Float(v) => ValueKind::Float(*v),
            Inner::F32(v) => ValueKind::F32(*v),
            Inner::Char(v) => ValueKind::Char(*v),
            Inner::Str(s) => ValueKind::Str(s.to_string()),
            Inner::Bytes(b) => ValueKind::Bytes(b.to_vec()),
            Inner::Struct(s) => ValueKind::Struct {
                ty: s.ty,
                fields: wrap(s.fields.to_vec()),
            },
            Inner::Tuple(items) => ValueKind::Tuple(wrap(items.to_vec())),
            Inner::Enum(e) => ValueKind::Enum {
                ty: e.ty,
                variant: e.variant,
                payload: wrap(e.payload.to_vec()),
            },
            Inner::List(list) => ValueKind::List(wrap(list.snapshot())),
            Inner::Map(map) => ValueKind::Map(
                map.snapshot()
                    .into_iter()
                    .map(|(k, v)| (Value(k), Value(v)))
                    .collect(),
            ),
            Inner::Set(set) => ValueKind::Set(wrap(set.snapshot())),
            _ => ValueKind::Other,
        }
    }
}

/// Any value, for a function that works whatever the type is: its signature has a type
/// parameter `T` (`fn encode[T](a: T) -> Result[str]`), which scripts fill in. Use it with
/// [`Ctx::type_args`] to read the type arguments of the call.
///
/// As the result of [`crate::Vm::get_fn`] it also takes a class or an interface value out of a
/// call (`fn make() -> Proc`, `fn make() -> Stage`), for a host that keeps it or hands it to
/// `Vm::activate`; it is never accepted for a parameter of a class or interface type.
impl IntoColibri for Value {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Param("T".to_string())
    }
    fn into_colibri(self, _: &mut Cx<'_>) -> Value {
        self
    }
}

impl FromColibri for Value {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Param("T".to_string())
    }
    fn from_colibri(value: &Value, _: &mut Cx<'_>) -> Result<Self, Error> {
        Ok(value.clone())
    }
}

/// A Rust type that can be passed to Colibri.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be passed to Colibri",
    label = "no conversion into a Colibri value",
    note = "these convert: numbers, `bool`, `String` and `&str`, `()`, `Vec<T>`, `Option<T>`, `Result<T, String>`, maps, tuples of up to 8 values, `Bytes`, `Handle<T>`, host classes, and types exported with `#[colibri::export(value)]`"
)]
pub trait IntoColibri {
    /// The Colibri type this becomes. A struct or enum of the host declares itself to `reg`.
    fn ty(reg: &mut TypeRegistry) -> TypeDesc;
    fn into_colibri(self, cx: &mut Cx<'_>) -> Value;
    /// Whether the value still stands for something: a `Handle` to a destroyed host object
    /// does not, and `Option<Handle<T>>` turns it into `none` (EMBEDDING §3).
    #[doc(hidden)]
    fn is_live(&self, _cx: &Cx<'_>) -> bool {
        true
    }
}

/// A Rust type that a Colibri value can be turned into.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be read from a Colibri value",
    label = "no conversion from a Colibri value",
    note = "these convert: numbers, `bool`, `String`, `()`, `Vec<T>`, `Option<T>`, `Result<T, String>`, maps, tuples of up to 8 values, `Bytes`, `Handle<T>`, `Callback`, and types exported with `#[colibri::export(value)]`"
)]
pub trait FromColibri: Sized {
    /// The Colibri type this is read from.
    fn ty(reg: &mut TypeRegistry) -> TypeDesc;
    /// Reads the value. It is borrowed: the interpreter keeps its reference.
    fn from_colibri(value: &Value, cx: &mut Cx<'_>) -> Result<Self, Error>;
}

/// A tuple of Rust values passed as the arguments of a call.
pub trait Args {
    /// The Colibri types of the arguments, in order.
    fn tys(reg: &mut TypeRegistry) -> Vec<TypeDesc>;
    /// The arguments as values, in order.
    fn into_values(self, cx: &mut Cx<'_>) -> Vec<Value>;
    /// Adds the arguments to `out`, in order. A call uses this, with a buffer the engine
    /// reuses, so it allocates nothing for scalar arguments; `into_values` makes a `Vec`.
    #[doc(hidden)]
    fn push_values(self, cx: &mut Cx<'_>, out: &mut ArgBuf)
    where
        Self: Sized,
    {
        for v in self.into_values(cx) {
            out.push(v);
        }
    }
}

/// The arguments of a call being made: a buffer the engine hands out and takes back.
#[doc(hidden)]
pub struct ArgBuf(pub(crate) Vec<Inner>);

impl ArgBuf {
    /// Adds the next argument.
    pub fn push(&mut self, value: Value) {
        self.0.push(value.0);
    }
}

pub(crate) fn wrong(expected: &TypeDesc, got: &Inner) -> Error {
    Error::Convert(format!("expected a `{expected}` value, got {got:?}"))
}

const MAX_CONVERT_DEPTH: usize = 128;

std::thread_local! {
    static CONVERT_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) struct ConvertDepthGuard;

impl Drop for ConvertDepthGuard {
    fn drop(&mut self) {
        CONVERT_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

std::thread_local! {
    /// The bytes that the conversion in progress may still copy out of the script's values
    /// (`None`: no memory limit, or no conversion of a collection in progress).
    static CONVERT_ROOM: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Ends the outermost conversion of a collection: it had set [`CONVERT_ROOM`].
pub(crate) struct ConvertRoomGuard(bool);

impl Drop for ConvertRoomGuard {
    fn drop(&mut self) {
        if self.0 {
            CONVERT_ROOM.with(|r| r.set(None));
        }
    }
}

/// Starts the conversion of a collection. A list that holds the same large value many times
/// is small in the `Vm` and large as a copy, so the outermost one takes the memory limit's
/// headroom as what all of its copies together may use ([`take_convert_room`]).
pub(crate) fn enter_convert_room(cx: &Cx<'_>) -> ConvertRoomGuard {
    if CONVERT_ROOM.with(std::cell::Cell::get).is_some() {
        return ConvertRoomGuard(false);
    }
    match cx.memory_headroom() {
        Some(room) => {
            CONVERT_ROOM.with(|r| r.set(Some(room)));
            ConvertRoomGuard(true)
        }
        None => ConvertRoomGuard(false),
    }
}

/// Takes `bytes` of the room of the conversion in progress, before they are copied:
/// [`Error::MemoryLimit`] when they do not fit.
pub(crate) fn take_convert_room(cx: &Cx<'_>, bytes: usize) -> Result<(), Error> {
    CONVERT_ROOM.with(|r| match r.get() {
        None => Ok(()),
        Some(room) if bytes <= room => {
            r.set(Some(room - bytes));
            Ok(())
        }
        Some(_) => Err(Error::MemoryLimit {
            limit: cx.eng.core().memory_limit().unwrap_or(0),
            location: None,
            stack: Vec::new(),
        }),
    })
}

pub(crate) fn enter_convert_depth() -> Result<ConvertDepthGuard, Error> {
    CONVERT_DEPTH.with(|d| {
        let depth = d.get();
        if depth >= MAX_CONVERT_DEPTH {
            return Err(Error::Convert(format!(
                "value is nested too deeply to convert (limit is {MAX_CONVERT_DEPTH} levels)"
            )));
        }
        d.set(depth + 1);
        Ok(ConvertDepthGuard)
    })
}

macro_rules! scalar {
    ($rust:ty, $ty:expr, $variant:ident) => {
        impl IntoColibri for $rust {
            fn ty(_: &mut TypeRegistry) -> TypeDesc {
                $ty
            }
            fn into_colibri(self, _: &mut Cx<'_>) -> Value {
                Value(Inner::$variant(self))
            }
        }
        impl FromColibri for $rust {
            fn ty(_: &mut TypeRegistry) -> TypeDesc {
                $ty
            }
            fn from_colibri(value: &Value, _: &mut Cx<'_>) -> Result<Self, Error> {
                match &value.0 {
                    Inner::$variant(v) => Ok(*v),
                    other => Err(wrong(&$ty, other)),
                }
            }
        }
    };
}

scalar!(i64, TypeDesc::Int, Int);
scalar!(u64, TypeDesc::U64, U64);
scalar!(f64, TypeDesc::Float, Float);
scalar!(f32, TypeDesc::F32, F32);
scalar!(bool, TypeDesc::Bool, Bool);
scalar!(char, TypeDesc::Char, Char);

/// The integer types stored as `Int(i64)`: every value of the Colibri type fits, so reading
/// one back narrows without loss (a value out of range is an interpreter bug, reported as
/// an error instead of truncated).
macro_rules! narrow_int {
    ($($rust:ty => $ty:expr),*) => {$(
        impl IntoColibri for $rust {
            fn ty(_: &mut TypeRegistry) -> TypeDesc {
                $ty
            }
            fn into_colibri(self, _: &mut Cx<'_>) -> Value {
                Value(Inner::Int(i64::from(self)))
            }
        }
        impl FromColibri for $rust {
            fn ty(_: &mut TypeRegistry) -> TypeDesc {
                $ty
            }
            fn from_colibri(value: &Value, _: &mut Cx<'_>) -> Result<Self, Error> {
                match &value.0 {
                    Inner::Int(v) => <$rust>::try_from(*v).map_err(|_| wrong(&$ty, &Inner::Int(*v))),
                    other => Err(wrong(&$ty, other)),
                }
            }
        }
    )*};
}

narrow_int!(i8 => TypeDesc::I8, i16 => TypeDesc::I16, i32 => TypeDesc::I32, u8 => TypeDesc::U8, u16 => TypeDesc::U16, u32 => TypeDesc::U32);

/// `usize` and `isize` are Colibri's `int` with a range check on the way.
impl IntoColibri for usize {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Int
    }
    /// # Panics
    /// If the value does not fit an `int` (more than `i64::MAX`).
    fn into_colibri(self, _: &mut Cx<'_>) -> Value {
        let v =
            i64::try_from(self).expect("a `usize` above `i64::MAX` does not fit a Colibri `int`");
        Value(Inner::Int(v))
    }
}

impl FromColibri for usize {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Int
    }
    fn from_colibri(value: &Value, _: &mut Cx<'_>) -> Result<Self, Error> {
        match &value.0 {
            Inner::Int(v) => usize::try_from(*v)
                .map_err(|_| Error::Convert(format!("the value {v} does not fit a `usize`"))),
            other => Err(wrong(&TypeDesc::Int, other)),
        }
    }
}

impl IntoColibri for isize {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Int
    }
    fn into_colibri(self, _: &mut Cx<'_>) -> Value {
        Value(Inner::Int(self as i64))
    }
}

impl FromColibri for isize {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Int
    }
    fn from_colibri(value: &Value, _: &mut Cx<'_>) -> Result<Self, Error> {
        match &value.0 {
            Inner::Int(v) => isize::try_from(*v)
                .map_err(|_| Error::Convert(format!("the value {v} does not fit an `isize`"))),
            other => Err(wrong(&TypeDesc::Int, other)),
        }
    }
}

impl IntoColibri for () {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Unit
    }
    fn into_colibri(self, _: &mut Cx<'_>) -> Value {
        Value(Inner::Unit)
    }
}

/// The return type of a host function that never returns (it ends the program or raises a
/// panic): declared `-> !` in Colibri. It has no values, so the function body can only end in
/// something of type `!` such as [`crate::Ctx::raise`]. Callers of the Colibri function need no
/// value after the call, and the call fits any type.
#[derive(Clone, Copy, Debug)]
pub enum Never {}

impl IntoColibri for Never {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Never
    }
    fn into_colibri(self, _: &mut Cx<'_>) -> Value {
        match self {}
    }
}

impl FromColibri for () {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Unit
    }
    fn from_colibri(value: &Value, _: &mut Cx<'_>) -> Result<Self, Error> {
        match &value.0 {
            Inner::Unit => Ok(()),
            other => Err(wrong(&TypeDesc::Unit, other)),
        }
    }
}

impl IntoColibri for &str {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Str
    }
    fn into_colibri(self, _: &mut Cx<'_>) -> Value {
        Value(Inner::str(self))
    }
}

impl IntoColibri for String {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Str
    }
    fn into_colibri(self, _: &mut Cx<'_>) -> Value {
        Value(Inner::str(&self))
    }
}

impl FromColibri for String {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Str
    }
    fn from_colibri(value: &Value, cx: &mut Cx<'_>) -> Result<Self, Error> {
        match &value.0 {
            Inner::Str(s) => {
                take_convert_room(cx, s.len())?;
                Ok(s.to_string())
            }
            other => Err(wrong(&TypeDesc::Str, other)),
        }
    }
}

/// A byte string, which scripts see as `Bytes`: one byte per byte, not a `List[u8]` (that is
/// what a plain `Vec<u8>` is). A host function that takes or returns `Bytes` is declared with
/// `bytes: Bytes` in its interface text and in Rust:
///
/// ```
/// use colibri_runtime as colibri;
///
/// # fn main() -> Result<(), colibri::Error> {
/// let out = colibri::SharedBuffer::new();
/// let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
/// vm.register_fn("checksum", |data: colibri::Bytes| {
///     data.0.iter().map(|&b| u32::from(b)).sum::<u32>() as i64
/// })?;
/// vm.load_source("a.colibri", "print(checksum(\"abc\".to_bytes()))\n")?;
/// vm.run_main()?;
/// assert_eq!(out.contents(), "294\n");
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Bytes(pub Vec<u8>);

impl From<Vec<u8>> for Bytes {
    fn from(v: Vec<u8>) -> Self {
        Bytes(v)
    }
}

impl From<&[u8]> for Bytes {
    fn from(v: &[u8]) -> Self {
        Bytes(v.to_vec())
    }
}

impl From<Bytes> for Vec<u8> {
    fn from(b: Bytes) -> Self {
        b.0
    }
}

impl std::ops::Deref for Bytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl IntoColibri for Bytes {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Bytes
    }
    fn into_colibri(self, _: &mut Cx<'_>) -> Value {
        Value(Inner::Bytes(self.0.into()))
    }
}

impl FromColibri for Bytes {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Bytes
    }
    fn from_colibri(value: &Value, cx: &mut Cx<'_>) -> Result<Self, Error> {
        match &value.0 {
            Inner::Bytes(b) => {
                take_convert_room(cx, b.len())?;
                Ok(Bytes(b.to_vec()))
            }
            other => Err(wrong(&TypeDesc::Bytes, other)),
        }
    }
}

// ---- collections ----

impl<T: IntoColibri> IntoColibri for Vec<T> {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::List(Box::new(T::ty(reg)))
    }
    fn into_colibri(self, cx: &mut Cx<'_>) -> Value {
        Value(Inner::list(
            self.into_iter().map(|t| t.into_colibri(cx).0).collect(),
        ))
    }
}

/// A slice is copied into a new list.
impl<T: IntoColibri + Clone> IntoColibri for &[T] {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::List(Box::new(T::ty(reg)))
    }
    fn into_colibri(self, cx: &mut Cx<'_>) -> Value {
        Value(Inner::list(
            self.iter().map(|t| t.clone().into_colibri(cx).0).collect(),
        ))
    }
}

impl<T: FromColibri> FromColibri for Vec<T> {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::List(Box::new(T::ty(reg)))
    }
    fn from_colibri(value: &Value, cx: &mut Cx<'_>) -> Result<Self, Error> {
        let _depth = enter_convert_depth()?;
        match &value.0 {
            Inner::List(list) => {
                let _room = enter_convert_room(cx);
                take_convert_room(cx, list.len().saturating_mul(std::mem::size_of::<T>()))?;
                list.snapshot()
                    .into_iter()
                    .map(|item| T::from_colibri(&Value(item), cx))
                    .collect()
            }
            other => Err(wrong(&Self::ty(&mut TypeRegistry::new()), other)),
        }
    }
}

impl<T: IntoColibri> IntoColibri for Option<T> {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Option(Box::new(T::ty(reg)))
    }
    fn into_colibri(self, cx: &mut Cx<'_>) -> Value {
        let live = self.filter(|t| t.is_live(cx));
        Value(Inner::option(live.map(|t| t.into_colibri(cx).0)))
    }
}

impl<T: FromColibri> FromColibri for Option<T> {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Option(Box::new(T::ty(reg)))
    }
    fn from_colibri(value: &Value, cx: &mut Cx<'_>) -> Result<Self, Error> {
        let _depth = enter_convert_depth()?;
        match &*value.0.unsugar() {
            Inner::Enum(e) if e.variant == VARIANT_NONE => Ok(None),
            Inner::Enum(e) if e.variant == VARIANT_SOME => match e.payload.first() {
                Some(inner) => Ok(Some(T::from_colibri(&Value(inner.clone()), cx)?)),
                None => Err(wrong(&Self::ty(&mut TypeRegistry::new()), &value.0)),
            },
            other => Err(wrong(&Self::ty(&mut TypeRegistry::new()), other)),
        }
    }
}

/// A Rust `Err` becomes a Colibri `err` whose `Error` has the message of `E` (EMBEDDING §1);
/// it is not a panic.
impl<T: IntoColibri, E: Display> IntoColibri for Result<T, E> {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Result(Box::new(T::ty(reg)))
    }
    fn into_colibri(self, cx: &mut Cx<'_>) -> Value {
        Value(match self {
            Ok(v) => colibri_core::host::ok_variant(v.into_colibri(cx).0),
            Err(e) => {
                colibri_core::host::err_variant(colibri_core::host::error_value(&e.to_string()))
            }
        })
    }
}

/// An error a host function returns that keeps a typed value, so a script can tell errors
/// apart after `?`: the value is a variant of an enum its module declared with
/// [`crate::HostModule::register_module_enum`], and the error shows as `message`.
///
/// A host function returning `Result<T, TypedError>` becomes a Colibri `Result[T]`; in the
/// script, `e.is[fs.Error]()` and `e.as[fs.Error]()` find the variant, `{e}` and
/// `e.message()` give the message, and `.context(..)` wraps it as usual.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypedError {
    module: String,
    enum_name: String,
    variant: String,
    message: String,
}

impl TypedError {
    /// An error that keeps the variant `variant` of the enum `enum_name` that `module` (as
    /// `Vm::std_module` or `Vm::module` named it: `std.fs`) declared with
    /// [`crate::HostModule::register_module_enum`].
    ///
    /// The variant is named, not numbered, so it cannot drift from the declaration. When the
    /// error becomes a value, a name that does not fit (the enum is not a module enum of that
    /// module, or has no such variant) is a bug of the host: the host function panics with a
    /// message that says so, for example "`disk.Error` has no variant `Gone2`; its variants are
    /// Full, Gone".
    pub fn new(
        module: impl Into<String>,
        enum_name: impl Into<String>,
        variant: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        TypedError {
            module: module.into(),
            enum_name: enum_name.into(),
            variant: variant.into(),
            message: message.into(),
        }
    }

    /// Like [`TypedError::new`] for the enum of the module whose host function is returning
    /// the error, whatever name that module was registered under. A binding crate uses this
    /// one, because the import name is chosen by the project's manifest, not by the crate.
    ///
    /// Returned from a function of a module without that module enum, it is a bug of the host
    /// and the function panics with a message that says so.
    pub fn local(
        enum_name: impl Into<String>,
        variant: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        TypedError::new(String::new(), enum_name, variant, message)
    }

    /// The message the error shows as.
    pub fn message(&self) -> &str {
        &self.message
    }

    pub(crate) fn into_error_value(self, cx: &mut Cx<'_>) -> Inner {
        let module = if self.module.is_empty() {
            match cx.module.as_deref() {
                Some(module) => module.to_string(),
                None => panic!(
                    "`TypedError::local` needs a host function of a named module to say which module's `{}` it means: use `TypedError::new` with the module name",
                    self.enum_name
                ),
            }
        } else {
            self.module.clone()
        };
        let (ty, index) = cx.module_enum_variant(&module, &self.enum_name, &self.variant);
        let kept = Inner::variant(ty, index, Vec::new());
        colibri_core::host::typed_error_value(kept, &self.message)
    }
}

/// A [`TypedError`] becomes a Colibri `err` whose `Error` keeps the typed value.
impl<T: IntoColibri> IntoColibri for Result<T, TypedError> {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Result(Box::new(T::ty(reg)))
    }
    fn into_colibri(self, cx: &mut Cx<'_>) -> Value {
        Value(match self {
            Ok(v) => colibri_core::host::ok_variant(v.into_colibri(cx).0),
            Err(e) => colibri_core::host::err_variant(e.into_error_value(cx)),
        })
    }
}

/// A Colibri `Result[T]` read as a Rust `Result`: the error is its message (the whole chain).
impl<T: FromColibri> FromColibri for Result<T, String> {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Result(Box::new(T::ty(reg)))
    }
    fn from_colibri(value: &Value, cx: &mut Cx<'_>) -> Result<Self, Error> {
        let _depth = enter_convert_depth()?;
        match &value.0 {
            Inner::Enum(e) if e.variant == VARIANT_OK => match e.payload.first() {
                Some(inner) => Ok(Ok(T::from_colibri(&Value(inner.clone()), cx)?)),
                None => Err(wrong(&Self::ty(&mut TypeRegistry::new()), &value.0)),
            },
            Inner::Enum(e) => match e.payload.first() {
                Some(error) => Ok(Err(cx.eng.error_report(error))),
                None => Err(wrong(&Self::ty(&mut TypeRegistry::new()), &value.0)),
            },
            other => Err(wrong(&Self::ty(&mut TypeRegistry::new()), other)),
        }
    }
}

macro_rules! tuples {
    ($(($($name:ident $idx:tt),+))*) => {$(
        impl<$($name: IntoColibri),+> IntoColibri for ($($name,)+) {
            fn ty(reg: &mut TypeRegistry) -> TypeDesc {
                TypeDesc::Tuple(vec![$($name::ty(reg)),+])
            }
            fn into_colibri(self, cx: &mut Cx<'_>) -> Value {
                Value(Inner::tuple(vec![$(self.$idx.into_colibri(cx).0),+]))
            }
        }
        impl<$($name: FromColibri),+> FromColibri for ($($name,)+) {
            fn ty(reg: &mut TypeRegistry) -> TypeDesc {
                TypeDesc::Tuple(vec![$($name::ty(reg)),+])
            }
            fn from_colibri(value: &Value, cx: &mut Cx<'_>) -> Result<Self, Error> {
                let _depth = enter_convert_depth()?;
                match &value.0 {
                    Inner::Tuple(items) => Ok(($(
                        $name::from_colibri(
                            &Value(items.get($idx).cloned().ok_or_else(|| wrong(&Self::ty(&mut TypeRegistry::new()), &value.0))?),
                            cx,
                        )?,
                    )+)),
                    other => Err(wrong(&Self::ty(&mut TypeRegistry::new()), other)),
                }
            }
        }
    )*};
}

tuples! {
    (A 0, B 1)
    (A 0, B 1, C 2)
    (A 0, B 1, C 2, D 3)
    (A 0, B 1, C 2, D 3, E 4)
    (A 0, B 1, C 2, D 3, E 4, F 5)
    (A 0, B 1, C 2, D 3, E 4, F 5, G 6)
    (A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7)
}

/// A `Map` keeps insertion order; a `BTreeMap` comes out in key order.
impl<K: IntoColibri, V: IntoColibri> IntoColibri for BTreeMap<K, V> {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Map(Box::new(K::ty(reg)), Box::new(V::ty(reg)))
    }
    fn into_colibri(self, cx: &mut Cx<'_>) -> Value {
        Value(colibri_core::host::map_value(
            self.into_iter()
                .map(|(k, v)| (k.into_colibri(cx).0, v.into_colibri(cx).0))
                .collect(),
        ))
    }
}

/// A `HashMap` comes out sorted by key, so a script iterating it sees the same order on every
/// run (there is no `HashMap` going into Colibri, for the same reason).
impl<K: IntoColibri + Ord + Hash, V: IntoColibri> IntoColibri for HashMap<K, V> {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Map(Box::new(K::ty(reg)), Box::new(V::ty(reg)))
    }
    fn into_colibri(self, cx: &mut Cx<'_>) -> Value {
        let sorted: BTreeMap<K, V> = self.into_iter().collect();
        sorted.into_colibri(cx)
    }
}

impl<K: FromColibri + Ord, V: FromColibri> FromColibri for BTreeMap<K, V> {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Map(Box::new(K::ty(reg)), Box::new(V::ty(reg)))
    }
    fn from_colibri(value: &Value, cx: &mut Cx<'_>) -> Result<Self, Error> {
        let _depth = enter_convert_depth()?;
        match &value.0 {
            Inner::Map(map) => {
                let _room = enter_convert_room(cx);
                take_convert_room(
                    cx,
                    map.len()
                        .saturating_mul(std::mem::size_of::<K>() + std::mem::size_of::<V>()),
                )?;
                map.snapshot()
                    .into_iter()
                    .map(|(k, v)| {
                        Ok((
                            K::from_colibri(&Value(k), cx)?,
                            V::from_colibri(&Value(v), cx)?,
                        ))
                    })
                    .collect()
            }
            other => Err(wrong(&Self::ty(&mut TypeRegistry::new()), other)),
        }
    }
}

macro_rules! args {
    ($($name:ident),*) => {
        impl<$($name: IntoColibri),*> Args for ($($name,)*) {
            fn tys(reg: &mut TypeRegistry) -> Vec<TypeDesc> {
                let _ = &reg;
                vec![$($name::ty(reg)),*]
            }
            #[allow(non_snake_case, unused_variables)]
            fn into_values(self, cx: &mut Cx<'_>) -> Vec<Value> {
                let ($($name,)*) = self;
                vec![$($name.into_colibri(cx)),*]
            }
            #[allow(non_snake_case, unused_variables)]
            fn push_values(self, cx: &mut Cx<'_>, out: &mut ArgBuf) {
                let ($($name,)*) = self;
                $(out.push($name.into_colibri(cx));)*
            }
        }
    };
}

args!();
args!(A);
args!(A, B);
args!(A, B, C);
args!(A, B, C, D);
args!(A, B, C, D, E);
args!(A, B, C, D, E, F);
args!(A, B, C, D, E, F, G);
args!(A, B, C, D, E, F, G, H);

/// A `Channel[str]` that the host feeds, from any thread: the way a host tells a script about an
/// event that happens outside the program (a signal of the operating system). The script holds
/// the receiving end like any channel (`recv`, `try_recv`, `task.select`, `for x in ch`).
///
/// The script can send into it as well (it is a `Channel[str]`); the host side is only this
/// type and its [`WeakStrChannel`].
///
/// The channel has room for a fixed number of values; [`WeakStrChannel::try_send`] drops what
/// does not fit, so a host thread never waits for the script. A coroutine that only waits for
/// such a channel does not keep the program alive: when everything else is done, the program ends
/// and the coroutine is cancelled (its `defer`s run), as for a coroutine that waits for a `Signal`.
#[derive(Clone)]
pub struct StrChannel(std::sync::Arc<colibri_core::chan::ChanInner>);

/// What a [`StrChannel`] does not keep alive: the sending end a host keeps for as long as the
/// script holds the channel (and no longer).
#[derive(Clone)]
pub struct WeakStrChannel(std::sync::Weak<colibri_core::chan::ChanInner>);

/// What [`WeakStrChannel::try_send`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendOutcome {
    /// The text is in the channel, or went straight to a waiting receiver.
    Sent,
    /// The channel is full: the text was dropped.
    Full,
    /// Nothing holds the channel any more (or it was closed): drop this sender.
    Gone,
}

impl StrChannel {
    /// A channel that holds up to `capacity` strings (at least 1).
    pub fn new(capacity: usize) -> StrChannel {
        StrChannel(colibri_core::chan::ChanInner::new_background(Some(
            capacity.max(1),
        )))
    }

    /// A sender that does not keep the channel alive.
    pub fn downgrade(&self) -> WeakStrChannel {
        WeakStrChannel(std::sync::Arc::downgrade(&self.0))
    }
}

impl WeakStrChannel {
    /// Whether something still holds the channel.
    pub fn is_alive(&self) -> bool {
        self.0.strong_count() > 0
    }

    /// How many strings wait in the channel for the script to take them (a value handed straight
    /// to a script that waits is not counted: the script has it). 0 once the channel is gone.
    pub fn queued(&self) -> usize {
        self.0.upgrade().map_or(0, |inner| inner.counts().0)
    }

    /// Sends `text` if that needs no waiting.
    pub fn try_send(&self, text: &str) -> SendOutcome {
        use colibri_core::chan::TrySent;
        let Some(inner) = self.0.upgrade() else {
            return SendOutcome::Gone;
        };
        match inner.try_send(colibri_core::portable::Portable::Str(text.into())) {
            TrySent::Done => SendOutcome::Sent,
            TrySent::Full => SendOutcome::Full,
            TrySent::Closed => SendOutcome::Gone,
        }
    }
}

impl IntoColibri for StrChannel {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Channel(Box::new(TypeDesc::Str))
    }
    fn into_colibri(self, cx: &mut Cx<'_>) -> Value {
        match cx.eng.core_mut().channel_handle(self.0) {
            Ok(handle) => Value(handle),
            // A host function that returns a channel to a thread-free `Vm` ends the program with
            // the refusal, as any other host function that raises.
            Err(refusal) => cx.raise(refusal.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::Ctx;

    /// Runs `f` with a context over a bare interpreter (no program is loaded).
    fn with_cx<T>(f: impl FnOnce(&mut Cx<'_>) -> T) -> T {
        let mut engine = crate::engine_vm::new_engine(
            Box::new(std::io::sink()),
            100,
            colibri_vm::DEFAULT_NATIVE_STACK_BUDGET,
        );
        f(&mut Ctx::new(&mut *engine))
    }

    fn round<T: IntoColibri + FromColibri>(v: T) -> Result<T, Error> {
        with_cx(|cx| {
            let value = v.into_colibri(cx);
            T::from_colibri(&value, cx)
        })
    }

    #[test]
    fn scalars_round_trip() {
        assert_eq!(round(5i64).ok(), Some(5));
        assert_eq!(round(1.5f64).ok(), Some(1.5));
        assert_eq!(round(true).ok(), Some(true));
        assert_eq!(round('x').ok(), Some('x'));
        assert_eq!(round("hi".to_string()).ok().as_deref(), Some("hi"));
        assert!(round(()).is_ok());
    }

    #[test]
    fn sized_numbers_round_trip() {
        assert_eq!(round(255u8).ok(), Some(255));
        assert_eq!(round(-128i8).ok(), Some(-128));
        assert_eq!(round(u32::MAX).ok(), Some(u32::MAX));
        assert_eq!(round(u64::MAX).ok(), Some(u64::MAX));
        assert_eq!(round(0.1f32).ok(), Some(0.1f32));
        assert_eq!(round(7usize).ok(), Some(7));
        assert_eq!(round(-7isize).ok(), Some(-7));
        let mut reg = TypeRegistry::new();
        assert_eq!(<u16 as IntoColibri>::ty(&mut reg).to_string(), "u16");
        with_cx(|cx| {
            assert!(u8::from_colibri(&300i64.into_colibri(cx), cx).is_err());
            assert!(usize::from_colibri(&(-1i64).into_colibri(cx), cx).is_err());
            assert!(i64::from_colibri(&1u8.into_colibri(cx), cx).is_ok());
            assert!(f64::from_colibri(&1f32.into_colibri(cx), cx).is_err());
        });
    }

    #[test]
    fn wrong_variants_are_errors_not_panics() {
        with_cx(|cx| {
            assert!(i64::from_colibri(&"x".into_colibri(cx), cx).is_err());
            assert!(String::from_colibri(&1i64.into_colibri(cx), cx).is_err());
            assert!(Vec::<i64>::from_colibri(&1i64.into_colibri(cx), cx).is_err());
        });
    }

    #[test]
    fn collections_options_and_tuples_round_trip() {
        assert_eq!(round(vec![1i64, 2, 3]).ok(), Some(vec![1, 2, 3]));
        assert_eq!(round(Some(3u8)).ok(), Some(Some(3)));
        assert_eq!(round(None::<i64>).ok(), Some(None));
        assert_eq!(
            round((1i64, "a".to_string())).ok(),
            Some((1, "a".to_string()))
        );
        let map: BTreeMap<String, i64> = [("a".to_string(), 1), ("b".to_string(), 2)].into();
        assert_eq!(round(map.clone()).ok(), Some(map));
        let nested = vec![Some(vec![1.5f64]), None];
        assert_eq!(round(nested.clone()).ok(), Some(nested));
    }

    #[test]
    fn a_hash_map_goes_out_in_key_order() {
        let map: HashMap<i64, i64> = (0..20).map(|i| (19 - i, i)).collect();
        with_cx(|cx| {
            let value = map.into_colibri(cx);
            let keys: Vec<i64> = BTreeMap::<i64, i64>::from_colibri(&value, cx)
                .unwrap()
                .into_keys()
                .collect();
            assert_eq!(keys, (0..20).collect::<Vec<_>>());
            let Inner::Map(m) = &value.0 else { panic!() };
            let order: Vec<Inner> = m.keys();
            assert_eq!(order[0], Inner::Int(0));
            assert_eq!(order[19], Inner::Int(19));
        });
    }

    #[test]
    fn descriptions_nest() {
        let mut reg = TypeRegistry::new();
        assert_eq!(
            <Vec<Option<(i64, String)>> as IntoColibri>::ty(&mut reg).to_string(),
            "List[Option[(int, str)]]"
        );
        assert_eq!(
            <Result<BTreeMap<String, f32>, String> as IntoColibri>::ty(&mut reg).to_string(),
            "Result[Map[str, f32]]"
        );
        assert_eq!(<(i64, &str) as Args>::tys(&mut reg).len(), 2);
        assert!(<() as Args>::tys(&mut reg).is_empty());
    }

    #[test]
    fn a_rust_err_becomes_a_colibri_err() {
        with_cx(|cx| {
            let ok = Ok::<i64, String>(1).into_colibri(cx);
            assert_eq!(Result::<i64, String>::from_colibri(&ok, cx).unwrap(), Ok(1));
            let err = Err::<i64, String>("bad".into()).into_colibri(cx);
            assert_eq!(
                Result::<i64, String>::from_colibri(&err, cx).unwrap(),
                Err("bad".to_string())
            );
            cx.release(err);
        });
    }

    #[test]
    fn the_engines_values_are_read_as_the_hosts_without_copying() {
        let inner = [
            Inner::Int(4),
            Inner::Str(std::rc::Rc::from("five")),
            Inner::Unit,
        ];
        let seen = Value::slice_of(&inner);
        assert_eq!(seen.len(), 3);
        assert!(std::ptr::eq(seen.as_ptr().cast::<Inner>(), inner.as_ptr()));
        assert!(matches!(&seen[0].0, Inner::Int(4)));
        assert!(matches!(&seen[1].0, Inner::Str(s) if &**s == "five"));
        let cloned = seen[1].clone();
        assert!(matches!(&cloned.0, Inner::Str(s) if std::rc::Rc::strong_count(s) == 2));
        assert!(Value::slice_of(&[]).is_empty());
    }
}
