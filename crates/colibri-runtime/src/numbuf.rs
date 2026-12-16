//! Numeric buffers the host owns and lends to a script (real-time design §3.1, §3.3).
//!
//! A [`NumBuffer`] is the memory of a Colibri `Buffer[T]`: the host makes it, fills it and reads
//! it back, and passes it to a script function in one of three ways, by the parameter type the
//! script declares: `&buffer` for a `Buffer[T]` (the script may keep it), [`NumBuffer::slice`]
//! for a `Slice[T]` (read only) and [`NumBuffer::slice_mut`] for a `SliceMut[T]` (writable).
//! The script cannot keep a `Slice` or a `SliceMut` past the call (the checker refuses it). All
//! of it is safe Rust, and no argument borrows the buffer: the memory is reference counted, so
//! one that the script did keep (a `Buffer[T]` parameter) stays valid as well. The same buffer
//! may be lent twice in one call (`gain(b, b)`), as a script may.

use std::marker::PhantomData;
use std::rc::Rc;

use colibri_core::buf::{BufObj, ElemKind};
use colibri_core::value::Value as Inner;

use crate::convert::{IntoColibri, Value};
use crate::ctx::Cx;
use crate::types::{TypeDesc, TypeRegistry};

mod sealed {
    pub trait Sealed {}
}

/// An element type of a buffer: `f32`, `f64` (`float` in a script), `i32`, `i64` (`int`) and
/// `u8`.
pub trait Sample: Copy + sealed::Sealed + 'static {
    #[doc(hidden)]
    const KIND: ElemKind;
    #[doc(hidden)]
    fn desc() -> TypeDesc;
    #[doc(hidden)]
    fn to_value(self) -> Inner;
    #[doc(hidden)]
    fn from_value(v: &Inner) -> Option<Self>;
    /// The element's bytes in the machine's byte order, appended (the layout of a buffer's
    /// memory).
    #[doc(hidden)]
    fn push_ne(self, out: &mut Vec<u8>);
    /// The element of exactly `size_of::<Self>()` bytes in the machine's byte order.
    #[doc(hidden)]
    fn from_ne(bytes: &[u8]) -> Self;
}

macro_rules! sample {
    ($t:ty, $kind:ident, $desc:ident, $to:expr, $from:expr) => {
        impl sealed::Sealed for $t {}
        impl Sample for $t {
            const KIND: ElemKind = ElemKind::$kind;
            fn desc() -> TypeDesc {
                TypeDesc::$desc
            }
            fn to_value(self) -> Inner {
                $to(self)
            }
            fn from_value(v: &Inner) -> Option<Self> {
                $from(v)
            }
            fn push_ne(self, out: &mut Vec<u8>) {
                out.extend_from_slice(&self.to_ne_bytes());
            }
            fn from_ne(bytes: &[u8]) -> Self {
                <$t>::from_ne_bytes(bytes.try_into().expect("a whole element"))
            }
        }
    };
}

sample!(f32, F32, F32, Inner::F32, |v: &Inner| match v {
    Inner::F32(x) => Some(*x),
    _ => None,
});
sample!(f64, F64, Float, Inner::Float, |v: &Inner| match v {
    Inner::Float(x) => Some(*x),
    _ => None,
});
sample!(
    i32,
    I32,
    I32,
    |x: i32| Inner::Int(i64::from(x)),
    |v: &Inner| match v {
        Inner::Int(x) => i32::try_from(*x).ok(),
        _ => None,
    }
);
sample!(i64, I64, Int, Inner::Int, |v: &Inner| match v {
    Inner::Int(x) => Some(*x),
    _ => None,
});
sample!(
    u8,
    U8,
    U8,
    |x: u8| Inner::Int(i64::from(x)),
    |v: &Inner| match v {
        Inner::Int(x) => u8::try_from(*x).ok(),
        _ => None,
    }
);

/// Why a buffer could not be made or filled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferError {
    /// More than a gigabyte (the most a script's `Buffer` can be).
    TooLarge,
    /// The slice given does not have the buffer's length.
    Length { buffer: usize, given: usize },
    /// The script froze the buffer (it made it a `const`, which freezes its value in place), and
    /// a frozen buffer is never written again.
    Frozen,
}

impl std::fmt::Display for BufferError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BufferError::TooLarge => f.write_str("a buffer is at most a gigabyte"),
            BufferError::Length { buffer, given } => write!(
                f,
                "the buffer has {buffer} elements and the slice {given}: they must match"
            ),
            BufferError::Frozen => f.write_str("the buffer is frozen: a script made it a `const`"),
        }
    }
}

