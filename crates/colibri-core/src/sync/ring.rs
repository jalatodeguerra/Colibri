//! `Ring[T]`: the bounded single-producer single-consumer queue of real-time design 8.4.
//!
//! The payload behind a [`KIND_RING`](super::KIND_RING) handle is a [`RingBuf`], a `repr(C)`
//! struct with its capacity, the number of 8-byte words of a slot, the address of the slot block
//! and the two indices. Scalars and class instances are copied **flat** into preallocated slots:
//! one `u64` word per value or per field (`bool` as 0 or 1, `int` as itself, `float` by
//! `f64::to_bits`, the words of [`to_bits`](super::to_bits)). A push or a pop never allocates,
//! locks or waits.
//!
//! # The protocol
//!
//! ```text
//! tail: next slot to write (only the producer stores it)      head: next slot to read (only the consumer)
//!
//! push:  t = tail (own)       h = head.load(Acquire)    full when t - h >= cap
//!        write slot[t & (cap - 1)]                      tail.store(t + 1, Release)
//! pop:   h = head (own)       t = tail.load(Acquire)    empty when h == t
//!        read slot[h & (cap - 1)]                       head.store(h + 1, Release)
//! ```
//!
//! The slot words are plain memory: the release store of an index publishes the slot to the other
//! side, which reads it only after an acquire load of that index, and the consumer's release of
//! `head` is what lets the producer overwrite the slot. The indices count for ever (a `u64`
//! cannot wrap in a lifetime) and are compared by subtraction, so full and empty are told apart
//! without wasting a slot. They sit on cache lines of their own.
//!
//! # Who may call what
//!
//! There is **one producer and one consumer at a time**. The Rust API of this module and the
//! interpreter's operations check it ([`RingBuf::try_push`], [`RingBuf::try_pop`]): each end has
//! a flag that a call takes for its duration, a second concurrent caller of one end gets
//! [`RingBusy`] instead of a data race (the flag's acquire and release also order two calls of
//! one end that run on different threads one after the other). Compiled code does **not** take
//! the flags (it is one end by contract: on the audio thread, design 8.3/8.4): it runs the
//! protocol above on the payload's fields, and the Vm (the other end) uses the checked API.
//! [`RingBuf::push_raw`] and [`RingBuf::pop_raw`] are that protocol, `unsafe` because they trust
//! the caller to be the only user of the end.

use std::fmt;
use std::mem::{offset_of, size_of};
use std::sync::Arc;

// The loom versions are for this crate's own model tests only (`cfg(all(test, loom))`): `loom`
// is a dev-dependency, and a dependent built with `--cfg loom` for its own models gets the real
// atomics here, so that it still builds.
#[cfg(not(all(test, loom)))]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[cfg(all(test, loom))]
use loom::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::{KIND_BOOL, KIND_FLOAT, KIND_INT};

/// The most words (fields) a slot has. A class element with more fields is refused.
pub const MAX_RING_FIELDS: usize = 30;

/// The most slots a ring has.
pub const MAX_RING_CAPACITY: usize = 1 << 24;

/// The most words of slot memory a ring has in all (512 MiB).
pub const MAX_RING_WORDS: usize = 1 << 26;

/// One word of slot memory. Plain memory, not an atomic: the indices publish it.
#[cfg(not(all(test, loom)))]
#[repr(transparent)]
struct SlotCell(std::cell::UnsafeCell<u64>);

#[cfg(all(test, loom))]
struct SlotCell(loom::cell::UnsafeCell<u64>);

#[cfg(not(all(test, loom)))]
impl SlotCell {
    fn new(v: u64) -> SlotCell {
        SlotCell(std::cell::UnsafeCell::new(v))
    }
    /// # Safety
    /// No other thread writes this word, or reads it, at the same time.
    unsafe fn read(&self) -> u64 {
        // SAFETY: the caller's contract.
        unsafe { *self.0.get() }
    }
    /// # Safety
    /// No other thread reads or writes this word at the same time.
    unsafe fn write(&self, v: u64) {
        // SAFETY: the caller's contract.
        unsafe { *self.0.get() = v }
    }
}

