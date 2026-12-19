//! `BufferSlot[T]`: the buffer swap of real-time design 8.4. The main side builds a whole
//! `Buffer[T]` (a wavetable, an impulse response, a sample) and hands it over; the audio side
//! uses the newest one it has taken and gives the ones it has dropped back, so that **the audio
//! side never allocates and never frees**.
//!
//! The payload behind a [`KIND_BUFFER_SLOT`](super::KIND_BUFFER_SLOT) handle is a [`SlotBuf`], a
//! `repr(C)` struct. A published buffer is a [`Published`] behind an `Arc`; the slot holds it as
//! the raw pointer of `Arc::into_raw` (the address of the `Published`, never of the std-private
//! `ArcInner`), so that the audio side moves it around with no count, and so no allocation or
//! free.
//!
//! # The protocol
//!
//! ```text
//! pending: AtomicPtr   the buffer published and not yet latched (main stores, audio takes)
//! cur:     audio only  the buffer in use, with cur_ptr, cur_len and swapped (what `current()` and
//!                      `swapped()` read: written by the latch, read by the compiled code that
//!                      the same thread runs after it)
//! ret:     4 slots, ret_tail (audio writes) and ret_head (main writes): the SPSC queue that
//!                      gives buffers back
//!
//! publish(new)  main:   (room in ret? else Err)   old = pending.swap(new, AcqRel)
//!                       old non-null: the audio side never took it, so it is ours: drop it now
//! latch         audio:  room in ret? (acquire ret_head) else do nothing
//!                       p = pending.swap(null, AcqRel)
//!                       p null: swapped = 0
//!                       else: ret[tail] = cur (if any); ret_tail = tail + 1 (release);
//!                             cur = p; cur_ptr, cur_len = p's; swapped = 1
//! collect       main:   while ret_head != ret_tail (acquire): drop(ret[head]); ret_head += 1 (release)
//! ```
//!
//! **Why nothing is leaked, freed twice or used after it was freed.** Every pointer has one
//! owner at a time: `pending` (until a swap takes it), the audio side (`cur`), the queue (until
//! `collect` takes it), or the main side's local. A swap moves ownership atomically, so exactly
//! one of `publish` and the latch gets a pending buffer. The audio side frees nothing: it gives
//! a buffer back only after it stopped reading it (its next `current()` reads the new one), and
//! the release store of `ret_tail` is what lets the main side's free (an acquire of it) come after
//! those reads. The elements of a buffer were written by the main side before the `AcqRel` swap
//! that published it, and the audio side reads them after the `AcqRel` swap that took it.
//!
//! **Why the latch checks the queue first.** The queue has [`RETURN_CAP`] places and a latch gives
//! at most one buffer back, so a latch that finds no room does nothing (the pending buffer stays
//! where it is for the next one) instead of losing a buffer. `publish` collects first when the
//! queue is full (it runs on the main side, where freeing is allowed), so a plug-in that never
//! calls `collect()` between publishes still publishes; that is a convenience and not what keeps
//! the queue safe.
//!
//! # Who may call what
//!
//! One thread at a time on each side. The Rust API checks it as the ring's does: `publish` and
//! `collect` take the main flag for their duration, `latch` and the reading of the current
//! buffer take the audio flag, and a second concurrent caller gets [`SlotBusy`].
//! [`SlotBuf::latch_raw`] is the same latch without the flag, `unsafe` because it trusts the
//! caller to be the only audio side.
//!
//! **The latch is the host's, never compiled code's** (design 8.4): the Rust layer latches every
//! slot of the processor once per block, before the compiled call. Compiled code only reads
//! `cur_ptr`, `cur_len` and `swapped` (plain loads, no flag: it is the audio side by contract),
//! so a slice it took from `current()` names a buffer that stays current, and so alive, until
//! the call returns. A latch inside the call would give that buffer back while the slice still
//! reads it, and the main side's `collect` could free it under the read.

use std::fmt;
use std::mem::{offset_of, size_of};
use std::ptr::{self, NonNull};
use std::sync::Arc;

// The loom versions are for this crate's own model tests only (`cfg(all(test, loom))`), as in
// `ring.rs`.
#[cfg(not(all(test, loom)))]
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};

