//! Memory accounting: a counting global allocator and the accounts it charges (ARCHITECTURE §35).
//!
//! A host that wants to know (and later limit) how much memory a `Vm` holds installs
//! [`CountingAlloc`] around its allocator. Every allocation then carries a prefix with the tag of
//! the account that was current on its thread when it was made, and `dealloc` and `realloc`
//! credit that same account, wherever and whenever they run. Each `Vm` owns one account
//! ([`MemAccount`]), and `begin_entry` and `end_entry` make it the current one of the thread.
//!
//! The allocator never fails or panics because of a limit: unwinding out of `GlobalAlloc` is not
//! allowed. It only sets the account's `over` flag, which a safepoint reads.
//!
//! # Accounts
//!
//! The accounts live in a table of leaked slots that is reached without a lock, because the
//! allocator reads it. A slot is named by a tag: its index plus one in the low 32 bits and its
//! generation in the high 32 bits, so tag 0 means "no account". A closed slot is reused only when
//! its `used` is back to 0, which means that no allocation that carries its tag is alive: a late
//! `dealloc` can never credit the next owner of the slot. The generation additionally makes a
//! stale tag (one left in a thread-local by an entry that unwound) resolve to nothing.

use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::collections::VecDeque;
use std::ptr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicPtr, AtomicU32, AtomicU64, Ordering};

/// A global allocator that counts the bytes each account holds. Wrap the allocator the program
/// uses (`System`, or another one) and install the wrapper:
///
/// ```
/// use std::alloc::System;
///
/// #[global_allocator]
/// static ALLOC: colibri_core::mem::CountingAlloc<System> =
///     colibri_core::mem::CountingAlloc(System);
/// # fn main() {}
/// ```
///
/// Each allocation is 16 bytes larger (more for an alignment above 16), and is counted with that
/// prefix.
pub struct CountingAlloc<A: GlobalAlloc>(pub A);

/// The least prefix: a `u64` tag, padded so that the user pointer keeps a 16-byte alignment.
const PREFIX: usize = 16;

/// The size of the prefix of an allocation with this alignment: the user pointer is `prefix`
/// bytes after the block start, and a multiple of the alignment from it.
#[inline]
const fn prefix_for(align: usize) -> usize {
    if align > PREFIX { align } else { PREFIX }
}

/// The layout of the block behind a user layout, and the length of its prefix. `None` when the
/// size does not fit (the allocation then fails like any too-large one).
#[inline]
fn block_layout(layout: Layout) -> Option<(Layout, usize)> {
    let prefix = prefix_for(layout.align());
    let size = layout.size().checked_add(prefix)?;
    let block = Layout::from_size_align(size, layout.align().max(PREFIX)).ok()?;
    Some((block, prefix))
}

/// Where the tag of the allocation at `user` is stored: the last 16 bytes before it.
///
/// # Safety
/// `user` is a pointer this allocator returned (`alloc`, `alloc_zeroed` or `realloc`) for a block
/// that is still live, so that the 16 bytes before it lie in the same block.
#[inline]
unsafe fn tag_slot(user: *mut u8) -> *mut u64 {
    // SAFETY: the caller's: the 16 bytes before `user` are the end of the prefix, in the same
    // block. The block start is 16-aligned and `user` is a multiple of 16 from it, so the result
    // is 8-aligned.
    unsafe { user.sub(PREFIX) as *mut u64 }
}

/// Turns a fresh block into a user pointer: writes the tag of the current account and charges it.
///
/// # Safety
/// `base` is the start of a block of `prefix + size` bytes, aligned to `max(align, 16)`, with
/// `prefix = prefix_for(align)`.
#[inline]
unsafe fn seal(base: *mut u8, prefix: usize, size: usize) -> *mut u8 {
    // SAFETY: the block is `prefix` bytes longer than the user part, so the user pointer is
    // inside it (or one past the end for a zero-sized user part, which `GlobalAlloc` forbids).
    let user = unsafe { base.add(prefix) };
    let tag = current();
    if tag != 0 {
        charge(tag, size + prefix);
    }
    // SAFETY: `tag_slot(user)` is the last 16 bytes of the prefix, inside the block.
    unsafe { tag_slot(user).write(tag) };
    user
}

// SAFETY: every method forwards to the inner allocator with a block that is `prefix` bytes larger
// and aligned at least as strictly, and hands out the pointer `prefix` bytes into it, which keeps
// the alignment the caller asked for (the prefix is a multiple of it). `dealloc` and `realloc`
// undo that offset with the same layout arithmetic, so the inner allocator always sees the pointer
// and layout it handed out.
unsafe impl<A: GlobalAlloc> GlobalAlloc for CountingAlloc<A> {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note_installed();
        let Some((block, prefix)) = block_layout(layout) else {
            return ptr::null_mut();
        };
        // SAFETY: `block` has a non-zero size.
        let base = unsafe { self.0.alloc(block) };
        if base.is_null() {
            return base;
        }
        // SAFETY: `base` is a block of the layout `seal` wants.
        unsafe { seal(base, prefix, layout.size()) }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note_installed();
        let Some((block, prefix)) = block_layout(layout) else {
            return ptr::null_mut();
        };
        // SAFETY: as in `alloc`. The prefix is zeroed too and then overwritten by `seal`.
        let base = unsafe { self.0.alloc_zeroed(block) };
        if base.is_null() {
            return base;
        }
        // SAFETY: as in `alloc`.
        unsafe { seal(base, prefix, layout.size()) }
    }

    #[inline]
    unsafe fn dealloc(&self, user: *mut u8, layout: Layout) {
        // The caller passes a layout `alloc` accepted, so the block layout exists.
        let Some((block, prefix)) = block_layout(layout) else {
            return;
        };
        // SAFETY: `user` came from `alloc` with this layout: its tag is in the prefix and the
        // block starts `prefix` bytes before it.
        unsafe {
            let tag = tag_slot(user).read();
            if tag != 0 {
                credit(tag, layout.size() + prefix);
            }
            self.0.dealloc(user.sub(prefix), block);
        }
    }

    #[inline]
    unsafe fn realloc(&self, user: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let Some((block, prefix)) = block_layout(layout) else {
            return ptr::null_mut();
        };
        let Some(new_block_size) = new_size.checked_add(prefix) else {
            return ptr::null_mut();
        };
        // The new block must be a valid layout too (`realloc` of the inner allocator requires it).
        if Layout::from_size_align(new_block_size, block.align()).is_err() {
            return ptr::null_mut();
        }
        // SAFETY: `user` came from `alloc` with `layout`. The prefix lies in the first bytes of
        // the block, which `realloc` keeps (it copies `min(old, new)` bytes and the prefix is
        // inside both), so the tag is still in front of the moved data. The account is the one
        // recorded: a value that grows after its entry ended still charges the entry that made it. A block with
        // no account is adopted by the current one (below).
        unsafe {
            let tag = tag_slot(user).read();
            let base = self.0.realloc(user.sub(prefix), block, new_block_size);
            if base.is_null() {
                // The old block is untouched and still counted.
                return base;
            }
            if tag != 0 {
                if new_size >= layout.size() {
                    charge(tag, new_size - layout.size());
                } else {
                    credit(tag, layout.size() - new_size);
                }
            } else {
                // A block made outside any account (a host `Vec` argument converted before the
                // entry opened, a global the host built) that is resized inside an entry joins
                // the account that is current: otherwise a script could grow it for free.
                // Nothing is credited, because tag 0 was never charged.
                let now = current();
                if now != 0 && lookup(now).is_some() {
                    charge(now, new_size + prefix);
                    tag_slot(base.add(prefix)).write(now);
                }
            }
            base.add(prefix)
        }
    }
}

