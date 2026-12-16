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

// The methods are never inlined: with fat LTO the global allocator is inlined at every allocation
// site of the binary, and the check then costs about 500 KB of code (measured); out of line there
// is one copy and the sites are as they were.
//
// SAFETY: every method forwards to the wrapped allocator unchanged, with the caller's arguments,
// so the contract of `GlobalAlloc` is the one it already keeps; the counters are `const`
// thread-local `Cell`s, which never allocate.
unsafe impl<A: GlobalAlloc> GlobalAlloc for Audit<A> {
    #[inline(never)]
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        note(1, 0);
        // SAFETY: the caller upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { self.0.alloc(l) }
    }
    #[inline(never)]
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        note(1, 0);
        // SAFETY: the caller upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { self.0.alloc_zeroed(l) }
    }
    #[inline(never)]
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        note(1, 1);
        // SAFETY: the caller upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { self.0.realloc(p, l, n) }
    }
    #[inline(never)]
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

/// What the compiled side of the audit knows of one function.
#[cfg(feature = "aot")]
enum Compiled {
    /// Compiled in this process: calls are run on it and compared.
    Ready(Box<colibri_vm::aot::inproc::Native>),
    /// Compiled but not comparable here: the reason.
    InterpreterOnly(String),
}

/// The hooks the machine calls at the ends of an audited call.
pub struct Auditor {
    program: std::cell::RefCell<Option<std::rc::Rc<colibri_runtime::Program>>>,
    sources: std::cell::RefCell<Option<std::rc::Rc<colibri_runtime::SourceMap>>>,
    /// What each audited function came to, by name, for the lines `colibri test` ends with.
    notes: std::cell::RefCell<std::collections::BTreeMap<String, Note>>,
    #[cfg(feature = "aot")]
    natives: std::cell::RefCell<std::collections::HashMap<u32, Compiled>>,
    #[cfg(feature = "aot")]
    pending: std::cell::RefCell<Option<colibri_vm::aot::inproc::Case>>,
}

/// How a function was checked, for the report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Note {
    /// Calls were run interpreted and compiled and the two agreed: the call count.
    Compared(u64),
    /// Only the interpreter ran it, for this reason.
    InterpreterOnly(String),
    /// Audited for allocations only (this build has no compiler).
    CountedOnly,
}

impl Auditor {
    pub fn new() -> std::rc::Rc<Auditor> {
        std::rc::Rc::new(Auditor {
            program: std::cell::RefCell::new(None),
            sources: std::cell::RefCell::new(None),
            notes: std::cell::RefCell::new(std::collections::BTreeMap::new()),
            #[cfg(feature = "aot")]
            natives: std::cell::RefCell::new(std::collections::HashMap::new()),
            #[cfg(feature = "aot")]
            pending: std::cell::RefCell::new(None),
        })
    }

    /// Gives the auditor the program that was loaded and its sources, to name functions with and
    /// to compile.
    pub fn attach(
        &self,
        program: std::rc::Rc<colibri_runtime::Program>,
        sources: std::rc::Rc<colibri_runtime::SourceMap>,
    ) {
        *self.program.borrow_mut() = Some(program);
        *self.sources.borrow_mut() = Some(sources);
    }

    fn name_of(&self, f: colibri_runtime::reflect::FnId) -> String {
        self.program
            .borrow()
            .as_ref()
            .and_then(|p| p.fns.get(f.0 as usize))
            .map_or_else(|| format!("function #{}", f.0), |d| d.name.clone())
    }

    /// The lines that say, after the run, which functions were compared with compiled code and
    /// which only ran interpreted.
    pub fn report(&self) -> Vec<String> {
        self.notes
            .borrow()
            .iter()
            .map(|(name, note)| match note {
                Note::Compared(n) => format!(
                    "realtime: `{name}` compared with compiled code ({n} call{})",
                    if *n == 1 { "" } else { "s" }
                ),
                Note::InterpreterOnly(why) => {
                    format!("realtime: `{name}` interpreter only: {why}")
                }
                Note::CountedOnly => {
                    format!("realtime: `{name}` audited for allocations (no compiled comparison)")
                }
            })
            .collect()
    }

    fn note(&self, name: String, note: Note) {
        self.notes.borrow_mut().insert(name, note);
    }

    #[cfg(feature = "aot")]
    fn line_of(&self, span: colibri_runtime::Span) -> u32 {
        match self.sources.borrow().as_ref() {
            Some(s) if s.contains(span.file) => s.line_col(span.file, span.start).0,
            _ => 0,
        }
    }

