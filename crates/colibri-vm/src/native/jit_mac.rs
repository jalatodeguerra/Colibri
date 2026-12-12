//! The code arena on macOS: one `MAP_JIT` mapping.
//!
//! A hardened-runtime (and so every notarised) process may only map executable memory that is
//! created with `MAP_JIT`, and only if it carries the `com.apple.security.cs.allow-jit`
//! entitlement; `cranelift_jit::ArenaMemoryProvider` maps plain memory and flips it from
//! read-write to read-execute with `mprotect`, which such a process is killed for. Without the
//! entitlement `mmap` with `MAP_JIT` fails with an error, and `JitHandle::new` then turns the tier
//! off (the program runs in the interpreter); it never kills the process.
//!
//! Each code module (one per machine and generation, so one per thread-task worker too) maps a
//! region of its own. Apple's porting guide says a hardened process with `allow-jit` may create
//! only one `MAP_JIT` region. The kernel appears to enforce that only for a process that opts in
//! (the `com.apple.security.cs.single-jit` entitlement, which WebKit added), and the
//! hardened-runtime CI run (`tests/native.rs`, signed with `allow-jit`) maps many in one process,
//! so it fails where the limit is enforced. There a later module's `mmap` fails like the one
//! above: that machine runs in the interpreter, nothing worse.
//!
//! How a `MAP_JIT` mapping is written:
//!
//! - On Apple silicon the mapping is read-write-execute for the kernel, and each *thread* decides
//!   whether it may write it or execute it (never both): `pthread_jit_write_protect_np(0)` makes
//!   the calling thread's view writable, `(1)` makes it executable again. A new thread starts
//!   executable, so code that has been finalized runs on every thread. Only the compiling thread
//!   is ever writable, and only inside a [`WriteScope`] that `lower` and `leaf_lower` hold
//!   around `define_function` and `finalize_definitions`: a scope ends, on every path including a
//!   panic, with the thread back in execute mode, so a failed compile cannot leave a thread that
//!   then enters native code unable to run it. Scopes do not nest (the end of an inner one would
//!   make the thread executable while the outer one still writes): a compile holds its module's
//!   `RefCell` for the whole scope and never starts another compile, and no code of the arena
//!   runs inside one.
//! - On Intel the mapping is plain read-write-execute and there is nothing to toggle.
//! - After code is written the instruction cache must be invalidated (`sys_icache_invalidate`) on
//!   arm64; it is done here in `finalize`, for the bytes placed since the last one.
//!
//! The arena is a bump allocator over the one mapping, in bytes rather than pages, so unlike the
//! generic arena a compile does not take a fresh page (16 KiB here) of the 8 MiB. Only code is
//! placed: the tier defines no data objects (constants live in the code buffers), so a request for
//! writable or read-only memory is refused rather than served from a mapping that a thread could
//! not both write and execute.

use std::ffi::c_void;
use std::io;

use cranelift_jit::{BranchProtection, JITMemoryKind, JITMemoryProvider};
use cranelift_module::ModuleResult;

// In libSystem (`libkern/OSCacheControl.h`); the `libc` crate does not declare it.
unsafe extern "C" {
    #[cfg(target_arch = "aarch64")]
    fn sys_icache_invalidate(start: *mut c_void, len: usize);
}

/// While it lives, the calling thread may write the code arena (and cannot run code in it).
#[must_use]
pub(crate) struct WriteScope(());

impl WriteScope {
    pub(crate) fn new() -> WriteScope {
        // SAFETY: a per-thread switch with no pointer argument; it affects only `MAP_JIT` pages.
        #[cfg(target_arch = "aarch64")]
        unsafe {
            libc::pthread_jit_write_protect_np(0)
        };
        WriteScope(())
    }
}

impl Drop for WriteScope {
    fn drop(&mut self) {
        // SAFETY: as in `new`.
        #[cfg(target_arch = "aarch64")]
        unsafe {
            libc::pthread_jit_write_protect_np(1)
        };
    }
}

pub(crate) struct MacArena {
    base: *mut u8,
    size: usize,
    /// Bytes handed out.
    used: usize,
    /// Bytes whose instruction cache has been invalidated.
    flushed: usize,
    /// Whether any code of the arena was ever finalized (it may then be running).
    finalized: bool,
}

// SAFETY: the arena owns its mapping, and nothing else points at it except the function pointers
// that were handed out (cranelift-jit's own arena makes the same claim).
unsafe impl Send for MacArena {}

impl MacArena {
    /// Maps `size` bytes with `MAP_JIT`. Fails (an error, not a signal) in a hardened-runtime
    /// process that does not have the `allow-jit` entitlement.
    pub(crate) fn new(size: usize) -> io::Result<MacArena> {
        // SAFETY: an anonymous mapping at an address of the system's choosing.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_JIT,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(MacArena {
            base: p.cast(),
            size,
            used: 0,
            flushed: 0,
            finalized: false,
        })
    }
}

