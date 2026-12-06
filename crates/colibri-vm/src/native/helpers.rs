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

/// Reads the length of `Value::List` at `reg` into scratch slot 0: 1 on success, 0 on mismatch.
pub(crate) unsafe extern "C" fn rt_list_len(ctx: *mut NativeCtx, reg: u32) -> u32 {
    guarded(ctx, 0, |c| {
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
    guarded(ctx, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        let Value::Str(text) = &fiber.regs[base + reg as usize] else {
            return 0;
        };
        c.put(0, text.len() as i64);
        1
    })
}

/// Reads a scalar element of `Value::List` at `l_reg` and index `idx`. When `expected_kind != 0`,
/// checks that the element matches that `Kind` and writes its bits to scratch slot 0. When
/// `expected_kind == 0`, writes any scalar (`Kind::of`) `Value` directly to `d_reg`. Returns 0 on
/// OOB, negative index, or non-scalar/unexpected tag without modifying state.
pub(crate) unsafe extern "C" fn rt_list_get_at(
    ctx: *mut NativeCtx,
    l_reg: u32,
    idx: i64,
    d_reg: u32,
    expected_kind: u32,
) -> u32 {
    guarded(ctx, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        let Value::List(list) = &fiber.regs[base + l_reg as usize] else {
            return 0;
        };
        let found = list.with(|items| {
            let u = usize::try_from(idx).ok()?;
            let elem = items.get(u)?;
            let k = Kind::of(elem)?;
            Some((k, k.bits(elem)))
        });
        let Some((k, bits)) = found else {
            return 0;
        };
        if expected_kind != 0 {
            if Kind::from_u32(expected_kind) != Some(k) {
                return 0;
            }
            c.put(0, bits);
        } else {
            Machine::put_reg(fiber, base + d_reg as usize, k.value(bits));
        }
        1
    })
}

/// Writes scalar `(kind, bits)` into `Value::List` at `l_reg` at index `idx` when in bounds,
/// unguarded, and the replaced old element is a scalar. Returns 0 otherwise without modifying state.
pub(crate) unsafe extern "C" fn rt_list_set_at(
    ctx: *mut NativeCtx,
    l_reg: u32,
    idx: i64,
    kind: u32,
    bits: i64,
) -> u32 {
    guarded(ctx, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        let Some(k) = Kind::from_u32(kind) else {
            return 0;
        };
        let Value::List(list) = &fiber.regs[base + l_reg as usize] else {
            return 0;
        };
        let new_val = k.value(bits);
        match list.update(idx, true, |slot| {
            if is_scalar_value(slot) {
                std::mem::forget(std::mem::replace(slot, new_val));
                true
            } else {
                false
            }
        }) {
            Ok(true) => 1,
            Ok(false) | Err(_) => 0,
        }
    })
}

/// `rt_list_set_at` when the value register `v_reg` is in frame memory (`Slot::MEM`): moves the
/// scalar out of `v_reg` (leaving `Value::Unit`) on success, or returns 0 untouched.
pub(crate) unsafe extern "C" fn rt_list_set_at_mem(
    ctx: *mut NativeCtx,
    l_reg: u32,
    idx: i64,
    v_reg: u32,
) -> u32 {
    guarded(ctx, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        let val_slot = &fiber.regs[base + v_reg as usize];
        let Some(k) = Kind::of(val_slot) else {
            return 0;
        };
        let new_val = k.value(k.bits(val_slot));
        let Value::List(list) = &fiber.regs[base + l_reg as usize] else {
            return 0;
        };
        match list.update(idx, true, |slot| {
            if is_scalar_value(slot) {
                std::mem::forget(std::mem::replace(slot, new_val));
                true
            } else {
                false
            }
        }) {
            Ok(true) => {
                fiber.regs[base + v_reg as usize] = Value::Unit;
                1
            }
            Ok(false) | Err(_) => 0,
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
) -> u32 {
    guarded(ctx, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, fiber, base) = unsafe { parts(c) };
        if machine.core.memory_limit().is_some() {
            return 0;
        }
        let Some(k) = Kind::from_u32(kind) else {
            return 0;
        };
        let Value::List(list) = &fiber.regs[base + l_reg as usize] else {
            return 0;
        };
        u32::from(list.push(k.value(bits)).is_ok())
    })
}