// ------------------------------------------------------------------------------------------
// The thread-local current account
// ------------------------------------------------------------------------------------------

thread_local! {
    /// The tag of the account that allocations on this thread are charged to; 0 for none. A const
    /// `Cell<u64>` has no lazy initialisation and no destructor, so reading it from inside the
    /// allocator cannot allocate, register a destructor or hit a destroyed value. (On a target
    /// without native thread-locals, std falls back to OS keys and `thread_local!` may allocate on
    /// first use, which would recurse into the allocator. No target Colibri builds for is like
    /// that: Linux, macOS, Windows and wasm all have a native or plain-static path.)
    static CURRENT: Cell<u64> = const { Cell::new(0) };
    /// Set while an outermost entry that began during a Rust unwind runs: it counts even though
    /// the thread is panicking (a `Vm` dropped by the host's unwind runs its `Drop` hooks under
    /// its limit). Allocations of the panic machinery itself happen before such an entry begins,
    /// so they stay uncounted.
    static KEEP_COUNTING: Cell<bool> = const { Cell::new(false) };
}

/// The account allocations on this thread are charged to; 0 while the thread is panicking.
///
/// Allocations made while a Rust panic unwinds are deliberately not counted: std's default panic
/// hook builds a process-wide symbol cache (tens of megabytes with `RUST_BACKTRACE` set) that
/// would otherwise be charged to whichever `Vm` panicked first and stay there. Frees still credit
/// the tag they carry. Grace logic of a memory limit that runs inside a Rust unwind must not
/// expect its allocations to be counted. `panicking()` is a relaxed load of a global count, and a
/// destructor-free thread-local only when that is non-zero, so it neither allocates nor panics.
#[inline]
fn current() -> u64 {
    if std::thread::panicking() && !KEEP_COUNTING.try_with(Cell::get).unwrap_or(false) {
        return 0;
    }
    // `try_with` cannot fail for a type without a destructor, but the allocator must never panic.
    CURRENT.try_with(Cell::get).unwrap_or(0)
}

/// Makes `tag` current and returns the one it replaced.
#[inline]
fn swap_current(tag: u64) -> u64 {
    CURRENT.try_with(|c| c.replace(tag)).unwrap_or(0)
}

/// Runs `f` with no account current on this thread, so that what it allocates is charged to no
/// `Vm`, and puts the previous account back, also when `f` unwinds. For work whose cost must not
/// depend on when it happens (the native tier compiles a hot function on the spot: its working
/// memory must not decide whether a program stays under its limit).
pub fn unaccounted<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(u64);
    impl Drop for Restore {
        fn drop(&mut self) {
            swap_current(self.0);
        }
    }
    let _restore = Restore(swap_current(0));
    f()
}

// ------------------------------------------------------------------------------------------
// The "installed" flag
// ------------------------------------------------------------------------------------------

static INSTALLED: AtomicBool = AtomicBool::new(false);

/// Called by every allocation: the first one records that the allocator is installed. A load
/// first, so that threads do not fight over the cache line of the flag.
#[inline]
fn note_installed() {
    if !INSTALLED.load(Ordering::Relaxed) {
        INSTALLED.store(true, Ordering::Relaxed);
    }
}

/// Whether [`CountingAlloc`] is the program's global allocator (it has served an allocation).
/// A program that has made any allocation at all knows, so this is reliable from `main` on.
pub fn installed() -> bool {
    INSTALLED.load(Ordering::Relaxed)
}

/// A byte count as the memory-limit panic words it: whole `GiB`, `MiB` or `KiB` when it is a
/// multiple of one (`64 MiB`), plain bytes otherwise (`1000 bytes`).
pub fn human_bytes(bytes: u64) -> String {
    for (unit, name) in [(1u64 << 30, "GiB"), (1 << 20, "MiB"), (1 << 10, "KiB")] {
        if bytes >= unit && bytes.is_multiple_of(unit) {
            return format!("{} {name}", bytes / unit);
        }
    }
    format!("{bytes} bytes")
}

/// The text of the memory-limit panic: ``memory limit of 64 MiB exceeded``.
pub fn limit_message(limit: u64) -> String {
    format!("memory limit of {} exceeded", human_bytes(limit))
}

/// Panics with a message that says how to install the allocator, when it is not. A builder calls
/// it for a feature that needs byte counts (`memory_limit`).
#[track_caller]
pub fn require_installed(what: &str) {
    if !installed() {
        panic!(
            "{what} needs the counting allocator, which this program has not installed: add \
             `#[global_allocator] static ALLOC: colibri::CountingAlloc<std::alloc::System> = \
             colibri::CountingAlloc(std::alloc::System);` to the host (or wrap its own allocator)"
        );
    }
}

// ------------------------------------------------------------------------------------------
// The account table
// ------------------------------------------------------------------------------------------

/// One account. Everything is relaxed: the numbers are read at safepoints and by the host, and
/// need no ordering with the memory they describe.
struct Slot {
    /// Bytes allocated under this account and not freed yet (signed, so a bug shows as a
    /// negative number instead of wrapping).
    used: AtomicI64,
    /// Bytes charged to this slot directly (not through a child): what this isolate itself holds.
    /// For a slot with no children it is `used`.
    own: AtomicI64,
    /// `i64::MAX` for none.
    limit: AtomicI64,
    /// An allocation took `used` past `limit` (until `clear_over`).
    over: AtomicBool,
    /// 0 for a slot that was never handed out.
    generation: AtomicU32,
    /// The tag of the account whose count this one also moves (a worker's account under the
    /// account of the `Vm` it works for); 0 for none. The limit and `over` stay this slot's own.
    parent: AtomicU64,
}

impl Slot {
    const fn new() -> Slot {
        Slot {
            used: AtomicI64::new(0),
            own: AtomicI64::new(0),
            limit: AtomicI64::new(i64::MAX),
            over: AtomicBool::new(false),
            generation: AtomicU32::new(0),
            parent: AtomicU64::new(0),
        }
    }

    /// The slot of the account this one counts into, if it has one that is still open.
    #[inline]
    fn parent_slot(&self) -> Option<&'static Slot> {
        match self.parent.load(Ordering::Relaxed) {
            0 => None,
            tag => lookup(tag),
        }
    }

    /// What the limit of this account is measured against. A worker's account (it has a parent)
    /// is measured on everything the `Vm` and its workers hold; the `Vm`'s own account on what it
    /// holds itself, so that a worker's memory never fails the main thread.
    #[inline]
    fn measured(&self) -> i64 {
        match self.parent_slot() {
            Some(p) => p.used.load(Ordering::Relaxed),
            None => self.own.load(Ordering::Relaxed),
        }
    }

    /// Everything counted under this account: its own bytes and those of its workers' accounts
    /// (for a worker's account, what the `Vm` and all its workers hold).
    #[inline]
    fn total(&self) -> i64 {
        self.parent_slot().map_or_else(
            || self.used.load(Ordering::Relaxed),
            |p| p.used.load(Ordering::Relaxed),
        )
    }
}

