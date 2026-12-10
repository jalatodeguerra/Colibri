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

/// A loop that builds and walks objects. Walking is inline (the field reads, the unpack of the
/// option, the replaced local, the let-go of the object): only the allocation of a node is a
/// helper's, so `auto` compiles it (before the inline paths every instruction of it was a helper's
/// and `auto` left it alone).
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

/// A loop of string building: every instruction that touches a value goes through a helper, so
/// compiled code is slower than the interpreter and `auto` leaves it alone.
const HELPER_LOOP: &str = "fn main() {
    let mut t = 0
    for i in 0..5000 {
        let s = \"a{i}b\"
        t += s.len()
    }
    print(t)
}
";

/// A loop that copies strings out of a list: the copies have an inline path for objects and lists
/// only, so compiled they are helper calls, and the compiler's types say so (`Worth` must not credit
/// them as inline: compiled, this loop ran 18% more instructions than interpreted).
const STRING_COPY_LOOP: &str = "fn main() {
    let xs: List[str] = []
    for i in 0..200 { xs.push(\"s{i}\") }
    let mut t = 0
    for k in 0..30 {
        for i in 0..xs.len() {
            let s = xs[i]
            let u = s
            t += u.len()
        }
    }
    print(t)
}
";

/// A loop that replaces the only reference to an object with a `Drop` hook: each overwrite is the
/// helper's, which runs the hook from native code (about an exit's cost; compiled, this loop ran 6%
/// more instructions than interpreted).
const HOOK_LOOP: &str = "class P { x: int }
impl Drop for P { fn drop(self) { } }
fn main() {
    let mut t = 0
    let mut keep = P { x: 0 }
    for i in 0..2000 {
        keep = P { x: i }
        t += keep.x
    }
    print(t)
}
";

/// The same loop without the hook: letting go of the last reference is still the helper's, but it
/// runs no code, and the loop is worth compiling.
const HOOK_FREE_LOOP: &str = "class P { x: int }
fn main() {
    let mut t = 0
    let mut keep = P { x: 0 }
    for i in 0..2000 {
        keep = P { x: i }
        t += keep.x
    }
    print(t)
}
";

const SCALAR_LOOP: &str = "fn main() {
    let mut sum = 0
    for i in 0..5000 { sum += i % 7 }
    print(sum)
}
";

