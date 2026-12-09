//! The native tier's helpers for boxed values (class objects, enums, lists, maps, strings) and the
//! cost model of `auto`, against the interpreter. Programs that drop the last reference to an
//! object with a `Drop` hook at each kind of site (a register, a local, a map entry, a list
//! element) must run the hook at the same point and in the same order as the interpreter does.
#![cfg(native_tier)]

use colibri_vm::{NativeMode, NativeStats, Options, Outcome, run_source_native};

fn run(src: &str, mode: NativeMode, gate: bool) -> (Outcome, NativeStats) {
    let o = run_source_native(
        src,
        &Options {
            native_cost_gate: gate,
            ..Options::default()
        },
        Some(mode),
    );
    let stats = o.native;
    (o, stats)
}

fn same(a: &Outcome, b: &Outcome, what: &str) {
    assert_eq!(a.stdout, b.stdout, "stdout, {what}");
    assert_eq!(a.panic, b.panic, "panic, {what}");
    assert_eq!(a.trace, b.trace, "trace, {what}");
    assert_eq!(a.steps, b.steps, "steps, {what}");
}

/// Runs `src` off and always, asserts the same observable result and that native code ran.
fn compare(src: &str) -> Outcome {
    let (off, _) = run(src, NativeMode::Off, true);
    let (on, stats) = run(src, NativeMode::Always, true);
    assert_eq!(stats.panicked, 0, "the compiler panicked: {src}");
    assert!(stats.compiled > 0 && stats.entries > 0, "{stats:?}: {src}");
    same(&off, &on, src);
    off
}

