//! `Machine::quiesce`: the one mechanism that clears the stale registers of the main fiber
//! (real-time design 8.3, "Stale registers", rev 5c V7).
//!
//! A call into Colibri that returned leaves the callee's register window as it was: `pop_frame`
//! does not clear it, and `fiber.temps` may hold what a built-in kept across user code. A
//! `make` that builds its fields through locals therefore leaves clones of graph objects in
//! registers above the entry frame, and the activate-time ownership walk (strong count equals
//! the edges inside the graph) would refuse every such graph. `quiesce` drops those values, on
//! the main thread, before the walk.

use std::fmt;

use colibri_core::prelude::*;
use colibri_core::value::Value;

use crate::fiber::{VmFiber, is_scalar_value};
use crate::machine::Machine;

/// What one [`Machine::quiesce`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QuiesceReport {
    /// How many sweeps of the registers it took: the last one found nothing to drop, so this is
    /// at least 1 (and at least 2 when anything was dropped).
    pub passes: u32,
    /// How many values the sweeps dropped (registers and held temporaries that were not scalars).
    pub dropped: usize,
}

/// Why `quiesce` did not run: the machine is not idle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuiesceError {
    /// A Colibri frame is live on the fiber: clearing the registers would clear live ones.
    FramesLive { frames: usize },
    /// An entry from the host is running (the call came from inside one).
    EntryRunning,
}

impl fmt::Display for QuiesceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            QuiesceError::FramesLive { frames } => write!(
                f,
                "quiesce needs an idle machine, but {frames} Colibri frame(s) are live (it is \
                 called by the host between entries, never from inside Colibri code)"
            ),
            QuiesceError::EntryRunning => write!(
                f,
                "quiesce needs an idle machine, but an entry from the host is running"
            ),
        }
    }
}

impl std::error::Error for QuiesceError {}

impl Machine {
    /// Clears the dead register windows and the held temporaries of `fiber`, the machine's main
    /// fiber, so that no stale register holds a reference to an object.
    ///
    /// **Precondition:** no Colibri frame is live on the fiber and no entry from the host is
    /// running; the host calls this between top-level entries. A violation is a panic in a debug
    /// build and a [`QuiesceError`] in a release build (otherwise the sweep would clear live
    /// registers).
    ///
    /// **Not re-entrant, repeats until quiet:** dropping a value can run a `Drop` hook, which is
    /// Colibri code that pushes frames and may leave registers behind. So the sweep repeats until
    /// a pass drops nothing; nothing runs after the last pass. A hook runs inside the entry that
    /// `release_in_entry` opens; calling `quiesce` from a hook is a precondition violation (an
    /// entry is running).
    ///
    /// **Guarantee:** when it returns `Ok`, every register of the fiber and every held temporary
    /// is a scalar or `()`. It does not touch other fibers (a suspended coroutine's registers are
    /// live, not stale), the globals, or anything the host holds.
    pub fn quiesce(&mut self, fiber: &mut VmFiber) -> Result<QuiesceReport, QuiesceError> {
        let violation = if !fiber.frames.is_empty() || fiber.entries != 0 {
            Some(QuiesceError::FramesLive {
                frames: fiber.frames.len(),
            })
        } else if self.core.entry_depth() > 0 {
            Some(QuiesceError::EntryRunning)
        } else {
            None
        };
        if let Some(e) = violation {
            if cfg!(debug_assertions) {
                panic!("{e}");
            }
            return Err(e);
        }
        let mut report = QuiesceReport::default();
        loop {
            report.passes += 1;
            let dropped = self.sweep(fiber);
            report.dropped += dropped;
            if dropped == 0 {
                return Ok(report);
            }
        }
    }