/// Chunk `k` holds `FIRST << k` slots, so 28 chunks are over 4 billion slots, more than a tag's
/// 32-bit index can name.
const FIRST: usize = 16;
const CHUNKS: usize = 28;

/// The chunks, leaked once made. A pointer is stored (release) after its slots are initialised.
static TABLE: [AtomicPtr<Slot>; CHUNKS] = [const { AtomicPtr::new(ptr::null_mut()) }; CHUNKS];

/// The chunk and the offset in it of slot `index`.
#[inline]
const fn locate(index: usize) -> (usize, usize) {
    let n = index / FIRST + 1;
    let chunk = (usize::BITS - 1 - n.leading_zeros()) as usize;
    (chunk, index - FIRST * ((1usize << chunk) - 1))
}

/// The slot at `index` of the table, if its chunk has been made (whatever its generation).
#[inline]
fn slot_in_table(index: usize) -> Option<&'static Slot> {
    let (chunk, offset) = locate(index);
    let base = TABLE.get(chunk)?.load(Ordering::Acquire);
    if base.is_null() {
        return None;
    }
    // SAFETY: a chunk is leaked (`open_slot`) with `FIRST << chunk` initialised slots, published
    // with a release store that the acquire load above pairs with, and `locate` keeps `offset`
    // below that count; slots are never freed or moved, so the reference is good for `'static`.
    Some(unsafe { &*base.add(offset) })
}

/// The slot a tag names, if it is still the owner's: the generation must match.
#[inline]
fn lookup(tag: u64) -> Option<&'static Slot> {
    let index = (tag as u32 as usize).checked_sub(1)?;
    let slot = slot_in_table(index)?;
    (slot.generation.load(Ordering::Acquire) == (tag >> 32) as u32).then_some(slot)
}

/// Charges `bytes` to the account of `tag` and raises `over` when that passes its limit.
#[inline]
fn charge(tag: u64, bytes: usize) {
    if let Some(slot) = lookup(tag) {
        let bytes = bytes as i64;
        let own = slot
            .own
            .fetch_add(bytes, Ordering::Relaxed)
            .wrapping_add(bytes);
        slot.used.fetch_add(bytes, Ordering::Relaxed);
        let now = match slot.parent_slot() {
            Some(parent) => parent
                .used
                .fetch_add(bytes, Ordering::Relaxed)
                .wrapping_add(bytes),
            // The main `Vm`'s limit is measured on what it holds itself, not on its workers.
            None => own,
        };
        if now > slot.limit.load(Ordering::Relaxed) {
            slot.over.store(true, Ordering::Relaxed);
        }
    }
}

/// Gives `bytes` back to the account of `tag`.
#[inline]
fn credit(tag: u64, bytes: usize) {
    if let Some(slot) = lookup(tag) {
        // `slot.used` must go down last, with Release. `open_slot` treats a closed slot with
        // `used == 0` as free (Acquire load) and then rewrites its `own` and `parent`. If `used`
        // were lowered first, another thread could recycle the slot while this one is still
        // lowering `own` and reading `parent`, taking bytes off the new owner's account or off
        // the wrong parent. Lowering it last means that once `open_slot` sees zero, every
        // other write of this credit is already visible and finished.
        slot.own.fetch_sub(bytes as i64, Ordering::Relaxed);
        if let Some(parent) = slot.parent_slot() {
            parent.used.fetch_sub(bytes as i64, Ordering::Relaxed);
        }
        slot.used.fetch_sub(bytes as i64, Ordering::Release);
    }
}

/// What `open` and `close` guard: how many slots were handed out, and the closed ones that wait
/// for their allocations to die. Only account creation and closing take this lock, never the
/// allocator.
struct Registry {
    handed_out: usize,
    closed: VecDeque<usize>,
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    handed_out: 0,
    closed: VecDeque::new(),
});

/// How many closed slots `open_slot` looks at for one that is free again. A closed slot whose
/// allocations are still alive (a result or a message that nobody has taken yet) stays in the
/// queue; looking at all of them would make each of 10,000 tasks pay for every one before it. The
/// ones looked at and found busy go to the back, so every closed slot is looked at in turn.
const SCAN: usize = 16;

fn slot_at(index: usize) -> &'static Slot {
    slot_in_table(index).expect("`open` handed this slot out, so its chunk exists")
}

/// A new account, as a tag; 0 when the table is full.
fn open_slot() -> u64 {
    let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    // A closed slot whose allocations are all gone is free again.
    let mut reusable = None;
    for _ in 0..reg.closed.len().min(SCAN) {
        let Some(i) = reg.closed.pop_front() else {
            break;
        };
        if slot_at(i).used.load(Ordering::Acquire) == 0 {
            reusable = Some(i);
            break;
        }
        reg.closed.push_back(i);
    }
    let index = match reusable {
        Some(index) => index,
        None => {
            let index = reg.handed_out;
            let (chunk, offset) = locate(index);
            if chunk >= CHUNKS || index >= u32::MAX as usize - 1 {
                return 0;
            }
            if offset == 0 {
                // The table's own memory belongs to nobody: do not charge it to the Vm that
                // happens to be current (it is never freed, so it would stay on that account).
                let before = swap_current(0);
                let slots: Box<[Slot]> = (0..FIRST << chunk).map(|_| Slot::new()).collect();
                let base = Box::leak(slots).as_mut_ptr();
                swap_current(before);
                TABLE[chunk].store(base, Ordering::Release);
            }
            reg.handed_out += 1;
            index
        }
    };
    let slot = slot_at(index);
    slot.limit.store(i64::MAX, Ordering::Relaxed);
    slot.over.store(false, Ordering::Relaxed);
    slot.parent.store(0, Ordering::Relaxed);
    slot.own.store(0, Ordering::Relaxed);
    // The next generation (never 0). Storing it last makes the slot visible to the allocator
    // only once it is clean; the old tag stops resolving at the same moment.
    let generation = match slot.generation.load(Ordering::Relaxed).wrapping_add(1) {
        0 => 1,
        g => g,
    };
    slot.generation.store(generation, Ordering::Release);
    (u64::from(generation) << 32) | (index as u64 + 1)
}

/// Retires an account: its slot is reused once everything allocated under it has been freed.
fn close_slot(tag: u64) {
    if lookup(tag).is_none() {
        return;
    }
    let index = tag as u32 as usize - 1;
    let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    // The queue may grow; that allocation is the table's, not the current Vm's.
    let before = swap_current(0);
    reg.closed.push_back(index);
    swap_current(before);
}

// ------------------------------------------------------------------------------------------
// The account of a Vm
// ------------------------------------------------------------------------------------------