#[cfg(all(test, loom))]
impl SlotCell {
    fn new(v: u64) -> SlotCell {
        SlotCell(loom::cell::UnsafeCell::new(v))
    }
    unsafe fn read(&self) -> u64 {
        // SAFETY: loom checks the contract.
        self.0.with(|p| unsafe { *p })
    }
    unsafe fn write(&self, v: u64) {
        // SAFETY: loom checks the contract.
        self.0.with_mut(|p| unsafe { *p = v })
    }
}

/// A value on a cache line of its own (no false sharing between the two indices).
#[repr(C, align(64))]
struct Pad<T>(T);

/// The element type of a ring, as far as the queue needs it: how many words a slot has and what
/// each one holds (so that the Vm turns a value into words and back).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RingShape {
    class: bool,
    fields: Box<[u8]>,
}

impl RingShape {
    /// A ring of scalars: `kind` is `KIND_BOOL`, `KIND_INT` or `KIND_FLOAT`.
    pub fn scalar(kind: u32) -> Option<RingShape> {
        let k = field_code(kind)?;
        Some(RingShape {
            class: false,
            fields: Box::new([k]),
        })
    }

    /// A ring of instances of a class whose fields have these kinds, in declaration order: at
    /// least one and at most [`MAX_RING_FIELDS`].
    pub fn class(kinds: &[u32]) -> Option<RingShape> {
        if kinds.is_empty() || kinds.len() > MAX_RING_FIELDS {
            return None;
        }
        let fields: Option<Vec<u8>> = kinds.iter().map(|k| field_code(*k)).collect();
        Some(RingShape {
            class: true,
            fields: fields?.into_boxed_slice(),
        })
    }

    /// The shape that the checker's `RingNew` arguments say: `word` is the number of fields, plus
    /// 256 for a class, and `codes` the kind of each, two bits apiece from the low end.
    pub fn decode(word: i64, codes: i64) -> Option<RingShape> {
        let n = usize::try_from(word & 0xff).ok()?;
        let class = word & 256 != 0;
        // The count is checked before the codes are read: a damaged plan may say up to 255
        // fields, and the shift of a 31st code would overflow.
        if word & !0x1ff != 0 || (!class && n != 1) || n > MAX_RING_FIELDS {
            return None;
        }
        let kinds: Vec<u32> = (0..n).map(|i| ((codes >> (2 * i)) & 3) as u32).collect();
        if class {
            RingShape::class(&kinds)
        } else {
            RingShape::scalar(kinds[0])
        }
    }

    /// Whether the element is a class instance (written in place by a pop) and not a scalar.
    pub fn is_class(&self) -> bool {
        self.class
    }

    /// The kind (`KIND_BOOL`, `KIND_INT` or `KIND_FLOAT`) of each word of a slot.
    pub fn kinds(&self) -> impl ExactSizeIterator<Item = u32> + '_ {
        self.fields.iter().map(|k| u32::from(*k))
    }

    /// The words of a slot.
    pub fn words(&self) -> usize {
        self.fields.len()
    }
}

fn field_code(kind: u32) -> Option<u8> {
    match kind {
        KIND_BOOL | KIND_INT | KIND_FLOAT => Some(kind as u8),
        _ => None,
    }
}

/// Why a ring was not made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RingError {
    /// The capacity is not a power of two, or is zero.
    NotPowerOfTwo(usize),
    /// The capacity is over [`MAX_RING_CAPACITY`], or the slots over [`MAX_RING_WORDS`] words.
    TooBig,
}

impl fmt::Display for RingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RingError::NotPowerOfTwo(n) => {
                write!(f, "a `Ring` capacity must be a power of two, found {n}")
            }
            RingError::TooBig => write!(
                f,
                "a `Ring` of that size is too big (at most {MAX_RING_CAPACITY} slots and \
                 {MAX_RING_WORDS} words)"
            ),
        }
    }
}

