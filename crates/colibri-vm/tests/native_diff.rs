//! A differential fuzzer for the native tier: generated programs (scalar code, and lists,
//! strings, structs, classes, closures, maps and tuples; the generator is `native_gen/mod.rs`, which the
//! coverage-guided `native_diff` target of `fuzz/` uses too) run in the interpreter and as native
//! code, and must agree on everything a program can see: the output, the panic, its trace, the
//! bits of the floats a host function gets (`observe`) and the steps used. Each program also runs
//! under a few exit stresses and with budgets that cut it.
//!
//! The run is short by default (it is part of the test suite). For a longer one:
//! `COLIBRI_NATIVE_FUZZ_ITERS=5000 COLIBRI_NATIVE_FUZZ_SEED=7 cargo test -p colibri-vm
//! --features native-test-env --release --test native_diff -- --nocapture`. A failure writes the
//! seed of its program and the program to stderr; `COLIBRI_NATIVE_FUZZ_ONLY=<seed>` runs that one,
//! and `COLIBRI_NATIVE_FUZZ_DUMP=1` writes every program to stderr before it runs.
//! `COLIBRI_NATIVE_FUZZ_SEEDS=<dir>` writes the bytes that make each program of the run (the
//! input of the fuzz target that makes the same program) into `<dir>`: `fuzz/seeds-native_diff`
//! is `COLIBRI_NATIVE_FUZZ_ITERS=120 COLIBRI_NATIVE_FUZZ_SEEDS=$PWD/fuzz/seeds-native_diff cargo test
//! ...`.
#![cfg(feature = "native-test-env")]

use std::io::Write;

mod native_gen;

use native_gen::{Gen, Rng};

