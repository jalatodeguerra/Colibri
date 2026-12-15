//! A `mut self` call on a struct in a module-level `let mut`: the compiler takes the struct out of
//! the global (`PlaceTake`) when nothing the callee runs can look at the global meanwhile, and
//! keeps the copy (`PlaceGet`) otherwise. These tests pin each decision as disassembly of the
//! caller, and the behaviour of both.

use colibri_vm::{Options, compile_source, run_source_with};

fn dis(src: &str, name: &str) -> String {
    compile_source(src)
        .expect("the program compiles")
        .into_iter()
        .find(|(n, _)| n == name)
        .unwrap_or_else(|| panic!("no function `{name}`"))
        .1
}

fn run(src: &str) -> String {
    let o = run_source_with(
        src,
        &Options {
            instruction_budget: Some(20_000_000),
            ..Options::default()
        },
    );
    assert_eq!(o.panic, None, "unexpected panic");
    o.stdout
}

/// The program every case shares: the struct, two globals, and the caller `run`, which makes the
/// call `$call` with the method `$method` defined in `impl P`.
fn program(method: &str, extra: &str, call: &str) -> String {
    format!(
        "struct P {{ x: int, y: int }}
struct Seg {{ a: P, n: int }}
impl P {{
{method}
}}
let mut g = P {{ x: 1, y: 2 }}
let mut h = P {{ x: 10, y: 20 }}
let mut seg = Seg {{ a: P {{ x: 0, y: 0 }}, n: 0 }}
{extra}
fn run() {{
    {call}
}}
fn main() {{
    run()
    print(\"{{g.x}} {{g.y}} {{h.x}} {{seg.a.x}}\")
}}
"
    )
}

/// Whether `run` takes the receiver out of the global, and what the program prints.
fn take_of(method: &str, extra: &str, call: &str) -> (bool, String) {
    let src = program(method, extra, call);
    let d = dis(&src, "run");
    let takes = d.contains("PlaceTake");
    assert_eq!(
        takes,
        !d.contains("PlaceGet"),
        "one of the two, never both:\n{d}"
    );
    (takes, run(&src))
}

#[track_caller]
fn takes(method: &str, extra: &str, call: &str, out: &str) {
    let (took, printed) = take_of(method, extra, call);
    assert!(took, "expected the receiver to be taken out of the global");
    assert_eq!(printed, out);
}

#[track_caller]
fn copies(method: &str, extra: &str, call: &str, out: &str) {
    let (took, printed) = take_of(method, extra, call);
    assert!(!took, "expected the receiver to be copied");
    assert_eq!(printed, out);
}

const BUMP: &str = "fn bump(mut self) { self.x += 1 }";

#[test]
fn a_plain_method_takes_the_global() {
    takes(BUMP, "", "g.bump()", "2 2 10 0\n");
}

#[test]
fn a_method_on_a_nested_struct_takes_the_part() {
    takes(BUMP, "", "seg.a.bump()", "1 2 10 1\n");
}

#[test]
fn a_method_with_branches_loops_and_calls_to_plain_functions_takes() {
    let method = "fn bump(mut self, n: int) {
        for i in 0..n {
            if i % 2 == 0 { self.x += scale(i) } else { self.y += 1 }
        }
        while self.y > 100 { self.y -= 1 }
    }";
    takes(
        method,
        "fn scale(i: int) -> int => i * 3",
        "g.bump(5)",
        "19 4 10 0\n",
    );
}

#[test]
fn a_method_that_reads_another_global_takes() {
    let method = "fn bump(mut self) { self.x += h.x }";
    takes(method, "", "g.bump()", "11 2 10 0\n");
}

#[test]
fn a_method_that_calls_itself_takes() {
    let method = "fn bump(mut self) { self.x += 1
        if self.x < 4 { self.bump() } }";
    takes(method, "", "g.bump()", "4 2 10 0\n");
}

#[test]
fn a_method_that_reads_the_global_copies() {
    let method = "fn bump(mut self) { self.x += 1
        print(\"in {g.x}\") }";
    copies(method, "", "g.bump()", "in 1\n2 2 10 0\n");
}

#[test]
fn a_method_that_writes_the_global_copies() {
    let method = "fn bump(mut self) { self.x += 1
        g.y = 50 }";
    copies(method, "", "g.bump()", "2 2 10 0\n");
}

