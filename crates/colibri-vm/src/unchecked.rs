//! The only unchecked code of the bytecode VM: the register accesses and the instruction fetch of
//! the dispatch loop, and the append of ASCII digits to a string (`push_int`).
//!
//! `exec` reads and writes the registers of the running frame several times per instruction, and
//! a bounds check on each is a fifth of its work. The accesses are sound because of an invariant
//! the machine keeps and the compiler proves, not because of anything in this file; the callers
//! (the `rd!` and `wr!` macros of `run/mod.rs`) state it, and `Op::unchecked_regs_end` and
//! `Chunk::verify_registers` are its proof obligation:
//!
//! 1. the register file holds the whole window of the running frame (`base + nregs` registers);
//! 2. every register an instruction accesses through these functions is below `nregs`.
//!
//! The code of a chunk is `Cell<Op>`s, so that the debugger can patch it while frames run it
//! (`crate::debug`). That does not touch the proof: `Chunk::verify_registers` is run once, when
//! the chunk is compiled, and the debugger only ever exchanges a `Step` or a `Mark` for a
//! `Breakpoint` and back (`Patch::original` is asserted to be one of the two when a patch is
//! made), all three of which `Op::unchecked_regs_end` classifies as using no register.
//!
//! Debug builds (the test suites) check the index, so a violation fails there with a panic
//! instead of reading out of bounds. They also check that the register is one that
//! `Op::unchecked_regs_end` gives for the instruction that is running, which is what ties each arm
//! of `exec` to the verifier.
//!
//! # What bounds the indices, and where a chunk comes from
//! Both proofs are made by the compiler, on code it made itself, in every build, not only in
//! debug builds. There is no bytecode file format and no loader or deserialiser: a `.cbi` file is
//! the text of a host binding's interface, read by the checker, and cannot become code. The only
//! function that makes a chunk with code is `compile_body`, which runs `Chunk::verify_registers`
//! and `Chunk::verify_control` last (a chunk that fails either is a compile error, not a chunk).
//! The one other chunk, the shim of a host call (`host.rs`), has no code and `verified_len` 0,
//! which `Running::new` and the calls refuse. After that nothing in the crate changes the code
//! but the debugger's `Breakpoint` patches, and `Chunk::code`, `nregs` and `unwind` are private
//! to the crate, so no embedder can write a `Cell` of the code that the dispatch loop trusts. So
//! the register file and the code are indexed by values that the verifier bounded, and a hostile
//! program can only reach these accesses through a compiler bug that the verifier misses.

use std::cell::Cell;
use std::ops::Deref;
use std::rc::Rc;

use colibri_core::value::Value;

use crate::bytecode::{Chunk, Op};

/// The chunk the dispatch loop runs, with its code as a slice kept next to it, so that fetching
/// an instruction is one indexing and not a walk through the `Rc` and the chunk's vector.
///
/// The two cannot be set apart: `new` and `set` take the `Rc` and derive the slice from it, and
/// the only way to read the slice is `ops`, whose lifetime is that of the borrow of `self`.
pub(crate) struct Running {
    chunk: Rc<Chunk>,
    /// The code of `chunk`, with the lifetime erased. Never exposed with a longer lifetime than
    /// a borrow of `self`.
    ops: *const [Cell<Op>],
}

impl Running {
    /// Runs `chunk` from `pc`, or `None` when it may not be run from there: the chunk has not
    /// passed `Chunk::verify_control` (a host call's shim, which has no code), or `pc` is not an
    /// instruction of it. (`verified_len` is the length of the code that was verified; the field
    /// is private to the crate and `verify_control` clears it before it looks.) This is the only way to get a `Running`, so the unchecked fetch below
    /// only ever sees verified code, entered at an instruction.
    #[inline(always)]
    pub(crate) fn new(chunk: Rc<Chunk>, pc: usize) -> Option<Running> {
        // One load and one compare; 0 (never verified) fails for every pc.
        if pc >= chunk.verified_len as usize {
            return None;
        }
        debug_assert_eq!(chunk.verified_len as usize, chunk.code.len());
        let ops = std::ptr::from_ref::<[Cell<Op>]>(&chunk.code[..]);
        Some(Running { chunk, ops })
    }

