//! The native tier (`--features native`) against the interpreter: the same output, panic, trace
//! and budget steps, with the native code really entered (a run that never left the interpreter
//! would pass any comparison).
#![cfg(feature = "native")]

use colibri_vm::{NativeMode, Options, Outcome, run_source_native};

const LOOP: &str = "fn main() {
    let mut sum = 0
    for i in 0..300 {
        sum += i % 7
    }
    print(sum)
}
";

const FIB: &str = "fn fib(n: int) -> int {
    if n < 2 { return n }
    return fib(n - 1) + fib(n - 2)
}
fn main() { print(fib(12)) }
";

fn opts(budget: Option<u64>, depth: usize) -> Options {
    Options {
        max_call_depth: depth,
        instruction_budget: budget,
        ..Options::default()
    }
}

fn run(src: &str, mode: NativeMode, budget: Option<u64>, depth: usize) -> (Outcome, u64) {
    run_source_native(src, &opts(budget, depth), Some(mode))
}

/// Everything a program can observe, except the counters of the tier.
fn same(a: &Outcome, b: &Outcome, what: &str) {
    assert_eq!(a.stdout, b.stdout, "stdout, {what}");
    assert_eq!(a.panic, b.panic, "panic, {what}");
    assert_eq!(a.trace, b.trace, "trace, {what}");
    assert_eq!(a.steps, b.steps, "steps, {what}");
}

fn compare(src: &str, budget: Option<u64>, depth: usize) -> (Outcome, u64) {
    let (off, off_entries) = run(src, NativeMode::Off, budget, depth);
    assert_eq!(off_entries, 0, "native=off enters no native code");
    let (on, entries) = run(src, NativeMode::Always, budget, depth);
    same(
        &off,
        &on,
        &format!("budget {budget:?}, depth {depth}: {src}"),
    );
    (on, entries)
}

#[test]
fn a_loop_and_a_recursion_run_natively_with_the_interpreters_result() {
    let (o, entries) = compare(LOOP, None, 10_000);
    assert_eq!(o.stdout, "897\n");
    assert!(entries > 0, "the loop was never entered natively");
    let (o, entries) = compare(FIB, None, 10_000);
    assert_eq!(o.stdout, "144\n");
    assert!(entries > 0, "fib was never entered natively");
}

/// A recursion runs inside native code: one entry from the interpreter, no exit. (Registers a call
/// does not read once held stale tags that failed every callee's entry check, so each call went
/// back to the interpreter and ran there.)
#[test]
fn a_recursion_stays_in_native_code_from_one_entry() {
    let (o, entries) = compare(FIB, None, 10_000);
    assert_eq!(o.stdout, "144\n");
    assert_eq!(entries, 1, "every call left native code");
}

/// The budget runs out at the same instruction, with the same steps used, wherever it is cut:
/// before a loop's back edge, inside a callee, at a call. Every budget around the total.
#[test]
fn the_budget_runs_out_at_the_same_place_natively() {
    for src in [LOOP, FIB] {
        let (base, _) = compare(src, None, 10_000);
        for budget in 0..=base.steps + 2 {
            compare(src, Some(budget), 10_000);
        }
    }
}

/// A callee that overflows the call depth while its caller is native: the same panic and trace.
#[test]
fn the_depth_limit_holds_for_native_callees() {
    let src = "fn down(n: int) -> int {
    if n == 0 { return 0 }
    return 1 + down(n - 1)
}
fn main() { print(down(200)) }
";
    for depth in [3, 10, 50, 199, 200, 205, 10_000] {
        compare(src, None, depth);
    }
}

#[test]
fn recursion_deeper_than_the_native_stack_allows_still_finishes() {
    let src = "fn down(n: int) -> int {
    if n == 0 { return 0 }
    return 1 + down(n - 1)
}
fn main() { print(down(9000)) }
";
    let (o, entries) = compare(src, None, 10_000);
    assert_eq!(o.stdout, "9000\n");
    assert!(entries > 0);
}

/// The two overflowing integer operations, with operands native code cannot see through.
#[test]
fn division_edges_trap_like_the_interpreter() {
    let min = "(-9223372036854775807 - 1)";
    for (op, a, b) in [
        ("/", min, "-1"),
        ("%", min, "-1"),
        ("/", "7", "0"),
        ("%", "7", "0"),
        ("/", min, "1"),
        ("%", min, "1"),
        ("/", "-7", "2"),
        ("%", "-7", "2"),
    ] {
        let src = format!(
            "fn f(a: int, b: int) -> int => a {op} b\nfn main() {{ print(f({a}, {b})) }}\n"
        );
        let (o, entries) = compare(&src, None, 10_000);
        assert!(entries > 0, "{src}");
        let _ = o;
    }
    let (o, _) = compare(
        &format!("fn f(a: int, b: int) -> int => a / b\nfn main() {{ print(f({min}, -1)) }}\n"),
        None,
        10_000,
    );
    assert!(o.panic.is_some(), "MIN / -1 must trap");
}

#[test]
fn a_panic_in_native_code_has_the_same_trace() {
    let src = "fn inner(a: int) -> int => 10 / a
fn outer(a: int) -> int => inner(a - 3) + 1
fn main() { print(outer(3)) }
";
    let (o, entries) = compare(src, None, 10_000);
    assert!(o.panic.is_some());
    assert!(entries > 0);
}
