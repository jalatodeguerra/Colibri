//! The native tier (`--features native`) against the interpreter: the same output, panic, trace
//! and budget steps, with the native code really entered (a run that never left the interpreter
//! would pass any comparison).
#![cfg(native_tier)]

use colibri_vm::{NativeMode, NativeStats, Options, Outcome, compile_source, run_source_native};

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
    // The compiler never panics: a panic is caught and turns the tier off, which a comparison of
    // results would not see.
    assert_eq!(stats.panicked, 0, "the compiler panicked: {src}");
    same(
        &off,
        &on,
        &format!("budget {budget:?}, depth {depth}: {src}"),
    );
    (on, stats)
}

fn compare_auto(src: &str, budget: Option<u64>, depth: usize) -> (Outcome, NativeStats) {
    let (off, _) = run(src, NativeMode::Off, budget, depth);
    // The tests of the hotness path run programs that the cost model of `auto` would leave to the
    // interpreter (`native_boxed.rs` tests the model itself).
    let o = run_source_native(
        src,
        &Options {
            native_cost_gate: false,
            ..opts(budget, depth)
        },
        Some(NativeMode::Auto),
    );
    let stats = o.native;
    let auto = o;
    assert_eq!(stats.panicked, 0, "the compiler panicked (auto): {src}");
    same(
        &off,
        &auto,
        &format!("auto, budget {budget:?}, depth {depth}: {src}"),
    );
    (auto, stats)
}

/// Whether the exit stress is on for the whole run (`COLIBRI_TEST_NATIVE_STRESS`, the CI step that
/// forces an exit every few instructions). It changes what the counters of the tier say by design
/// (entries and exits are many more), so a test that pins a counter checks the results only.
fn stressed() -> bool {
    std::env::var_os("COLIBRI_TEST_NATIVE_STRESS").is_some()
}

/// Whether compiled code counts the calls it makes through the inline frame record
/// (`NativeStats::fast_calls`; the helper path counts always) and the instructions it starts
/// (`insns`): it does only under `native-test-env`, which the native CI job builds. A plain
/// `native` build, which `cargo test --workspace` makes through the default features of
/// `colibri-lang`, runs the same programs and compares the same results, without those pins.
fn fast_calls_counted() -> bool {
    cfg!(feature = "native-test-env")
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
    assert!(stats.compiled > 0 && stats.entries >= 1, "{stats:?}");
    if !stressed() {
        assert_eq!(stats.entries, 1, "{stats:?}");
        assert_eq!((stats.exits, stats.deopts), (1, 1), "{stats:?}");
    }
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
    if !stressed() {
        assert_eq!(stats.entries, 1, "every call left native code");
    }
    ran_natively(stats, "fib");
}

/// Calls from compiled code to compiled code go through the scalar entry: the arguments and the
/// result travel in registers, and only the frame is the VM's. fib(12) makes 465 calls; the first
/// is made by the code that is not compiled yet, the other 464 by compiled code.
#[test]
fn a_recursion_calls_through_the_scalar_entry() {
    let (o, stats) = compare(FIB, None, 10_000);
    assert_eq!(o.stdout, "144\n");
    if !stressed() {
        if fast_calls_counted() {
            assert_eq!(stats.fast_calls, 464, "{stats:?}");
        }
        assert_eq!(stats.entries, 1, "{stats:?}");
    }
    ran_natively(stats, "fib");
}