impl std::error::Error for BufferError {}

/// Numeric memory owned by the host, the object behind a script's `Buffer[T]`, `Slice[T]` and
/// `SliceMut[T]`. Not `Send`: it belongs to the thread of the `Vm` it is passed to.
pub struct NumBuffer<T: Sample> {
    obj: Rc<BufObj>,
    _elem: PhantomData<T>,
}

impl<T: Sample> NumBuffer<T> {
    /// A buffer of `len` zeros.
    pub fn new(len: usize) -> Result<Self, BufferError> {
        let obj = BufObj::zeroed(T::KIND, len).map_err(|_| BufferError::TooLarge)?;
        Ok(NumBuffer {
            obj,
            _elem: PhantomData,
        })
    }

    /// A buffer with these elements.
    pub fn from_slice(items: &[T]) -> Result<Self, BufferError> {
        let buf = Self::new(items.len())?;
        buf.copy_from_slice(items)?;
        Ok(buf)
    }

    pub fn len(&self) -> usize {
        self.obj.len()
    }

    pub fn is_empty(&self) -> bool {
        self.obj.is_empty()
    }

    /// Element `i`, or `None` past the end.
    pub fn get(&self, i: usize) -> Option<T> {
        let v = self.obj.get(i64::try_from(i).ok()?).ok()?;
        T::from_value(&v)
    }

    /// Sets element `i`; `false` past the end or when the buffer is frozen (nothing is written).
    pub fn set(&self, i: usize, x: T) -> bool {
        i64::try_from(i)
            .ok()
            .is_some_and(|i| self.obj.set(i, &x.to_value()).is_ok())
    }

    /// Every element, copied out.
    pub fn to_vec(&self) -> Vec<T> {
        (0..self.len()).filter_map(|i| self.get(i)).collect()
    }

    /// Whether the script froze the buffer (made it a `const`): it reads as before, and every
    /// write is refused, by the host as by the script.
    pub fn is_frozen(&self) -> bool {
        self.obj.is_frozen()
    }

    /// Overwrites every element; the length must match, and the buffer must not be frozen.
    pub fn copy_from_slice(&self, items: &[T]) -> Result<(), BufferError> {
        if self.is_frozen() {
            return Err(BufferError::Frozen);
        }
        if items.len() != self.len() {
            return Err(BufferError::Length {
                buffer: self.len(),
                given: items.len(),
            });
        }
        for (i, x) in items.iter().enumerate() {
            self.set(i, *x);
        }
        Ok(())
    }

    /// The buffer as the argument of a `Slice[T]` parameter: read only for the script.
    pub fn slice(&self) -> Slice<T> {
        Slice(Rc::clone(&self.obj), PhantomData)
    }

    /// The buffer as the argument of a `SliceMut[T]` parameter: the script writes through it,
    /// and the host reads the result after the call.
    pub fn slice_mut(&self) -> SliceMut<T> {
        SliceMut(Rc::clone(&self.obj), PhantomData)
    }
}

impl<T: Sample + std::fmt::Debug> std::fmt::Debug for NumBuffer<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.to_vec()).finish()
    }
}

/// As the argument of a `Buffer[T]` parameter: the script gets the same memory and may keep it.
impl<T: Sample> IntoColibri for &NumBuffer<T> {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Buffer(Box::new(T::desc()))
    }
    fn into_colibri(self, _: &mut Cx<'_>) -> Value {
        Value(Inner::Buf(Rc::clone(&self.obj)))
    }
}

/// A [`NumBuffer`] lent to a `Slice[T]` parameter, from [`NumBuffer::slice`]. It holds the
/// memory, so nothing it can be used for outlives it; the script cannot keep it (the checker
/// refuses that), so the call is the whole of its use.
pub struct Slice<T: Sample>(Rc<BufObj>, PhantomData<T>);

impl<T: Sample> IntoColibri for Slice<T> {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Slice(Box::new(T::desc()))
    }
    fn into_colibri(self, _: &mut Cx<'_>) -> Value {
        Value(Inner::Buf(self.0))
    }
}

/// A [`NumBuffer`] lent to a `SliceMut[T]` parameter, from [`NumBuffer::slice_mut`].
pub struct SliceMut<T: Sample>(Rc<BufObj>, PhantomData<T>);

impl<T: Sample> IntoColibri for SliceMut<T> {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::SliceMut(Box::new(T::desc()))
    }
    fn into_colibri(self, _: &mut Cx<'_>) -> Value {
        Value(Inner::Buf(self.0))
    }
}
