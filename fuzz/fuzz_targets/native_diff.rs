#![no_main]
//! The VM against the native tier. The bytes are the choices of a program generator (the one of
//! `crates/colibri-vm/tests/native_diff.rs`, which runs it from seeds in the normal test suite;
//! here libFuzzer's coverage steers it): lists, strings, structs, classes, closures and scalar
//! code. The program runs in the interpreter and as native code (`always`, with no exit stress or
//! with an exit every instruction or every 7th: one of the three, chosen by the input), with no
//! budget and with one that cuts it (100,000 steps at most), and the runs must agree on the
//! output, the panic text, the trace, the number of steps and the bits of the floats given to a
//! host function (`observe`: a NaN's sign and payload are not in the output). A program that does
//! not compile is a bug of the generator, and a compiler that panics is a bug of the tier.
//!
//! Built with the `native` feature of this crate (`cargo fuzz build --features native
//! native_diff`).

#[path = "../../crates/colibri-vm/tests/native_gen/mod.rs"]
mod native_gen;

use libfuzzer_sys::fuzz_target;

/// The generator reads two bytes per choice, and a program takes a few thousand of them.
const MAX_LEN: usize = 16 * 1024;

/// The budget of a run that is not cut, in steps (the test of the generator uses 400,000).
const BUDGET: u64 = 100_000;

/// FNV-1a: the input picks the budgets that cut the program.
fn hash(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_LEN {
        return;
    }
    let (src, _) = native_gen::Gen::program(native_gen::Rng::from_bytes(data));
    let h = hash(data);
    // One exit stress per input, one budget that cuts the program, and a short run: the interpreter
    // and the compiler both run twice. (The test of the same generator runs every combination.)
    let stress = [0, 1, 7][(h % 3) as usize];
    if let Err(why) = native_gen::check_with(&src, h, &[stress], 1, BUDGET) {
        panic!("native code and the interpreter differ: {why}\n--- program\n{src}");
    }
});
