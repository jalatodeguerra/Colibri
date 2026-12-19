//! The helpers native code calls (`extern "C"`).
//!
//! They are the only code that touches a frame's registers on behalf of native code, so every
//! rule about `Value` lives here: tags are tested, never assumed, and a slot is written only when
//! it holds a scalar or `Unit` (the `put!` invariant of the dispatch loop). Each helper catches
//! Rust panics: unwinding through native frames, which carry no unwind information, is not
//! allowed. The panic is parked in the context and re-raised by whoever entered native code,
//! once every native frame is gone.
//!
//! # What the `unsafe` code of this file relies on
//!
//! The helpers are `unsafe extern "C" fn`: native code (or the Rust driver of the Miri job,
//! `driver.rs`) calls them with raw pointers, and no Rust signature can say what makes those
//! pointers good. Four facts do, and the `SAFETY` comments of this file name them by their label.
//!
//! - **ctx.** `ctx` is the pointer to the `NativeCtx` that `NativeCtx::new` made for the
//!   `run_native` that is running native code. `activate` gave it to the compiled function
//!   (`ptr::from_mut` of its own `&mut NativeCtx`), and compiled code passes it on unchanged to
//!   every helper. The context is a local of `run_native`, which is suspended in `activate` for as
//!   long as native code runs, so it is live; the only Rust reference to it is `activate`'s, which
//!   the pointer was derived from and which is not used until the compiled function returns, so the
//!   helper is the only user. Helpers run one at a time on one thread (the context holds raw
//!   pointers, so it is not `Send`). Each helper makes its `&mut NativeCtx` from the pointer at its
//!   entry (the one `unsafe` step for the context; `guarded` and `plain` take the reference); a
//!   helper that runs native code again (`rt_call` through `activate`) hands that reference to
//!   `activate`, which derives the pointer of the nested code from it.
//! - **machine and fiber.** `ctx.machine` and `ctx.fiber` were made from the `&mut Machine` and
//!   `&mut VmFiber` that `run_native` was given, after the last use of those references, and
//!   `run_native` does not use them until `activate` returns. The context's pointers are thus the
//!   only way to them, and the references that [`parts`] makes from them are unique for as long as
//!   the helper keeps them. A helper makes them once, and makes none again before it is done with
//!   the old ones: everything that makes its own references (`materialise`, `refresh_limit`,
//!   `activate`, `release_old`, and `Machine::release`, which can run a `Drop` hook that runs
//!   native code) is called when the helper holds none that it uses afterwards; `release_old` is
//!   always the last use. [`parts`] gives its references an unbounded lifetime, so the borrow
//!   checker does not check this: it is a convention of the file, kept by reading (every
//!   `parts` is followed by the uses that the comments of the helper justify) and by Miri
//!   (`driver.rs`, Stacked Borrows) for the paths the tests drive.
//! - **code.** The addresses that compiled code passes (`*const EntryDesc`, `*const CallDesc`,
//!   `*const FlushDesc`, `*const Chunk`) are those of boxes that the `NativeCode` being run owns
//!   (`entries`, `_calls`, `_flushes`), or of the chunk it was compiled from (`chunk_ptr` in
//!   `lower.rs`). `run_native` and `rt_call` hold an `Rc<NativeCode>` for the activation, and the
//!   chunk is held by the frame that runs the code, or by the function table for a callee that
//!   was entered through the scalar entry (which has no frame, only a record), so they all
//!   outlive the helper. Such a callee's `NativeCode` is held by its chunk alone (`native.code`):
//!   no activation counts it, and what keeps it is that code is never compiled again while an
//!   activation is live (`Machine::native_enter` returns before it when `native.active > 0`;
//!   `tests/native.rs`, `a_callee_compiled_again_by_a_hook_while_it_runs_keeps_its_own_code`,
//!   crashes without that check). No helper that takes a chunk pops a frame, so the frame cannot go
//!   while the helper reads the chunk.
//! - **records.** The shadow stack of `NativeRec`: `rec_buf` is the start of `recs`, `rec_top` is
//!   in `rec_buf..=rec_buf + recs.len()` with every record below it written by a push, and
//!   `rec_limit` is in the same range (`refresh_limit` computes it from `recs.len()`; a buffer
//!   that grows makes both again). A record's `desc` is the address of a `CallDesc` of code that
//!   is running (the third fact).
//!
//! Tests: `native::driver` (the helpers over real frames of a real machine; the Miri job runs it,
//! and the same tests run natively) and `helpers::tests`; compiled code is tested by `native_diff`
//! and the native tests of `colibri-vm` and `colibri-runtime`.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;

use colibri_check::types::{OPTION_TYPE, VARIANT_NONE, VARIANT_SOME};
use colibri_core::heap::{ClassObj, MapObj};
use colibri_core::ordered::OrderedMap;
use colibri_core::pattern::{lit_matches, range_matches};
use colibri_core::release::Release;
use colibri_core::stack_position;
use colibri_core::value::{ObjFields, Payload, StructFields, Value};

use super::{
    CALL_EXITED, CALL_RERUN, CALL_RETURNED, CALL_RETURNED_SCALAR, CALL_THREW, CallDesc,
    DEOPT_LIMIT, EntryDesc, FlushDesc, Kind, NativeCtx, NativeRec, RETURNED, THROW, activate,
    write_back,
};
use crate::bytecode::{Chunk, Op, Site};
use crate::fiber::is_scalar_value;
use crate::machine::Machine;

/// Runs `f` on the context, turning a Rust panic into `fail` with the panic parked.
///
/// Safe: it takes the context as a reference, which the helper made from the pointer compiled
/// code passed (in its own `unsafe` block, under **ctx**), so the closure's body is not an unsafe
/// context and its operations keep their own blocks and comments. What it and the closure then
/// rely on is the type's: a `NativeCtx` is made only by `NativeCtx::new`, whose pointers stay
/// valid for as long as the context is used (`run_native`; the tests of `driver.rs` and of this
/// file do not use the machine or the fiber meanwhile), and its fields are private to `native`.
fn guarded<R>(c: &mut NativeCtx, fail: R, f: impl FnOnce(&mut NativeCtx) -> R) -> R {
    match catch_unwind(AssertUnwindSafe(|| f(&mut *c))) {
        Ok(status) => {
            sync_regs(c);
            status
        }
        Err(payload) => {
            // Every frame that native code only has a record of is made, so that whoever raises
            // the panic again finds the stack that was there (a trace, the frames a `defer` sees).
            materialise(c);
            sync_regs(c);
            c.panic = Some(payload);
            // Exit 0 leaves every frame as it is.
            c.exit_idx = 0;
            fail
        }
    }
}

/// Makes `c.regs_ptr` the start of the register file as it is now. What a helper did may have
/// grown the file (a frame pushed, a `Drop` hook that ran), which moves it; compiled code that
/// reads a register in memory inline reads the pointer from the context at every access, so it
/// must never find an old one. Every helper that can run frames ends here (`guarded`,
/// `refresh_limit`); the `plain` ones cannot.
#[inline(always)]
fn sync_regs(c: &mut NativeCtx) {
    // SAFETY: **machine and fiber**: `c.fiber` is the fiber of the running `exec`, nothing else
    // uses it while a helper runs, and the reference lasts for this statement. Every caller is a
    // helper (or `refresh_limit`) that holds no reference to the fiber that it uses afterwards.
    c.regs_ptr = unsafe { &mut *c.fiber }.regs.as_mut_ptr();
}

/// Runs `f` on the context with no panic guard, for the helpers that cannot panic: every index
/// they use is checked (a bad one answers 0, a clean exit) and nothing they call can fail but by
/// aborting (an allocation). They are the hot ones: a guard makes a function save every
/// callee-saved register for a landing pad that the helper never reaches. A panic in one would
/// abort the process (it is an `extern "C"` function), never unwind through native frames.
#[inline(always)]
fn plain<R>(c: &mut NativeCtx, f: impl FnOnce(&mut NativeCtx) -> R) -> R {
    f(c)
}

/// `(machine, fiber, base of the top frame)`. The top frame may be one that only has a native
/// record (its base is the record's).
///
/// # Safety
/// **ctx** and **machine and fiber** (module doc): the pointers of `c` are those of the running
/// `exec`, and the caller holds no other reference to the machine or the fiber that it uses after
/// this call. The lifetime `'a` is the caller's to bound: the references must not be used after
/// anything that makes its own (`materialise`, `refresh_limit`, `activate`, `release_old`).
unsafe fn parts<'a>(c: &NativeCtx) -> (&'a mut Machine, &'a mut crate::fiber::VmFiber, usize) {
    // SAFETY: the caller's: the pointers are live and nothing else uses what they point to.
    let (m, f) = unsafe { (&mut *c.machine, &mut *c.fiber) };
    // SAFETY: as above; `f` is the fiber of `c`.
    let base = unsafe { top_base(c, f) };
    (m, f, base)
}

/// The window base of the top frame, real or only recorded.
///
/// # Safety
/// **records** (module doc): `c.rec_buf..c.rec_top` is a range of the buffer, every record in it
/// written by a push; `f` is the fiber of `c`.
#[inline]
unsafe fn top_base(c: &NativeCtx, f: &crate::fiber::VmFiber) -> usize {
    if c.rec_top != c.rec_buf {
        // SAFETY: `rec_top != rec_buf` and both are in the buffer with `rec_buf <= rec_top`
        // (**records**), so `rec_top - 1` is a record in it, written by a push.
        unsafe { (*c.rec_top.sub(1)).base }
    } else {
        f.frames.last().map_or(0, |fr| fr.base as usize)
    }
}

/// [`parts`] for a caller that knows the base: native code holds the window base of the frame it
/// runs in (it is the base of the top frame, real or recorded, whenever native code runs, which
/// debug builds check), and passes it, which saves the lookup of the top frame.
///
/// # Safety
/// As [`parts`], and `base` must be the window base of the top frame (real or recorded). That is
/// checked in debug builds only (`helpers::tests::parts_at_checks_the_base_against_the_top_frame`,
/// and every native test of a debug build): in a release build a wrong `base` is not caught here,
/// and the register accesses that follow are bounds checked (indexing), so it would read the
/// registers of another frame and not memory outside the file.
#[inline(always)]
unsafe fn parts_at<'a>(
    c: &NativeCtx,
    base: u64,
) -> (&'a mut Machine, &'a mut crate::fiber::VmFiber, usize) {
    // SAFETY: the caller's, as for `parts`.
    let (m, f) = unsafe { (&mut *c.machine, &mut *c.fiber) };
    // SAFETY: as above; `f` is the fiber of `c`.
    debug_assert_eq!(base as usize, unsafe { top_base(c, f) });
    (m, f, base as usize)
}

/// Drops the value in `slot` (leaving `Unit`) when that cannot run code: a scalar, or a class
/// object that someone else still holds, so that only its count goes down. `false`, with the slot
/// untouched, for anything else (the caller does the general release).
#[inline(always)]
fn drop_quick(slot: &mut Value) -> bool {
    if let Value::Obj(rc) | Value::SomeObj(rc) = &*slot {
        if Rc::strong_count(rc) == 1 {
            return false;
        }
        let old = std::mem::replace(slot, Value::Unit);
        if let Value::Obj(rc) | Value::SomeObj(rc) = old {
            drop(rc);
        }
        return true;
    }
    if is_scalar_value(slot) {
        // Nothing to release: write the tag alone.
        std::mem::forget(std::mem::replace(slot, Value::Unit));
        return true;
    }
    if release_runs_code(slot) {
        return false;
    }
    *slot = Value::Unit;
    true
}

/// Whether letting go of `v` runs no code (see [`release_runs_code`]).
#[inline(always)]
fn drop_quick_value(v: &Value) -> bool {
    !release_runs_code(v)
}

/// The number of frames that only have a record.
#[inline]
pub(crate) fn pending_records(c: &NativeCtx) -> usize {
    // SAFETY: **records**: both point into (or one past) the same buffer (`recs`), and `rec_top`
    // is not below `rec_buf`.
    unsafe { c.rec_top.offset_from(c.rec_buf) as usize }
}

/// Makes a real `Frame` of every native frame record, oldest first, and empties the shadow
/// stack. Every point that can observe the frames calls it first (see the list in the notes of
/// the native tier): a call into the interpreter's own entry, an exit, a throw, a panic, the
/// statement-end check. Cannot panic: the frame stack grows by `reserve`, allocation never
/// fails here, and every record's function has its chunk in the function table, which does not
/// change while native code runs (`NativeState::new_generation` asserts that; the `expect` in
/// `materialise_records` is only the net for a broken invariant).
#[inline(always)]
pub(crate) fn materialise(c: &mut NativeCtx) {
    if c.rec_top != c.rec_buf {
        materialise_records(c);
    }
}

/// The records of `materialise`, when there are some.
#[inline(never)]
fn materialise_records(c: &mut NativeCtx) {
    let n = pending_records(c);
    if n == 0 {
        return;
    }
    // SAFETY: **machine and fiber**: the only reference made from `c.fiber` here. It lives until
    // the loop ends, and nothing else touches the fiber meanwhile: the loop uses `c` for
    // `rec_buf` and for the shared reference to the machine (another object) below, and
    // `refresh_limit`, which makes its own, comes after the last use of `fiber`.
    let fiber = unsafe { &mut *c.fiber };
    fiber.frames.reserve(n);
    for i in 0..n {
        // SAFETY: **records**: records `0..n` (`n = rec_top - rec_buf`) were written by pushes, and
        // `desc` is the address of a `CallDesc` that the code of that record owns (**code**: the
        // code is running, and nothing replaces it while native code runs).
        let (rec, desc) = unsafe {
            let rec = *c.rec_buf.add(i);
            (rec, &*(rec.desc as *const CallDesc))
        };
        // The callee's chunk is the one the function table holds for the call site's function: a
        // push was made only with a table entry for it (`fast_fill`), and the table does not change
        // while native code runs.
        // SAFETY: **machine and fiber**: shared, for this loop pass only, and a different object
        // from the fiber: `chunk` is cloned out of the table before `fiber` is used again.
        let machine = unsafe { &*c.machine };
        let chunk = machine
            .fns
            .get(desc.f as usize)
            .and_then(|s| s.chunk.get())
            .map(Rc::clone)
            .expect("a native frame record's function has a chunk in the table");
        // The caller stands after its call while the callee runs.
        if let Some(top) = fiber.frames.last_mut() {
            top.pc = desc.pc + 1;
        }
        let start = u32::from(matches!(chunk.code[0].get(), Op::Step { .. }));
        // This frame is made by hand, not by `push_frame`: it is a push site of the list in
        // `Running::set_trusted` (`unchecked.rs`, item 6). `start` is below `verified_len`
        // because `fast_fill` made the table entry that the record's push used only after that
        // test, for this chunk and this start, and the table has not changed since.
        debug_assert!(
            (start as usize) < chunk.verified_len as usize,
            "a frame that cannot be run"
        );
        let caller_base = rec.base - usize::from(desc.base);
        fiber.frames.push(crate::fiber::Frame {
            chunk,
            pc: start,
            base: rec.base as u32,
            ret: (caller_base + usize::from(desc.d)) as u32,
            kind: crate::fiber::FrameKind::Colibri,
            noted: None,
            temps_mark: fiber.temps.len() as u32,
        });
    }
    c.rec_top = c.rec_buf;
    // SAFETY: **ctx**, **machine and fiber**: `fiber` is not used again.
    unsafe { refresh_limit(c) };
}