#[test]
fn a_method_that_reaches_the_global_through_calls_copies() {
    let method = "fn bump(mut self) { self.x += 1
        print(\"in {outer()}\") }";
    let extra = "fn outer() -> int => inner() + 1
fn inner() -> int => g.x";
    copies(method, extra, "g.bump()", "in 2\n2 2 10 0\n");
}

#[test]
fn a_method_that_reaches_a_part_of_the_global_copies() {
    let method = "fn bump(mut self) { self.x += 1
        print(\"in {seg.a.x}\") }";
    copies(method, "", "seg.a.bump()", "in 0\n1 2 10 1\n");
}

#[test]
fn a_method_that_only_calls_a_function_that_names_the_global_is_not_taken_even_when_unused() {
    // The analysis looks at every path, not at the one that runs.
    let method = "fn bump(mut self, peek: bool) { self.x += 1
        if peek { print(\"in {g.x}\") } }";
    copies(method, "", "g.bump(false)", "2 2 10 0\n");
}

#[test]
fn a_method_with_a_function_value_copies() {
    let method = "fn bump(mut self, f: fn() -> int) { self.x += f() }";
    copies(method, "fn one() -> int => 1", "g.bump(one)", "2 2 10 0\n");
}

#[test]
fn a_method_with_a_closure_copies() {
    let method = "fn bump(mut self) {
        let f = fn() => self.y
        self.x += f() }";
    copies(method, "", "g.bump()", "3 2 10 0\n");
}

#[test]
fn a_method_that_calls_an_interface_copies() {
    let method = "fn bump(mut self, t: Tick) { self.x += t.tick() }";
    let extra = "interface Tick { fn tick(self) -> int }
class Two {}
impl Tick for Two { fn tick(self) -> int => 2 }";
    copies(method, extra, "g.bump(Two {})", "3 2 10 0\n");
}

#[test]
fn a_method_that_prints_copies() {
    let method = "fn bump(mut self) { self.x += 1
        print(\"hello\") }";
    copies(method, "", "g.bump()", "hello\n2 2 10 0\n");
}

#[test]
fn a_method_with_a_defer_copies() {
    let method = "fn bump(mut self) {
        defer print(\"deferred\")
        self.x += 1 }";
    copies(method, "", "g.bump()", "deferred\n2 2 10 0\n");
}

#[test]
fn a_method_that_waits_copies() {
    let method = "fn bump(mut self) { self.x += 1
        wait(0.0) }";
    copies(method, "", "g.bump()", "2 2 10 0\n");
}

#[test]
fn a_method_that_holds_an_object_with_a_drop_hook_copies() {
    let method = "fn bump(mut self) {
        let _probe = Probe { tag: 1 }
        self.x += 1 }";
    let extra = "class Probe { tag: int }
impl Drop for Probe { fn drop(self) { print(\"hook {g.x}\") } }";
    copies(method, extra, "g.bump()", "hook 1\n2 2 10 0\n");
}

#[test]
fn a_method_that_is_given_an_object_with_a_drop_hook_copies() {
    // The caller releases the argument after the write-back, so the hook sees the new value
    // either way; the method still declines, as it does for any type that has a hook.
    let method = "fn bump(mut self, probe: Probe) { self.x += 5 }";
    let extra = "class Probe { tag: int }
impl Drop for Probe { fn drop(self) { print(\"hook {g.x}\") } }";
    copies(
        method,
        extra,
        "g.bump(Probe { tag: 5 })",
        "hook 6\n6 2 10 0\n",
    );
}

#[test]
fn a_method_that_compares_structs_copies() {
    // `==` on structs is the derived one, but a field may be a class with a user `Eq` in a program
    // that has one: the analysis does not look, it declines.
    let method = "fn bump(mut self, other: P) { if self == other { self.x += 100 } }";
    copies(method, "", "g.bump(P { x: 1, y: 2 })", "101 2 10 0\n");
}

#[test]
fn a_method_with_a_match_copies() {
    let method = "fn bump(mut self) {
        match self.x { 1 => self.y += 5, _ => self.y += 6 } }";
    copies(method, "", "g.bump()", "1 7 10 0\n");
}

#[test]
fn a_method_with_a_generic_body_copies() {
    let method = "fn bump(mut self) { self.x += id(1) }";
    let extra = "fn id[T](v: T) -> T => v";
    copies(method, extra, "g.bump()", "2 2 10 0\n");
}

#[test]
fn a_part_of_a_local_is_taken_and_a_field_of_a_class_is_copied_as_before() {
    let src = "struct P { x: int }
struct W { p: P }
impl P { fn bump(mut self) { self.x += 1 } }
class C { p: P }
fn run(c: C) {
    let mut l = W { p: P { x: 0 } }
    l.p.bump()
    c.p.bump()
}
";
    let d = dis(src, "run");
    assert_eq!(d.matches("PlaceTake").count(), 1, "{d}");
    assert_eq!(d.matches("PlaceGet").count(), 1, "{d}");
}

/// Runs `src` with `options`, after checking that `run` takes the global: what it printed and the
/// panic it ended with.
fn run_taken(src: &str, options: &Options) -> (String, Option<String>) {
    let d = dis(src, "run");
    assert!(d.contains("PlaceTake"), "expected a take:\n{d}");
    let o = run_source_with(src, options);
    (o.stdout, o.panic)
}

const UNWIND: &str = "struct P { x: int }
impl P {
    fn divide(mut self, d: int) { self.x += 10
        self.x = self.x / d }
    fn spin(mut self) { while true { self.x += 1 } }
    fn down(mut self) { self.x += 1
        self.down() }
}
let mut g = P { x: 1 }
fn run(which: int) {
    defer print(\"defer sees {g.x > 1}\")
    if which == 0 { g.divide(0) } else if which == 1 { g.spin() } else { g.down() }
}
fn main() { run(WHICH) }
";

/// A panic in the method: the write-back is the innermost cleanup of the caller, so the caller's
/// `defer` reads the struct, not the `()` the take left in the slot.
#[test]
fn a_defer_of_the_caller_sees_the_written_back_value_after_a_panic() {
    let (out, panic) = run_taken(&UNWIND.replace("WHICH", "0"), &Options::default());
    assert_eq!(out, "defer sees true\n");
    assert!(panic.is_some_and(|p| p.contains("division by zero")));
}

/// The budget runs out inside the method: the unwinding writes the value back before the grace
/// runs the caller's `defer`.
#[test]
fn a_defer_of_the_caller_sees_the_written_back_value_when_the_budget_runs_out() {
    let options = Options {
        instruction_budget: Some(5_000),
        ..Options::default()
    };
    let (out, panic) = run_taken(&UNWIND.replace("WHICH", "1"), &options);
    assert_eq!(out, "defer sees true\n");
    assert!(panic.is_some_and(|p| p.contains("budget")));
}

/// The method recurses past the call-depth limit: every frame unwinds, then the caller writes the
/// value back before its `defer` runs.
#[test]
fn a_defer_of_the_caller_sees_the_written_back_value_after_the_depth_limit() {
    let options = Options {
        max_call_depth: 200,
        ..Options::default()
    };
    let (out, panic) = run_taken(&UNWIND.replace("WHICH", "2"), &options);
    assert_eq!(out, "defer sees true\n");
    assert!(panic.is_some());
}

/// One method, two globals: the body is walked once, but the answer is per global. `g` is taken
/// for a method that reads `h`, and `h` is copied for it.
#[test]
fn the_answer_for_one_global_is_not_the_answer_for_another() {
    let method = "fn bump(mut self) { self.x += h.y }";
    let src = program(method, "", "g.bump()\n    h.bump()\n    g.bump()");
    let d = dis(&src, "run");
    assert_eq!(d.matches("PlaceTake").count(), 2, "{d}");
    assert_eq!(d.matches("PlaceGet").count(), 1, "{d}");
    assert_eq!(run(&src), "41 2 30 0\n");
}

// The cases below name the global without `print` (which declines on its own), so each fails
// when its rule of the analysis is taken out.

#[test]
fn a_method_that_reads_the_global_in_an_expression_copies() {
    let method = "fn bump(mut self) { self.x += g.y }";
    copies(method, "", "g.bump()", "3 2 10 0\n");
}

#[test]
fn a_method_that_reaches_the_global_through_plain_calls_copies() {
    let method = "fn bump(mut self) { self.x += outer() }";
    let extra = "fn outer() -> int => inner() + 1
fn inner() -> int => g.x";
    copies(method, extra, "g.bump()", "3 2 10 0\n");
}

#[test]
fn a_method_that_reads_another_part_of_the_global_copies() {
    let method = "fn bump(mut self) { self.x += seg.n + 1 }";
    copies(method, "", "seg.a.bump()", "1 2 10 1\n");
}
