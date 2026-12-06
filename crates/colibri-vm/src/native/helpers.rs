//! The helpers native code calls (`extern "C"`).
//!
//! They are the only code that touches a frame's registers on behalf of native code, so every
//! rule about `Value` lives here: tags are tested, never assumed, and a slot is written only when
//! it holds a scalar or `Unit` (the `put!` invariant of the dispatch loop). Each helper catches
//! Rust panics: unwinding through native frames, which carry no unwind information, is not
//! allowed. The panic is parked in the context and re-raised by whoever entered native code,
//! once every native frame is gone.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;

use colibri_core::stack_position;
use colibri_core::value::Value;

use super::{
    CALL_EXITED, CALL_RERUN, CALL_RETURNED, CALL_THREW, CallDesc, DEOPT_LIMIT, EntryDesc, Kind,
    NativeCtx, RETURNED, THROW, activate, write_back,
};
use crate::bytecode::Op;
use crate::fiber::is_scalar_value;
use crate::machine::Machine;

/// Runs `f` on the context, turning a Rust panic into `fail` with the panic parked.
fn guarded<R>(ctx: *mut NativeCtx, fail: R, f: impl FnOnce(&mut NativeCtx) -> R) -> R {
    // SAFETY: native code passes the context it was given, which lives on the stack of the
    // `exec` that entered it, and nothing else uses it meanwhile.
    let c = unsafe { &mut *ctx };
    match catch_unwind(AssertUnwindSafe(|| f(&mut *c))) {
        Ok(status) => status,
        Err(payload) => {
            // SAFETY: as above; the closure's borrow ended with the unwind.
            let c = unsafe { &mut *ctx };
            c.panic = Some(payload);
            // Exit 0 leaves every frame as it is.
            c.exit_idx = 0;
            fail
        }
    }
}

/// `(machine, fiber, base of the top frame)`.
///
/// SAFETY: the pointers of `c` are those of the running `exec`.
unsafe fn parts<'a>(c: &NativeCtx) -> (&'a mut Machine, &'a mut crate::fiber::VmFiber, usize) {
    let (m, f) = unsafe { (&mut *c.machine, &mut *c.fiber) };
    let base = f.frames.last().map_or(0, |fr| fr.base as usize);
    (m, f, base)
}