/// Recomputes what a push may use, from the state of the frames: the room of the record buffer
/// and what the depth limit leaves (a record is a frame in the count), and the length of the
/// register file. Called whenever the real frames or the file changed behind native code's back.
///
/// # Safety
/// **machine and fiber** and **records** (module doc), and the caller uses no reference to the
/// machine or the fiber that it made before this call.
pub(crate) unsafe fn refresh_limit(c: &mut NativeCtx) {
    // SAFETY: the caller's; shared references, ended before `sync_regs`.
    let (machine, fiber) = unsafe { (&*c.machine, &*c.fiber) };
    let n = pending_records(c);
    let visible = (fiber.frames.len() + n).saturating_sub(fiber.hidden);
    let depth_room = machine.max_depth.saturating_sub(visible);
    debug_assert!(
        n <= c.recs.len(),
        "the record top is past the record buffer"
    );
    let buf_room = c.recs.len() - n;
    // SAFETY: `n <= recs.len()` (**records**: `rec_top` is in the buffer, which the assert above
    // checks in debug builds), so `n + depth_room.min(buf_room) <= n + (recs.len() - n) =
    // recs.len()`, and `rec_buf` is the start of `recs`: the result is in the buffer or one past
    // its end.
    c.rec_limit = unsafe { c.rec_buf.add(n + depth_room.min(buf_room)) };
    c.regs_len = fiber.regs.len() as u64;
    sync_regs(c);
}

/// Loads the registers an entry names, tag-checked: 1 when all have the kind the code was
/// compiled for, 0 when one does not (nothing was changed).
pub(crate) unsafe extern "C" fn rt_entry(ctx: *mut NativeCtx, desc: *const EntryDesc) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: **code**: `desc` is an entry descriptor, boxed in the `NativeCode` that is
        // running, which an `Rc` keeps for the activation.
        let desc = unsafe { &*desc };
        // SAFETY: **ctx**, **machine and fiber**: `c` is the context of the running `exec` (it
        // came from `guarded`), and these are the only references made from its pointers.
        let (_, fiber, base) = unsafe { parts(c) };
        for (i, &(reg, kind)) in desc.preload.iter().enumerate() {
            let v = &fiber.regs[base + usize::from(reg)];
            if Kind::of(v) != Some(kind) {
                return 0;
            }
            c.put(i, kind.bits(v));
        }
        1
    })
}

/// Loads register `reg` when it has kind `kind`: 1 and the payload in scratch slot 0, or 0.
pub(crate) unsafe extern "C" fn rt_load(ctx: *mut NativeCtx, reg: u32, kind: u32) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        let Some(kind) = Kind::from_u32(kind) else {
            return 0;
        };
        let v = &fiber.regs[base + reg as usize];
        if Kind::of(v) != Some(kind) {
            return 0;
        }
        c.put(0, kind.bits(v));
        1
    })
}

/// A drop of a register that is in memory: 1 when it held a scalar (it is `()` now), 0 when it
/// did not (nothing changed; a boxed value is the interpreter's to release).
pub(crate) unsafe extern "C" fn rt_drop(ctx: *mut NativeCtx, reg: u32) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        let slot = &mut fiber.regs[base + reg as usize];
        if is_scalar_value(slot) {
            *slot = Value::Unit;
            1
        } else {
            0
        }
    })
}

/// Reads the length of `Value::List` at `reg` into scratch slot 0: 1 on success, 0 on mismatch.
pub(crate) unsafe extern "C" fn rt_list_len(ctx: *mut NativeCtx, reg: u32) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        let Value::List(list) = &fiber.regs[base + reg as usize] else {
            return 0;
        };
        c.put(0, list.len() as i64);
        1
    })
}

/// Reads the byte length of `Value::Str` at `reg` into scratch slot 0: 1 on success, 0 on mismatch.
pub(crate) unsafe extern "C" fn rt_str_len(ctx: *mut NativeCtx, reg: u32) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        let Value::Str(text) = &fiber.regs[base + reg as usize] else {
            return 0;
        };
        c.put(0, text.len() as i64);
        1
    })
}

/// Writes flushed scalar registers from `c.scratch` into `fiber.regs`.
///
/// # Safety
/// `flush` is either null or points to a boxed `FlushDesc` that the running `NativeCode` owns
/// (**code**).
#[inline(always)]
unsafe fn apply_flush(
    c: &NativeCtx,
    fiber: &mut crate::fiber::VmFiber,
    base: usize,
    flush: *const FlushDesc,
) {
    if flush.is_null() {
        return;
    }
    // SAFETY: not null (above), and the caller's: a `FlushDesc` of the running code.
    let desc = unsafe { &*flush };
    for (i, &(reg, kind)) in desc.flush.iter().enumerate() {
        Machine::put_reg(fiber, base + usize::from(reg), kind.value(c.get(i)));
    }
}

/// Concatenates `a_reg..a_reg + n` (`Value::Str` and `Value::Int`) into `d_reg`.
/// Returns `1` on success, `2` if `c.left` cannot pay `bytes_steps(len)`, or `0` untouched on
/// active `memory_limit` or unsupported operand tag.
pub(crate) unsafe extern "C" fn rt_str_concat(
    ctx: *mut NativeCtx,
    d_reg: u32,
    a_reg: u32,
    n: u32,
    flush: *const FlushDesc,
    base: u64,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    plain(unsafe { &mut *ctx }, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, fiber, base) = unsafe { parts_at(c, base) };
        if machine.core.memory_limit().is_some() {
            return 0;
        }
        if base + (a_reg as usize) + (n as usize) > fiber.regs.len()
            || base + d_reg as usize >= fiber.regs.len()
        {
            return 0;
        }
        // SAFETY: `flush` is null or a `FlushDesc` kept alive by `NativeCode`.
        unsafe { apply_flush(c, fiber, base, flush) };
        let mut out = std::mem::take(&mut machine.scratch);
        out.clear();
        for i in 0..n as usize {
            let at = base + a_reg as usize + i;
            match &fiber.regs[at] {
                Value::Str(s) => out.push_str(s),
                Value::Int(x) => crate::unchecked::push_int(&mut out, *x),
                _ => {
                    machine.scratch = out;
                    return 0;
                }
            }
        }
        let steps = i64::try_from(colibri_core::bytes_steps(out.len())).unwrap_or(i64::MAX);
        if c.left.saturating_sub(steps) < 0 {
            machine.scratch = out;
            return 2;
        }
        c.left -= steps;
        let text: Rc<str> = Rc::from(out.as_str());
        machine.scratch = out;
        Machine::put_reg(fiber, base + d_reg as usize, Value::Str(text));
        1
    })
}

/// Concatenates two `Value::Str` registers (`a_reg`, `b_reg`) into `d_reg` (`BinOp::Concat`).
/// Returns `1` on success, `2` if `c.left` cannot pay `bytes_steps(len)`, or `0` untouched on
/// active `memory_limit` or non-`Str` operand.
pub(crate) unsafe extern "C" fn rt_str_concat2(
    ctx: *mut NativeCtx,
    d_reg: u32,
    a_reg: u32,
    b_reg: u32,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, fiber, base) = unsafe { parts(c) };
        if machine.core.memory_limit().is_some() {
            return 0;
        }
        let (Value::Str(a), Value::Str(b)) = (
            &fiber.regs[base + a_reg as usize],
            &fiber.regs[base + b_reg as usize],
        ) else {
            return 0;
        };
        let total_len = a.len().saturating_add(b.len());
        let steps = i64::try_from(colibri_core::bytes_steps(total_len)).unwrap_or(i64::MAX);
        if c.left.saturating_sub(steps) < 0 {
            return 2;
        }
        let mut s = String::with_capacity(total_len);
        s.push_str(a);
        s.push_str(b);
        c.left -= steps;
        Machine::put_reg(fiber, base + d_reg as usize, Value::Str(Rc::from(s)));
        1
    })
}

/// Constructs a `Value::Struct` from `Site::Struct(ty, regs)` at `site` into `d_reg`.
/// Returns `0` untouched when a `memory_limit` is active.
pub(crate) unsafe extern "C" fn rt_new_struct(
    ctx: *mut NativeCtx,
    d_reg: u32,
    site: u32,
    flush: *const FlushDesc,
    chunk: *const Chunk,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, fiber, base) = unsafe { parts(c) };
        if machine.core.memory_limit().is_some() {
            return 0;
        }
        // SAFETY: `flush` is null or a `FlushDesc` kept alive by `NativeCode`.
        unsafe { apply_flush(c, fiber, base, flush) };
        let (ty, fields) = {
            // SAFETY: **code**: `chunk` is the address of the chunk this code was compiled from
            // (`chunk_ptr`), alive for the activation, and this helper pops no frame, so it
            // stays so while the shared reference is used.
            let top = unsafe { &*chunk };
            let Some(Site::Struct(ty, regs)) = top.sites.get(site as usize) else {
                return 0;
            };
            let mut fields = StructFields::with_capacity(regs.len());
            for &r in regs.iter() {
                fields.push(fiber.regs[base + usize::from(r)].dup());
            }
            (*ty, fields)
        };
        Machine::put_reg(fiber, base + d_reg as usize, Value::strukt(ty, fields));
        1
    })
}

/// Constructs a `Value::List` from `Site::Regs(regs)` at `site` into `d_reg`.
/// Returns `0` untouched when a `memory_limit` is active.
pub(crate) unsafe extern "C" fn rt_new_list(
    ctx: *mut NativeCtx,
    d_reg: u32,
    site: u32,
    flush: *const FlushDesc,
    chunk: *const Chunk,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, fiber, base) = unsafe { parts(c) };
        if machine.core.memory_limit().is_some() {
            return 0;
        }
        // SAFETY: `flush` is null or a `FlushDesc` kept alive by `NativeCode`.
        unsafe { apply_flush(c, fiber, base, flush) };
        let items = {
            // SAFETY: **code**: `chunk` is the address of the chunk this code was compiled from
            // (`chunk_ptr`), alive for the activation, and this helper pops no frame, so it
            // stays so while the shared reference is used.
            let top = unsafe { &*chunk };
            let Some(Site::Regs(regs)) = top.sites.get(site as usize) else {
                return 0;
            };
            regs.iter()
                .map(|&r| fiber.regs[base + usize::from(r)].dup())
                .collect::<Vec<_>>()
        };
        Machine::put_reg(fiber, base + d_reg as usize, Value::list(items));
        1
    })
}

/// Constructs a `Value::Tuple` from `Site::Regs(regs)` at `site` into `d_reg`.
/// Returns `0` untouched when a `memory_limit` is active.
pub(crate) unsafe extern "C" fn rt_new_tuple(
    ctx: *mut NativeCtx,
    d_reg: u32,
    site: u32,
    flush: *const FlushDesc,
    chunk: *const Chunk,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, fiber, base) = unsafe { parts(c) };
        if machine.core.memory_limit().is_some() {
            return 0;
        }
        // SAFETY: `flush` is null or a `FlushDesc` kept alive by `NativeCode`.
        unsafe { apply_flush(c, fiber, base, flush) };
        let items = {
            // SAFETY: **code**: `chunk` is the address of the chunk this code was compiled from
            // (`chunk_ptr`), alive for the activation, and this helper pops no frame, so it
            // stays so while the shared reference is used.
            let top = unsafe { &*chunk };
            let Some(Site::Regs(regs)) = top.sites.get(site as usize) else {
                return 0;
            };
            regs.iter()
                .map(|&r| fiber.regs[base + usize::from(r)].dup())
                .collect::<Vec<_>>()
        };
        Machine::put_reg(fiber, base + d_reg as usize, Value::tuple(items));
        1
    })
}

/// Constructs a `Value::Enum` (or `Option::none` / `Value::SomeObj`) from
/// `Site::Variant(ty, variant, regs)` at `site` into `d_reg`.
/// Returns `0` untouched when a `memory_limit` is active.
pub(crate) unsafe extern "C" fn rt_new_variant(
    ctx: *mut NativeCtx,
    d_reg: u32,
    site: u32,
    flush: *const FlushDesc,
    chunk: *const Chunk,
    base: u64,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    plain(unsafe { &mut *ctx }, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, fiber, base) = unsafe { parts_at(c, base) };
        if machine.core.memory_limit().is_some() {
            return 0;
        }
        let value = {
            // SAFETY: **code**: `chunk` is the address of the chunk this code was compiled from
            // (`chunk_ptr`), alive for the activation, and this helper pops no frame, so it
            // stays so while the shared reference is used.
            let top = unsafe { &*chunk };
            let Some(Site::Variant(ty, variant, regs)) = top.sites.get(site as usize) else {
                return 0;
            };
            // Every register the site names is in the window, or nothing is done.
            let window = fiber.regs.len();
            if base + d_reg as usize >= window
                || regs.iter().any(|&r| base + usize::from(r) >= window)
            {
                return 0;
            }
            // SAFETY: `flush` is null or a `FlushDesc` kept alive by `NativeCode`.
            unsafe { apply_flush(c, fiber, base, flush) };
            if regs.is_empty() && *ty == OPTION_TYPE && *variant == VARIANT_NONE {
                machine.core.none()
            } else if let [r] = **regs
                && *ty == OPTION_TYPE
                && *variant == VARIANT_SOME
                && let Value::Obj(o) = &fiber.regs[base + usize::from(r)]
            {
                Value::SomeObj(Rc::clone(o))
            } else if regs.is_empty() {
                machine.core.unit_variant(*ty, *variant)
            } else {
                let mut payload = Payload::with_capacity(regs.len());
                for &r in regs.iter() {
                    payload.push(fiber.regs[base + usize::from(r)].dup());
                }
                Value::variant_exact(*ty, *variant, payload)
            }
        };
        Machine::put_reg(fiber, base + d_reg as usize, value);
        1
    })
}

