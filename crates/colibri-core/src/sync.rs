//! The core `Value::Sync` handles: `Atomic[T]` and `ParamValues` (real-time design 8.4).
//!
//! A [`SyncHandle`] is what a script holds. It is an `Rc` object of the Vm's heap, **not** a
//! `Value::Host`: it is not in the host heap, so the activate-time walk of design 8.3 may find
//! it (leaf rule (c)) and compiled code reaches its payload through two loads, with no lookup.
//! The state it names lives in an `Arc` that threads share: the Vm holds one end, the host (a
//! plug-in host package) and the audio thread hold others.
//!
//! # The three objects
//!
//! ```text
//! Value::Sync(Rc<SyncHandle>)      SyncHandle (repr(C))             payload (behind an Arc)
//!                                   kind: u32     what the bits mean   AtomicCell  { bits }
//!                                   pad: u32                           AtomicArray { len, cells, store }
//!                                   payload: *const u8 ------------>   (Arc::as_ptr, never ArcInner)
//!                                   owner: SyncOwner (the Arc itself; compiled code never reads it)
//! ```
//!
//! * `payload` is `Arc::as_ptr` of the payload struct, cast to bytes: the address of the data,
//!   never of the standard library's private `ArcInner`. Compiled code does `handle.payload`,
//!   then an atomic access at a fixed offset of that: [`AtomicCell::BITS`] for a cell,
//!   [`AtomicArray::LEN`] and [`AtomicArray::CELLS`] for an array. All of those offsets, the
//!   sizes and the kinds are entries of the layout contract (`crate::layout`).
//! * [`AtomicCell`] is one `AtomicU64`: the bits of a `bool` (0 or 1), an `int` (two's
//!   complement) or a `float` (`f64::to_bits`, so a NaN payload and `-0.0` survive a store and a
//!   load exactly). Which of the three it is belongs to the **handle** (`kind`), not to the
//!   cell: the cell is the same for all of them, so a host may make a cell once and hand it out
//!   as the `Atomic[float]` it means.
//! * [`AtomicArray`] is the parameter table: `len` cells of `f64` bits. The cells are a block
//!   that the payload owns (`store`); `len` and `cells` are plain fields next to it, the ones
//!   compiled code reads. The `Arc` is the one shared allocation, `store` the block it owns
//!   (two allocations in all, both made when the array is made, none ever afterwards).
//!
//! # Semantics (decided here, documented in the guide)
//!
//! * **Orderings are fixed and not exposed.** `load` is acquire, `store` release, `swap`,
//!   `fetch_add` and `compare_exchange` acquire-release. `ParamValues.get` is an acquire load and
//!   `set` a release store.
//! * **Identity.** `==` and `is` hold when two handles name the same payload (the same `Arc`),
//!   whichever handle objects they are, and `hash` follows. `clone()` shares the cell: it is a
//!   handle, not a value (it is how a thread or the audio side gets the same atomic).
//! * **Crossing threads.** A handle crosses to another isolate (`task.run`, a channel) as a
//!   handle: the receiver gets a new `SyncHandle` over the same `Arc` ([`SyncCross`], the same
//!   mechanism as `Shared`). That is safe because the payload is `Send + Sync` and every access
//!   is atomic. `const` and `Shared` leave a handle as it is (there is nothing to freeze: the
//!   state is never in the Vm's heap).
//! * **`fetch_add` wraps** on overflow (`wrapping_add`), where the language's own `+` panics.
//!   It is one hardware instruction that cannot look at the result first, a checked version
//!   would be a compare-exchange loop (not wait-free, and a panic on the audio thread), and a
//!   counter that another thread bumps must not stop the program at 2^63. The name of the
//!   method is the documentation (`wrapping_add` is the language's wrapping form).
//! * **`compare_exchange(expected, new)` returns `bool`**: whether the swap happened. The
//!   old value would need a tuple (an allocation), and a retry loop reloads anyway.
//! * **Bounds.** `ParamValues.get(id)` and `set(id, v)` panic when `id < 0` or `id >= len`, with
//!   the message of an index out of range of a list.
//!
//! The out-event append of `ParamValues.set` (design 9.2) is the plug-in host layer's job: nothing
//! here knows about events. The place for it is [`SyncHandle::param_set`]: the layer wraps the
//! handle it hands out (or watches the cells), and core needs no hook.

use std::cell::RefCell;
use std::fmt;
use std::mem::{offset_of, size_of};
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::buf::BufObj;
use crate::heap::{ClassObj, OutOfBounds};
use crate::portable::CrossesAsIs;
use crate::value::Value;