/// The budget runs out at the same instruction, with the same steps used, wherever it is cut:
/// before a loop's back edge, inside a callee, at a call. Every budget around the total.
#[test]
fn the_budget_runs_out_at_the_same_place_natively() {
    for src in [LOOP, FIB] {
        let (base, _) = compare(src, None, 10_000);
        let mut direct = 0;
        for budget in 0..=base.steps + 2 {
            direct += compare(src, Some(budget), 10_000).1.fast_calls;
        }
        // Some of the cuts fall in a callee that compiled code entered directly (FIB), none in LOOP.
        if src == FIB && !stressed() {
            assert!(direct > 0, "no budget cut met a direct call");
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
    let mut direct = 0;
    for depth in [3, 10, 50, 199, 200, 205, 10_000] {
        direct += compare(src, None, depth).1.fast_calls;
    }
    // The register file and the frame stack grow as calls go deeper, and a call that has to grow
    // them is made by the slow path, which has a depth check of its own. A first run that went
    // deeper in frames with wider windows leaves the room, so that the limit is met by the direct
    // path (a check there that lets one frame too many through is seen only now).
    let warm = "fn fat(n: int) -> int {
    if n == 0 { return 0 }
    let a = n + 1
    let b = a * 2
    let c = b + a
    let d = c - b
    let e = d + c
    return fat(n - 1) + e - e
}
fn down(n: int) -> int {
    if n == 0 { return 0 }
    return 1 + down(n - 1)
}
fn main() { print(fat(40)); print(down(200)) }
";
    for depth in [45, 50, 60, 100, 150] {
        direct += compare(warm, None, depth).1.fast_calls;
    }
    if !stressed() {
        assert!(direct > 0, "no depth limit was met by a direct call");
    }
}

/// Exits and panics two and three compiled frames deep, in callees that were entered directly, with
/// live locals that the normal path overwrites after the call and `defer`s that read them: every
/// frame is written back (the callee's before its caller's), at the pc of the instruction that left.
#[test]
fn an_exit_or_panic_in_a_directly_entered_callee_unwinds_every_compiled_frame() {
    // `leaf` panics (a division) or does something native code does not do (a string, an exit
    // that gives the frame back and lets the interpreter finish it) when told to.
    let src = "fn leaf(x: int, mode: int) -> int {
    let mut k = x + 1
    defer print(\"leaf k={k}\")
    if mode == 1 { return 10 / (x - x) }
    if mode == 2 { print(\"s{k}\") }
    k = k + 5
    return k
}
fn mid(x: int, mode: int) -> int {
    let mut j = x * 2
    defer print(\"mid j={j}\")
    let r = leaf(x, mode)
    j = j + 100
    return r + j
}
fn top(x: int, mode: int) -> int {
    let mut i = x * 3
    defer print(\"top i={i}\")
    let r = mid(x, mode)
    i = i + 1000
    return r + i
}
fn main() {
    let mut t = 0
    for n in 0..20 { t += top(n, 0) }
    print(t)
    print(top(3, 2))
    print(top(4, 1))
}
";
    let (o, stats) = compare(src, None, 10_000);
    assert!(o.panic.is_some(), "the last call panics");
    if !stressed() {
        // main -> top is made by code that is native but main's loop: top, mid and leaf are all
        // entered from compiled code.
        assert!(!fast_calls_counted() || stats.fast_calls >= 40, "{stats:?}");
        assert!(stats.exits > 0, "{stats:?}");
    }
    // Two and three frames deep at every budget around the exit as well.
    let (base, _) = compare(src, None, 10_000);
    for budget in (0..=base.steps + 2).step_by(3) {
        compare(src, Some(budget), 10_000);
    }
}

/// A callee that leaves native code on every call (an instruction native code does not do) is
/// entered directly until its record of exits passes the limit; after that the table refuses it and
/// calls to it take the ordinary path. The results never change, and the count is exact.
#[test]
fn a_callee_that_keeps_exiting_is_blacklisted_for_direct_calls() {
    let src = "fn leaf(x: int) -> int {
    let mut a = x
    for i in 0..3 { a += i }
    let s = \"{a}\"
    return a + s.len() + (0..2).sum()
}
fn main() {
    let mut t = 0
    for n in 0..300 { t += leaf(n) }
    print(t)
}
";
    let (o, stats) = compare(src, None, 10_000);
    assert!(o.panic.is_none(), "{:?}", o.panic);
    if !stressed() {
        // Without the table's refusal all 299 calls after the first would be direct.
        assert!(
            stats.fast_calls > 0 && stats.fast_calls <= 150,
            "a callee that always exits kept being entered directly: {stats:?}"
        );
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
    if !stressed() {
        assert_eq!(o.native.entries, 3, "{:?}", o.native);
    }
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
        sum += i % 7 + (0..2).sum()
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
    if !stressed() {
        assert!(stats.entries > 10 && stats.deopts > 10, "{stats:?}");
    }
    let steps = o.steps;
    for budget in (1..steps).step_by(7).chain([steps - 1, steps]) {
        compare(src, Some(budget), 10_000);
    }
}

// ---- the exit-pc table of the plan (section 4), one test per row ----

/// Every budget from 0 to the total and two past it gives what the interpreter gives. Returns how
/// many of the runs had native code end the window itself (an exit that is not a deopt: the
/// budget guard, the call helper) and how many ended in a panic, so that a test can say that the
/// sweep reached the exit it is about.
fn sweep(src: &str, depth: usize) -> (usize, usize) {
    let (base, _) = compare(src, None, depth);
    assert!(base.panic.is_none(), "{:?}", base.panic);
    let (mut cuts, mut panics) = (0, 0);
    for budget in 0..=base.steps + 2 {
        let (o, stats) = compare(src, Some(budget), depth);
        cuts += usize::from(stats.exits > stats.deopts);
        panics += usize::from(o.panic.is_some());
    }
    (cuts, panics)
}

/// Two counted loops, one inclusive.
const RANGES: &str = "fn up(n: int) -> int {
    let mut s = 0
    for i in 0..n { s += i }
    return s
}
fn incl(n: int) -> int {
    let mut s = 0
    for i in 0..=n { s += i * 2 }
    return s
}
fn main() {
    print(up(9))
    print(incl(9))
}
";

/// Row `ForRangeNext[Incl]`: the edge tests the budget before it commits `i + 1`, and an exit
/// leaves the old `i` in the frame for the interpreter, which runs the whole instruction again.
/// The budget ends at N and at N - 1 on the edge, and everywhere between.
#[test]
fn a_range_edge_that_cannot_be_paid_leaves_with_the_old_counter() {
    let src = RANGES;
    let asm = colibri_vm::compile_source(src).unwrap();
    let text: String = asm.iter().map(|(_, d)| d.as_str()).collect();
    assert!(text.contains("ForRangeNext "), "{text}");
    assert!(text.contains("ForRangeNextIncl"), "{text}");
    let (cuts, panics) = sweep(src, 10_000);
    // Both loops are cut by native code, at many different edges.
    assert!(cuts > 20, "{cuts} cuts");
    assert!(panics > 20, "{panics} panics");
}

/// Every integer comparison form as a branch (a `JmpNot*` with a folded `Step`).
const BRANCHES: &str = "fn pick(a: int, b: int) -> int {
    let mut r = 0
    if a < b { r += 1 }
    if a <= b { r += 2 }
    if a == b { r += 4 }
    if a != b { r += 8 }
    if a < 5 { r += 16 }
    if a <= 6 { r += 32 }
    if a > 2 { r += 64 }
    if a >= 3 { r += 128 }
    if a == 4 { r += 256 }
    if a != 1 { r += 512 }
    return r
}
fn main() {
    let mut t = 0
    for i in 0..8 { t += pick(i, 4) }
    print(t)
}
";

/// Row `JmpNot*` with the folded `Step`: native code does not fold, the `Step` after the branch is
/// an instruction of its own, and a budget that cannot pay it leaves at the `Step` (never past it,
/// or the charge would be lost). Every comparison form, every budget.
#[test]
fn a_budget_that_ends_at_a_folded_step_leaves_at_the_step() {
    let src = BRANCHES;
    let asm = colibri_vm::compile_source(src).unwrap();
    let text: String = asm.iter().map(|(_, d)| d.as_str()).collect();
    for op in [
        "JmpNotLtI ",
        "JmpNotLeI ",
        "JmpNotEqI ",
        "JmpNotNeI ",
        "JmpNotLtIK",
        "JmpNotGeIK",
    ] {
        assert!(text.contains(op), "no {op} in {text}");
    }
    let (cuts, panics) = sweep(src, 10_000);
    assert!(cuts > 50, "{cuts} cuts");
    assert!(panics > 50, "{panics} panics");
}

/// Row `Call`: native code tests the budget and the depth first, charges nothing, and leaves at
/// the `Call` pc, where the interpreter makes the call (or fails it). Every depth around the
/// recursion's, with every budget.
#[test]
fn a_call_the_budget_or_the_depth_refuses_is_made_by_the_interpreter() {
    let src = "fn down(n: int) -> int {
    if n == 0 { return 0 }
    return 1 + down(n - 1)
}
fn main() { print(down(6)) }
";
    for depth in [2, 3, 5, 6, 7, 8, 10_000] {
        let (base, _) = compare(src, None, depth);
        for budget in 0..=base.steps + 2 {
            compare(src, Some(budget), depth);
        }
    }
    // With room for it, the recursion is native, and a tight budget cuts it inside a callee.
    let (cuts, panics) = sweep(src, 10_000);
    assert!(cuts > 10, "{cuts} cuts");
    assert!(panics > 10, "{panics} panics");
}

/// Three native frames; the innermost leaves for the interpreter at its `print`.
const NESTED: &str = "fn leaf(mut a: int, mut b: int) -> int {
    a = a * 3
    b = b + 100
    let c = a - b
    a = a + c
    print(\"leaf {a} {b}\")
    a = a + b
    return a + 1
}
fn mid(x: int) -> int {
    let k = x + 1
    let r = leaf(k, x)
    return r + k
}
fn top(x: int) -> int {
    let a = x * 2
    let b = a + 3
    let r = mid(x)
    return a + b + r
}
fn main() {
    let mut t = 0
    for i in 0..4 { t += top(i) }
    print(t)
}
";

/// Row "a caller whose callee exited": the caller goes on after its `Call` (never at it, which
/// would make the call twice) and writes back nothing at or above the callee's window, which
/// holds the callee's own registers now. `leaf` changes its parameters and leaves for the
/// interpreter at the `print` (an instruction native code does not do); two native frames are
/// below it. The same with every budget, where the callee leaves at a charge instead.
#[test]
fn a_caller_goes_on_after_its_call_when_the_callee_left() {
    let src = NESTED;
    let (o, stats) = compare(src, None, 10_000);
    assert!(o.panic.is_none(), "{:?}", o.panic);
    assert!(stats.entries > 0 && stats.compiled > 0, "{stats:?}");
    if !stressed() {
        // `leaf` leaves at its print in each of the four calls, and so do the two frames above it.
        assert!(stats.deopts >= 4, "{stats:?}");
    }
    let (cuts, _) = sweep(src, 10_000);
    assert!(cuts > 20, "{cuts} cuts");
}

/// Row `DivI`/`RemI`: zero and `i64::MIN / -1` known only at run time, in a loop and two native
/// frames down, with the operands coming from arithmetic that native code does itself. A trap
/// would end the process (the hardware's own fault), so a pass says native code tested first.
#[test]
fn division_edges_hold_in_loops_and_two_frames_down() {
    let prog = |body: &str| {
        format!(
            "fn div(a: int, b: int) -> int => a / b
fn rem(a: int, b: int) -> int => a % b
fn pair(a: int, b: int) -> int {{
    let q = div(a, b)
    let r = rem(a, b)
    return q % 1000 + r
}}
fn main() {{
    let min = -9223372036854775807 - 1
    let mut t = 0
    for i in 0..3 {{
        t += pair({body})
        print(t)
    }}
}}
"
        )
    };
    // These fail, as in the interpreter.
    for body in [
        "min, 0 - 1",
        "min, 7 - 7",
        "5, i - i",
        "min + i, i - i - 1",
        "min, 0 - 1 - i",
    ] {
        let (o, stats) = compare(&prog(body), None, 10_000);
        assert!(stats.compiled > 0 && stats.entries > 0, "{body}: {stats:?}");
        assert!(o.panic.is_some(), "{body} must fail: {:?}", o.stdout);
    }
    // These do not, and give the same numbers.
    for body in [
        "min + 1, 0 - 1",
        "min, 1 + i",
        "min, 2",
        "40 + i, 7 - i",
        "min + i, 5",
    ] {
        let (o, stats) = compare(&prog(body), None, 10_000);
        assert!(o.panic.is_none(), "{body}: {:?}", o.panic);
        assert!(stats.compiled > 0 && stats.entries > 0, "{body}: {stats:?}");
    }
    let src = prog("min + i, 1 + i");
    sweep(&src, 10_000);
}

/// Exit stress: native code leaves for the interpreter at the instruction it is about to run,
/// every 1, 2, 3 or 7 instructions, in every kind of place (loop edges, calls, branches, returns,
/// divisions), and nothing a program can see changes, with and without a budget that cuts it. The
/// stress is part of the test instrumentation (`native-test-env`).
#[cfg(feature = "native-test-env")]
#[test]
fn forced_exits_every_few_instructions_change_nothing() {
    let division = "fn div(a: int, b: int) -> int => a / b
fn main() {
    let mut t = 0
    for i in 1..20 { t += div(1000, i) + 1000 % i }
    print(t)
    print(div(t, t - t))
}
";
    for src in [LOOP, FIB, RANGES, BRANCHES, NESTED, division] {
        let (off, _) = run(src, NativeMode::Off, None, 10_000);
        for every in [1, 2, 3, 7] {
            let stress = |budget: Option<u64>| Options {
                native_stress: every,
                ..opts(budget, 10_000)
            };
            let o = run_source_native(src, &stress(None), Some(NativeMode::Always));
            same(&off, &o, &format!("every {every}: {src}"));
            assert!(
                o.native.exits > 0 && o.native.insns > 0 && o.native.compiled > 0,
                "every {every}: {:?}",
                o.native
            );
            // Forced exits are not deopts, and they are what makes most of the entries.
            assert!(o.native.entries >= 1, "{:?}", o.native);
            // An entry runs `every` instructions before the forced exit, so native code does
            // more than leave at the pc it entered at (which would test no exit pc but those).
            assert!(
                o.native.insns > o.native.entries,
                "every {every}: {:?}",
                o.native
            );
            if every == 1 && !src.contains("fn div") {
                assert!(o.native.entries > 10, "every {every}: {:?}", o.native);
            }
            for budget in (0..=off.steps + 1).step_by(11) {
                let (cut, _) = run(src, NativeMode::Off, Some(budget), 10_000);
                let o = run_source_native(src, &stress(Some(budget)), Some(NativeMode::Always));
                same(&cut, &o, &format!("every {every}, budget {budget}: {src}"));
            }
        }
    }
}

/// No tag is assumed (plan section 6, rule 1): erased generic code runs with other kinds in the
/// same registers than the call it was compiled for, and native code that trusted the first
/// call's tags would take a string for an int. The second call leaves at the entry, as a deopt,
/// and the interpreter runs it.
#[test]
fn a_register_of_another_kind_than_the_code_was_compiled_for_is_not_trusted() {
    let src = "fn pick[T](x: T, y: T, n: int) -> T {
    let mut a = x
    let mut k = 0
    for i in 0..n { k += i }
    if k > 100 { a = y }
    return a
}
fn main() {
    print(pick(1, 2, 5))
    print(pick(\"s\", \"t\", 5))
    print(pick(7, 8, 50))
    print(pick(1.5, 2.5, 50))
    print(pick(true, false, 5))
}
";
    let (o, stats) = compare(src, None, 10_000);
    assert_eq!(o.stdout, "1\ns\n8\n2.5\ntrue\n");
    assert!(stats.entries > 0 && stats.deopts > 0, "{stats:?}");
    for budget in 0..=o.steps + 1 {
        compare(src, Some(budget), 10_000);
    }
}

/// The analysis keeps the states it gave an instruction the first time it was reached. When the
/// state of the instruction before it grows (a value that came back from a call at the loop's
/// head is no scalar any more), that instruction becomes an exit and the code after it is not
/// reachable, but the old state said it was: the lowering then met an instruction with a state and
/// no block, which panicked in the compiler (and turned the tier off for the machine).
/// Found by `native_diff.rs`.
#[test]
fn code_that_only_a_stale_state_reached_does_not_stop_the_compiler() {
    let src = "fn g(a: int, b: int) -> int { return a + b + 1 }
fn f(mut p0: int, mut p1: int) -> int {
    for i in 0..p0 % 9 {
        p1 = g(p0, i)
    }
    p0 = 8
    let v = p1
    return (p0 % 1000) * (v % 1000)
}
fn main() {
    let mut t = 0
    for i in 0..24 { t = (t + f(i, 1)) % 100000 }
    print(t)
}
";
    let (o, stats) = compare(src, None, 10_000);
    assert!(o.panic.is_none(), "{:?}", o.panic);
    assert_eq!(stats.panicked, 0, "the compiler panicked: {stats:?}");
    assert!(stats.entries > 0, "{stats:?}");
}

/// Float `NaN` comparisons (`<`, `<=`, `>`, `>=`, `==`, `!=`) match IEEE 754 / Rust `f64`
/// semantics in both `Always` and `Auto`, for `NaN` vs finite and `NaN` vs `NaN`.
#[test]
fn float_nan_comparisons_match_the_interpreter() {
    let src = "fn cmp_all(a: float, b: float) -> int {
    let mut mask = 0
    if a < b  { mask += 1 }
    if a <= b { mask += 2 }
    if a > b  { mask += 4 }
    if a >= b { mask += 8 }
    if a == b { mask += 16 }
    if a != b { mask += 32 }
    return mask
}
fn test_cmp() -> int {
    let zero = 0.0
    let nan = zero / zero
    let one = 1.0
    let c1 = cmp_all(nan, one)
    let c2 = cmp_all(one, nan)
    let c3 = cmp_all(nan, nan)
    let c4 = cmp_all(one, one)
    let c5 = cmp_all(1.0, 2.0)
    return c1 + c2 * 100 + c3 * 10000 + c4 * 1000000 + c5 * 100000000
}
fn loop_nan(n: int) -> int {
    let zero = 0.0
    let nan = zero / zero
    let mut acc = 0
    for i in 0..n {
        let x = if i % 2 == 0 { nan } else { 1.5 }
        let y = if i % 3 == 0 { nan } else { 2.5 }
        if x < y  { acc += 1 }
        if x <= y { acc += 2 }
        if x > y  { acc += 4 }
        if x >= y { acc += 8 }
        if x == y { acc += 16 }
        if x != y { acc += 32 }
    }
    return acc
}
fn main() {
    print(test_cmp())
    print(loop_nan(1200))
}
";
    let (o, stats) = compare(src, None, 10_000);
    assert!(o.stdout.starts_with("3526323232\n"), "{}", o.stdout);
    assert_eq!(o.panic, None);
    ran_natively(stats, "float NaN comparisons (Always)");

    let (_, auto_stats) = compare_auto(src, None, 10_000);
    ran_natively(auto_stats, "float NaN comparisons (Auto)");
}

/// `ForRangeNextIncl` ending at `i64::MAX` must stop at `i64::MAX` without stepping past it or
/// overflowing, in both `Always` and `Auto`, and under arbitrary budget cuts.
#[test]
fn for_range_next_incl_at_i64_max_does_not_overflow() {
    let small = "fn count_incl(start: int, end: int) -> int {
    let mut count = 0
    for i in start..=end {
        count += 1
        if i == end { count += 10 }
    }
    return count
}
fn run_edges() -> int {
    let max = 9223372036854775807
    let a = count_incl(max - 2, max)
    let b = count_incl(max, max)
    let c = count_incl(max, max - 1)
    return a * 10000 + b * 100 + c
}
fn main() {
    print(run_edges())
}
";
    let (o, stats) = compare(small, None, 10_000);
    assert_eq!(o.stdout, "131100\n");
    assert_eq!(o.panic, None);
    ran_natively(stats, "inclusive range at i64::MAX");
    for budget in 0..=o.steps + 2 {
        compare(small, Some(budget), 10_000);
    }

    let hot = "fn count_hot() -> int {
    let max = 9223372036854775807
    let mut count = 0
    for i in (max - 1200)..=max {
        count += 1
        if i == max { count += 100 }
    }
    return count
}
fn main() {
    print(count_hot())
}
";
    let (o, _) = compare(hot, None, 10_000);
    assert_eq!(o.stdout, "1301\n");
    let (_, auto_stats) = compare_auto(hot, None, 10_000);
    ran_natively(auto_stats, "hot inclusive range at i64::MAX (Auto)");
}

/// `NativeMode::Auto` compiles and enters hot recursive functions (`fib(18)` and `fib(20)`),
/// while cold functions called only 5 times stay in the interpreter.
#[test]
fn auto_threshold_and_recursion() {
    for (n, expected) in [(18, "2584\n"), (20, "6765\n")] {
        let src = format!(
            "fn fib(n: int) -> int {{
    if n < 2 {{ return n }}
    return fib(n - 1) + fib(n - 2)
}}
fn main() {{ print(fib({n})) }}
"
        );
        let (o, auto_stats) = compare_auto(&src, None, 10_000);
        assert_eq!(o.stdout, expected);
        assert_eq!(o.panic, None);
        ran_natively(auto_stats, &format!("auto fib({n})"));
    }

    let cold_src = "fn cold_loop(n: int) -> int {
    let mut s = 0
    for i in 0..n { s += i }
    return s
}
fn cold_rec(n: int) -> int {
    if n <= 0 { return 1 }
    return n + cold_rec(n - 1)
}
fn main() {
    let mut total = 0
    total += cold_loop(5)
    total += cold_loop(5)
    total += cold_loop(5)
    total += cold_loop(5)
    total += cold_loop(5)
    total += cold_rec(2)
    total += cold_rec(2)
    total += cold_rec(2)
    total += cold_rec(2)
    total += cold_rec(2)
    print(total)
}
";
    let (o, auto_stats) = compare_auto(cold_src, None, 10_000);
    assert_eq!(o.stdout, "70\n");
    assert_eq!(
        auto_stats.compiled, 0,
        "cold functions must not compile: {auto_stats:?}"
    );
    assert_eq!(
        auto_stats.entries, 0,
        "cold functions must not enter native: {auto_stats:?}"
    );
}

/// A hot loop whose entry deopts past `DEOPT_LIMIT` (64) disables that entry cleanly and finishes
/// in the interpreter with identical output, trace, and steps.
#[test]
fn deopt_limit_exhaustion_disables_entry_cleanly() {
    let src_always = "fn work(n: int, m: Map[int, int]) -> int {
    let mut sum = 0
    for i in 0..n {
        let a = i + 1
        let b = a * 2
        sum += b
        if m.contains_key(i % 16) { sum += 1 }
    }
    return sum + m.len()
}
fn main() {
    print(work(150, {0: 1, 3: 2}))
}
";
    let (o, stats) = compare(src_always, None, 10_000);
    assert_eq!(o.panic, None);
    assert!(stats.compiled > 0, "{stats:?}");
    // Entry 0 (start of `work`) deopts once; entry 1 (loop head) deopts DEOPT_LIMIT + 1 = 65
    // times before being marked dead, rather than deopting on all 149 back edges.
    if !stressed() {
        assert_eq!(stats.deopts, 66, "{stats:?}");
        assert_eq!(stats.entries, 66, "{stats:?}");
    }

    let src_auto = src_always.replace("work(150,", "work(1200,");
    let (o, auto_stats) = compare_auto(&src_auto, None, 10_000);
    assert_eq!(o.panic, None);
    assert!(auto_stats.compiled > 0, "{auto_stats:?}");
    if !stressed() {
        assert_eq!(auto_stats.deopts, 65, "{auto_stats:?}");
        assert_eq!(auto_stats.entries, 65, "{auto_stats:?}");
    }
}