/// Constructs a `Value::Obj` (`ClassObj`) from `Site::Object(ty, regs)` at `site` into `d_reg`,
/// registering it with the leak tracker if enabled. Returns `0` untouched when a `memory_limit` is
/// active.
pub(crate) unsafe extern "C" fn rt_new_object(
    ctx: *mut NativeCtx,
    d_site: u32,
    pc: u32,
    flush: *const FlushDesc,
    chunk: *const Chunk,
    base: u64,
) -> u32 {
    // SAFETY: the caller's contract is `new_object`'s.
    unsafe { new_object::<false>(ctx, d_site, pc, flush, chunk, base) }
}

/// `NewSomeObj`: `rt_new_object`, with the object put into `d_reg` as `some(obj)`.
pub(crate) unsafe extern "C" fn rt_new_some_obj(
    ctx: *mut NativeCtx,
    d_site: u32,
    pc: u32,
    flush: *const FlushDesc,
    chunk: *const Chunk,
    base: u64,
) -> u32 {
    // SAFETY: the caller's contract is `new_object`'s.
    unsafe { new_object::<true>(ctx, d_site, pc, flush, chunk, base) }
}

#[inline(always)]
unsafe fn new_object<const SOME: bool>(
    ctx: *mut NativeCtx,
    d_site: u32,
    pc: u32,
    flush: *const FlushDesc,
    chunk: *const Chunk,
    base: u64,
) -> u32 {
    // The destination and the site travel in one word: a call has six argument registers.
    let (d_reg, site) = (d_site & 0xffff, d_site >> 16);
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    plain(unsafe { &mut *ctx }, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, fiber, base) = unsafe { parts_at(c, base) };
        if machine.core.memory_limit().is_some() {
            return 0;
        }
        // SAFETY: **code**: `chunk` is the address of the chunk this code was compiled from
        // (`chunk_ptr`), alive for the activation, and this helper pops no frame, so it
        // stays so while the shared reference is used.
        let top = unsafe { &*chunk };
        let Some((Site::Object(ty, regs), take)) = top.sites.get(site as usize).map(Site::untake)
        else {
            return 0;
        };
        // Every register the site names is in the window, or nothing is done.
        let window = fiber.regs.len();
        if base + d_reg as usize >= window || regs.iter().any(|&r| base + usize::from(r) >= window)
        {
            return 0;
        }
        // SAFETY: `flush` is null or a `FlushDesc` kept alive by `NativeCode`.
        unsafe { apply_flush(c, fiber, base, flush) };
        // One or two fields (most classes) fill the inline storage directly, as the interpreter's
        // `NewObject` does.
        // `take` (a register left empty, see `Site::Take`) is `usize::MAX` for none.
        let take = take.unwrap_or(usize::MAX);
        let mut get = |i: usize, r: u16| {
            let slot = &mut fiber.regs[base + usize::from(r)];
            if i == take {
                std::mem::replace(slot, Value::Unit)
            } else {
                slot.dup()
            }
        };
        let obj = match **regs {
            [a] => ClassObj::one(*ty, get(0, a)),
            [a, b] => ClassObj::two(*ty, get(0, a), get(1, b)),
            _ => ClassObj::new_exact(*ty, ObjFields::from_fn(regs.len(), |i| get(i, regs[i]))),
        };
        machine
            .core
            .track_object(&obj, top.spans.get(pc as usize).copied());
        let value = if SOME {
            Value::SomeObj(obj)
        } else {
            Value::Obj(obj)
        };
        Machine::put_reg(fiber, base + d_reg as usize, value);
        1
    })
}

/// Allocates an empty `Value::Map` into `d_reg`. Returns `0` untouched when a `memory_limit` is
/// active.
pub(crate) unsafe extern "C" fn rt_new_map(ctx: *mut NativeCtx, d_reg: u32) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, fiber, base) = unsafe { parts(c) };
        if machine.core.memory_limit().is_some() {
            return 0;
        }
        Machine::put_reg(
            fiber,
            base + d_reg as usize,
            Value::Map(MapObj::new(OrderedMap::new())),
        );
        1
    })
}

/// Compares two `Value::Str` registers (`a_reg`, `b_reg`) according to `cmp_op`
/// (0: Eq, 1: Ne, 2: Lt, 3: Le, 4: Gt, 5: Ge).
/// Returns `0` on non-`Str` (untouched), `1` for `false`, `2` for `true`.
pub(crate) unsafe extern "C" fn rt_str_cmp(
    ctx: *mut NativeCtx,
    a_reg: u32,
    b_reg: u32,
    cmp_op: u32,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        let (Value::Str(a), Value::Str(b)) = (
            &fiber.regs[base + a_reg as usize],
            &fiber.regs[base + b_reg as usize],
        ) else {
            return 0;
        };
        let res = match cmp_op {
            0 => **a == **b,
            1 => **a != **b,
            2 => **a < **b,
            3 => **a <= **b,
            4 => **a > **b,
            5 => **a >= **b,
            _ => return 0,
        };
        if res { 2 } else { 1 }
    })
}

/// Reads an element of `Value::List` at `l_reg` and index `idx`. When `expected_kind != 0`,
/// checks that the element matches that `Kind` and writes its bits to scratch slot 0. When
/// `expected_kind == 0`, duplicates any `Value` directly into `d_reg`. Returns 0 on OOB,
/// negative index, or non-list/tag mismatch without modifying state.
pub(crate) unsafe extern "C" fn rt_list_get_at(
    ctx: *mut NativeCtx,
    l_reg: u32,
    idx: i64,
    d_reg: u32,
    expected_kind: u32,
    base: u64,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    plain(unsafe { &mut *ctx }, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts_at(c, base) };
        let Some(Value::List(list)) = fiber.regs.get(base + l_reg as usize) else {
            return 0;
        };
        if expected_kind != 0 {
            // The element's bits when it is of the kind asked for (`Kind` is 1 unit, 2 int, 3 float,
            // 4 bool), in one match: no second look at the kind.
            let found = list.with(|items| {
                let elem = items.get(usize::try_from(idx).ok()?)?;
                match (expected_kind, elem) {
                    (2, Value::Int(x)) => Some(*x),
                    (3, Value::Float(x)) => Some(x.to_bits() as i64),
                    (4, Value::Bool(b)) => Some(i64::from(*b)),
                    (1, Value::Unit) => Some(0),
                    _ => None,
                }
            });
            let Some(bits) = found else {
                return 0;
            };
            c.put(0, bits);
        } else {
            let Ok(val) = list.get(idx) else {
                return 0;
            };
            if base + d_reg as usize >= fiber.regs.len() {
                return 0;
            }
            Machine::put_reg(fiber, base + d_reg as usize, val);
        }
        1
    })
}

/// Writes scalar `(kind, bits)` into `Value::List` at `l_reg` at index `idx`, releasing any
/// overwritten non-scalar element. Returns 0 on guard/bounds failure without modifying state.
pub(crate) unsafe extern "C" fn rt_list_set_at(
    ctx: *mut NativeCtx,
    l_reg: u32,
    idx: i64,
    kind: u32,
    bits: i64,
    pc: u32,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        let Some(k) = Kind::from_u32(kind) else {
            return 0;
        };
        let Some(Value::List(list)) = fiber.regs.get(base + l_reg as usize) else {
            return 0;
        };
        let list = Rc::clone(list);
        match list.assign(idx, k.value(bits)) {
            Ok(old) => {
                release_old(c, old, pc + 1);
                1
            }
            Err(_) => 0,
        }
    })
}

/// `rt_list_set_at` when the value register `v_reg` is in frame memory (`Slot::MEM`): moves any
/// `Value` out of `v_reg` (leaving `Value::Unit`) into the list and releases any overwritten
/// element on success, or returns 0 untouched.
pub(crate) unsafe extern "C" fn rt_list_set_at_mem(
    ctx: *mut NativeCtx,
    l_reg: u32,
    idx: i64,
    v_reg: u32,
    pc: u32,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        let Some(Value::List(list)) = fiber.regs.get(base + l_reg as usize) else {
            return 0;
        };
        let list = Rc::clone(list);
        let new_val = std::mem::replace(&mut fiber.regs[base + v_reg as usize], Value::Unit);
        match list.assign(idx, new_val) {
            Ok(old) => {
                release_old(c, old, pc + 1);
                1
            }
            Err((_, unplaced)) => {
                fiber.regs[base + v_reg as usize] = unplaced;
                0
            }
        }
    })
}

/// Pushes scalar `(kind, bits)` onto `Value::List` at `l_reg` when unguarded and no memory limit
/// is active. Returns 0 otherwise without modifying state.
pub(crate) unsafe extern "C" fn rt_list_push(
    ctx: *mut NativeCtx,
    l_reg: u32,
    kind: u32,
    bits: i64,
    base: u64,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    plain(unsafe { &mut *ctx }, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, fiber, base) = unsafe { parts_at(c, base) };
        if machine.core.memory_limit().is_some() {
            return 0;
        }
        let v = match kind {
            2 => Value::Int(bits),
            3 => Value::Float(f64::from_bits(bits as u64)),
            4 => Value::Bool(bits & 1 != 0),
            1 => Value::Unit,
            _ => return 0,
        };
        let Some(Value::List(list)) = fiber.regs.get(base + l_reg as usize) else {
            return 0;
        };
        u32::from(list.push_plain(v))
    })
}

/// `rt_list_push` when the value register `v_reg` is in frame memory (`Slot::MEM`).
pub(crate) unsafe extern "C" fn rt_list_push_mem(
    ctx: *mut NativeCtx,
    l_reg: u32,
    v_reg: u32,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, fiber, base) = unsafe { parts(c) };
        if machine.core.memory_limit().is_some() {
            return 0;
        }
        let Value::List(list) = &fiber.regs[base + l_reg as usize] else {
            return 0;
        };
        let list = Rc::clone(list);
        let val = fiber.regs[base + v_reg as usize].dup();
        u32::from(list.push(val).is_ok())
    })
}

/// `Op::ListPushMove` when the value register `v_reg` is in frame memory (`Slot::MEM`): moves
/// the value out of `v_reg` (leaving `Value::Unit`) into the list, or restores `v_reg` and
/// returns 0 on failure.
pub(crate) unsafe extern "C" fn rt_list_push_move_mem(
    ctx: *mut NativeCtx,
    l_reg: u32,
    v_reg: u32,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, fiber, base) = unsafe { parts(c) };
        if machine.core.memory_limit().is_some() {
            return 0;
        }
        let Value::List(list) = &fiber.regs[base + l_reg as usize] else {
            return 0;
        };
        let list = Rc::clone(list);
        let val = std::mem::replace(&mut fiber.regs[base + v_reg as usize], Value::Unit);
        match list.push(val) {
            Ok(()) => 1,
            Err(rejected) => {
                fiber.regs[base + v_reg as usize] = rejected.args;
                0
            }
        }
    })
}

/// Reads field `idx` of `Value::Struct` at `s_reg`.
pub(crate) unsafe extern "C" fn rt_get_field(
    ctx: *mut NativeCtx,
    s_reg: u32,
    idx: u32,
    d_reg: u32,
    expected_kind: u32,
    base: u64,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    plain(unsafe { &mut *ctx }, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts_at(c, base) };
        let Some(Value::Struct(st)) = fiber.regs.get(base + s_reg as usize) else {
            return 0;
        };
        let Some(field) = st.fields.get(idx as usize) else {
            return 0;
        };
        if expected_kind != 0 {
            let Some(k) = Kind::of(field) else {
                return 0;
            };
            if Kind::from_u32(expected_kind) != Some(k) {
                return 0;
            }
            c.put(0, k.bits(field));
        } else {
            let val = field.dup();
            if base + d_reg as usize >= fiber.regs.len() {
                return 0;
            }
            Machine::put_reg(fiber, base + d_reg as usize, val);
        }
        1
    })
}

/// Reads field `idx` of `Value::Obj` at `o_reg`.
pub(crate) unsafe extern "C" fn rt_obj_get(
    ctx: *mut NativeCtx,
    o_reg: u32,
    idx: u32,
    d_reg: u32,
    expected_kind: u32,
    base: u64,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    plain(unsafe { &mut *ctx }, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts_at(c, base) };
        let Some(Value::Obj(obj)) = fiber.regs.get(base + o_reg as usize) else {
            return 0;
        };
        if expected_kind != 0 {
            // A scalar field is read in place: no copy of the value, nothing to drop.
            let want = Kind::from_u32(expected_kind);
            let bits = obj.with_fields(|fields| {
                let field = fields.get(idx as usize)?;
                let k = Kind::of(field)?;
                (want == Some(k)).then(|| k.bits(field))
            });
            let Some(bits) = bits else {
                return 0;
            };
            c.put(0, bits);
            return 1;
        }
        let Some(field) = obj.field(idx as usize) else {
            return 0;
        };
        if base + d_reg as usize >= fiber.regs.len() {
            return 0;
        }
        Machine::put_reg(fiber, base + d_reg as usize, field);
        1
    })
}

/// Reads projection `Site::Path(path)` at `site` from `s_reg` (`Value::Struct` / `Value::Tuple`).
pub(crate) unsafe extern "C" fn rt_get_path(
    ctx: *mut NativeCtx,
    s_reg: u32,
    site: u32,
    d_reg: u32,
    expected_kind: u32,
    chunk: *const Chunk,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        // SAFETY: as in `rt_new_struct`.
        let top = unsafe { &*chunk };
        let Some(Site::Path(path)) = top.sites.get(site as usize) else {
            return 0;
        };
        let root = &fiber.regs[base + s_reg as usize];
        let Some(part) = path
            .iter()
            .try_fold(root, |v, &p| crate::heap::project(v, p))
        else {
            return 0;
        };
        if expected_kind != 0 {
            let Some(k) = Kind::of(part) else {
                return 0;
            };
            if Kind::from_u32(expected_kind) != Some(k) {
                return 0;
            }
            c.put(0, k.bits(part));
        } else {
            let val = part.dup();
            Machine::put_reg(fiber, base + d_reg as usize, val);
        }
        1
    })
}