    /// One pass: takes every non-scalar register and held temporary out and releases it.
    fn sweep(&mut self, fiber: &mut VmFiber) -> usize {
        let mut dropped = 0;
        let mut i = 0;
        // The length is read again each time: a release may run code, though on another fiber.
        while i < fiber.regs.len() {
            if !is_scalar_value(&fiber.regs[i]) {
                let v = std::mem::replace(&mut fiber.regs[i], Value::Unit);
                dropped += 1;
                self.release_in_entry(v);
            }
            i += 1;
        }
        while let Some(v) = fiber.temps.pop() {
            dropped += 1;
            self.release_in_entry(v);
        }
        dropped
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::rc::Rc;

    use colibri_check::hir::FnId;
    use colibri_core::value::Value;

    use super::*;
    use crate::source::check_source;

    const SRC: &str = r#"
let mut drops = 0
class Hooked { n: int }
impl Drop for Hooked {
    fn drop(self) { drops += 1 }
}
class Plain { n: int }
fn hooked() -> Hooked { return Hooked { n: 1 } }
fn plain() -> Plain { return Plain { n: 1 } }
fn drops_seen() -> int { return drops }
fn shout() { print("x") }
"#;

    fn setup() -> (Machine, VmFiber, colibri_check::hir::Program) {
        let (program, _) = check_source(SRC).expect("the program checks");
        let mut m = Machine::new(Box::new(std::io::sink()), 1000);
        m.load(&program);
        let mut fiber = VmFiber::new();
        m.run_module(&mut fiber).expect("the module runs");
        (m, fiber, program)
    }

    fn call(
        m: &mut Machine,
        fiber: &mut VmFiber,
        p: &colibri_check::hir::Program,
        f: &str,
    ) -> Value {
        let id: FnId = p.fn_by_name(f).expect("the function exists");
        m.call(fiber, id, Vec::new()).expect("the call runs")
    }

    fn non_scalar(fiber: &VmFiber) -> usize {
        fiber
            .regs
            .iter()
            .chain(fiber.temps.iter())
            .filter(|v| !is_scalar_value(v))
            .count()
    }

    #[test]
    fn an_idle_machine_with_nothing_stale_reports_one_quiet_pass() {
        let (mut m, mut fiber, _) = setup();
        let r = m.quiesce(&mut fiber).expect("idle");
        assert_eq!(
            r,
            QuiesceReport {
                passes: 1,
                dropped: 0
            }
        );
    }

    #[test]
    fn it_drops_what_dead_registers_and_held_temporaries_still_hold() {
        let (mut m, mut fiber, p) = setup();
        let obj = call(&mut m, &mut fiber, &p, "plain");
        let Value::Obj(rc) = &obj else { panic!() };
        fiber.regs.resize(6, Value::Unit);
        fiber.regs[4] = obj.clone();
        fiber.temps.push(obj.clone());
        assert_eq!(Rc::strong_count(rc), 3);
        assert_eq!(non_scalar(&fiber), 2);
        let r = m.quiesce(&mut fiber).expect("idle");
        assert_eq!(non_scalar(&fiber), 0);
        assert_eq!(Rc::strong_count(rc), 1, "only ours is left");
        // Two values, and a second pass that found nothing: it repeats until a pass is quiet.
        assert_eq!(
            r,
            QuiesceReport {
                passes: 2,
                dropped: 2
            }
        );
        m.release_in_entry(obj);
    }

    #[test]
    fn what_a_stale_register_held_last_dies_through_the_machine_and_its_hook_runs() {
        let (mut m, mut fiber, p) = setup();
        let obj = call(&mut m, &mut fiber, &p, "hooked");
        fiber.regs.resize(3, Value::Unit);
        fiber.regs[2] = obj;
        let Value::Int(before) = call(&mut m, &mut fiber, &p, "drops_seen") else {
            panic!()
        };
        assert_eq!(before, 0);
        m.quiesce(&mut fiber).expect("idle");
        let Value::Int(after) = call(&mut m, &mut fiber, &p, "drops_seen") else {
            panic!()
        };
        assert_eq!(
            after, 1,
            "the last reference was the register's: the hook ran once"
        );
    }

    #[test]
    fn it_refuses_to_run_with_a_frame_live() {
        let (mut m, mut fiber, p) = setup();
        let seen: Rc<RefCell<Option<Result<QuiesceReport, QuiesceError>>>> = Rc::default();
        let panicked = Rc::new(std::cell::Cell::new(false));
        {
            let (seen, panicked) = (Rc::clone(&seen), Rc::clone(&panicked));
            m.print_hook = Some(Rc::new(move |m: &mut Machine, fiber: &mut VmFiber| {
                // `shout` is running: its window is live, and so is the host's entry.
                match catch_unwind(AssertUnwindSafe(|| m.quiesce(fiber))) {
                    Ok(r) => *seen.borrow_mut() = Some(r),
                    Err(_) => panicked.set(true),
                }
            }));
        }
        call(&mut m, &mut fiber, &p, "shout");
        if cfg!(debug_assertions) {
            assert!(panicked.get(), "a debug build panics on the violation");
            assert!(seen.borrow().is_none());
        } else {
            assert!(!panicked.get());
            assert!(matches!(
                *seen.borrow(),
                Some(Err(
                    QuiesceError::FramesLive { .. } | QuiesceError::EntryRunning
                ))
            ));
        }
        // The refusal changed nothing: the machine is idle again and quiesces.
        m.print_hook = None;
        assert!(m.quiesce(&mut fiber).is_ok());
    }

    #[test]
    fn it_refuses_while_the_fiber_is_inside_an_entry_of_its_own() {
        let (mut m, mut fiber, _p) = setup();
        // A host entry the fiber counts as running (what a call in progress leaves).
        fiber.entries = 1;
        let r = catch_unwind(AssertUnwindSafe(|| m.quiesce(&mut fiber)));
        fiber.entries = 0;
        if cfg!(debug_assertions) {
            assert!(r.is_err(), "a debug build panics on the violation");
        } else {
            assert_eq!(r.unwrap(), Err(QuiesceError::FramesLive { frames: 0 }));
        }
        assert!(m.quiesce(&mut fiber).is_ok());
    }
}
