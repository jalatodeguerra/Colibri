//! `Atomic[T]` and `ParamValues` for a host (real-time design 8.4): state that a script and
//! other threads share.
//!
//! An [`Atomic<T>`] is one atomic cell and a [`ParamValues`] a table of atomic floats, each behind
//! an `Arc`. Passing one to a script (as an argument, or as the result of a host function) makes
//! the script's `Atomic[T]` or `ParamValues` **over the same `Arc`**: what the script stores, the
//! host and its other threads load, and the other way round, with acquire and release ordering
//! and no lock. Clones of the Rust values, and every handle made from them, share the one
//! cell. A script handle is read back with `FromColibri` (a host function that takes an
//! `Atomic<f64>` gets the `Arc` of the script's `Atomic[float]`).
//!
//! The types are `Send + Sync`, unlike the script's own handle (it belongs to the Vm's thread):
//! make them wherever convenient, hand a clone to the audio thread, and pass another to the Vm.
//!
//! ```
//! use colibri_runtime as colibri;
//! use colibri::{Atomic, ParamValues};
//!
//! # fn main() -> Result<(), colibri::Error> {
//! let level = Atomic::<f64>::new(0.0);
//! let params = ParamValues::new(4);
//! let mut vm = colibri::Vm::builder().build();
//! vm.load_source(
//!     "bump.colibri",
//!     "fn bump(level: Atomic[float], p: ParamValues) {\n    level.store(level.load() + 0.5)\n    p.set(2, 1.5)\n}\n",
//! )?;
//! let bump = vm.get_fn::<(Atomic<f64>, ParamValues), ()>("bump")?;
//! bump.call(&mut vm, (level.clone(), params.clone()))?;
//! assert_eq!(level.load(), 0.5);
//! assert_eq!(params.get(2), Some(1.5));
//! # Ok(())
//! # }
//! ```

use std::marker::PhantomData;
use std::sync::Arc;

use colibri_core::sync::{
    AtomicArray, AtomicCell, KIND_BOOL, KIND_FLOAT, KIND_INT, KIND_PARAMS, SyncHandle,
};
use colibri_core::value::Value as Inner;

use crate::convert::{FromColibri, IntoColibri, Value};
use crate::ctx::Cx;
use crate::error::Error;
use crate::types::{TypeDesc, TypeRegistry};

mod sealed {
    pub trait Sealed {}
}

/// The value types of an `Atomic[T]`: `bool`, `i64` (`int`) and `f64` (`float`).
pub trait AtomicScalar: Copy + sealed::Sealed + 'static {
    #[doc(hidden)]
    const KIND: u32;
    #[doc(hidden)]
    fn desc() -> TypeDesc;
    #[doc(hidden)]
    fn to_bits(self) -> u64;
    #[doc(hidden)]
    fn from_bits(bits: u64) -> Self;
}

impl sealed::Sealed for bool {}
impl AtomicScalar for bool {
    const KIND: u32 = KIND_BOOL;
    fn desc() -> TypeDesc {
        TypeDesc::Bool
    }
    fn to_bits(self) -> u64 {
        u64::from(self)
    }
    fn from_bits(bits: u64) -> Self {
        bits != 0
    }
}

impl sealed::Sealed for i64 {}
impl AtomicScalar for i64 {
    const KIND: u32 = KIND_INT;
    fn desc() -> TypeDesc {
        TypeDesc::Int
    }
    fn to_bits(self) -> u64 {
        self as u64
    }
    fn from_bits(bits: u64) -> Self {
        bits as i64
    }
}

impl sealed::Sealed for f64 {}
impl AtomicScalar for f64 {
    const KIND: u32 = KIND_FLOAT;
    fn desc() -> TypeDesc {
        TypeDesc::Float
    }
    fn to_bits(self) -> u64 {
        f64::to_bits(self)
    }
    fn from_bits(bits: u64) -> Self {
        f64::from_bits(bits)
    }
}

/// One atomic cell shared with scripts: the `Atomic[T]` of a script, `T` being `bool`, `i64` or
/// `f64`. Cloning shares the cell.
pub struct Atomic<T: AtomicScalar> {
    cell: Arc<AtomicCell>,
    _t: PhantomData<T>,
}

impl<T: AtomicScalar> Clone for Atomic<T> {
    fn clone(&self) -> Self {
        Atomic {
            cell: Arc::clone(&self.cell),
            _t: PhantomData,
        }
    }
}

impl<T: AtomicScalar> std::fmt::Debug for Atomic<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Atomic({:#x})",
            self.cell.bits.load(std::sync::atomic::Ordering::Relaxed)
        )
    }
}

impl<T: AtomicScalar> Atomic<T> {
    /// A new cell holding `v`.
    pub fn new(v: T) -> Self {
        Self::from_cell(AtomicCell::new(v.to_bits()))
    }

    /// A cell that already exists (the bits are read as a `T`).
    pub fn from_cell(cell: Arc<AtomicCell>) -> Self {
        Atomic {
            cell,
            _t: PhantomData,
        }
    }