/// Reads part `idx` of `s_reg` (`Enum`, `SomeObj`, `Tuple`, `Struct`, `Obj`).
pub(crate) unsafe extern "C" fn rt_unpack(
    ctx: *mut NativeCtx,
    s_reg: u32,
    idx: u32,
    d_reg: u32,
    expected_kind: u32,
    base: u64,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    plain(unsafe { &mut *ctx }, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts_at(c, base) };
        let i = idx as usize;
        let Some(src) = fiber.regs.get(base + s_reg as usize) else {
            return 0;
        };
        if expected_kind != 0 {
            // A scalar part is read in place: no copy of the value, nothing to drop.
            let want = Kind::from_u32(expected_kind);
            let scalar = |part: Option<&Value>| {
                let part = part?;
                let k = Kind::of(part)?;
                (want == Some(k)).then(|| k.bits(part))
            };
            let bits = match src {
                Value::Enum(e) => scalar(e.payload.get(i)),
                Value::Tuple(items) => scalar(items.get(i)),
                Value::Struct(st) => scalar(st.fields.get(i)),
                Value::Obj(o) => o.with_fields(|fields| scalar(fields.get(i))),
                _ => None,
            };
            let Some(bits) = bits else {
                return 0;
            };
            c.put(0, bits);
            return 1;
        }
        let part = match src {
            Value::Enum(e) => e.payload.get(i).map(Value::dup),
            Value::SomeObj(o) if i == 0 => Some(Value::Obj(Rc::clone(o))),
            Value::Tuple(items) => items.get(i).map(Value::dup),
            Value::Struct(st) => st.fields.get(i).map(Value::dup),
            Value::Obj(o) => o.field(i),
            _ => None,
        };
        let Some(val) = part else {
            return 0;
        };
        if base + d_reg as usize >= fiber.regs.len() {
            return 0;
        }
        Machine::put_reg(fiber, base + d_reg as usize, val);
        1
    })
}

/// Tests whether `r_reg` (`Value::Enum` or `Value::SomeObj`) has variant `v`.
/// Returns `0` on non-enum (untouched), `1` on mismatch, `2` on match.
pub(crate) unsafe extern "C" fn rt_test_variant(
    ctx: *mut NativeCtx,
    r_reg: u32,
    v: u32,
    base: u64,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    plain(unsafe { &mut *ctx }, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts_at(c, base) };
        let hit = match fiber.regs.get(base + r_reg as usize) {
            Some(Value::Enum(e)) => e.variant == v,
            Some(Value::SomeObj(_)) => v == VARIANT_SOME,
            _ => return 0,
        };
        if hit { 2 } else { 1 }
    })
}

/// Tests whether `r_reg` matches `Site::Lit(lit)` at `site`.
/// Returns `0` on missing site, `1` on mismatch, `2` on match.
pub(crate) unsafe extern "C" fn rt_test_lit(
    ctx: *mut NativeCtx,
    r_reg: u32,
    site: u32,
    chunk: *const Chunk,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        // SAFETY: as in `rt_new_struct`.
        let top = unsafe { &*chunk };
        let Some(Site::Lit(lit)) = top.sites.get(site as usize) else {
            return 0;
        };
        if lit_matches(lit, &fiber.regs[base + r_reg as usize]) {
            2
        } else {
            1
        }
    })
}

/// Tests whether `r_reg` lies in `Site::Range { lo, hi, inclusive }` at `site`.
/// Returns `0` on missing site, `1` on mismatch, `2` on match.
pub(crate) unsafe extern "C" fn rt_test_range(
    ctx: *mut NativeCtx,
    r_reg: u32,
    site: u32,
    chunk: *const Chunk,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        // SAFETY: as in `rt_new_struct`.
        let top = unsafe { &*chunk };
        let Some(Site::Range {
            lo, hi, inclusive, ..
        }) = top.sites.get(site as usize)
        else {
            return 0;
        };
        if range_matches(
            lo.as_ref(),
            hi.as_ref(),
            *inclusive,
            &fiber.regs[base + r_reg as usize],
        ) {
            2
        } else {
            1
        }
    })
}

/// Reads global `g` when initialized (supporting both scalar and memory destinations).
pub(crate) unsafe extern "C" fn rt_get_global(
    ctx: *mut NativeCtx,
    g: u32,
    d_reg: u32,
    expected_kind: u32,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, fiber, base) = unsafe { parts(c) };
        if machine
            .uninit
            .get(g as usize)
            .and_then(|o| o.as_ref())
            .is_some()
        {
            return 0;
        }
        let Some(val) = machine.globals.get(g as usize) else {
            return 0;
        };
        if expected_kind != 0 {
            let Some(k) = Kind::of(val) else {
                return 0;
            };
            if Kind::from_u32(expected_kind) != Some(k) {
                return 0;
            }
            c.put(0, k.bits(val));
        } else {
            Machine::put_reg(fiber, base + d_reg as usize, val.dup());
        }
        1
    })
}

/// Loads constant `k` (e.g. a `Value::Str`) directly into frame memory at `d_reg`.
pub(crate) unsafe extern "C" fn rt_load_k_mem(
    ctx: *mut NativeCtx,
    d_reg: u32,
    k: u32,
    chunk: *const Chunk,
    base: u64,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    plain(unsafe { &mut *ctx }, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts_at(c, base) };
        if base + d_reg as usize >= fiber.regs.len() {
            return 0;
        }
        let val = {
            // SAFETY: as in `rt_new_struct`.
            let top = unsafe { &*chunk };
            let Some(v) = top.consts.get(k as usize) else {
                return 0;
            };
            v.dup()
        };
        Machine::put_reg(fiber, base + d_reg as usize, val);
        1
    })
}

/// `d_reg = s_reg.dup()` for a register in frame memory.
pub(crate) unsafe extern "C" fn rt_copy_mem(
    ctx: *mut NativeCtx,
    d_reg: u32,
    s_reg: u32,
    base: u64,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    plain(unsafe { &mut *ctx }, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts_at(c, base) };
        if base + (s_reg.max(d_reg) as usize) >= fiber.regs.len() {
            return 0;
        }
        let val = fiber.regs[base + s_reg as usize].dup();
        Machine::put_reg(fiber, base + d_reg as usize, val);
        1
    })
}

/// `d_reg = take(s_reg)` for a register in frame memory (leaving `Value::Unit` in `s_reg`).
pub(crate) unsafe extern "C" fn rt_move_mem(
    ctx: *mut NativeCtx,
    d_reg: u32,
    s_reg: u32,
    base: u64,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    plain(unsafe { &mut *ctx }, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts_at(c, base) };
        if base + (s_reg.max(d_reg) as usize) >= fiber.regs.len() {
            return 0;
        }
        let val = std::mem::replace(&mut fiber.regs[base + s_reg as usize], Value::Unit);
        Machine::put_reg(fiber, base + d_reg as usize, val);
        1
    })
}

/// `l_reg = take(s_reg)` for registers in frame memory, releasing any replaced boxed value.
pub(crate) unsafe extern "C" fn rt_store_local_mem(
    ctx: *mut NativeCtx,
    l_reg: u32,
    s_reg: u32,
    pc: u32,
    base: u64,
) -> u32 {
    if l_reg == s_reg {
        return 1;
    }
    // SAFETY: **ctx** (module doc): the context that compiled code passed. Not guarded: nothing
    // before the slow path can panic.
    let c = unsafe { &mut *ctx };
    // SAFETY: **machine and fiber**: the only references made from the context's pointers here;
    // they are not used after the slow path is called, which makes its own.
    let (_, fiber, base) = unsafe { parts_at(c, base) };
    if base + (s_reg.max(l_reg) as usize) >= fiber.regs.len() {
        return 0;
    }
    // The common case: what is overwritten owns nothing that letting it go could run code for.
    // It is dropped in place: no call, and no frame records made.
    let val = std::mem::replace(&mut fiber.regs[base + s_reg as usize], Value::Unit);
    let slot = &mut fiber.regs[base + l_reg as usize];
    if drop_quick(slot) {
        *slot = val;
        return 1;
    }
    fiber.regs[base + s_reg as usize] = val;
    store_local_slow(c, l_reg, s_reg, pc)
}

/// The general `rt_store_local_mem`: the replaced value may run code when it is released.
#[cold]
#[inline(never)]
fn store_local_slow(c: &mut NativeCtx, l_reg: u32, s_reg: u32, pc: u32) -> u32 {
    guarded(c, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        let val = std::mem::replace(&mut fiber.regs[base + s_reg as usize], Value::Unit);
        let old = std::mem::replace(&mut fiber.regs[base + l_reg as usize], val);
        release_old(c, old, pc + 1);
        1
    })
}

/// Drops a `Str`, `Bytes`, or scalar register in frame memory without running `release`.
pub(crate) unsafe extern "C" fn rt_drop_inert(ctx: *mut NativeCtx, reg: u32, base: u64) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    plain(unsafe { &mut *ctx }, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts_at(c, base) };
        let Some(slot) = fiber.regs.get_mut(base + reg as usize) else {
            return 0;
        };
        if matches!(slot, Value::Str(_) | Value::Bytes(_)) || is_scalar_value(slot) {
            *slot = Value::Unit;
            1
        } else {
            0
        }
    })
}

/// Drops a register in frame memory, releasing any boxed value and syncing budget/hooks.
pub(crate) unsafe extern "C" fn rt_drop_release(
    ctx: *mut NativeCtx,
    reg: u32,
    pc: u32,
    base: u64,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed. Not guarded: nothing
    // before the slow path can panic.
    let c = unsafe { &mut *ctx };
    // SAFETY: **machine and fiber**: the only references made from the context's pointers here;
    // they are not used after the slow path is called, which makes its own.
    let (_, fiber, base) = unsafe { parts_at(c, base) };
    let Some(slot) = fiber.regs.get_mut(base + reg as usize) else {
        return 0;
    };
    // The common case: a scalar, a string, a container someone else still holds. It is dropped
    // in place: no call, and no frame records made.
    if drop_quick(slot) {
        return 1;
    }
    drop_release_slow(c, reg, pc)
}

/// The general `rt_drop_release`: the value may run code when it is released.
#[cold]
#[inline(never)]
fn drop_release_slow(c: &mut NativeCtx, reg: u32, pc: u32) -> u32 {
    guarded(c, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        let old = std::mem::replace(&mut fiber.regs[base + reg as usize], Value::Unit);
        release_old(c, old, pc + 1);
        1
    })
}

/// Whether `v` owns nothing that letting it go could run code for: the values that `Release`
/// does not look into. Anything not named here may own something.
fn is_inert(v: &Value) -> bool {
    matches!(
        v,
        Value::Unit
            | Value::Bool(_)
            | Value::Int(_)
            | Value::U64(_)
            | Value::Ptr(_)
            | Value::Float(_)
            | Value::F32(_)
            | Value::Char(_)
            | Value::Str(_)
            | Value::Bytes(_)
            | Value::ByteBuf(_)
            | Value::Fn(..)
            | Value::Weak(_)
            | Value::Range(_)
    )
}

/// Whether letting go of `v` can run user code: only the last reference to a container that owns
/// something other than scalars and strings does (a `Drop` hook, the death of a handle, a host
/// object's free). The same early returns as `Release::release` and `release_last`, except that
/// a value this does not know is taken to run code.
fn release_runs_code(v: &Value) -> bool {
    match v {
        _ if is_inert(v) => false,
        Value::Struct(rc) => Rc::strong_count(rc) == 1 && rc.fields.iter().any(|f| !is_inert(f)),
        Value::Tuple(rc) => Rc::strong_count(rc) == 1 && rc.iter().any(|f| !is_inert(f)),
        Value::Enum(rc) => Rc::strong_count(rc) == 1 && rc.payload.iter().any(|f| !is_inert(f)),
        Value::List(rc) => {
            Rc::strong_count(rc) == 1 && rc.with(|xs| xs.iter().any(|f| !is_inert(f)))
        }
        Value::Map(rc) => {
            Rc::strong_count(rc) == 1
                && rc.with(|m| m.iter().any(|(k, x)| !is_inert(k) || !is_inert(x)))
        }
        Value::Set(rc) => {
            Rc::strong_count(rc) == 1 && rc.with(|m| m.iter().any(|(k, _)| !is_inert(k)))
        }
        Value::Obj(rc) | Value::SomeObj(rc) => Rc::strong_count(rc) == 1,
        Value::Host(rc) => Rc::strong_count(rc) == 1,
        Value::Dyn(rc) => Rc::strong_count(rc) == 1,
        Value::Closure(rc) => Rc::strong_count(rc) == 1,
        Value::Cell(rc) => Rc::strong_count(rc) == 1,
        Value::Iter(rc) => Rc::strong_count(rc) == 1,
        // Not an inert value and not a container this knows: it may own anything.
        _ => true,
    }
}

/// Releases an overwritten/dropped value, keeping `c.left`, `c.hooks_pending`, and `c.stamp` synced.
///
/// A release that can run user code (a `Drop` hook, a host free) first turns every native frame
/// record into a real frame: the hook may observe the stack, a panic it raises is traced from it,
/// and the pc written here must land on the frame that is running, which a record is not.
/// Anything that cannot (a string, a scalar, a container someone else still holds) is just
/// dropped.
fn release_old(c: &mut NativeCtx, old: Value, next_pc: u32) {
    if !release_runs_code(&old) {
        drop(old);
        return;
    }
    materialise(c);
    debug_assert!(
        pending_records(c) == 0,
        "user code is about to run with native frame records pending"
    );
    // SAFETY: as in `rt_entry`; the references are made after `materialise` used the same
    // pointers, and no reference from before it is used again.
    let (machine, fiber, _) = unsafe { parts(c) };
    if let Some(f) = fiber.frames.last_mut() {
        f.pc = next_pc;
    }
    machine.core.budget.left = c.left;
    machine.release(old);
    c.left = machine.core.budget.left;
    c.hooks_pending = u64::from(!machine.core.hook_panics.is_empty());
    c.stamp = machine.fast_stamp();
    // A hook ran: what a push may use (the register file, the depth) may have changed.
    // SAFETY: as above.
    unsafe { refresh_limit(c) };
}

