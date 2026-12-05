//! The native tier (`--features native`) against the interpreter: the same output, panic, trace
//! and budget steps, with the native code really entered (a run that never left the interpreter
//! would pass any comparison).
#![cfg(feature = "native")]

use colibri_vm::{NativeMode, NativeStats, Options, Outcome, run_source_native};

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

fn run(src: &str, mode: NativeMode, budget: Option<u64>, depth: usize) -> (Outcome, NativeStats) {
    let o = run_source_native(src, &opts(budget, depth), Some(mode));
    let stats = o.native;
    (o, stats)
}

/// Everything a program can observe, except the counters of the tier.
fn same(a: &Outcome, b: &Outcome, what: &str) {
    assert_eq!(a.stdout, b.stdout, "stdout, {what}");
    assert_eq!(a.panic, b.panic, "panic, {what}");
    assert_eq!(a.trace, b.trace, "trace, {what}");
    assert_eq!(a.steps, b.steps, "steps, {what}");
}

fn compare(src: &str, budget: Option<u64>, depth: usize) -> (Outcome, NativeStats) {
    let (off, off_stats) = run(src, NativeMode::Off, budget, depth);
    assert_eq!(
        off_stats,
        NativeStats::default(),
        "native=off does nothing native"
    );
    let (on, stats) = run(src, NativeMode::Always, budget, depth);
    same(
        &off,
        &on,
        &format!("budget {budget:?}, depth {depth}: {src}"),
    );
    (on, stats)
}

/// Native code compiled and ran, and never gave a frame back for a reason of its own: a test that
/// means "this ran natively" asserts this, not just that something was entered.
fn ran_natively(stats: NativeStats, what: &str) {
    assert!(stats.compiled > 0, "nothing was compiled: {what}");
    assert!(stats.entries > 0, "native code was never entered: {what}");
    assert_eq!(
        stats.deopts, 0,
        "native code gave frames back: {what}: {stats:?}"
    );
}

#[test]
fn a_loop_and_a_recursion_run_natively_with_the_interpreters_result() {
    let (o, stats) = compare(LOOP, None, 10_000);
    assert_eq!(o.stdout, "897\n");
    // The loop runs natively and leaves once, at the `print` after it (an instruction native code
    // does not do).
    assert!(stats.compiled > 0 && stats.entries == 1, "{stats:?}");
    assert_eq!((stats.exits, stats.deopts), (1, 1), "{stats:?}");
    let (o, stats) = compare(FIB, None, 10_000);
    assert_eq!(o.stdout, "144\n");
    ran_natively(stats, "fib");
}

/// A recursion runs inside native code: one entry from the interpreter, no exit. (Registers a call
/// does not read once held stale tags that failed every callee's entry check, so each call went
/// back to the interpreter and ran there.)
#[test]
fn a_recursion_stays_in_native_code_from_one_entry() {
    let (o, stats) = compare(FIB, None, 10_000);
    assert_eq!(o.stdout, "144\n");
    assert_eq!(stats.entries, 1, "every call left native code");
    ran_natively(stats, "fib");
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
    let (o, stats) = compare(src, None, 10_000);
    assert_eq!(o.stdout, "9000\n");
    ran_natively(stats, "test");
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
        let (o, stats) = compare(&src, None, 10_000);
        ran_natively(stats, &src);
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
    let (o, stats) = compare(src, None, 10_000);
    assert!(o.panic.is_some());
    ran_natively(stats, "test");
}

