//! `BufferSlot[T]` for a host (real-time design 8.4): the buffer swap between a script and an
//! audio thread, from Rust.
//!
//! A [`BufferSlot<T>`] holds the slot behind an `Arc`. Passing one to a script makes the script's
//! `BufferSlot[T]` **over the same slot**; clones of the Rust value share it, too. The two sides
//! are the program's to keep apart. The usual plug-in shape is a script that builds a buffer and
//! `publish`es it, and a host that `latch`es the slot before each block of audio and reads the
//! current buffer, or the other way round. Each side's calls are checked: a second thread that
//! enters a side at the same moment gets [`SlotBusy`] instead of racing. (A script compiled to
//! native code is trusted to be one side and does not take that check.)
//!
//! ```
//! use colibri_runtime as colibri;
//! use colibri::BufferSlot;
//!
//! # fn main() -> Result<(), colibri::Error> {
//! let wave = BufferSlot::<f64>::new();
//! let mut vm = colibri::Vm::builder().build();
//! vm.load_source(
//!     "wave.colibri",
//!     "fn make(s: BufferSlot[float]) {\n    let b = Buffer[float](2)\n    b[1] = 0.5\n    s.publish(b)\n}\n",
//! )?;
//! let make = vm.get_fn::<(BufferSlot<f64>,), ()>("make")?;
//! make.call(&mut vm, (wave.clone(),))?;
//! // The audio side: latch, then read the current buffer.
//! assert_eq!(wave.latch(), Ok(true));
//! assert_eq!(wave.current(), Ok(vec![0.0, 0.5]));
//! assert_eq!(wave.collect(), Ok(0));
//! # Ok(())
//! # }
//! ```

use std::marker::PhantomData;
use std::sync::Arc;

use colibri_core::sync::{Published, SlotBuf, SlotBusy, SlotError, SyncHandle};
use colibri_core::value::Value as Inner;

use crate::convert::{FromColibri, IntoColibri, Value};
use crate::ctx::Cx;
use crate::error::Error;
use crate::numbuf::Sample;
use crate::types::{TypeDesc, TypeRegistry};

/// The buffer swap shared with scripts: the `BufferSlot[T]` of a script, `T` being `f32`, `f64`,
/// `i32`, `i64` or `u8`. Cloning shares the slot.
pub struct BufferSlot<T: Sample> {
    slot: Arc<SlotBuf>,
    _t: PhantomData<T>,
}

impl<T: Sample> Clone for BufferSlot<T> {
    fn clone(&self) -> Self {
        BufferSlot {
            slot: Arc::clone(&self.slot),
            _t: PhantomData,
        }
    }
}

impl<T: Sample> std::fmt::Debug for BufferSlot<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "BufferSlot[{}]", T::KIND.name())
    }
}

impl<T: Sample> Default for BufferSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Sample> BufferSlot<T> {
    /// A new slot with nothing published.
    pub fn new() -> Self {
        BufferSlot {
            slot: SlotBuf::new(T::KIND),
            _t: PhantomData,
        }
    }

    /// A slot that already exists, if its buffers are of `T` (the script reads the elements by
    /// the slot's own element type, so a `BufferSlot<f64>` over a slot of `f32` buffers would
    /// read them as the wrong width): `None` for another element type.
    pub fn from_slot(slot: Arc<SlotBuf>) -> Option<Self> {
        (slot.elem() == T::KIND).then_some(BufferSlot {
            slot,
            _t: PhantomData,
        })
    }

    /// The shared slot (what an audio thread latches: `SlotBuf::latch`, or `latch_raw` when it
    /// is the only audio side). For a slot in an *activated* graph that is not the way: the
    /// activation holds the audio side, so `SlotBuf::latch` fails busy; latch through
    /// `Activation::latch_slots` instead. A slot is in one live activation at a time (a second
    /// one is refused).
    pub fn slot(&self) -> &Arc<SlotBuf> {
        &self.slot
    }

