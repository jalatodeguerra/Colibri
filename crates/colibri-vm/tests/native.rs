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

/// Whether the exit stress is on for the whole run (`COLIBRI_TEST_NATIVE_STRESS`, the CI step that
/// forces an exit every few instructions). It changes what the counters of the tier say by design
/// (entries and exits are many more), so a test that pins a counter checks the results only.
fn stressed() -> bool {
    std::env::var_os("COLIBRI_TEST_NATIVE_STRESS").is_some()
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
        assert_eq!(stats.fast_calls, 464, "{stats:?}");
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
        assert!(stats.fast_calls >= 40, "{stats:?}");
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
    return a + s.len()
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
/// divisions), and nothing a program can see changes, with and without a budget that cuts it.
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