#[cfg(all(test, loom))]
use loom::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};

use crate::buf::{self, ElemKind, MAX_BYTES};

/// The places of the queue that gives buffers back (a power of two).
pub const RETURN_CAP: usize = 4;

/// One buffer handed over: its block of elements, which nothing writes any more.
#[repr(C)]
pub struct Published {
    /// The first element: an 8-aligned block of `len` elements (dangling when `len` is 0).
    ptr: *mut u8,
    /// The number of elements.
    len: usize,
    elem: ElemKind,
    /// Under loom, one word that stands for the elements: the main side writes it before it
    /// publishes, the audio side reads it after it latched, and the drop writes it, so a read
    /// that is not ordered after the write, or a read of a freed buffer, is a race loom reports.
    #[cfg(all(test, loom))]
    witness: loom::cell::UnsafeCell<u64>,
}

// SAFETY: the block is plain memory that is written before the buffer is published and only
// read afterwards (until the one drop), the hand-over being the `AcqRel` swaps of the protocol.
unsafe impl Send for Published {}
// SAFETY: as for `Send`: no `&Published` is used to write.
unsafe impl Sync for Published {}

impl fmt::Debug for Published {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Published({}[{}])", self.elem.name(), self.len)
    }
}

impl Published {
    /// The memory of a buffer, taken by [`crate::buf::BufObj::take_block`].
    ///
    /// # Safety
    /// `block` and `len` are what `take_block` gave for a buffer of `elem`: an 8-aligned block of
    /// `len * elem.size()` bytes (dangling when that is 0) that nothing else owns.
    pub unsafe fn from_block(elem: ElemKind, block: *mut u8, len: usize) -> Arc<Published> {
        Arc::new(Published {
            ptr: block,
            len,
            elem,
            #[cfg(all(test, loom))]
            witness: loom::cell::UnsafeCell::new(0),
        })
    }

    /// A buffer of `bytes.len() / elem.size()` elements that holds a copy of `bytes` (the
    /// machine's byte order): for a host that builds a buffer without a script. `None` when the
    /// length is not a whole number of elements or is over the buffer limit. Allocates.
    pub fn from_bytes(elem: ElemKind, bytes: &[u8]) -> Option<Arc<Published>> {
        if !bytes.len().is_multiple_of(elem.size()) || bytes.len() > MAX_BYTES {
            return None;
        }
        let block = if bytes.is_empty() {
            NonNull::<u64>::dangling().as_ptr().cast::<u8>()
        } else {
            buf::alloc_block(bytes.len())
        };
        if !bytes.is_empty() {
            // SAFETY: the new block holds `bytes.len()` bytes and is not `bytes`.
            unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), block, bytes.len()) };
        }
        // SAFETY: an 8-aligned block of exactly those bytes, owned by nobody else.
        Some(unsafe { Published::from_block(elem, block, bytes.len() / elem.size()) })
    }

    /// The element type.
    pub fn elem(&self) -> ElemKind {
        self.elem
    }

    /// The number of elements.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The address of the first element (8-aligned; not to be read when `len` is 0).
    pub fn as_ptr(&self) -> *mut u8 {
        self.ptr
    }

    /// The elements as bytes, copied out.
    pub fn to_bytes(&self) -> Vec<u8> {
        let n = self.len * self.elem.size();
        let mut out = vec![0u8; n];
        if n != 0 {
            // SAFETY: the block holds `n` bytes that nothing writes; `out` is another block.
            unsafe { ptr::copy_nonoverlapping(self.ptr, out.as_mut_ptr(), n) };
        }
        out
    }

    /// Under loom: the word that stands for the elements, as the main side wrote it.
    #[cfg(all(test, loom))]
    fn read_witness(&self) -> u64 {
        // SAFETY: loom checks that no write is concurrent with this read.
        self.witness.with(|p| unsafe { *p })
    }

    /// Under loom: the main side writes the elements (before it publishes).
    #[cfg(all(test, loom))]
    fn write_witness(&self, v: u64) {
        // SAFETY: loom checks that nothing else touches it at the same time.
        self.witness.with_mut(|p| unsafe { *p = v })
    }
}