    /// [`Running::new`] for the frame the loop returns to or continues in, without the check of
    /// `pc`: one load and compare less on every return and after every call.
    ///
    /// # Safety
    /// `chunk` has passed `Chunk::verify_control` and the frame's `pc` is an instruction of it.
    /// The check is made where a frame is made, not where the loop comes back to it. Frames are
    /// pushed at four places (six with the native tier, see the end of this list), and whoever
    /// adds another owns the check:
    ///
    /// 1. `push_call_with` (every call of a Colibri function or closure): refuses a callee
    ///    without the proof, or a start that is not an instruction;
    /// 2. `op_call_hidden` (the prelude's functions): refuses a callee without the proof; its
    ///    start is 0;
    /// 3. `push_entry` (engine.rs), a `NativeEntry` frame: nothing checks it there. It is run
    ///    only by the `exec` that starts on it, whose start (`Running::new`, and again at every
    ///    resume of a coroutine) checks it, and no `reload!` goes below the entry frame of its
    ///    own `exec`: popping it ends the loop, and unwinding stops at it (`catch` returns `Err`);
    /// 4. `call_host` (host.rs), the shim of a host call, whose chunk has no code and
    ///    `verified_len` 0: it is popped when the host function returns or unwinds, before control
    ///    is back in `exec`, and while a coroutine is parked in one `exec` has returned
    ///    (`Exit::Suspend`). A callback that the host function makes runs a nested `exec` that
    ///    starts on its own entry frame, above the shim.
    /// 5. `rt_call` (native/helpers.rs, the `native` feature), a call made by native code: refuses
    ///    a callee whose start is not below `verified_len`, as `push_call_with` does.
    /// 6. `materialise_records` (native/helpers.rs), which makes the frame of a callee that was
    ///    entered through the scalar entry and so had only a record: the push of the record
    ///    (`rt_push`, or compiled code that found the table entry current) used an entry that
    ///    `fast_fill` made after refusing a callee whose start is not below `verified_len`, for
    ///    the same chunk and start that `materialise_records` computes again, and the table does
    ///    not change while native code runs (`new_generation` asserts it). A debug assertion
    ///    repeats the test there.
    ///
    /// Everything else only moves a frame's pc: `sync!` writes the pc of an instruction of the
    /// frame's own chunk when the loop leaves it; a native exit (`native::activate`) and
    /// `rt_call` write the pc of an instruction that native code compiled, or the one after a
    /// `Call`, which is still inside the code (a chunk ends in `PAD` traps); a landing pad is a pc that `verify_control`
    /// checked in the chunk of the frame (`catch`); the one decrement, of `redo`, happens before
    /// `exec` starts and so meets the start check. Nothing assigns `Frame::chunk` after a push.
    #[inline(always)]
    pub(crate) unsafe fn set_trusted(&mut self, chunk: Rc<Chunk>, pc: usize) {
        debug_assert!(
            pc < chunk.verified_len as usize,
            "a frame that cannot be run"
        );
        let ops = std::ptr::from_ref::<[Cell<Op>]>(&chunk.code[..]);
        *self = Running { chunk, ops };
    }

    /// The instruction at `pc`, without a bounds check.
    ///
    /// # Safety
    /// `pc < self.code.len()`. `new` established that for the entry `pc`; from there the
    /// dispatch loop keeps it by construction: `Chunk::verify_control` proved that the code ends
    /// in `PAD` traps (which never advance), that every jump lands in `0..=real`, and every
    /// skip of `exec` (`skip!`) is at most `MAX_SKIP`, so the instruction after a real one, and
    /// any skip from it, is still inside the code; a frame's entry is checked by `new`, or
    /// guaranteed as `set_trusted` says.
    #[inline(always)]
    pub(crate) unsafe fn fetch(&self, pc: usize) -> Op {
        debug_assert!(pc < self.chunk.code.len(), "fetch past the end of the code");
        // SAFETY: the caller's contract above.
        unsafe { self.ops().get_unchecked(pc) }.get()
    }