mod ring;
mod slot;
pub use ring::{
    MAX_RING_CAPACITY, MAX_RING_FIELDS, MAX_RING_WORDS, RingBuf, RingBusy, RingEnd, RingEndHold,
    RingError, RingShape,
};
pub use slot::{Published, RETURN_CAP, SlotBuf, SlotBusy, SlotError, SlotHold};

/// The kind of a handle whose cell holds a `bool` (`Atomic[bool]`): bits 0 and 1.
pub const KIND_BOOL: u32 = 1;
/// `Atomic[int]`: the two's complement bits.
pub const KIND_INT: u32 = 2;
/// `Atomic[float]`: `f64::to_bits`.
pub const KIND_FLOAT: u32 = 3;
/// `ParamValues`: an [`AtomicArray`] of `f64` bits.
pub const KIND_PARAMS: u32 = 4;

/// `Ring[T]`: a [`RingBuf`], the bounded single-producer single-consumer queue of design 8.4.
pub const KIND_RING: u32 = 5;

/// `BufferSlot[T]`: a [`SlotBuf`], the buffer swap of design 8.4.
pub const KIND_BUFFER_SLOT: u32 = 6;

/// Every kind, in order (the layout contract names them).
pub const KINDS: [u32; 6] = [
    KIND_BOOL,
    KIND_INT,
    KIND_FLOAT,
    KIND_PARAMS,
    KIND_RING,
    KIND_BUFFER_SLOT,
];

/// The payload of an `Atomic[T]`: one atomic word.
#[repr(C)]
#[derive(Debug, Default)]
pub struct AtomicCell {
    /// The bits of the value (see the module documentation).
    pub bits: AtomicU64,
}

impl AtomicCell {
    /// Offset of `bits`.
    pub const BITS: usize = offset_of!(AtomicCell, bits);
    /// Size of the payload.
    pub const SIZE: usize = size_of::<AtomicCell>();

    /// A cell holding `bits`.
    pub fn new(bits: u64) -> Arc<AtomicCell> {
        Arc::new(AtomicCell {
            bits: AtomicU64::new(bits),
        })
    }
}

/// The payload of `ParamValues`: `len` atomic words of `f64` bits.
///
/// `len` and `cells` are private: the bounds check of `ParamValues.get` (and of compiled code)
/// trusts them, and a host that holds the only `Arc` could otherwise change them through
/// `Arc::get_mut` before it hands the array to a script.
///
/// ```compile_fail
/// let mut a = colibri_core::sync::AtomicArray::new(1);
/// std::sync::Arc::get_mut(&mut a).unwrap().len = 1000;
/// ```
///
/// ```compile_fail
/// let mut a = colibri_core::sync::AtomicArray::new(1);
/// std::sync::Arc::get_mut(&mut a).unwrap().cells = std::ptr::null();
/// ```
#[repr(C)]
pub struct AtomicArray {
    /// The number of cells.
    len: u64,
    /// The first cell: the start of `store`'s block (the block never moves or grows).
    cells: *const AtomicU64,
    /// The block that `cells` points into, owned by the payload and freed with it.
    store: Vec<AtomicU64>,
}

// SAFETY: `cells` points into the heap block of `store`, which the payload owns, never resizes
// and never moves while it lives; every access through it is an atomic one. The payload is
// therefore as shareable between threads as the `Vec<AtomicU64>` it wraps, which is `Send` and
// `Sync`.
unsafe impl Send for AtomicArray {}
// SAFETY: as for `Send`: only atomic accesses reach the cells, and `len` and `cells` are never
// written after construction (they are private, and nothing in this module writes them).
unsafe impl Sync for AtomicArray {}

impl fmt::Debug for AtomicArray {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AtomicArray(len {})", self.len)
    }
}

impl AtomicArray {
    /// Offset of `len` (a `u64`).
    pub const LEN: usize = offset_of!(AtomicArray, len);
    /// Offset of `cells` (a pointer).
    pub const CELLS: usize = offset_of!(AtomicArray, cells);

    /// An array of `len` cells, every one holding `0.0`.
    pub fn new(len: usize) -> Arc<AtomicArray> {
        Self::from_values(&vec![0.0; len])
    }

    /// An array with these values.
    pub fn from_values(values: &[f64]) -> Arc<AtomicArray> {
        let store: Vec<AtomicU64> = values.iter().map(|v| AtomicU64::new(v.to_bits())).collect();
        Arc::new(AtomicArray {
            len: store.len() as u64,
            cells: store.as_ptr(),
            store,
        })
    }