impl Drop for Published {
    fn drop(&mut self) {
        #[cfg(all(test, loom))]
        self.write_witness(u64::MAX);
        // SAFETY: a non-empty block came from `alloc_block` or from a buffer's storage with this
        // size (`from_block`'s contract), and is freed only here.
        unsafe { buf::free_block(self.ptr, self.len * self.elem.size()) };
    }
}

/// Why a `BufferSlot` call was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotError {
    /// The buffer's element type is not the slot's.
    Elem,
    /// The queue that gives buffers back was still full after `publish` collected it (which the
    /// protocol does not let happen; kept so that a refusal is an error and not a lost buffer).
    Full,
    /// The side is in use by another call at this moment.
    Busy(SlotBusy),
    /// More bytes of elements than a buffer may hold ([`MAX_BYTES`]).
    TooLarge,
}

/// One side of the slot is in use by another call at this moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotBusy {
    /// Whether the main side (`publish`, `collect`) was the busy one, and not the audio side.
    pub main: bool,
}

impl fmt::Display for SlotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SlotError::Elem => f.write_str("a buffer of another element type than the slot's"),
            SlotError::Full => f.write_str(
                "the `BufferSlot` has no room to give buffers back, even after collecting them",
            ),
            SlotError::TooLarge => write!(
                f,
                "a buffer of more than {MAX_BYTES} bytes, the most a buffer may hold"
            ),
            SlotError::Busy(b) => write!(
                f,
                "the {} side of this `BufferSlot` is in use by another thread at this moment (a `BufferSlot` has one thread on each side)",
                if b.main { "main" } else { "audio" }
            ),
        }
    }
}

/// The payload of a `BufferSlot[T]` (see the module documentation).
///
/// `repr(C)`: compiled code reads `cur_ptr`, `cur_len` and `swapped` by offset (the layout's
/// `sync.buffer_slot.*`), on the audio thread, after the host's latch on that thread wrote them.
#[repr(C)]
pub struct SlotBuf {
    /// The buffer published and not yet latched: an `Arc::into_raw` pointer, or null. Exchanged
    /// (`AcqRel`) by `publish` and the latch.
    pending: AtomicPtr<Published>,
    /// The address of the first element of the current buffer (0 before the first latch).
    /// Written by the latch, read by `current()`: the audio thread's.
    cur_ptr: AtomicU64,
    /// The length of the current buffer, in elements.
    cur_len: AtomicU64,
    /// 1 when the last latch installed a buffer, else 0.
    swapped: AtomicU64,
    /// The `Arc::into_raw` pointer of the current buffer, or null. The audio thread's.
    cur: AtomicPtr<Published>,
    /// The next place of `ret` to fill: only the audio side stores it.
    ret_tail: AtomicU64,
    /// The next place of `ret` to empty: only the main side stores it.
    ret_head: AtomicU64,
    /// The buffers given back, oldest first from `ret_head`.
    ret: [AtomicPtr<Published>; RETURN_CAP],
    elem: ElemKind,
    /// Taken by `publish` and `collect` for their duration.
    main: AtomicBool,
    /// Taken by a checked latch and a checked read of the current buffer.
    audio: AtomicBool,
}

impl fmt::Debug for SlotBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SlotBuf({})", self.elem.name())
    }
}

// SAFETY: the raw pointers are `Arc<Published>` pointers that the protocol moves between the
// threads with the atomic accesses described in the module documentation; `Published` is
// `Send + Sync`.
unsafe impl Send for SlotBuf {}
// SAFETY: as for `Send`: every shared access is atomic.
unsafe impl Sync for SlotBuf {}

impl SlotBuf {
    /// Offset of `cur_ptr` (a `u64`), which compiled code reads.
    pub const CUR_PTR: usize = offset_of!(SlotBuf, cur_ptr);
    /// Offset of `cur_len` (a `u64`).
    pub const CUR_LEN: usize = offset_of!(SlotBuf, cur_len);
    /// Offset of `swapped` (a `u64`, 0 or 1).
    pub const SWAPPED: usize = offset_of!(SlotBuf, swapped);
    /// Size of the payload.
    pub const SIZE: usize = size_of::<SlotBuf>();

