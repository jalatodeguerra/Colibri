//! Cold out-of-line instruction helpers called from the dispatch loop.

use std::rc::Rc;

use colibri_core::ctl::{Ctl, Eval};
use colibri_core::num;
use colibri_core::prelude::*;
use colibri_core::value::{SmallVec, Value};

use crate::bytecode::{Chunk, Op, Site};
use crate::fiber::{Frame, FrameKind, VmFiber, is_scalar_value};
use crate::machine::Machine;

/// The largest scratch text kept between two concatenations when a memory limit is set.
const SCRATCH_KEPT: usize = 4096;

impl Machine {
    // ---- the cold arms of `exec`, out of line so the loop's state stays in registers ----
    // Each is called with the pc already synced and past the instruction, so `pc - 1` is the
    // instruction whose span a panic reports.

    #[inline(never)]
    pub(super) fn op_global(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        base: usize,
        pc: usize,
        op: Op,
    ) -> Result<(), Ctl> {
        let span = chunk.spans[pc - 1];
        let r = |i: u16| base + usize::from(i);
        match op {
            Op::GetGlobalChecked { d, g } => {
                if let Some(Some(_)) = self.uninit.get(g as usize) {
                    let msg = self.uninit_message(g, false);
                    return Err(self.panic(fiber, span, msg));
                }
                Self::put_reg(fiber, r(d), self.globals[g as usize].clone());
            }
            Op::CheckGlobal { g } => {
                if let Some(Some(_)) = self.uninit.get(g as usize) {
                    let msg = self.uninit_message(g, true);
                    return Err(self.panic(fiber, span, msg));
                }
            }
            Op::SetGlobal { g, s } => {
                let v = std::mem::replace(&mut fiber.regs[r(s)], Value::Unit);
                let old = std::mem::replace(&mut self.globals[g as usize], v);
                if !is_scalar_value(&old) {
                    self.release(old);
                }
            }
            Op::InitGlobal { g, s } => {
                let v = std::mem::replace(&mut fiber.regs[r(s)], Value::Unit);
                let old = std::mem::replace(&mut self.globals[g as usize], v);
                if let Some(slot) = self.uninit.get_mut(g as usize) {
                    *slot = None;
                }
                if !is_scalar_value(&old) {
                    self.release(old);
                }
            }
            _ => return Err(self.internal(fiber, span, "not a global instruction")),
        }
        Ok(())
    }

    #[inline(never)]
    pub(super) fn op_call_init(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        base: usize,
        pc: usize,
        op: Op,
    ) -> Result<(), Ctl> {
        let Op::CallInit { d, base: a, g } = op else {
            unreachable!("op_call_init is called for its own instruction")
        };
        let init = match self.global_inits[usize::from(g)].chunk(None, &self.env) {
            Ok(c) => c,
            Err(msg) => {
                let span = chunk.spans[pc - 1];
                return Err(self.internal(
                    fiber,
                    span,
                    &format!("cannot compile an initialiser: {msg}"),
                ));
            }
        };
        self.push_call(
            fiber,
            init,
            base + usize::from(a),
            base + usize::from(d),
            chunk,
            pc,
        )
    }

    /// The chunk of a function that is not compiled yet (the fast path is in `exec`).
    #[cold]
    #[inline(never)]
    pub(crate) fn callee_slow(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        pc: usize,
        f: colibri_check::hir::FnId,
    ) -> Result<Rc<Chunk>, Ctl> {
        let span = chunk.spans[pc - 1];
        match self.chunk_of(f) {
            // A guarded function is called through its stub, which the compile just made.
            Some(Ok(c)) => Ok(self.fns[f.0 as usize].chunk.get().map_or(c, Rc::clone)),
            Some(Err(msg)) => {
                let text = crate::compile::compile_failure_message(&msg);
                Err(self.panic(fiber, span, text))
            }
            None => Err(self.internal(fiber, span, "unknown function")),
        }
    }

    #[inline(never)]
    pub(super) fn op_binary(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        base: usize,
        pc: usize,
        op: Op,
    ) -> Result<(), Ctl> {
        let Op::Binary { d, a, b } = op else {
            unreachable!("op_binary is called for its own instruction")
        };
        let span = chunk.spans[pc - 1];
        let Op::Site { site } = chunk.code[pc - 1].get() else {
            return Err(self.internal(fiber, span, "a binary operation without its operator"));
        };
        let Site::Binary(bop) = &chunk.sites[usize::from(site)] else {
            return Err(self.internal(fiber, span, "a binary operation without its operator"));
        };
        let (l, r) = (
            fiber.regs[base + usize::from(a)].clone(),
            fiber.regs[base + usize::from(b)].clone(),
        );
        let v = self.binary(fiber, *bop, l, r, span)?;
        Self::put_reg(fiber, base + usize::from(d), v);
        Ok(())
    }

