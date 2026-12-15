#![no_main]
//! The ahead-of-time compiler of `@realtime` code against the interpreter (real-time design 7.6,
//! "a fuzz target over the allow-list"). The bytes are the choices of a generator of programs over
//! the allow-list of design 6.2 (`crates/colibri-vm/src/aot/diff_gen.rs`: scalars and control flow,
//! counted and `while` loops, buffers and slices with indices in and out of bounds, class fields,
//! lists, the math and conversion operations, `Atomic` and `ParamValues`, `assert` and `panic`,
//! calls), which `colibri_vm::aot::fuzz_one` compiles into an in-process module and runs, each
//! function over the edge inputs, in the interpreter and compiled. The results, the faults (code,
//! function, line and the record's `aux`) and the state of every object, list, buffer and handle
//! the call was given must be the same bit for bit; a program the compiler refuses is a bug of
//! the generator or of the compiler, and either is reported.
//!
//! Built with the `aot` feature of this crate (`cargo fuzz build --features aot aot_diff`), which
//! is `colibri-vm`'s `aot-fuzz`: the compiler and the in-process module of its tests.

use libfuzzer_sys::fuzz_target;

/// The generator reads two bytes per choice, and a program takes a few thousand of them.
const MAX_LEN: usize = 16 * 1024;

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_LEN {
        return;
    }
    colibri_vm::aot::fuzz_one(data);
});