/// The account of one `Vm` (it lives in its `Core`). Inert, with no table slot, when the counting
/// allocator is not installed, so a program without it pays one comparison per entry.
pub struct MemAccount {
    /// 0 for an inert account.
    tag: u64,
    /// Whether this value owns the table slot (and closes it when dropped). A thread task's worker
    /// holds a view of its parent's account instead ([`MemAccount::share`]).
    owned: bool,
}

/// What an outermost entry must undo: the account that was current before it. Dropping it
/// without [`MemAccount::leave`] (a panic unwound past the entry) restores that account too, so
/// the thread never keeps the tag of a `Vm` that is no longer running.
pub struct EntryGuard {
    prev: u64,
    prev_keep: bool,
    armed: bool,
}

impl EntryGuard {
    /// A guard that restores nothing (an entry that is not the outermost, or an inert account).
    #[inline]
    pub const fn inert() -> EntryGuard {
        EntryGuard {
            prev: 0,
            prev_keep: false,
            armed: false,
        }
    }
}

impl Drop for EntryGuard {
    #[inline]
    fn drop(&mut self) {
        if self.armed {
            swap_current(self.prev);
            let _ = KEEP_COUNTING.try_with(|k| k.set(self.prev_keep));
        }
    }
}

impl MemAccount {
    /// The account of a new `Vm`: inert when the allocator is not installed.
    pub fn new() -> MemAccount {
        if installed() {
            MemAccount::open()
        } else {
            MemAccount {
                tag: 0,
                owned: true,
            }
        }
    }

    /// A live account whether or not the allocator is installed (tests of the accounting).
    pub fn open() -> MemAccount {
        MemAccount {
            tag: open_slot(),
            owned: true,
        }
    }

    /// A new account that counts into the account `parent` names as well: what it allocates adds
    /// to the parent's count (so the parent's `used` is everything its `Vm` and its workers
    /// hold), wherever it is freed, while the limit, the `over` flag and the grace state stay its
    /// own. A worker's task runs under one of these, so passing the limit fails that task and
    /// nothing else. A parent that is gone (or 0) leaves a plain account. A child of a child is a
    /// child of the root, so that every task of a `Vm` counts into its one total.
    pub fn child_of(parent: u64) -> MemAccount {
        if parent == 0 {
            return MemAccount::share(0);
        }
        // A task that a task starts counts into the `Vm`'s total, not into its parent task's slot
        // (which closes when that task ends): the parent is the root of the chain.
        let root = lookup(parent)
            .map(|p| p.parent.load(Ordering::Relaxed))
            .filter(|&grand| grand != 0)
            .unwrap_or(parent);
        let tag = open_slot();
        if let Some(slot) = lookup(tag) {
            slot.parent.store(root, Ordering::Relaxed);
        }
        MemAccount { tag, owned: true }
    }

    /// A view of the account that `tag` names (see [`MemAccount::tag`]), for a worker thread that
    /// runs on behalf of another `Vm`: what it allocates is charged to that `Vm`, wherever it is
    /// freed. Dropping the view closes nothing, and a tag whose owner is gone resolves to nothing,
    /// so the view is inert then.
    pub fn share(tag: u64) -> MemAccount {
        MemAccount { tag, owned: false }
    }

    /// Whether this account counts anything.
    pub fn is_live(&self) -> bool {
        self.tag != 0
    }

    /// The tag of the account that counts the whole `Vm`: this one's parent when it is a task's
    /// account, else this one. A task is submitted with it, so that tasks that tasks start count
    /// into the `Vm`'s total and not into a slot that closes when their parent ends.
    pub fn root_tag(&self) -> u64 {
        match lookup(self.tag) {
            Some(slot) => match slot.parent.load(Ordering::Relaxed) {
                0 => self.tag,
                root => root,
            },
            None => self.tag,
        }
    }

    /// The tag recorded in the prefix of what is allocated under this account (0 when inert).
    pub fn tag(&self) -> u64 {
        self.tag
    }

    /// Makes this account the current one of the thread (an outermost entry began).
    #[inline]
    pub fn enter(&mut self) -> EntryGuard {
        if self.tag == 0 {
            return EntryGuard::inert();
        }
        let keep = std::thread::panicking();
        EntryGuard {
            prev: swap_current(self.tag),
            prev_keep: KEEP_COUNTING.try_with(|k| k.replace(keep)).unwrap_or(false),
            armed: true,
        }
    }

    /// Restores the account that was current before `enter` (the outermost entry ended). A `Vm`
    /// inside a host function of another one gives the thread back to the outer one this way.
    #[inline]
    pub fn leave(&mut self, mut guard: EntryGuard) {
        if guard.armed {
            guard.armed = false;
            swap_current(guard.prev);
            let _ = KEEP_COUNTING.try_with(|k| k.set(guard.prev_keep));
        }
    }

    /// Bytes charged and not yet credited; `None` for an inert account or one whose slot is gone.
    pub fn used(&self) -> Option<u64> {
        let slot = lookup(self.tag)?;
        Some(slot.total().max(0) as u64)
    }

    /// Bytes held that this account's limit is measured on: what the main `Vm` holds itself
    /// (not its workers), or for a worker's account everything the `Vm` and its workers hold.
    /// `None` for an inert account or one whose slot is gone.
    pub fn measured_used(&self) -> Option<u64> {
        Some(lookup(self.tag)?.measured().max(0) as u64)
    }

    /// Sets the limit in bytes (`None` for none) and re-evaluates `over` against it. Allocation
    /// is never refused: the flag is for a safepoint to read.
    pub fn set_limit(&self, limit: Option<u64>) {
        if let Some(slot) = lookup(self.tag) {
            let limit = limit.map_or(i64::MAX, |l| i64::try_from(l).unwrap_or(i64::MAX));
            slot.limit.store(limit, Ordering::Relaxed);
            let over = slot.measured() > limit;
            slot.over.store(over, Ordering::Relaxed);
        }
    }

    /// The limit in bytes, `None` when there is none or the account is inert.
    pub fn limit(&self) -> Option<u64> {
        let limit = lookup(self.tag)?.limit.load(Ordering::Relaxed);
        (limit != i64::MAX).then_some(limit.max(0) as u64)
    }

    /// Whether `extra` more bytes would take the account past its limit (what a built-in asks
    /// before it allocates in proportion to an argument). False for an inert account.
    pub fn would_exceed(&self, extra: u64) -> bool {
        let Some(slot) = lookup(self.tag) else {
            return false;
        };
        let used = slot.measured().max(0) as u64;
        let limit = slot.limit.load(Ordering::Relaxed);
        limit != i64::MAX && used.saturating_add(extra) > limit.max(0) as u64
    }

    /// Remaining bytes before the account's limit would be exceeded, or `None` when unlimited.
    pub fn headroom(&self) -> Option<u64> {
        let slot = lookup(self.tag)?;
        let limit = slot.limit.load(Ordering::Relaxed);
        if limit == i64::MAX {
            return None;
        }
        let used = slot.measured().max(0) as u64;
        Some((limit.max(0) as u64).saturating_sub(used))
    }

    /// Whether an allocation went past the limit since it was set or cleared.
    #[inline]
    pub fn over(&self) -> bool {
        lookup(self.tag).is_some_and(|s| s.over.load(Ordering::Relaxed))
    }