/// A native hot loop calling a callee that spawns `go` and suspends with `wait(0.0)` / `join()`,
/// both on the main fiber and inside a coroutine, produces identical output, trace, and steps.
#[test]
fn native_hot_loop_with_coroutines_matches_interpreter() {
    let src_small = "fn worker(n: int) -> int {
    let mut s = 0
    for i in 0..n { s += i }
    wait(0.0)
    return s + 1
}
fn spawn_and_join(n: int) -> int {
    let c = go worker(n)
    wait(0.0)
    return c.join()
}
fn coro_loop(iters: int) -> int {
    let mut acc = 0
    for i in 0..iters {
        acc += spawn_and_join(10 + (i % 5))
    }
    return acc
}
fn main() {
    let mut total = 0
    for i in 0..20 {
        total += spawn_and_join(8 + (i % 4))
    }
    let h = go coro_loop(20)
    print(total + h.join())
}
";
    let (o, stats) = compare(src_small, None, 10_000);
    assert_eq!(o.panic, None);
    assert!(stats.compiled > 0 && stats.entries > 0, "{stats:?}");
    let steps = o.steps;
    for budget in (0..=steps).step_by(25).chain([steps - 1, steps]) {
        compare(src_small, Some(budget), 10_000);
    }

    let src_auto = src_small.replace("for i in 0..20", "for i in 0..1100");
    let (o, auto_stats) = compare_auto(&src_auto, None, 10_000);
    assert_eq!(o.panic, None);
    assert!(
        auto_stats.compiled > 0 && auto_stats.entries > 0,
        "{auto_stats:?}"
    );
}

