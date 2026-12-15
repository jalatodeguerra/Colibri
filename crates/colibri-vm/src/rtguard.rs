//! The audit guard of `colibri test --realtime` (real-time design 6.4): a call from ordinary code
//! into a `@realtime` function is made inside a window the host can see the two ends of, so that
//! it can count what the call allocates and compare it with the compiled code.
//!
//! **How the call is found without a check on the hot path.** Every call of a Colibri function
//! (a direct call, an interface call, a call of a function value) ends in `push_call_with`, which
//! already refuses a callee whose `verified_len` is not above the start pc. With a guard
//! installed (`Machine::set_rt_guard`, before the program is loaded) the slot of each `@realtime`
//! function holds a *stub* instead: the same chunk with `verified_len` 0, which the dispatch loop
//! never runs, and the real chunk sits beside it (`Slot::real`). A call of the stub takes the
//! refusal branch, which is cold and is where this module is. Nothing is added to the path of a
//! call that is not to a guarded function, and with no guard installed no function has a stub, so
//! a run that does not audit executes what it did before.
//!
//! **What the window is.** The call is made in place (the callee's registers are the caller's
//! argument registers, as in any call) but in a dispatch loop of its own, started as a call from
//! Rust is, so that its end is a place this code runs: `before` runs after the callee's frame has
//! been checked and pushed and `after` runs once the frame is gone. The arguments are not copied,
//! so the reference counts and the copy-on-write behaviour the callee sees are those of a call
//! that is not audited, and the caller still releases them, outside the window. A call made *by*
//! `@realtime` code is not audited again: the window of the outermost one covers it.

use std::rc::Rc;

use colibri_check::hir::FnId;
use colibri_core::ctl::Ctl;
use colibri_core::prelude::*;
use colibri_core::value::Value;
use colibri_syntax::Span;

use crate::bytecode::Chunk;
use crate::fiber::{FrameKind, VmFiber};
use crate::machine::Machine;

/// A call of a `@realtime` function from code that is not `@realtime`.
pub struct RtCall<'a> {
    /// The function.
    pub function: FnId,
    /// The call site in the caller.
    pub site: Span,
    /// The arguments, as the caller put them (`before`: the values the call starts with; in
    /// `after` they are what the callee left in its parameters, so a host that needs the
    /// originals copies them in `before`).
    pub args: &'a [Value],
}

