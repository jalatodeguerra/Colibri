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
//! `@realtime` code is not audited again: the window of the outermost one covers it, and so is any
//! call made while a window is open (a `Drop` hook or a host function that calls back, inside the
//! function), so that windows never nest.
//!
//! **Calls that do not go through a call instruction.** The core and host functions call
//! Colibri functions from Rust: an operator of a bounded type parameter, the `Eq`, `Hash`,
//! `Compare` or `Show` method of a deep comparison or a conversion, a host function's callback,
//! the start of a coroutine (`go f(x)`). Those find the body, not the stub, and come here through
//! [`Machine::enter_guarded`] (a branch on `rt_guard` in those entries, which are not the hot
//! path of a call). Only an entry of the host itself (`Machine::call`, how a test is run) is not
//! audited.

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
    /// The arguments, as the caller put them (in `before`: the values the call starts with;
    /// `after` gets none, so a host that needs the originals copies them in `before`).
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
    /// A window is open: a call into a guarded function now is inside it and is not audited
    /// again (one window at a time; `start` and `after` do not nest).
    pub open: bool,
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
                open: false,
            })
        });
    }

    /// Whether function `f` is guarded: `@realtime`, with a guard installed.
    pub(crate) fn is_guarded(&self, f: FnId) -> bool {
        self.rt_guard
            .as_ref()
            .is_some_and(|g| g.realtime.get(f.0 as usize).copied().unwrap_or(false))
    }

    /// Whether a window is open (a call into a guarded function now is inside one).
    fn window_open(&self) -> bool {
        self.rt_guard.as_ref().is_some_and(|g| g.open)
    }

    fn set_window(&mut self, open: bool) {
        if let Some(g) = &mut self.rt_guard {
            g.open = open;
        }
    }

    /// Room for the call and the host's shims, made before the window opens (see `ROOM_REGS`).
    fn room_for_window(&mut self, fiber: &mut VmFiber) {
        fiber.regs.reserve(ROOM_REGS);
        fiber.frames.reserve(ROOM_FRAMES);
        fiber.temps.reserve(ROOM_FRAMES);
        fiber.holds.reserve(ROOM_FRAMES);
        self.prime();
    }

    /// The window around one call: `start`, the nested dispatch loop of the callee's frame (on
    /// top, a `NativeEntry`), and `after`, which is given how it ended and answers with its
    /// verdict.
    fn run_window(
        &mut self,
        fiber: &mut VmFiber,
        hooks: &Rc<dyn RtHooks>,
        f: FnId,
        site: Span,
    ) -> (colibri_core::ctl::Eval, Option<String>) {
        self.set_window(true);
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
        self.set_window(false);
        (result, verdict)
    }

    /// What the call comes to with the host's verdict: a panic at the call site in place of the
    /// value or of the callee's own panic. A cancellation, and a panic of an exhausted budget
    /// (which the host must see as such), stay what they are.
    fn apply_verdict(
        &mut self,
        fiber: &mut VmFiber,
        site: Span,
        result: colibri_core::ctl::Eval,
        verdict: Option<String>,
    ) -> colibri_core::ctl::Eval {
        match (result, verdict) {
            (result, None) => result,
            (Ok(v), Some(message)) => {
                self.release(v);
                Err(self.panic(fiber, site, message))
            }
            (Err(Ctl::Panic(info)), Some(_)) if info.budget => Err(Ctl::Panic(info)),
            (Err(Ctl::Panic(_)), Some(message)) => Err(self.panic(fiber, site, message)),
            (Err(ctl), Some(_)) => Err(ctl),
        }
    }

    /// An entry from Rust that the core or a host function makes for the program (an operator of
    /// a bound, a deep comparison's method, a callback, a coroutine's start), with `chunk` the
    /// body of the function: audited like a call instruction's when the function is guarded and
    /// no window is open; otherwise [`Machine::enter_taking`]. Only reached with a guard
    /// installed.
    #[cold]
    #[inline(never)]
    pub(crate) fn enter_guarded(
        &mut self,
        fiber: &mut VmFiber,
        chunk: Rc<Chunk>,
        args: Vec<Value>,
        closure: Option<&colibri_core::closure::ClosureObj>,
        take_first: bool,
        site: Option<Span>,
    ) -> (colibri_core::ctl::Eval, Option<Value>) {
        let f = match chunk.fn_id {
            Some(f) if self.is_guarded(f) && !self.window_open() => f,
            _ => return self.enter_taking(fiber, chunk, args, closure, take_first),
        };
        let site = site
            .or_else(|| fiber.frames.last().map(crate::fiber::Frame::span))
            .unwrap_or(chunk.body.span);
        let hooks = Rc::clone(&self.rt_guard.as_ref().expect("a guard").hooks);
        self.room_for_window(fiber);
        if let Err(message) = hooks.before(&RtCall {
            function: f,
            site,
            args: &args,
        }) {
            self.release_all(args);
            return (Err(self.panic(fiber, site, message)), None);
        }
        // As `enter_taking`, with the window around the nested loop.
        let body = Rc::clone(&chunk.body);
        let nparams = chunk.nparams as usize;
        let base = match self.push_entry(fiber, chunk, args, closure) {
            Ok(base) => base,
            Err(refused) => return refused,
        };
        let holds_mark = fiber.holds.len();
        let (result, verdict) = self.run_window(fiber, &hooks, f, site);
        fiber.holds.truncate(holds_mark);
        let (result, receiver) = self.finish_entry(
            fiber,
            base,
            nparams,
            body.mutates_self || take_first,
            result,
        );
        (self.apply_verdict(fiber, site, result, verdict), receiver)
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
        // A call made by `@realtime` code, or made while a window is open, is inside a window
        // already.
        if self.window_open() || caller.fn_id.is_some_and(|c| self.is_guarded(c)) {
            return self.push_call_with(fiber, real, new_base, ret, caller, pc, captures);
        }
        let nparams = usize::from(real.nparams);
        let site = caller.spans[pc - 1];
        let hooks = Rc::clone(&self.rt_guard.as_ref().expect("a guard").hooks);
        // Room first (the arguments are in their registers already), then the host's say.
        self.room_for_window(fiber);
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
        let (result, verdict) = self.run_window(fiber, &hooks, f, site);
        fiber.holds.truncate(holds_mark);
        fiber.entries -= 1;
        let result = self.fold_hook_panics(result);
        let v = self.apply_verdict(fiber, site, result, verdict)?;
        Self::put_reg(fiber, ret, v);
        Ok(())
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
class P { x: int }
impl Eq for P {
    @realtime
    fn eq(self, o: P) -> bool => self.x == o.x
}
fn same_p(a: int, b: int) -> bool => P { x: a } == P { x: b }
@realtime
fn spin(n: int) -> int {
    let mut s = 0
    let mut i = 0
    while i < n {
        s += i % 7
        i += 1
    }
    return s
}
fn spinning(n: int) -> int => spin(n)
fn spawned(a: int) -> int {
    let co = go twice(a)
    return co.join()
}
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
    fn a_call_the_core_makes_for_the_program_is_audited_too() {
        // `==` of two objects runs the `Eq` impl from Rust (the deep comparison), which finds the
        // body and not the stub: it is audited through `enter_guarded`.
        let mut r = rig(true);
        let got = r.call("same_p", vec![Value::Int(2), Value::Int(2)]);
        assert!(matches!(got, Ok(Value::Bool(true))), "{got:?}");
        let events = r.events();
        assert_eq!(events.len(), 3, "{events:?}");
        assert!(events[0].starts_with("before P.eq("), "{events:?}");
        assert_eq!(events[1], "start");
        assert_eq!(events[2], "after P.eq returned a value");
        // A verdict there is a panic of the caller, as for a call instruction.
        *r.rec.verdict.borrow_mut() = Some("audited".to_string());
        let err = r
            .call("same_p", vec![Value::Int(1), Value::Int(2)])
            .expect_err("the verdict");
        assert_eq!(err.message, "audited");
        assert_eq!(err.stack[0].function, "same_p");
    }

    #[test]
    fn a_verdict_does_not_replace_the_panic_of_an_exhausted_budget() {
        // The host must see that the budget ran out (the test's limit, not the function's
        // doing): the verdict on such a call is dropped.
        use colibri_core::engine::Engine;
        let mut r = rig(true);
        *r.rec.verdict.borrow_mut() = Some("a verdict".to_string());
        r.m.core_mut().set_instruction_budget(Some(500));
        let err = r
            .call("spinning", vec![Value::Int(1_000_000)])
            .expect_err("out of budget");
        assert!(err.budget, "{}", err.message);
        assert_ne!(err.message, "a verdict");
        assert_eq!(
            r.events()[2],
            format!("after spin panicked {}", err.message)
        );
    }

    #[test]
    fn a_coroutine_that_starts_in_a_realtime_function_is_audited() {
        let mut r = rig(true);
        let got = r.call("spawned", vec![Value::Int(5)]);
        assert_eq!(int(got), 10);
        assert_eq!(
            r.events(),
            ["before twice(5)", "start", "after twice returned 10"]
        );
    }

    #[test]
    fn a_call_made_while_a_window_is_open_is_inside_it() {
        // Code that is not `@realtime` can run inside a window (a host function that calls back,
        // a `Drop` hook): a guarded call it makes opens no second window, whose `start` would
        // reset the counts of the first and whose `after` would stop them early.
        let mut r = rig(true);
        r.m.rt_guard.as_mut().expect("a guard").open = true;
        assert_eq!(int(r.call("plain", vec![Value::Int(3)])), 7);
        let same = r.call("same_p", vec![Value::Int(2), Value::Int(2)]);
        assert!(matches!(same, Ok(Value::Bool(true))), "{same:?}");
        assert!(r.events().is_empty(), "{:?}", r.events());
        r.m.rt_guard.as_mut().expect("a guard").open = false;
        assert_eq!(int(r.call("plain", vec![Value::Int(3)])), 7);
        assert_eq!(r.events().len(), 3);
    }

    #[test]
    fn a_patched_program_is_still_audited() {
        let mut r = rig(true);
        r.m.patch(&r.program).expect("the same declarations");
        assert_eq!(int(r.call("plain", vec![Value::Int(3)])), 7);
        assert_eq!(
            r.events(),
            ["before twice(3)", "start", "after twice returned 6"]
        );
    }

    #[test]
    fn a_breakpoint_in_a_guarded_function_stops_in_the_body_that_runs() {
        use crate::debug::Resume;
        use crate::debug_tests::{Setup, run_debug};
        const DEBUGGED: &str = "@realtime
fn double(x: int) -> int {
    let y = x * 2
    return y
}
fn main() {
    print(double(4))
}
";
        let (program, _) = check_source(DEBUGGED).expect("the program checks");
        let rec = Rc::new(Recorder::default());
        *rec.names.borrow_mut() = program.fns.iter().map(|f| f.name.clone()).collect();
        let hooks = Rc::clone(&rec);
        let mut setup = Setup::lines(&[3]);
        setup.on_machine = Some(Box::new(move |m: &mut Machine| {
            m.set_native(crate::machine::NativeMode::Off);
            m.set_rt_guard(Some(hooks));
        }));
        let run = run_debug(DEBUGGED, setup, |_, _, _| Resume::Continue);
        assert_eq!(run.out, "8\n");
        assert_eq!(run.seen.len(), 1, "{:#?}", run.seen);
        assert_eq!(run.seen[0].frames[0], ("double".to_string(), 3));
        assert_eq!(
            *rec.events.borrow(),
            ["before double(4)", "start", "after double returned 8"]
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