#[test]
fn generated_programs_run_the_same_natively() {
    let iters: u64 = std::env::var("COLIBRI_NATIVE_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let start: u64 = std::env::var("COLIBRI_NATIVE_FUZZ_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let only: Option<u64> = std::env::var("COLIBRI_NATIVE_FUZZ_ONLY")
        .ok()
        .and_then(|v| v.parse().ok());
    let seeds: Vec<u64> = match only {
        Some(s) => vec![s],
        None => (start..start + iters).collect(),
    };
    // The seed corpus of the fuzz target: the bytes that make each program of this run.
    let seed_dir = std::env::var_os("COLIBRI_NATIVE_FUZZ_SEEDS").map(std::path::PathBuf::from);
    if let Some(dir) = &seed_dir {
        std::fs::create_dir_all(dir).expect("the seed directory");
    }
    let (mut steps, mut insns, mut panics) = (0, 0, 0);
    for seed in seeds {
        let (src, bytes) = Gen::program(Rng::seeded(seed));
        if let Some(dir) = &seed_dir {
            std::fs::write(dir.join(format!("gen-{seed:04}")), &bytes).expect("a seed file");
        }
        if std::env::var_os("COLIBRI_NATIVE_FUZZ_DUMP").is_some() {
            let _ = writeln!(std::io::stderr(), "--- seed {seed}\n{src}");
        }
        match native_gen::check(&src, seed) {
            Ok(seen) => {
                steps += seen.steps;
                insns += seen.insns;
                panics += u64::from(seen.panicked);
            }
            Err(why) => {
                let mut err = std::io::stderr();
                let _ = writeln!(err, "seed {seed}: {why}\n--- program\n{src}");
                panic!("native code and the interpreter differ for seed {seed}: {why}");
            }
        }
    }
    let _ = writeln!(
        std::io::stderr(),
        "native_diff: {steps} steps in the interpreter, {insns} instructions started natively, {panics} programs ended in a panic"
    );
    // The programs have to be ones the tier really runs.
    assert!(insns > 0, "no program ran natively");
}

/// The bytes a seeded generator drew make the same program when read back: this is how the seed
/// corpus of the `native_diff` fuzz target is made from the programs of this test.
#[test]
fn the_bytes_of_a_program_make_the_same_program() {
    for seed in 1..=25 {
        let (src, bytes) = Gen::program(Rng::seeded(seed));
        let (again, _) = Gen::program(Rng::from_bytes(&bytes));
        assert_eq!(src, again, "seed {seed}");
    }
    // Bytes that run out make the program of zeros, and any bytes make some program that runs.
    for bytes in [&[][..], &[0xff; 3000][..], b"colibri"] {
        let (src, _) = Gen::program(Rng::from_bytes(bytes));
        native_gen::check(&src, 1).unwrap_or_else(|why| panic!("{why}\n{src}"));
    }
}

/// The generator keeps covering what it is for: across a fixed range of seeds the programs use
/// every kind of boxed value, a `Drop` hook prints, an index is out of range, and boxed code runs
/// as native code (a generator that fell back to scalar code, or whose boxed functions the tier
/// leaves to the interpreter, would pass the comparison above and test little).
#[test]
fn the_generated_programs_cover_boxed_values() {
    let wanted = [
        "xs.push(",
        "xs.pop()",
        "for v",
        "xs.fold(",
        "xs.map(",
        "xs.filter(",
        "xs.sort()",
        "xs.retain(",
        "xs.insert(0,",
        "xs.remove(",
        "s0 = s0 + ",
        "s0.contains(",
        "s0.split(",
        "p0.x",
        "= p0\n",
        "p0 = Pt {",
        "o0.add(",
        "o0.name = ",
        "head = some(Cell",
        "while let some(nd",
        "add(",
        "c0(",
        "cl.push(mk(",
        "dh = D {",
        "dh.id ",
        "c1 = i1",
        "while w",
        "mp[",
        "mp.get(",
        "let (u",
        "match (",
        "fx = fx",
        "pf.f ",
        "pf.k += ",
        "{ break }",
        "{ continue }",
        "{ return (",
        "print(xs)",
        "print(mp)",
    ];
    let mut missing: Vec<&str> = wanted.to_vec();
    let (mut drops, mut out_of_range, mut no_key, mut native_boxed) = (0, 0, 0, 0);
    let (mut lean, mut closures) = (0, 0);
    // Generating is cheap; running is not, so the sources of 300 seeds are looked at and the
    // programs of the first 80 are run.
    for seed in 1..=300 {
        let (src, _) = Gen::program(Rng::seeded(seed));
        missing.retain(|w| !src.contains(w));
        if seed > 80 {
            continue;
        }
        let off = colibri_vm::run_source_native(
            &src,
            &native_gen::opts(None, 0),
            Some(colibri_vm::NativeMode::Off),
        );
        drops += usize::from(off.stdout.contains("drop "));
        let panic = off.panic.as_deref().unwrap_or("");
        out_of_range += usize::from(panic.contains("out of bounds"));
        no_key += usize::from(panic.contains("key"));
        // The first boxed function alone, called from `main`: native code must run most of it.
        // (Its loops count 8 or more native instructions for each step the interpreter charges;
        // a function the tier leaves after its first instructions, or declines, counts few.)
        let end = src.find("fn h1(").or_else(|| src.find("fn main()"));
        let h0 = format!(
            "{}fn main() {{\n    print(h0(3, 4))\n    print(h0(5, 1))\n}}\n",
            &src[..end.expect("a main")]
        );
        if h0.contains("let add = fn") {
            closures += 1;
        } else {
            lean += 1;
        }
        let steps = colibri_vm::run_source_native(
            &h0,
            &native_gen::opts(None, 0),
            Some(colibri_vm::NativeMode::Off),
        )
        .steps;
        let on = colibri_vm::run_source_native(
            &h0,
            &native_gen::opts(None, 0),
            Some(colibri_vm::NativeMode::Always),
        );
        native_boxed += usize::from(on.native.insns > 2 * steps);
    }
    assert!(missing.is_empty(), "never generated: {missing:?}");
    assert!(drops > 5, "only {drops} programs ran a Drop hook");
    assert!(out_of_range > 0, "no program indexed out of range");
    assert!(no_key > 0, "no program read a key that a map does not have");
    assert!(
        lean > 20 && closures > 20,
        "lean: {lean}, with closures: {closures}"
    );
    // 23 of the 80 when this was written; 11 when no boxed function was lean. Under an exit
    // stress (`COLIBRI_TEST_NATIVE_STRESS`, set for the whole run by CI's stress steps) native
    // code leaves after every n instructions by design, so the share says nothing there; the
    // runs without a stress check it.
    let stressed = std::env::var("COLIBRI_TEST_NATIVE_STRESS")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .is_some_and(|n| n > 0);
    if !stressed {
        assert!(
            native_boxed >= 16,
            "only {native_boxed} boxed functions ran mostly as native code"
        );
    }
}