impl JITMemoryProvider for MacArena {
    fn allocate(&mut self, size: usize, align: u64, kind: JITMemoryKind) -> io::Result<*mut u8> {
        if !matches!(kind, JITMemoryKind::Executable) {
            return Err(io::Error::other("the code arena holds code only"));
        }
        if self.base.is_null() {
            return Err(io::Error::other("the code arena was freed"));
        }
        let align = usize::try_from(align).unwrap_or(usize::MAX).max(1);
        let at = super::jit::fit(self.used, self.size, size, align)
            .ok_or_else(|| io::Error::other("the reserved code arena is full"))?;
        self.used = at + size;
        // SAFETY: `fit` gave `at + size <= self.size` without overflow, and `base` is the start
        // of the mapping of `size` bytes (not null: checked above, and `free_memory` is the only
        // place that nulls it), so the pointer is inside it, or one past its end for `size` 0.
        Ok(unsafe { self.base.add(at) })
    }

    unsafe fn free_memory(&mut self) {
        if self.base.is_null() {
            return;
        }
        // SAFETY: the whole mapping, which the caller says nothing runs in or points into.
        unsafe { libc::munmap(self.base.cast(), self.size) };
        self.base = std::ptr::null_mut();
    }

    fn finalize(&mut self, _branch_protection: BranchProtection) -> ModuleResult<()> {
        if self.used > self.flushed {
            // SAFETY: the bytes placed since the last call, inside the mapping.
            #[cfg(target_arch = "aarch64")]
            unsafe {
                sys_icache_invalidate(self.base.add(self.flushed).cast(), self.used - self.flushed)
            };
            self.flushed = self.used;
            self.finalized = true;
        }
        Ok(())
    }
}

impl Drop for MacArena {
    fn drop(&mut self) {
        // Finalized code may still be running (the module that owns this provider is freed
        // explicitly, by `free_memory`, when nothing is): only an arena that never held finished
        // code is released here.
        if !self.finalized {
            // SAFETY: nothing ran from it.
            unsafe { self.free_memory() };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `fn() -> u32` returning 42, for the host's instruction set.
    #[cfg(target_arch = "aarch64")]
    const RET42: [u8; 8] = [0x40, 0x05, 0x80, 0x52, 0xc0, 0x03, 0x5f, 0xd6];
    #[cfg(target_arch = "x86_64")]
    const RET42: [u8; 6] = [0xb8, 0x2a, 0, 0, 0, 0xc3];

    fn place(arena: &mut MacArena) -> *mut u8 {
        let p = arena
            .allocate(RET42.len(), 16, JITMemoryKind::Executable)
            .unwrap();
        // SAFETY: `p` has room for the bytes, and the calling thread is in a write scope.
        unsafe { std::ptr::copy_nonoverlapping(RET42.as_ptr(), p, RET42.len()) };
        p
    }

    #[test]
    fn code_is_written_in_a_scope_and_runs_on_every_thread() {
        let mut arena = MacArena::new(1 << 20).unwrap();
        let (p, q) = {
            let _w = WriteScope::new();
            let (p, q) = (place(&mut arena), place(&mut arena));
            arena.finalize(BranchProtection::None).unwrap();
            (p, q)
        };
        // Both functions share a page: a compile does not take a page of its own.
        assert_eq!(p as usize / 4096, q as usize / 4096);
        let (a, b) = (p as usize, q as usize);
        let run = |addr: usize| {
            // SAFETY: finalized code of the type `fn() -> u32`, in a mapping that is not freed.
            let f: extern "C" fn() -> u32 = unsafe { std::mem::transmute(addr) };
            f()
        };
        assert_eq!(run(a), 42);
        // A thread that never wrote runs it as well.
        assert_eq!(std::thread::spawn(move || run(b)).join().unwrap(), 42);
    }

    #[test]
    fn a_panic_in_a_scope_leaves_the_thread_able_to_run_code() {
        let mut arena = MacArena::new(1 << 20).unwrap();
        let p = {
            let _w = WriteScope::new();
            let p = place(&mut arena);
            arena.finalize(BranchProtection::None).unwrap();
            p
        };
        let r = std::panic::catch_unwind(|| {
            let _w = WriteScope::new();
            panic!("a failed compile");
        });
        assert!(r.is_err());
        // SAFETY: as above.
        let f: extern "C" fn() -> u32 = unsafe { std::mem::transmute(p) };
        assert_eq!(f(), 42);
    }

    #[test]
    fn a_full_arena_and_data_requests_are_refused() {
        let mut arena = MacArena::new(4096).unwrap();
        assert!(arena.allocate(8, 1, JITMemoryKind::Writable).is_err());
        assert!(arena.allocate(4096, 1, JITMemoryKind::Executable).is_ok());
        assert!(arena.allocate(1, 1, JITMemoryKind::Executable).is_err());
    }
}