/// One end of the ring is in use by another call at this moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RingBusy {
    /// Whether the producer end (a push) was the busy one, and not the consumer's.
    pub producer: bool,
}

/// One of the two ends of a ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RingEnd {
    /// The end that pushes.
    Producer,
    /// The end that pops.
    Consumer,
}

/// An end of a ring, held (see [`RingBuf::hold_end`]): released when this is dropped.
///
/// `Send + Sync`, so a host keeps it in its activation state. Leaking it leaves the end held
/// for ever.
pub struct RingEndHold {
    ring: Arc<RingBuf>,
    end: RingEnd,
}

impl fmt::Debug for RingEndHold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RingEndHold({:?})", self.end)
    }
}

impl RingEndHold {
    /// The end held.
    pub fn end(&self) -> RingEnd {
        self.end
    }

    /// The ring.
    pub fn ring(&self) -> &Arc<RingBuf> {
        &self.ring
    }
}

impl Drop for RingEndHold {
    fn drop(&mut self) {
        let flag = match self.end {
            RingEnd::Producer => &self.ring.producing,
            RingEnd::Consumer => &self.ring.consuming,
        };
        flag.store(false, Ordering::Release);
    }
}

/// The payload of a `Ring[T]` (see the module documentation).
///
/// `cap`, `words` and `slots` are private and never change after construction: compiled code
/// trusts them (the indices are masked with `cap - 1` and a slot is at `slots + 8 * words * i`).
#[repr(C)]
pub struct RingBuf {
    /// The number of slots, a power of two.
    cap: u64,
    /// `cap - 1`: the mask of an index.
    mask: u64,
    /// The words (fields) of a slot.
    nfields: u64,
    /// The first word of the slot block (`store`'s block, which never moves). Null under loom,
    /// which has no compiled code.
    slots: *const u64,
    /// The index of the next slot to write: only the producer stores it.
    tail: Pad<AtomicU64>,
    /// The index of the next slot to read: only the consumer stores it.
    head: Pad<AtomicU64>,
    /// Taken by a checked push for its duration.
    producing: AtomicBool,
    /// Taken by a checked pop for its duration.
    consuming: AtomicBool,
    /// The slot memory: `cap * words` words, owned by the payload.
    store: Vec<SlotCell>,
    shape: RingShape,
}

// SAFETY: `slots` points into the block of `store`, which the payload owns and never resizes or
// moves while it lives. The slot words are plain memory that the protocol hands from one thread
// to the other through the release and acquire accesses of `tail` and `head`; the unsafe
// accessors say who may touch which slot, and the checked API enforces one thread per end.
unsafe impl Send for RingBuf {}
// SAFETY: as for `Send`: every shared access is an atomic one or a slot access ordered by them.
unsafe impl Sync for RingBuf {}

impl fmt::Debug for RingBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RingBuf(capacity {}, fields {})", self.cap, self.nfields)
    }
}

impl RingBuf {
    /// Offset of `cap` (a `u64`).
    pub const CAP: usize = offset_of!(RingBuf, cap);
    /// Offset of `nfields` (a `u64`).
    pub const NFIELDS: usize = offset_of!(RingBuf, nfields);
    /// Offset of `mask` (`cap - 1`, a `u64`).
    pub const MASK: usize = offset_of!(RingBuf, mask);
    /// Offset of `slots` (a pointer).
    pub const SLOTS: usize = offset_of!(RingBuf, slots);
    /// Offset of the producer's index (an `AtomicU64`, on a cache line of its own).
    pub const TAIL: usize = offset_of!(RingBuf, tail);
    /// Offset of the consumer's index.
    pub const HEAD: usize = offset_of!(RingBuf, head);
    /// Size of the payload.
    pub const SIZE: usize = size_of::<RingBuf>();

