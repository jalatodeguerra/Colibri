//! `Ring[T]` for a host (real-time design 8.4): a bounded single-producer, single-consumer queue
//! of numbers or bools between a script and another thread.
//!
//! A [`Ring<T>`] holds the queue behind an `Arc`. Passing one to a script makes the script's
//! `Ring[T]` **over the same queue**; clones of the Rust value share it, too. The script and the
//! host each own one end: one side pushes and the other pops, and which is which is the program's
//! choice. The host's ends are checked: `try_push` and `try_pop` return [`RingBusy`] while another
//! thread is inside the same end of the queue, instead of racing. (A script compiled to native
//! code is trusted to be one end and does not take that check, which is why the contract asks for
//! one producer and one consumer.)
//!
//! A ring of records (a script's `Ring[C]` with a class `C`) is made by the script and handled by
//! the script; the host side of this type is for rings of `bool`, `i64` and `f64`.
//!
//! ```
//! use colibri_runtime as colibri;
//! use colibri::Ring;
//!
//! # fn main() -> Result<(), colibri::Error> {
//! let events = Ring::<i64>::new(8).expect("a power of two");
//! let mut vm = colibri::Vm::builder().build();
//! vm.load_source(
//!     "emit.colibri",
//!     "fn emit(q: Ring[int]) -> bool {\n    return q.try_push_from(42)\n}\n",
//! )?;
//! let emit = vm.get_fn::<(Ring<i64>,), bool>("emit")?;
//! assert!(emit.call(&mut vm, (events.clone(),))?);
//! assert_eq!(events.try_pop(), Ok(Some(42)));
//! assert_eq!(events.try_pop(), Ok(None));
//! # Ok(())
//! # }
//! ```

use std::marker::PhantomData;
use std::sync::Arc;

use colibri_core::sync::{
    RingBuf, RingBusy, RingEnd, RingEndHold, RingError, RingShape, SyncHandle,
};
use colibri_core::value::Value as Inner;

use crate::convert::{FromColibri, IntoColibri, Value};
use crate::ctx::Cx;
use crate::error::Error;
use crate::syncval::AtomicScalar;
use crate::types::{TypeDesc, TypeRegistry};

/// A bounded single-producer, single-consumer queue shared with scripts: the `Ring[T]` of a
/// script, `T` being `bool`, `i64` or `f64`. Cloning shares the queue.
pub struct Ring<T: AtomicScalar> {
    ring: Arc<RingBuf>,
    _t: PhantomData<T>,
}

impl<T: AtomicScalar> Clone for Ring<T> {
    fn clone(&self) -> Self {
        Ring {
            ring: Arc::clone(&self.ring),
            _t: PhantomData,
        }
    }
}

impl<T: AtomicScalar> std::fmt::Debug for Ring<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Ring(len {} of {})", self.len(), self.capacity())
    }
}

impl<T: AtomicScalar> Ring<T> {
    /// A new, empty ring of `capacity` elements (a power of two, at most 2^24), the storage
    /// allocated now and never again.
    ///
    /// # Errors
    ///
    /// [`RingError`] if the capacity is not a power of two or is too large.
    pub fn new(capacity: usize) -> Result<Self, RingError> {
        let shape = RingShape::scalar(T::KIND).expect("an `AtomicScalar` kind is a scalar kind");
        Ok(Ring {
            ring: RingBuf::new(capacity, shape)?,
            _t: PhantomData,
        })
    }

    /// A queue that already exists, if its element is a `T` (a scalar ring of `T`'s kind):
    /// `None` for a ring of another scalar or of records. The script reads the slots by the
    /// ring's own shape, so a `Ring<f64>` over a ring of ints would hand it `int` values where
    /// its type says `float`.
    pub fn from_ring(ring: Arc<RingBuf>) -> Option<Self> {
        let s = ring.shape();
        if s.is_class() || s.words() != 1 || s.kinds().next() != Some(T::KIND) {
            return None;
        }
        Some(Ring {
            ring,
            _t: PhantomData,
        })
    }

    /// The shared queue.
    pub fn ring(&self) -> &Arc<RingBuf> {
        &self.ring
    }

    /// Raw payload pointer (`*const RingBuf` as `*const u8`) for realtime host shims.
    pub fn payload_ptr(&self) -> *const u8 {
        Arc::as_ptr(&self.ring).cast::<u8>()
    }

    /// The capacity.
    pub fn capacity(&self) -> usize {
        self.ring.capacity()
    }

    /// How many elements wait (a snapshot: the other end may change it at once).
    pub fn len(&self) -> usize {
        self.ring.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ring.is_empty()
    }

    /// Pushes `v`: `Ok(true)`, or `Ok(false)` if the ring is full.
    ///
    /// # Errors
    ///
    /// [`RingBusy`] if another thread is pushing at this moment.
    pub fn try_push(&self, v: T) -> Result<bool, RingBusy> {
        self.ring.try_push(&[v.to_bits()])
    }

    /// Pops the oldest element: `Ok(None)` if the ring is empty.
    ///
    /// # Errors
    ///
    /// [`RingBusy`] if another thread is popping at this moment.
    pub fn try_pop(&self) -> Result<Option<T>, RingBusy> {
        let mut w = [0u64];
        Ok(self.ring.try_pop(&mut w)?.then(|| T::from_bits(w[0])))
    }

    /// Holds one end of the queue until the guard drops: for a host that knows which end its
    /// compiled processor uses (a `@realtime` function reads the ring on the audio thread, with
    /// no per-call check) and keeps the guard in its activation state. While it lives, the
    /// checked use of that end (a script's `try_push_from` or `try_pop_or` on any copy of the
    /// handle, [`Ring::try_push`] or [`Ring::try_pop`] of any clone, on any thread) fails
    /// "busy"; the other end and compiled code are unaffected. The guard is `Send`.
    /// [`Activation::hold_ring_end`](crate::Activation::hold_ring_end) is this for the rings of
    /// an activated graph.
    ///
    /// # Errors
    ///
    /// [`RingBusy`] if the end is held already, or a call is inside it at this moment.
    pub fn hold_end(&self, end: RingEnd) -> Result<RingEndHold, RingBusy> {
        self.ring.hold_end(end)
    }

    fn handle(&self) -> Inner {
        Inner::Sync(SyncHandle::ring(Arc::clone(&self.ring)))
    }
}

impl<T: AtomicScalar> IntoColibri for Ring<T> {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Ring(Box::new(T::desc()))
    }
    fn into_colibri(self, _: &mut Cx<'_>) -> Value {
        Value(self.handle())
    }
}

impl<T: AtomicScalar> IntoColibri for &Ring<T> {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        <Ring<T> as IntoColibri>::ty(reg)
    }
    fn into_colibri(self, _: &mut Cx<'_>) -> Value {
        Value(self.handle())
    }
}

impl<T: AtomicScalar> FromColibri for Ring<T> {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::Ring(Box::new(T::desc()))
    }
    fn from_colibri(value: &Value, _: &mut Cx<'_>) -> Result<Self, Error> {
        let wrong = || Error::Convert(format!("expected a `Ring[{}]`", T::desc()));
        match &value.0 {
            Inner::Sync(h) => h.ring_arc().and_then(Ring::from_ring).ok_or_else(wrong),
            _ => Err(wrong()),
        }
    }
}