    /// The code of the chunk, one cell per instruction: a read is `Cell::get`, a plain load of
    /// the eight bytes, and sees what the debugger put there at once.
    #[inline(always)]
    pub(crate) fn ops(&self) -> &[Cell<Op>] {
        // SAFETY: `ops` points into the boxed slice of `self.chunk`, which `self` keeps alive.
        // The slice is not moved: the `Rc` keeps it in place whatever happens to `self`. Its
        // elements are `Cell`s, the only way the code of a chunk inside an `Rc` is ever written
        // (`Cell::set`, whole instructions, by the debugger's patching in `crate::debug`), and a
        // `Cell` may be written while shared references to it exist. The reference handed out
        // is a shared one to the slice, never a reference to an `Op`, so no `&Op` can see a
        // half-written instruction: `Cell<Op>` is not `Sync`, and the chunk is only reachable
        // through an `Rc`, which is not `Send`, so no other thread can hold a reference to these
        // cells, and none can write while this one reads.
        #[allow(unsafe_code)]
        unsafe {
            &*self.ops
        }
    }
}

impl Deref for Running {
    type Target = Chunk;
    #[inline(always)]
    fn deref(&self) -> &Chunk {
        &self.chunk
    }
}

/// The register at `at`.
///
/// # Safety
/// `at < regs.len()`.
#[inline(always)]
pub(crate) unsafe fn get(regs: &[Value], at: usize) -> &Value {
    if cfg!(debug_assertions) {
        &regs[at]
    } else {
        // SAFETY: the caller guarantees `at < regs.len()`.
        unsafe { regs.get_unchecked(at) }
    }
}

/// The register at `at`, to write.
///
/// # Safety
/// `at < regs.len()`.
#[inline(always)]
pub(crate) unsafe fn get_mut(regs: &mut [Value], at: usize) -> &mut Value {
    if cfg!(debug_assertions) {
        &mut regs[at]
    } else {
        // SAFETY: the caller guarantees `at < regs.len()`.
        unsafe { regs.get_unchecked_mut(at) }
    }
}

/// Appends the decimal form of `x`, as `show` writes an integer (without the formatting
/// machinery, which is most of the cost of building a short string).
pub(crate) fn push_int(out: &mut String, x: i64) {
    const PAIRS: &[u8; 200] = b"0001020304050607080910111213141516171819\
2021222324252627282930313233343536373839\
4041424344454647484950515253545556575859\
6061626364656667686970717273747576777879\
8081828384858687888990919293949596979899";
    const { assert!(PAIRS.is_ascii()) };
    let mut digits = [0u8; 20];
    let mut at = digits.len();
    let mut n = x.unsigned_abs();
    while n >= 100 {
        let r = (n % 100) as usize * 2;
        n /= 100;
        at -= 2;
        digits[at] = PAIRS[r];
        digits[at + 1] = PAIRS[r + 1];
    }
    if n >= 10 {
        let r = n as usize * 2;
        at -= 2;
        digits[at] = PAIRS[r];
        digits[at + 1] = PAIRS[r + 1];
    } else {
        at -= 1;
        digits[at] = b'0' + n as u8;
    }
    if x < 0 {
        out.push('-');
    }
    // SAFETY: `digits[at..]` holds only bytes written above: entries of `PAIRS`, which the
    // `const` assertion at its definition makes ASCII, and `b'0' + n` for `n < 10`.
    unsafe { push_ascii(out, &digits[at..]) }
}

/// Appends ASCII bytes to a string without the UTF-8 check.
///
/// # Safety
/// Every byte of `bytes` is below 0x80.
#[inline(always)]
unsafe fn push_ascii(out: &mut String, bytes: &[u8]) {
    if cfg!(debug_assertions) {
        out.push_str(std::str::from_utf8(bytes).expect("ASCII digits"));
    } else {
        // SAFETY: ASCII bytes are valid UTF-8 on their own, so the string stays valid.
        unsafe { out.as_mut_vec() }.extend_from_slice(bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::push_int;

    #[test]
    fn integers_are_written_as_show_writes_them() {
        for x in [
            0,
            1,
            9,
            10,
            11,
            99,
            100,
            101,
            999,
            1000,
            12_345,
            -1,
            -10,
            -100,
            -4_611_686_018_427_387_904,
            i64::MAX,
            i64::MIN,
        ] {
            let mut out = String::from(">");
            push_int(&mut out, x);
            assert_eq!(out, format!(">{x}"));
        }
    }
}