    /// The words of slot memory a ring of `capacity` slots of this shape has, or why there is no
    /// such ring: what [`RingBuf::new`] checks, without allocating (so that a caller can charge
    /// the memory first).
    pub fn words_for(capacity: usize, shape: &RingShape) -> Result<usize, RingError> {
        if !capacity.is_power_of_two() {
            return Err(RingError::NotPowerOfTwo(capacity));
        }
        let total = capacity
            .checked_mul(shape.words())
            .ok_or(RingError::TooBig)?;
        if capacity > MAX_RING_CAPACITY || total > MAX_RING_WORDS {
            return Err(RingError::TooBig);
        }
        Ok(total)
    }

    /// A ring of `capacity` slots (a power of two) for elements of this shape, all zero.
    pub fn new(capacity: usize, shape: RingShape) -> Result<Arc<RingBuf>, RingError> {
        let total = Self::words_for(capacity, &shape)?;
        let words = shape.words();
        let store: Vec<SlotCell> = (0..total).map(|_| SlotCell::new(0)).collect();
        #[cfg(not(all(test, loom)))]
        let slots = store.as_ptr().cast::<u64>();
        #[cfg(all(test, loom))]
        let slots = std::ptr::null();
        Ok(Arc::new(RingBuf {
            cap: capacity as u64,
            mask: capacity as u64 - 1,
            nfields: words as u64,
            slots,
            tail: Pad(AtomicU64::new(0)),
            head: Pad(AtomicU64::new(0)),
            producing: AtomicBool::new(false),
            consuming: AtomicBool::new(false),
            store,
            shape,
        }))
    }

    /// The number of slots.
    pub fn capacity(&self) -> usize {
        self.cap as usize
    }

    /// The element shape.
    pub fn shape(&self) -> &RingShape {
        &self.shape
    }

    /// The number of elements queued, as seen now (either side may change it at once).
    pub fn len(&self) -> usize {
        let h = self.head.0.load(Ordering::Acquire);
        let t = self.tail.0.load(Ordering::Acquire);
        t.wrapping_sub(h).min(self.cap) as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The producer's side of the protocol: copies `words` into the next slot and publishes it,
    /// or returns `false` when the ring is full. `words.len()` must be the slot's width.
    ///
    /// # Safety
    /// The caller is the only user of the producer end for the duration of the call, and
    /// operations of this end on different threads are ordered by something (a lock, a join, an
    /// edge of the host).
    pub unsafe fn push_raw(&self, words: &[u64]) -> bool {
        assert_eq!(
            words.len() as u64,
            self.nfields,
            "a slot of the wrong width"
        );
        let t = self.tail.0.load(Ordering::Relaxed);
        let h = self.head.0.load(Ordering::Acquire);
        if t.wrapping_sub(h) >= self.cap {
            return false;
        }
        let base = (t & self.mask) as usize * words.len();
        for (i, w) in words.iter().enumerate() {
            // SAFETY: slot `t & (cap - 1)` is not the consumer's: it has taken every slot up to
            // `h` and the acquire load of `head` above made its reads happen before this write;
            // the producer end is ours alone.
            unsafe { self.store[base + i].write(*w) };
        }
        self.tail.0.store(t.wrapping_add(1), Ordering::Release);
        true
    }

    /// The consumer's side: copies the oldest element into `out` and releases its slot, or
    /// returns `false` when the ring is empty. `out.len()` must be the slot's width.
    ///
    /// # Safety
    /// As for [`RingBuf::push_raw`], for the consumer end.
    pub unsafe fn pop_raw(&self, out: &mut [u64]) -> bool {
        assert_eq!(out.len() as u64, self.nfields, "a slot of the wrong width");
        let h = self.head.0.load(Ordering::Relaxed);
        let t = self.tail.0.load(Ordering::Acquire);
        if h == t {
            return false;
        }
        let base = (h & self.mask) as usize * out.len();
        for (i, w) in out.iter_mut().enumerate() {
            // SAFETY: slot `h & (cap - 1)` was published by the release store of `tail` that the
            // acquire load above saw, and the producer does not reuse it before the release
            // store of `head` below; the consumer end is ours alone.
            *w = unsafe { self.store[base + i].read() };
        }
        self.head.0.store(h.wrapping_add(1), Ordering::Release);
        true
    }

    /// [`RingBuf::push_raw`] for a caller that may share the end with another thread: the end is
    /// taken for the call, and `Err` says another call holds it.
    pub fn try_push(&self, words: &[u64]) -> Result<bool, RingBusy> {
        assert_eq!(
            words.len() as u64,
            self.nfields,
            "a slot of the wrong width"
        );
        if self
            .producing
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(RingBusy { producer: true });
        }
        // SAFETY: the flag makes this the only user of the producer end, and its release below
        // and acquire above order this call with the next one on any thread.
        let r = unsafe { self.push_raw(words) };
        self.producing.store(false, Ordering::Release);
        Ok(r)
    }

