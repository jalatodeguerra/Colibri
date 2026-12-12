//! A probe: a fixed Colibri program of ours that the fuzzer's bytes are handed to as an argument
//! (`json_decode`, `toml_decode`, `httpd`), as against the targets that run the bytes as the
//! program (`run`).
//!
//! The program is loaded once per process and its function is called once per input, each call
//! an entry of its own with a fresh instruction budget. A probe keeps no state between calls (the
//! decoders and the request parser are functions of their input), and the memory limit is the
//! `Vm`'s, so a call that ends at a limit does not affect the next. The `Vm` is built again
//! after any error, to be sure.
//!
//! The probe function takes the input as a `str` and gives back a `str`: "" when the input was
//! handled as it should be, else what the program saw go wrong with it (a round trip that
//! changed a value, a parse that two ways of reading disagree on). That is the finding, and the
//! target panics with it. Any other way a call can end counts as follows:
//!
//! - `BudgetExhausted`, `MemoryLimit`, `Cancelled`: the limits work. Not a finding.
//! - everything else (a Colibri panic, which in code of ours means that the code under test
//!   panicked on the input; an internal error in any of the shapes [`crate::internal_failure`]
//!   knows): a finding. The probe is not the program of a user, so even a panic with a location
//!   is a bug here, in the standard library.

use colibri_runtime as colibri;

use crate::probe_vm;

/// One probe function of a fixed program.
pub struct Probe {
    name: &'static str,
    source: &'static str,
    function: &'static str,
    modules: &'static [(&'static str, &'static str)],
    caps: &'static [colibri::Cap],
    budget: u64,
    vm: colibri::Vm,
    call: colibri::Fn<(String,), String>,
}

impl Probe {
    /// Loads `source` (named `name` in messages), with `modules` declared and `caps` granted, and finds `function`,
    /// which takes a `str` and gives a `str`.
    pub fn new(
        name: &'static str,
        source: &'static str,
        function: &'static str,
        modules: &'static [(&'static str, &'static str)],
        caps: &'static [colibri::Cap],
        budget: u64,
    ) -> Probe {
        let (vm, call) = Probe::load(name, source, function, modules, caps, budget);
        Probe {
            name,
            source,
            function,
            modules,
            caps,
            budget,
            vm,
            call,
        }
    }

    fn load(
        name: &str,
        source: &str,
        function: &str,
        modules: &[(&'static str, &'static str)],
        caps: &[colibri::Cap],
        budget: u64,
    ) -> (colibri::Vm, colibri::Fn<(String,), String>) {
        let mut vm = probe_vm(budget, modules, caps);
        vm.load_source(name, source)
            .unwrap_or_else(|e| panic!("the probe program {name} does not load: {e}"));
        let call = vm
            .get_fn::<(String,), String>(function)
            .unwrap_or_else(|e| panic!("the probe program {name} has no `{function}`: {e}"));
        (vm, call)
    }

    /// Hands `input` to the probe. Panics (a crash for libFuzzer) on a finding.
    pub fn run(&mut self, input: &str) {
        let result = self.call.call(&mut self.vm, (input.to_string(),));
        match result {
            Ok(found) if found.is_empty() => {}
            Ok(found) => panic!("{}: {found}", self.name),
            Err(
                colibri::Error::BudgetExhausted { .. }
                | colibri::Error::MemoryLimit { .. }
                | colibri::Error::Cancelled { .. },
            ) => {
                let (vm, call) = Probe::load(
                    self.name,
                    self.source,
                    self.function,
                    self.modules,
                    self.caps,
                    self.budget,
                );
                self.vm = vm;
                self.call = call;
            }
            Err(e) => panic!(
                "{}: the probe `{}` failed on this input:\n{e}",
                self.name, self.function
            ),
        }
    }
}