    /// The number of cells.
    pub fn len(&self) -> usize {
        self.store.len()
    }

    pub fn is_empty(&self) -> bool {
        self.store.is_empty()
    }

    /// Cell `i` as a float, or `None` past the end (an acquire load).
    pub fn get(&self, i: usize) -> Option<f64> {
        self.store
            .get(i)
            .map(|c| f64::from_bits(c.load(Ordering::Acquire)))
    }

    /// Sets cell `i` (a release store); `false` past the end.
    pub fn set(&self, i: usize, v: f64) -> bool {
        self.store
            .get(i)
            .map(|c| c.store(v.to_bits(), Ordering::Release))
            .is_some()
    }
}

/// What keeps the payload of a handle alive: the `Arc` itself.
#[derive(Clone, Debug)]
pub enum SyncOwner {
    Cell(Arc<AtomicCell>),
    Array(Arc<AtomicArray>),
    Ring(Arc<RingBuf>),
    Slot(Arc<SlotBuf>),
}

impl SyncOwner {
    fn payload(&self) -> *const u8 {
        match self {
            SyncOwner::Cell(a) => Arc::as_ptr(a).cast(),
            SyncOwner::Array(a) => Arc::as_ptr(a).cast(),
            SyncOwner::Ring(a) => Arc::as_ptr(a).cast(),
            SyncOwner::Slot(a) => Arc::as_ptr(a).cast(),
        }
    }

    /// Whether `kind` is a kind this owner can have.
    fn fits(&self, kind: u32) -> bool {
        match self {
            SyncOwner::Cell(_) => matches!(kind, KIND_BOOL | KIND_INT | KIND_FLOAT),
            SyncOwner::Array(_) => kind == KIND_PARAMS,
            SyncOwner::Ring(_) => kind == KIND_RING,
            SyncOwner::Slot(_) => kind == KIND_BUFFER_SLOT,
        }
    }
}

/// Why an operation of a handle did not happen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncError {
    /// A parameter id outside the table.
    Bounds(OutOfBounds),
    /// A value of another type, or an operation this kind does not have (the checker rules both
    /// out, so this is an internal error).
    IllTyped,
    /// A `Ring` end used by two calls at once (see [`RingBusy`]); `true` for the producer end.
    RingBusy(bool),
    /// A `try_pop_into` of a frozen object.
    Frozen,
    /// A `BufferSlot` call that was refused (see [`SlotError`]).
    Slot(SlotError),
    /// A buffer that cannot be published (it was published, is frozen, or is a view).
    Buffer(crate::buf::BufError),
}

/// The object a `Value::Sync` holds. `repr(C)`: compiled code reads `kind` and `payload` by
/// offset ([`SyncHandle::KIND`], [`SyncHandle::PAYLOAD`]) and nothing else.
#[repr(C)]
pub struct SyncHandle {
    /// Which handle this is (`KIND_*`): how the bits of the cell are read.
    kind: u32,
    /// Zero. It keeps `payload` aligned and the layout the contract's.
    pad: u32,
    /// `Arc::as_ptr` of the payload (an [`AtomicCell`] or an [`AtomicArray`]), valid as long as
    /// `owner` is alive, which is as long as this object is.
    payload: *const u8,
    /// Keeps the payload alive. Never read by compiled code.
    owner: SyncOwner,
    /// A `BufferSlot`'s handle for the interpreter: what `current()` returns (see [`SlotView`]).
    view: Option<SlotView>,
}

/// The interpreter's view of the current buffer of a `BufferSlot`: one `BufObj` that owns no
/// memory (design 3.2), created with the handle so that `current()` allocates nothing, and
/// pointed at the slot's current buffer by this handle's `latch()` and `current()`. Every
/// `current()` of the handle is this one object, so a slice that a script keeps shows the
/// buffer of the handle's latest `latch()` or `current()`.
///
/// It holds an owner of the buffer it names (`held`), so it never reads freed memory: not after
/// the main side collected the buffer, and not after the handle itself is gone (`Drop` empties
/// the view before it lets go of the buffer). The view is moved on to the new buffer by the latch
/// itself, right after the old one went into the return queue, so letting go of the old one never
/// frees it on the audio side: the queue still owns it, and the main side's `collect` frees it.
/// (Only a latch made elsewhere, through another handle or by the host, leaves the view to be
/// moved on by the next `current()`; that can free a buffer the main side collected meanwhile.)
struct SlotView {
    buf: Rc<BufObj>,
    held: RefCell<Option<Arc<Published>>>,
}