    #[inline(never)]
    pub(super) fn op_unary(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        base: usize,
        pc: usize,
        op: Op,
    ) -> Result<(), Ctl> {
        let Op::Unary { d, a, site } = op else {
            unreachable!("op_unary is called for its own instruction")
        };
        let span = chunk.spans[pc - 1];
        let Site::Unary(uop) = &chunk.sites[usize::from(site)] else {
            return Err(self.internal(fiber, span, "a unary operation without its operator"));
        };
        let v = fiber.regs[base + usize::from(a)].clone();
        let v = self.unary(fiber, *uop, v, span)?;
        Self::put_reg(fiber, base + usize::from(d), v);
        Ok(())
    }

    #[inline(never)]
    pub(super) fn op_print(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        base: usize,
        pc: usize,
        r: u16,
    ) -> Result<(), Ctl> {
        let span = chunk.spans[pc - 1];
        let at = base + usize::from(r);
        #[cfg(test)]
        if let Some(hook) = self.print_hook.clone() {
            hook(self, fiber);
        }
        match &fiber.regs[at] {
            Value::Int(i) => {
                let _ = writeln!(self.core.writer(), "{i}");
            }
            Value::Str(s) => {
                let _ = writeln!(self.core.writer(), "{s}");
            }
            _ => {
                let v = std::mem::replace(&mut fiber.regs[at], Value::Unit);
                let text = self.show_deep(fiber, &v, span);
                fiber.regs[at] = v;
                // A closed pipe is not a Colibri error; output is best effort.
                let _ = writeln!(self.core.writer(), "{}", text?);
            }
        }
        Ok(())
    }

    #[inline(never)]
    pub(super) fn op_show(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        base: usize,
        pc: usize,
        d: u16,
        r: u16,
    ) -> Result<(), Ctl> {
        let at = base + usize::from(r);
        if let Value::Int(x) = fiber.regs[at] {
            let mut out = std::mem::take(&mut self.scratch);
            out.clear();
            crate::unchecked::push_int(&mut out, x);
            let text: Rc<str> = Rc::from(out.as_str());
            self.scratch = out;
            Self::put_reg(fiber, base + usize::from(d), Value::Str(text));
            return Ok(());
        }
        let span = chunk.spans[pc - 1];
        let v = std::mem::replace(&mut fiber.regs[at], Value::Unit);
        let text = self.show_deep(fiber, &v, span);
        fiber.regs[at] = v;
        Self::put_reg(fiber, base + usize::from(d), Value::Str(Rc::from(text?)));
        Ok(())
    }

    #[inline(never)]
    pub(super) fn op_format(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        base: usize,
        pc: usize,
        op: Op,
    ) -> Result<(), Ctl> {
        let Op::Format { d, r, site } = op else {
            unreachable!("op_format is called for its own instruction")
        };
        let span = chunk.spans[pc - 1];
        let Site::Format(spec) = &chunk.sites[usize::from(site)] else {
            return Err(self.internal(fiber, span, "a format without its spec"));
        };
        let text = colibri_core::format::format_value(&fiber.regs[base + usize::from(r)], spec);
        Self::put_reg(fiber, base + usize::from(d), Value::Str(Rc::from(text)));
        Ok(())
    }