/// `rt_list_push` when the value register `v_reg` is in frame memory (`Slot::MEM`).
pub(crate) unsafe extern "C" fn rt_list_push_mem(
    ctx: *mut NativeCtx,
    l_reg: u32,
    v_reg: u32,
) -> u32 {
    guarded(ctx, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, fiber, base) = unsafe { parts(c) };
        if machine.core.memory_limit().is_some() {
            return 0;
        }
        let val_slot = &fiber.regs[base + v_reg as usize];
        let Some(k) = Kind::of(val_slot) else {
            return 0;
        };
        let val = k.value(k.bits(val_slot));
        let Value::List(list) = &fiber.regs[base + l_reg as usize] else {
            return 0;
        };
        u32::from(list.push(val).is_ok())
    })
}

/// Reads scalar field `idx` of `Value::Struct` at `s_reg`.
pub(crate) unsafe extern "C" fn rt_get_field(
    ctx: *mut NativeCtx,
    s_reg: u32,
    idx: u32,
    d_reg: u32,
    expected_kind: u32,
) -> u32 {
    guarded(ctx, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        let Value::Struct(st) = &fiber.regs[base + s_reg as usize] else {
            return 0;
        };
        let Some(field) = st.fields.get(idx as usize) else {
            return 0;
        };
        let Some(k) = Kind::of(field) else {
            return 0;
        };
        if expected_kind != 0 {
            if Kind::from_u32(expected_kind) != Some(k) {
                return 0;
            }
            c.put(0, k.bits(field));
        } else {
            Machine::put_reg(fiber, base + d_reg as usize, field.dup());
        }
        1
    })
}