/// `l.<idx> = scalar(kind, bits)` on a local `Value::Struct`, using copy-on-write (`Rc::make_mut`).
/// Exits cleanly (`0`) if `l` is not a struct, `idx` is out of bounds, or a shared struct would
/// clone while a `memory_limit` is active.
pub(crate) unsafe extern "C" fn rt_set_field(
    ctx: *mut NativeCtx,
    l_reg: u32,
    idx: u32,
    kind: u32,
    bits: i64,
    pc: u32,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, fiber, base) = unsafe { parts(c) };
        let Some(k) = Kind::from_u32(kind) else {
            return 0;
        };
        let ok = match &fiber.regs[base + l_reg as usize] {
            Value::Struct(st) => {
                (idx as usize) < st.fields.len()
                    && ((Rc::strong_count(st) == 1 && Rc::weak_count(st) == 0)
                        || machine.core.memory_limit().is_none())
            }
            _ => false,
        };
        if !ok {
            return 0;
        }
        let new_val = k.value(bits);
        let Value::Struct(st) = &mut fiber.regs[base + l_reg as usize] else {
            return 0;
        };
        let old = std::mem::replace(&mut Rc::make_mut(st).fields[idx as usize], new_val);
        release_old(c, old, pc + 1);
        1
    })
}

/// `rt_set_field` when the value register `s_reg` is in frame memory (`Slot::MEM`).
pub(crate) unsafe extern "C" fn rt_set_field_mem(
    ctx: *mut NativeCtx,
    l_reg: u32,
    idx: u32,
    s_reg: u32,
    pc: u32,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, fiber, base) = unsafe { parts(c) };
        let ok = match &fiber.regs[base + l_reg as usize] {
            Value::Struct(st) => {
                (idx as usize) < st.fields.len()
                    && ((Rc::strong_count(st) == 1 && Rc::weak_count(st) == 0)
                        || machine.core.memory_limit().is_none())
            }
            _ => false,
        };
        if !ok {
            return 0;
        }
        let new_val = std::mem::replace(&mut fiber.regs[base + s_reg as usize], Value::Unit);
        let Value::Struct(st) = &mut fiber.regs[base + l_reg as usize] else {
            fiber.regs[base + s_reg as usize] = new_val;
            return 0;
        };
        let old = std::mem::replace(&mut Rc::make_mut(st).fields[idx as usize], new_val);
        release_old(c, old, pc + 1);
        1
    })
}

/// `l.<idx> op= rhs` for `int` struct fields (`op_kind`: 0 = add, 1 = sub, 2 = mul).
/// Returns `0` untouched on type mismatch, OOB, overflow, or shared-clone under `memory_limit`.
pub(crate) unsafe extern "C" fn rt_field_arith_i(
    ctx: *mut NativeCtx,
    l_reg: u32,
    idx: u32,
    op_kind: u32,
    rhs: i64,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, fiber, base) = unsafe { parts(c) };
        let next = match &fiber.regs[base + l_reg as usize] {
            Value::Struct(st) => {
                let Some(Value::Int(x)) = st.fields.get(idx as usize) else {
                    return 0;
                };
                let val = match op_kind {
                    0 => x.checked_add(rhs),
                    1 => x.checked_sub(rhs),
                    2 => x.checked_mul(rhs),
                    _ => None,
                };
                let Some(v) = val else {
                    return 0;
                };
                if (Rc::strong_count(st) > 1 || Rc::weak_count(st) > 0)
                    && machine.core.memory_limit().is_some()
                {
                    return 0;
                }
                v
            }
            _ => return 0,
        };
        let Value::Struct(st) = &mut fiber.regs[base + l_reg as usize] else {
            return 0;
        };
        Rc::make_mut(st).fields[idx as usize] = Value::Int(next);
        1
    })
}

/// `l.<idx> op= rhs` for `float` struct fields (`op_kind`: 0 = add, 1 = sub, 2 = mul, 3 = div).
pub(crate) unsafe extern "C" fn rt_field_arith_f(
    ctx: *mut NativeCtx,
    l_reg: u32,
    idx: u32,
    op_kind: u32,
    rhs_bits: i64,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, fiber, base) = unsafe { parts(c) };
        let rhs = f64::from_bits(rhs_bits as u64);
        let next = match &fiber.regs[base + l_reg as usize] {
            Value::Struct(st) => {
                let Some(Value::Float(x)) = st.fields.get(idx as usize) else {
                    return 0;
                };
                if (Rc::strong_count(st) > 1 || Rc::weak_count(st) > 0)
                    && machine.core.memory_limit().is_some()
                {
                    return 0;
                }
                match op_kind {
                    0 => *x + rhs,
                    1 => *x - rhs,
                    2 => *x * rhs,
                    3 => *x / rhs,
                    _ => return 0,
                }
            }
            _ => return 0,
        };
        let Value::Struct(st) = &mut fiber.regs[base + l_reg as usize] else {
            return 0;
        };
        Rc::make_mut(st).fields[idx as usize] = Value::Float(next);
        1
    })
}

/// Reads field `idx` of `Value::Obj` at `o_reg` (supporting both scalar and memory destinations).
pub(crate) unsafe extern "C" fn rt_place_get_field(
    ctx: *mut NativeCtx,
    o_reg: u32,
    idx: u32,
    d_reg: u32,
    expected_kind: u32,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        let Value::Obj(obj) = &fiber.regs[base + o_reg as usize] else {
            return 0;
        };
        let Some(field) = obj.field(idx as usize) else {
            return 0;
        };
        if expected_kind != 0 {
            let Some(k) = Kind::of(&field) else {
                return 0;
            };
            if Kind::from_u32(expected_kind) != Some(k) {
                return 0;
            }
            c.put(0, k.bits(&field));
        } else {
            Machine::put_reg(fiber, base + d_reg as usize, field);
        }
        1
    })
}

/// Writes scalar `(kind, bits)` into field `idx` of `Value::Obj` at `o_reg`, respecting `is_frozen`
/// and releasing any overwritten non-scalar value.
pub(crate) unsafe extern "C" fn rt_place_set_field(
    ctx: *mut NativeCtx,
    o_reg: u32,
    idx: u32,
    kind: u32,
    bits: i64,
    pc: u32,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        let Some(k) = Kind::from_u32(kind) else {
            return 0;
        };
        let Value::Obj(obj) = &fiber.regs[base + o_reg as usize] else {
            return 0;
        };
        if obj.is_frozen() {
            return 0;
        }
        let obj = Rc::clone(obj);
        let Ok(old) = obj.set_field(idx as usize, k.value(bits)) else {
            return 0;
        };
        release_old(c, old, pc + 2);
        1
    })
}

/// `rt_place_set_field` when the value register `v_reg` is in frame memory (`Slot::MEM`).
pub(crate) unsafe extern "C" fn rt_place_set_field_mem(
    ctx: *mut NativeCtx,
    o_reg: u32,
    idx: u32,
    v_reg: u32,
    pc: u32,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        let Value::Obj(obj) = &fiber.regs[base + o_reg as usize] else {
            return 0;
        };
        if obj.is_frozen() {
            return 0;
        }
        let obj = Rc::clone(obj);
        let new_val = std::mem::replace(&mut fiber.regs[base + v_reg as usize], Value::Unit);
        match obj.set_field(idx as usize, new_val) {
            Ok(old) => {
                release_old(c, old, pc + 2);
                1
            }
            Err(val) => {
                fiber.regs[base + v_reg as usize] = val;
                0
            }
        }
    })
}

/// Shared lookup logic for `rt_map_get_at` and `rt_map_get_at_mem`.
#[inline(always)]
fn map_get_finish(
    c: &mut NativeCtx,
    fiber: &mut crate::fiber::VmFiber,
    base: usize,
    m_reg: u32,
    key: &Value,
    d_reg: u32,
    expected_kind: u32,
) -> u32 {
    let Some(Value::Map(map)) = fiber.regs.get(base + m_reg as usize) else {
        return 0;
    };
    let found = match map.get_plain(key) {
        Some(opt) => opt,
        None => {
            let v = map.get(key);
            if colibri_core::compare::take_gave_up() {
                return 0;
            }
            // A lookup that compared many nodes is charged to the budget, which the
            // interpreter does: it runs the instruction again.
            if colibri_core::compare::take_lookup_nodes() != 0 {
                return 0;
            }
            v
        }
    };
    let Some(val) = found else {
        return 0;
    };
    if expected_kind != 0 {
        let Some(k) = Kind::of(&val) else {
            return 0;
        };
        if Kind::from_u32(expected_kind) != Some(k) {
            return 0;
        }
        c.put(0, k.bits(&val));
    } else {
        if base + d_reg as usize >= fiber.regs.len() {
            return 0;
        }
        Machine::put_reg(fiber, base + d_reg as usize, val);
    }
    1
}

/// Reads `m[k]` when key `k` is in a Cranelift variable (`k_kind`, `k_bits`).
pub(crate) unsafe extern "C" fn rt_map_get_at(
    ctx: *mut NativeCtx,
    m_d: u32,
    k_kind_ek: u32,
    k_bits: i64,
    base: u64,
) -> u32 {
    // Packed, for the six argument registers of a call: `m | d << 16`, `kind | expected << 8`.
    let (m_reg, d_reg) = (m_d & 0xffff, m_d >> 16);
    let (k_kind, expected_kind) = (k_kind_ek & 0xff, k_kind_ek >> 8);
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    plain(unsafe { &mut *ctx }, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts_at(c, base) };
        let Some(kk) = Kind::from_u32(k_kind) else {
            return 0;
        };
        let key = kk.value(k_bits);
        map_get_finish(c, fiber, base, m_reg, &key, d_reg, expected_kind)
    })
}

/// Reads `m[k]` when key `k` is in frame memory (`k_reg`).
pub(crate) unsafe extern "C" fn rt_map_get_at_mem(
    ctx: *mut NativeCtx,
    m_d: u32,
    k_ek: u32,
    base: u64,
) -> u32 {
    // Packed: `m | d << 16`, `k | expected << 16`.
    let (m_reg, d_reg) = (m_d & 0xffff, m_d >> 16);
    let (k_reg, expected_kind) = (k_ek & 0xffff, k_ek >> 16);
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    plain(unsafe { &mut *ctx }, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts_at(c, base) };
        let Some(key) = fiber.regs.get(base + k_reg as usize).map(Value::dup) else {
            return 0;
        };
        map_get_finish(c, fiber, base, m_reg, &key, d_reg, expected_kind)
    })
}

/// Inserts or updates `m[k] = v` for `int` or `str` keys (`insert_plain`).
/// `k_kind == 0` means `k_arg` is a register index in frame memory; otherwise `(k_kind, k_arg)`
/// is a scalar payload. Likewise for `(v_kind, v_arg)`.
/// Exits cleanly (`0`) untouched on guard violation, frozen map, non-plain key, or active `memory_limit`.
pub(crate) unsafe extern "C" fn rt_map_set_at(
    ctx: *mut NativeCtx,
    m_k: u32,
    k_arg: i64,
    v_pc: u32,
    v_arg: i64,
    base: u64,
) -> u32 {
    // Packed, for the six argument registers of a call: `m | key kind << 16`, `value kind | pc << 8`.
    let (m_reg, k_kind) = (m_k & 0xffff, m_k >> 16);
    let (v_kind, pc) = (v_pc & 0xff, v_pc >> 8);
    // SAFETY: **ctx** (module doc): the context that compiled code passed. Not guarded: nothing
    // before the slow path can panic.
    let c = unsafe { &mut *ctx };
    // SAFETY: **machine and fiber**: the only references made from the context's pointers here;
    // they are not used after the slow path is called, which makes its own.
    let (machine, fiber, base) = unsafe { parts_at(c, base) };
    if machine.core.memory_limit().is_some() {
        return 0;
    }
    let window = fiber.regs.len();
    if base + m_reg as usize >= window {
        return 0;
    }
    let key_val = if k_kind != 0 {
        match Kind::from_u32(k_kind) {
            Some(Kind::Int) => Value::Int(k_arg),
            _ => return 0,
        }
    } else {
        match fiber.regs.get(base + k_arg as usize) {
            Some(k @ (Value::Int(_) | Value::Str(_))) => k.dup(),
            _ => return 0,
        }
    };
    // The value is taken out of the frame first, so that the map can be borrowed from it.
    let value = if v_kind != 0 {
        match Kind::from_u32(v_kind) {
            Some(vk) => vk.value(v_arg),
            None => return 0,
        }
    } else {
        let v_idx = base + v_arg as usize;
        if v_idx >= window {
            return 0;
        }
        std::mem::replace(&mut fiber.regs[v_idx], Value::Unit)
    };
    let Value::Map(map) = &fiber.regs[base + m_reg as usize] else {
        if v_kind == 0 {
            fiber.regs[base + v_arg as usize] = value;
        }
        return 0;
    };
    match map.insert_plain(&key_val, value) {
        Ok(None) => 1,
        Ok(Some(old)) => {
            if drop_quick_value(&old) {
                drop(old);
                return 1;
            }
            set_at_release(c, old, pc)
        }
        Err(unplaced) => {
            if v_kind == 0 {
                fiber.regs[base + v_arg as usize] = unplaced;
            }
            0
        }
    }
}

/// The general end of `rt_map_set_at`: the value that was replaced may run code when released.
#[cold]
#[inline(never)]
fn set_at_release(c: &mut NativeCtx, old: Value, pc: u32) -> u32 {
    guarded(c, 0, |c| {
        release_old(c, old, pc + 1);
        1
    })
}

