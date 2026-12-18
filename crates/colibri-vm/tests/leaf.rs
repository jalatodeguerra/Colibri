//! Leaf closures run by native loops (`crate::leaf`): the same result, panic, trace and budget as
//! the prelude's code in bytecode, which `Options::no_leaf` runs instead.

use colibri_vm::{Options, Outcome, run_source_with};

/// The slices every comparison is also run under: one step, a few, and a long one.
const SLICES: [u32; 3] = [1, 7, 4096];

fn run(src: &str, no_leaf: bool, budget: Option<u64>, depth: usize) -> Outcome {
    run_sliced(src, no_leaf, budget, depth, None)
}

fn run_sliced(
    src: &str,
    no_leaf: bool,
    budget: Option<u64>,
    depth: usize,
    slice: Option<u32>,
) -> Outcome {
    run_source_with(
        src,
        &Options {
            max_call_depth: depth,
            instruction_budget: budget.or(Some(50_000_000)),
            trace_drops: false,
            no_leaf,
            safepoint_slice: slice,
            debug: false,
            native_stress: 0,
            profile: false,
            native_cost_gate: true,
            native_inline: true,
            observe_floats: false,
        },
    )
}

/// A run under a slice shows what the run without one shows: the output, the panic, the trace, the
/// steps, and how many native loops ran. Only the safepoints differ.
fn same_under_slices(src: &str, budget: Option<u64>, depth: usize, no_leaf: bool, base: &Outcome) {
    let every_step = run_sliced(src, no_leaf, budget, depth, Some(1)).safepoints;
    for slice in SLICES {
        let o = run_sliced(src, no_leaf, budget, depth, Some(slice));
        let what = format!("slice {slice}, no_leaf {no_leaf}, budget {budget:?}: {src}");
        assert_eq!(o.stdout, base.stdout, "stdout, {what}");
        assert_eq!(o.panic, base.panic, "panic, {what}");
        assert_eq!(o.trace, base.trace, "trace, {what}");
        assert_eq!(o.drops, base.drops, "drops, {what}");
        assert_eq!(o.steps, base.steps, "steps, {what}");
        assert_eq!(o.leaf_runs, base.leaf_runs, "leaf runs, {what}");
        assert_eq!(base.safepoints, 0, "{what}");
        // With a slice of one step every step is a safepoint: the others see that many steps, a
        // slice at a time.
        let expected = every_step / u64::from(slice);
        assert!(
            o.safepoints.abs_diff(expected) <= 1,
            "{} safepoints, not about {expected}, {what}",
            o.safepoints
        );
    }
}

/// The program with the native loops and without: everything the run shows must agree.
fn same(src: &str, budget: Option<u64>, depth: usize) -> (Outcome, Outcome) {
    let (fast, slow) = (
        run(src, false, budget, depth),
        run(src, true, budget, depth),
    );
    assert_eq!(slow.leaf_runs, 0, "{src}");
    assert_eq!(fast.stdout, slow.stdout, "stdout, budget {budget:?}: {src}");
    assert_eq!(fast.panic, slow.panic, "panic, budget {budget:?}: {src}");
    assert_eq!(fast.trace, slow.trace, "trace, budget {budget:?}: {src}");
    assert_eq!(fast.steps, slow.steps, "steps, budget {budget:?}: {src}");
    same_under_slices(src, budget, depth, false, &fast);
    same_under_slices(src, budget, depth, true, &slow);
    (fast, slow)
}