    /// A slot for buffers of `elem` with nothing published.
    pub fn new(elem: ElemKind) -> Arc<SlotBuf> {
        Arc::new(SlotBuf {
            pending: AtomicPtr::new(ptr::null_mut()),
            cur_ptr: AtomicU64::new(0),
            cur_len: AtomicU64::new(0),
            swapped: AtomicU64::new(0),
            cur: AtomicPtr::new(ptr::null_mut()),
            ret_tail: AtomicU64::new(0),
            ret_head: AtomicU64::new(0),
            ret: std::array::from_fn(|_| AtomicPtr::new(ptr::null_mut())),
            elem,
            main: AtomicBool::new(false),
            audio: AtomicBool::new(false),
        })
    }

    /// The element type of the buffers.
    pub fn elem(&self) -> ElemKind {
        self.elem
    }

    /// Starts a `publish`: takes the main side and makes sure the queue has room, collecting the
    /// buffers the audio side gave back when it has none (this is the main side, where freeing
    /// is allowed). The buffer to hand over is made (or taken from its owner) only after this
    /// succeeded, so a refusal loses nothing. Dropping the guard without [`Publishing::send`]
    /// publishes nothing.
    pub fn begin_publish(&self) -> Result<Publishing<'_>, SlotError> {
        if self
            .main
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(SlotError::Busy(SlotBusy { main: true }));
        }
        let guard = Publishing { slot: self };
        if self.queue_full() {
            self.collect_held();
            // While this side holds the main flag nothing new is published, so at most one
            // buffer (the pending one) can be taken by a latch and given back after the collect:
            // the queue cannot be full again. Kept as a check all the same.
            if self.queue_full() {
                return Err(SlotError::Full);
            }
        }
        Ok(guard)
    }

    /// Whether the return queue has no room, as the main side sees it.
    fn queue_full(&self) -> bool {
        let t = self.ret_tail.load(Ordering::Acquire);
        let h = self.ret_head.load(Ordering::Relaxed);
        t.wrapping_sub(h) >= RETURN_CAP as u64
    }

    /// `publish` of a whole buffer: [`SlotBuf::begin_publish`] and `send`. `true` when it
    /// replaced a buffer the audio side had not taken (which was freed here).
    pub fn publish(&self, new: Arc<Published>) -> Result<bool, SlotError> {
        if new.elem != self.elem {
            return Err(SlotError::Elem);
        }
        Ok(self.begin_publish()?.send(new))
    }

    /// [`SlotBuf::publish`] without the check for room in the return queue: what a publish that
    /// raced a latch looks like (it saw room, and by the time its buffer was in, the queue was
    /// full). The protocol is safe against it because the latch checks for room itself and
    /// leaves the buffer pending when there is none; the tests that say so need a way to make
    /// that state without a race.
    #[doc(hidden)]
    pub fn publish_past_the_room_check(&self, new: Arc<Published>) -> Result<bool, SlotError> {
        if new.elem != self.elem {
            return Err(SlotError::Elem);
        }
        if self
            .main
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(SlotError::Busy(SlotBusy { main: true }));
        }
        Ok(Publishing { slot: self }.send(new))
    }

    /// Frees the buffers the audio side gave back; how many. Main side.
    pub fn collect(&self) -> Result<usize, SlotBusy> {
        if self
            .main
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(SlotBusy { main: true });
        }
        let n = self.collect_held();
        self.main.store(false, Ordering::Release);
        Ok(n)
    }

    /// [`SlotBuf::collect`] by a caller that holds the main side already.
    fn collect_held(&self) -> usize {
        let mut n = 0;
        let mut h = self.ret_head.load(Ordering::Relaxed);
        while h != self.ret_tail.load(Ordering::Acquire) {
            let p = self.ret[h as usize % RETURN_CAP].load(Ordering::Relaxed);
            // The place is the audio side's again once `ret_head` has passed it.
            self.ret_head.store(h.wrapping_add(1), Ordering::Release);
            h = h.wrapping_add(1);
            // SAFETY: `p` is the `Arc::into_raw` pointer of a buffer the audio side gave back:
            // the queue owned it until this pop, and the acquire load of `ret_tail` ordered the
            // audio side's reads of it before this free.
            drop(unsafe { Arc::from_raw(p) });
            n += 1;
        }
        n
    }

    /// The buffers waiting in the return queue, as seen now.
    pub fn returned(&self) -> usize {
        let t = self.ret_tail.load(Ordering::Acquire);
        let h = self.ret_head.load(Ordering::Acquire);
        t.wrapping_sub(h) as usize
    }

    /// Whether a published buffer waits for a latch, as seen now.
    pub fn has_pending(&self) -> bool {
        !self.pending.load(Ordering::Acquire).is_null()
    }

    /// The audio side's latch: takes the buffer published last, if any, and gives the previous
    /// one back. `true` when a buffer was installed (what `swapped()` says until the next
    /// latch). Nothing is allocated or freed.
    ///
    /// # Safety
    /// The caller is the only user of the audio side for the duration of the call, and calls on
    /// different threads are ordered by something (a lock, a join, an edge of the host).
    pub unsafe fn latch_raw(&self) -> bool {
        let t = self.ret_tail.load(Ordering::Relaxed);
        let h = self.ret_head.load(Ordering::Acquire);
        // No room to give the old buffer back: leave the new one where it is.
        let p = if t.wrapping_sub(h) >= RETURN_CAP as u64 {
            ptr::null_mut()
        } else {
            self.pending.swap(ptr::null_mut(), Ordering::AcqRel)
        };
        if p.is_null() {
            self.swapped.store(0, Ordering::Relaxed);
            return false;
        }
        let old = self.cur.load(Ordering::Relaxed);
        if !old.is_null() {
            self.ret[t as usize % RETURN_CAP].store(old, Ordering::Relaxed);
            self.ret_tail.store(t.wrapping_add(1), Ordering::Release);
        }
        self.cur.store(p, Ordering::Relaxed);
        // SAFETY: `p` came out of `pending`, so this side owns it and it is alive; its fields were
        // written before the release swap that published it and the acquire swap above saw them.
        let (ptr, len) = unsafe { ((*p).ptr as u64, (*p).len as u64) };
        self.cur_ptr.store(ptr, Ordering::Relaxed);
        self.cur_len.store(len, Ordering::Relaxed);
        self.swapped.store(1, Ordering::Relaxed);
        true
    }

    /// [`SlotBuf::latch_raw`] for a caller that may share the audio side with another thread:
    /// the side is taken for the call, and `Err` says another call holds it.
    pub fn latch(&self) -> Result<bool, SlotBusy> {
        if self
            .audio
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(SlotBusy { main: false });
        }
        // SAFETY: the flag makes this the only user of the audio side, and its release below and
        // acquire above order this call with the next one on any thread.
        let r = unsafe { self.latch_raw() };
        self.audio.store(false, Ordering::Release);
        Ok(r)
    }

    /// The current buffer as `current()` reads it: the address of its first element and its
    /// length (0 and 0 before the first latch). The audio side's.
    ///
    /// # Safety
    /// As for [`SlotBuf::latch_raw`]: no latch runs at the same time. The address is valid until
    /// the buffer is given back by the next latch that installs another and the main side
    /// collects it.
    pub unsafe fn current_raw(&self) -> (u64, u64) {
        (
            self.cur_ptr.load(Ordering::Relaxed),
            self.cur_len.load(Ordering::Relaxed),
        )
    }

    /// Whether the last latch installed a buffer. The audio side's.
    ///
    /// # Safety
    /// As for [`SlotBuf::current_raw`].
    pub unsafe fn swapped_raw(&self) -> bool {
        self.swapped.load(Ordering::Relaxed) != 0
    }

    /// [`SlotBuf::swapped_raw`] with the audio side taken for the call.
    pub fn swapped(&self) -> Result<bool, SlotBusy> {
        if self
            .audio
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(SlotBusy { main: false });
        }
        // SAFETY: the flag makes this the only user of the audio side.
        let r = unsafe { self.swapped_raw() };
        self.audio.store(false, Ordering::Release);
        Ok(r)
    }

    /// Takes the audio side for as long as the returned [`SlotHold`] lives: what an embedder that
    /// runs compiled code on the slot does for the life of its activation (design 8.3). Every
    /// checked audio-side call ([`SlotBuf::latch`], [`SlotBuf::swapped`],
    /// [`SlotBuf::current_shared`], so the interpreter's `latch`, `current` and `swapped` of any
    /// copy of the handle, on any thread) then fails [`SlotBusy`] instead of racing the code
    /// that reads the buffer in place, while compiled code (which takes no flag) and the
    /// holder's own [`SlotHold::latch`] are unaffected. The main side (`publish`, `collect`) is
    /// not touched.
    ///
    /// # Errors
    ///
    /// [`SlotBusy`] if the audio side is held already (by another hold) or a checked call is
    /// inside it at this moment.
    pub fn hold_audio(self: &Arc<Self>) -> Result<SlotHold, SlotBusy> {
        if self
            .audio
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(SlotBusy { main: false });
        }
        Ok(SlotHold {
            slot: Arc::clone(self),
            latching: AtomicBool::new(false),
        })
    }

    /// The current buffer, shared: one more owner of it, so that it outlives a latch that gives
    /// it back and a `collect` that frees it, for as long as the caller keeps this (what the
    /// interpreter's view does). `None` before the first latch. The audio side taken for the
    /// call. Dropping the returned `Arc` may free the buffer, on the dropping thread.
    pub fn current_shared(&self) -> Result<Option<Arc<Published>>, SlotBusy> {
        if self
            .audio
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(SlotBusy { main: false });
        }
        let p = self.cur.load(Ordering::Relaxed);
        let out = if p.is_null() {
            None
        } else {
            // SAFETY: `p` is the pointer of an `Arc<Published>` that `cur` owns: a buffer moves to
            // the return queue only in a latch, which cannot run now (the flag is ours), so it
            // is alive and its count includes the one `cur` holds.
            unsafe {
                Arc::increment_strong_count(p);
                Some(Arc::from_raw(p))
            }
        };
        self.audio.store(false, Ordering::Release);
        Ok(out)
    }

    /// Under loom: the word of the current buffer that the main side wrote, read by the audio
    /// side (a race with the main side's write, or with the drop, is reported by loom).
    #[cfg(all(test, loom))]
    fn current_witness(&self) -> Option<u64> {
        let p = self.cur.load(Ordering::Relaxed);
        // SAFETY: `p` is the buffer `cur` owns; loom checks the read against the writes.
        (!p.is_null()).then(|| unsafe { (*p).read_witness() })
    }
}