    /// [`RingBuf::pop_raw`] with the end taken for the call.
    pub fn try_pop(&self, out: &mut [u64]) -> Result<bool, RingBusy> {
        assert_eq!(out.len() as u64, self.nfields, "a slot of the wrong width");
        if self
            .consuming
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(RingBusy { producer: false });
        }
        // SAFETY: as in `try_push`, for the consumer end.
        let r = unsafe { self.pop_raw(out) };
        self.consuming.store(false, Ordering::Release);
        Ok(r)
    }

    /// Takes `end` for as long as the returned [`RingEndHold`] lives: what an embedder that knows
    /// which end its compiled code uses does for the life of its activation. The checked calls
    /// of that end ([`RingBuf::try_push`] or [`RingBuf::try_pop`], and so the interpreter's
    /// `push` and `pop` of any copy of the handle, on any thread) then fail [`RingBusy`]
    /// instead of racing the compiled code, which takes no flag. The other end is not touched
    /// (a held consumer end still lets the producer push), and neither is compiled code. Holding
    /// the consumer end also makes [`RingBuf::snapshot`] busy.
    ///
    /// # Errors
    ///
    /// [`RingBusy`] if the end is held already, or a checked call is inside it at this moment.
    pub fn hold_end(self: &Arc<Self>, end: RingEnd) -> Result<RingEndHold, RingBusy> {
        let flag = match end {
            RingEnd::Producer => &self.producing,
            RingEnd::Consumer => &self.consuming,
        };
        if flag
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(RingBusy {
                producer: end == RingEnd::Producer,
            });
        }
        Ok(RingEndHold {
            ring: Arc::clone(self),
            end,
        })
    }

    /// The two indices (`tail`, `head`) and the words of the queued elements, oldest first,
    /// without taking them: a copy for tests and the differential runner, which compare the state
    /// that two runs left in their rings. It takes the consumer end for the call, so it is
    /// [`RingBusy`] while a pop runs; a push may run meanwhile, as it never writes the slots
    /// between `head` and `tail`. It allocates.
    pub fn snapshot(&self) -> Result<(u64, u64, Vec<u64>), RingBusy> {
        if self
            .consuming
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(RingBusy { producer: false });
        }
        let h = self.head.0.load(Ordering::Relaxed);
        let t = self.tail.0.load(Ordering::Acquire);
        let n = self.nfields as usize;
        let mut out = Vec::with_capacity(t.wrapping_sub(h) as usize * n);
        let mut i = h;
        while i != t {
            let base = (i & self.mask) as usize * n;
            for w in 0..n {
                // SAFETY: slot `i & (cap - 1)` lies between `head` and the `tail` that the acquire
                // load saw: published, and not the producer's until `head` passes it, which only
                // the consumer end (taken) moves.
                out.push(unsafe { self.store[base + w].read() });
            }
            i = i.wrapping_add(1);
        }
        self.consuming.store(false, Ordering::Release);
        Ok((t, h, out))
    }
}

#[cfg(all(test, not(loom)))]
mod tests;

#[cfg(all(test, loom))]
mod loom_tests;