/// A program that prints the value of one expression over a few lists.
fn program(call: &str) -> String {
    format!(
        "struct P {{ x: float, n: int, on: bool, name: str }}
fn helper(x: int) -> int => x + 1
fn main() {{
    let xs = [3, 1, 4, 1, 5, 9, 2, 6]
    let fs = [1.5, -2.0, 0.5, 8.0]
    let bs = [true, false, true, true]
    let ws = [9223372036854775807, 5, -9223372036854775807]
    let ms = [3, -9223372036854775807 - 1, 4]
    let ps = [P {{ x: 1.0, n: 2, on: true, name: \"a\" }}, P {{ x: -1.0, n: 3, on: false, name: \"b\" }}]
    let k = 10
    print({call})
}}"
    )
}

/// Calls whose closure is a leaf: each runs natively once.
const LEAF: &[&str] = &[
    "xs.map(fn(x) => x * 2)",
    "xs.map(fn(x) => x)",
    "xs.map(fn(x) => x > 3)",
    "xs.map(fn(x) => -x + 1)",
    "xs.map(fn(x) => x / 2 + x % 3)",
    "xs.map(fn(x) => if x > 3 { x } else { 0 - x })",
    "xs.map(fn(x) => x > 2 && x < 6 || x == 9)",
    "xs.filter(fn(x) => x % 2 == 1)",
    "xs.map(fn(x) => x + 7)",
    "xs.map(fn(x) => x * 3)",
    "xs.map(fn(x) => x / 3)",
    "xs.map(fn(x) => x % 4)",
    "xs.map(fn(x) => x - 1)",
    "xs.filter(fn(x) => x == 4)",
    "xs.filter(fn(x) => x != 4)",
    "xs.filter(fn(x) => x + 1 == 5)",
    "xs.filter(fn(x) => x + 1 != 5)",
    "xs.filter(fn(x) => x * 2 == 8)",
    "xs.filter(fn(x) => x * 2 != 8)",
    "xs.filter(fn(x) => x / 2 == 2)",
    "xs.filter(fn(x) => x / 2 != 2)",
    "xs.filter(fn(x) => x % 3 == 0)",
    "xs.filter(fn(x) => x % 3 != 1)",
    "xs.find(fn(x) => x % 3 == 2)",
    "xs.any(fn(x) => x * 3 == 12)",
    "ws.map(fn(x) => x / 4)",
    "ws.map(fn(x) => x % 4)",
    "ws.map(fn(x) => x / -3)",
    "ws.map(fn(x) => x % -4)",
    "ws.filter(fn(x) => x % 4 == -3)",
    "ws.filter(fn(x) => x % -4 != 3)",
    "[].map(fn(x: int) => x * 2)",
    "[].filter(fn(x: int) => x % 3 == 0)",
    "xs.filter(fn(x) => x >= 3 && x != 5)",
    "xs.any(fn(x) => x == 9)",
    "xs.any(fn(x) => x > 100)",
    "xs.all(fn(x) => x > 0)",
    "xs.all(fn(x) => x < 6)",
    "xs.find(fn(x) => x > 4)",
    "xs.find(fn(x) => x > 40)",
    "xs.find_index(fn(x) => x > 4)",
    "xs.find_index(fn(x) => x > 40)",
    "xs.fold(0, fn(a, x) => a + x)",
    "xs.fold(1, fn(a, x) => a * (x + 1))",
    "xs.fold(0, fn(a, x) => if x > a { x } else { a })",
    "fs.map(fn(x) => x * 2.0 - 1.0)",
    "fs.map(fn(x) => x / 0.0)",
    "fs.filter(fn(x) => x > 0.0)",
    "fs.fold(0.0, fn(a, x) => a + x * x)",
    "fs.any(fn(x) => x != x)",
    "bs.map(fn(b) => !b)",
    "bs.filter(fn(b) => b)",
    "bs.all(fn(b) => b)",
    "bs.find_index(fn(b) => !b)",
    "bs.fold(0, fn(n, b) => if b { n + 1 } else { n })",
    "ps.map(fn(p) => p.x * 2.0)",
    "ps.map(fn(p) => p.n + 1)",
    "ps.map(fn(p) => p.on)",
    "ps.map(fn(p) => p.name)",
    "ps.filter(fn(p) => p.on).map(fn(p) => p.name)",
    "ps.find(fn(p) => p.on)",
    "ps.map(fn(p) => p).len()",
    "ps.filter(fn(p) => p.on).len()",
    "ps.any(fn(p) => p.n > 2)",
    "ps.find_index(fn(p) => p.x < 0.0)",
    "ps.fold(0, fn(a, p) => a + p.n)",
    "xs.map(fn(x) { let y = x * x
        return y + 1 })",
    "xs.filter(fn(x) { if x > 3 {
            return true
        }
        return x == 1 })",
    "xs.fold(0, fn(a, x) { let t = a + x
        if t > 20 {
            return t - 20
        }
        return t })",
    "xs.find(fn(x) { let sq = x * x
        return sq > 30 })",
    "xs.map(fn(x) { let mut y = x
        y += 1
        return y })",
];