impl SlotView {
    /// Points the view at the slot's current buffer, if it names another one. The audio side is
    /// taken for the read of the current buffer.
    fn follow(&self, s: &SlotBuf) -> Result<(), SyncError> {
        let cur = s
            .current_shared()
            .map_err(|b| SyncError::Slot(SlotError::Busy(b)))?;
        let same = match (&*self.held.borrow(), &cur) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if same {
            // `cur` is a second owner of the held buffer, which the slot owns too: dropping it
            // frees nothing.
            return Ok(());
        }
        match &cur {
            Some(p) if !p.is_empty() => {
                // SAFETY: the view holds an owner of the buffer (`held`, below) for as long as it
                // names it, and nothing writes a published buffer.
                unsafe { self.buf.rebind(p.as_ptr(), p.len()) }
            }
            // SAFETY: a length of 0 reads no memory; the address is aligned.
            _ => unsafe {
                self.buf
                    .rebind(NonNull::<u64>::dangling().as_ptr().cast(), 0)
            },
        }
        // The previous buffer's owner goes after the view stopped naming it.
        *self.held.borrow_mut() = cur;
        Ok(())
    }
}

impl Drop for SlotView {
    fn drop(&mut self) {
        // A slice of this view may outlive the handle (a script keeps `s.current()` in a local
        // and reassigns `s`): it must not keep naming the buffer that `held` lets go of now.
        // SAFETY: a length of 0 reads no memory; the address is aligned.
        unsafe {
            self.buf
                .rebind(NonNull::<u64>::dangling().as_ptr().cast(), 0)
        }
    }
}

impl fmt::Debug for SyncHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.describe())
    }
}

impl SyncHandle {
    /// Offset of `kind` (a `u32`).
    pub const KIND: usize = offset_of!(SyncHandle, kind);
    /// Offset of `payload` (a pointer).
    pub const PAYLOAD: usize = offset_of!(SyncHandle, payload);

    /// A handle of this kind over this owner, or `None` when the kind does not fit the payload
    /// (an `Atomic[int]` over an array).
    pub fn new(kind: u32, owner: SyncOwner) -> Option<Rc<SyncHandle>> {
        if !owner.fits(kind) {
            return None;
        }
        let view = match &owner {
            SyncOwner::Slot(s) => Some(SlotView {
                buf: BufObj::view(s.elem()),
                held: RefCell::new(None),
            }),
            _ => None,
        };
        Some(Rc::new(SyncHandle {
            kind,
            pad: 0,
            payload: owner.payload(),
            owner,
            view,
        }))
    }

    /// An `Atomic[T]` of this kind (`KIND_BOOL`, `KIND_INT` or `KIND_FLOAT`) over a shared cell.
    pub fn atomic(kind: u32, cell: Arc<AtomicCell>) -> Option<Rc<SyncHandle>> {
        Self::new(kind, SyncOwner::Cell(cell))
    }

    /// A `ParamValues` over a shared array.
    pub fn params(array: Arc<AtomicArray>) -> Rc<SyncHandle> {
        Self::new(KIND_PARAMS, SyncOwner::Array(array)).expect("a parameter table fits its kind")
    }

    /// A new `Atomic[bool]`, `Atomic[int]` or `Atomic[float]` holding `v`; `None` when `v` is not
    /// of the kind's type.
    pub fn atomic_with(kind: u32, v: &Value) -> Option<Rc<SyncHandle>> {
        let bits = to_bits(kind, v)?;
        Self::atomic(kind, AtomicCell::new(bits))
    }

    #[inline]
    pub fn kind(&self) -> u32 {
        self.kind
    }

    /// The payload's address: what identity, hashing and the layout compare.
    #[inline]
    pub fn payload_addr(&self) -> usize {
        self.payload as usize
    }

    /// What keeps the payload alive (to hand the `Arc` back to the host).
    pub fn owner(&self) -> &SyncOwner {
        &self.owner
    }

    /// The `Arc` of the cell of an `Atomic[T]`.
    pub fn cell_arc(&self) -> Option<Arc<AtomicCell>> {
        match &self.owner {
            SyncOwner::Cell(a) => Some(Arc::clone(a)),
            SyncOwner::Array(_) | SyncOwner::Ring(_) | SyncOwner::Slot(_) => None,
        }
    }