    /// The shared cell.
    pub fn cell(&self) -> &Arc<AtomicCell> {
        &self.cell
    }

    /// Raw payload pointer (`*const AtomicCell` as `*const u8`) for realtime host shims.
    pub fn payload_ptr(&self) -> *const u8 {
        Arc::as_ptr(&self.cell).cast::<u8>()
    }

    /// An acquire load.
    pub fn load(&self) -> T {
        T::from_bits(self.cell.bits.load(std::sync::atomic::Ordering::Acquire))
    }

    /// A release store.
    pub fn store(&self, v: T) {
        self.cell
            .bits
            .store(v.to_bits(), std::sync::atomic::Ordering::Release);
    }

    /// Stores `v` and returns what was there.
    pub fn swap(&self, v: T) -> T {
        T::from_bits(
            self.cell
                .bits
                .swap(v.to_bits(), std::sync::atomic::Ordering::AcqRel),
        )
    }

    fn handle(&self) -> Inner {
        match SyncHandle::atomic(T::KIND, Arc::clone(&self.cell)) {
            Some(h) => Inner::Sync(h),
            None => Inner::Unit,
        }
    }
}

impl Atomic<i64> {
    /// Adds `d` (wrapping, as the script's `fetch_add`) and returns what was there.
    pub fn fetch_add(&self, d: i64) -> i64 {
        self.cell
            .bits
            .fetch_add(d as u64, std::sync::atomic::Ordering::AcqRel) as i64
    }
}

impl<T: AtomicScalar> IntoColibri for Atomic<T> {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Atomic(Box::new(T::desc()))
    }
    fn into_colibri(self, _: &mut Cx<'_>) -> Value {
        Value(self.handle())
    }
}

impl<T: AtomicScalar> IntoColibri for &Atomic<T> {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        <Atomic<T> as IntoColibri>::ty(reg)
    }
    fn into_colibri(self, _: &mut Cx<'_>) -> Value {
        Value(self.handle())
    }
}

impl<T: AtomicScalar> FromColibri for Atomic<T> {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Atomic(Box::new(T::desc()))
    }
    fn from_colibri(value: &Value, _: &mut Cx<'_>) -> Result<Self, Error> {
        match &value.0 {
            Inner::Sync(h) if h.kind() == T::KIND => h
                .cell_arc()
                .map(Atomic::from_cell)
                .ok_or_else(|| Error::Convert(String::from("an `Atomic` without a cell"))),
            _ => Err(Error::Convert(format!(
                "expected an `Atomic[{}]`",
                T::desc()
            ))),
        }
    }
}

/// The table of parameter values shared with scripts: the `ParamValues` of a script (real-time
/// design 8.4). Cloning shares the table.
#[derive(Clone, Debug)]
pub struct ParamValues {
    array: Arc<AtomicArray>,
}

impl ParamValues {
    /// A table of `len` parameters, all `0.0`.
    pub fn new(len: usize) -> Self {
        ParamValues {
            array: AtomicArray::new(len),
        }
    }

    /// A table with these values.
    pub fn from_values(values: &[f64]) -> Self {
        ParamValues {
            array: AtomicArray::from_values(values),
        }
    }

    /// A table that already exists.
    pub fn from_array(array: Arc<AtomicArray>) -> Self {
        ParamValues { array }
    }

    /// The shared table.
    pub fn array(&self) -> &Arc<AtomicArray> {
        &self.array
    }

    /// Raw payload pointer (`*const AtomicArray` as `*const u8`) for realtime host shims.
    pub fn payload_ptr(&self) -> *const u8 {
        Arc::as_ptr(&self.array).cast::<u8>()
    }

    pub fn len(&self) -> usize {
        self.array.len()
    }

    pub fn is_empty(&self) -> bool {
        self.array.is_empty()
    }

    /// Parameter `id` (an acquire load), or `None` past the end.
    pub fn get(&self, id: usize) -> Option<f64> {
        self.array.get(id)
    }

    /// Sets parameter `id` (a release store); `false` past the end.
    pub fn set(&self, id: usize, v: f64) -> bool {
        self.array.set(id, v)
    }

    fn handle(&self) -> Inner {
        Inner::Sync(SyncHandle::params(Arc::clone(&self.array)))
    }
}

impl IntoColibri for ParamValues {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::ParamValues
    }
    fn into_colibri(self, _: &mut Cx<'_>) -> Value {
        Value(self.handle())
    }
}

impl IntoColibri for &ParamValues {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::ParamValues
    }
    fn into_colibri(self, _: &mut Cx<'_>) -> Value {
        Value(self.handle())
    }
}

impl FromColibri for ParamValues {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::ParamValues
    }
    fn from_colibri(value: &Value, _: &mut Cx<'_>) -> Result<Self, Error> {
        match &value.0 {
            Inner::Sync(h) if h.kind() == KIND_PARAMS => h
                .array_arc()
                .map(ParamValues::from_array)
                .ok_or_else(|| Error::Convert(String::from("a `ParamValues` without a table"))),
            _ => Err(Error::Convert(String::from("expected a `ParamValues`"))),
        }
    }
}