/// Calls whose closure is not a leaf: the prelude runs them.
const NOT_LEAF: &[&str] = &[
    "xs.map(fn(x) => x + k)",
    "xs.map(fn(x) => helper(x))",
    "xs.map(fn(x) => \"{x}\")",
    "xs.map(fn(x) => [x, x])",
    "xs.map(fn(x) => (x, x))",
    "xs.map(fn(x) => xs.filter(fn(y) => y < x).len())",
    "xs.filter(fn(x) { print(x)
        return x > 3 })",
    "xs.filter(fn(x) => x > k - 7)",
    "xs.any(fn(x) => helper(x) == 6)",
    "xs.fold(0, fn(a, x) => a + helper(x))",
    "ps.map(fn(p) => if p.on { p.name } else { \"x\" })",
    "ps.map(fn(p) => if p.on { p.n } else { p.n * 2 } + k)",
    "ps.map(fn(p) => helper(p.n))",
    "xs.map(helper)",
    "xs.find(fn(x) => (x, 1).0 > 4)",
];

/// Calls that fail inside the closure at some element: the prelude reports it.
const FAILING: &[&str] = &[
    "xs.map(fn(x) => x * 4611686018427387904)",
    "xs.map(fn(x) => 100 / (x - 4))",
    "xs.filter(fn(x) => 7 % (x - 5) > 0)",
    "xs.any(fn(x) => 10 / (x - 9) > 100)",
    "xs.all(fn(x) => 10 / (x - 9) > -100)",
    "xs.find(fn(x) => 10 / (x - 9) > 100)",
    "xs.find_index(fn(x) => 10 / (x - 9) > 100)",
    "xs.fold(0, fn(a, x) => a + 10 % (x - 9))",
    "xs.fold(1, fn(a, x) => a * x * 1000000000)",
    "xs.map(fn(x) => -x - 9223372036854775807)",
    "ws.map(fn(x) => x + 1)",
    "ws.map(fn(x) => x + -2)",
    "ws.map(fn(x) => x * 2)",
    "ws.filter(fn(x) => x * 2 == 10)",
    "ws.filter(fn(x) => x * 2 != 10)",
    "ws.filter(fn(x) => x + 1 == 6)",
    "ws.filter(fn(x) => x + -2 != 6)",
    "ws.any(fn(x) => x * 2 == 10)",
    "ws.fold(0, fn(a, x) => a + x)",
    "ws.fold(0, fn(a, x) => a - x)",
    "ws.fold(2, fn(a, x) => a * x)",
    "ws.map(fn(x) => x + x)",
    "ws.map(fn(x) => x * x)",
    "ws.map(fn(x) => x - -x)",
    "ms.map(fn(x) => x / -1)",
    "ms.map(fn(x) => x % -1)",
    "ms.map(fn(x) => -x)",
    "ms.map(fn(x) => x / (x / x * -1))",
    "ms.map(fn(x) => x % (x / x * -1))",
    "ms.filter(fn(x) => x / -1 > 0)",
    "ms.any(fn(x) => x / -1 > 7)",
    "ms.find(fn(x) => -x > 7)",
    "ms.fold(0, fn(a, x) => a + x / -1)",
];

#[test]
fn leaf_closures_run_natively_and_say_what_the_prelude_says() {
    for call in LEAF {
        let src = program(call);
        let (fast, _) = same(&src, None, 10_000);
        assert!(fast.panic.is_none(), "{call}: {:?}", fast.panic);
        let calls = [
            "map(fn",
            "filter(fn",
            "any(fn",
            "all(fn",
            "find(fn",
            "find_index(fn",
            "fold(",
        ]
        .iter()
        .map(|m| call.matches(m).count() as u64)
        .sum::<u64>();
        assert_eq!(fast.leaf_runs, calls, "{call} should run in native loops");
    }
}