/// Reads scalar field `idx` of `Value::Obj` at `o_reg`.
pub(crate) unsafe extern "C" fn rt_obj_get(
    ctx: *mut NativeCtx,
    o_reg: u32,
    idx: u32,
    d_reg: u32,
    expected_kind: u32,
) -> u32 {
    guarded(ctx, 0, |c| {
        // SAFETY: as in `rt_entry`.
        let (_, fiber, base) = unsafe { parts(c) };
        let Value::Obj(obj) = &fiber.regs[base + o_reg as usize] else {
            return 0;
        };
        let Some(field) = obj.field(idx as usize) else {
            return 0;
        };
        let Some(k) = Kind::of(&field) else {
            return 0;
        };
        if expected_kind != 0 {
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

/// Reads scalar global `g` when initialized and scalar.
pub(crate) unsafe extern "C" fn rt_get_global(
    ctx: *mut NativeCtx,
    g: u32,
    d_reg: u32,
    expected_kind: u32,
) -> u32 {
    guarded(ctx, 0, |c| {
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
        let Some(k) = Kind::of(val) else {
            return 0;
        };
        if expected_kind != 0 {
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

/// The statement-end check: folds the panics of `Drop` hooks. 0 when there were none or they
/// folded to nothing, `THROW` when the statement fails (the failure is in the context).
pub(crate) unsafe extern "C" fn rt_check_hooks(ctx: *mut NativeCtx) -> u32 {
    guarded(ctx, THROW, |c| {
        // SAFETY: as in `rt_entry`.
        let (machine, _, _) = unsafe { parts(c) };
        machine.core.budget.left = c.budget;
        if machine.core.hook_panics.is_empty() {
            return 0;
        }
        c.hooks_pending = 0;
        let res = machine.fold_hook_panics(Ok(Value::Unit));
        c.budget = machine.core.budget.left;
        match res {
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
        machine.core.budget.left = c.budget;
        for (i, &(reg, kind)) in desc.flush.iter().enumerate() {
            Machine::put_reg(fiber, base + usize::from(reg), kind.value(c.get(i)));
        }
        let Some(callee) = machine
            .fns
            .get(desc.f as usize)
            .and_then(|s| s.chunk.get())
            .map(Rc::clone)
        else {
            c.budget = machine.core.budget.left;
            return CALL_RERUN;
        };
        let Some(code) = callee.native.code.borrow().clone() else {
            c.budget = machine.core.budget.left;
            return CALL_RERUN;
        };
        let (mut steps, mut start) = (1i64, 0u32);
        if let Op::Step { n } = callee.code[0].get() {
            steps += i64::from(n);
            start = 1;
        }
        let Some(entry) = code.entry_at(start) else {
            c.budget = machine.core.budget.left;
            return CALL_RERUN;
        };
        if start >= callee.verified_len
            || machine.debug.is_some()
            || machine.rc.is_some()
            || fiber.visible_depth() >= machine.max_depth
            || stack_position().abs_diff(fiber.stack_base) > machine.native_stack_budget / 2
        {
            c.budget = machine.core.budget.left;
            return CALL_RERUN;
        }
        let left = machine.core.budget.left;
        if left - steps < 0 {
            c.budget = left;
            return CALL_RERUN;
        }
        machine.core.budget.left = left - steps;
        c.budget = left - steps;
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
        let status = activate(c, &code, entry);
        // SAFETY: `c.machine` points at the running `Machine`; `activate` already synced
        // `machine.core.budget.left = c.budget`, so reload `c.budget` cleanly.
        c.budget = unsafe { (*c.machine).core.budget.left };
        match status {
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
    machine.core.budget.left = c.budget;
    // The interpreter's own debug check, which a native return would otherwise skip.
    if let Some(top) = fiber.frames.last() {
        Machine::check_window(fiber, base, &top.chunk);
    }
    if let Some(v) = machine.pop_frame(fiber, v) {
        c.entry_value = Some(v);
    }
    c.budget = machine.core.budget.left;
    RETURNED
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytecode::Chunk;
    use crate::fiber::{Frame, FrameKind, VmFiber};
    use colibri_check::hir::{Block, Body};
    use colibri_check::types::Ty;
    use colibri_core::ctl::PanicInfo;
    use colibri_syntax::{FileId, Span};

    fn dummy_chunk() -> Rc<Chunk> {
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
            sites: Box::new([]),
            unwind: Box::new([]),
            nregs: 0,
            nparams: 0,
            hidden: false,
            debug: None,
            leaf: None,
            verified_len: 0,
            native: Box::default(),
        })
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
        assert_eq!(ctx.budget, 100);

        // Simulate native code spending budget and calling `rt_check_hooks` with a pending panic.
        ctx.budget = 77;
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
        let st = unsafe { rt_check_hooks(&raw mut ctx) };
        assert_eq!(st, THROW);
        assert_eq!(ctx.budget, 77);

        // Simulate `rt_return` syncing `ctx.budget` into `machine.core.budget.left`.
        ctx.budget = 42;
        let st = unsafe { rt_return(&raw mut ctx, Kind::Int as u32, 99) };
        assert_eq!(st, RETURNED);
        assert_eq!(ctx.entry_value, Some(Value::Int(99)));
        assert_eq!(ctx.budget, 42);
        assert_eq!(machine.core.budget.left, 42);
    }

    #[test]
    fn collection_and_global_helpers_respect_guards_limits_and_tags() {
        let mut machine = Machine::new(Box::new(std::io::sink()), 64);
        machine.globals = vec![Value::Int(123), Value::str("hi")];
        machine.uninit = vec![Some(Rc::from("uninit_g")), None];

        let list = colibri_core::value::ListObj::new(vec![Value::Int(10), Value::str("s")]);
        let mut fiber = VmFiber::new();
        fiber.regs = vec![Value::List(Rc::clone(&list)), Value::Unit];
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
            // Uninitialized global cleanly returns 0 without touching destination.
            assert_eq!(
                unsafe { rt_get_global(&raw mut ctx, 0, 1, Kind::Int as u32) },
                0
            );
            // Non-scalar global cleanly returns 0.
            assert_eq!(
                unsafe { rt_get_global(&raw mut ctx, 1, 1, 0) },
                0
            );

            // ListSetAt refuses to overwrite a non-scalar element (preserves "s").
            assert_eq!(
                unsafe { rt_list_set_at(&raw mut ctx, 0, 1, Kind::Int as u32, 99) },
                0
            );
            assert_eq!(list.get(1), Ok(Value::str("s")));

            // ListPush succeeds when unguarded and no memory_limit is active.
            assert_eq!(
                unsafe { rt_list_push(&raw mut ctx, 0, Kind::Int as u32, 7) },
                1
            );
            assert_eq!(list.len(), 3);

            // Guarded list rejects ListPush without mutating.
            let token = list.iter_hold();
            assert_eq!(
                unsafe { rt_list_push(&raw mut ctx, 0, Kind::Int as u32, 8) },
                0
            );
            drop(token);
            assert_eq!(list.len(), 3);
        }

        // Active memory_limit causes rt_list_push to exit cleanly to the interpreter.
        machine.core.set_memory_limit(Some(1024 * 1024));
        let mut ctx = NativeCtx::new(&mut machine, &mut fiber);
        assert_eq!(
            unsafe { rt_list_push(&raw mut ctx, 0, Kind::Int as u32, 9) },
            0
        );
        assert_eq!(list.len(), 3);
    }
}