    /// Raw payload pointer (`*const SlotBuf` as `*const u8`) for realtime host shims.
    pub fn payload_ptr(&self) -> *const u8 {
        Arc::as_ptr(&self.slot).cast::<u8>()
    }

    /// The main side: hands a copy of `data` over as the newest buffer. `Ok(true)` when it
    /// replaced a buffer that the audio side had not taken (freed here).
    ///
    /// # Errors
    ///
    /// [`SlotError::Busy`] when another thread is on the main side at this moment. Buffers the
    /// audio side gave back are [collected](BufferSlot::collect) first when the queue that holds
    /// them is full, so [`SlotError::Full`] does not happen in practice. Nothing is copied then. [`SlotError::TooLarge`]
    /// for more than a gigabyte of elements (the limit of a buffer).
    pub fn publish(&self, data: &[T]) -> Result<bool, SlotError> {
        let n = std::mem::size_of_val(data);
        if n > colibri_core::buf::MAX_BYTES {
            return Err(SlotError::TooLarge);
        }
        let turn = self.slot.begin_publish()?;
        let mut bytes = Vec::with_capacity(n);
        for x in data {
            x.push_ne(&mut bytes);
        }
        let new = Published::from_bytes(T::KIND, &bytes).ok_or(SlotError::TooLarge)?;
        Ok(turn.send(new))
    }

    /// The main side: frees the buffers the audio side gave back; how many.
    ///
    /// # Errors
    ///
    /// [`SlotBusy`] if another thread is on the main side at this moment.
    pub fn collect(&self) -> Result<usize, SlotBusy> {
        self.slot.collect()
    }

    /// The audio side: takes the newest published buffer, if there is one. `Ok(true)` when one
    /// was installed.
    ///
    /// # Errors
    ///
    /// [`SlotBusy`] if another thread is on the audio side at this moment.
    pub fn latch(&self) -> Result<bool, SlotBusy> {
        self.slot.latch()
    }

    /// Whether the last [`latch`](BufferSlot::latch) installed a buffer.
    ///
    /// # Errors
    ///
    /// [`SlotBusy`] if another thread is on the audio side at this moment.
    pub fn swapped(&self) -> Result<bool, SlotBusy> {
        self.slot.swapped()
    }

    /// A copy of the current buffer (empty before the first latch). It allocates: a real audio
    /// thread reads the buffer in place through the slot's `current_raw` instead.
    ///
    /// # Errors
    ///
    /// [`SlotBusy`] if another thread is on the audio side at this moment.
    pub fn current(&self) -> Result<Vec<T>, SlotBusy> {
        let Some(p) = self.slot.current_shared()? else {
            return Ok(Vec::new());
        };
        let bytes = p.to_bytes();
        let out = bytes
            .chunks_exact(std::mem::size_of::<T>())
            .map(T::from_ne)
            .collect();
        Ok(out)
    }

    fn handle(&self) -> Inner {
        Inner::Sync(SyncHandle::slot(Arc::clone(&self.slot)))
    }
}

impl<T: Sample> IntoColibri for BufferSlot<T> {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::BufferSlot(Box::new(T::desc()))
    }
    fn into_colibri(self, _: &mut Cx<'_>) -> Value {
        Value(self.handle())
    }
}

impl<T: Sample> IntoColibri for &BufferSlot<T> {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        <BufferSlot<T> as IntoColibri>::ty(reg)
    }
    fn into_colibri(self, _: &mut Cx<'_>) -> Value {
        Value(self.handle())
    }
}

impl<T: Sample> FromColibri for BufferSlot<T> {
    fn ty(_: &mut TypeRegistry) -> TypeDesc {
        TypeDesc::BufferSlot(Box::new(T::desc()))
    }
    fn from_colibri(value: &Value, _: &mut Cx<'_>) -> Result<Self, Error> {
        let wrong = || Error::Convert(format!("expected a `BufferSlot[{}]`", T::desc()));
        match &value.0 {
            Inner::Sync(h) => h
                .slot_arc()
                .and_then(BufferSlot::from_slot)
                .ok_or_else(wrong),
            _ => Err(wrong()),
        }
    }
}