#[test]
fn other_closures_run_in_the_prelude_as_before() {
    for call in NOT_LEAF {
        let src = program(call);
        let (fast, _) = same(&src, None, 10_000);
        assert!(fast.panic.is_none(), "{call}: {:?}", fast.panic);
        assert_eq!(fast.leaf_runs, 0, "{call}");
    }
}

#[test]
fn a_failure_inside_a_leaf_closure_is_the_prelude_s_with_its_message_and_trace() {
    for call in FAILING {
        let src = program(call);
        let (fast, _) = same(&src, None, 10_000);
        let message = fast.panic.as_deref().expect("it panics");
        assert!(
            message.contains("division by zero")
                || message.contains("modulo by zero")
                || message.contains("integer overflow"),
            "{call}: {message}"
        );
        // The closure's frame, and `main` at the call of the built-in.
        let names: Vec<&str> = fast.trace.iter().map(|(f, _)| f.as_str()).collect();
        assert_eq!(names, ["<closure in main>", "main"], "{call}");
        assert_eq!(fast.stdout, "", "{call}");
        assert_eq!(fast.leaf_runs, 0, "{call}");
    }
}

/// Every budget from nothing to a little over what the run needs: the same outcome, the same step
/// count, the same place of the failure, with the native loops and without.
#[test]
fn a_budget_that_runs_out_anywhere_stops_where_the_prelude_stops() {
    for call in LEAF
        .iter()
        .chain(FAILING)
        .chain(["xs.map(fn(x) => x + k)"].iter())
    {
        let src = program(call);
        let full = run(&src, true, None, 10_000);
        for budget in 0..=full.steps + 2 {
            same(&src, Some(budget), 10_000);
        }
    }
}

/// With exactly the budget the run needs the native loop is used; one step less and it declines,
/// and the prelude fails at the place it always failed.
#[test]
fn the_native_loop_needs_the_whole_budget_up_front_and_charges_exactly_what_the_calls_did() {
    for call in [
        "xs.map(fn(x) => x * 2)",
        "xs.filter(fn(x) => x % 2 == 1)",
        "xs.fold(0, fn(a, x) => a + x)",
        "fs.map(fn(x) => x * 2.0)",
        "ps.map(fn(p) => p.x * 2.0)",
        "xs.map(fn(x) { let y = x * x
            return y + 1 })",
    ] {
        let src = program(call);
        let full = run(&src, true, None, 10_000);
        let exact = run(&src, false, Some(full.steps), 10_000);
        assert!(exact.panic.is_none(), "{call}: {:?}", exact.panic);
        assert_eq!(exact.leaf_runs, 1, "{call}");
        assert_eq!(exact.steps, full.steps, "{call}");
        let short = run(&src, false, Some(full.steps - 1), 10_000);
        assert!(short.panic.is_some(), "{call}");
        assert_eq!(short.leaf_runs, 0, "{call}");
    }
}

/// The closure's frame would be one past the call limit: the prelude refuses it, at the call.
#[test]
fn the_call_limit_is_met_at_the_closure_call_as_before() {
    let src = |down: usize| {
        format!(
            "fn dive(n: int) -> int {{
    if n == 0 {{
        let xs = [1, 2, 3]
        return xs.map(fn(x) => x + 1).len()
    }}
    return dive(n - 1)
}}
fn main() {{
    print(dive({down}))
}}"
        )
    };
    let (mut over, mut fine) = (0, 0);
    for depth in 2..=8 {
        for down in 0..=8 {
            let (fast, _) = same(&src(down), None, depth);
            if fast.panic.is_some() {
                over += 1;
                assert!(
                    fast.panic.as_deref().unwrap().contains("stack overflow"),
                    "{:?}",
                    fast.panic
                );
            } else {
                fine += 1;
                assert_eq!(fast.leaf_runs, 1, "depth {depth}, {down} calls down");
            }
        }
    }
    assert!(over > 0 && fine > 0, "{over} {fine}");
}

