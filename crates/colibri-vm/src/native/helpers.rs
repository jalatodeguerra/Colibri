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
    CALL_EXITED, CALL_RERUN, CALL_RETURNED, CALL_THREW, CallDesc, EntryDesc, Kind, NativeCtx,
    RETURNED, THROW, activate,
};
use crate::bytecode::Op;
use crate::fiber::is_scalar_value;
use crate::machine::Machine;

/// Runs `f` on the context, turning a Rust panic into `fail` with the panic parked.
fn guarded(ctx: *mut NativeCtx, fail: u32, f: impl FnOnce(&mut NativeCtx) -> u32) -> u32 {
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
        match machine.fold_hook_panics(Ok(Value::Unit)) {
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
        // SAFETY: `c.budget` is `machine.core.budget.left`; native code stored its counter there
        // before the call.
        let left = unsafe { *c.budget };
        if left - steps < 0 {
            return CALL_RERUN;
        }
        // SAFETY: as above.
        unsafe { *c.budget = left - steps };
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