    /// The `Arc` of the table of a `ParamValues`.
    pub fn array_arc(&self) -> Option<Arc<AtomicArray>> {
        match &self.owner {
            SyncOwner::Array(a) => Some(Arc::clone(a)),
            SyncOwner::Cell(_) | SyncOwner::Ring(_) | SyncOwner::Slot(_) => None,
        }
    }

    /// The `Arc` of the queue of a `Ring`.
    pub fn ring_arc(&self) -> Option<Arc<RingBuf>> {
        match &self.owner {
            SyncOwner::Ring(a) => Some(Arc::clone(a)),
            _ => None,
        }
    }

    /// The `Arc` of the payload of a `BufferSlot`.
    pub fn slot_arc(&self) -> Option<Arc<SlotBuf>> {
        match &self.owner {
            SyncOwner::Slot(a) => Some(Arc::clone(a)),
            _ => None,
        }
    }

    /// A `BufferSlot[T]` over a shared slot.
    pub fn slot(slot: Arc<SlotBuf>) -> Rc<SyncHandle> {
        Self::new(KIND_BUFFER_SLOT, SyncOwner::Slot(slot)).expect("a slot fits its kind")
    }

    /// The `BufferSlot` payload, for the ops below.
    #[inline]
    fn slot_buf(&self) -> Result<&SlotBuf, SyncError> {
        match &self.owner {
            SyncOwner::Slot(s) => Ok(s),
            _ => Err(SyncError::IllTyped),
        }
    }

    /// `s.publish(b)` of a `BufferSlot` (main side): moves the memory of `b` into the slot and
    /// leaves `b` empty. A frozen buffer and one that was published already are refused, and
    /// then `b` is as it was. A full return queue is collected first.
    pub fn slot_publish(&self, b: &BufObj) -> Result<(), SyncError> {
        let s = self.slot_buf()?;
        if b.elem() != s.elem() {
            return Err(SyncError::Slot(SlotError::Elem));
        }
        let turn = s.begin_publish().map_err(SyncError::Slot)?;
        let (block, len) = b.take_block().map_err(SyncError::Buffer)?;
        // SAFETY: `take_block` gave the block and the length of a buffer of this element type,
        // which nothing else owns any more.
        let new = unsafe { Published::from_block(b.elem(), block, len) };
        turn.send(new);
        Ok(())
    }

    /// `s.collect()` (main side): frees the buffers that the audio side gave back; how many.
    pub fn slot_collect(&self) -> Result<usize, SyncError> {
        self.slot_buf()?
            .collect()
            .map_err(|b| SyncError::Slot(SlotError::Busy(b)))
    }

    /// `s.latch()` (audio side): takes the newest published buffer; whether there was one.
    pub fn slot_latch(&self) -> Result<bool, SyncError> {
        let s = self.slot_buf()?;
        let r = s.latch().map_err(|b| SyncError::Slot(SlotError::Busy(b)))?;
        // The old buffer is in the return queue now, which owns it: the view lets go of it here,
        // so that its free is the main side's (see [`SlotView`]).
        if let Some(view) = &self.view {
            view.follow(s)?;
        }
        Ok(r)
    }

    /// `s.swapped()`: whether the last latch installed a buffer.
    pub fn slot_swapped(&self) -> Result<bool, SyncError> {
        self.slot_buf()?
            .swapped()
            .map_err(|b| SyncError::Slot(SlotError::Busy(b)))
    }

    /// `s.current()`: the latched buffer as a read-only `Slice`, which is this handle's one
    /// view object pointed at it (no allocation). Empty before the first latch.
    pub fn slot_current(&self) -> Result<Rc<BufObj>, SyncError> {
        let s = self.slot_buf()?;
        let view = self.view.as_ref().ok_or(SyncError::IllTyped)?;
        view.follow(s)?;
        Ok(Rc::clone(&view.buf))
    }

    /// A `Ring[T]` over a shared queue.
    pub fn ring(ring: Arc<RingBuf>) -> Rc<SyncHandle> {
        Self::new(KIND_RING, SyncOwner::Ring(ring)).expect("a ring fits its kind")
    }