    #[inline(never)]
    pub(super) fn op_str_concat(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        base: usize,
        pc: usize,
        op: Op,
    ) -> Result<(), Ctl> {
        let Op::StrConcat { d, base: a, n } = op else {
            unreachable!("op_str_concat is called for its own instruction")
        };
        let span = chunk.spans[pc - 1];
        if self.core.memory_limit().is_none() {
            return self.str_concat_unlimited(fiber, base, d, a, n, span);
        }
        // With a memory limit, ask for the room before anything is pushed: the scratch and the
        // string made from it, with what the known parts add up to (an integer is at most 20
        // bytes; what has to be shown is asked for once it is made).
        let mut want = 0usize;
        for i in 0..n {
            want += match &fiber.regs[base + usize::from(a + i)] {
                Value::Str(s) => s.len(),
                Value::Int(_) => 20,
                _ => 0,
            };
        }
        if !self.core.mem_reserve(want.saturating_mul(2)) {
            return Err(self.memory_exceeded(fiber, span));
        }
        let mut out = std::mem::take(&mut self.scratch);
        out.clear();
        for i in 0..n {
            let at = base + usize::from(a + i);
            match &fiber.regs[at] {
                Value::Str(s) => out.push_str(s),
                Value::Int(x) => crate::unchecked::push_int(&mut out, *x),
                _ => {
                    let v = std::mem::replace(&mut fiber.regs[at], Value::Unit);
                    let text = self.show_deep(fiber, &v, span);
                    fiber.regs[at] = v;
                    let text = text?;
                    if !self.core.mem_reserve(text.len().saturating_add(out.len())) {
                        self.keep_small_scratch(out);
                        return Err(self.memory_exceeded(fiber, span));
                    }
                    out.push_str(&text);
                }
            }
        }
        if !self.core.mem_reserve(out.len()) {
            self.keep_small_scratch(out);
            return Err(self.memory_exceeded(fiber, span));
        }
        // The result is what is charged: a step for each 64 bytes.
        if let Err(e) = self.charge(fiber, span, colibri_core::bytes_steps(out.len())) {
            self.keep_small_scratch(out);
            return Err(e);
        }
        let text: Rc<str> = Rc::from(out.as_str());
        self.keep_small_scratch(out);
        Self::put_reg(fiber, base + usize::from(d), Value::Str(text));
        Ok(())
    }

    /// The concatenation of a `Vm` with no memory limit: nothing is asked and the scratch text
    /// keeps its capacity from one string to the next.
    #[inline]
    fn str_concat_unlimited(
        &mut self,
        fiber: &mut VmFiber,
        base: usize,
        d: u16,
        a: u16,
        n: u16,
        span: colibri_syntax::Span,
    ) -> Result<(), Ctl> {
        let mut out = std::mem::take(&mut self.scratch);
        out.clear();
        for i in 0..n {
            let at = base + usize::from(a + i);
            match &fiber.regs[at] {
                Value::Str(s) => out.push_str(s),
                Value::Int(x) => crate::unchecked::push_int(&mut out, *x),
                _ => {
                    let v = std::mem::replace(&mut fiber.regs[at], Value::Unit);
                    let text = self.show_deep(fiber, &v, span);
                    fiber.regs[at] = v;
                    out.push_str(&text?);
                }
            }
        }
        // The result is what is charged: a step for each 64 bytes.
        if let Err(e) = self.charge(fiber, span, colibri_core::bytes_steps(out.len())) {
            self.keep_small_scratch(out);
            return Err(e);
        }
        let text: Rc<str> = Rc::from(out.as_str());
        self.scratch = out;
        Self::put_reg(fiber, base + usize::from(d), Value::Str(text));
        Ok(())
    }

    /// Puts the scratch text back for the next concatenation, unless it is large: with a memory
    /// limit it was allocated inside an entry, so keeping it would keep it charged to the `Vm`
    /// for good.
    fn keep_small_scratch(&mut self, out: String) {
        if out.capacity() <= SCRATCH_KEPT {
            self.scratch = out;
        }
    }

    #[inline(never)]
    pub(super) fn op_intrinsic(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        base: usize,
        pc: usize,
        op: Op,
    ) -> Result<(), Ctl> {
        let Op::Intrinsic { d, base: a, site } = op else {
            unreachable!("op_intrinsic is called for its own instruction")
        };
        let span = chunk.spans[pc - 1];
        let Site::Intrinsic { which, argc } = &chunk.sites[usize::from(site)] else {
            return Err(self.internal(fiber, span, "an intrinsic without its site"));
        };
        let from = base + usize::from(a);
        let to = from + usize::from(*argc);
        let result = self.run_intrinsic(fiber, which, from..to, span)?;
        Self::put_reg(fiber, base + usize::from(d), result);
        Ok(())
    }

