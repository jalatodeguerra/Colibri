//! The audit of `colibri test --realtime` (real-time design 6.4, 3.6 and 7.6): the calls a `test`
//! block makes into `@realtime` functions run with an armed allocation and free counter, and a
//! call that allocates or frees anything fails the test.
//!
//! **Counting.** [`Audit`] is the global allocator of the `colibri` binary, around its own
//! allocator. It counts nothing until `--realtime` turns it on ([`enable`], one `Relaxed` load of
//! a static per allocation and per free is all a run that does not audit pays), and then it counts
//! only on a thread whose flag is set ([`arm`]), so the workers of a thread task and every other
//! thread are not measured (the counting across threads is not part of this mode). A
//! reallocation counts as an allocation and a free, as in `tests/realtime_rows.rs`: it may move
//! the block.
//!
//! **Arming only around the call.** The flag is not set for the test: the machine
//! (`colibri_vm::rtguard`) runs a call into a `@realtime` function from code that is not
//! `@realtime` in a dispatch loop of its own and tells [`Auditor`] at both ends, and the
//! auditor's `before` ends with [`arm`] and its `after` starts with [`disarm`]. What the test
//! does before the call (builds the arguments, a `Buffer`, an object) and after it (checks the
//! result, drops what it made) is not counted, and neither is the machine's own bookkeeping on
//! either side. Inside the window the interpreter runs the function as it runs anything, so what
//! it counts is the function's own allocations and frees plus any the interpreter makes for it
//! (a copy-on-write clone, a host function's buffer): the point of the audit. Before the
//! window opens the machine reserves room in its stacks, so that growing them is not counted.
//! A call made by `@realtime` code is inside the window of the outermost one.

// The counting global allocator forwards to the allocator it wraps (`GlobalAlloc` is an unsafe trait).
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};

/// Whether `--realtime` turned the audit on in this process.
static ON: AtomicBool = AtomicBool::new(false);

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
    static FREES: Cell<u64> = const { Cell::new(0) };
}

/// The global allocator of the `colibri` binary, with the counters of the audit around it.
pub struct Audit<A>(pub A);

#[inline(always)]
fn note(allocs: u64, frees: u64) {
    if ON.load(Ordering::Relaxed) {
        count(allocs, frees);
    }
}

#[cold]
#[inline(never)]
fn count(allocs: u64, frees: u64) {
    if ARMED.with(Cell::get) {
        ALLOCS.with(|c| c.set(c.get() + allocs));
        FREES.with(|c| c.set(c.get() + frees));
    }
}

// SAFETY: every method forwards to the wrapped allocator unchanged, with the caller's arguments,
// so the contract of `GlobalAlloc` is the one it already keeps; the counters are `const`
// thread-local `Cell`s, which never allocate.
unsafe impl<A: GlobalAlloc> GlobalAlloc for Audit<A> {
    #[inline]
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        note(1, 0);
        // SAFETY: the caller upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { self.0.alloc(l) }
    }
    #[inline]
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        note(1, 0);
        // SAFETY: the caller upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { self.0.alloc_zeroed(l) }
    }
    #[inline]
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        note(1, 1);
        // SAFETY: the caller upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { self.0.realloc(p, l, n) }
    }
    #[inline]
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        note(0, 1);
        // SAFETY: the caller upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { self.0.dealloc(p, l) }
    }
}

/// Turns the audit on for this process: from now on a thread that [`arm`]s is counted.
pub fn enable() {
    ON.store(true, Ordering::Relaxed);
}

/// Starts counting on this thread, from zero.
pub fn arm() {
    ALLOCS.with(|c| c.set(0));
    FREES.with(|c| c.set(0));
    ARMED.with(|c| c.set(true));
}

/// Stops counting on this thread and gives the allocations and frees since [`arm`].
pub fn disarm() -> (u64, u64) {
    ARMED.with(|c| c.set(false));
    (ALLOCS.with(Cell::get), FREES.with(Cell::get))
}

/// Whether the global allocator of this process is [`Audit`] (and the audit is on): an allocation
/// made while armed is counted. A binary that does not install it, as a test binary of this
/// crate does not, would otherwise pass every call with a counter that sees nothing.
pub fn installed() -> bool {
    enable();
    arm();
    let probe = std::hint::black_box(Box::new(0u64));
    let (allocs, _) = disarm();
    drop(probe);
    allocs > 0
}

/// The hooks the machine calls at the two ends of an audited call.
pub struct Auditor {
    program: std::cell::RefCell<Option<std::rc::Rc<colibri_runtime::Program>>>,
}

impl Auditor {
    pub fn new() -> std::rc::Rc<Auditor> {
        std::rc::Rc::new(Auditor {
            program: std::cell::RefCell::new(None),
        })
    }

    /// Gives the auditor the program that was loaded, to name functions with.
    pub fn attach(&self, program: std::rc::Rc<colibri_runtime::Program>) {
        *self.program.borrow_mut() = Some(program);
    }

    fn name_of(&self, f: colibri_runtime::reflect::FnId) -> String {
        self.program
            .borrow()
            .as_ref()
            .and_then(|p| p.fns.get(f.0 as usize))
            .map_or_else(|| format!("function #{}", f.0), |d| d.name.clone())
    }
}

impl colibri_runtime::RtHooks for Auditor {
    fn before(&self, _call: &colibri_runtime::RtCall<'_>) {
        arm();
    }

    fn after(
        &self,
        call: &colibri_runtime::RtCall<'_>,
        result: colibri_runtime::RtResult<'_>,
    ) -> Option<String> {
        let (allocs, frees) = disarm();
        // A call that faulted fails its test with its own panic: the path of a panic allocates.
        if !matches!(result, colibri_runtime::RtResult::Returned(_)) || (allocs == 0 && frees == 0)
        {
            return None;
        }
        let times = |n: u64| format!("{n} time{}", if n == 1 { "" } else { "s" });
        Some(format!(
            "realtime audit: `{}` allocated {} and freed {} in this call; a `@realtime` function allocates and frees nothing",
            self.name_of(call.function),
            times(allocs),
            times(frees)
        ))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_binary_that_does_not_install_the_allocator_is_found_out() {
        // The unit tests of this crate run under the system allocator: the probe allocates while
        // armed and nothing is counted, so `--realtime` refuses to run rather than pass every call.
        assert!(!super::installed());
    }
}