/// The audio side of a slot, held (see [`SlotBuf::hold_audio`]): released when this is dropped.
///
/// `Send + Sync`, so a host keeps it in its activation state and moves it to the audio thread.
/// Leaking it (`mem::forget`) leaves the side held for ever, which is what a leaked activation
/// wants: the buffer compiled code may still read stays unreachable to the interpreter.
pub struct SlotHold {
    slot: Arc<SlotBuf>,
    /// Taken by each audio-side call of the hold for its duration, so two threads that call it at once get
    /// [`SlotBusy`] and not a race.
    latching: AtomicBool,
}

impl fmt::Debug for SlotHold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SlotHold({})", self.slot.elem.name())
    }
}

impl SlotHold {
    /// The held slot. Its checked audio-side calls fail while this lives.
    pub fn slot(&self) -> &Arc<SlotBuf> {
        &self.slot
    }

    /// The audio side's latch, through the hold ([`SlotBuf::latch_raw`] with no per-call flag
    /// on the slot's own, which this holds). `Err` when another call through this hold is inside
    /// it.
    ///
    /// # Safety
    ///
    /// The caller is the slot's audio side: no compiled code runs on the graph that holds the
    /// slot while this call does (a latch gives the previous buffer back, and code that holds a
    /// view of it would read freed memory once the main side collects it). That is, call it
    /// only between entries, from the embedder's audio thread (or a thread ordered with it).
    pub unsafe fn latch(&self) -> Result<bool, SlotBusy> {
        self.with_audio(|slot| {
            // SAFETY: the slot's audio flag is held by this value, so no checked call uses the
            // side, and `latching` makes this the only call through the hold; the caller's
            // contract keeps compiled code off the buffer.
            unsafe { slot.latch_raw() }
        })
    }

