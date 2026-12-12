//! The code arena on Windows.
//!
//! `cranelift_jit::ArenaMemoryProvider` reserves its arena with the `region` crate, which on
//! Windows reserves and commits it in one call (`MEM_RESERVE | MEM_COMMIT`): every machine that
//! compiled a chunk would then charge `CODE_CAP` (8 MiB) against the system's commit limit, and a
//! pool of N thread-task workers N times that. This provider reserves the same address range
//! (`MEM_RESERVE`, no commit charge) and commits it a few pages at a time, as code is placed.
//!
//! It is the arena of `cranelift-jit` in little: segments are runs of whole pages inside the one
//! reservation, one kind of memory each (executable, writable, read-only); a segment is made
//! writable when it is committed and gets its final protection in `finalize`. Addresses never
//! move. The Windows calls are declared here (kernel32 is linked by `std` already), so that no
//! crate is added for six functions. Every Windows page is 4 KiB.

use std::ffi::c_void;
use std::io;

use cranelift_jit::{BranchProtection, JITMemoryKind, JITMemoryProvider};
use cranelift_module::{ModuleError, ModuleResult};

const PAGE: usize = 4096;

const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_RELEASE: u32 = 0x8000;
const PAGE_NOACCESS: u32 = 0x01;
const PAGE_READONLY: u32 = 0x02;
const PAGE_READWRITE: u32 = 0x04;
const PAGE_EXECUTE_READ: u32 = 0x20;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn VirtualAlloc(addr: *mut c_void, size: usize, kind: u32, protect: u32) -> *mut c_void;
    fn VirtualFree(addr: *mut c_void, size: usize, kind: u32) -> i32;
    fn VirtualProtect(addr: *mut c_void, size: usize, new: u32, old: *mut u32) -> i32;
    fn FlushInstructionCache(process: *mut c_void, addr: *const c_void, size: usize) -> i32;
    fn GetCurrentProcess() -> *mut c_void;
}

/// A run of committed pages of one kind, filled from the front.
struct Segment {
    ptr: *mut u8,
    /// Committed bytes (whole pages).
    len: usize,
    used: usize,
    /// The protection it gets in `finalize`.
    target: u32,
    finalized: bool,
}

pub(crate) struct WinArena {
    base: *mut u8,
    /// Reserved bytes.
    size: usize,
    /// Bytes of the reservation given to segments so far (committed).
    next: usize,
    segments: Vec<Segment>,
}

// SAFETY: the arena owns its reservation and its segments, and the pointers in it are not shared
// with anything that is not behind `&mut self` (cranelift-jit's own arena makes the same claim).
unsafe impl Send for WinArena {}

impl WinArena {
    /// Reserves `size` bytes of address space (nothing is committed).
    pub(crate) fn new(size: usize) -> io::Result<WinArena> {
        let size = size
            .checked_next_multiple_of(PAGE)
            .ok_or_else(|| io::Error::other("the code arena is too large"))?;
        // SAFETY: a plain reservation: no address asked for, no memory touched.
        let base = unsafe { VirtualAlloc(std::ptr::null_mut(), size, MEM_RESERVE, PAGE_NOACCESS) };
        if base.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(WinArena {
            base: base.cast(),
            size,
            next: 0,
            segments: Vec::new(),
        })
    }

    /// Commits `len` more bytes at `at` as read-write.
    ///
    /// # Safety
    /// `at..at + len` lies inside the reservation (`at + len <= size`, without overflow), and the
    /// arena has not been freed.
    unsafe fn commit(&self, at: usize, len: usize) -> io::Result<()> {
        // SAFETY: the caller's: `base + at` is inside the reservation, and so are the `len` bytes
        // from it that are committed.
        let p = unsafe { VirtualAlloc(self.base.add(at).cast(), len, MEM_COMMIT, PAGE_READWRITE) };
        if p.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl JITMemoryProvider for WinArena {
    fn allocate(&mut self, size: usize, align: u64, kind: JITMemoryKind) -> io::Result<*mut u8> {
        if self.base.is_null() {
            return Err(io::Error::other("the code arena was freed"));
        }
        let align = usize::try_from(align).unwrap_or(usize::MAX).max(1);
        if align > PAGE {
            return Err(io::Error::other("alignment over the page size"));
        }
        let target = match kind {
            JITMemoryKind::Executable => PAGE_EXECUTE_READ,
            JITMemoryKind::Writable => PAGE_READWRITE,
            JITMemoryKind::ReadOnly => PAGE_READONLY,
        };
        // Room in the open segment of this kind?
        let placed = self.segments.iter_mut().find_map(|s| {
            if s.target != target || s.finalized {
                return None;
            }
            let at = super::jit::fit(s.used, s.len, size, align)?;
            Some((s, at))
        });
        if let Some((s, at)) = placed {
            // SAFETY: `fit` gave `at + size <= s.len` without overflow, and `s.ptr` is the start
            // of the segment's `len` committed bytes.
            let p = unsafe { s.ptr.add(at) };
            s.used = at + size;
            return Ok(p);
        }
        // Otherwise a new run of pages (a segment that is the last of the reservation could grow,
        // but code is placed one function at a time and a new segment costs one page at most).
        let full = || io::Error::other("the reserved code arena is full");
        let len = size.checked_next_multiple_of(PAGE).ok_or_else(full)?;
        if self.next.checked_add(len).is_none_or(|end| end > self.size) {
            return Err(full());
        }
        // SAFETY: `next + len <= size`, tested above without overflow, and the arena was not freed
        // (`base` is not null: tested first).
        unsafe { self.commit(self.next, len) }?;
        // SAFETY: `next + len <= size` (tested above, without overflow), so the pointer is inside
        // the reservation, and the pages from it are committed (`commit`, which failed otherwise).
        let ptr = unsafe { self.base.add(self.next) };
        self.next += len;
        self.segments.push(Segment {
            ptr,
            len,
            used: size,
            target,
            finalized: false,
        });
        Ok(ptr)
    }

    unsafe fn free_memory(&mut self) {
        if self.base.is_null() {
            return;
        }
        self.segments.clear();
        // SAFETY: the whole reservation, which no segment points into any more.
        unsafe { VirtualFree(self.base.cast(), 0, MEM_RELEASE) };
        self.base = std::ptr::null_mut();
    }

    fn finalize(&mut self, _branch_protection: BranchProtection) -> ModuleResult<()> {
        for s in self.segments.iter_mut().filter(|s| !s.finalized) {
            let mut old = 0u32;
            // SAFETY: the segment is committed pages of our reservation.
            let ok = unsafe { VirtualProtect(s.ptr.cast(), s.len, s.target, &raw mut old) };
            if ok == 0 {
                return Err(ModuleError::Allocation {
                    err: io::Error::last_os_error(),
                });
            }
            if s.target == PAGE_EXECUTE_READ {
                // SAFETY: as above. A no-op on x86-64, needed on arm64.
                unsafe { FlushInstructionCache(GetCurrentProcess(), s.ptr.cast(), s.len) };
            }
            s.finalized = true;
        }
        Ok(())
    }
}

impl Drop for WinArena {
    fn drop(&mut self) {
        // Code that was finalized may still be running (the module that owns this provider is
        // freed explicitly, by `free_memory`, when nothing is): only an arena that never held
        // finished code is released here.
        if !self.base.is_null() && self.segments.iter().all(|s| !s.finalized) {
            // SAFETY: as in `free_memory`.
            unsafe { self.free_memory() };
        }
    }
}