/// A class with a hook that says when it dies, and the sites that let go of one: a dropped
/// register (`Drop`, `DropCheck`), an overwritten local (`StoreLocal`), an overwritten map entry
/// and a list element. Every object but the last is shared at some point and not at another, so
/// both the "someone else holds it" and the "last reference" paths of the fast drop run.
#[test]
fn letting_go_of_objects_with_hooks_runs_them_where_the_interpreter_does() {
    let src = "class Tok { id: int }
impl Drop for Tok {
    fn drop(self) { print(\"drop {self.id}\") }
}
class Link { tok: Tok, next: Link? }
fn chain(n: int) -> Link? {
    let mut head: Link? = none
    for i in 0..n {
        head = some(Link { tok: Tok { id: i }, next: head })
    }
    return head
}
fn walk(first: Link?) -> int {
    let mut total = 0
    let mut cur = first
    while let some(l) = cur {
        total += l.tok.id
        cur = l.next
    }
    return total
}
fn main() {
    print(walk(chain(4)))
    let m: Map[int, Tok] = {:}
    for i in 0..4 {
        m[i % 2] = Tok { id: 10 + i }
    }
    let xs: List[Tok] = []
    for i in 0..3 {
        xs.push(Tok { id: 20 + i })
    }
    let keep = xs[1]
    xs[1] = Tok { id: 30 }
    print(\"end {keep.id}\")
}
";
    let o = compare(src);
    assert_eq!(o.panic, None);
    // The hooks ran: the output has them (a drop that skipped a hook would not).
    assert!(o.stdout.contains("drop 0"), "{}", o.stdout);
    assert!(o.stdout.contains("drop 10"), "{}", o.stdout);
}

/// Maps with int and string keys, lists, string building and enums in hot loops, so that the
/// helpers that read and write them through the frame's base run many times.
#[test]
fn maps_lists_strings_and_enums_in_loops_match_the_interpreter() {
    let src = "enum Shape {
    Dot
    Circle(r: int)
    Rect(w: int, h: int)
}
fn area(s: Shape) -> int {
    return match s {
        Dot => 0
        Circle(r) => 3 * r * r
        Rect(w, h) => w * h
    }
}
fn main() {
    let m: Map[int, int] = {:}
    for i in 0..300 { m[i] = i * 2 }
    let sm: Map[str, int] = {:}
    for i in 0..200 { sm[\"k{i % 50}\"] = i }
    let xs: List[Shape] = []
    for i in 0..60 {
        if i % 3 == 0 { xs.push(Shape.Dot) }
        else if i % 3 == 1 { xs.push(Shape.Circle(i)) }
        else { xs.push(Shape.Rect(i, 2)) }
    }
    let mut total = 0
    for i in 0..300 { total += m[i] }
    for i in 0..50 { total += sm[\"k{i}\"] }
    for s in xs { total += area(s) }
    let names: List[str] = []
    for i in 0..20 { names.push(\"n{i}\") }
    for n in names { total += n.len() }
    print(total)
}
";
    let o = compare(src);
    assert_eq!(o.panic, None);
}

/// A loop that only builds and walks objects: every instruction that touches a value goes through
/// a helper, so compiled code is slower than the interpreter and `auto` leaves it alone.
const BOXED_LOOP: &str = "class Node { value: int, next: Node? }
fn build(n: int) -> Node? {
    let mut head: Node? = none
    for i in 0..n { head = some(Node { value: i, next: head }) }
    return head
}
fn main() {
    let mut total = 0
    for round in 0..30 {
        let mut cur = build(100)
        while let some(n) = cur {
            total += n.value
            cur = n.next
        }
    }
    print(total)
}
";

const SCALAR_LOOP: &str = "fn main() {
    let mut sum = 0
    for i in 0..5000 { sum += i % 7 }
    print(sum)
}
";

/// The cost model of `auto`: a chunk whose compiled code would be mostly helper calls is not
/// compiled, one that is mostly arithmetic is; the answer is the same either way, and `always`
/// and a machine with the model off compile both.
#[test]
fn auto_leaves_helper_bound_loops_to_the_interpreter_and_compiles_arithmetic() {
    let (off, _) = run(BOXED_LOOP, NativeMode::Off, true);
    let (auto, stats) = run(BOXED_LOOP, NativeMode::Auto, true);
    same(&off, &auto, "boxed loop, auto");
    assert_eq!(stats.compiled, 0, "{stats:?}");
    assert!(stats.declined > 0, "{stats:?}");
    // With the model off the hotness path compiles it (the tests of that path need this).
    let (ungated, stats) = run(BOXED_LOOP, NativeMode::Auto, false);
    same(&off, &ungated, "boxed loop, auto without the model");
    assert!(stats.compiled > 0, "{stats:?}");
    let (always, stats) = run(BOXED_LOOP, NativeMode::Always, true);
    same(&off, &always, "boxed loop, always");
    assert!(stats.compiled > 0, "{stats:?}");

    let (off, _) = run(SCALAR_LOOP, NativeMode::Off, true);
    let (auto, stats) = run(SCALAR_LOOP, NativeMode::Auto, true);
    same(&off, &auto, "scalar loop, auto");
    assert!(stats.compiled > 0 && stats.entries > 0, "{stats:?}");
}

/// A loop of arithmetic with an end-of-statement check for `Drop` hooks (letting go of the copies
/// of `t` may release a `Tok`): the check is a load and a branch on the path that runs, and a
/// helper only when a hook is pending (never here). The cost model must not charge that helper as
/// a call the loop makes.
///
/// The loop is balanced on purpose: its arithmetic just outweighs the helper calls it really makes
/// (four copies of the boxed `t` and the drop of the four), so the check charged as one more call
/// turns the gain negative and `auto` leaves the loop to the interpreter (with the constants of
/// this writing: gain +55, and the check would cost 72). Retuning the constants of `Worth` moves
/// that balance: rebalance the loop, and see this test fail again when a helper in a cold block is
/// counted as a call.
#[test]
fn auto_does_not_charge_the_helpers_that_only_a_pending_hook_calls() {
    let src = "class Tok { id: int }
impl Drop for Tok {
    fn drop(self) { print(\"drop {self.id}\") }
}
fn main() {
    let mut sum = 0
    let t: Tok? = none
    for i in 0..5000 {
        sum += i % 7
        sum += i % 5
        sum += i % 3
        let a = t
        let b = t
        let c = t
        let d = t
    }
    print(sum)
}
";
    let (off, _) = run(src, NativeMode::Off, true);
    let (auto, stats) = run(src, NativeMode::Auto, true);
    same(&off, &auto, "arithmetic with hook checks, auto");
    assert_eq!(stats.panicked, 0, "{stats:?}");
    assert!(stats.compiled > 0 && stats.entries > 0, "{stats:?}");
}