/// Loads the registers an entry names, tag-checked: 1 when all have the kind the code was
/// compiled for, 0 when one does not (nothing was changed).
pub(crate) unsafe extern "C" fn rt_entry(ctx: *mut NativeCtx, desc: *const EntryDesc) -> u32 {
    guarded(ctx, 0, |c| {
        // SAFETY: `desc` is a boxed descriptor of the code that is running, which an `Rc` keeps.
        let desc = unsafe { &*desc };
        // SAFETY: the pointers of `c` are those of the running `exec`.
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
    guarded(ctx, 0, |c| {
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
    guarded(ctx, 0, |c| {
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

/// The statement-end check: folds the panics of `Drop` hooks. 0 when there were none or they
/// folded to nothing, `THROW` when the statement fails (the failure is in the context).
pub(crate) unsafe extern "C" fn rt_check_hooks(ctx: *mut NativeCtx) -> u32 {
    guarded(ctx, THROW, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, _, _) = unsafe { parts(c) };
        if machine.core.hook_panics.is_empty() {
            return 0;
        }
        c.hooks_pending = 0;
        // What the folding does may read or charge the machine's counter.
        machine.core.budget.left = c.left;
        let folded = machine.fold_hook_panics(Ok(Value::Unit));
        c.left = machine.core.budget.left;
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
    guarded(ctx, CALL_THREW, |c| {
        // SAFETY: as in `rt_entry`.
        let desc = unsafe { &*desc };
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
        let Some(code) = callee.native.code.borrow().clone() else {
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
        match activate(c, &code, entry) {
            RETURNED => CALL_RETURNED,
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
/// charges it as `push_call` does, pushes the callee's frame (the caller's pc stands after the
/// call) and returns the address of the entry. (The native stack was tested by the caller.) The
/// arguments travel in registers: nothing of them is written to the frame, and a callee that
/// leaves writes its own parameters back. Returns 0 when nothing was done (the call is then made
/// through `rt_call` or by the interpreter), `PUSH_PANICKED` when a helper panicked.
///
/// This is the hot path of a call, and nothing on it can panic: the table is read with `get`,
/// the frame stack and the register file are only used when they have room (otherwise the slow
/// path, which grows them and is guarded, takes over), and the arithmetic cannot overflow
/// (depths and counts are far from the limits of `usize`, and the budget is tested before it is
/// charged). So it is not wrapped in `catch_unwind`, which would make it save every register.
pub(crate) unsafe extern "C" fn rt_push(ctx: *mut NativeCtx, desc: *const CallDesc) -> usize {
    // SAFETY: as in `rt_entry`.
    let (c, desc) = unsafe { (&mut *ctx, &*desc) };
    // SAFETY: the pointers of `c` are those of the running `exec`.
    let (machine, fiber) = unsafe { (&mut *c.machine, &mut *c.fiber) };
    let slot = desc.cache.get();
    if slot.stamp != c.stamp {
        return push_slow(ctx, desc);
    }
    let len = fiber.frames.len();
    if len - fiber.hidden >= machine.max_depth {
        return 0;
    }
    // Native code stored its counter in the context before the call.
    let left = c.left;
    if left - slot.steps < 0 {
        return 0;
    }
    let full = len == fiber.frames.capacity();
    let regs_len = fiber.regs.len();
    let Some(top) = fiber.frames.last_mut() else {
        return 0;
    };
    let new_base = top.base as usize + usize::from(desc.base);
    // Room for the callee's window and its frame: otherwise the slow path makes it.
    if regs_len < new_base + slot.nregs as usize || full {
        return push_slow(ctx, desc);
    }
    top.pc = desc.pc + 1;
    let ret = top.base + u32::from(desc.d);
    c.left = left - slot.steps;
    // SAFETY: `slot.chunk` is the address of the chunk that `machine.fns[f]` holds an `Rc` of
    // (`fast_fill` took it from there, and the table is emptied whenever the code tables change,
    // which is when the stamp changes): the count is raised for the `Rc` made here.
    let callee = unsafe {
        let ptr = slot.chunk as *const crate::bytecode::Chunk;
        Rc::increment_strong_count(ptr);
        Rc::from_raw(ptr)
    };
    fiber.frames.push(crate::fiber::Frame {
        chunk: callee,
        pc: slot.start,
        base: new_base as u32,
        ret,
        kind: crate::fiber::FrameKind::Colibri,
        noted: None,
        temps_mark: fiber.temps.len() as u32,
    });
    c.fast_calls += 1;
    slot.func
}

/// `rt_push` when the table has no current entry for the function, or the frame stack or the
/// register file must grow: fills the entry and grows what is needed (which may panic, so this
/// is guarded), then makes the call as `rt_push` does.
#[cold]
#[inline(never)]
fn push_slow(ctx: *mut NativeCtx, desc: &CallDesc) -> usize {
    guarded(ctx, PUSH_PANICKED, |c| {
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
        if fiber.visible_depth() >= machine.max_depth {
            return 0;
        }
        let left = c.left;
        if left - slot.steps < 0 {
            return 0;
        }
        c.left = left - slot.steps;
        if let Some(top) = fiber.frames.last_mut() {
            top.pc = desc.pc + 1;
        }
        // SAFETY: as in `rt_push`.
        let callee = unsafe {
            let ptr = slot.chunk as *const crate::bytecode::Chunk;
            Rc::increment_strong_count(ptr);
            Rc::from_raw(ptr)
        };
        Machine::push_frame(
            fiber,
            callee,
            base + usize::from(desc.base),
            base + usize::from(desc.d),
            slot.start,
        );
        c.fast_calls += 1;
        slot.func
    })
}

/// `Return` from a frame that was entered through the scalar entry: pops it. The result is in
/// the first scratch slot, where the caller reads it; nothing is written to the register file.
/// Nothing on this path can panic (a frame is there, and dropping its chunk's `Rc` only counts),
/// except the debug check of the window, so only a build with assertions guards it.
pub(crate) unsafe extern "C" fn rt_pop_fast(ctx: *mut NativeCtx) -> u32 {
    #[cfg(debug_assertions)]
    {
        guarded(ctx, THROW, |c| {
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
            RETURNED
        })
    }
    #[cfg(not(debug_assertions))]
    {
        // SAFETY: as in `rt_entry`.
        let fiber = unsafe { &mut *(*ctx).fiber };
        // A frame that was pushed by `rt_push` is there; the frame owns nothing but its chunk.
        let _ = fiber.frames.pop();
        RETURNED
    }
}

/// A callee that was entered through its scalar entry left (`EXIT` or `THROW`): writes its
/// registers into its frame, which the exit it left through describes, and sets its pc. Called
/// by its caller, in native code, before the caller writes its own registers out.
pub(crate) unsafe extern "C" fn rt_settle(ctx: *mut NativeCtx) -> u32 {
    guarded(ctx, THROW, |c| {
        // A panic leaves every frame as it is.
        if c.panic.is_some() {
            return 0;
        }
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

/// `Return` of a value that native code holds: pops the frame, delivering it.
pub(crate) unsafe extern "C" fn rt_return(ctx: *mut NativeCtx, kind: u32, bits: i64) -> u32 {
    guarded(ctx, THROW, |c| {
        let v = Kind::from_u32(kind).map_or(Value::Unit, |k| k.value(bits));
        pop(c, v)
    })
}

/// `Return` or `ReturnCopy` of a register that is in memory.
pub(crate) unsafe extern "C" fn rt_return_mem(ctx: *mut NativeCtx, reg: u32, copy: u32) -> u32 {
    guarded(ctx, THROW, |c| {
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
