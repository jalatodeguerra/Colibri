//! Test discovery and execution on a [`Vm`], plus unit tests.

use std::rc::Rc;

use colibri_check::hir::TestDef;
use colibri_check::types::VARIANT_ERR;
use colibri_core::value::Value as InterpValue;

use crate::ctx::panic_error;
use crate::error::Error;

use super::Vm;

/// A `test` block of the loaded program ([`Vm::tests`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TestInfo {
    /// What [`Vm::run_test`] takes: the index in [`Vm::tests`].
    pub id: usize,
    /// The name written after `test`.
    pub name: String,
    /// The module it is in: the file name without `.colibri` for the entry file, the dotted
    /// module path otherwise (`util.strings`, a dependency's name first).
    pub module: String,
    /// In the program's own modules, not in a dependency's.
    pub root: bool,
    /// The file (as diagnostics name it) and the 1-based line of the block.
    pub file: String,
    pub line: u32,
}

impl Vm {
    // ---- tests ----

    /// The `test "name" { .. }` blocks of the loaded program, in source order (the entry
    /// module's first). They include the ones in dependencies (`TestInfo::root` is false for
    /// those). Empty before a program is loaded. The index in the list is the id
    /// [`Vm::run_test`] takes. The ids are valid only until the program is loaded again (by a
    /// reload or a hook that reloads): list the tests again after that, or go by name.
    pub fn tests(&self) -> Vec<TestInfo> {
        self.test_infos(false)
    }

    /// The `test` blocks of script modules (a module of the package that nothing imports and
    /// that has top-level statements): they are checked but cannot run in a `colibri test` of
    /// the folder, since that would run the script's initialisers. The ids are not valid for
    /// [`Vm::run_test`].
    pub fn skipped_tests(&self) -> Vec<TestInfo> {
        self.test_infos(true)
    }

    fn test_infos(&self, skipped: bool) -> Vec<TestInfo> {
        let Some(program) = &self.program else {
            return Vec::new();
        };
        let list = if skipped {
            &program.skipped_tests
        } else {
            &program.tests
        };
        list.iter()
            .enumerate()
            .map(|(id, t)| self.test_info(id, t))
            .collect()
    }

    fn test_info(&self, id: usize, t: &TestDef) -> TestInfo {
        let sources = &self.sources;
        let known = sources.contains(t.span.file);
        TestInfo {
            id,
            name: t.name.clone(),
            module: t.module.clone(),
            root: t.root,
            file: if known {
                sources.name(t.span.file).to_string()
            } else {
                String::new()
            },
            line: if known {
                sources.line_col(t.span.file, t.span.start).0
            } else {
                0
            },
        }
    }

    /// Sets a function that [`Vm::run_test`] calls before each test, after the previous test's
    /// module values are released and before the test's own are initialised. A test gets fresh
    /// module state, but what the host keeps in the `Vm` (handles from [`Vm::insert`], state from
    /// [`Vm::insert_state`], host-side counters) carries over from test to test; this is where
    /// the host puts that back the way a test expects it. The function gets the `Vm` and the
    /// test about to run. It replaces an earlier one. It runs for tests only, not for `load_*`,
    /// `run_main` or calls of ordinary functions.
    ///
    /// The script's module values do not exist while the hook runs (they were just released), so
    /// a script function that reads one panics with "used before it is initialised". A
    /// [`Vm::run_test`] called from inside the hook runs without the hook. A hook that panics
    /// stays registered. A hook that reloads the program ([`Vm::reload_changed`]) makes
    /// `run_test` run the test with the same name (and module) in the new program, wherever it is
    /// listed now, or fail with [`Error::FnNotFound`] when it has no such test. The ids you took
    /// from [`Vm::tests`] before that are stale (the new program may list the tests in another
    /// order): with a hook that reloads, go through the tests by name, or list them again after
    /// each one:
    ///
    /// ```ignore
    /// let names: Vec<String> = vm.tests().into_iter().map(|t| t.name).collect();
    /// for name in names {
    ///     let id = vm.tests().iter().find(|t| t.name == name).map(|t| t.id);
    ///     if let Some(id) = id { vm.run_test(id)?; }
    /// }
    /// ```
    pub fn on_test_start(&mut self, hook: impl FnMut(&mut Vm, &TestInfo) + 'static) {
        self.test_start_hook = Some(Box::new(hook));
    }