/// Native code running `Op::DropN` with mixed scalar and boxed (string/class/enum) registers,
/// including `Drop` hooks and or-pattern failures that leave captured slots `Unit`, matches the
/// interpreter on output, panic, trace, and steps.
#[test]
fn native_drop_n_with_mixed_scalar_and_boxed_registers() {
    let src = "class Boxed { v: int }
impl Drop for Boxed {
    fn drop(self) {
        if self.v < 0 { print(\"neg {self.v}\") }
    }
}
enum Tri {
    Mk(Boxed, int, Boxed)
}
fn drop_mix(n: int) -> int {
    let mut sum = 0
    let mut f = 1.25
    let mut flag = true
    let tag = \"ok\"
    for i in 0..n {
        sum += i
        f += 0.5
        flag = !flag
        let a = Boxed { v: i }
        let b = (i, tag)
        let c = Boxed { v: i + 1 }
        let t = Tri.Mk(Boxed { v: i + 2 }, i % 3, Boxed { v: i + 3 })
        let matched = match t {
            Tri.Mk(x, 0, y) | Tri.Mk(x, 1, y) => x.v + y.v
            Tri.Mk(x, _, y) => x.v + y.v + 10
        }
        sum += a.v + b.0 + c.v + matched
    }
    if flag { return sum + int(f) }
    return sum
}
fn main() {
    print(drop_mix(1200))
}
";
    let compiled = compile_source(src).expect("compiles");
    let dis = compiled
        .into_iter()
        .find(|(name, _)| name == "drop_mix")
        .expect("drop_mix")
        .1;
    assert!(dis.contains("DropN "), "expected Op::DropN in:\n{dis}");

    let (o, stats) = compare(src, None, 10_000);
    assert_eq!(o.panic, None);
    assert!(stats.compiled > 0 && stats.entries > 0, "{stats:?}");

    let (_, auto_stats) = compare_auto(src, None, 10_000);
    assert!(
        auto_stats.compiled > 0 && auto_stats.entries > 0,
        "{auto_stats:?}"
    );
}

#[test]
fn hot_list_operations_run_natively_and_match_interpreter() {
    let src_small =
        "fn bench_lists(n: int, xs: List[int], fs: List[float], bs: List[bool]) -> int {
    let mut fv = 0.5
    for i in 0..n {
        xs.push(i * 2)
        fs.push(fv)
        fv += 0.25
        bs.push(i % 2 == 0)
    }
    let m = xs.len()
    for i in 0..m {
        xs[i] = xs[i] + 1
        fs[i] = fs[i] + 1.25
        bs[i] = !bs[i]
    }
    let mut acc = 0
    let mut facc = 0.0
    for i in 0..xs.len() {
        let v = xs[i]
        let f = fs[i]
        if bs[i] {
            acc += v
            facc += f
        } else {
            acc += v + 1
        }
    }
    if facc > 10.0 {
        acc += 1
    }
    return acc + xs.len() + fs.len() + bs.len()
}
fn main() {
    print(bench_lists(60, [], [], []))
}
";
    let compiled = compile_source(src_small).expect("compiles");
    let dis = compiled
        .into_iter()
        .find(|(name, _)| name == "bench_lists")
        .expect("bench_lists")
        .1;
    assert!(dis.contains("ListPush "), "expected Op::ListPush:\n{dis}");
    assert!(dis.contains("ListLen "), "expected Op::ListLen:\n{dis}");
    assert!(dis.contains("ListGetAt "), "expected Op::ListGetAt:\n{dis}");
    assert!(dis.contains("ListSetAt "), "expected Op::ListSetAt:\n{dis}");

    let (o, stats) = compare(src_small, None, 10_000);
    assert_eq!(o.panic, None);
    assert!(stats.compiled > 0, "{stats:?}\n{dis}");
    ran_natively(stats, "bench_lists Always");
    for budget in (0..=o.steps + 2).step_by(13).chain([o.steps - 1, o.steps]) {
        compare(src_small, Some(budget), 10_000);
    }

    let src_auto = src_small.replace("bench_lists(60", "bench_lists(1200");
    let (o, auto_stats) = compare_auto(&src_auto, None, 10_000);
    assert_eq!(o.panic, None);
    ran_natively(auto_stats, "bench_lists Auto");

    // Out-of-bounds and guard panics must exit cleanly at the failing instruction's PC.
    for panic_src in [
        "fn get_oob(xs: List[int], idx: int) -> int {\n    let mut s = 0\n    for i in 0..idx {\n        s += xs[i]\n    }\n    return s\n}\nfn main() { print(get_oob([1, 2, 3], 5)) }\n",
        "fn get_neg(xs: List[int]) -> int => xs[-1]\nfn main() { print(get_neg([1, 2, 3])) }\n",
        "fn set_oob(xs: List[int], idx: int) -> int {\n    for i in 0..idx {\n        xs[i] = i\n    }\n    return xs.len()\n}\nfn main() { print(set_oob([1, 2], 5)) }\n",
        "fn set_neg(xs: List[int]) -> int {\n    xs[-1] = 9\n    return xs.len()\n}\nfn main() { print(set_neg([1, 2])) }\n",
        "fn push_guarded(xs: List[int]) -> int {\n    for _ in xs {\n        xs.push(1)\n    }\n    return xs.len()\n}\nfn main() { print(push_guarded([1, 2])) }\n",
        "fn set_guarded(xs: List[int]) -> int {\n    for _ in xs {\n        xs[0] = 9\n    }\n    return xs[0]\n}\nfn main() { print(set_guarded([1, 2])) }\n",
    ] {
        let (o, _) = compare(panic_src, None, 10_000);
        assert!(o.panic.is_some(), "expected panic for {panic_src}");
    }
}

#[test]
fn hot_fields_strlen_globals_and_store_local_run_natively() {
    let src_small = "const SCALE: int = 3
let FACTOR: int = 5
struct Pt { x: int, y: float, flag: bool }
class Node { val: int, weight: float, active: bool }
fn pick_second[T](a: T, b: T, n: int) -> T {
    let mut cur = a
    for i in 0..n {
        if i % 2 == 0 {
            cur = b
        } else {
            cur = a
        }
    }
    return cur
}
fn compute(n: int, p: Pt, node: Node, label: str) -> int {
    let mut total = 0
    let mut f = 0.0
    for i in 0..n {
        let mut cur = i + SCALE + FACTOR
        cur = cur + p.x + node.val + label.len()
        if p.flag && node.active {
            f += p.y + node.weight
        }
        total += cur
    }
    let bonus = if f > 0.0 { 1 } else { 0 }
    return total + bonus + pick_second(1, 2, n)
}
fn main() {
    let p = Pt { x: 7, y: 1.5, flag: true }
    let node = Node { val: 11, weight: 2.5, active: true }
    print(compute(60, p, node, \"colibri\"))
}
";
    let compiled = compile_source(src_small).expect("compiles");
    let dis = compiled
        .iter()
        .find(|(name, _)| name == "compute")
        .expect("compute")
        .1
        .clone();
    let pick_dis = compiled
        .iter()
        .find(|(name, _)| name == "pick_second")
        .expect("pick_second")
        .1
        .clone();
    assert!(dis.contains("GetField "), "expected Op::GetField:\n{dis}");
    assert!(dis.contains("ObjGet "), "expected Op::ObjGet:\n{dis}");
    assert!(dis.contains("StrLen "), "expected Op::StrLen:\n{dis}");
    assert!(dis.contains("GetGlobal "), "expected Op::GetGlobal:\n{dis}");
    assert!(
        pick_dis.contains("StoreLocal "),
        "expected Op::StoreLocal:\n{pick_dis}"
    );

    let (o, stats) = compare(src_small, None, 10_000);
    assert_eq!(o.panic, None);
    ran_natively(stats, "compute Always");
    for budget in (0..=o.steps + 2).step_by(9).chain([o.steps - 1, o.steps]) {
        compare(src_small, Some(budget), 10_000);
    }

    let src_auto = src_small.replace("compute(60", "compute(1200");
    let (o, auto_stats) = compare_auto(&src_auto, None, 10_000);
    assert_eq!(o.panic, None);
    ran_natively(auto_stats, "compute Auto");

    // Non-scalar list elements and globals run natively without deopting (M1), while non-scalar
    // struct/class field reads still hand back cleanly and match output/steps.
    let mixed = "const TAG: str = \"go\"
struct BoxS { s: str, n: int }
class BoxC { s: str, n: int }
fn mix(n: int, xs: List[str], bs: BoxS, bc: BoxC) -> int {
    let mut acc = 0
    for i in 0..n {
        let a = xs[i % xs.len()]
        let b = bs.s
        let c = bc.s
        let g = TAG
        acc += a.len() + b.len() + c.len() + g.len() + bs.n + bc.n
    }
    return acc
}
fn main() {
    print(mix(80, [\"ab\", \"cde\"], BoxS { s: \"xy\", n: 2 }, BoxC { s: \"z\", n: 3 }))
}
";
    let (o, _) = compare(mixed, None, 10_000);
    assert_eq!(o.panic, None);
}

#[test]
fn struct_and_class_field_writes_and_arith_run_natively() {
    let src_small = "struct Pt { x: int, f: float, flag: bool, label: str }
class Counter { val: int, f: float, tag: str }
fn run_fields(n: int, mut p: Pt, c: Counter) -> int {
    let q = p
    for i in 0..n {
        p.x += 3
        p.x -= 1
        p.x *= 2
        if p.x > 1000 { p.x = i % 7 }
        p.f += 1.5
        p.f -= 0.5
        p.f *= 2.0
        p.f /= 2.0
        if i % 2 == 0 {
            p.flag = true
            p.label = \"even\"
        } else {
            p.flag = false
            p.label = \"odd\"
        }
        c.val += 2
        c.val = c.val + 1
        c.f += 0.25
        c.tag = \"cur\"
    }
    let mut bonus = 0
    if p.flag { bonus += 1 }
    if q.flag { bonus += 10 }
    if p.f > q.f { bonus += 100 }
    if c.f > 1.0 { bonus += 1000 }
    return p.x + p.label.len() + q.x + q.label.len() + c.val + c.tag.len() + bonus
}
fn main() {
    let _g: Map[int, int] = {:}
    let p = Pt { x: 1, f: 2.0, flag: true, label: \"init\" }
    let c = Counter { val: 5, f: 1.0, tag: \"a\" }
    print(run_fields(20, p, c))
}
";
    let compiled = compile_source(src_small).expect("compiles");
    let dis = compiled
        .into_iter()
        .find(|(name, _)| name == "run_fields")
        .expect("run_fields")
        .1;
    for expected in [
        "SetField ",
        "FieldAddI ",
        "FieldSubI ",
        "FieldMulI ",
        "FieldAddF ",
        "FieldSubF ",
        "FieldMulF ",
        "FieldDivF ",
        "PlaceGet ",
        "PlaceSet ",
    ] {
        assert!(dis.contains(expected), "expected {expected} in:\n{dis}");
    }

    let (o, stats) = compare(src_small, None, 10_000);
    assert_eq!(o.panic, None);
    ran_natively(stats, "run_fields Always");
    if !stressed() {
        assert_eq!(stats.exits, 0, "{stats:?}\n{dis}");
    }
    for budget in (0..=o.steps + 2).step_by(17).chain([o.steps - 1, o.steps]) {
        compare(src_small, Some(budget), 10_000);
    }

    let src_auto = src_small.replace("run_fields(20,", "run_fields(1200,");
    let (o, auto_stats) = compare_auto(&src_auto, None, 10_000);
    assert_eq!(o.panic, None);
    ran_natively(auto_stats, "run_fields Auto");

    // Integer overflow on FieldAddI / FieldSubI / FieldMulI traps identically to the interpreter
    // (both unshared and shared/COW structs).
    let max_i = "9223372036854775807";
    let min_i = "(-9223372036854775807 - 1)";
    for (init, op_expr) in [
        (max_i, "p.x += 1"),
        (max_i, "p.x += delta"),
        (min_i, "p.x -= 1"),
        (max_i, "p.x *= 2"),
    ] {
        let ov_src = format!(
            "struct BoxI {{ x: int }}
fn step(mut p: BoxI, delta: int) -> int {{
    let _alias = p
    for i in 0..3 {{
        {op_expr}
    }}
    return p.x + _alias.x
}}
fn main() {{
    print(step(BoxI {{ x: {init} }}, 1))
}}
"
        );
        let (o, stats) = compare(&ov_src, None, 10_000);
        assert!(
            stats.compiled > 0 && stats.entries > 0,
            "{op_expr}: {stats:?}"
        );
        assert!(o.panic.is_some(), "expected overflow panic for {op_expr}");
    }

    // Overwriting a struct or class field holding a Drop-hook object releases it and folds hook
    // panics at statement end identically to the interpreter.
    let drop_src = "class Item { id: int }
impl Drop for Item {
    fn drop(self) {
        if self.id == 2 { panic(\"field_drop_boom\") }
        print(\"drop {self.id}\")
    }
}
struct SBox { it: Item }
class CBox { it: Item }
fn work(mut s: SBox, c: CBox) -> int {
    s.it = Item { id: 10 }
    c.it = Item { id: 20 }
    return s.it.id + c.it.id
}
fn main() {
    print(work(SBox { it: Item { id: 1 } }, CBox { it: Item { id: 3 } }))
}
";
    let (o, _) = compare(drop_src, None, 10_000);
    assert_eq!(o.panic, None);

    let drop_panic_src = drop_src.replace("id: 1 }", "id: 2 }");
    let (o, _) = compare(&drop_panic_src, None, 10_000);
    assert_eq!(o.panic.as_deref(), Some("field_drop_boom"));
}

#[test]
fn map_get_and_set_run_natively_and_match_interpreter() {
    let src_small = "fn bench_maps(
    n: int,
    mi: Map[int, int],
    msi: Map[str, int],
    mis: Map[int, str],
    mss: Map[str, str],
) -> int {
    let mut total = 0
    for i in 0..n {
        let k = i % 8
        mi[k] = i * 2
        mi[k] = mi[k] + 1
        total += mi[k]

        msi[\"k\"] = i
        msi[\"k\"] = msi[\"k\"] + 3
        total += msi[\"k\"]

        mis[k] = \"val\"
        mis[k] = \"updated\"
        total += mis[k].len()

        let sk = \"key\"
        mss[sk] = \"alpha\"
        mss[sk] = \"beta\"
        total += mss[sk].len()
    }
    return total
}
fn main() {
    print(bench_maps(40, {:}, {:}, {:}, {:}))
}
";
    let compiled = compile_source(src_small).expect("compiles");
    let dis = compiled
        .into_iter()
        .find(|(name, _)| name == "bench_maps")
        .expect("bench_maps")
        .1;
    assert!(dis.contains("MapSetAt "), "expected MapSetAt:\n{dis}");
    assert!(dis.contains("MapGetAt "), "expected MapGetAt:\n{dis}");

    let (o, stats) = compare(src_small, None, 10_000);
    assert_eq!(o.panic, None);
    ran_natively(stats, "bench_maps Always");
    if !stressed() {
        assert_eq!(stats.exits, 0, "{stats:?}\n{dis}");
    }
    for budget in (0..=o.steps + 2).step_by(23).chain([o.steps - 1, o.steps]) {
        compare(src_small, Some(budget), 10_000);
    }

    let src_auto = src_small.replace("bench_maps(40,", "bench_maps(1200,");
    let (o, auto_stats) = compare_auto(&src_auto, None, 10_000);
    assert_eq!(o.panic, None);
    ran_natively(auto_stats, "bench_maps Auto");

    // Missing key and iteration-guard panics must match the interpreter cleanly.
    for panic_src in [
        "fn miss_int(m: Map[int, int]) -> int => m[999]\nfn main() { print(miss_int({1: 2})) }\n",
        "fn miss_str(m: Map[str, int]) -> int => m[\"missing\"]\nfn main() { print(miss_str({\"a\": 1})) }\n",
        "fn guarded_map(m: Map[int, int]) -> int {\n    for _ in m {\n        m[1] = 2\n    }\n    return m.len()\n}\nfn main() { print(guarded_map({1: 0})) }\n",
    ] {
        let (o, _) = compare(panic_src, None, 10_000);
        assert!(o.panic.is_some(), "expected panic for {panic_src}");
    }

    // Overwriting a Drop-hook value in a map runs the hook and propagates hook panics.
    let hook_src = "class Bomb { id: int }
impl Drop for Bomb {
    fn drop(self) {
        if self.id == 1 { panic(\"map_hook_boom\") }
    }
}
fn overwrite_hook(m: Map[str, Bomb]) -> int {
    m[\"k\"] = Bomb { id: 2 }
    return m.len()
}
fn main() {
    print(overwrite_hook({\"k\": Bomb { id: 1 }}))
}
";
    let (o, _) = compare(hook_src, None, 10_000);
    assert_eq!(o.panic.as_deref(), Some("map_hook_boom"));
}

#[test]
fn for_list_next_int_float_str_runs_natively() {
    let src_small = "fn sum_ints(xs: List[int], stop_at: int) -> int {
    let mut acc = 0
    for x in xs {
        if x == stop_at {
            break
        }
        acc += x
    }
    return acc
}
fn sum_floats(fs: List[float], stop_at: float) -> float {
    let mut acc = 0.0
    for f in fs {
        if f == stop_at {
            break
        }
        acc += f
    }
    return acc
}
fn sum_strs(ss: List[str], stop_len: int) -> int {
    let mut acc = 0
    for s in ss {
        if s.len() == stop_len {
            break
        }
        acc += s.len()
    }
    return acc
}
fn nested_lists(xs: List[int], fs: List[float], ss: List[str]) -> int {
    let mut acc = 0
    let mut facc = 0.0
    for x in xs {
        for f in fs {
            facc += f
            acc += x
        }
        for s in ss {
            if s.len() == 0 {
                continue
            }
            acc += s.len()
        }
    }
    if facc > 1.0 { acc += 1 }
    return acc
}
fn build_ints(n: int) -> List[int] {
    let mut xs: List[int] = []
    for i in 0..n { xs.push(i) }
    return xs
}
fn build_floats(n: int) -> List[float] {
    let mut fs: List[float] = []
    let mut fv = 0.0
    for i in 0..n {
        fs.push(fv)
        fv += 0.5
    }
    return fs
}
fn main() {
    let ints_many = build_ints(80)
    let floats_many = build_floats(80)
    let strs_many = [\"aa\", \"bbb\", \"c\", \"dddd\", \"ee\", \"fff\", \"gggg\", \"stop\", \"hhhhh\", \"ii\", \"jjj\", \"kkkk\"]
    let a = sum_ints([], -1) + sum_ints([42], -1) + sum_ints(ints_many, -1) + sum_ints(ints_many, 15)
    let bf = sum_floats([], -1.0) + sum_floats([1.5], -1.0) + sum_floats(floats_many, -1.0) + sum_floats(floats_many, 5.0)
    let c = sum_strs([], 99) + sum_strs([\"solo\"], 99) + sum_strs(strs_many, 99) + sum_strs(strs_many, 4)
    let d = nested_lists([1, 2, 3], [1.0, 2.0], [\"a\", \"\", \"bc\"])
    let mut bonus = 0
    if bf > 10.0 { bonus = 1 }
    print(a + c + d + bonus)
}
";
    let compiled = compile_source(src_small).expect("compiles");
    for fname in ["sum_ints", "sum_floats", "sum_strs", "nested_lists"] {
        let dis = compiled
            .iter()
            .find(|(name, _)| name == fname)
            .unwrap_or_else(|| panic!("missing {fname}"))
            .1
            .as_str();
        assert!(
            dis.contains("ForListNext "),
            "expected ForListNext in {fname}:\n{dis}"
        );
        assert!(
            dis.contains("HoldIter "),
            "expected HoldIter in {fname}:\n{dis}"
        );
        assert!(dis.contains("Unhold"), "expected Unhold in {fname}:\n{dis}");
    }

    let (o, stats) = compare(src_small, None, 10_000);
    assert_eq!(o.panic, None);
    ran_natively(stats, "for_list_next Always");
    if !stressed() {
        assert_eq!(stats.exits, 0, "{stats:?}");
    }

    // Also test a long (80-item) List[str] loop with early break.
    let long_str_src = "fn sum_strs(ss: List[str], stop_at: str) -> int {
    let mut acc = 0
    for s in ss {
        if s == stop_at { break }
        acc += s.len()
    }
    return acc
}
fn main() {
    let mut ss: List[str] = []
    for i in 0..80 {
        if i == 30 { ss.push(\"stop\") } else { ss.push(\"item\") }
    }
    print(sum_strs(ss, \"z\") + sum_strs(ss, \"stop\"))
}
";
    let (o, _) = compare(long_str_src, None, 10_000);
    assert_eq!(o.panic, None);

    // Pure `for x in list` helper with tight full budget sweep to exercise ForListNext budget cuts.
    let small_sweep =
        "fn work(empty: List[int], xs: List[int], fs: List[float], ss: List[str]) -> int {
    let mut t = 0
    let mut ft = 0.0
    for _ in empty { t += 1000 }
    for x in xs { t += x }
    for f in fs { ft += f }
    for s in ss { t += s.len() }
    if ft > 1.0 { t += 1 }
    return t
}
fn main() {
    print(work([], [1, 2, 3, 4], [1.5, 2.5], [\"ab\", \"cde\"]))
}
";
    let (base, s_stats) = compare(small_sweep, None, 10_000);
    assert_eq!(base.panic, None);
    ran_natively(s_stats, "small_sweep");
    if !stressed() {
        assert_eq!(s_stats.exits, 0, "{s_stats:?}");
    }
    for budget in 0..=base.steps + 2 {
        compare(small_sweep, Some(budget), 10_000);
    }

    // Exit stress on `for x in list` across `List[int]`, `List[float]`, and `List[str]`.
    let (off, _) = run(small_sweep, NativeMode::Off, None, 10_000);
    for every in [1, 2, 3, 7] {
        let stress_opts = Options {
            native_stress: every,
            ..opts(None, 10_000)
        };
        let o = run_source_native(small_sweep, &stress_opts, Some(NativeMode::Always));
        same(&off, &o, &format!("for_list stress every {every}"));
    }

    // `NativeMode::Auto` via outer hot loop calling `for x in list` functions.
    let src_auto = "fn sum_all(xs: List[int], fs: List[float], ss: List[str]) -> int {
    let mut s = 0
    let mut ft = 0.0
    for x in xs { s += x }
    for f in fs { ft += f }
    for st in ss { s += st.len() }
    if ft > 1.0 { s += 1 }
    return s
}
fn main() {
    let mut total = 0
    let xs = [1, 2, 3, 4]
    let fs = [1.0, 2.0, 3.0]
    let ss = [\"hi\", \"there\"]
    for i in 0..1200 {
        total += sum_all(xs, fs, ss) + i % 3
    }
    print(total)
}
";
    let (o, auto_stats) = compare_auto(src_auto, None, 10_000);
    assert_eq!(o.panic, None);
    // `main`'s loop compiles first and calls `sum_all`, which has no code yet: the call makes it
    // worth compiling, so the loop stays in native code (before, it left at each of the 200
    // calls that remained). The one deopt is not the callee's: it is `main`'s code leaving, now
    // that its loop runs to the end, at the `print` after the loop (the tier does not compile it,
    // and an exit at an op it leaves to the interpreter counts as a deopt). Before, the loop never
    // got there in native code, so `ran_natively`'s count of none held.
    assert!(
        auto_stats.compiled > 0 && auto_stats.entries > 0,
        "{auto_stats:?}"
    );
    // Under the exit stress `main`'s loop leaves before it reaches the call, so the callee is
    // never wanted: the counts are pinned only without it, as everywhere in this file.
    if !stressed() {
        assert!(
            auto_stats.compiled >= 2 && auto_stats.entries < 50 && auto_stats.deopts <= 1,
            "{auto_stats:?}"
        );
    }
}

#[test]
fn fast_scalar_call_returns_run_natively_with_zero_exits() {
    let src_small = "fn fib(n: int) -> int {
    if n < 2 { return n }
    return fib(n - 1) + fib(n - 2)
}
fn add_mul(a: int, b: int) -> int => (a + b) * 3
fn step_f(x: float, y: float) -> float => x * 1.25 + y
fn flip_b(a: bool, b: bool) -> bool => a != b
fn touch_unit(x: int) {
    let _y = x + 1
}
fn id_gen[T](x: T) -> T => x
fn bench_calls(n: int) -> int {
    let mut total = fib(12)
    let mut f = 1.0
    let mut flag = false
    for i in 0..n {
        let a = add_mul(i, i + 1)
        let b = id_gen(i % 7) + id_gen(i % 5)
        f = step_f(f, 0.5)
        if f > 100.0 { f = 1.5 }
        flag = flip_b(flag, i % 2 == 0)
        touch_unit(i)
        if flag {
            total += a + b
        } else {
            total += a - b
        }
    }
    if f > 0.0 { total += 1 }
    return total
}
fn main() {
    print(bench_calls(40))
}
";
    let (o, stats) = compare(src_small, None, 10_000);
    assert_eq!(o.panic, None);
    ran_natively(stats, "fast scalar call returns Always");
    if !stressed() {
        assert_eq!(stats.deopts, 0, "{stats:?}");
        assert!(
            stats.exits <= 1,
            "expected at most one cold-callee handoff exit: {stats:?}"
        );
    }

    // Budget sweep across recursive fib + multi-call loop.
    for budget in (0..=o.steps + 2).step_by(19).chain([o.steps - 1, o.steps]) {
        compare(src_small, Some(budget), 10_000);
    }

    // NativeMode::Auto compiles and runs both the hot loop and recursive fib.
    let src_auto = src_small.replace("bench_calls(40)", "bench_calls(1200)");
    let (o, auto_stats) = compare_auto(&src_auto, None, 10_000);
    assert_eq!(o.panic, None);
    ran_natively(auto_stats, "fast scalar call returns Auto");

    // Exit stress compatibility.
    let (off, _) = run(src_small, NativeMode::Off, None, 10_000);
    for every in [1, 2, 3, 7] {
        let stress_opts = Options {
            native_stress: every,
            ..opts(None, 10_000)
        };
        let o = run_source_native(src_small, &stress_opts, Some(NativeMode::Always));
        same(&off, &o, &format!("fast_calls stress every {every}"));
    }
}

#[test]
fn str_concat_new_struct_new_list_and_eq_run_natively() {
    let src_small = "struct Pair { a: int, b: int, label: str }
fn make_and_check(n: int, prefix: str, target: str) -> int {
    let mut acc = 0
    let mut eq_flag = true
    let pad = \"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\"
    for i in 0..n {
        let joined = prefix + \"-\" + target
        let interp = \"v={i}:{joined}\"
        let p = Pair { a: i, b: i * 2 + 1, label: interp }
        let xs = [p.a, p.b, p.label.len()]
        let ss = [joined, prefix]
        acc += xs[0] + xs[1] + xs[2] + ss.len()
        if joined == target {
            acc += 10
        }
        if p.label != \"never\" {
            acc += 1
        }
        if prefix < target {
            acc += 2
        }
        let b1 = i % 2 == 0
        let b2 = i % 3 == 0
        if b1 == eq_flag && b2 != eq_flag {
            acc += 3
        }
        eq_flag = !eq_flag
        if i % 10 == 0 {
            let big = pad + interp
            acc += big.len()
        }
    }
    return acc
}
fn main() {
    print(make_and_check(30, \"col\", \"bri\"))
}
";
    let compiled = compile_source(src_small).expect("compiles");
    let dis = compiled
        .into_iter()
        .find(|(name, _)| name == "make_and_check")
        .expect("make_and_check")
        .1;
    assert!(dis.contains("StrConcat "), "expected StrConcat in:\n{dis}");
    assert!(dis.contains("NewStruct "), "expected NewStruct in:\n{dis}");
    assert!(dis.contains("NewList "), "expected NewList in:\n{dis}");
    assert!(dis.contains("Binary "), "expected Binary in:\n{dis}");

    let (o, stats) = compare(src_small, None, 10_000);
    assert_eq!(o.panic, None);
    ran_natively(stats, "str_concat/struct/list/eq Always");
    if !stressed() {
        assert_eq!(stats.exits, 0, "{stats:?}\n{dis}");
    }

    // Budget sweep covering StrConcat bytes_steps cuts, NewStruct, NewList, and Binary.
    for budget in (0..=o.steps + 2).step_by(17).chain([o.steps - 1, o.steps]) {
        compare(src_small, Some(budget), 10_000);
    }

    // Tight full sweep on long StrConcat (>= 64 bytes) to hit exact bytes_steps boundary.
    let long_concat = "fn build(n: int) -> int {
    let chunk = \"abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ01\"
    let mut total = 0
    for i in 0..n {
        let s = chunk + \"-{i}\"
        total += s.len()
    }
    return total
}
fn main() {
    print(build(12))
}
";
    let (base_long, long_stats) = compare(long_concat, None, 10_000);
    assert_eq!(base_long.panic, None);
    ran_natively(long_stats, "long_concat");
    if !stressed() {
        assert_eq!(long_stats.exits, 0, "{long_stats:?}");
    }
    for budget in 0..=base_long.steps + 2 {
        compare(long_concat, Some(budget), 10_000);
    }

    // NativeMode::Auto parity.
    let src_auto = src_small.replace("make_and_check(30,", "make_and_check(1200,");
    let (o, auto_stats) = compare_auto(&src_auto, None, 10_000);
    assert_eq!(o.panic, None);
    ran_natively(auto_stats, "str_concat/struct/list/eq Auto");

    // Exit stress compatibility.
    let (off, _) = run(src_small, NativeMode::Off, None, 10_000);
    for every in [1, 2, 3, 7] {
        let stress_opts = Options {
            native_stress: every,
            ..opts(None, 10_000)
        };
        let o = run_source_native(src_small, &stress_opts, Some(NativeMode::Always));
        same(&off, &o, &format!("str_struct_list stress every {every}"));
    }
}

#[test]
fn enums_option_result_and_patterns_run_natively() {
    let src_small = "enum Dir { North, East, South, West }
enum Shape { Point, Circle(int), Rect(int, int) }
class Link { val: int, next: Link? }
fn classify_tag(tag: str, code: int, flag: bool) -> int {
    let a = match code {
        0 | 1 => 10
        2..=5 => 20
        6..10 => 30
        100 => 40
        _ => 1
    }
    let b = match tag {
        \"alpha\" => 5
        \"beta\" => 7
        _ => 2
    }
    let c = match flag {
        true => 3
        false => 4
    }
    return a + b + c
}
fn eval_enums(n: int) -> int {
    let mut acc = 0
    let mut chain: Link? = none
    for i in 0..n {
        let d = if i % 4 == 0 {
            Dir.North
        } else if i % 4 == 1 {
            Dir.East
        } else if i % 4 == 2 {
            Dir.South
        } else {
            Dir.West
        }
        acc += match d {
            Dir.North => 1
            Dir.East => 2
            Dir.South => 3
            Dir.West => 4
        }

        let s = if i % 3 == 0 {
            Shape.Point
        } else if i % 3 == 1 {
            Shape.Circle(i + 1)
        } else {
            Shape.Rect(i + 3, i + 2)
        }
        acc += match s {
            Shape.Point => 5
            Shape.Circle(r) => r
            Shape.Rect(width, height) => width + height
        }

        let opt: int? = if i % 2 == 0 { some(i * 3) } else { none }
        acc += match opt {
            some(v) => v
            none => 1
        }

        let res: Result[int, str] = if i % 5 == 0 { err(\"bad\") } else { ok(i + 7) }
        acc += match res {
            ok(v) => v
            err(msg) => msg.len()
        }

        let tag = if i % 2 == 0 { \"alpha\" } else { \"other\" }
        acc += classify_tag(tag, i % 11, i % 2 == 0)

        chain = some(Link { val: i % 9, next: chain })
    }
    let mut cur = chain
    while let some(node) = cur {
        acc += node.val
        cur = node.next
    }
    return acc
}
fn main() {
    print(eval_enums(24))
}
";
    let compiled = compile_source(src_small).expect("compiles");
    let eval_dis = compiled
        .iter()
        .find(|(name, _)| name == "eval_enums")
        .expect("eval_enums")
        .1
        .as_str();
    let cls_dis = compiled
        .iter()
        .find(|(name, _)| name == "classify_tag")
        .expect("classify_tag")
        .1
        .as_str();
    assert!(
        eval_dis.contains("NewVariant "),
        "expected NewVariant in:\n{eval_dis}"
    );
    assert!(
        eval_dis.contains("TestVariant "),
        "expected TestVariant in:\n{eval_dis}"
    );
    assert!(
        eval_dis.contains("Unpack"),
        "expected Unpack/UnpackMove in:\n{eval_dis}"
    );
    assert!(
        cls_dis.contains("TestInt "),
        "expected TestInt in:\n{cls_dis}"
    );
    assert!(
        cls_dis.contains("TestLit "),
        "expected TestLit in:\n{cls_dis}"
    );
    assert!(
        cls_dis.contains("TestRange "),
        "expected TestRange in:\n{cls_dis}"
    );

    let (o, stats) = compare(src_small, None, 10_000);
    assert_eq!(o.panic, None);
    ran_natively(stats, "enums/option/result Always");
    if !stressed() {
        assert!(
            stats.exits <= 1,
            "expected at most one cold-callee handoff exit: {stats:?}\n{eval_dis}\n{cls_dis}"
        );
    }

    // Strided budget sweep on comprehensive enum/pattern program.
    for budget in (0..=o.steps + 2).step_by(29).chain([o.steps - 1, o.steps]) {
        compare(src_small, Some(budget), 10_000);
    }

    // Full budget sweep (every single step) on a focused enum/Option/Result helper.
    let tiny_sweep = "enum Val { Zero, Pair(int, int) }
fn tiny(n: int) -> int {
    let mut acc = 0
    for i in 0..n {
        let v = if i % 2 == 0 { Val.Zero } else { Val.Pair(i, i + 1) }
        acc += match v {
            Val.Zero => 1
            Val.Pair(x, y) => x + y
        }
        let o: int? = if i % 3 == 0 { none } else { some(i) }
        acc += match o {
            some(x) => x
            none => 0
        }
        let r: Result[int, str] = if i % 2 == 0 { ok(i) } else { err(\"e\") }
        acc += match r {
            ok(x) => x
            err(s) => s.len()
        }
    }
    return acc
}
fn main() {
    print(tiny(8))
}
";
    let (base_tiny, tiny_stats) = compare(tiny_sweep, None, 10_000);
    assert_eq!(base_tiny.panic, None);
    ran_natively(tiny_stats, "tiny enum sweep");
    if !stressed() {
        assert_eq!(tiny_stats.exits, 0, "{tiny_stats:?}");
    }
    for budget in 0..=base_tiny.steps + 2 {
        compare(tiny_sweep, Some(budget), 10_000);
    }

    // NativeMode::Auto parity.
    let src_auto = src_small.replace("eval_enums(24)", "eval_enums(1200)");
    let (o, auto_stats) = compare_auto(&src_auto, None, 10_000);
    assert_eq!(o.panic, None);
    ran_natively(auto_stats, "enums/option/result Auto");

    // Exit stress compatibility.
    let (off, _) = run(src_small, NativeMode::Off, None, 10_000);
    for every in [1, 2, 3, 7] {
        let stress_opts = Options {
            native_stress: every,
            ..opts(None, 10_000)
        };
        let o = run_source_native(src_small, &stress_opts, Some(NativeMode::Always));
        same(&off, &o, &format!("enums stress every {every}"));
    }
}

#[test]
fn tuples_maps_and_classes_run_natively() {
    let src_small = "struct Pt { x: int, y: float }
class Empty {}
class One { a: int }
class Four { a: int, b: float, flag: bool, tag: str }
fn work_agg(n: int) -> int {
    let mut acc = 0
    let mut facc = 0.0
    let mut empty_m: Map[int, int] = {:}
    for i in 0..n {
        let _e = Empty {}
        let one = One { a: i }
        let f = Four { a: i + 1, b: 1.5, flag: i % 2 == 0, tag: \"k\" }
        f.a += 2
        f.b += 0.5
        f.tag = \"ok\"

        let t = (one.a, f.a, f.tag)
        let (ta, tb, ts) = t
        let nested = (Pt { x: i, y: 2.5 }, (t.0 + t.1, f.flag))
        acc += ta + tb + ts.len() + nested.0.x + nested.1.0
        if nested.1.1 {
            facc += f.b + nested.0.y
        }

        empty_m[i % 5] = i
        let mi = {1: i, 2: i + 10, 1: i + 20}
        let ms = {\"a\": i, \"b\": i + 3}
        acc += empty_m[i % 5] + mi[1] + mi[2] + ms[\"a\"] + ms[\"b\"]
    }
    if facc > 1.0 {
        acc += 1
    }
    return acc + empty_m[0]
}
fn main() {
    print(work_agg(20))
}
";
    let compiled = compile_source(src_small).expect("compiles");
    let dis = compiled
        .into_iter()
        .find(|(name, _)| name == "work_agg")
        .expect("work_agg")
        .1;
    for expected in [
        "NewTuple ",
        "GetPath ",
        "NewMap ",
        "MapInsert ",
        "NewObject ",
        "ObjGet ",
        "PlaceSet ",
    ] {
        assert!(dis.contains(expected), "expected {expected} in:\n{dis}");
    }

    let (o, stats) = compare(src_small, None, 10_000);
    assert_eq!(o.panic, None);
    ran_natively(stats, "tuples/maps/classes Always");
    if !stressed() {
        assert_eq!(stats.exits, 0, "{stats:?}\n{dis}");
    }

    // Strided budget sweep on comprehensive tuple/map/class workload.
    for budget in (0..=o.steps + 2).step_by(29).chain([o.steps - 1, o.steps]) {
        compare(src_small, Some(budget), 10_000);
    }

    // Full budget sweep on a focused tuple/map/class helper.
    let tiny_sweep = "class Counter { v: int }
fn tiny(n: int) -> int {
    let mut acc = 0
    let mut m: Map[int, int] = {:}
    for i in 0..n {
        let c = Counter { v: i + 1 }
        c.v += 2
        let t = (c.v, i * 3)
        let lit = {10: t.0, 20: t.1}
        m[i % 3] = lit[10] + lit[20]
        acc += m[i % 3]
    }
    return acc
}
fn main() {
    print(tiny(8))
}
";
    let (base_tiny, tiny_stats) = compare(tiny_sweep, None, 10_000);
    assert_eq!(base_tiny.panic, None);
    ran_natively(tiny_stats, "tiny tuple/map/class sweep");
    if !stressed() {
        assert_eq!(tiny_stats.exits, 0, "{tiny_stats:?}");
    }
    for budget in 0..=base_tiny.steps + 2 {
        compare(tiny_sweep, Some(budget), 10_000);
    }

    // NativeMode::Auto parity.
    let src_auto = src_small.replace("work_agg(20)", "work_agg(1200)");
    let (o, auto_stats) = compare_auto(&src_auto, None, 10_000);
    assert_eq!(o.panic, None);
    ran_natively(auto_stats, "tuples/maps/classes Auto");

    // Exit stress compatibility.
    let (off, _) = run(src_small, NativeMode::Off, None, 10_000);
    for every in [1, 2, 3, 7] {
        let stress_opts = Options {
            native_stress: every,
            ..opts(None, 10_000)
        };
        let o = run_source_native(src_small, &stress_opts, Some(NativeMode::Always));
        same(
            &off,
            &o,
            &format!("tuples_maps_classes stress every {every}"),
        );
    }

    // Duplicate key in a map literal releasing a Drop-hook object propagates hook panics cleanly.
    let hook_src = "class Bomb { id: int }
impl Drop for Bomb {
    fn drop(self) {
        if self.id == 1 { panic(\"map_lit_drop_boom\") }
    }
}
fn dup_map() -> int {
    let m = {1: Bomb { id: 1 }, 1: Bomb { id: 2 }}
    return m.len()
}
fn main() {
    print(dup_map())
}
";
    let (o, _) = compare(hook_src, None, 10_000);
    assert_eq!(o.panic.as_deref(), Some("map_lit_drop_boom"));
}

#[test]
fn match_arm_break_and_continue_with_zero_offset_jmp_compiles_natively() {
    let src = "fn scan(n: int) -> int {
    let mut sum = 0
    for i in 0..n {
        let v = match i % 4 {
            0 => continue
            3 => break
            x => x
        }
        sum += v
    }
    return sum
}
fn main() {
    print(scan(12))
}
";
    let (o, stats) = compare(src, None, 10_000);
    assert_eq!(o.panic, None);
    assert_eq!(o.stdout, "3\n");
    ran_natively(stats, "match arm break/continue");
    if !stressed() {
        assert_eq!(stats.exits, 0, "{stats:?}");
    }
}

/// C2 regression: when a trapping instruction (`ListGetAt`) overwrites a mutable scalar local `x`
/// and throws before writing its destination, `x`'s updated scalar value must still be flushed to
/// `fiber.regs` so a `defer` landing pad observes `20` instead of stale `10`.
#[test]
fn unwind_defer_observes_dirty_scalar_before_trapping_overwrite() {
    let src_always = "fn trap(xs: List[int]) -> int {
    let mut x = 10
    defer { print(x) }
    x = 20
    x = xs[99]
    return x
}
fn main() {
    print(trap([1, 2]))
}
";
    let (o, stats) = compare(src_always, None, 10_000);
    assert_eq!(o.stdout, "20\n");
    assert!(o.panic.is_some(), "expected OOB panic");
    assert!(stats.compiled > 0 && stats.entries > 0, "{stats:?}");

    let src_auto = "fn hot_trap(xs: List[int]) -> int {
    let mut x = 10
    defer { print(x) }
    let mut acc = 0
    for i in 0..1200 {
        acc += i % 5
    }
    x = 20 + (acc % 1)
    x = xs[99]
    return x
}
fn main() {
    print(hot_trap([1, 2]))
}
";
    let (o, auto_stats) = compare_auto(src_auto, None, 10_000);
    assert_eq!(o.stdout, "20\n");
    assert!(o.panic.is_some(), "expected OOB panic");
    assert!(
        auto_stats.compiled > 0 && auto_stats.entries > 0,
        "{auto_stats:?}"
    );
}

/// C3 regression: `Mutex.with` and `mut self` methods mutating scalar `r0` / scalar fields must
/// write back the mutated `r0` to `fiber.regs[callee_base + 0]` on return in Always and Auto modes.
#[test]
fn mut_self_and_mutex_with_scalar_r0_writeback_matches_interpreter() {
    let mutex_src = "fn main() {
    let m = Mutex(0)
    m.with(fn(mut n) {
        for i in 0..2000 {
            n += 1
        }
    })
    print(m.get())
}
";
    let (o, stats) = compare(mutex_src, None, 10_000);
    assert_eq!(o.stdout, "2000\n");
    assert_eq!(o.panic, None);
    ran_natively(stats, "Mutex.with scalar loop Always");

    let (o, auto_stats) = compare_auto(mutex_src, None, 10_000);
    assert_eq!(o.stdout, "2000\n");
    assert_eq!(o.panic, None);
    ran_natively(auto_stats, "Mutex.with scalar loop Auto");

    let mut_self_src = "struct Counter { x: int, y: int }
impl Counter {
    fn inc(mut self, n: int) {
        for i in 0..n {
            self.x += 1
            self.y += i % 3
        }
    }
}
fn run_counter(n: int) -> int {
    let mut c = Counter { x: 0, y: 0 }
    c.inc(n)
    return c.x + c.y
}
fn main() {
    print(run_counter(2000))
}
";
    let (o, stats) = compare(mut_self_src, None, 10_000);
    assert_eq!(o.panic, None);
    ran_natively(stats, "mut self struct loop Always");

    let (o, auto_stats) = compare_auto(mut_self_src, None, 10_000);
    assert_eq!(o.panic, None);
    ran_natively(auto_stats, "mut self struct loop Auto");
}

/// M1 regression: >100-iteration loops doing `List[str]` push/get/set and reading a `str` global
/// stay native without deopting or blacklisting in Always and Auto modes.
#[test]
fn non_scalar_list_and_global_ops_do_not_deopt_or_blacklist() {
    let src_small = "const TAG: str = \"hello\"
fn work(n: int, xs: List[str]) -> int {
    let mut acc = 0
    for i in 0..n {
        xs.push(TAG)
        let s = xs[i]
        xs[i] = \"world\"
        let g = TAG
        acc += s.len() + xs[i].len() + g.len()
    }
    return acc + xs.len()
}
fn main() {
    print(work(200, []))
}
";
    let (o, stats) = compare(src_small, None, 10_000);
    assert_eq!(o.panic, None);
    assert_eq!(o.stdout, "3200\n");
    ran_natively(stats, "M1 List[str] + str global Always");
    if !stressed() {
        assert_eq!(stats.exits, 0, "{stats:?}");
    }

    let src_auto = src_small.replace("work(200,", "work(1200,");
    let (o, auto_stats) = compare_auto(&src_auto, None, 10_000);
    assert_eq!(o.panic, None);
    assert_eq!(o.stdout, "19200\n");
    ran_natively(auto_stats, "M1 List[str] + str global Auto");
}

/// The helpers that read a site or a constant of the running chunk (struct, list, tuple, variant
/// and object construction, projection paths, literal and range tests, string constants) must use
/// the chunk the code was compiled from, not the chunk of the top VM frame. Each callee here is
/// entered through the scalar entry and uses the shape at a low site or constant index, while its
/// caller has a different one at the same index.
#[test]
fn site_and_constant_helpers_in_fast_called_callees_use_their_own_chunk() {
    let src = "struct A { x: int, y: int }
struct B { u: int, v: int }
class C { n: int, s: str }
enum E { P(int), Q }
const CH: char = 'm'
fn mk_struct(n: int) -> int {
    let p = B { u: n, v: 2 }
    return p.u * 10 + p.v
}
fn mk_list(n: int) -> int {
    let l = [n, 1, 2]
    return l.len() + n
}
fn mk_tuple(n: int) -> int {
    let t = (n, 7)
    return t.0 + t.1
}
fn mk_variant(n: int) -> int {
    let e = E.Q
    return match e {
        E.P(k) => k + n
        E.Q => n
    }
}
fn mk_object(n: int) -> int {
    let o = C { n: n, s: \"obj\" }
    return o.n + o.s.len()
}
fn path(n: int) -> int {
    let p = ((n, 3), 4)
    return p.0.1 + p.1
}
fn lit(n: int) -> int {
    let w = \"b\"
    return match w {
        \"a\" => 1
        \"b\" => n % 5
        _ => 3
    }
}
fn range(n: int) -> int {
    let f = CH
    return match f {
        'a'..'f' => 1
        'f'..'s' => n % 3
        _ => 4
    }
}
fn const_k(n: int) -> int {
    let t = \"abcdef\"
    return t.len() + n
}
fn main() {
    let u = \"x\"
    let a = A { x: 5, y: 7 }
    let c = C { n: 1, s: \"zz\" }
    let l = [u, u]
    let t = (u, 1)
    let e = E.P(3)
    let q = ((u, 1), 2)
    let mut s = match u {
        \"y\" => 1000
        _ => match 'b' {
            'x'..'z' => 1
            _ => 0
        }
    }
    for i in 0..300 {
        s += mk_struct(i) + mk_list(i) + mk_tuple(i) + mk_variant(i) + mk_object(i)
        s += path(i) + lit(i) + range(i) + const_k(i)
    }
    print(s + a.x + a.y + c.n + c.s.len() + l.len() + t.1 + q.1 + u.len())
    print(match e {
        E.P(k) => k
        E.Q => 0
    })
}
";
    let (o, stats) = compare(src, None, 10_000);
    assert_eq!(o.panic, None);
    // The loop leaves once, at the `print` after it; the nine callees are all called natively
    // (299 calls each, the first being made by code that is not compiled yet).
    assert!(stats.compiled >= 10 && stats.entries > 0, "{stats:?}");
    if !stressed() {
        if fast_calls_counted() {
            assert_eq!(stats.fast_calls, 9 * 299, "{stats:?}");
        }
        assert_eq!((stats.exits, stats.deopts), (1, 1), "{stats:?}");
    }
}

/// Drop hooks fired from helpers (field overwrite, list set, local store, drop) inside a callee
/// that was entered through the scalar entry, with hooks that spend budget and one that panics:
/// every budget gives the interpreter's output, panic, trace and step count.
#[test]
fn drop_hooks_in_helpers_of_a_fast_called_callee_match_at_every_budget() {
    let src = "class D { n: int }
impl Drop for D {
    fn drop(self) {
        let mut k = 0
        for i in 0..3 { k += i }
        if self.n == 9 { panic(\"boom {self.n}\") }
        print(\"d{self.n}\")
    }
}
struct H { d: D, x: int }
fn work(n: int) -> int {
    let mut h = H { d: D { n: 0 }, x: 0 }
    let xs = [D { n: 100 }]
    let mut s = 0
    for i in 0..n {
        h.d = D { n: i }
        xs[0] = D { n: i + 50 }
        h.x += i
        s += h.x
    }
    return s
}
fn top(n: int) -> int => work(n) + 1
fn main() {
    print(top(6))
    print(top(12))
}
";
    let (off, _) = run(src, NativeMode::Off, None, 10_000);
    let (_, whole) = run(src, NativeMode::Always, None, 10_000);
    // The helpers find their sites: an object construction that declined would be one more
    // deopt (the result is the same either way, only the counters tell).
    if !stressed() {
        assert_eq!((whole.fast_calls, whole.deopts), (1, 37), "{whole:?}");
    }
    let mut entries = 0;
    for budget in 1..=off.steps + 1 {
        let (full, _) = run(src, NativeMode::Off, Some(budget), 10_000);
        let (on, stats) = run(src, NativeMode::Always, Some(budget), 10_000);
        assert_eq!(
            stats.panicked, 0,
            "the compiler panicked at budget {budget}"
        );
        same(&full, &on, &format!("Always, budget {budget}"));
        let (auto, _) = run(src, NativeMode::Auto, Some(budget), 10_000);
        same(&full, &auto, &format!("Auto, budget {budget}"));
        entries += stats.entries;
    }
    assert!(entries > 0, "native code never ran");
}

// ---- frame observers while compiled callees are live (native frame records) ----
//
// A callee entered through the scalar entry has no VM frame until something looks at the frames.
// Every test below makes one observer look at a stack whose upper frames are such callees, and
// compares what it sees with the interpreter's.

/// Three compiled functions deep, `leaf` overwrites an object whose `Drop` hook panics for one
/// value: the hook runs inside a helper, and the panic is raised at the next statement end with
/// the stack `top -> mid -> leaf -> main`. The frames' pcs decide which `defer`s the unwinding runs.
const HOOK_CHAIN: &str = "class D { n: int }
impl Drop for D {
    fn drop(self) {
        let mut k = 0
        for i in 0..3 { k += i }
        if self.n == 7 { panic(\"hook {self.n}\") }
        print(\"d{self.n}\")
    }
}
fn leaf(n: int) -> int {
    let mut d = D { n: n }
    defer print(\"leaf {n}\")
    let k = n * 2
    d = D { n: n + 100 }
    let m = k + 1
    return m + d.n
}
fn mid(n: int) -> int {
    defer print(\"mid {n}\")
    let a = leaf(n)
    return a + 1
}
fn top(n: int) -> int {
    defer print(\"top {n}\")
    let b = mid(n)
    return b + 1
}
fn main() {
    let mut t = 0
    for i in 0..12 { t += top(i) }
    print(t)
}
";

#[test]
fn a_hook_panic_in_a_callee_three_frames_deep_has_the_callees_trace() {
    let (o, stats) = compare(HOOK_CHAIN, None, 10_000);
    let panic = o.panic.as_deref().unwrap_or_default();
    assert!(panic.contains("hook 7"), "{panic}");
    // The hook's own frame is the whole trace; what the callees' frames say is which `defer`s
    // run as the panic unwinds (the pc of each decides): all three, innermost first.
    assert!(o.stdout.ends_with("mid 7\ntop 7\n"), "{:?}", o.stdout);
    assert!(o.stdout.contains("leaf 7\n"), "{:?}", o.stdout);
    if !stressed() {
        // Calls from compiled code: top, mid and leaf, 7 times each (the first call of top is
        // made by code that is not compiled yet).
        assert!(!fast_calls_counted() || stats.fast_calls >= 14, "{stats:?}");
    }
    let (a, _) = compare_auto(HOOK_CHAIN, None, 10_000);
    assert_eq!(a.trace, o.trace);
}

/// The same chain at every budget (the hook spends budget too), in always and auto.
#[test]
fn a_hook_in_a_callee_three_frames_deep_matches_at_every_budget() {
    let (off, _) = run(HOOK_CHAIN, NativeMode::Off, None, 10_000);
    let mut entries = 0;
    for budget in 1..=off.steps + 1 {
        let (full, _) = run(HOOK_CHAIN, NativeMode::Off, Some(budget), 10_000);
        let (on, stats) = run(HOOK_CHAIN, NativeMode::Always, Some(budget), 10_000);
        assert_eq!(
            stats.panicked, 0,
            "the compiler panicked at budget {budget}"
        );
        same(&full, &on, &format!("Always, budget {budget}"));
        entries += stats.entries;
    }
    assert!(entries > 0, "native code never ran");
}

/// The depth limit met at every depth with hooks firing in the callees.
#[test]
fn a_hook_in_a_callee_matches_at_every_depth_limit() {
    for depth in 1..=8 {
        compare(HOOK_CHAIN, None, depth);
    }
}

/// A hook that runs compiled code of its own (a recursion through the scalar entry, in a nested
/// activation) while the callee that fired it has records below it, and a hook that drops another
/// object whose hook panics.
#[test]
fn a_hook_that_runs_compiled_code_in_a_callee_with_records_below_it() {
    let src = "class Inner { n: int }
impl Drop for Inner {
    fn drop(self) {
        if self.n == 5 { panic(\"inner {self.n}\") }
    }
}
class Outer { n: int, inner: Inner }
fn fibr(n: int) -> int {
    if n < 2 { return n }
    return fibr(n - 1) + fibr(n - 2)
}
impl Drop for Outer {
    fn drop(self) {
        print(\"outer {self.n} {fibr(self.n % 7 + 3)}\")
    }
}
fn leaf(n: int) -> int {
    let mut o = Outer { n: n, inner: Inner { n: n } }
    let k = n + 1
    o = Outer { n: n + 50, inner: Inner { n: n + 50 } }
    return k + o.n
}
fn mid(n: int) -> int {
    let r = leaf(n)
    return r * 2
}
fn top(n: int) -> int => mid(n) + 1
fn main() {
    let mut t = 0
    for i in 0..9 { t += top(i) }
    print(t)
}
";
    let (o, stats) = compare(src, None, 10_000);
    assert!(
        o.panic.as_deref().is_some_and(|p| p.contains("inner 5")),
        "{:?}",
        o.panic
    );
    if !stressed() {
        assert!(stats.fast_calls > 20, "{stats:?}");
    }
    let (off, _) = run(src, NativeMode::Off, None, 10_000);
    for budget in (1..=off.steps + 1).step_by(5) {
        compare(src, Some(budget), 10_000);
    }
}

/// Safepoint slices (what a profiler or the memory check ask for) end native code inside the
/// chain: the run counts as many safepoints as the interpreter's and ends the same way.
#[test]
fn a_safepoint_slice_in_a_chain_of_compiled_callees_ends_like_the_interpreters() {
    let src = "fn leaf(n: int) -> int {
    let mut a = 0
    for i in 0..n { a += i % 3 }
    return a
}
fn mid(n: int) -> int => leaf(n) + leaf(n + 1)
fn top(n: int) -> int => mid(n) + mid(n + 2)
fn main() {
    let mut t = 0
    for i in 0..30 { t += top(i) }
    print(t)
}
";
    for slice in [1u32, 2, 3, 5, 7, 11, 64] {
        let o = Options {
            safepoint_slice: Some(slice),
            ..Options::default()
        };
        let off = run_source_native(src, &o, Some(NativeMode::Off));
        let on = run_source_native(src, &o, Some(NativeMode::Always));
        same(&off, &on, &format!("slice {slice}"));
        assert_eq!(off.safepoints, on.safepoints, "safepoints, slice {slice}");
        assert!(on.native.entries > 0, "{:?}", on.native);
    }
}

/// A profiler samples the stack of real frames, and a compiled callee that has only a record has
/// none: a profiled run never enters native code (the tier's policy, pinned here), and its
/// samples are the interpreter's, `main;top;mid;leaf` and the lines they were at.
#[test]
fn a_profiled_run_enters_no_native_code_and_samples_the_whole_chain() {
    let src = "fn leaf(n: int) -> int {
    let mut a = 0
    for i in 0..n { a += i % 3 }
    return a
}
fn mid(n: int) -> int => leaf(n) + leaf(n + 1)
fn top(n: int) -> int => mid(n) + mid(n + 2)
fn main() {
    let mut t = 0
    for i in 0..60 { t += top(i) }
    print(t)
}
";
    let o = Options {
        profile: true,
        ..Options::default()
    };
    let off = run_source_native(src, &o, Some(NativeMode::Off));
    let on = run_source_native(src, &o, Some(NativeMode::Always));
    same(&off, &on, "profiled");
    assert_eq!(off.profile, on.profile);
    assert!(
        off.profile.iter().any(|(stack, _, _)| stack.ends_with(&[
            "top".into(),
            "mid".into(),
            "leaf".into()
        ])),
        "{:?}",
        off.profile
    );
    assert_eq!(on.native.entries, 0, "{:?}", on.native);
    // Without the profiler the same program does run natively.
    let plain = run_source_native(src, &Options::default(), Some(NativeMode::Always));
    assert!(plain.native.entries > 0, "{:?}", plain.native);
}

/// A coroutine is started, and joined, by a compiled callee three frames deep: `go` and `join` are
/// instructions native code leaves for, so the coroutine and the parked chain are made from
/// frames, and a panic in the coroutine reaches the chain with its trace.
#[test]
fn coroutines_started_and_joined_inside_a_chain_of_compiled_callees() {
    let src = "fn work(n: int) -> int {
    if n == 11 { return 10 / (n - 11) }
    return n * 3
}
fn leaf(n: int) -> int {
    let c = go work(n)
    return c.join() + 1
}
fn mid(n: int) -> int => leaf(n) + 1
fn top(n: int) -> int => mid(n) + 1
fn main() {
    let mut t = 0
    for i in 0..30 { t += top(i) }
    print(t)
}
";
    let (o, stats) = compare(src, None, 10_000);
    assert!(o.panic.is_some(), "the coroutine panics at 11");
    assert!(stats.entries > 0, "{stats:?}");
    assert!(
        stressed() || !fast_calls_counted() || stats.fast_calls >= 10,
        "{stats:?}"
    );
    let (off, _) = run(src, NativeMode::Off, None, 10_000);
    for budget in (1..=off.steps + 1).step_by(7) {
        compare(src, Some(budget), 10_000);
    }
}

/// A `Drop` hook that runs while a compiled callee is live (entered through the scalar entry, so
/// no activation holds its code) makes the interpreter compile that same callee again (its loop's
/// back edge asks for an entry the first compile did not make). The callee's code from before
/// goes on running when the hook returns: its call sites, its exits and its descriptors must still
/// be the ones it was compiled with.
const RECOMPILED_UNDER_ITSELF: &str = "class D { n: int }
impl Drop for D {
    fn drop(self) {
        if self.n == 3 { print(\"hook {spin(-1)}\") }
    }
}
fn step(n: int) -> int => n + 1
fn spin(n: int) -> int {
    let mut s = 0
    for i in 0..4 {
        if n < 0 { print(\"in hook {i}\") }
        s += i
    }
    if n > 0 {
        let mut d = D { n: n }
        let k = s * 2
        d = D { n: n * 10 + 5 }
        s += step(k) + d.n
        print(\"after {s}\")
        s += step(s)
    }
    return s
}
fn caller(n: int) -> int => spin(n) + 1
fn main() {
    let mut t = 0
    for i in 1..6 { t += caller(i) }
    print(t)
}
";

#[test]
fn a_callee_compiled_again_by_a_hook_while_it_runs_keeps_its_own_code() {
    let (o, stats) = compare(RECOMPILED_UNDER_ITSELF, None, 10_000);
    assert!(o.stdout.contains("in hook 3\nhook 6\n"), "{:?}", o.stdout);
    if !stressed() {
        assert!(stats.fast_calls >= 3, "{stats:?}");
    }
    let (off, _) = run(RECOMPILED_UNDER_ITSELF, NativeMode::Off, None, 10_000);
    for budget in (1..=off.steps + 1).step_by(3) {
        compare(RECOMPILED_UNDER_ITSELF, Some(budget), 10_000);
    }
}

#[test]
fn some_of_a_new_object_runs_natively_with_the_interpreters_result() {
    let src = "class Node {
    value: int
    next: Node?
}
class Res {
    n: int
}
impl Drop for Res {
    fn drop(self) { print(\"drop {self.n}\") }
}
fn build(n: int) -> Node? {
    let mut head: Node? = none
    for i in 0..n {
        head = some(Node { value: i, next: head })
    }
    let last = some(Node { value: 100, next: head })
    return last
}
fn walk(n: int) -> int {
    let mut cur = build(n)
    let mut total = 0
    while let some(x) = cur {
        total += x.value
        cur = x.next
    }
    return total
}
fn main() {
    print(walk(20))
    let mut r = some(Res { n: 1 })
    r = some(Res { n: 2 })
    print(walk(5))
}
";
    let dis = compile_source(src).expect("compiles");
    let dis = dis
        .into_iter()
        .find(|(n, _)| n == "build")
        .expect("build")
        .1;
    assert!(
        dis.contains("NewSomeObj "),
        "expected NewSomeObj in:\n{dis}"
    );
    let (o, stats) = compare(src, None, 10_000);
    assert_eq!(o.panic, None);
    assert_eq!(o.stdout, "290\ndrop 1\n110\ndrop 2\n");
    ran_natively(stats, "some(object) in Always");
    compare_auto(src, None, 10_000);
    for budget in (0..=o.steps + 2).step_by(23) {
        compare(src, Some(budget), 10_000);
    }
}

#[test]
fn a_constructor_that_takes_the_overwritten_local_runs_natively_with_the_interpreters_result() {
    // `NewSomeObj`, a class of one, two and three fields, with and without a hook:
    // each statement overwrites the local its constructor takes.
    let src = "class One {
    next: One?
}
class Node {
    value: int
    next: Node?
}
class Three {
    a: int
    next: Three?
    b: str
}
class Res {
    n: int
    next: Res?
}
impl Drop for Res {
    fn drop(self) { print(\"drop {self.n}\") }
}
fn build(n: int) -> int {
    let mut o: One? = none
    let mut h: Node? = none
    let mut t: Three? = none
    let mut r: Res? = none
    for i in 0..n {
        o = some(One { next: o })
        h = some(Node { value: i, next: h })
        t = some(Three { a: i, next: t, b: \"x\" })
        r = some(Res { n: i, next: r })
    }
    let mut total = 0
    while let some(x) = h {
        total += x.value
        h = x.next
    }
    return total
}
fn main() {
    print(build(6))
}
";
    let d = compile_source(src).expect("compiles");
    let d = d.into_iter().find(|(n, _)| n == "build").expect("build").1;
    assert!(d.matches("take #").count() >= 4, "{d}");
    let (o, stats) = compare(src, None, 10_000);
    assert_eq!(o.panic, None);
    ran_natively(stats, "a constructor that takes a local");
    compare_auto(src, None, 10_000);
    for budget in (0..=o.steps + 2).step_by(31) {
        compare(src, Some(budget), 10_000);
    }
}

// ---- a function that calls itself by its own machine function ----

/// Whether compiled code counts the calls a function makes to itself (`NativeStats::self_calls`;
/// `native-test-env` only, like `fast_calls`).
fn self_calls_counted() -> bool {
    fast_calls_counted() && !stressed()
}

/// Recursive functions of every shape a scalar entry has: one, two and three parameters, a float
/// and a bool and a unit result, two self-calls and a call of another function in one body, a
/// self-call inside a loop (entered at the loop's head as well), and one that overflows deep down.
/// Each is small enough to cut the budget at every step.
const SELF_RECURSIVE: &[(&str, &str)] = &[
    (
        "arity 1",
        "fn fib(n: int) -> int {
    if n < 2 { return n }
    return fib(n - 1) + fib(n - 2)
}
fn main() { print(fib(9)) }
",
    ),
    (
        "arity 2",
        "fn ack(m: int, n: int) -> int {
    if m == 0 { return n + 1 }
    if n == 0 { return ack(m - 1, 1) }
    return ack(m - 1, ack(m, n - 1))
}
fn main() { print(ack(2, 2)) }
",
    ),
    (
        "arity 3, every argument slot used",
        "fn tri(a: int, b: int, c: int) -> int {
    if a == 0 { return b * 2 + c }
    return tri(a - 1, b + c, a) + 1
}
fn main() { print(tri(14, 1, 2)); print(tri(14, 1, 2)) }
",
    ),
    (
        "a float parameter and result",
        "fn pw(x: float, n: int) -> float {
    if n == 0 { return 1.0 }
    return x * pw(x, n - 1)
}
fn main() { print(pw(1.5, 9)); print(pw(1.5, 9)) }
",
    ),
    (
        "a bool result",
        "fn par(n: int) -> bool {
    if n == 0 { return true }
    return !par(n - 1)
}
fn main() { print(par(11)); print(par(11)) }
",
    ),
    (
        "a unit result",
        "fn count(n: int) {
    if n > 0 { count(n - 1) }
}
fn main() {
    count(12)
    count(12)
    print(\"done\")
}
",
    ),
    (
        "two self-calls and another function's",
        "fn bump(x: int) -> int => x + 1
fn mix(n: int) -> int {
    if n < 2 { return n }
    return bump(mix(n - 1)) + mix(n - 2)
}
fn main() { print(mix(8)) }
",
    ),
    (
        "mutual recursion is not a self-call",
        "fn is_even(n: int) -> bool {
    if n == 0 { return true }
    return is_odd(n - 1)
}
fn is_odd(n: int) -> bool {
    if n == 0 { return false }
    return is_even(n - 1)
}
fn main() { print(is_even(9)); print(is_odd(9)) }
",
    ),
    (
        "a self-call in a loop",
        "fn walk(n: int) -> int {
    let mut t = 0
    for i in 0..3 {
        if n > 0 { t += walk(n - 1) }
        t += i
    }
    return t
}
fn main() { print(walk(4)) }
",
    ),
    (
        "an overflow deep in the recursion",
        "fn grow(n: int, x: int) -> int {
    if n == 0 { return x }
    return grow(n - 1, x * 3) + 1
}
fn main() { print(grow(20, 1)); print(grow(20, 1)); print(grow(45, 1)) }
",
    ),
];

/// The depths that cut a recursion of a few dozen frames at a call, at the call before it and
/// somewhere else.
const DEPTHS: [usize; 8] = [1, 2, 3, 5, 8, 13, 40, 10_000];

#[test]
fn a_function_that_calls_itself_runs_as_the_interpreter_does_at_every_budget_and_depth() {
    for (what, src) in SELF_RECURSIVE {
        let (base, stats) = compare(src, None, 10_000);
        ran_natively(stats, what);
        let is_self_recursive = !what.starts_with("mutual");
        if self_calls_counted() && is_self_recursive && !what.starts_with("an overflow") {
            assert!(
                stats.self_calls > 0,
                "{what}: no direct self-call: {stats:?}"
            );
        }
        if self_calls_counted() && !is_self_recursive {
            assert_eq!(stats.self_calls, 0, "{what}: {stats:?}");
        }
        compare_auto(src, None, 10_000);
        // Every budget, in `always` and (at a stride) `auto`.
        for budget in 0..=base.steps + 2 {
            compare(src, Some(budget), 10_000);
        }
        for budget in (0..=base.steps + 2).step_by(5) {
            compare_auto(src, Some(budget), 10_000);
        }
        // Every depth limit around the recursion.
        for depth in DEPTHS {
            compare(src, None, depth);
        }
    }
}

/// A recursion deeper than the register file and the record buffer start with (they grow by the
/// slow path), cut by every depth limit around it, and one deeper than the limit allows.
#[test]
fn a_deep_self_recursion_grows_what_it_needs_and_stops_at_the_depth_limit() {
    let src = "fn sum(n: int) -> int {
    if n == 0 { return 0 }
    return n + sum(n - 1)
}
fn main() { print(sum(3000)); print(sum(3000)) }
";
    let (o, stats) = compare(src, None, 10_000);
    assert_eq!(o.stdout, "4501500\n4501500\n");
    ran_natively(stats, "sum");
    if self_calls_counted() {
        assert!(stats.self_calls >= 2999, "{stats:?}");
    }
    for depth in [
        100, 255, 256, 257, 511, 512, 513, 1000, 2999, 3000, 3001, 3002,
    ] {
        let (o, _) = compare(src, None, depth);
        assert_eq!(
            o.panic.is_some(),
            depth < 3002,
            "depth {depth}: {:?}",
            o.panic
        );
    }
    // The register file is wide already when the recursion starts: a first, fatter recursion
    // leaves the room, so that the window checks of the direct path pass where a cold start would
    // grow the file (by the slow path, which has a depth check of its own). The limit is then met
    // by a direct call, at every depth around it.
    let warm = "fn fat(n: int) -> int {
    if n == 0 { return 0 }
    let a = n + 1
    let b = a * 2
    let c = b + a
    let d = c - b
    let e = d + c
    let f = e - d
    let g = f * 2
    let h = g - f
    return fat(n - 1) + h - f + a - a + 1
}
fn thin(n: int) -> int {
    if n == 0 { return 0 }
    return 1 + thin(n - 1)
}
fn main() {
    print(fat(40))
    print(thin(100))
}
";
    for depth in [45, 50, 60, 80, 99, 100, 101, 102, 103] {
        let (o, stats) = compare(warm, None, depth);
        assert_eq!(
            o.panic.is_some(),
            depth < 102,
            "depth {depth}: {:?}",
            o.panic
        );
        if self_calls_counted() && depth >= 102 {
            assert!(stats.self_calls >= 90, "{stats:?}");
        }
    }
    let (o, stats) = compare(warm, None, 10_000);
    assert_eq!(o.panic, None);
    if self_calls_counted() {
        assert!(stats.self_calls >= 90, "{stats:?}");
    }
}

const MATH_LOOP: &str = "fn main() {
    let mut s = 0.0
    let mut x = 0.0
    for i in 0..300 {
        x += 0.01
        let t = x * x + x * 3.0 - 1.0
        s += (t * 1.5).atan2(x * 0.5 + 1.0) * 0.5 + t.sin() * x + x.pow(1.5) - t * 0.25
    }
    print(s)
}
";

/// The math instruction is not compiled yet (real-time design section 4, native in a later
/// step): native code leaves for the interpreter at it, and the program does what it does without
/// the tier, to the step, and in the same bits.
#[test]
fn math_instructions_leave_native_code_cleanly() {
    let (off, _) = run(MATH_LOOP, NativeMode::Off, None, 10_000);
    assert_eq!(off.panic, None);
    let (o, stats) = compare(MATH_LOOP, None, 10_000);
    assert_eq!(o.stdout, off.stdout);
    assert!(stats.compiled > 0, "nothing was compiled: {stats:?}");
    assert!(
        stats.exits > 0,
        "native code never left at a math instruction: {stats:?}"
    );
    for budget in (0..=o.steps + 2).step_by(11).chain([o.steps - 1, o.steps]) {
        compare(MATH_LOOP, Some(budget), 10_000);
    }
    let (a, _) = compare_auto(MATH_LOOP, None, 10_000);
    assert_eq!(a.stdout, off.stdout);
}

/// Range patterns on every integer type, native against the interpreter: a `u64` above `i64::MAX`
/// is above a small bound, a negative `int` is below one, and the open and exclusive forms.
#[test]
fn range_patterns_match_the_interpreters_on_every_integer_type() {
    let src = "fn big(x: u64) -> int {
    match x {
        0..=9 => { return 1 }
        10..9223372036854775808 => { return 2 }
        9223372036854775808..=18446744073709551614 => { return 3 }
        _ => { return 4 }
    }
}
fn open_u(x: u64) -> int {
    match x {
        ..5 => { return 1 }
        5..=7 => { return 2 }
        8.. => { return 3 }
        _ => { return 0 }
    }
}
fn small(x: i8) -> int {
    match x {
        ..-100 => { return 1 }
        -100..=-1 => { return 2 }
        0..50 => { return 3 }
        50..=127 => { return 4 }
        _ => { return 0 }
    }
}
fn wide(x: int) -> int {
    match x {
        ..=-1 => { return 1 }
        0..10 => { return 2 }
        10.. => { return 3 }
        _ => { return 0 }
    }
}
fn main() {
    let mut a = 0
    for i in 0..400 {
        let u = u64(i)
        a += big(u) + big(u64(18446744073709551615) - u) + big(u64(9223372036854775808) + u)
        a += open_u(u % u64(12)) + open_u(u64(18446744073709551615) - u)
        a += small(i8(i % 256 - 128)) + wide(i - 200) + wide(i * 20000000000000000 - 4000000000000000000)
    }
    print(a)
}
";
    // A `u64` match gives the frame back to the interpreter now and then (as a literal `u64`
    // pattern does), so what is asserted is that native code ran and that the output is the same.
    let (o, stats) = compare(src, None, 10_000);
    assert_eq!(o.panic, None);
    assert!(stats.compiled > 0 && stats.entries > 0, "{stats:?}");
    compare_auto(src, None, 10_000);
}

/// A loop that compiled code runs, calling a small function with no loop of its own, must not
/// leave native code at every call (the callee used to stay interpreted, and each call exited the
/// loop's code and came back by a new entry: several times slower than the interpreter). Counts
/// the entries and the direct calls, not time.
#[test]
fn a_compiled_loop_calls_a_small_function_without_leaving_native_code() {
    if stressed() {
        return; // an exit stress leaves native code every few instructions by design
    }
    let src = "fn add1(x: int) -> int => x + 1
fn loop_call() -> int {
    let mut s = 0
    for i in 0..100000 { s = add1(s) }
    return s
}
fn main() { print(loop_call()) }
";
    let off = run_source_native(src, &Options::default(), Some(NativeMode::Off));
    let auto = run_source_native(src, &Options::default(), Some(NativeMode::Auto));
    same(&off, &auto, "add1 loop");
    assert_eq!(auto.stdout, "100000\n");
    let s = auto.native;
    assert_eq!(s.panicked, 0);
    // The loop's code and the callee's are compiled, and the calls go from one to the other.
    assert!(s.compiled >= 2, "{s:?}");
    // The inline-record calls are counted by `native-test-env` code only.
    assert!(!fast_calls_counted() || s.fast_calls >= 90_000, "{s:?}");
    assert!(s.entries < 50 && s.exits < 50, "{s:?}");
}

/// A function with a loop that calls an uncompilable one only on a cold branch keeps its native
/// code for the native code that calls it: the calls of `peek` the warm-up makes (it is wanted by
/// compiled code and compiled or not) change nothing for `f`'s own code. `f` has a loop and calls
/// `peek` only when `x` is negative; the warm-up calls it with a negative one, the hot loop with a
/// positive one. The hot loop and `f` both run to the end in native code (6+ instructions an
/// iteration; a loop that left native code at every call of `f` would stop at a few percent of
/// them).
#[test]
fn a_function_with_a_cold_uncompilable_call_keeps_native_code_for_native_callers() {
    if stressed() {
        return;
    }
    let src = "class P { pos: int, src: Bytes }
fn peek(p: P) -> int => if p.pos < p.src.len() { int(p.src[p.pos]) } else { 0 }
fn f(p: P, x: int) -> int {
    let mut s = 0
    for j in 0..3 { s += j }
    if x < 0 { s += peek(p) }
    return s
}
fn warm(p: P) -> int {
    let mut t = 0
    for i in 0..2000 { t += f(p, -1) }
    return t
}
fn hot(p: P) -> int {
    let mut t = 0
    for i in 0..200000 { t += f(p, i) }
    return t
}
fn main() {
    let p = P { pos: 1, src: \"abcdef\".to_bytes() }
    print(warm(p))
    print(hot(p))
}
";
    let off = run_source_native(src, &Options::default(), Some(NativeMode::Off));
    let auto = run_source_native(src, &Options::default(), Some(NativeMode::Auto));
    same(&off, &auto, "cold f");
    let s = auto.native;
    assert_eq!(s.panicked, 0);
    assert!(s.compiled >= 2, "{s:?}");
    // 200000 iterations of the hot loop and of `f`'s own loop (3 trips): well over 3 million
    // instructions when both stay native; the warm-up is a few ten thousand.
    assert!(!fast_calls_counted() || s.insns >= 3_000_000, "{s:?}");
}

/// What a call from native code reopens is a callee the tier declined only for having no loop and
/// no recursion. One it declined for another reason (here a chunk with more instructions than
/// `MAX_CODE`) stays declined: the decline is not reopened, which `declined` would count again.
#[test]
fn a_chunk_declined_for_another_reason_is_not_reopened_by_a_native_caller() {
    if stressed() {
        return;
    }
    let mut body = String::new();
    for i in 0..1500 {
        body.push_str(&format!("    s = s + x * {} + {}\n", i % 7 + 1, i));
    }
    let src = format!(
        "fn big(x: int) -> int {{
    let mut s = 0
{body}    return s
}}
fn warm() -> int {{
    let mut t = 0
    for i in 0..600 {{ t = t + big(i) % 1000 + big(i + 1) % 1000 }}
    return t
}}
fn loop_call() -> int {{
    let mut t = 0
    for i in 0..5000 {{ t = t + big(i) % 1000 }}
    return t
}}
fn main() {{
    print(warm())
    print(loop_call())
}}
"
    );
    let off = run_source_native(&src, &Options::default(), Some(NativeMode::Off));
    let auto = run_source_native(&src, &Options::default(), Some(NativeMode::Auto));
    same(&off, &auto, "big callee");
    let s = auto.native;
    assert_eq!(s.panicked, 0);
    // `warm` runs `big` past the threshold in the interpreter, so it is declined (by size) before
    // `loop_call`'s loop is compiled. Only that loop is compiled; the calls it makes from native
    // code do not reopen `big`, which would be declined a second time.
    assert_eq!(s.compiled, 1, "{s:?}");
    assert_eq!(s.declined, 1, "{s:?}");
}