/// The cost model of `auto`: a chunk whose compiled code would be mostly helper calls is not
/// compiled, one that is mostly arithmetic or inline object and list access is; the answer is the
/// same either way, and `always` and a machine with the model off compile both.
#[test]
fn auto_leaves_helper_bound_loops_to_the_interpreter_and_compiles_arithmetic() {
    let (off, _) = run(HELPER_LOOP, NativeMode::Off, true);
    let (auto, stats) = run(HELPER_LOOP, NativeMode::Auto, true);
    same(&off, &auto, "helper loop, auto");
    assert_eq!(stats.compiled, 0, "{stats:?}");
    assert!(stats.declined > 0, "{stats:?}");
    // With the model off the hotness path compiles it (the tests of that path need this).
    let (ungated, stats) = run(HELPER_LOOP, NativeMode::Auto, false);
    same(&off, &ungated, "helper loop, auto without the model");
    assert!(stats.compiled > 0, "{stats:?}");
    let (always, stats) = run(HELPER_LOOP, NativeMode::Always, true);
    same(&off, &always, "helper loop, always");
    assert!(stats.compiled > 0, "{stats:?}");

    // Objects: the walk is inline, so the model compiles the loop (3c; it did not before).
    let (off, _) = run(BOXED_LOOP, NativeMode::Off, true);
    let (auto, stats) = run(BOXED_LOOP, NativeMode::Auto, true);
    same(&off, &auto, "boxed loop, auto");
    assert!(stats.compiled > 0 && stats.entries > 0, "{stats:?}");
    // With the inline paths off every instruction of it is a helper's again, and the model
    // leaves it alone.
    let helpers_only = run_source_native(
        BOXED_LOOP,
        &Options {
            native_inline: false,
            ..Options::default()
        },
        Some(NativeMode::Auto),
    );
    same(&off, &helpers_only, "boxed loop, auto, helpers only");
    assert_eq!(helpers_only.native.compiled, 0, "{:?}", helpers_only.native);
    assert!(
        helpers_only.native.declined > 0,
        "{:?}",
        helpers_only.native
    );

    // Copies of strings, and overwrites that run a hook: left to the interpreter (the compiler's
    // types say the inline paths would not work there), but compiled when forced, with the same
    // result. The hook-free twin of the second is compiled.
    for (what, src) in [("string copies", STRING_COPY_LOOP), ("hooks", HOOK_LOOP)] {
        let (off, _) = run(src, NativeMode::Off, true);
        let (auto, stats) = run(src, NativeMode::Auto, true);
        same(&off, &auto, &format!("{what}, auto"));
        assert_eq!(stats.compiled, 0, "{what}: {stats:?}");
        assert!(stats.declined > 0, "{what}: {stats:?}");
        let (always, stats) = run(src, NativeMode::Always, true);
        same(&off, &always, &format!("{what}, always"));
        assert!(stats.compiled > 0, "{what}: {stats:?}");
    }
    let (off, _) = run(HOOK_FREE_LOOP, NativeMode::Off, true);
    let (auto, stats) = run(HOOK_FREE_LOOP, NativeMode::Auto, true);
    same(&off, &auto, "no hooks, auto");
    assert!(stats.compiled > 0 && stats.entries > 0, "{stats:?}");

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

/// `src` run off, and always with native code reading registers in memory and held lists inline,
/// and always with the helpers alone (`native_inline: false`): the same everything, and the native
/// runs did compile and enter.
fn compare_inline(src: &str) -> Outcome {
    let (off, _) = run(src, NativeMode::Off, true);
    let on = |inline: bool| {
        let o = run_source_native(
            src,
            &Options {
                native_inline: inline,
                ..Options::default()
            },
            Some(NativeMode::Always),
        );
        let stats = o.native;
        assert_eq!(
            stats.panicked, 0,
            "the compiler panicked (inline {inline}): {src}"
        );
        assert!(stats.compiled > 0 && stats.entries > 0, "{stats:?}: {src}");
        (o, stats)
    };
    let (inline, _) = on(true);
    let (helpers, _) = on(false);
    same(&off, &inline, &format!("inline: {src}"));
    same(&off, &helpers, &format!("helpers only: {src}"));
    off
}

/// A loop over a list reads the held buffer of the list: scalar items of each kind, a loop in a
/// callee over the list its caller holds (the note is made again, and a release clears it), an inner
/// loop over another list, loops over an empty list, and, after the loops, growth of the list that
/// moves its buffer (the note must not be read again) and loops over it once more.
#[test]
fn loops_over_lists_read_the_held_buffer_and_never_a_stale_one() {
    let o = compare_inline(
        "fn total(xs: List[int]) -> int {
    let mut t = 0
    for x in xs { t += x }
    return t
}
fn fsum(xs: List[float]) -> float {
    let mut t = 0.0
    for x in xs { t += x }
    return t
}
fn nested(xs: List[int], ys: List[int]) -> int {
    let mut t = 0
    for x in xs {
        for y in ys { t += x * y }
        t += x
    }
    return t
}
fn count(xs: List[bool]) -> int {
    let mut t = 0
    for x in xs { if x { t += 1 } }
    return t
}
fn main() {
    print(fsum([1.5, 2.5, 3.0]))
    print(count([true, false, true, true]))
    print(nested([1, 2, 3, 4, 5, 6, 7, 8], [10, 20, 30]))
    let xs: List[int] = []
    for i in 0..50 { xs.push(i) }
    let mut s = 0
    for x in xs {
        s += x
        s += total(xs)
    }
    print(s)
    let fs: List[float] = [1.5, 2.5, 3.0]
    let mut f = 0.0
    for x in fs { f += x }
    print(f)
    let bs: List[bool] = [true, false, true]
    let mut n = 0
    for b in bs { if b { n += 1 } }
    print(n)
    let ys: List[int] = [1, 2, 3]
    for x in xs {
        for y in ys { s += x * y }
        s += x
    }
    print(s)
    for i in 0..2000 { xs.push(i) }
    for x in xs { s += x }
    print(s)
    let empty: List[int] = []
    for x in empty { print(\"never\") }
    for x in xs {
        if x > 10 { break }
        s += 1
    }
    xs.push(1)
    for x in xs { s += x }
    print(s)
}
",
    );
    assert!(o.panic.is_none(), "{:?}", o.panic);
}

/// What the guard refuses while a list is iterated is refused the same way with the buffer read
/// inline: a push, a pop, a removal, an element write, a clear. (Were one accepted, the loop would
/// read a buffer that moved or shrank.)
#[test]
fn a_list_changed_while_native_code_iterates_it_is_refused_like_in_the_interpreter() {
    for change in [
        "xs.push(1)",
        "xs.pop()",
        "xs.remove(0)",
        "xs[0] = 7",
        "xs.clear()",
        "xs.insert(0, x)",
        "xs.reverse()",
    ] {
        // Once in the middle of the loop (a branch: cold, so the helpers'), and in the body itself
        // (hot: the inline write is compiled, and its own look at the guard is what refuses).
        for at in ["if x == 50 { {change} }", "{change}"] {
            let at = at.replace("{change}", change);
            let src = format!(
                "fn main() {{
    let xs: List[int] = []
    for i in 0..60 {{ xs.push(i) }}
    let mut k = 0
    for x in xs {{
        k += x
        {at}
    }}
    print(k)
}}
"
            );
            let o = compare_inline(&src);
            assert!(o.panic.is_some(), "{change} ({at}): {:?}", o.stdout);
        }
    }
    // The change is made by a callee, in a loop of its own (hot: compiled with the inline write),
    // while the caller's loop holds the list: the callee's inline write must find the guard held.
    for change in ["xs.push(1)", "xs[0] = 7"] {
        let src = format!(
            "fn change(xs: List[int]) {{
    for j in 0..3 {{ {change} }}
}}
fn main() {{
    let xs: List[int] = []
    for i in 0..60 {{ xs.push(i) }}
    let mut k = 0
    for x in xs {{
        k += x
        change(xs)
    }}
    print(k)
}}
"
        );
        let o = compare_inline(&src);
        assert!(o.panic.is_some(), "{change} in a callee: {:?}", o.stdout);
    }
}