    /// Runs one test (an id from [`Vm::tests`]) from a fresh state: the module-level values are
    /// released (their `Drop` hooks run) and initialised again, the test runs, and they are
    /// released again, so no test sees what another one did and `Drop` output belongs to the
    /// test that caused it. The top-level statements of the entry file are not run. The
    /// instruction budget (if set) is a fresh allotment for the initialisers, the test body and
    /// the clean-up each.
    ///
    /// `Ok(())` if the test body finished or returned `ok(())`. A panic (a failed `assert`, an
    /// arithmetic fault, a `panic(..)`, a failing initialiser) is [`Error::Panic`], a test that
    /// returns `err(e)` is [`Error::TestReturnedErr`], and running out of budget is
    /// [`Error::BudgetExhausted`]. The `Vm` stays usable for the next test.
    ///
    /// Call it on a `Vm` that [`Vm::load_tests`] loaded. After a normal `load_*` it works too,
    /// but it throws away the module state the load built, so do not call `run_main` or other
    /// functions afterwards on that `Vm`: after any test the module-level values are released.
    pub fn run_test(&mut self, id: usize) -> Result<(), Error> {
        let program = self.program.clone().ok_or(Error::NotLoaded)?;
        let def = program.tests.get(id).ok_or_else(|| Error::FnNotFound {
            name: format!("test #{id}"),
        })?;
        let mut f = def.f;
        self.engine.release_globals();
        if let Some(mut hook) = self.test_start_hook.take() {
            let info = self.test_info(id, def);
            // The hook goes back even when it panics (the panic then goes on), so later tests
            // still run with it.
            let called =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook(self, &info)));
            // The hook may have set a new one; that one wins.
            if self.test_start_hook.is_none() {
                self.test_start_hook = Some(hook);
            }
            if let Err(payload) = called {
                std::panic::resume_unwind(payload);
            }
            // The hook may have reloaded the program: look the test up again in the program that
            // is loaded now, by its name (an id counts positions, and the reload may have
            // added or removed a test before this one).
            let now = self.program.clone().ok_or(Error::NotLoaded)?;
            if !Rc::ptr_eq(&now, &program) {
                // A test name is unique within its module (a repeat is a load error).
                f = now
                    .tests
                    .iter()
                    .find(|t| t.name == info.name && t.module == info.module)
                    .ok_or_else(|| Error::FnNotFound {
                        name: format!(
                            "test #{id} `{}` (the `on_test_start` hook reloaded the program, which no longer has that test)",
                            info.name
                        ),
                    })?
                    .f;
                // A restart initialised the new program's module values; a test starts fresh.
                self.engine.release_globals();
            }
        }
        let outcome = match self.engine.run_initialisers() {
            Err(info) => Err(panic_error(self.engine.core(), *info)),
            Ok(()) => match self.engine.call(f, Vec::new()) {
                Err(info) => Err(panic_error(self.engine.core(), *info)),
                Ok(value) => {
                    let failed = match &value {
                        InterpValue::Enum(e) if e.variant == VARIANT_ERR => {
                            e.payload.first().map(|p| self.engine.error_report(p))
                        }
                        _ => None,
                    };
                    self.engine.release_in_entry(value);
                    match failed {
                        Some(message) => Err(Error::TestReturnedErr { message }),
                        None => Ok(()),
                    }
                }
            },
        };
        self.engine.release_globals();
        self.engine.core_mut().flush();
        outcome
    }
}

#[cfg(test)]
mod memory_tests {
    use super::*;

    /// This test binary does not install the counting allocator, which is what the check of
    /// the memory-limit setter reports.
    #[test]
    fn the_limit_setter_refuses_without_the_allocator() {
        let mut vm = Vm::builder().build();
        let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            vm.set_memory_limit(Some(1 << 20));
        }))
        .expect_err("no allocator, so the setter panics");
        let text = err.downcast_ref::<String>().expect("a formatted message");
        assert!(
            text.starts_with("a memory limit needs the counting allocator"),
            "{text}"
        );
        assert_eq!(vm.memory_used(), None);
        // Lifting a limit that was never set needs nothing.
        vm.set_memory_limit(None);
    }
}