    /// `Builtin`: core runs the built-in of the site on references of its own to the arguments
    /// of the window (the arguments stay there for the caller to drop).
    #[inline(never)]
    pub(super) fn op_builtin(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        base: usize,
        pc: usize,
        op: Op,
    ) -> Result<(), Ctl> {
        let Op::Builtin { d, base: a, site } = op else {
            unreachable!("op_builtin is called for its own instruction")
        };
        let span = chunk.spans[pc - 1];
        let Some(Site::Intrinsic {
            which: colibri_check::hir::Intrinsic::Builtin(which),
            argc,
        }) = chunk.sites.get(usize::from(site))
        else {
            return Err(self.internal(fiber, span, "a built-in without its site"));
        };
        let from = base + usize::from(a);
        let mut args: SmallVec<[Value; 4]> = fiber.regs[from..from + usize::from(*argc)]
            .iter()
            .map(Value::dup)
            .collect();
        let result = self.builtin_args(fiber, *which, &mut args, span);
        for arg in args {
            self.release(arg);
        }
        // Cancelling resumes the coroutines to unwind them: a refusal they meet is raised here.
        let result = if matches!(
            which,
            colibri_check::hir::Builtin::CoroutineCancel
                | colibri_check::hir::Builtin::CoGroupCancel
        ) {
            self.settle_refusal(fiber, span, result)
        } else {
            result
        }?;
        Self::put_reg(fiber, base + usize::from(d), result);
        if colibri_core::compare::take_gave_up() {
            return Err(self.lookup_gave_up(fiber, chunk, pc, Some(base + usize::from(d))));
        }
        self.settle_lookups(fiber, chunk, pc, Some(base + usize::from(d)))
    }
    /// What a failed check of module value `g` says. `write`: the access changes the value
    /// (`CheckGlobal` guards assignments), which a thread task may not do to the main thread's
    /// state (DESIGN §4.2).
    fn uninit_message(&self, g: u32, write: bool) -> String {
        let name = self
            .uninit
            .get(g as usize)
            .and_then(|n| n.clone())
            .unwrap_or_else(|| Rc::from("?"));
        if self.worker {
            return if write {
                format!("`{name}` belongs to the main thread (a thread task cannot change it)")
            } else {
                format!("`{name}` belongs to the main thread")
            };
        }
        if self.released {
            format!(
                "`{name}` is used before it is initialised (module values do not exist while no test runs, for instance in an `on_test_start` hook)"
            )
        } else {
            format!(
                "`{name}` is used before it is initialised (the script has not reached its line)"
            )
        }
    }

    /// `CallHidden`: a function of the prelude. The native built-in it replaces charged one step
    /// for each element of its receiver and nothing else; so does this, and the code of the
    /// prelude, which is compiled without budget steps, charges nothing more.
    #[inline(never)]
    pub(super) fn op_call_hidden(
        &mut self,
        fiber: &mut VmFiber,
        chunk: &Chunk,
        base: usize,
        pc: usize,
        [d, a, site]: [u16; 3],
    ) -> Result<(), Ctl> {
        let span = chunk.spans[pc - 1];
        let Site::Hidden { f, work } = &chunk.sites[usize::from(site)] else {
            return Err(self.internal(fiber, span, "a call without its function"));
        };
        let at = base + usize::from(a);
        if let Some(b) = work
            && let Some(n) = colibri_core::work_of(*b, fiber.regs.get(at))
        {
            self.charge(fiber, span, n)?;
        }
        // A closure that is a leaf runs in a native loop; anything it cannot do alone is the
        // prelude's function below, from the start.
        if let Some(
            b @ (colibri_check::hir::Builtin::ListMap
            | colibri_check::hir::Builtin::ListFilter
            | colibri_check::hir::Builtin::ListAny
            | colibri_check::hir::Builtin::ListAll
            | colibri_check::hir::Builtin::ListFind
            | colibri_check::hir::Builtin::ListFindIndex
            | colibri_check::hir::Builtin::ListFold),
        ) = work
            && self.leaf_hof(fiber, base, a, d, *b)?
        {
            return Ok(());
        }
        let callee = self.callee_chunk(fiber, chunk, pc, *f)?;
        // No depth check against the limit: the built-in adds no visible call, and the closure it
        // calls is checked by `push_call` and `enter_with`. This only bounds the hidden frames.
        if fiber.frames.len() >= 2 * self.max_depth + 64 {
            return Err(self.internal(fiber, span, "the prelude's frames outgrew the call limit"));
        }
        if callee.verified_len == 0 {
            return Err(self.unrunnable(fiber, chunk, pc));
        }
        fiber.hidden += usize::from(callee.hidden);
        let need = at + callee.nregs as usize;
        if fiber.regs.len() < need {
            fiber.regs.resize(need, Value::Unit);
        }
        fiber.frames.push(Frame {
            chunk: callee,
            pc: 0,
            base: at as u32,
            ret: (base + usize::from(d)) as u32,
            kind: FrameKind::Colibri,
            noted: None,
            temps_mark: fiber.temps.len() as u32,
        });
        Ok(())
    }