    /// [`SlotBuf::swapped`] through the hold. `Err` when another call through this hold is
    /// inside it.
    ///
    /// # Safety
    ///
    /// As for [`SlotHold::latch`]: only the audio side, between entries.
    pub unsafe fn swapped(&self) -> Result<bool, SlotBusy> {
        // SAFETY: as in `latch`; the caller's contract.
        self.with_audio(|slot| unsafe { slot.swapped_raw() })
    }

    /// [`SlotBuf::current_shared`] through the hold. `Err` when another call through this hold
    /// is inside it.
    ///
    /// # Safety
    ///
    /// As for [`SlotHold::latch`]: only the audio side, between entries (the buffer's owner
    /// moves only in a latch, which this call excludes through the hold's own flag).
    pub unsafe fn current_shared(&self) -> Result<Option<Arc<Published>>, SlotBusy> {
        self.with_audio(|slot| {
            let p = slot.cur.load(Ordering::Relaxed);
            if p.is_null() {
                None
            } else {
                // SAFETY: `p` is the pointer of an `Arc<Published>` that `cur` owns; a buffer
                // leaves `cur` only in a latch, which cannot run now (`latching` is ours).
                unsafe {
                    Arc::increment_strong_count(p);
                    Some(Arc::from_raw(p))
                }
            }
        })
    }