    /// The word of an `Atomic[T]`, read through `payload` like compiled code does.
    #[inline]
    fn word(&self) -> Result<&AtomicU64, SyncError> {
        if !matches!(self.kind, KIND_BOOL | KIND_INT | KIND_FLOAT) {
            return Err(SyncError::IllTyped);
        }
        // SAFETY: a handle of an `Atomic` kind has a cell for an owner (`new` checked `fits`),
        // so `payload` is `Arc::as_ptr` of a live `AtomicCell`, aligned and initialised, kept
        // alive by the owner for as long as `self` lives; the reference borrows `self`, so it
        // cannot outlive the `Arc` it points into.
        Ok(unsafe { &(*self.payload.cast::<AtomicCell>()).bits })
    }

    /// Cell `i` of a `ParamValues`, read through `payload`, `len` and `cells` like compiled code
    /// does.
    #[inline]
    fn param(&self, i: i64) -> Result<&AtomicU64, SyncError> {
        if self.kind != KIND_PARAMS {
            return Err(SyncError::IllTyped);
        }
        // SAFETY: a `ParamValues` handle has an array for an owner (`new` checked `fits`), so
        // `payload` is `Arc::as_ptr` of a live `AtomicArray` that the owner keeps alive for as
        // long as `self` lives.
        let arr = unsafe { &*self.payload.cast::<AtomicArray>() };
        match u64::try_from(i) {
            // SAFETY: `cells` points at `len` initialised `AtomicU64` of the array's own block,
            // and `u < len`; the reference borrows `self`, which keeps the array alive.
            Ok(u) if u < arr.len => Ok(unsafe { &*arr.cells.add(u as usize) }),
            _ => Err(SyncError::Bounds(OutOfBounds {
                index: i,
                len: arr.len as usize,
            })),
        }
    }

    /// `a.load()`: an acquire load.
    #[inline]
    pub fn load(&self) -> Result<Value, SyncError> {
        let bits = self.word()?.load(Ordering::Acquire);
        from_bits(self.kind, bits).ok_or(SyncError::IllTyped)
    }

    /// `a.store(v)`: a release store.
    #[inline]
    pub fn store(&self, v: &Value) -> Result<(), SyncError> {
        let bits = to_bits(self.kind, v).ok_or(SyncError::IllTyped)?;
        self.word()?.store(bits, Ordering::Release);
        Ok(())
    }

    /// `a.swap(v)`: stores `v` and returns what was there (acquire-release).
    #[inline]
    pub fn swap(&self, v: &Value) -> Result<Value, SyncError> {
        let bits = to_bits(self.kind, v).ok_or(SyncError::IllTyped)?;
        let old = self.word()?.swap(bits, Ordering::AcqRel);
        from_bits(self.kind, old).ok_or(SyncError::IllTyped)
    }

    /// `a.fetch_add(d)` of an `Atomic[int]`: adds `d` (wrapping) and returns what was there.
    #[inline]
    pub fn fetch_add(&self, d: i64) -> Result<i64, SyncError> {
        if self.kind != KIND_INT {
            return Err(SyncError::IllTyped);
        }
        Ok(self.word()?.fetch_add(d as u64, Ordering::AcqRel) as i64)
    }

    /// `a.compare_exchange(expected, new)` of an `Atomic[int]` or `Atomic[bool]`: whether the
    /// cell held `expected` and now holds `new`.
    ///
    /// An `int` is compared bit for bit. A `bool` is compared as `load` reads it: a cell that a
    /// host filled with bits other than 0 and 1 holds `true` (see [`from_bits`]), and
    /// `compare_exchange(true, v)` swaps it. A strong exchange of the canonical bits would fail
    /// on such a cell for ever while `load` says `true` (a retry loop would spin), so a failure
    /// that saw another `true` retries with the bits it saw. It retries only while the cell holds
    /// a `true` that is not 1 and changes between two attempts; a cell that holds 0 or 1, the
    /// only bits a script or [`to_bits`] writes, takes one attempt.
    #[inline]
    pub fn compare_exchange(&self, expected: &Value, new: &Value) -> Result<bool, SyncError> {
        if self.kind == KIND_FLOAT {
            return Err(SyncError::IllTyped);
        }
        let e = to_bits(self.kind, expected).ok_or(SyncError::IllTyped)?;
        let n = to_bits(self.kind, new).ok_or(SyncError::IllTyped)?;
        let word = self.word()?;
        let mut current = e;
        loop {
            match word.compare_exchange(current, n, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Ok(true),
                // Another `true` (only a `bool` can see one: `e` is 1 and `seen` nonzero).
                Err(seen) if self.kind == KIND_BOOL && e != 0 && seen != 0 => current = seen,
                Err(_) => return Ok(false),
            }
        }
    }