/// Inserts a map-literal entry `k: v` (`insert_plain` for `int` / `str` keys), cloning `v`.
/// Exits cleanly (`0`) untouched on guard violation, non-plain key, or active `memory_limit`.
pub(crate) unsafe extern "C" fn rt_map_insert(
    ctx: *mut NativeCtx,
    m_reg: u32,
    k_kind: u32,
    k_arg: i64,
    v_kind: u32,
    v_arg: i64,
    pc: u32,
) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, fiber, base) = unsafe { parts(c) };
        if machine.core.memory_limit().is_some() {
            return 0;
        }
        let Some(Value::Map(map)) = fiber.regs.get(base + m_reg as usize) else {
            return 0;
        };
        let map = Rc::clone(map);
        let key_val = if k_kind != 0 {
            let Some(kk) = Kind::from_u32(k_kind) else {
                return 0;
            };
            kk.value(k_arg)
        } else {
            let k_slot = &fiber.regs[base + k_arg as usize];
            if !matches!(k_slot, Value::Int(_) | Value::Str(_)) {
                return 0;
            }
            k_slot.dup()
        };
        if !matches!(key_val, Value::Int(_) | Value::Str(_)) {
            return 0;
        }
        let val = if v_kind != 0 {
            let Some(vk) = Kind::from_u32(v_kind) else {
                return 0;
            };
            vk.value(v_arg)
        } else {
            fiber.regs[base + v_arg as usize].dup()
        };
        let Ok(old) = map.insert_plain(&key_val, val) else {
            return 0;
        };
        if let Some(old) = old {
            release_old(c, old, pc + 1);
        }
        1
    })
}

/// Notes the element buffer of `list` (the value of register `reg`, a `Value::List`) in the context
/// as the one `ForListNext` may read inline, when the list is held: some hold on its guard (an
/// iteration, a place, a freeze) refuses every change of its length or its buffer until that hold
/// is released, and a release through native code (`rt_unhold`) clears the note. Does nothing
/// without a layout that was probed (nothing reads the note then).
/// Does nothing either when `v` is not a list.
fn note_held(c: &mut NativeCtx, v: &Value) {
    let Value::List(list) = v else {
        return;
    };
    if !c.layout_ok || !list.is_held() {
        return;
    }
    let (ptr, len) = list.buffer();
    // SAFETY: `v` is a `List` (matched above), whose payload is the 8 initialised bytes of its
    // `Rc`'s pointer at `WORD` (the layout contract, probed: `c.layout_ok`).
    c.held_word = unsafe { colibri_core::value::layout::word(v) };
    c.held_ptr = ptr;
    c.held_len = len as u64;
}

/// Pushes an iteration guard token for the collection in `reg`, and, for a list, notes its buffer
/// for `ForListNext` (see [`note_held`]).
pub(crate) unsafe extern "C" fn rt_hold_iter(ctx: *mut NativeCtx, reg: u32) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        let token = match &fiber.regs[base + reg as usize] {
            Value::List(l) => l.iter_hold(),
            Value::Map(m) => m.iter_hold(),
            Value::Set(s) => s.iter_hold(),
            _ => return 0,
        };
        fiber.holds.push(token);
        // A list's buffer is noted (the hold was pushed above); another collection is not.
        note_held(c, &fiber.regs[base + reg as usize]);
        1
    })
}

/// Pops the newest guard token from `fiber.holds`, and forgets the buffer noted for `ForListNext`:
/// the hold that made it true may be the one that ended.
pub(crate) unsafe extern "C" fn rt_unhold(ctx: *mut NativeCtx) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // The note goes first: the token's drop below is what lets the list change.
        c.held_word = 0;
        // SAFETY: as in `rt_entry`.
        let (_, fiber, _) = unsafe { parts(c) };
        u32::from(fiber.holds.pop().is_some())
    })
}

/// Advances `for x in list` at `a_reg` and index `idx`.
/// Returns:
/// - `0`: deopt (not a list, or `expected_kind` mismatch)
/// - `1`: end of list (nothing mutated, no budget charged)
/// - `2`: item produced (into `scratch[0]` if `expected_kind != 0`, else `d_reg`)
/// - `3`: item exists but `budget <= 0` (nothing mutated; exit to interpreter at `pc`)
pub(crate) unsafe extern "C" fn rt_for_list_next(
    ctx: *mut NativeCtx,
    a_reg: u32,
    idx: i64,
    d_ek: u32,
    budget: i64,
    base: u64,
) -> u32 {
    // The destination and the expected kind travel in one word: a call has six argument registers.
    let (d_reg, expected_kind) = (d_ek & 0xffff, d_ek >> 16);
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    plain(unsafe { &mut *ctx }, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts_at(c, base) };
        let Some(v @ Value::List(list)) = fiber.regs.get(base + a_reg as usize) else {
            return 0;
        };
        // The list is held (a loop is running over it): what inline code reads of it is noted,
        // when it is not already (the loop was entered in the middle, or an inner loop's hold
        // replaced the note).
        // SAFETY: `v` is a `List` (matched above): the word at `WORD` is its `Rc`'s pointer, which
        // the probe confirmed (`c.layout_ok`, tested first).
        if c.layout_ok && c.held_word != unsafe { colibri_core::value::layout::word(v) } {
            note_held(c, v);
        }
        let Some(item) = usize::try_from(idx).ok().and_then(|u| list.at(u)) else {
            return 1;
        };
        if budget <= 0 {
            drop(item);
            return 3;
        }
        if expected_kind != 0 {
            let Some(k) = Kind::of(&item) else {
                drop(item);
                return 0;
            };
            if Kind::from_u32(expected_kind) != Some(k) {
                drop(item);
                return 0;
            }
            c.put(0, k.bits(&item));
        } else {
            if base + d_reg as usize >= fiber.regs.len() {
                drop(item);
                return 0;
            }
            Machine::put_reg(fiber, base + d_reg as usize, item);
        }
        2
    })
}

/// The statement-end check: folds the panics of `Drop` hooks. 0 when there were none or they
/// folded to nothing, `THROW` when the statement fails (the failure is in the context).
pub(crate) unsafe extern "C" fn rt_check_hooks(ctx: *mut NativeCtx) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, THROW, |c| {
        // SAFETY: **machine and fiber**; the reference ends with this condition, before
        // `materialise` makes its own.
        if unsafe { &*c.machine }.core.hook_panics.is_empty() {
            return 0;
        }
        c.hooks_pending = 0;
        // A failure made here is raised with the stack in place.
        materialise(c);
        // SAFETY: as in `rt_entry`.
        let (machine, _, _) = unsafe { parts(c) };
        // What the folding does may read or charge the machine's counter.
        machine.core.budget.left = c.left;
        let folded = machine.fold_hook_panics(Ok(Value::Unit));
        c.left = machine.core.budget.left;
        c.stamp = machine.fast_stamp();
        match folded {
            Ok(_) => 0,
            Err(ctl) => {
                c.pending = Some(ctl);
                THROW
            }
        }
    })
}

/// A call of the function `desc.f`, from native code, when it is a call that native code can
/// make: the arguments are written to the frame, the callee's frame is pushed (as `push_call`
/// does, with the same charge) and its native code runs. `CALL_RERUN`: nothing was done but the
/// write of the arguments, and the interpreter makes the call (the callee is not compiled, the
/// budget or the depth or the native stack is at its end).
pub(crate) unsafe extern "C" fn rt_call(ctx: *mut NativeCtx, desc: *const CallDesc) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, CALL_THREW, |c| {
        // SAFETY: **code**: `desc` is a `CallDesc` that the running `NativeCode` owns (`_calls`),
        // so it outlives the helper, including the nested `activate` below.
        let desc = unsafe { &*desc };
        // The callee's frame goes on top of the real ones: the recorded ones are made first.
        materialise(c);
        // SAFETY: **ctx**, **machine and fiber**: made after `materialise`, whose references are
        // gone. Not used after `activate`; the code below makes them again.
        let (machine, fiber, base) = unsafe { parts(c) };
        for (i, &(reg, kind)) in desc.flush.iter().enumerate() {
            Machine::put_reg(fiber, base + usize::from(reg), kind.value(c.get(i)));
        }
        let Some(callee) = machine
            .fns
            .get(desc.f as usize)
            .and_then(|s| s.chunk.get())
            .map(Rc::clone)
        else {
            return CALL_RERUN;
        };
        let code = callee.native.code.borrow().clone();
        let Some(code) = code else {
            super::want_for_native_caller(&callee);
            return CALL_RERUN;
        };
        let (mut steps, mut start) = (1i64, 0u32);
        if let Op::Step { n } = callee.code[0].get() {
            steps += i64::from(n);
            start = 1;
        }
        let Some(entry) = code.entry_at(start) else {
            return CALL_RERUN;
        };
        if start >= callee.verified_len
            || machine.debug.is_some()
            || machine.rc.is_some()
            || fiber.visible_depth() >= machine.max_depth
            || stack_position().abs_diff(fiber.stack_base) > machine.native_stack_budget / 2
        {
            return CALL_RERUN;
        }
        // Native code stored its counter in the context before the call.
        let left = c.left;
        if left - steps < 0 {
            return CALL_RERUN;
        }
        c.left = left - steps;
        // The caller's frame stands after the call while the callee runs, as in the interpreter.
        if let Some(top) = fiber.frames.last_mut() {
            top.pc = desc.pc + 1;
        }
        Machine::push_frame(
            fiber,
            callee,
            base + usize::from(desc.base),
            base + usize::from(desc.d),
            start,
        );
        // SAFETY: **machine and fiber**: `machine` and `fiber` are not used again before the next
        // `parts` (the loop of flushes and the push are their last use).
        unsafe { refresh_limit(c) };
        let status = activate(c, &code, entry);
        // The callee's frame is gone (or left for the interpreter): what a push may use changed,
        // and so may the register file.
        // SAFETY: as above; `activate` made and ended its own references.
        unsafe { refresh_limit(c) };
        match status {
            RETURNED => {
                if desc.ret_kind != 0 {
                    // SAFETY: **machine and fiber**: made again after `activate`; the old ones are
                    // not used. The callee popped its frame, so the caller's is on top again.
                    let (_, fiber, caller_base) = unsafe { parts(c) };
                    let v = &fiber.regs[caller_base + usize::from(desc.d)];
                    if let Some(k) = Kind::from_u32(u32::from(desc.ret_kind))
                        && Kind::of(v) == Some(k)
                    {
                        c.put(0, k.bits(v));
                        return CALL_RETURNED_SCALAR;
                    }
                }
                CALL_RETURNED
            }
            THROW => CALL_THREW,
            _ => CALL_EXITED,
        }
    })
}

/// What `rt_push` returns when it failed with a panic (parked in the context): no function has
/// this address.
pub(crate) const PUSH_PANICKED: usize = 1;

/// A call of the function `desc.f` through its scalar entry: when the table has an entry for it
/// whose signature is the one the call expects, and the depth and the budget allow the call,
/// charges it as `push_call` does, pushes a native frame record for the callee (the caller's pc
/// is made when the records become frames: `materialise`) and returns the address of the entry.
/// (The native stack was tested by the caller.) The arguments travel in registers: nothing of
/// them is written to the frame, and a callee that leaves writes its own parameters back.
/// Returns 0 when nothing was done (the call is then made through `rt_call` or by the
/// interpreter), `PUSH_PANICKED` when a helper panicked.
///
/// Compiled code makes the same push inline when the call site's cached entry is current and
/// the record, the window and the budget have room; this is what it does otherwise (and what
/// the Rust-side driver of the Miri job uses). Nothing on the fast path here can panic: the
/// table is read with `get`, the record buffer is written only when it has room, and the
/// arithmetic cannot overflow (the budget is tested before it is charged). So it is not wrapped
/// in `catch_unwind`, which would make it save every register.
pub(crate) unsafe extern "C" fn rt_push(ctx: *mut NativeCtx, desc: *const CallDesc) -> usize {
    // SAFETY: **ctx**: no `guarded` here (nothing in the fast path can panic), so the reference
    // is made directly; `desc` is a `CallDesc` of the running code (**code**), shared, with its
    // cache a `Cell`.
    let (c, desc) = unsafe { (&mut *ctx, &*desc) };
    let slot = desc.cache.get();
    if slot.stamp != c.stamp || c.rec_top >= c.rec_limit {
        return push_slow(c, desc);
    }
    // SAFETY: **records** for `top_base`; `&*c.fiber` is a shared reference for this expression
    // only (**machine and fiber**), and no other reference to the fiber is live in this helper.
    let new_base = unsafe { top_base(c, &*c.fiber) } + usize::from(desc.base);
    // Room for the callee's window: otherwise the slow path makes it.
    if (c.regs_len as usize) < new_base + slot.nregs as usize {
        return push_slow(c, desc);
    }
    // Native code stored its counter in the context before the call.
    let left = c.left;
    if left - slot.steps < 0 {
        return 0;
    }
    c.left = left - slot.steps;
    debug_assert!(
        c.rec_top < c.rec_limit && c.rec_limit <= c.rec_buf.wrapping_add(c.recs.len()),
        "a record is pushed without room"
    );
    // SAFETY: `rec_top < rec_limit` (tested above, and nothing since changed either) and
    // `rec_limit <= rec_buf + recs.len()` (**records**, `refresh_limit`), so the record at
    // `rec_top` is in the buffer, and the pointer one past it is still in range.
    unsafe {
        c.rec_top.write(NativeRec {
            desc: std::ptr::from_ref(desc) as usize,
            base: new_base,
        });
        c.rec_top = c.rec_top.add(1);
    }
    c.fast_calls += 1;
    slot.func
}