/// How an audited call ended.
pub enum RtResult<'a> {
    /// It returned this value.
    Returned(&'a Value),
    /// It panicked (a fault of the function: the test fails with it): the message and the trace,
    /// the function that faulted first.
    Panicked(&'a colibri_core::ctl::PanicInfo),
    /// The coroutine was cancelled.
    Cancelled,
}

/// What the host does around an audited call (`colibri test --realtime`). None of them may call
/// into the machine.
pub trait RtHooks {
    /// Before anything of the call is made, with the arguments as the caller put them. Whatever
    /// the host needs to keep of them (a copy for a second run) it takes here. `Err(message)`
    /// refuses the call: it is not made and the caller panics with `message` at the call site.
    fn before(&self, call: &RtCall<'_>) -> Result<(), String>;
    /// The window opens: called when the callee's frame is in place, right before its first
    /// instruction. The last thing it does is start whatever it measures with. The machine has
    /// made room for the call (stack, frames, argument buffers), so that a measurement does not
    /// see the interpreter grow.
    fn start(&self);
    /// The window closes: called right after the callee ended, however it ended, with the first
    /// thing it does being to stop what `start` started. `Some(message)` makes the call a panic
    /// of the caller at the call site, in place of the callee's own panic if it had one (the
    /// message should carry it).
    fn after(&self, call: &RtCall<'_>, result: RtResult<'_>) -> Option<String>;
}

/// The guard of a machine: the hooks and, by function id, which functions are `@realtime`.
pub(crate) struct RtGuard {
    pub hooks: Rc<dyn RtHooks>,
    pub realtime: Vec<bool>,
    /// The frames of host calls and the argument buffers have been made (see `prime`).
    pub primed: bool,
}

/// Room kept ahead of an audited call, so that the call's own growth of the stacks (a frame, a
/// window of registers) is not an allocation inside the window: it is made before it starts.
const ROOM_REGS: usize = 4096;
const ROOM_FRAMES: usize = 256;
/// The argument buffers made ahead (the longest argument list of a host call they serve).
const PRIMED_ARG_BUFS: usize = 8;
const PRIMED_ARG_LEN: usize = 8;

impl Machine {
    /// Makes what a host call makes the first time it is made: the frame chunk of each host
    /// function and a few argument buffers, so that the first call of a host function from a
    /// `@realtime` function is not the one that allocates them. Once.
    fn prime(&mut self) {
        if self.rt_guard.as_ref().is_none_or(|g| g.primed) {
            return;
        }
        for i in 0..self.core.host.bodies.len() {
            let body = Rc::clone(&self.core.host.bodies[i]);
            let _ = self.shim(colibri_check::hir::HostFnId(i as u32), &body);
        }
        for _ in 0..PRIMED_ARG_BUFS {
            let mut buf = Vec::with_capacity(PRIMED_ARG_LEN);
            buf.push(Value::Unit);
            buf.clear();
            self.keep_arg_buf(buf);
        }
        if let Some(g) = &mut self.rt_guard {
            g.primed = true;
        }
    }

    /// Installs the hooks of `colibri test --realtime`. It takes effect for the next program
    /// that is loaded (the stubs are made when a function's chunk is compiled): call it before
    /// `load`. Without the `native` tier, which would run a hot function as machine code the
    /// hooks cannot see the inside of, the machine should be in [`crate::NativeMode::Off`].
    pub fn set_rt_guard(&mut self, hooks: Option<Rc<dyn RtHooks>>) {
        self.rt_guard = hooks.map(|hooks| {
            Box::new(RtGuard {
                hooks,
                realtime: Vec::new(),
                primed: false,
            })
        });
    }

    /// Whether function `f` is guarded: `@realtime`, with a guard installed.
    pub(crate) fn is_guarded(&self, f: FnId) -> bool {
        self.rt_guard
            .as_ref()
            .is_some_and(|g| g.realtime.get(f.0 as usize).copied().unwrap_or(false))
    }

    /// The refusal branch of `push_call_with`, for a callee whose `verified_len` is 0: a call of
    /// a guarded function (see the module documentation) or a frame that cannot be run.
    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_call_unverified(
        &mut self,
        fiber: &mut VmFiber,
        callee: Rc<Chunk>,
        new_base: usize,
        ret: usize,
        caller: &Chunk,
        pc: usize,
        captures: Option<&colibri_core::closure::ClosureObj>,
    ) -> Result<(), Ctl> {
        let Some(f) = callee.fn_id.filter(|f| self.is_guarded(*f)) else {
            return Err(self.unrunnable(fiber, caller, pc));
        };
        let Some(real) = self.fns[f.0 as usize].real.get().map(Rc::clone) else {
            return Err(self.unrunnable(fiber, caller, pc));
        };
        // A call made by `@realtime` code is inside a window already.
        if caller.fn_id.is_some_and(|c| self.is_guarded(c)) {
            return self.push_call(fiber, real, new_base, ret, caller, pc);
        }
        let nparams = usize::from(real.nparams);
        let site = caller.spans[pc - 1];
        let hooks = Rc::clone(&self.rt_guard.as_ref().expect("a guard").hooks);
        // Room first (the arguments are in their registers already), then the host's say.
        fiber.regs.reserve(ROOM_REGS);
        fiber.frames.reserve(ROOM_FRAMES);
        fiber.temps.reserve(ROOM_FRAMES);
        fiber.holds.reserve(ROOM_FRAMES);
        self.prime();
        let args_at = new_base..new_base + nparams;
        if let Err(message) = hooks.before(&RtCall {
            function: f,
            site,
            args: &fiber.regs[args_at],
        }) {
            return Err(self.panic(fiber, site, message));
        }
        // The frame, with the checks of any call (depth, budget): a refusal is the caller's.
        self.push_call_with(fiber, real, new_base, ret, caller, pc, captures)?;
        // What the dispatch loop does at the end of the callee: it returns to Rust.
        if let Some(top) = fiber.frames.last_mut() {
            top.kind = FrameKind::NativeEntry;
        }
        fiber.entries += 1;
        let holds_mark = fiber.holds.len();
        hooks.start();
        let result = self.run(fiber);
        // The first thing after the call: the window ends before anything else is done.
        let call = RtCall {
            function: f,
            site,
            args: &[],
        };
        let verdict = match &result {
            Ok(v) => hooks.after(&call, RtResult::Returned(v)),
            Err(Ctl::Panic(info)) => hooks.after(&call, RtResult::Panicked(info)),
            Err(Ctl::Cancel) => hooks.after(&call, RtResult::Cancelled),
        };
        fiber.holds.truncate(holds_mark);
        fiber.entries -= 1;
        let result = self.fold_hook_panics(result);
        match (result, verdict) {
            (Ok(v), None) => {
                Self::put_reg(fiber, ret, v);
                Ok(())
            }
            (Ok(v), Some(message)) => {
                self.release(v);
                Err(self.panic(fiber, site, message))
            }
            (Err(Ctl::Panic(_)), Some(message)) => Err(self.panic(fiber, site, message)),
            (Err(ctl), _) => Err(ctl),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use colibri_check::hir::Program;
    use colibri_core::ctl::PanicInfo;

    use super::*;
    use crate::source::check_source;

    /// Records what the machine tells it; `verdict` is what `after` answers.
    #[derive(Default)]
    struct Recorder {
        events: RefCell<Vec<String>>,
        verdict: RefCell<Option<String>>,
        refuse: RefCell<Option<String>>,
        names: RefCell<Vec<String>>,
    }

    impl RtHooks for Recorder {
        fn before(&self, call: &RtCall<'_>) -> Result<(), String> {
            let name = self.names.borrow()[call.function.0 as usize].clone();
            let args: Vec<String> = call
                .args
                .iter()
                .map(|a| match a {
                    Value::Int(i) => i.to_string(),
                    _ => "..".to_string(),
                })
                .collect();
            self.events
                .borrow_mut()
                .push(format!("before {name}({})", args.join(", ")));
            self.refuse.borrow().clone().map_or(Ok(()), Err)
        }
        fn start(&self) {
            self.events.borrow_mut().push("start".to_string());
        }
        fn after(&self, call: &RtCall<'_>, result: RtResult<'_>) -> Option<String> {
            let name = self.names.borrow()[call.function.0 as usize].clone();
            let how = match result {
                RtResult::Returned(Value::Int(i)) => format!("returned {i}"),
                RtResult::Returned(_) => "returned a value".to_string(),
                RtResult::Panicked(info) => format!("panicked {}", info.message),
                RtResult::Cancelled => "cancelled".to_string(),
            };
            self.events.borrow_mut().push(format!("after {name} {how}"));
            self.verdict.borrow().clone()
        }
    }

    const SRC: &str = "
@realtime
fn add(a: int, b: int) -> int => a + b
@realtime
fn twice(a: int) -> int => add(a, a)
@realtime
fn inverse(a: int) -> int => 100 / a
interface Gain {
    @realtime
    fn apply(self, x: int) -> int
}
class Double {}
impl Gain for Double {
    @realtime
    fn apply(self, x: int) -> int => twice(x)
}
fn plain(a: int) -> int => twice(a) + 1
fn dividing(a: int) -> int => inverse(a) + 1
fn through(g: Gain, a: int) -> int => g.apply(a)
fn by_value(a: int) -> int {
    let f = twice
    return f(a)
}
fn make() -> Gain => Double {}
";

    struct Rig {
        m: Machine,
        fiber: VmFiber,
        rec: Rc<Recorder>,
        program: Program,
    }

    fn rig(guard: bool) -> Rig {
        let (program, _) = check_source(SRC).expect("the program checks");
        let rec = Rc::new(Recorder::default());
        *rec.names.borrow_mut() = program.fns.iter().map(|f| f.name.clone()).collect();
        let mut m = Machine::new(Box::new(std::io::sink()), 1000);
        m.set_native(crate::machine::NativeMode::Off);
        if guard {
            m.set_rt_guard(Some(rec.clone()));
        }
        m.load(&program);
        Rig {
            m,
            fiber: VmFiber::new(),
            rec,
            program,
        }
    }

    impl Rig {
        fn call(&mut self, f: &str, args: Vec<Value>) -> Result<Value, Box<PanicInfo>> {
            let id = self.program.fn_by_name(f).expect("the function exists");
            self.m.call(&mut self.fiber, id, args)
        }
        fn events(&self) -> Vec<String> {
            self.rec.events.borrow().clone()
        }
    }

    fn int(v: Result<Value, Box<PanicInfo>>) -> i64 {
        match v {
            Ok(Value::Int(i)) => i,
            other => panic!("not an int: {other:?}"),
        }
    }

    #[test]
    fn a_call_from_plain_code_is_audited_once_and_a_realtime_callee_is_inside_its_window() {
        let mut r = rig(true);
        let got = r.call("plain", vec![Value::Int(3)]);
        assert_eq!(int(got), 7);
        // `twice` calls `add`: one window, around `twice`.
        assert_eq!(
            r.events(),
            ["before twice(3)", "start", "after twice returned 6"]
        );
    }

    #[test]
    fn an_entry_from_rust_into_a_realtime_function_is_not_audited() {
        // Only a call made by code that is not `@realtime` is: the entry runs the function
        // itself, and a host that wants one audited calls it from a function of the program.
        let mut r = rig(true);
        let got = r.call("twice", vec![Value::Int(4)]);
        assert_eq!(int(got), 8);
        assert!(r.events().is_empty());
    }

    #[test]
    fn an_interface_call_and_a_call_of_a_function_value_are_audited_too() {
        let mut r = rig(true);
        let g = r.call("make", vec![]).expect("makes");
        let got = r.call("through", vec![g, Value::Int(5)]);
        assert_eq!(int(got), 10);
        assert_eq!(
            r.events(),
            [
                "before Double.apply(.., 5)",
                "start",
                "after Double.apply returned 10"
            ]
        );
        r.rec.events.borrow_mut().clear();
        let got = r.call("by_value", vec![Value::Int(6)]);
        assert_eq!(int(got), 12);
        assert_eq!(
            r.events(),
            ["before twice(6)", "start", "after twice returned 12"]
        );
    }

    #[test]
    fn a_verdict_makes_the_call_a_panic_of_the_caller_at_the_call_site() {
        let mut r = rig(true);
        *r.rec.verdict.borrow_mut() = Some("no allocation please".to_string());
        let err = r
            .call("plain", vec![Value::Int(3)])
            .expect_err("the verdict");
        assert_eq!(err.message, "no allocation please");
        // The panic is the caller's: `plain` is the top of the trace, not `twice`.
        assert_eq!(err.stack[0].function, "plain");
    }

    #[test]
    fn a_fault_of_the_callee_goes_through_and_the_hooks_see_it() {
        let mut r = rig(true);
        let err = r
            .call("dividing", vec![Value::Int(0)])
            .expect_err("a division by zero");
        assert_eq!(err.message, "division by zero");
        assert_eq!(err.stack[0].function, "inverse");
        assert_eq!(
            r.events(),
            [
                "before inverse(0)",
                "start",
                "after inverse panicked division by zero"
            ]
        );
    }

    #[test]
    fn a_verdict_on_a_fault_replaces_the_callees_panic_at_the_call_site() {
        let mut r = rig(true);
        *r.rec.verdict.borrow_mut() = Some("the hook has the last word".to_string());
        let err = r
            .call("dividing", vec![Value::Int(0)])
            .expect_err("a division by zero");
        assert_eq!(err.message, "the hook has the last word");
        assert_eq!(err.stack[0].function, "dividing");
    }

    #[test]
    fn a_refused_call_is_not_made_and_panics_at_the_call_site() {
        let mut r = rig(true);
        *r.rec.refuse.borrow_mut() = Some("not compilable".to_string());
        let err = r.call("plain", vec![Value::Int(3)]).expect_err("refused");
        assert_eq!(err.message, "not compilable");
        assert_eq!(err.stack[0].function, "plain");
        // Nothing of the callee ran: no window.
        assert_eq!(r.events(), ["before twice(3)"]);
        // And the machine goes on.
        *r.rec.refuse.borrow_mut() = None;
        r.rec.events.borrow_mut().clear();
        assert_eq!(int(r.call("plain", vec![Value::Int(1)])), 3);
    }

    #[test]
    fn the_machine_goes_on_after_a_faulted_call() {
        let mut r = rig(true);
        r.call("dividing", vec![Value::Int(0)]).expect_err("faults");
        r.rec.events.borrow_mut().clear();
        let got = r.call("dividing", vec![Value::Int(4)]);
        assert_eq!(int(got), 26);
        assert_eq!(
            r.events(),
            ["before inverse(4)", "start", "after inverse returned 25"]
        );
    }

    #[test]
    fn without_a_guard_no_function_has_a_stub() {
        let mut r = rig(false);
        let got = r.call("plain", vec![Value::Int(3)]);
        assert_eq!(int(got), 7);
        assert!(r.events().is_empty());
        for (i, slot) in r.m.fns.iter().enumerate() {
            let chunk =
                r.m.chunk_of(FnId(i as u32))
                    .expect("a slot")
                    .expect("compiles");
            assert!(slot.real.get().is_none(), "fn {i} has a stub");
            assert!(chunk.verified_len > 0, "fn {i} is verified");
        }
    }

    #[test]
    fn a_guarded_function_has_a_stub_that_is_never_run_and_a_body_that_is() {
        let r = rig(true);
        let id = r.program.fn_by_name("twice").expect("twice");
        let slot = &r.m.fns[id.0 as usize];
        let stub = slot.chunk(Some(id), &r.m.env).expect("compiles");
        assert_eq!(stub.verified_len, 0);
        let real = slot.real.get().expect("the body");
        assert!(real.verified_len > 0);
        assert_eq!(stub.code.len(), real.code.len());
    }
}