    /// `p.get(id)`: parameter `id` (an acquire load).
    #[inline]
    pub fn param_get(&self, id: i64) -> Result<f64, SyncError> {
        Ok(f64::from_bits(self.param(id)?.load(Ordering::Acquire)))
    }

    /// `p.set(id, v)`: a release store. (The plug-in host layer's out event is not appended here.)
    #[inline]
    pub fn param_set(&self, id: i64, v: f64) -> Result<(), SyncError> {
        self.param(id)?.store(v.to_bits(), Ordering::Release);
        Ok(())
    }

    /// `p.len()`.
    #[inline]
    pub fn param_len(&self) -> Result<usize, SyncError> {
        match &self.owner {
            SyncOwner::Array(a) => Ok(a.len()),
            SyncOwner::Cell(_) | SyncOwner::Ring(_) | SyncOwner::Slot(_) => {
                Err(SyncError::IllTyped)
            }
        }
    }

    /// The queue of a `Ring`, for the ops below.
    #[inline]
    fn queue(&self) -> Result<&RingBuf, SyncError> {
        match &self.owner {
            SyncOwner::Ring(r) => Ok(r),
            _ => Err(SyncError::IllTyped),
        }
    }

    /// `r.try_push_from(x)` of a `Ring`: copies `x` (a scalar, or the fields of a class
    /// instance) into the next slot. `false` when the ring is full. No allocation.
    pub fn ring_push(&self, v: &Value) -> Result<bool, SyncError> {
        let q = self.queue()?;
        let shape = q.shape();
        let mut words = [0u64; MAX_RING_FIELDS];
        let words = &mut words[..shape.words()];
        if shape.is_class() {
            let Value::Obj(o) = v else {
                return Err(SyncError::IllTyped);
            };
            let ok = o.with_fields(|fields| {
                fields.len() == words.len()
                    && fields.iter().zip(shape.kinds()).zip(words.iter_mut()).all(
                        |((f, kind), w)| match to_bits(kind, f) {
                            Some(b) => {
                                *w = b;
                                true
                            }
                            None => false,
                        },
                    )
            });
            if !ok {
                return Err(SyncError::IllTyped);
            }
        } else {
            let kind = shape.kinds().next().ok_or(SyncError::IllTyped)?;
            words[0] = to_bits(kind, v).ok_or(SyncError::IllTyped)?;
        }
        q.try_push(words)
            .map_err(|b| SyncError::RingBusy(b.producer))
    }

    /// `r.try_pop_into(x)` of a `Ring` of a class: copies the oldest element into the fields of
    /// `x`, in place. `false` when the ring is empty (and `x` is untouched). A frozen `x` is
    /// refused before anything is taken.
    pub fn ring_pop_into(&self, x: &ClassObj) -> Result<bool, SyncError> {
        let q = self.queue()?;
        let shape = q.shape();
        if !shape.is_class() || x.field_count() != shape.words() {
            return Err(SyncError::IllTyped);
        }
        if x.is_frozen() {
            return Err(SyncError::Frozen);
        }
        let mut words = [0u64; MAX_RING_FIELDS];
        let words = &mut words[..shape.words()];
        match q.try_pop(words) {
            Err(b) => return Err(SyncError::RingBusy(b.producer)),
            Ok(false) => return Ok(false),
            Ok(true) => {}
        }
        for (i, (kind, w)) in shape.kinds().zip(words.iter()).enumerate() {
            let v = from_bits(kind, *w).ok_or(SyncError::IllTyped)?;
            x.update_field(i, |slot| *slot = v)
                .ok_or(SyncError::IllTyped)?;
        }
        Ok(true)
    }

    /// `r.try_pop_or(default)` of a `Ring` of scalars: the oldest element, or `None` when the
    /// ring is empty.
    pub fn ring_pop(&self) -> Result<Option<Value>, SyncError> {
        let q = self.queue()?;
        let shape = q.shape();
        if shape.is_class() {
            return Err(SyncError::IllTyped);
        }
        let mut word = [0u64; 1];
        match q.try_pop(&mut word) {
            Err(b) => Err(SyncError::RingBusy(b.producer)),
            Ok(false) => Ok(None),
            Ok(true) => {
                let kind = shape.kinds().next().ok_or(SyncError::IllTyped)?;
                from_bits(kind, word[0])
                    .map(Some)
                    .ok_or(SyncError::IllTyped)
            }
        }
    }