/// `rt_push` when the table has no current entry for the function, or the record buffer or the
/// register file must grow: fills the entry and grows what is needed, then makes the call as
/// `rt_push` does. Guarded (it allocates).
#[cold]
#[inline(never)]
fn push_slow(c: &mut NativeCtx, desc: &CallDesc) -> usize {
    guarded(c, PUSH_PANICKED, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, fiber, base) = unsafe { parts(c) };
        let f = desc.f as usize;
        let stamp = machine.fast_stamp();
        let slot = match machine.native.fast.get(f) {
            Some(s) if s.stamp == stamp => *s,
            _ => match machine.fast_fill(f) {
                Some(s) => s,
                None => return 0,
            },
        };
        if slot.sig != desc.sig {
            return 0;
        }
        // The context may predate a change of the table: it only gets to use what it was
        // stamped with.
        if stamp == c.stamp {
            desc.cache.set(slot);
        }
        let n = pending_records(c);
        if (fiber.frames.len() + n).saturating_sub(fiber.hidden) >= machine.max_depth {
            return 0;
        }
        let left = c.left;
        if left - slot.steps < 0 {
            return 0;
        }
        let new_base = base + usize::from(desc.base);
        // The record buffer is full: it moves (pointers into it are made again).
        if n == c.recs.len() {
            let len = c.recs.len();
            colibri_core::mem::unaccounted(|| c.recs.resize(len * 2, NativeRec::default()));
            c.rec_buf = c.recs.as_mut_ptr();
            // SAFETY: `n == len` of the old buffer, and the new one is twice as long (`resize`),
            // so `n` is below its length; `rec_buf` is its start.
            c.rec_top = unsafe { c.rec_buf.add(n) };
        }
        let need = new_base + slot.nregs as usize;
        if fiber.regs.len() < need {
            fiber.regs.resize(need, Value::Unit);
        }
        c.left = left - slot.steps;
        // SAFETY: `n < recs.len()` (the buffer was doubled when `n == len`, and `n <= len`
        // always), so the record at `rec_top = rec_buf + n` is in the buffer. `refresh_limit`:
        // **machine and fiber**; the last use of `machine` and `fiber` is above.
        unsafe {
            c.rec_top.write(NativeRec {
                desc: std::ptr::from_ref(desc) as usize,
                base: new_base,
            });
            c.rec_top = c.rec_top.add(1);
            refresh_limit(c);
        }
        c.fast_calls += 1;
        slot.func
    })
}

/// `Return` from a frame that was entered through the scalar entry: drops its record, or, when
/// the frame has been made (something looked at the frames meanwhile), pops it. The result is in
/// the first scratch slot, where the caller reads it; nothing is written to the register file.
/// Compiled code drops the record itself when there is one. Nothing on this path can panic (a
/// frame is there, and dropping its chunk's `Rc` only counts), except the debug check of the
/// window, so only a build with assertions guards it.
pub(crate) unsafe extern "C" fn rt_pop_fast(ctx: *mut NativeCtx) -> u32 {
    // SAFETY: **ctx**, as in `rt_push`: not guarded, so the reference is made directly.
    let c = unsafe { &mut *ctx };
    if c.rec_top != c.rec_buf {
        // SAFETY: `rec_top != rec_buf` with `rec_buf <= rec_top` in the buffer (**records**): at
        // least one record is there, and `rec_top - 1` is in the buffer.
        c.rec_top = unsafe { c.rec_top.sub(1) };
        return RETURNED;
    }
    #[cfg(debug_assertions)]
    {
        guarded(c, THROW, |c| {
            // SAFETY: as in `rt_entry`.
            let (_, fiber, base) = unsafe { parts(c) };
            if let Some(top) = fiber.frames.last() {
                Machine::check_window(fiber, base, &top.chunk);
            }
            let frame = fiber.frames.pop().expect("a frame to pop");
            debug_assert!(!frame.chunk.hidden, "a hidden chunk has no scalar entry");
            debug_assert!(
                fiber.temps.len() == frame.temps_mark as usize,
                "held temporaries outlive their frame"
            );
            // SAFETY: **machine and fiber**: `fiber` is not used past this.
            unsafe { refresh_limit(c) };
            RETURNED
        })
    }
    #[cfg(not(debug_assertions))]
    {
        // SAFETY: **machine and fiber**: the only reference to the fiber, used for the next
        // statement only (the pop).
        let fiber = unsafe { &mut *c.fiber };
        // A frame that was made from a record is there; the frame owns nothing but its chunk.
        let _ = fiber.frames.pop();
        // SAFETY: as above: `fiber` is not used past the pop.
        unsafe { refresh_limit(c) };
        RETURNED
    }
}

/// A callee that was entered through its scalar entry left (`EXIT` or `THROW`): writes its
/// registers into its frame, which the exit it left through describes, and sets its pc. Called
/// by its caller, in native code, before the caller writes its own registers out.
pub(crate) unsafe extern "C" fn rt_settle(ctx: *mut NativeCtx) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, THROW, |c| {
        // A panic leaves every frame as it is (made already: `guarded`).
        if c.panic.is_some() {
            return 0;
        }
        // The callee that left, and the ones below it that were only records, are frames now.
        materialise(c);
        // SAFETY: as in `rt_entry`.
        let (machine, fiber, _) = unsafe { parts(c) };
        let idx = if c.exit_after_call != 0 {
            c.cursor.wrapping_sub(1)
        } else {
            fiber.frames.len().wrapping_sub(1)
        };
        let Some(code) = fiber
            .frames
            .get(idx)
            .and_then(|f| f.chunk.native.code.borrow().clone())
        else {
            return 0;
        };
        let Some(info) = code.fast.as_ref() else {
            return 0;
        };
        write_back(c, machine, fiber, &code, idx, &info.deopts);
        if info.deopts.get() > DEOPT_LIMIT {
            // No more calls through this entry: the table forgets it, and what is still
            // running (it is unwinding) is given the new stamp.
            machine.fast_stale();
            c.stamp = machine.fast_stamp();
        }
        0
    })
}

/// Flushes dirty scalar parameter `r0` into `fiber.regs[base + 0]` before returning from a
/// `mut self` method or mutable first-parameter function (`Mutex.with` / `mut self` callers read
/// `fiber.regs[callee_base + 0]`).
pub(crate) unsafe extern "C" fn rt_flush_r0(ctx: *mut NativeCtx, kind: u32, bits: i64) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        let Some(k) = Kind::from_u32(kind) else {
            return 0;
        };
        Machine::put_reg(fiber, base, k.value(bits));
        1
    })
}

/// `Return` of a value that native code holds: pops the frame, delivering it.
pub(crate) unsafe extern "C" fn rt_return(ctx: *mut NativeCtx, kind: u32, bits: i64) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, THROW, |c| {
        let v = Kind::from_u32(kind).map_or(Value::Unit, |k| k.value(bits));
        pop(c, v)
    })
}

/// `Return` or `ReturnCopy` of a register that is in memory.
pub(crate) unsafe extern "C" fn rt_return_mem(ctx: *mut NativeCtx, reg: u32, copy: u32) -> u32 {
    // SAFETY: **ctx** (module doc): the context that compiled code passed.
    guarded(unsafe { &mut *ctx }, THROW, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        let slot = &mut fiber.regs[base + reg as usize];
        let v = if copy != 0 {
            slot.dup()
        } else {
            std::mem::replace(slot, Value::Unit)
        };
        pop(c, v)
    })
}

fn pop(c: &mut NativeCtx, v: Value) -> u32 {
    // A frame that is popped with its result is a real one.
    materialise(c);
    // SAFETY: as in `rt_entry`.
    let (machine, fiber, base) = unsafe { parts(c) };
    // The interpreter's own debug check, which a native return would otherwise skip.
    if let Some(top) = fiber.frames.last() {
        Machine::check_window(fiber, base, &top.chunk);
    }
    if let Some(v) = machine.pop_frame(fiber, v) {
        c.entry_value = Some(v);
    }
    RETURNED
}