/// Loops over lists of other things than scalars, and over a list whose items change kind in the
/// slot (a loop over `Option` items), stay the helpers' and give the same.
#[test]
fn loops_over_lists_of_boxed_items_match_the_interpreter() {
    compare_inline(
        "class Tok { id: int }
fn main() {
    let xs: List[Tok] = []
    for i in 0..20 { xs.push(Tok { id: i }) }
    let mut s = 0
    for t in xs { s += t.id }
    let ss: List[str] = [\"a\", \"bb\", \"ccc\"]
    for w in ss { s += w.len() }
    let os: List[int?] = [some(1), none, some(3)]
    for o in os {
        if let some(v) = o { s += v }
    }
    print(s)
}
",
    );
}

/// A call that grows the register file moves it (the callee's recursion makes room for its frames
/// inside the caller's native run), and the caller then reads and writes its registers in memory
/// inline: through the file as it is after the call, never the one before. Here a map literal is
/// built in a temporary by helpers (in the real file) and moved inline into its local right after
/// the call; a move made in the old file would leave the map in the temporary and the local
/// empty. The depth grows with each run of `work`, so the file moves while `work` runs natively,
/// and the strings kept in between stop it from growing in place.
#[test]
fn a_register_file_moved_by_a_call_is_the_one_native_code_uses_after_it() {
    compare_inline(
        "fn deep(n: int) -> int {
    if n == 0 { return 0 }
    return 1 + deep(n - 1)
}
fn work(m: int) -> int {
    let mut total = 0
    let keep: List[str] = []
    for i in 1..30 {
        keep.push(\"pad {i}\")
        let d = deep(i * m)
        let mp: Map[str, int] = {\"a\": d, \"b\": i}
        total += mp.len() + mp[\"a\"]
    }
    return total + keep.len()
}
fn main() {
    print(work(1))
    print(work(1))
    print(work(4))
    print(work(10))
    print(work(20))
}
",
    );
}

/// Fields of class objects are read and written in place, by offset: objects of one to four fields
/// (the first two are inline in the object, the rest in a block), scalars of each kind, a field
/// updated through an alias, a compound assignment, a field that holds an object, and one that is
/// written over a field that held a string (which the helper releases).
#[test]
fn fields_of_class_objects_are_read_and_written_in_place() {
    let o = compare_inline(
        "class One { a: int }
class Two { a: int, b: float }
class Three { a: int, b: bool, c: float }
class Four { a: int, b: float, c: bool, d: int }
class Named { name: str, n: int }
class Wrap { inner: Two, k: int }
fn bump(t: Two, by: float) {
    t.b += by
    t.a += 1
}
fn main() {
    let one = One { a: 1 }
    let two = Two { a: 2, b: 0.5 }
    let three = Three { a: 3, b: true, c: 1.25 }
    let four = Four { a: 4, b: 2.0, c: false, d: 40 }
    let named = Named { name: \"x\", n: 0 }
    let wrap = Wrap { inner: two, k: 5 }
    let mut total = 0
    let mut fl = 0.0
    for i in 0..200 {
        one.a = one.a + i
        two.a += 1
        bump(wrap.inner, 0.25)
        three.a = three.a + two.a
        three.b = !three.b
        three.c = three.c * 1.001
        four.d -= 1
        four.c = three.b
        four.b = four.b + three.c
        named.n += 1
        if i % 50 == 0 { named.name = \"n{i}\" }
        if three.b { total += three.a } else { total -= four.d }
        fl += four.b + wrap.inner.b
        wrap.k = wrap.k + wrap.inner.a
    }
    print(one.a)
    print(two.a)
    print(three.a)
    print(three.b)
    print(four.d)
    print(four.c)
    print(named.name)
    print(named.n)
    print(wrap.k)
    print(total)
    print(fl > 1000.0)
}
",
    );
    assert_eq!(o.panic, None);
    let o = compare_inline(
        "class C { v: int }
const K: C = C { v: 1 }
fn main() {
    let k = K
    let mut t = 0
    for i in 0..10 { t += k.v + i }
    print(t)
    for i in 0..10 { k.v = i }
    print(k.v)
}
",
    );
    assert!(
        o.panic.is_some(),
        "a write to a frozen object: {:?}",
        o.stdout
    );
    // The same, written by a callee in a loop of its own (compiled with the inline write).
    let o = compare_inline(
        "class C { v: int }
const K: C = C { v: 1 }
fn set(c: C, n: int) {
    for i in 0..n { c.v = i }
}
fn main() {
    let k = K
    set(k, 5)
    print(k.v)
}
",
    );
    assert!(
        o.panic.is_some(),
        "a callee's write to a frozen object: {:?}",
        o.stdout
    );
}

/// Lists are read, written and pushed to in place: of each scalar kind, growth through the helper
/// and pushes into spare room, an index out of range and a negative one (the panic of the
/// interpreter), an element written over a string, a frozen list, and a list that has a place.
#[test]
fn lists_are_read_written_and_pushed_to_in_place() {
    let o = compare_inline(
        "fn fill(xs: List[int], n: int) {
    for i in 0..n { xs.push(i * 3) }
}
fn main() {
    let xs: List[int] = []
    let fs: List[float] = []
    let bs: List[bool] = []
    fill(xs, 5)
    for i in 0..300 {
        xs.push(i)
        fs.push(float(i) * 0.5)
        bs.push(i % 3 == 0)
    }
    let mut t = 0
    let mut f = 0.0
    let mut c = 0
    for i in 0..xs.len() {
        t += xs[i]
        xs[i] = xs[i] + 1
        if i < fs.len() { f += fs[i]; fs[i] = fs[i] * 2.0 }
        if i < bs.len() && bs[i] { c += 1 }
        if i < bs.len() { bs[i] = !bs[i] }
    }
    let mut lens = 0
    for i in 0..xs.len() { lens += xs[i] - xs.len() }
    print(t)
    print(f)
    print(c)
    print(lens)
    print(xs[xs.len() - 1])
    print(fs[10])
    print(bs[2])
}
",
    );
    assert_eq!(o.panic, None);
    // A list of strings (not a scalar list: its writes are the helpers').
    let o = compare_inline(
        "fn main() {
    let ss: List[str] = []
    for i in 0..30 { ss.push(\"s{i}\") }
    for i in 0..ss.len() { ss[i] = \"t{i}\" }
    print(ss.len())
    print(ss[3])
}
",
    );
    assert_eq!(o.panic, None);
    for (what, tail) in [
        ("past the end", "print(xs[xs.len()])"),
        ("negative", "print(xs[0 - 1])"),
        ("a write past the end", "xs[xs.len()] = 1"),
        ("far past the end", "print(xs[1000000])"),
        ("a write far past the end", "xs[1000000] = 1"),
        ("a callee's read at the length", "print(rd(xs, xs.len()))"),
        ("a callee's write at the length", "wr(xs, xs.len())"),
        ("a callee's read far past the end", "print(rd(xs, 1000000))"),
        ("a callee's write far past the end", "wr(xs, 1000000)"),
        ("a callee's negative read", "print(rd(xs, 0 - 1))"),
        ("a callee's negative write", "wr(xs, 0 - 1)"),
    ] {
        let o = compare_inline(&format!(
            "fn rd(xs: List[int], i: int) -> int {{
    let mut t = 0
    for j in 0..3 {{ t += xs[i] }}
    return t
}}
fn wr(xs: List[int], i: int) {{
    for j in 0..3 {{ xs[i] = j }}
}}
fn main() {{
    let xs: List[int] = []
    for i in 0..20 {{ xs.push(i) }}
    xs.remove(0)
    let mut t = 0
    for i in 0..19 {{ t += xs[i] }}
    print(t)
    {tail}
}}
"
        ));
        assert!(o.panic.is_some(), "{what}: {:?}", o.stdout);
    }
    let o = compare_inline(
        "const XS: List[int] = [1, 2, 3]
fn main() {
    let ys = XS
    let mut t = 0
    for i in 0..3 { t += ys[i] }
    print(t)
    print(ys.len())
    for i in 0..3 { ys[1] = 9 + i }
}
",
    );
    assert!(
        o.panic.is_some(),
        "a write to a frozen list: {:?}",
        o.stdout
    );
    let o = compare_inline(
        "const XS: List[int] = [1, 2, 3]
fn main() {
    let ys = XS
    let mut t = 0
    for i in 0..3 { t += ys[i] }
    print(t)
    for i in 0..3 { ys.push(4 + i) }
}
",
    );
    assert!(o.panic.is_some(), "a push to a frozen list: {:?}", o.stdout);
    for change in ["ys[1] = 9 + j", "ys.push(4 + j)"] {
        let o = compare_inline(&format!(
            "const XS: List[int] = [1, 2, 3]
fn change(ys: List[int]) {{
    for j in 0..3 {{ {change} }}
}}
fn main() {{
    let ys = XS
    change(ys)
    print(ys.len())
}}
"
        ));
        assert!(o.panic.is_some(), "{change} in a callee: {:?}", o.stdout);
    }
}

/// References are copied, replaced, dropped and read out of fields inline, and the last reference
/// of an object with a `Drop` hook is let go by the helper, so the hook runs at the same point and
/// in the same order as in the interpreter: every way a count can reach one (a copy dropped, a local
/// replaced, a field read into a local that is replaced, a scope end, an object unpacked from an
/// option) is run with hooks that print, and a weak reference is checked after each.
#[test]
fn counts_go_up_and_down_inline_and_the_last_reference_runs_the_hook() {
    let o = compare_inline(
        "class Tok { id: int, next: Tok? }
class Watch { who: weak Tok }
impl Drop for Tok {
    fn drop(self) { print(\"drop {self.id}\") }
}
fn mk(id: int) -> Tok { return Tok { id: id, next: none } }
fn clear(t: Tok) {
    for i in 0..3 { t.next = none }
}
fn link(n: int) -> Tok? {
    let mut head: Tok? = none
    for i in 0..n { head = some(Tok { id: 100 + i, next: head }) }
    return head
}
fn main() {
    for round in 0..3 {
        print(\"round {round}\")
        let a = mk(1)
        let b = a
        let c = b
        print(\"copies {a.id} {b.id} {c.id}\")
        let mut d = mk(2)
        let w = Watch { who: d }
        d = mk(3)
        print(\"replaced {w.who.is_none()} {d.id}\")
        let mut chain = link(4)
        let mut seen = 0
        while let some(t) = chain {
            seen += t.id
            chain = t.next
        }
        print(\"walked {seen}\")
        let e = mk(5)
        let f: Tok? = some(e)
        if let some(g) = f { print(\"unpacked {g.id}\") }
        let xs: List[Tok] = []
        for i in 0..3 { xs.push(mk(10 + i)) }
        let first = xs[0]
        xs[0] = mk(20)
        print(\"list {first.id} {xs[0].id}\")
        let keep = xs[1]
        print(\"end {keep.id}\")
        let hold = Tok { id: 30, next: some(mk(31)) }
        clear(hold)
        for i in 0..3 {
            hold.next = none
            print(\"cleared {i}\")
        }
        let slots: List[Tok?] = []
        for i in 0..3 { slots.push(some(mk(40 + i))) }
        for i in 0..3 {
            slots[i] = none
            print(\"slot {i}\")
        }
    }
}
",
    );
    assert_eq!(o.panic, None);
    // The program also overwrites a field that holds an object by `none`, and an element of a list
    // of options by `none`, in loops: the object let go has its hook run (by the helper).
    assert!(o.stdout.contains("drop 31"), "{:?}", o.stdout);
    assert!(o.stdout.contains("drop 42"), "{:?}", o.stdout);
}

/// A local that holds the only reference to an object with a hook is replaced in a loop: the
/// object is let go by the helper (the hook runs, in order); only a reference that is not the
/// last is let go inline (`e` has a second holder, `keep`, and is let go inline until the end).
#[test]
fn replacing_the_last_reference_in_a_loop_runs_the_hook() {
    let o = compare_inline(
        "class Tok { id: int }
impl Drop for Tok {
    fn drop(self) { print(\"drop {self.id}\") }
}
fn main() {
    let mut d = Tok { id: 0 }
    let mut e = Tok { id: 100 }
    let keep = e
    for i in 0..5 {
        d = Tok { id: i + 1 }
        e = Tok { id: 100 + i + 1 }
        print(\"step {i} {d.id} {e.id} {keep.id}\")
    }
    print(\"end\")
}
",
    );
    assert_eq!(o.panic, None);
    for id in [0, 1, 2, 3, 4, 101, 102, 103, 104] {
        assert!(
            o.stdout.contains(&format!("drop {id}\n")),
            "{id}: {:?}",
            o.stdout
        );
    }
}

/// A weak reference is read in a loop, before and after its object dies: the weak value that a
/// field read copies into a register, and lets go of again, is never counted inline (its word
/// points at the same `Rc` box as a strong one, but it holds the weak count). Counting it as a strong
/// reference would keep the object from dying, or bring a dead one back for `if let some`.
#[test]
fn weak_references_read_in_a_loop_are_not_counted_inline() {
    let o = compare_inline(
        "class Tok { id: int }
impl Drop for Tok {
    fn drop(self) { print(\"drop {self.id}\") }
}
class Watch { who: weak Tok }
fn main() {
    let mut d = Tok { id: 1 }
    let w = Watch { who: d }
    let mut seen = 0
    let mut gone = 0
    for i in 0..12 {
        if i == 6 { d = Tok { id: 2 } }
        if let some(t) = w.who { seen += t.id } else { gone += 1 }
        if w.who.is_none() { gone += 10 }
    }
    print(\"seen {seen} gone {gone} now {d.id}\")
}
",
    );
    assert_eq!(o.panic, None);
    assert!(
        o.stdout.starts_with("drop 1\nseen 6 gone 66 now 2\n"),
        "{:?}",
        o.stdout
    );
}