    /// What `show` prints: `Atomic[int](5)`, or `ParamValues(len 4)`.
    pub fn describe(&self) -> String {
        match self.kind {
            KIND_PARAMS => format!("ParamValues(len {})", self.param_len().unwrap_or(0)),
            KIND_BUFFER_SLOT => match self.slot_buf() {
                Ok(s) => format!(
                    "BufferSlot[{}](pending {}, returned {})",
                    s.elem().name(),
                    s.has_pending(),
                    s.returned()
                ),
                Err(_) => "BufferSlot(?)".to_string(),
            },
            KIND_RING => match self.queue() {
                Ok(q) => format!("Ring(len {} of {})", q.len(), q.capacity()),
                Err(_) => "Ring(?)".to_string(),
            },
            k => {
                let (name, shown) = match (k, self.load()) {
                    (KIND_BOOL, Ok(Value::Bool(b))) => ("bool", b.to_string()),
                    (KIND_INT, Ok(Value::Int(i))) => ("int", i.to_string()),
                    (KIND_FLOAT, Ok(Value::Float(x))) => ("float", crate::show::show_float(x)),
                    _ => ("?", "?".to_string()),
                };
                format!("Atomic[{name}]({shown})")
            }
        }
    }

    /// Whether two handles name the same payload.
    #[inline]
    pub fn same_payload(&self, other: &SyncHandle) -> bool {
        self.payload == other.payload
    }
}

/// The bits a value of the kind's type is stored as.
#[inline]
pub fn to_bits(kind: u32, v: &Value) -> Option<u64> {
    match (kind, v) {
        (KIND_BOOL, Value::Bool(b)) => Some(u64::from(*b)),
        (KIND_INT, Value::Int(i)) => Some(*i as u64),
        (KIND_FLOAT, Value::Float(x)) => Some(x.to_bits()),
        _ => None,
    }
}

/// The value that `bits` are, for the kind (a cell that a host filled with anything but 0 and 1
/// reads as `true` for a `bool`).
#[inline]
pub fn from_bits(kind: u32, bits: u64) -> Option<Value> {
    match kind {
        KIND_BOOL => Some(Value::Bool(bits != 0)),
        KIND_INT => Some(Value::Int(bits as i64)),
        KIND_FLOAT => Some(Value::Float(f64::from_bits(bits))),
        _ => None,
    }
}

/// A handle as it crosses to another isolate: the `Arc` of the payload, so the receiver's new
/// handle names the same state.
#[derive(Debug)]
pub struct SyncCross {
    kind: u32,
    owner: SyncOwner,
}

impl SyncCross {
    pub fn of(h: &SyncHandle) -> SyncCross {
        SyncCross {
            kind: h.kind,
            owner: h.owner.clone(),
        }
    }
}

impl CrossesAsIs for SyncCross {
    fn materialise(&self, _: &mut crate::Core) -> Value {
        match SyncHandle::new(self.kind, self.owner.clone()) {
            Some(h) => Value::Sync(h),
            None => Value::Unit,
        }
    }

    /// The payload's address plus the kind: two handles of one kind over one payload are one
    /// handle, but a host may hand out one cell as an `Atomic[int]` and as an `Atomic[bool]`,
    /// and those must stay two handles of their own kinds (merged, the receiver would get an
    /// `Atomic[int]` where its type says `Atomic[bool]`). Payloads are at least
    /// `PAYLOAD_ALIGN` apart and every kind is below it, so no sum is another payload's.
    fn address(&self) -> usize {
        self.owner.payload() as usize + self.kind as usize
    }
}

/// The least alignment (and so the least distance between two live payloads) of a payload.
const PAYLOAD_ALIGN: usize = 8;
const _: () = {
    assert!(std::mem::align_of::<AtomicCell>() >= PAYLOAD_ALIGN);
    assert!(std::mem::align_of::<AtomicArray>() >= PAYLOAD_ALIGN);
    assert!(std::mem::size_of::<AtomicCell>() >= PAYLOAD_ALIGN);
    assert!(std::mem::size_of::<AtomicArray>() >= PAYLOAD_ALIGN);
    assert!((KIND_BUFFER_SLOT as usize) < PAYLOAD_ALIGN);
    assert!(std::mem::align_of::<SlotBuf>() >= PAYLOAD_ALIGN);
    assert!(std::mem::size_of::<SlotBuf>() >= PAYLOAD_ALIGN);
    assert!(std::mem::align_of::<RingBuf>() >= PAYLOAD_ALIGN);
    assert!(std::mem::size_of::<RingBuf>() >= PAYLOAD_ALIGN);
};

#[cfg(test)]
mod tests;