    /// Runs `f` with `latching` taken, so that two threads in the hold's calls get
    /// [`SlotBusy`] and not a race; its release and the next acquire order the calls.
    fn with_audio<R>(&self, f: impl FnOnce(&SlotBuf) -> R) -> Result<R, SlotBusy> {
        // A compare-exchange, not a swap: a call that loses writes nothing, so the flag's last
        // write is always the winner's release.
        if self
            .latching
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(SlotBusy { main: false });
        }
        let r = f(&self.slot);
        self.latching.store(false, Ordering::Release);
        Ok(r)
    }
}

impl Drop for SlotHold {
    fn drop(&mut self) {
        self.slot.audio.store(false, Ordering::Release);
    }
}

/// A `publish` that has taken the main side and found room: [`Publishing::send`] completes it.
pub struct Publishing<'a> {
    slot: &'a SlotBuf,
}

impl Publishing<'_> {
    /// Publishes `new` (of the slot's element type). `true` when it replaced a buffer that the
    /// audio side had not taken, which is freed here.
    pub fn send(self, new: Arc<Published>) -> bool {
        debug_assert_eq!(new.elem, self.slot.elem);
        let raw = Arc::into_raw(new).cast_mut();
        let old = self.slot.pending.swap(raw, Ordering::AcqRel);
        if old.is_null() {
            return false;
        }
        // SAFETY: `old` is the pointer of a buffer that was in `pending`: the audio side never
        // took it (the swap is atomic), so the main side owns it and nobody else reads it.
        drop(unsafe { Arc::from_raw(old) });
        true
    }
}

impl Drop for Publishing<'_> {
    fn drop(&mut self) {
        self.slot.main.store(false, Ordering::Release);
    }
}

impl Drop for SlotBuf {
    fn drop(&mut self) {
        let free = |p: *mut Published| {
            if !p.is_null() {
                // SAFETY: every non-null pointer in the slot is an `Arc::into_raw` pointer that
                // the slot owns, and it is freed once (we have `&mut self`, so no thread uses it).
                drop(unsafe { Arc::from_raw(p) });
            }
        };
        free(self.pending.load(Ordering::Acquire));
        free(self.cur.load(Ordering::Acquire));
        let (mut h, t) = (
            self.ret_head.load(Ordering::Acquire),
            self.ret_tail.load(Ordering::Acquire),
        );
        while h != t {
            free(self.ret[h as usize % RETURN_CAP].load(Ordering::Acquire));
            h = h.wrapping_add(1);
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests;

#[cfg(all(test, loom))]
mod loom_tests;