/// A `defer` reads a register that the normal path of the call overwrites afterwards: when the
/// callee panics, the frame must hold the value from before the call, not a stale slot. (Native
/// code kept `k` in a variable, and the exit after the call wrote back only what was live at the
/// next instruction.)
#[test]
fn a_defer_after_a_panicking_call_sees_the_value_from_before_the_call() {
    let src = "fn g(x: int) -> int => 10 / x
fn f(x: int) -> int {
    let mut k = 5
    defer print(\"k={k}\")
    let r = g(x)
    k = 7
    return r + k
}
fn main() {
    print(f(1))
    print(f(0))
}
";
    let (o, stats) = compare(src, None, 10_000);
    assert_eq!(o.stdout, "k=7\n17\nk=5\n");
    ran_natively(stats, "test");
    let src = "fn g(x: int) -> int => 10 / x
fn f(x: int) -> int {
    let mut k = x + 100
    defer print(\"k={k}\")
    let r = g(x)
    k = 7
    return r + k
}
fn main() {
    print(f(1))
    print(f(2))
    print(f(0))
}
";
    let (o, _) = compare(src, None, 10_000);
    assert!(o.stdout.ends_with("k=100\n"), "{:?}", o.stdout);
}

/// The same for a `Drop` hook that panics at the end of a statement, while the frame holds
/// scalars in variables.
#[test]
fn a_drop_hook_panic_leaves_the_frame_with_its_scalars() {
    let src = "class D { n: int }
impl Drop for D {
    fn drop(self) {
        if self.n > 1 { panic(\"drop {self.n}\") }
        print(\"dropped {self.n}\")
    }
}
fn mk(n: int) -> int {
    let d = D { n: n }
    return n
}
fn add(a: int, b: int) -> int {
    let mut s = 0
    for i in 0..a { s += b }
    return s
}
fn main() {
    let mut t = 0
    for i in 0..4 {
        t += add(mk(i), 3)
    }
    print(t)
}
";
    let (o, _) = compare(src, None, 10_000);
    assert!(o.panic.is_some());
}

/// A loop function called three times whose start is not worth an entry: its loop entry must keep
/// being taken (a refused entry once marked the whole chunk failed after a second compile).
#[test]
fn a_refused_function_start_does_not_cost_the_loop_its_entry() {
    let src = "fn work(n: int) -> int {
    print(\"w\")
    let mut s = 0
    for i in 0..n { s += i % 7 }
    return s
}
fn main() {
    print(work(5000))
    print(work(5000))
    print(work(5000))
}
";
    let o = run_source_native(src, &opts(None, 10_000), Some(NativeMode::Auto));
    assert!(!o.compile_error, "{:?}", o.panic);
    assert_eq!(o.native.entries, 3, "{:?}", o.native);
}

/// A parameter that the loop moved out of has other kinds in the loop than at the function start;
/// the start entry is compiled from the kinds a call really has, and its failures do not take the
/// loop's entry with them.
#[test]
fn a_moved_parameter_does_not_disable_the_entries_of_its_function() {
    let src = "fn f(n: int) -> int {
    let m = n
    let mut s = 0
    for i in 0..m { s += i }
    return s
}
fn main() {
    let mut t = 0
    for j in 0..200 { t += f(j) }
    print(t)
}
";
    // In `auto` the loop gets hot first, in the middle of a call.
    let o = run_source_native(src, &opts(None, 10_000), Some(NativeMode::Auto));
    assert_eq!(o.stdout, "1313400\n");
    assert!(
        o.native.entries > 100 && o.native.deopts == 0,
        "{:?}",
        o.native
    );
}

/// The instructions that came with the interpreter tuning and the collection changes (inline class
/// objects and their fields, fused struct field updates, `ReturnCopy`, int-key maps, range iterator
/// methods) are not compiled: native code hands each one to the interpreter at its pc and takes the
/// frame back at the next back edge. The result, the trace and every budget failure stay the
/// interpreter's.
#[test]
fn instructions_native_code_does_not_compile_are_handed_back_at_their_pc() {
    let src = "class Node {
    value: int
    next: Node?
}
struct P { x: int, f: float }
fn pick(p: P) -> P => p
fn main() {
    let mut sum = 0
    for i in 0..60 { sum += i % 3 }
    let mut head: Node? = none
    let mut p = P { x: 0, f: 0.5 }
    let mut m: Map[int, int] = {:}
    for i in 0..60 {
        sum += i % 7
        let k = i * 3 - 1
        head = some(Node { value: k, next: head })
        p.x += i % 5
        p.f *= 1.0
        m[i % 8] = i
    }
    let q = pick(p)
    let mut cur = head
    while let some(n) = cur {
        sum += n.value % 11
        cur = n.next
    }
    print(sum + q.x + m[3] + (0..10).sum())
    print(q.f)
}
";
    let (o, stats) = compare(src, None, 10_000);
    assert!(o.panic.is_none(), "{:?}", o.panic);
    assert!(stats.compiled > 1 && stats.entries > 1, "{stats:?}");
    // The loops' entries run their scalar part and end at an instruction native code does not
    // compile.
    assert!(stats.entries > 10 && stats.deopts > 10, "{stats:?}");
    let steps = o.steps;
    for budget in (1..steps).step_by(7).chain([steps - 1, steps]) {
        compare(src, Some(budget), 10_000);
    }
}