    /// Forgets that the limit was passed (the next allocation past it sets the flag again).
    pub fn clear_over(&self) {
        if let Some(slot) = lookup(self.tag) {
            slot.over.store(false, Ordering::Relaxed);
        }
    }
}

impl Default for MemAccount {
    fn default() -> Self {
        MemAccount::new()
    }
}

impl Drop for MemAccount {
    fn drop(&mut self) {
        if self.tag != 0 && self.owned {
            close_slot(self.tag);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::alloc::System;
    use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

    static A: CountingAlloc<System> = CountingAlloc(System);

    /// Tests that open accounts hold this shared, so the one that follows a slot through its
    /// reuse (it holds it exclusively) is not raced for that slot.
    static OPENING: RwLock<()> = RwLock::new(());

    fn shared() -> RwLockReadGuard<'static, ()> {
        OPENING.read().unwrap_or_else(|e| e.into_inner())
    }

    fn exclusive() -> RwLockWriteGuard<'static, ()> {
        OPENING.write().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn limits_are_worded_in_whole_units() {
        assert_eq!(limit_message(64 << 20), "memory limit of 64 MiB exceeded");
        assert_eq!(human_bytes(1 << 30), "1 GiB");
        assert_eq!(human_bytes(3 << 10), "3 KiB");
        assert_eq!(human_bytes(1536), "1536 bytes");
        assert_eq!(human_bytes((1 << 20) + 1), "1048577 bytes");
        assert_eq!(human_bytes(0), "0 bytes");
    }

    #[test]
    fn an_entry_that_begins_during_an_unwind_keeps_counting() {
        let _g = shared();
        let account = MemAccount::open();
        let l = layout(100, 8);
        struct Late(MemAccount, Layout, std::sync::mpsc::Sender<(u64, u64)>);
        impl Drop for Late {
            fn drop(&mut self) {
                // The thread is panicking, and an entry begins now: its allocations count. Outside
                // the entry the unwind goes back to counting nothing.
                let guard = self.0.enter();
                // SAFETY: the layout has a non-zero size.
                let inside = unsafe { A.alloc(self.1) };
                // SAFETY: `inside` came from `A`, so its tag sits in the 16 bytes before it.
                let tag_in = unsafe { tag_slot(inside).read() };
                self.0.leave(guard);
                // SAFETY: the layout has a non-zero size.
                let outside = unsafe { A.alloc(self.1) };
                // SAFETY: `outside` came from `A`, so its tag sits in the 16 bytes before it.
                let tag_out = unsafe { tag_slot(outside).read() };
                self.2.send((tag_in, tag_out)).unwrap();
                // SAFETY: the pointers came from `A` with these layouts, and are freed once.
                unsafe {
                    A.dealloc(inside, self.1);
                    A.dealloc(outside, self.1);
                }
            }
        }
        let tag = account.tag();
        let (tx, rx) = std::sync::mpsc::channel();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _late = Late(account, l, tx);
            panic!("unwinding");
        }));
        assert!(r.is_err());
        assert_eq!(rx.recv().unwrap(), (tag, 0));
    }

    fn layout(size: usize, align: usize) -> Layout {
        Layout::from_size_align(size, align).expect("a valid layout")
    }

    /// Runs `f` with `account` current, as an entry does.
    fn within<R>(account: &mut MemAccount, f: impl FnOnce() -> R) -> R {
        let guard = account.enter();
        let r = f();
        account.leave(guard);
        r
    }

    #[test]
    fn prefix_is_sixteen_bytes_and_grows_with_alignment() {
        assert_eq!(prefix_for(1), 16);
        assert_eq!(prefix_for(8), 16);
        assert_eq!(prefix_for(16), 16);
        assert_eq!(prefix_for(32), 32);
        assert_eq!(prefix_for(4096), 4096);
        let (block, prefix) = block_layout(layout(10, 64)).expect("fits");
        assert_eq!((block.size(), block.align(), prefix), (74, 64, 64));
        let (block, prefix) = block_layout(layout(10, 1)).expect("fits");
        assert_eq!((block.size(), block.align(), prefix), (26, 16, 16));
        assert!(block_layout(layout(isize::MAX as usize - 8, 1)).is_none());
    }

    #[test]
    fn locate_covers_every_index_once() {
        let mut next = (0, 0);
        for index in 0..FIRST * 20 {
            assert_eq!(locate(index), next);
            next.1 += 1;
            if next.1 == FIRST << next.0 {
                next = (next.0 + 1, 0);
            }
        }
    }

    #[test]
    fn pointers_keep_their_alignment_and_the_tag_sits_before_them() {
        let _g = shared();
        for align in [1usize, 2, 8, 16, 32, 64, 256, 4096] {
            for size in [1usize, 7, 16, 100] {
                let l = layout(size, align);
                let mut account = MemAccount::open();
                // SAFETY: the layout has a non-zero size.
                let p = within(&mut account, || unsafe { A.alloc(l) });
                assert!(!p.is_null());
                assert_eq!(p as usize % align, 0, "align {align}");
                // SAFETY: `p` came from `A`, so its tag sits in the 16 bytes before it.
                assert_eq!(unsafe { tag_slot(p).read() }, account.tag());
                let held = (size + prefix_for(align)) as u64;
                assert_eq!(account.used(), Some(held));
                // The user bytes are all writable.
                // SAFETY: inside the user part of a live block of `A`.
                unsafe { ptr::write_bytes(p, 0xAB, size) };
                // SAFETY: the pointer came from `A` with this layout, and is freed once.
                unsafe { A.dealloc(p, l) };
                assert_eq!(account.used(), Some(0));
            }
        }
    }

    #[test]
    fn outside_an_account_nothing_is_counted() {
        let l = layout(24, 8);
        // SAFETY: the layout has a non-zero size.
        let p = unsafe { A.alloc(l) };
        // SAFETY: `p` came from `A`, so its tag sits in the 16 bytes before it.
        assert_eq!(unsafe { tag_slot(p).read() }, 0);
        // SAFETY: the pointer came from `A` with this layout, and is freed once.
        unsafe { A.dealloc(p, l) };
    }

    #[test]
    fn zeroed_allocation_is_zero_and_counted() {
        let _g = shared();
        let mut account = MemAccount::open();
        let l = layout(64, 32);
        // SAFETY: the layout has a non-zero size.
        let p = within(&mut account, || unsafe { A.alloc_zeroed(l) });
        // SAFETY: inside the user part of a live block of `A`.
        assert!((0..64).all(|i| unsafe { *p.add(i) } == 0));
        assert_eq!(account.used(), Some(64 + 32));
        // SAFETY: the pointer came from `A` with this layout, and is freed once.
        unsafe { A.dealloc(p, l) };
        assert_eq!(account.used(), Some(0));
    }

    #[test]
    fn realloc_keeps_the_data_the_tag_and_the_account() {
        let _g = shared();
        for align in [1usize, 16, 64, 1024] {
            let mut account = MemAccount::open();
            let mut other = MemAccount::open();
            let prefix = prefix_for(align);
            let small = layout(8, align);
            // SAFETY: the layout has a non-zero size.
            let p = within(&mut account, || unsafe { A.alloc(small) });
            for i in 0..8 {
                // SAFETY: inside the user part of a live block of `A`.
                unsafe { *p.add(i) = i as u8 };
            }
            // Grow while another account is current: the first account is still charged.
            // SAFETY: the pointer came from `A` with the old layout, and the new size is non-zero.
            let grown = within(&mut other, || unsafe { A.realloc(p, small, 4096) });
            assert_eq!(grown as usize % align, 0);
            // SAFETY: `grown` came from `A`, so its tag sits in the 16 bytes before it.
            assert_eq!(unsafe { tag_slot(grown).read() }, account.tag());
            // SAFETY: inside the user part of a live block of `A`.
            assert!((0..8).all(|i| unsafe { *grown.add(i) } == i as u8));
            assert_eq!(account.used(), Some(4096 + prefix as u64));
            assert_eq!(other.used(), Some(0));
            // And shrink outside any account.
            let big = layout(4096, align);
            // SAFETY: the pointer came from `A` with the old layout, and the new size is non-zero.
            let shrunk = unsafe { A.realloc(grown, big, 3) };
            // SAFETY: inside the user part of a live block of `A`.
            assert!((0..3).all(|i| unsafe { *shrunk.add(i) } == i as u8));
            // SAFETY: `shrunk` came from `A`, so its tag sits in the 16 bytes before it.
            assert_eq!(unsafe { tag_slot(shrunk).read() }, account.tag());
            assert_eq!(account.used(), Some(3 + prefix as u64));
            // SAFETY: the pointer came from `A` with this layout, and is freed once.
            unsafe { A.dealloc(shrunk, layout(3, align)) };
            assert_eq!(account.used(), Some(0));
        }
    }

    #[test]
    fn a_block_without_an_account_joins_the_current_one_when_resized() {
        let _g = shared();
        let mut account = MemAccount::open();
        for align in [1usize, 16, 64] {
            let prefix = prefix_for(align) as u64;
            let small = layout(8, align);
            // Made outside any account: tag 0, charged to nobody.
            // SAFETY: the layout has a non-zero size.
            let p = unsafe { A.alloc(small) };
            // SAFETY: `p` came from `A`, so its tag sits in the 16 bytes before it.
            assert_eq!(unsafe { tag_slot(p).read() }, 0);
            // SAFETY: inside the user part of a live block of `A`.
            unsafe { *p = 9 };
            // SAFETY: the pointer came from `A` with the old layout, and the new size is non-zero.
            let grown = within(&mut account, || unsafe { A.realloc(p, small, 1000) });
            // SAFETY: inside the user part of a live block of `A`.
            assert_eq!(unsafe { *grown }, 9);
            // SAFETY: `grown` came from `A`, so its tag sits in the 16 bytes before it.
            assert_eq!(unsafe { tag_slot(grown).read() }, account.tag());
            assert_eq!(account.used(), Some(1000 + prefix));
            // From here on it behaves like any block of the account.
            let big = layout(1000, align);
            // SAFETY: the pointer came from `A` with the old layout, and the new size is non-zero.
            let more = within(&mut account, || unsafe { A.realloc(grown, big, 3000) });
            assert_eq!(account.used(), Some(3000 + prefix));
            // SAFETY: the pointer came from `A` with this layout, and is freed once.
            unsafe { A.dealloc(more, layout(3000, align)) };
            assert_eq!(account.used(), Some(0));
        }
        // With no account current it stays uncharged.
        let small = layout(8, 8);
        // SAFETY: the layout has a non-zero size.
        let p = unsafe { A.alloc(small) };
        // SAFETY: the pointer came from `A` with the old layout, and the new size is non-zero.
        let grown = unsafe { A.realloc(p, small, 100) };
        // SAFETY: `grown` came from `A`, so its tag sits in the 16 bytes before it.
        assert_eq!(unsafe { tag_slot(grown).read() }, 0);
        // SAFETY: the pointer came from `A` with this layout, and is freed once.
        unsafe { A.dealloc(grown, layout(100, 8)) };
    }

    #[test]
    fn nothing_is_charged_while_the_thread_panics() {
        let _g = shared();
        let mut account = MemAccount::open();
        let l = layout(100, 8);
        let guard = account.enter();
        // A value whose drop allocates during the unwind: not charged (a hook would do the same).
        struct AllocOnDrop(Layout, std::sync::mpsc::Sender<usize>);
        impl Drop for AllocOnDrop {
            fn drop(&mut self) {
                // SAFETY: the layout has a non-zero size.
                let p = unsafe { A.alloc(self.0) };
                // SAFETY: `p` came from `A`, so its tag sits in the 16 bytes before it.
                self.1.send(unsafe { tag_slot(p).read() } as usize).unwrap();
                // SAFETY: the pointer came from `A` with this layout, and is freed once.
                unsafe { A.dealloc(p, self.0) };
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _bomb = AllocOnDrop(l, tx);
            panic!("unwinding with an account current");
        }));
        assert!(r.is_err());
        assert_eq!(
            rx.recv().unwrap(),
            0,
            "allocated while panicking, so uncounted"
        );
        // Outside the unwind the account is current again.
        // SAFETY: the layout has a non-zero size.
        let p = unsafe { A.alloc(l) };
        // SAFETY: `p` came from `A`, so its tag sits in the 16 bytes before it.
        assert_eq!(unsafe { tag_slot(p).read() }, account.tag());
        // SAFETY: the pointer came from `A` with this layout, and is freed once.
        unsafe { A.dealloc(p, l) };
        account.leave(guard);
        assert_eq!(account.used(), Some(0));
    }

    #[test]
    fn a_dropped_entry_guard_gives_the_thread_back() {
        let _g = shared();
        let mut outer = MemAccount::open();
        let mut inner = MemAccount::open();
        let go = outer.enter();
        let before = current();
        let gi = inner.enter();
        assert_eq!(current(), inner.tag());
        // A panic unwound past the entry: the guard is dropped, `leave` never ran.
        drop(gi);
        assert_eq!(current(), before);
        outer.leave(go);
        assert_eq!(current(), 0);
    }

    #[test]
    fn a_failed_realloc_changes_nothing() {
        let _g = shared();
        let mut account = MemAccount::open();
        let l = layout(32, 8);
        // SAFETY: the layout has a non-zero size.
        let p = within(&mut account, || unsafe { A.alloc(l) });
        let before = account.used();
        // Too large for any layout: refused before the inner allocator is asked.
        // SAFETY: the pointer came from `A` with the old layout. The new size breaks the contract of
        // `realloc` on purpose (rounded up it overflows `isize`): `CountingAlloc` must refuse it
        // with its own checked arithmetic before the inner allocator sees it, which is what this
        // tests, so no layout is ever built from it.
        assert!(unsafe { A.realloc(p, l, usize::MAX - 8) }.is_null());
        assert_eq!(account.used(), before);
        // SAFETY: the pointer came from `A` with this layout, and is freed once.
        unsafe { A.dealloc(p, l) };
        assert_eq!(account.used(), Some(0));
    }

    #[test]
    fn an_oversized_request_fails_without_counting() {
        let _g = shared();
        let mut account = MemAccount::open();
        let l = layout(isize::MAX as usize - 8, 1);
        // SAFETY: the layout has a non-zero size.
        assert!(within(&mut account, || unsafe { A.alloc(l) }).is_null());
        assert_eq!(account.used(), Some(0));
    }

    #[test]
    fn the_limit_only_sets_the_flag() {
        let _g = shared();
        let mut account = MemAccount::open();
        account.set_limit(Some(100));
        assert!(!account.over());
        let l = layout(200, 8);
        // SAFETY: the layout has a non-zero size.
        let p = within(&mut account, || unsafe { A.alloc(l) });
        assert!(!p.is_null());
        assert!(account.over());
        // SAFETY: the pointer came from `A` with this layout, and is freed once.
        unsafe { A.dealloc(p, l) };
        // Still set: the safepoint decides what to do with it.
        assert!(account.over());
        account.clear_over();
        assert!(!account.over());
        // Raising the limit re-evaluates it.
        // SAFETY: the layout has a non-zero size.
        let p = within(&mut account, || unsafe { A.alloc(l) });
        assert!(account.over());
        account.set_limit(Some(10_000));
        assert!(!account.over());
        account.set_limit(Some(10));
        assert!(account.over());
        account.set_limit(None);
        assert!(!account.over());
        // SAFETY: the pointer came from `A` with this layout, and is freed once.
        unsafe { A.dealloc(p, l) };
    }

    #[test]
    fn nested_entries_restore_the_outer_account() {
        let _g = shared();
        let mut outer = MemAccount::open();
        let mut inner = MemAccount::open();
        let go = outer.enter();
        let a = layout(10, 1);
        // SAFETY: the layout has a non-zero size.
        let p1 = unsafe { A.alloc(a) };
        let gi = inner.enter();
        // SAFETY: the layout has a non-zero size.
        let p2 = unsafe { A.alloc(a) };
        inner.leave(gi);
        // SAFETY: the layout has a non-zero size.
        let p3 = unsafe { A.alloc(a) };
        outer.leave(go);
        assert_eq!(current(), 0);
        assert_eq!(outer.used(), Some(2 * 26));
        assert_eq!(inner.used(), Some(26));
        for p in [p1, p2, p3] {
            // SAFETY: the pointer came from `A` with this layout, and is freed once.
            unsafe { A.dealloc(p, a) };
        }
        assert_eq!((outer.used(), inner.used()), (Some(0), Some(0)));
    }

    #[test]
    fn a_freed_account_is_not_confused_with_the_next() {
        let _g = exclusive();
        let mut first = MemAccount::open();
        let a = layout(500, 1);
        // SAFETY: the layout has a non-zero size.
        let kept = within(&mut first, || unsafe { A.alloc(a) });
        let old = first.tag();
        drop(first);
        // The slot still has a live allocation, so a new account gets another one.
        let mut second = MemAccount::open();
        assert_ne!(second.tag() as u32, old as u32);
        // SAFETY: the pointer came from `A` with this layout, and is freed once.
        unsafe { A.dealloc(kept, a) };
        assert_eq!(second.used(), Some(0));
        // SAFETY: the layout has a non-zero size.
        let q = within(&mut second, || unsafe { A.alloc(a) });
        assert_eq!(second.used(), Some(516));
        // SAFETY: the pointer came from `A` with this layout, and is freed once.
        unsafe { A.dealloc(q, a) };
        // With nothing left under it the old slot is reused, under a new generation, so the old
        // tag no longer names anything.
        let mut found = None;
        for _ in 0..64 {
            let next = MemAccount::open();
            if next.tag() as u32 == old as u32 {
                found = Some(next);
                break;
            }
            std::mem::forget(next);
        }
        let reused = found.expect("the freed slot is handed out again");
        assert_ne!(reused.tag() >> 32, old >> 32);
        assert!(lookup(old).is_none());
        assert!(lookup(reused.tag()).is_some());
    }

    #[test]
    fn a_stale_current_tag_is_harmless() {
        let _g = shared();
        let account = MemAccount::open();
        let stale = account.tag();
        drop(account);
        // An entry that unwound could leave a closed account's tag current. Allocations made
        // under it still balance out, and the slot is not reused while one is alive.
        let before = swap_current(stale);
        let l = layout(40, 8);
        // SAFETY: the layout has a non-zero size.
        let p = unsafe { A.alloc(l) };
        swap_current(before);
        let used = |tag| lookup(tag).map(|s| s.used.load(Ordering::Relaxed));
        assert_eq!(used(stale), Some(56));
        let other = MemAccount::open();
        assert_ne!(other.tag() as u32, stale as u32);
        // SAFETY: the pointer came from `A` with this layout, and is freed once.
        unsafe { A.dealloc(p, l) };
        assert_eq!(used(stale), Some(0));
    }

    #[test]
    fn credits_from_another_thread_reach_the_account() {
        let _g = shared();
        let mut account = MemAccount::open();
        let l = layout(1000, 8);
        /// A pointer that may cross to another thread (the test owns the block).
        struct Block(*mut u8);
        // SAFETY: the block is only touched by the thread that frees it, after this one is done.
        unsafe impl Send for Block {}
        // SAFETY: the layout has a non-zero size.
        let block = Block(within(&mut account, || unsafe { A.alloc(l) }));
        assert_eq!(account.used(), Some(1016));
        std::thread::spawn(move || {
            let block = block;
            // SAFETY: the pointer came from `A` with this layout, and is freed once.
            unsafe { A.dealloc(block.0, l) }
        })
        .join()
        .expect("the thread ends");
        assert_eq!(account.used(), Some(0));
    }

    #[test]
    fn a_shared_view_charges_the_owner_and_closes_nothing() {
        let _g = shared();
        let owner = MemAccount::open();
        let mut view = MemAccount::share(owner.tag());
        let l = layout(100, 8);
        // SAFETY: the layout has a non-zero size.
        let p = within(&mut view, || unsafe { A.alloc(l) });
        let held = (100 + prefix_for(8)) as u64;
        // SAFETY: `p` came from `A`, so its tag sits in the 16 bytes before it.
        assert_eq!(unsafe { tag_slot(p).read() }, owner.tag());
        assert_eq!(owner.used(), Some(held));
        assert_eq!(view.used(), Some(held));
        // Dropping the view does not retire the owner's slot: freeing what is left brings the
        // count to zero, which is when a retired slot could be handed out again, and it is not.
        drop(view);
        // SAFETY: the pointer came from `A` with this layout, and is freed once.
        unsafe { A.dealloc(p, l) };
        assert_eq!(owner.used(), Some(0));
        let other = MemAccount::open();
        assert_ne!(other.tag() as u32, owner.tag() as u32);
    }

    #[test]
    fn a_child_counts_into_its_parent_with_a_limit_of_its_own() {
        let _g = shared();
        let mut parent = MemAccount::open();
        let mut child = MemAccount::child_of(parent.tag());
        parent.set_limit(Some(10_000));
        let l = layout(100, 8);
        let held = (100 + prefix_for(8)) as u64;
        // The parent itself holds one block; the child's limit is measured on what everything
        // under the parent holds, not on the child's own count.
        // SAFETY: the layout has a non-zero size.
        let p = within(&mut parent, || unsafe { A.alloc(l) });
        child.set_limit(Some(held + held / 2));
        assert!(!child.over());
        // SAFETY: the layout has a non-zero size.
        let q = within(&mut child, || unsafe { A.alloc(l) });
        assert_eq!(parent.used(), Some(2 * held));
        assert_eq!(child.used(), Some(2 * held));
        assert!(child.over(), "the total passed the child's limit");
        // Only the child's flag was raised, and its limit is not the parent's.
        assert!(!parent.over());
        child.set_limit(None);
        assert_eq!(parent.limit(), Some(10_000));
        assert_eq!(child.limit(), None);
        assert!(!child.over());
        // SAFETY: the pointers came from `A` with these layouts, and are freed once.
        unsafe {
            A.dealloc(p, l);
            A.dealloc(q, l);
        }
        assert_eq!(parent.used(), Some(0));
        // A parent that is gone leaves a child that counts alone.
        let orphan = MemAccount::child_of(parent.tag());
        drop(parent);
        assert_eq!(orphan.used(), Some(0));
    }

    #[test]
    fn closed_slots_that_are_still_in_use_are_passed_over_and_a_freed_one_is_found_in_turn() {
        let _g = exclusive();
        let l = layout(100, 8);
        // Three scans' worth of accounts that each still hold a block when they are closed.
        let mut blocks = Vec::new();
        let mut tags = Vec::new();
        for _ in 0..3 * SCAN {
            let mut account = MemAccount::open();
            // SAFETY: the layout has a non-zero size.
            blocks.push(within(&mut account, || unsafe { A.alloc(l) }));
            tags.push(account.tag() as u32);
            drop(account);
        }
        // None of them is free, so none is handed out again.
        let mut kept = vec![MemAccount::open()];
        assert!(!tags.contains(&(kept[0].tag() as u32)));
        // Free the block of the one that was closed last, which is the furthest back. Each open
        // looks at `SCAN` closed slots and moves the busy ones to the back, so within one pass over
        // the queue it is found and handed out.
        let last = tags[tags.len() - 1];
        // SAFETY: the pointer came from `A` with this layout, and is freed once.
        unsafe { A.dealloc(blocks[blocks.len() - 1], l) };
        let mut again = false;
        for _ in 0..(3 * SCAN) {
            let account = MemAccount::open();
            again |= account.tag() as u32 == last;
            kept.push(account);
            if again {
                break;
            }
        }
        assert!(again, "the freed slot was never handed out again");
        drop(kept);
        for p in &blocks[..blocks.len() - 1] {
            // SAFETY: the pointer came from `A` with this layout, and is freed once.
            unsafe { A.dealloc(*p, l) };
        }
    }

    #[test]
    fn the_root_tag_of_a_task_that_a_task_started_is_the_vms_own() {
        let _g = shared();
        let vm = MemAccount::open();
        let task = MemAccount::child_of(vm.tag());
        // A task submitted from the `Vm` and one submitted from a task name the same root, and
        // the child of a child is the child of the root.
        assert_eq!(vm.root_tag(), vm.tag());
        assert_eq!(task.root_tag(), vm.tag());
        let nested = MemAccount::child_of(task.root_tag());
        assert_eq!(nested.root_tag(), vm.tag());
        let by_a_child = MemAccount::child_of(task.tag());
        assert_eq!(by_a_child.root_tag(), vm.tag());
        // An inert account has no root.
        assert_eq!(MemAccount::share(0).root_tag(), 0);
    }

    #[test]
    fn the_parents_limit_is_measured_on_what_it_holds_itself() {
        let _g = shared();
        let mut parent = MemAccount::open();
        let mut child = MemAccount::child_of(parent.tag());
        let l = layout(100, 8);
        let held = (100 + prefix_for(8)) as u64;
        parent.set_limit(Some(held + held / 2));
        // A worker holds more than the parent's limit: the parent is not over, and it is not
        // told that a block of its own size would be too much.
        // SAFETY: the layout has a non-zero size.
        let q = within(&mut child, || unsafe { A.alloc(l) });
        // SAFETY: the layout has a non-zero size.
        let r = within(&mut child, || unsafe { A.alloc(l) });
        assert_eq!(parent.used(), Some(2 * held));
        assert!(!parent.over());
        assert!(!parent.would_exceed(held / 4));
        parent.set_limit(Some(held + held / 2));
        assert!(!parent.over());
        // What the parent allocates itself counts against its limit.
        // SAFETY: the layout has a non-zero size.
        let p = within(&mut parent, || unsafe { A.alloc(l) });
        assert!(!parent.over(), "one block of its own is under its limit");
        // SAFETY: the layout has a non-zero size.
        let p2 = within(&mut parent, || unsafe { A.alloc(l) });
        assert!(parent.over());
        // SAFETY: the pointers came from `A` with these layouts, and are freed once.
        unsafe {
            for (ptr, _) in [(p, 0), (p2, 0), (q, 0), (r, 0)] {
                A.dealloc(ptr, l);
            }
        }
        assert_eq!(parent.used(), Some(0));
    }

    #[test]
    fn an_inert_account_counts_nothing_and_leaves_the_thread_alone() {
        let mut inert = MemAccount::share(0);
        let before = current();
        let guard = inert.enter();
        assert_eq!(current(), before);
        inert.leave(guard);
        assert_eq!(inert.used(), None);
        assert!(!inert.over());
        inert.set_limit(Some(1));
        inert.clear_over();
    }

    /// A tag that names a chunk of the table that was never made, or one past the last chunk,
    /// resolves to nothing instead of reading through a null pointer or past the table.
    #[test]
    fn a_tag_for_a_chunk_that_does_not_exist_names_nothing() {
        // The first slot of the last chunk (the table does not grow that far).
        let far = FIRST * ((1usize << (CHUNKS - 1)) - 1);
        assert_eq!(locate(far), (CHUNKS - 1, 0));
        assert!(TABLE[CHUNKS - 1].load(Ordering::Acquire).is_null());
        assert!(lookup((1 << 32) | (far as u64 + 1)).is_none());
        // The highest index a tag can hold is beyond the last chunk.
        assert_eq!(locate(u32::MAX as usize - 1).0, CHUNKS);
        assert!(lookup((1 << 32) | u64::from(u32::MAX)).is_none());
        // No account at all.
        assert!(lookup(0).is_none());
        assert!(lookup(1 << 32).is_none());
    }

    #[test]
    fn many_accounts_grow_the_table() {
        let _g = shared();
        let accounts: Vec<MemAccount> = (0..200).map(|_| MemAccount::open()).collect();
        let mut tags: Vec<u64> = accounts.iter().map(MemAccount::tag).collect();
        assert!(tags.iter().all(|&t| t != 0));
        tags.sort_unstable();
        tags.dedup();
        assert_eq!(tags.len(), 200);
        assert!(accounts.iter().all(|a| a.used() == Some(0)));
    }
}