/// A Drop hook that panicked while the arguments were made is folded in at the first closure call,
/// before anything the call's result is passed to runs: the native loop declines it.
#[test]
fn a_pending_hook_panic_is_folded_in_before_the_native_loop_as_before() {
    for call in [
        "xs.map(fn(x) => x * 2)",
        "xs.fold(0, fn(a, x) => a + x)",
        "xs.any(fn(x) => x > 3)",
    ] {
        let src = format!(
            "class Res {{ name: str }}
impl Drop for Res {{
    fn drop(self) {{
        print(\"drop {{self.name}}\")
        panic(\"hook {{self.name}}\")
    }}
}}
fn show(a: (), b: str) {{
    print(\"show\")
}}
fn main() {{
    let mut ys = [Res {{ name: \"r\" }}]
    let xs = [3, 1, 4, 1, 5, 9, 2, 6]
    show(ys.clear(), \"{{{call}}}\")
    print(\"after\")
}}"
        );
        let (fast, _) = same(&src, None, 10_000);
        assert_eq!(
            fast.panic.as_deref().map(|m| m.contains("hook r")),
            Some(true),
            "{call}"
        );
        assert!(!fast.stdout.contains("show"), "{call}: {}", fast.stdout);
        assert_eq!(fast.leaf_runs, 0, "{call}");
    }
}

/// A native loop over a list is the same under a slice: the whole walk is checked against what is
/// really left, not against the window the slice leaves.
#[test]
fn a_slice_does_not_stop_the_native_loop_over_a_long_list() {
    let src = "fn main() {
    let mut xs: List[int] = []
    for i in 0..500 {
        xs.push(i)
    }
    let ys = xs.map(fn(x) => x * 2)
    let n = xs.fold(0, fn(a, x) => a + x)
    print(\"{ys.len()} {n}\")
}";
    let base = run(src, false, None, 10_000);
    assert_eq!(base.stdout, "500 124750\n");
    assert_eq!(base.leaf_runs, 2);
    same_under_slices(src, None, 10_000, false, &base);
    let slow = run(src, true, None, 10_000);
    assert_eq!(slow.steps, base.steps);
    same_under_slices(src, None, 10_000, true, &slow);
}

/// The native tier's loops for hot leaves (`native/leaf_lower.rs`): the same outcome as the Rust
/// loops, which are the reference.
#[cfg(native_tier)]
mod native {
    use super::*;
    use colibri_vm::{NativeMode, NativeStats};

    fn run_mode(src: &str, mode: NativeMode, budget: Option<u64>) -> (Outcome, NativeStats) {
        let o = colibri_vm::run_source_native(
            src,
            &Options {
                instruction_budget: budget.or(Some(50_000_000)),
                ..Options::default()
            },
            Some(mode),
        );
        let stats = o.native;
        (o, stats)
    }

    fn agree(src: &str, budget: Option<u64>, what: &str) -> (Outcome, NativeStats) {
        let (off, off_stats) = run_mode(src, NativeMode::Off, budget);
        assert_eq!(off_stats, NativeStats::default(), "{what}");
        let (on, stats) = run_mode(src, NativeMode::Always, budget);
        assert_eq!(stats.panicked, 0, "the compiler panicked: {what}");
        assert_eq!(on.stdout, off.stdout, "stdout, {what}");
        assert_eq!(on.panic, off.panic, "panic, {what}");
        assert_eq!(on.trace, off.trace, "trace, {what}");
        assert_eq!(on.steps, off.steps, "steps, {what}");
        // The native loop abandons exactly where the Rust loop does: the same runs succeed.
        assert_eq!(on.leaf_runs, off.leaf_runs, "leaf runs, {what}");
        assert!(stats.leaf_native <= on.leaf_runs, "{what}");
        (on, stats)
    }

    #[test]
    fn leaf_closures_run_in_machine_code_and_say_what_the_rust_loops_say() {
        let (mut native, mut runs) = (0, 0);
        for call in LEAF.iter().chain(FAILING) {
            let src = program(call);
            let (on, stats) = agree(&src, None, call);
            native += stats.leaf_native;
            runs += on.leaf_runs;
        }
        // Struct and pass-through leaves stay in the Rust loop; the rest do not.
        assert!(native >= 55 && native <= runs, "{native} of {runs}");
    }

    /// Int, float and bool leaves have no other way to run than the compiled loop when the tier
    /// is on: every run is one.
    #[test]
    fn scalar_leaves_run_only_in_the_compiled_loop() {
        for call in [
            "xs.map(fn(x) => x * 2)",
            "xs.filter(fn(x) => x % 3 == 0)",
            "xs.any(fn(x) => x == 9)",
            "xs.all(fn(x) => x > 0)",
            "xs.find(fn(x) => x > 4)",
            "xs.find_index(fn(x) => x > 4)",
            "xs.fold(0, fn(a, x) => a + x)",
            "fs.map(fn(x) => x * 2.0 - 1.0)",
            "fs.fold(0.0, fn(a, x) => a + x * x)",
            "bs.map(fn(b) => !b)",
        ] {
            let (on, stats) = agree(&program(call), None, call);
            assert_eq!(on.leaf_runs, 1, "{call}");
            assert_eq!(stats.leaf_native, 1, "{call}");
            assert_eq!(stats.leaf_compiled, 1, "{call}");
        }
    }

    /// Every budget from nothing to a little over what the run needs: the compiled loops stop
    /// where the Rust loops do.
    #[test]
    fn a_budget_that_runs_out_anywhere_stops_where_the_rust_loops_stop() {
        for call in [
            "xs.map(fn(x) => x * 2)",
            "xs.filter(fn(x) => x % 3 == 0)",
            "xs.any(fn(x) => x == 9)",
            "xs.find_index(fn(x) => x > 4)",
            "xs.fold(0, fn(a, x) => a + x)",
            "fs.fold(0.0, fn(a, x) => a + x * x)",
            "xs.map(fn(x) { let y = x * x
                return y + 1 })",
            "ws.map(fn(x) => x + 1)",
            "xs.map(fn(x) => 100 / (x - 4))",
        ] {
            let src = program(call);
            let full = run(&src, true, None, 10_000);
            for budget in 0..=full.steps + 2 {
                agree(&src, Some(budget), &format!("budget {budget}: {call}"));
            }
        }
    }

    const CALLS: &str = "fn main() {
    let xs = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]
    let mut t = 0
    for i in 0..CALLS {
        t += xs.map(fn(x) => x * 2).len()
    }
    print(t)
}";

    fn calls(n: u32) -> String {
        CALLS.replace("CALLS", &n.to_string())
    }

    /// A script that never runs a loop over a list long enough does not make a code module: not
    /// even a `hello`.
    #[test]
    fn a_cold_script_makes_no_code_module() {
        for src in [
            "fn main() { print(\"hello\") }".to_string(),
            calls(1),
            calls(100),
            // 409 calls of 10 elements: 4090, one short.
            calls(409),
        ] {
            let (o, stats) = run_mode(&src, NativeMode::Auto, None);
            assert!(o.panic.is_none(), "{src}");
            assert_eq!(stats.jit_modules, 0, "{src}");
            assert_eq!(stats.leaf_compiled, 0, "{src}");
            assert_eq!(stats.leaf_native, 0, "{src}");
            assert_eq!(stats.compiled, 0, "{src}");
        }
    }

    /// The loop is compiled by the call that brings the leaf's total to 4096 elements, once.
    #[test]
    fn a_leaf_is_compiled_when_its_elements_reach_the_threshold_and_once() {
        // 10 elements a call: the 410th call reaches 4100.
        let (o, stats) = run_mode(&calls(410), NativeMode::Auto, None);
        assert_eq!(o.stdout, "4100\n");
        assert_eq!((stats.leaf_compiled, stats.jit_modules), (1, 1));
        assert_eq!(
            stats.leaf_native, 1,
            "only the call that compiled it, and none after"
        );
        let (o, stats) = run_mode(&calls(1000), NativeMode::Auto, None);
        assert_eq!(o.stdout, "10000\n");
        assert_eq!((stats.leaf_compiled, stats.jit_modules), (1, 1));
        assert_eq!(stats.leaf_native, 1000 - 409);
        assert_eq!(o.leaf_runs, 1000);
        let (off, _) = run_mode(&calls(1000), NativeMode::Off, None);
        assert_eq!((off.stdout, off.steps), (o.stdout, o.steps));
    }

    /// One list of exactly the threshold's length compiles, one short does not.
    #[test]
    fn the_threshold_is_exact() {
        let one = |n: u32| {
            format!(
                "fn main() {{
    let mut xs: List[int] = []
    for i in 0..{n} {{
        xs.push(i)
    }}
    print(xs.map(fn(x) => x + 1).len())
}}"
            )
        };
        let (_, short) = run_mode(&one(4095), NativeMode::Auto, None);
        assert_eq!((short.leaf_compiled, short.leaf_native), (0, 0));
        let (o, exact) = run_mode(&one(4096), NativeMode::Auto, None);
        assert_eq!(o.stdout, "4096\n");
        assert_eq!((exact.leaf_compiled, exact.leaf_native), (1, 1));
    }

    /// Each leaf counts its own elements, and each built-in over it gets its own loop.
    #[test]
    fn leaves_are_hot_one_by_one() {
        let src = "fn main() {
    let mut xs: List[int] = []
    for i in 0..3000 {
        xs.push(i)
    }
    let a = xs.map(fn(x) => x + 1).len()
    let b = xs.map(fn(x) => x + 2).len()
    let c = xs.filter(fn(x) => x % 2 == 0).len()
    print(\"{a} {b} {c}\")
}";
        let (o, stats) = run_mode(src, NativeMode::Auto, None);
        assert_eq!(o.stdout, "3000 3000 1500\n");
        assert_eq!(stats.leaf_compiled, 0, "3000 elements each");
        let two = src.replace(
            "let c =",
            "let d = xs.map(fn(x) => x + 1).len()\n    let c =",
        );
        let two = two.replace("{c}\"", "{c} {d}\"");
        let (o, stats) = run_mode(&two, NativeMode::Auto, None);
        assert_eq!(o.stdout, "3000 3000 1500 3000\n");
        // Two closures with the same body are two leaves (two chunks): each has seen 3000
        // elements, and their counts are not added up.
        assert_eq!(stats.leaf_compiled, 0, "{stats:?}");
    }

    /// Many hot leaves in one run, with the loops of a script that is itself compiled: the same
    /// answers as without the tier.
    #[test]
    fn many_hot_leaves_in_a_compiled_script() {
        let mut body = String::new();
        let mut want = 0i64;
        for k in 2..40 {
            body.push_str(&format!(
                "        t += xs.map(fn(x) => x * {k}).len() + xs.filter(fn(x) => x % {k} == 1).len()\n"
            ));
            want += 5000 + (0..5000).filter(|x| x % k == 1).count() as i64;
        }
        let src = format!(
            "fn main() {{
    let mut xs: List[int] = []
    for i in 0..5000 {{
        xs.push(i)
    }}
    let mut t = 0
    for round in 0..3 {{
{body}    }}
    print(t)
}}"
        );
        for mode in [NativeMode::Auto, NativeMode::Always] {
            let (o, stats) = run_mode(&src, mode, None);
            assert_eq!(o.stdout, format!("{}\n", want * 3), "{mode:?}");
            assert_eq!(stats.panicked, 0);
            assert_eq!(stats.leaf_compiled, 2 * 38, "{mode:?}");
        }
        let (off, _) = run_mode(&src, NativeMode::Off, None);
        assert_eq!(off.stdout, format!("{}\n", want * 3));
    }
}