    /// The intrinsics that are not instructions of their own.
    #[inline(never)]
    fn run_intrinsic(
        &mut self,
        fiber: &mut VmFiber,
        which: &colibri_check::hir::Intrinsic,
        args: std::ops::Range<usize>,
        span: colibri_syntax::Span,
    ) -> Eval {
        use colibri_check::hir::Intrinsic;
        match which {
            Intrinsic::Panic => {
                let arg = std::mem::replace(&mut fiber.regs[args.start], Value::Unit);
                let result = self.error_intrinsic(fiber, which, &arg, span);
                self.release(arg);
                result
            }
            Intrinsic::Assert | Intrinsic::AssertEq => {
                let Some(values) = take_args(fiber, args) else {
                    return Err(self.internal(fiber, span, "ill-typed assertion"));
                };
                self.assertion(fiber, which, values, span)
            }
            Intrinsic::Ptr(op) => {
                let Some(values) = take_args(fiber, args) else {
                    return Err(self.internal(
                        fiber,
                        span,
                        "a pointer method with too many arguments",
                    ));
                };
                self.ptr_intrinsic(fiber, op, values, span)
            }
            // The check before the loop of `wait_until`: may this code pause?
            Intrinsic::WaitUntil => {
                self.pause_context(fiber, span, "wait_until")?;
                // A coroutine that is being cancelled (in a `defer`) does not even ask when its
                // pauses are not allowed (`DEFERS_PAUSE`); otherwise its pause is the loop's.
                if fiber.state.cancelling && !colibri_core::sched::DEFERS_PAUSE {
                    return Err(Ctl::Cancel);
                }
                Ok(Value::Unit)
            }
            Intrinsic::TaskTick => match fiber.regs[args.start] {
                Value::Float(dt) => self.task_tick(fiber, dt, span),
                _ => Err(self.internal(fiber, span, "ill-typed tick")),
            },
            Intrinsic::NewCoGroup => {
                Ok(self.new_scheduler_object(colibri_check::types::COGROUP_TYPE))
            }
            Intrinsic::NewSignal => {
                Ok(self.new_scheduler_object(colibri_check::types::SIGNAL_TYPE))
            }
            Intrinsic::TaskRun => {
                let f = std::mem::replace(&mut fiber.regs[args.start], Value::Unit);
                self.task_run(fiber, f, span)
            }
            Intrinsic::NewChannel => self.new_channel(fiber, args, span),
            Intrinsic::NewShared => self.new_shared(fiber, args, span),
            Intrinsic::NewMutex => self.new_mutex(fiber, args, span),
            Intrinsic::HostAlive => Ok(Value::Bool(match &fiber.regs[args.start] {
                Value::Host(r) => self.core.host_alive(r.index, r.generation),
                _ => false,
            })),
            Intrinsic::ErrorIs(_)
            | Intrinsic::ErrorAs(_)
            | Intrinsic::DynIs(_)
            | Intrinsic::DynAs(_) => {
                let arg = fiber.regs[args.start].clone();
                let result = self.error_intrinsic(fiber, which, &arg, span);
                self.release(arg);
                result
            }
            Intrinsic::Compare => {
                if args.len() != 2 {
                    return Err(self.internal(fiber, span, "ill-typed `compare`"));
                }
                let values = [
                    fiber.regs[args.start].clone(),
                    fiber.regs[args.start + 1].clone(),
                ];
                self.compare_values(fiber, values, span)
            }
            Intrinsic::Convert { from, to } => num::convert(*from, *to, &fiber.regs[args.start])
                .map_err(|msg| self.panic(fiber, span, msg)),
            Intrinsic::NumMethod(m, n) => {
                num::method(*m, *n, &fiber.regs[args], self.core.none_ref())
                    .map_err(|msg| self.panic(fiber, span, msg))
            }
            Intrinsic::Math(f) => match &fiber.regs[args] {
                [Value::Float(x)] => Ok(Value::Float(num::math(*f, *x, *x))),
                [Value::Float(x), Value::Float(y)] => Ok(Value::Float(num::math(*f, *x, *y))),
                _ => Err(self.internal(fiber, span, "an ill-typed math function")),
            },
            _ => Err(self.internal(fiber, span, "an intrinsic the compiler does not emit")),
        }
    }
}

/// The argument registers of an intrinsic that takes at most two, moved out of the register
/// window (a missing second argument is `Unit`): an array on the stack, where a `Vec` would
/// allocate on every call. `None` for more than two.
#[inline]
fn take_args(fiber: &mut VmFiber, args: std::ops::Range<usize>) -> Option<[Value; 2]> {
    if args.len() > 2 {
        return None;
    }
    let mut values = [Value::Unit, Value::Unit];
    for (slot, i) in values.iter_mut().zip(args) {
        *slot = std::mem::replace(&mut fiber.regs[i], Value::Unit);
    }
    Some(values)
}
