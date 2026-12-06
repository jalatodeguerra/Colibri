//! The native tier (`--features native`) against the interpreter: the same output, panic, trace
//! and budget steps, with the native code really entered (a run that never left the interpreter
//! would pass any comparison).
#![cfg(feature = "native")]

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
    same(
        &off,
        &on,
        &format!("budget {budget:?}, depth {depth}: {src}"),
    );
    (on, stats)
}

fn compare_auto(src: &str, budget: Option<u64>, depth: usize) -> (Outcome, NativeStats) {
    let (off, _) = run(src, NativeMode::Off, budget, depth);
    let (auto, stats) = run(src, NativeMode::Auto, budget, depth);
    same(
        &off,
        &auto,
        &format!("auto, budget {budget:?}, depth {depth}: {src}"),
    );
    (auto, stats)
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
        m[i % 16] = i
    }
    return sum + m.len()
}
fn main() {
    print(work(150, {:}))
}
";
    let (o, stats) = compare(src_always, None, 10_000);
    assert_eq!(o.panic, None);
    assert!(stats.compiled > 0, "{stats:?}");
    // Entry 0 (start of `work`) deopts once; entry 1 (loop head) deopts DEOPT_LIMIT + 1 = 65
    // times before being marked dead, rather than deopting on all 149 back edges.
    assert_eq!(stats.deopts, 66, "{stats:?}");
    assert_eq!(stats.entries, 66, "{stats:?}");

    let src_auto = src_always.replace("work(150, {:})", "work(1200, {:})");
    let (o, auto_stats) = compare_auto(&src_auto, None, 10_000);
    assert_eq!(o.panic, None);
    assert!(auto_stats.compiled > 0, "{auto_stats:?}");
    assert_eq!(auto_stats.deopts, 65, "{auto_stats:?}");
    assert_eq!(auto_stats.entries, 65, "{auto_stats:?}");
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
    let src_small = "fn bench_lists(n: int, xs: List[int], fs: List[float], bs: List[bool]) -> int {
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
struct Pt { x: int, y: float, ok: bool }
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
        if p.ok && node.active {
            f += p.y + node.weight
        }
        total += cur
    }
    return total + int(f) + pick_second(1, 2, n)
}
fn main() {
    let p = Pt { x: 7, y: 1.5, ok: true }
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

    // Non-scalar elements/fields/globals cleanly exit to the interpreter and match output/steps.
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