    /// Builds (once) what the compiled side of `call.function` is, and takes a copy of the
    /// arguments of this call. `Err` is a function the compiler refuses.
    #[cfg(feature = "aot")]
    fn prepare(&self, call: &colibri_runtime::RtCall<'_>) -> Result<(), String> {
        use colibri_vm::aot::inproc::{Built, Native};
        let id = call.function.0;
        if !self.natives.borrow().contains_key(&id) {
            let program = self.program.borrow().clone();
            let Some(program) = program else {
                return Ok(());
            };
            let built = Native::build(&program, call.function, &|span| self.line_of(span))?;
            let entry = match built {
                Built::Ready(n) => Compiled::Ready(n),
                Built::InterpreterOnly(why) => Compiled::InterpreterOnly(why),
            };
            self.natives.borrow_mut().insert(id, entry);
        }
        let natives = self.natives.borrow();
        let name = self.name_of(call.function);
        match natives.get(&id) {
            Some(Compiled::Ready(n)) => match n.prepare(call.args) {
                Ok(case) => {
                    *self.pending.borrow_mut() = Some(case);
                    let calls = match self.notes.borrow().get(&name) {
                        Some(Note::Compared(n)) => *n,
                        _ => 0,
                    };
                    self.note(name, Note::Compared(calls));
                }
                Err(why) => self.note(name, Note::InterpreterOnly(why)),
            },
            Some(Compiled::InterpreterOnly(why)) => {
                self.note(name, Note::InterpreterOnly(why.clone()));
            }
            None => {}
        }
        Ok(())
    }

    /// Runs the compiled function on the copy `prepare` made and compares it with what the
    /// interpreter did.
    #[cfg(feature = "aot")]
    fn compare(
        &self,
        call: &colibri_runtime::RtCall<'_>,
        result: &colibri_runtime::RtResult<'_>,
    ) -> Option<String> {
        use colibri_vm::aot::inproc::Interp;
        let case = self.pending.borrow_mut().take()?;
        let natives = self.natives.borrow();
        let Some(Compiled::Ready(native)) = natives.get(&call.function.0) else {
            return None;
        };
        let panicked;
        let interp = match result {
            colibri_runtime::RtResult::Returned(v) => Interp::Returned(v),
            // The test's own limits (its step budget, its memory limit) stopped the interpreter:
            // that is not what the function does, and its own panic says so.
            colibri_runtime::RtResult::Panicked(info) if info.budget || info.memory.is_some() => {
                return None;
            }
            colibri_runtime::RtResult::Panicked(info) => {
                let (function, span) = info
                    .stack
                    .first()
                    .map_or((String::new(), info.span), |t| (t.function.clone(), t.span));
                panicked = function;
                Interp::Panicked {
                    message: &info.message,
                    function: &panicked,
                    line: self.line_of(span),
                }
            }
            colibri_runtime::RtResult::Cancelled => return None,
        };
        match native.judge(&case, &interp) {
            Ok(()) => {
                let name = self.name_of(call.function);
                if let Some(Note::Compared(n)) = self.notes.borrow_mut().get_mut(&name) {
                    *n += 1;
                }
                None
            }
            Err(difference) => Some(format!(
                "realtime audit: `{}` differs between the interpreter and the compiled code: {difference}",
                self.name_of(call.function)
            )),
        }
    }
}

impl colibri_runtime::RtHooks for Auditor {
    fn before(&self, call: &colibri_runtime::RtCall<'_>) -> Result<(), String> {
        #[cfg(feature = "aot")]
        {
            *self.pending.borrow_mut() = None;
            self.prepare(call)?;
        }
        #[cfg(not(feature = "aot"))]
        self.note(self.name_of(call.function), Note::CountedOnly);
        Ok(())
    }

    fn start(&self) {
        arm();
    }

    fn after(
        &self,
        call: &colibri_runtime::RtCall<'_>,
        result: colibri_runtime::RtResult<'_>,
    ) -> Option<String> {
        let (allocs, frees) = disarm();
        // A call that faulted fails its test with its own panic: the path of a panic allocates.
        if matches!(result, colibri_runtime::RtResult::Returned(_)) && (allocs != 0 || frees != 0) {
            let times = |n: u64| format!("{n} time{}", if n == 1 { "" } else { "s" });
            return Some(format!(
                "realtime audit: `{}` allocated {} and freed {} in this call; a `@realtime` function allocates and frees nothing",
                self.name_of(call.function),
                times(allocs),
                times(frees)
            ));
        }
        #[cfg(feature = "aot")]
        return self.compare(call, &result);
        #[cfg(not(feature = "aot"))]
        None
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