/// A call of a helper from a test (here and in `driver.rs`): `call!(rt_x(&raw mut ctx, ..))`.
///
/// The one `unsafe` block of these calls, with its justification: in every use the first argument
/// is the pointer to a `NativeCtx` that the test made with `NativeCtx::new` (or that `run_native`
/// handed to the fake native code of `driver.rs`) over a machine and a fiber that are locals of
/// the test and are not used while the context is live (**ctx**, **machine and fiber**); the
/// descriptors (`flush`, `desc`) are null or locals that outlive the call, and a chunk pointer is
/// `Rc::as_ptr` of a chunk the test holds (**code**).
#[cfg(test)]
macro_rules! call {
    ($call:expr) => {
        // SAFETY: as the macro's documentation says; each use is a test of the helper under it.
        unsafe { $call }
    };
}
#[cfg(test)]
pub(crate) use call;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytecode::Chunk;
    use crate::fiber::{Frame, FrameKind, VmFiber};
    use colibri_check::hir::{Block, Body};
    use colibri_check::types::Ty;
    use colibri_core::ctl::PanicInfo;
    use colibri_syntax::{FileId, Span};

    fn dummy_chunk_with_sites(sites: Box<[Site]>) -> Rc<Chunk> {
        let span = Span::new(FileId(0), 0, 0);
        let body = Rc::new(Body {
            name: "test".to_string(),
            span,
            param_count: 0,
            locals: Vec::new(),
            block: Block {
                locals: Vec::new(),
                stmts: Vec::new(),
                tail: None,
                ty: Ty::Unit,
                span,
            },
            ret: Ty::Unit,
            mutates_self: false,
            captures: Vec::new(),
        });
        Rc::new(Chunk {
            fn_id: None,
            body,
            code: Box::new([]),
            spans: Box::new([]),
            consts: Box::new([]),
            sites,
            unwind: Box::new([]),
            defers: Box::new([]),
            nregs: 0,
            nparams: 0,
            hidden: false,
            debug: None,
            leaf: None,
            verified_len: 0,
            native: Box::default(),
        })
    }

    fn dummy_chunk() -> Rc<Chunk> {
        dummy_chunk_with_sites(Box::new([]))
    }

    #[test]
    fn native_ctx_budget_syncs_across_helpers() {
        let mut machine = Machine::new(Box::new(std::io::sink()), 64);
        machine.core.budget.left = 100;
        let mut fiber = VmFiber::new();
        fiber.frames.push(Frame {
            chunk: dummy_chunk(),
            pc: 0,
            base: 0,
            ret: 0,
            kind: FrameKind::NativeEntry,
            noted: None,
            temps_mark: 0,
        });

        let mut ctx = NativeCtx::new(&mut machine, &mut fiber);
        assert_eq!(ctx.left, 100);

        // Simulate native code spending budget and calling `rt_check_hooks` with a pending panic.
        ctx.left = 77;
        // SAFETY: `ctx.machine` points to `machine`; `ctx` is not borrowed elsewhere here.
        unsafe {
            (*ctx.machine).core.hook_panics.push(PanicInfo {
                message: "hook".to_string(),
                span: Span::new(FileId(0), 0, 0),
                stack: Vec::new(),
                notes: Vec::new(),
                budget: false,
                memory: None,
                debug_serial: 0,
            });
        }
        let st = call!(rt_check_hooks(&raw mut ctx));
        assert_eq!(st, THROW);
        assert_eq!(ctx.left, 77);

        ctx.left = 42;
        let st = call!(rt_return(&raw mut ctx, Kind::Int as u32, 99));
        assert_eq!(st, RETURNED);
        assert_eq!(ctx.entry_value, Some(Value::Int(99)));
        assert_eq!(ctx.left, 42);
    }

    /// A machine with a four-register window and one native-entry frame at base 0.
    fn small_machine() -> (Machine, VmFiber) {
        let machine = Machine::new(Box::new(std::io::sink()), 64);
        let mut fiber = VmFiber::new();
        fiber.regs = vec![Value::Int(1), Value::str("a"), Value::Unit, Value::Unit];
        fiber.frames.push(Frame {
            chunk: dummy_chunk(),
            pc: 0,
            base: 0,
            ret: 0,
            kind: FrameKind::NativeEntry,
            noted: None,
            temps_mark: 0,
        });
        (machine, fiber)
    }

    /// The hot helpers run without a panic guard (a panic in one aborts), so each answers 0 (a
    /// clean exit to the interpreter) for a register outside the window and leaves everything alone.
    #[test]
    fn hot_helpers_answer_zero_for_registers_outside_the_window() {
        let (mut machine, mut fiber) = small_machine();
        let mut ctx = NativeCtx::new(&mut machine, &mut fiber);
        let c = &raw mut ctx;
        // SAFETY: `ctx` is the running context of the test and nothing else uses it.
        unsafe {
            assert_eq!(rt_copy_mem(c, 0, 9, 0), 0);
            assert_eq!(rt_copy_mem(c, 9, 0, 0), 0);
            assert_eq!(rt_move_mem(c, 0, 9, 0), 0);
            assert_eq!(rt_move_mem(c, 9, 0, 0), 0);
            assert_eq!(rt_store_local_mem(c, 0, 9, 0, 0), 0);
            assert_eq!(rt_store_local_mem(c, 9, 0, 0, 0), 0);
            assert_eq!(rt_drop_inert(c, 9, 0), 0);
            assert_eq!(rt_obj_get(c, 9, 0, 0, 0, 0), 0);
            assert_eq!(rt_list_get_at(c, 9, 0, 0, 0, 0), 0);
        }
        assert_eq!(fiber.regs[0], Value::Int(1));
        assert_eq!(fiber.regs[1], Value::str("a"));
        assert_eq!(fiber.regs.len(), 4);
    }

    /// A base that is not the top frame's would make a helper read another frame's registers:
    /// debug builds catch it in `parts_at`.
    #[cfg(debug_assertions)]
    #[test]
    fn parts_at_checks_the_base_against_the_top_frame() {
        let (mut machine, mut fiber) = small_machine();
        let ctx = NativeCtx::new(&mut machine, &mut fiber);
        // SAFETY: `ctx` is the running context of the test and nothing else uses it.
        unsafe {
            let (_, _, b) = parts_at(&ctx, 0);
            assert_eq!(b, 0);
            let wrong = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = parts_at(&ctx, 2);
            }));
            assert!(wrong.is_err(), "a wrong base went unnoticed");
        }
    }

    #[test]
    fn collection_and_global_helpers_respect_guards_limits_and_tags() {
        let mut machine = Machine::new(Box::new(std::io::sink()), 64);
        machine.globals = vec![Value::Int(123), Value::str("hi")];
        machine.uninit = vec![Some(Rc::from("uninit_g")), None];

        let list = colibri_core::value::ListObj::new(vec![Value::Int(10), Value::str("s")]);
        let mut fiber = VmFiber::new();
        fiber.regs = vec![
            Value::List(Rc::clone(&list)),
            Value::Unit,
            Value::str("pushed"),
            Value::str("replaced"),
        ];
        fiber.frames.push(Frame {
            chunk: dummy_chunk(),
            pc: 0,
            base: 0,
            ret: 0,
            kind: FrameKind::NativeEntry,
            noted: None,
            temps_mark: 0,
        });

        {
            let mut ctx = NativeCtx::new(&mut machine, &mut fiber);
            // The registers through the context's pointer: a use of `fiber` itself would
            // invalidate that pointer (Stacked Borrows) while the helpers still use it.
            // SAFETY: the context is live and nothing else uses the fiber while the reference is.
            let regs = |c: &NativeCtx| unsafe { &mut (*c.fiber).regs };
            // Uninitialized global cleanly returns 0 without touching destination.
            assert_eq!(
                call!(rt_get_global(&raw mut ctx, 0, 1, Kind::Int as u32)),
                0
            );
            // Non-scalar global with expected_kind == 0 (Slot::MEM) succeeds without deopting!
            assert_eq!(call!(rt_get_global(&raw mut ctx, 1, 1, 0)), 1);
            assert_eq!(regs(&ctx)[1], Value::str("hi"));
            regs(&ctx)[1] = Value::Unit;
            // Non-scalar global with mismatched scalar expected_kind cleanly returns 0.
            assert_eq!(
                call!(rt_get_global(&raw mut ctx, 1, 1, Kind::Int as u32)),
                0
            );

            // Non-scalar ListGetAt with expected_kind == 0 succeeds without deopting!
            assert_eq!(call!(rt_list_get_at(&raw mut ctx, 0, 1, 1, 0, 0)), 1);
            assert_eq!(regs(&ctx)[1], Value::str("s"));
            regs(&ctx)[1] = Value::Unit;

            // Non-scalar ListPushMem succeeds when unguarded and no memory_limit is active.
            assert_eq!(call!(rt_list_push_mem(&raw mut ctx, 0, 2)), 1);
            assert_eq!(list.len(), 3);
            assert_eq!(list.get(2), Ok(Value::str("pushed")));

            // Non-scalar ListSetAtMem replaces "s" with "replaced" without deopting.
            assert_eq!(call!(rt_list_set_at_mem(&raw mut ctx, 0, 1, 3, 0)), 1);
            assert_eq!(list.get(1), Ok(Value::str("replaced")));
            assert_eq!(regs(&ctx)[3], Value::Unit);

            // ListPush succeeds when unguarded and no memory_limit is active.
            assert_eq!(
                call!(rt_list_push(&raw mut ctx, 0, Kind::Int as u32, 7, 0)),
                1
            );
            assert_eq!(list.len(), 4);

            // Guarded list rejects ListPush without mutating.
            let token = list.iter_hold();
            assert_eq!(
                call!(rt_list_push(&raw mut ctx, 0, Kind::Int as u32, 8, 0)),
                0
            );
            assert_eq!(call!(rt_list_push_mem(&raw mut ctx, 0, 2)), 0);
            drop(token);
            assert_eq!(list.len(), 4);
        }

        // Active memory_limit causes rt_list_push / rt_list_push_mem to exit cleanly.
        machine.core.set_memory_limit(Some(1024 * 1024));
        let mut ctx = NativeCtx::new(&mut machine, &mut fiber);
        assert_eq!(
            call!(rt_list_push(&raw mut ctx, 0, Kind::Int as u32, 9, 0)),
            0
        );
        assert_eq!(call!(rt_list_push_mem(&raw mut ctx, 0, 2)), 0);
        assert_eq!(list.len(), 4);
    }

    #[test]
    fn str_concat_struct_list_and_str_cmp_helpers_respect_limits_and_tags() {
        let mut machine = Machine::new(Box::new(std::io::sink()), 64);
        machine.core.budget.left = 10;

        let chunk = dummy_chunk_with_sites(Box::new([
            Site::Struct(colibri_check::types::TypeId(0), Box::new([0, 1])),
            Site::Regs(Box::new([0, 1])),
        ]));

        let cp = Rc::as_ptr(&chunk);
        let mut fiber = VmFiber::new();
        fiber.regs = vec![
            Value::str("alpha"),
            Value::Int(42),
            Value::str("beta"),
            Value::Unit,
            Value::Unit,
            Value::Unit,
            Value::Str(Rc::from("x".repeat(70).as_str())),
        ];
        fiber.frames.push(Frame {
            chunk: Rc::clone(&chunk),
            pc: 0,
            base: 0,
            ret: 0,
            kind: FrameKind::NativeEntry,
            noted: None,
            temps_mark: 0,
        });

        {
            let mut ctx = NativeCtx::new(&mut machine, &mut fiber);
            // The registers through the context's pointer: a use of `fiber` itself would
            // invalidate that pointer (Stacked Borrows) while the helpers still use it.
            // SAFETY: the context is live and nothing else uses the fiber while the reference is.
            let regs = |c: &NativeCtx| unsafe { &mut (*c.fiber).regs };
            assert_eq!(
                call!(rt_str_cmp(&raw mut ctx, 0, 2, 0)),
                1,
                "alpha == beta is false"
            );
            assert_eq!(
                call!(rt_str_cmp(&raw mut ctx, 0, 2, 2)),
                2,
                "alpha < beta is true"
            );
            assert_eq!(
                call!(rt_str_cmp(&raw mut ctx, 0, 1, 0)),
                0,
                "non-str operand exits"
            );

            assert_eq!(
                call!(rt_str_concat(&raw mut ctx, 3, 0, 2, std::ptr::null(), 0)),
                1
            );
            assert_eq!(regs(&ctx)[3], Value::str("alpha42"));
            assert_eq!(
                call!(rt_new_struct(&raw mut ctx, 4, 0, std::ptr::null(), cp)),
                1
            );
            assert_eq!(
                call!(rt_new_list(&raw mut ctx, 5, 1, std::ptr::null(), cp)),
                1
            );

            // Long StrConcat (>= 64 bytes) with 0 budget returns 2 untouched.
            ctx.left = 0;
            regs(&ctx)[3] = Value::Unit;
            assert_eq!(
                call!(rt_str_concat(&raw mut ctx, 3, 6, 1, std::ptr::null(), 0)),
                2
            );
            assert_eq!(regs(&ctx)[3], Value::Unit);
        }
        assert!(matches!(&fiber.regs[4], Value::Struct(s) if s.fields.len() == 2));
        assert!(matches!(&fiber.regs[5], Value::List(l) if l.len() == 2));

        // Memory limit causes all three allocating helpers to exit 0 untouched.
        machine.core.set_memory_limit(Some(1024 * 1024));
        fiber.regs[3] = Value::Unit;
        fiber.regs[4] = Value::Unit;
        fiber.regs[5] = Value::Unit;
        let mut ctx = NativeCtx::new(&mut machine, &mut fiber);
        assert_eq!(
            call!(rt_str_concat(&raw mut ctx, 3, 0, 2, std::ptr::null(), 0)),
            0
        );
        assert_eq!(
            call!(rt_new_struct(&raw mut ctx, 4, 0, std::ptr::null(), cp)),
            0
        );
        assert_eq!(
            call!(rt_new_list(&raw mut ctx, 5, 1, std::ptr::null(), cp)),
            0
        );
        assert_eq!(fiber.regs[3], Value::Unit);
        assert_eq!(fiber.regs[4], Value::Unit);
        assert_eq!(fiber.regs[5], Value::Unit);
    }

    #[test]
    fn variant_tuple_map_object_unpack_and_test_helpers_respect_limits_and_tags() {
        use colibri_check::hir::{Lit, ValueProj};
        use colibri_check::types::TypeId;

        let mut machine = Machine::new(Box::new(std::io::sink()), 64);
        machine.core.budget.left = 20;

        let chunk = dummy_chunk_with_sites(Box::new([
            Site::Variant(OPTION_TYPE, VARIANT_NONE, Box::new([])),
            Site::Variant(OPTION_TYPE, VARIANT_SOME, Box::new([0])),
            Site::Variant(TypeId(10), 2, Box::new([0, 1])),
            Site::Regs(Box::new([0, 1])),
            Site::Object(TypeId(11), Box::new([0, 1])),
            Site::Path(Box::new([ValueProj::TupleIdx(1)])),
            Site::Lit(Lit::Str(Rc::from("hi"))),
            Site::Range {
                lo: Some(Lit::Char('a')),
                hi: Some(Lit::Char('z')),
                inclusive: true,
                unsigned: false,
            },
            Site::Variant(OPTION_TYPE, VARIANT_SOME, Box::new([7])),
        ]));

        let cp = Rc::as_ptr(&chunk);
        let mut fiber = VmFiber::new();
        fiber.regs = vec![
            Value::Int(7),
            Value::str("hi"),
            Value::Char('m'),
            Value::Unit,
            Value::Unit,
            Value::Unit,
            Value::Unit,
            Value::Unit,
            Value::Unit,
            Value::Unit,
        ];
        fiber.frames.push(Frame {
            chunk: Rc::clone(&chunk),
            pc: 0,
            base: 0,
            ret: 0,
            kind: FrameKind::NativeEntry,
            noted: None,
            temps_mark: 0,
        });

        {
            let mut ctx = NativeCtx::new(&mut machine, &mut fiber);
            // The registers through the context's pointer: a use of `fiber` itself would
            // invalidate that pointer (Stacked Borrows) while the helpers still use it.
            // SAFETY: the context is live and nothing else uses the fiber while the reference is.
            let regs = |c: &NativeCtx| unsafe { &mut (*c.fiber).regs };
            assert_eq!(
                call!(rt_new_variant(&raw mut ctx, 3, 0, std::ptr::null(), cp, 0)),
                1
            );
            assert_eq!(
                call!(rt_new_variant(&raw mut ctx, 4, 1, std::ptr::null(), cp, 0)),
                1
            );
            assert_eq!(
                call!(rt_new_variant(&raw mut ctx, 5, 2, std::ptr::null(), cp, 0)),
                1
            );
            assert_eq!(
                call!(rt_new_tuple(&raw mut ctx, 6, 3, std::ptr::null(), cp)),
                1
            );
            assert_eq!(
                call!(rt_new_object(
                    &raw mut ctx,
                    7 | (4 << 16),
                    0,
                    std::ptr::null(),
                    cp,
                    0
                )),
                1
            );
            assert_eq!(call!(rt_new_map(&raw mut ctx, 8)), 1);
            assert_eq!(
                call!(rt_map_insert(&raw mut ctx, 8, Kind::Int as u32, 1, 0, 1, 0)),
                1
            );

            // `TestVariant` on `none`, `some(7)`, user enum, and non-enum.
            assert_eq!(call!(rt_test_variant(&raw mut ctx, 3, VARIANT_NONE, 0)), 2);
            assert_eq!(call!(rt_test_variant(&raw mut ctx, 3, VARIANT_SOME, 0)), 1);
            assert_eq!(call!(rt_test_variant(&raw mut ctx, 4, VARIANT_SOME, 0)), 2);
            assert_eq!(call!(rt_test_variant(&raw mut ctx, 5, 2, 0)), 2);
            assert_eq!(call!(rt_test_variant(&raw mut ctx, 0, 0, 0)), 0);

            // `Unpack` and `GetPath` on enum & tuple.
            assert_eq!(
                call!(rt_unpack(&raw mut ctx, 5, 0, 9, Kind::Int as u32, 0)),
                1
            );
            assert_eq!(ctx.get(0), 7);
            assert_eq!(call!(rt_unpack(&raw mut ctx, 5, 1, 9, 0, 0)), 1);
            assert_eq!(regs(&ctx)[9], Value::str("hi"));
            regs(&ctx)[9] = Value::Unit;
            assert_eq!(call!(rt_get_path(&raw mut ctx, 6, 5, 9, 0, cp)), 1);
            assert_eq!(regs(&ctx)[9], Value::str("hi"));
            regs(&ctx)[9] = Value::Unit;

            // `some(obj)` collapses to `Value::SomeObj` and passes `TestVariant(SOME)` & `Unpack`.
            assert_eq!(
                call!(rt_new_variant(&raw mut ctx, 9, 8, std::ptr::null(), cp, 0)),
                1
            );
            assert_eq!(call!(rt_test_variant(&raw mut ctx, 9, VARIANT_SOME, 0)), 2);
            assert_eq!(call!(rt_test_variant(&raw mut ctx, 9, VARIANT_NONE, 0)), 1);
            regs(&ctx)[3] = Value::Unit;
            assert_eq!(call!(rt_unpack(&raw mut ctx, 9, 0, 3, 0, 0)), 1);

            // `TestLit` & `TestRange` on memory registers.
            assert_eq!(call!(rt_test_lit(&raw mut ctx, 1, 6, cp)), 2);
            assert_eq!(call!(rt_test_lit(&raw mut ctx, 0, 6, cp)), 1);
            assert_eq!(call!(rt_test_range(&raw mut ctx, 2, 7, cp)), 2);
        }
        assert!(matches!(&fiber.regs[9], Value::SomeObj(_)));
        assert!(matches!(&fiber.regs[3], Value::Obj(_)));

        // Memory limit rejects all allocating helpers untouched.
        machine.core.set_memory_limit(Some(1024 * 1024));
        let clean = [
            Value::Unit,
            Value::Unit,
            Value::Unit,
            Value::Unit,
            Value::Unit,
        ];
        for (i, v) in clean.into_iter().enumerate() {
            let old = std::mem::replace(&mut fiber.regs[3 + i], v);
            machine.release(old);
        }
        let old9 = std::mem::replace(&mut fiber.regs[9], Value::Unit);
        machine.release(old9);
        let old8 = std::mem::replace(&mut fiber.regs[8], Value::Unit);
        machine.release(old8);

        {
            let mut ctx = NativeCtx::new(&mut machine, &mut fiber);
            assert_eq!(
                call!(rt_new_variant(&raw mut ctx, 3, 1, std::ptr::null(), cp, 0)),
                0
            );
            assert_eq!(
                call!(rt_new_tuple(&raw mut ctx, 4, 3, std::ptr::null(), cp)),
                0
            );
            assert_eq!(
                call!(rt_new_object(
                    &raw mut ctx,
                    5 | (4 << 16),
                    0,
                    std::ptr::null(),
                    cp,
                    0
                )),
                0
            );
            assert_eq!(call!(rt_new_map(&raw mut ctx, 6)), 0);
        }
        for reg in &fiber.regs[3..=6] {
            assert_eq!(*reg, Value::Unit);
        }
        for r in &mut fiber.regs {
            let v = std::mem::replace(r, Value::Unit);
            machine.release(v);
        }
    }
}
