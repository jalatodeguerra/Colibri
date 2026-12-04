//! The instruction budget (EMBEDDING §5).

use std::cell::Cell;
use std::rc::Rc;

use colibri_runtime as colibri;

/// A builder for the tests of this file. `COLIBRI_TEST_SLICE=n` runs every test with the budget
/// counted in slices of `n` steps: nothing may change (the file's numbers are exact). A value
/// that is not a positive number is a mistake in the CI step, not a reason to run unsliced.
fn builder() -> colibri::VmBuilder {
    let b = colibri::Vm::builder();
    match std::env::var("COLIBRI_TEST_SLICE") {
        Err(_) => b,
        Ok(v) => match v.parse::<u32>() {
            Ok(n) if n > 0 => b.safepoint_slice(n),
            _ => panic!("COLIBRI_TEST_SLICE must be a positive number of steps, not {v:?}"),
        },
    }
}

fn vm_with(budget: u64) -> (colibri::Vm, colibri::SharedBuffer) {
    let out = colibri::SharedBuffer::new();
    let vm = builder()
        .stdout(Box::new(out.clone()))
        .instruction_budget(budget)
        .build();
    (vm, out)
}

fn exhausted(err: &colibri::Error) -> (&Option<colibri::Location>, &Vec<colibri::StackFrame>) {
    match err {
        colibri::Error::BudgetExhausted {
            location, stack, ..
        } => (location, stack),
        other => panic!("expected the budget to run out, got {other:?}"),
    }
}

#[test]
fn an_infinite_loop_runs_out_and_the_vm_stays_usable() {
    let (mut vm, out) = vm_with(10_000);
    vm.load_source(
        "spin.colibri",
        "let mut n = 0\nfn spin() {\n    while true {\n        n += 1\n    }\n}\nfn fine() -> int {\n    n += 1\n    return n\n}\n",
    )
    .unwrap();
    let spin = vm.get_fn::<(), ()>("spin").unwrap();
    let err = spin.call(&mut vm, ()).unwrap_err();
    let (location, stack) = exhausted(&err);
    assert_eq!(location.as_ref().unwrap().file, "spin.colibri");
    assert_eq!(stack[0].function, "spin");
    let text = err.render(false);
    assert!(
        text.starts_with("error: the instruction budget is exhausted\n"),
        "{text}"
    );
    assert!(text.contains("at spin (spin.colibri:"), "{text}");
    assert!(err.to_string().contains("instruction budget"));
    // It took about the allotment (plus the grace for cleanups).
    assert!(vm.steps_used() >= 10_000, "{}", vm.steps_used());
    assert!(vm.steps_used() < 10_000 + 10_100, "{}", vm.steps_used());
    // The next entry gets a fresh allotment, and the module state is intact.
    let fine = vm.get_fn::<(), i64>("fine").unwrap();
    let after = fine.call(&mut vm, ()).unwrap();
    assert!(after > 100, "the loop's writes are kept: {after}");
    assert!(vm.steps_used() < 20, "{}", vm.steps_used());
    assert_eq!(out.contents(), "");
}

#[test]
fn defers_and_drop_hooks_run_while_it_unwinds() {
    let (mut vm, out) = vm_with(5_000);
    vm.load_source(
        "spin.colibri",
        r#"
class Res { label: str }

impl Drop for Res {
    fn drop(self) { print("drop {self.label}") }
}

fn spin() {
    defer print("deferred")
    let r = Res { label: "r" }
    while true {
    }
}
"#,
    )
    .unwrap();
    let spin = vm.get_fn::<(), ()>("spin").unwrap();
    let err = spin.call(&mut vm, ()).unwrap_err();
    exhausted(&err);
    // Last in, first out: the binding, then the defer.
    assert_eq!(out.contents(), "drop r\ndeferred\n");
}

#[test]
fn cleanups_get_a_grace_and_then_are_skipped() {
    let (mut vm, out) = vm_with(2_000);
    vm.load_source(
        "spin.colibri",
        r#"
class Res { label: str }

impl Drop for Res {
    fn drop(self) {
        print("hook {self.label}")
        while true {
        }
    }
}

fn spin() {
    defer print("never printed")
    let a = Res { label: "a" }
    let b = Res { label: "b" }
    defer {
        print("deferred loop")
        while true {
        }
    }
    while true {
    }
}
"#,
    )
    .unwrap();
    let spin = vm.get_fn::<(), ()>("spin").unwrap();
    let err = spin.call(&mut vm, ()).unwrap_err();
    exhausted(&err);
    // The first defer ran (it loops until the grace is gone); after that the hooks and the
    // defer below it were skipped, but the call ended: no hang, no hook output.
    let printed = out.contents();
    assert!(printed.starts_with("deferred loop\n"), "{printed}");
    assert!(!printed.contains("never printed"), "{printed}");
    assert!(!printed.contains("hook"), "{printed}");
    // The whole thing is bounded: allotment plus the grace of 10 000.
    assert!(
        vm.steps_used() < 2_000 + 10_000 + 200,
        "{}",
        vm.steps_used()
    );
    // And the Vm is fine: the same call runs out again the same way.
    assert!(matches!(
        spin.call(&mut vm, ()),
        Err(colibri::Error::BudgetExhausted { .. })
    ));
}

#[test]
fn deep_recursion_runs_out_before_the_stack_does() {
    // The default native stack of a test thread allows about eighty frames in a debug build.
    let (mut vm, _) = vm_with(40);
    vm.load_source("r.colibri", "fn down(n: int) -> int => down(n + 1) + 1\n")
        .unwrap();
    let down = vm.get_fn::<(i64,), i64>("down").unwrap();
    let err = down.call(&mut vm, (0,)).unwrap_err();
    let (_, stack) = exhausted(&err);
    assert!(stack.len() > 20 && stack.len() <= 41, "{}", stack.len());
    assert_eq!(stack[0].function, "down");
}

#[test]
fn every_entry_gets_its_own_allotment() {
    let (mut vm, _) = vm_with(1_000);
    vm.load_source(
        "w.colibri",
        "fn work(n: int) -> int {\n    let mut total = 0\n    for i in 0..n {\n        total += i\n    }\n    return total\n}\n",
    )
    .unwrap();
    let work = vm.get_fn::<(i64,), i64>("work").unwrap();
    for _ in 0..5 {
        assert_eq!(work.call(&mut vm, (100,)).unwrap(), 4950);
    }
    assert!(work.call(&mut vm, (100_000,)).is_err());
    assert_eq!(work.call(&mut vm, (100,)).unwrap(), 4950);
    // A step counts per statement, per iteration and per call, so the total is a small
    // multiple of the iterations.
    let used = vm.steps_used();
    assert!((100..=500).contains(&used), "{used}");
}

#[test]
fn the_budget_can_be_changed_or_lifted_at_any_time() {
    let (mut vm, _) = vm_with(100);
    vm.load_source(
        "w.colibri",
        "fn work() -> int {\n    let mut t = 0\n    for i in 0..10000 {\n        t += 1\n    }\n    return t\n}\n",
    )
    .unwrap();
    let work = vm.get_fn::<(), i64>("work").unwrap();
    assert!(work.call(&mut vm, ()).is_err());
    vm.set_instruction_budget(None);
    assert_eq!(work.call(&mut vm, ()).unwrap(), 10_000);
    vm.set_instruction_budget(Some(1_000_000));
    assert_eq!(work.call(&mut vm, ()).unwrap(), 10_000);
    assert!(vm.steps_used() > 10_000);
    vm.set_instruction_budget(Some(50));
    assert!(work.call(&mut vm, ()).is_err());
}

#[test]
fn looping_builtins_cost_a_step_per_element() {
    let (mut vm, _) = vm_with(1_000_000);
    vm.load_source(
        "b.colibri",
        r#"
let mut big: List[int] = []
fn fill() {
    for i in 0..50000 {
        big.push(i)
    }
}
fn search() -> bool => big.contains(-1)
fn sorted() -> int {
    big.sort()
    return big[0]
}
"#,
    )
    .unwrap();
    let fill = vm.get_fn::<(), ()>("fill").unwrap();
    let search = vm.get_fn::<(), bool>("search").unwrap();
    let sorted = vm.get_fn::<(), i64>("sorted").unwrap();
    fill.call(&mut vm, ()).unwrap();
    vm.set_instruction_budget(Some(10_000));
    // One built-in call, but it looks at 50 000 elements.
    assert!(matches!(
        search.call(&mut vm, ()),
        Err(colibri::Error::BudgetExhausted { .. })
    ));
    assert!(matches!(
        sorted.call(&mut vm, ()),
        Err(colibri::Error::BudgetExhausted { .. })
    ));
    vm.set_instruction_budget(Some(1_000_000));
    assert!(!search.call(&mut vm, ()).unwrap());
    assert!(vm.steps_used() >= 50_000);
}

#[test]
fn iter_on_a_huge_range_is_cheap_and_what_it_yields_is_charged() {
    let (mut vm, _) = vm_with(10_000);
    vm.load_source(
        "r.colibri",
        r#"
fn first() -> int {
    for x in (0..9223372036854775807).iter() {
        return x
    }
    return -1
}
fn consume() -> int {
    let mut n = 0
    for x in (0..9223372036854775807).iter() {
        n += x
    }
    return n
}
fn stepping() -> int {
    let mut it = (0..9223372036854775807).iter()
    let mut n = 0
    while true {
        match it.next() {
            some(x) => n += x,
            none => break,
        }
    }
    return n
}
fn empty_body() {
    for _ in (0..9223372036854775807).iter() {
    }
}
fn to_list() -> int => (0..9223372036854775807).to_list().len()
"#,
    )
    .unwrap();
    // Creating the iterator is constant work.
    let first = vm.get_fn::<(), i64>("first").unwrap();
    assert_eq!(first.call(&mut vm, ()).unwrap(), 0);
    assert!(vm.steps_used() < 100, "{}", vm.steps_used());
    // The elements are charged as they are consumed.
    let consume = vm.get_fn::<(), i64>("consume").unwrap();
    assert!(matches!(
        consume.call(&mut vm, ()),
        Err(colibri::Error::BudgetExhausted { .. })
    ));
    let empty_body = vm.get_fn::<(), ()>("empty_body").unwrap();
    assert!(matches!(
        empty_body.call(&mut vm, ()),
        Err(colibri::Error::BudgetExhausted { .. })
    ));
    let stepping = vm.get_fn::<(), i64>("stepping").unwrap();
    assert!(matches!(
        stepping.call(&mut vm, ()),
        Err(colibri::Error::BudgetExhausted { .. })
    ));
    // `to_list` is still charged its length up front (or refused as too long).
    let to_list = vm.get_fn::<(), i64>("to_list").unwrap();
    assert!(to_list.call(&mut vm, ()).is_err());
}

#[test]
fn top_level_code_has_a_budget_too() {
    let (mut vm, out) = vm_with(1_000);
    let err = vm
        .load_source("spin.colibri", "print(\"start\")\nwhile true {\n}\n")
        .unwrap_err();
    exhausted(&err);
    assert_eq!(out.contents(), "start\n");
    assert!(matches!(
        vm.get_fn::<(), ()>("main"),
        Err(colibri::Error::NotLoaded)
    ));
    vm.load_source("fine.colibri", "fn main() {\n    print(\"fine\")\n}\n")
        .unwrap();
    vm.run_main().unwrap();
    assert_eq!(out.contents(), "start\nfine\n");
}

#[test]
fn run_main_is_one_entry() {
    let (mut vm, _) = vm_with(500);
    vm.load_source("m.colibri", "fn main() {\n    while true {\n    }\n}\n")
        .unwrap();
    let err = vm.run_main().unwrap_err();
    exhausted(&err);
}

#[test]
fn reentrant_calls_share_the_entrys_budget() {
    let (mut vm, _) = vm_with(5_000);
    let handle: Rc<Cell<Option<colibri::Fn<(), i64>>>> = Rc::new(Cell::new(None));
    let h = Rc::clone(&handle);
    let swallowed = Rc::new(Cell::new(0));
    let s = Rc::clone(&swallowed);
    vm.register_fn("again", move |cx: &mut colibri::Ctx| -> i64 {
        // Each reentrant call is cheap, but they all draw from one allotment.
        for _ in 0..100_000 {
            match h.get().unwrap().call(cx, ()) {
                Ok(_) => {}
                Err(colibri::Error::BudgetExhausted { .. }) => {
                    s.set(s.get() + 1);
                    return -1;
                }
                Err(other) => panic!("unexpected {other:?}"),
            }
        }
        0
    })
    .unwrap();
    vm.load_source(
        "r.colibri",
        "fn one() -> int => 1\nfn run_it() -> int => again()\n",
    )
    .unwrap();
    handle.set(Some(vm.get_fn::<(), i64>("one").unwrap()));
    let run_it = vm.get_fn::<(), i64>("run_it").unwrap();
    // The host function swallowed the exhaustion and returned normally, but the entry as a
    // whole still ran out: the script cannot hide it.
    let err = run_it.call(&mut vm, ()).unwrap_err();
    exhausted(&err);
    assert_eq!(swallowed.get(), 1);
    // A reentrant call only shares: the next entry starts afresh.
    let one = vm.get_fn::<(), i64>("one").unwrap();
    assert_eq!(one.call(&mut vm, ()).unwrap(), 1);
}

#[test]
fn a_host_function_sees_the_steps_so_far() {
    let (mut vm, _) = vm_with(100_000);
    let seen = Rc::new(Cell::new(0u64));
    let s = Rc::clone(&seen);
    vm.register_fn("probe", move |cx: &mut colibri::Ctx| {
        s.set(cx.steps_used());
    })
    .unwrap();
    vm.load_source(
        "p.colibri",
        "fn f() {\n    for i in 0..10 {\n        let x = i\n    }\n    probe()\n}\n",
    )
    .unwrap();
    let f = vm.get_fn::<(), ()>("f").unwrap();
    f.call(&mut vm, ()).unwrap();
    assert!(seen.get() >= 20, "{}", seen.get());
    assert!(vm.steps_used() >= seen.get());
}

#[test]
fn an_unlimited_vm_never_runs_out() {
    let mut vm = builder()
        .stdout(Box::new(colibri::SharedBuffer::new()))
        .build();
    vm.load_source(
        "u.colibri",
        "fn f() -> int {\n    let mut t = 0\n    for i in 0..200000 {\n        t += 1\n    }\n    return t\n}\n",
    )
    .unwrap();
    let f = vm.get_fn::<(), i64>("f").unwrap();
    assert_eq!(f.call(&mut vm, ()).unwrap(), 200_000);
    assert!(vm.steps_used() > 200_000);
}

const SET_ALGEBRA: &str = "struct K { v: int }
impl Eq for K { fn eq(self, o: K) -> bool => self.v == o.v }
fn ints() -> int {
    let a = Set((0..5000).to_list())
    let b = Set((2500..7500).to_list())
    return a.union(b).len()
}
fn ks() -> int {
    let a = Set((0..400).to_list().map(fn(i) => K { v: i }))
    let b = Set((200..600).to_list().map(fn(i) => K { v: i }))
    return a.union(b).len()
}
";

#[test]
fn set_algebra_on_ints_ignores_an_unrelated_user_eq() {
    // A scan per element would take about 25 million steps.
    let (mut vm, _) = vm_with(500_000);
    vm.load_source("sets.colibri", SET_ALGEBRA).unwrap();
    let ints = vm.get_fn::<(), i64>("ints").unwrap();
    assert_eq!(ints.call(&mut vm, ()).unwrap(), 7500);
}

#[test]
fn set_algebra_by_a_user_eq_charges_the_comparisons() {
    let (mut vm, _) = vm_with(50_000);
    vm.load_source("sets.colibri", SET_ALGEBRA).unwrap();
    let ks = vm.get_fn::<(), i64>("ks").unwrap();
    // 400 x 400 comparisons do not fit in 50 000 steps.
    let err = ks.call(&mut vm, ()).unwrap_err();
    exhausted(&err);
    let (mut vm, _) = vm_with(5_000_000);
    vm.load_source("sets.colibri", SET_ALGEBRA).unwrap();
    let ks = vm.get_fn::<(), i64>("ks").unwrap();
    assert_eq!(ks.call(&mut vm, ()).unwrap(), 600);
}

struct Pt {
    x: i64,
}

impl colibri::HostType for Pt {
    const NAME: &'static str = "Pt";
    fn describe(d: &mut colibri::TypeBuilder<'_, Self>) {
        d.static_fn("new", ["x"], |x: i64| Pt { x });
        d.show(|p: &Pt| format!("Pt{}", p.x));
        d.eq(|a: &Pt, b: &Pt| a.x == b.x);
    }
}

const PT_SET: &str = "fn main() {\n    let xs: List[Pt] = []\n    let mut i = 0\n    while i < 4000 {\n        xs.push(Pt.new(i + 100))\n        i += 1\n    }\n    let s = Set(xs)\n    print(s.len())\n}\n";

#[test]
fn host_eq_hooks_and_key_scans_are_charged() {
    // 4 000 objects with an `eq` hook make about 8 million comparisons; a budget of 200 000
    // steps must stop that (a hook call and a scanned key are a step each, EMBEDDING §5).
    let (mut vm, _) = vm_with(200_000);
    vm.register_type::<Pt>().unwrap();
    vm.load_source("pts.colibri", PT_SET).unwrap();
    let err = vm.run_main().unwrap_err();
    exhausted(&err);
    assert!(vm.steps_used() < 200_000 + 10_100, "{}", vm.steps_used());
    // Within a big enough budget the same program completes, and costs at least the
    // comparisons it made.
    let (mut vm, out) = vm_with(100_000_000);
    vm.register_type::<Pt>().unwrap();
    vm.load_source("pts.colibri", &PT_SET.replace("4000", "300"))
        .unwrap();
    vm.run_main().unwrap();
    assert_eq!(out.contents(), "300\n");
    assert!(vm.steps_used() > 300 * 299 / 2, "{}", vm.steps_used());
}

/// The steps of one run of `main`.
fn steps_of(source: &str) -> u64 {
    let mut vm = builder()
        .stdout(Box::new(colibri::SharedBuffer::new()))
        .instruction_budget(10_000_000)
        .build();
    vm.load_source("a.colibri", source).unwrap();
    vm.run_main().unwrap();
    vm.steps_used()
}

#[test]
fn the_closure_built_ins_cost_a_step_for_each_element_and_the_calls_of_the_closure() {
    // Written in Colibri, they charge a step for each element of the receiver (whether or not
    // the walk stops early), plus the calls of the closure. The numbers are what the
    // tree-walker and the VM agreed on before the tree-walker was retired.
    for (call, steps) in [
        ("xs.map(fn(x) => x + 1).len()", 18),
        ("xs.filter(fn(x) => x > 4).len()", 18),
        ("xs.any(fn(x) => x == 5)", 12),
        ("xs.all(fn(x) => x < 3)", 12),
        ("xs.find(fn(x) => x == 5)", 12),
        ("xs.find_index(fn(x) => x == 5)", 12),
        ("xs.fold(0, fn(a, x) => a + x)", 18),
        // 7 elements, 14 added: what it adds is what it costs
        ("xs.flat_map(fn(x) => [x, x]).len()", 25),
        ("xs.sorted_by(fn(a, b) => a - b).len()", 25),
        ("some(1).map(fn(x) => x + 1)", 5),
        ("some(1).and_then(fn(x) => some(x + 1))", 5),
        (
            "[1, 2].map(fn(x) => xs.filter(fn(y) => y > x).len()).len()",
            36,
        ),
    ] {
        let source = format!(
            "fn main() {{\n    let xs = [5, 3, 9, 1, 7, 2, 8]\n    let r = {call}\n    print(r)\n}}"
        );
        assert_eq!(steps_of(&source), steps, "{call}");
    }
    for (stmt, steps) in [
        ("ys.retain(fn(x) => x > 4)", 17),
        ("ys.sort_by(fn(a, b) => a - b)", 24),
        ("ys.sort_by_key(fn(x) => 0 - x)", 17),
        ("ys.for_each(fn(x) => print(x))", 17),
    ] {
        let source =
            format!("fn main() {{\n    let mut ys = [5, 3, 9, 1, 7, 2, 8]\n    {stmt}\n}}");
        assert_eq!(steps_of(&source), steps, "{stmt}");
    }
}

#[test]
fn a_budget_that_runs_out_inside_a_closure_built_in_stops_at_the_call() {
    {
        let mut vm = builder()
            .stdout(Box::new(colibri::SharedBuffer::new()))
            .instruction_budget(40)
            .build();
        vm.load_source(
            "a.colibri",
            "fn main() {\n    let xs = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]\n    let ys = xs.map(fn(x) => x + 1).map(fn(x) => x + 1).map(fn(x) => x + 1)\n    print(ys.len())\n}",
        )
        .unwrap();
        let err = vm.run_main().unwrap_err();
        let (location, stack) = exhausted(&err);
        assert_eq!(location.as_ref().unwrap().line, 3);
        assert_eq!(stack.last().unwrap().function, "main");
    }
}

#[test]
fn a_for_mut_over_structs_that_lends_its_slots_charges_what_copying_them_did() {
    let source = "struct P { x: int, y: float }
fn main() {
    let mut ps = [P { x: 0, y: 0.5 }, P { x: 1, y: 1.5 }, P { x: 2, y: 2.5 }]
    for round in 0..4 {
        for mut p in ps {
            p.x += round
            p.y *= 2.0
        }
    }
    print(\"{ps[0].x} {ps[1].x} {ps[2].x} {ps[2].y}\")
}";
    // A regression guard: step counts are approximate (EMBEDDING §5), so the exact number is
    // pinned here. The count was 47 before the loop lent the slot.
    assert_eq!(steps_of(source), 47);
}

#[test]
fn a_budget_that_runs_out_in_a_for_mut_trip_writes_the_elements_back_before_the_defers() {
    // The loop lends the element's slot to the loop variable on the VM. The budget dies in the
    // middle of a trip; the trip's landing pad puts the variable back, so a deferred statement
    // of the function (outside the loop, so it may name the list) sees every element.
    let run = || {
        let out = colibri::SharedBuffer::new();
        let mut vm = builder()
            .stdout(Box::new(out.clone()))
            .instruction_budget(60)
            .build();
        vm.load_source(
            "a.colibri",
            "struct P { x: int }
fn main() {
    let mut ps = [P { x: 0 }, P { x: 0 }, P { x: 0 }, P { x: 0 }]
    defer print(\"{ps[0].x} {ps[1].x} {ps[2].x} {ps[3].x}\")
    for round in 0..1000 {
        for mut p in ps {
            p.x += 1
        }
    }
}",
        )
        .unwrap();
        let err = vm.run_main().unwrap_err();
        exhausted(&err);
        (out.contents(), vm.steps_used())
    };
    // The deferred print sees every element as the trips left them: the in-flight element is
    // written back with its trip's increment (the first two elements went round once more than
    // the last two), and the run stops one step past the budget of 60.
    assert_eq!(run(), ("6 6 5 5\n".to_string(), 61));
}

/// What one run shows: the output, how it ended, and the steps it took.
fn observe(slice: Option<u32>, budget: u64, source: &str) -> (String, String, u64, u64) {
    let out = colibri::SharedBuffer::new();
    let mut b = colibri::Vm::builder()
        .stdout(Box::new(out.clone()))
        .instruction_budget(budget);
    if let Some(n) = slice {
        b = b.safepoint_slice(n);
    }
    let mut vm = b.build();
    vm.load_source("a.colibri", source).unwrap();
    let ended = match vm.run_main() {
        Ok(()) => "ok".to_string(),
        Err(e) => e.render(false),
    };
    (out.contents(), ended, vm.steps_used(), vm.safepoints_run())
}

/// A slice changes nothing a program or the host can see: the same output, the same ending, and
/// the same step count, whether the budget runs out (grace included) or not.
#[test]
fn slices_of_the_budget_change_neither_the_steps_nor_the_outcome() {
    let programs = [
        "fn main() {\n    let mut t = 0\n    for i in 0..3000 {\n        t += i\n    }\n    print(t)\n}",
        "fn main() {\n    defer print(\"deferred\")\n    while true {\n    }\n}",
        "fn f(n: int) -> int => if n == 0 { 0 } else { f(n - 1) + 1 }\nfn main() {\n    print(f(400))\n}",
        "fn main() {\n    let xs = (0..500).to_list()\n    print(xs.map(fn(x) => x + 1).filter(fn(x) => x % 2 == 0).fold(0, fn(a, x) => a + x))\n}",
        "fn main() {\n    let mut ps = [0, 0, 0, 0]\n    for round in 0..300 {\n        for mut p in ps {\n            p += 1\n        }\n    }\n    print(ps[0])\n}",
    ];
    for source in programs {
        for budget in [50, 1_000, 5_000, 1_000_000] {
            let (out, ended, steps, none) = observe(None, budget, source);
            assert_eq!(none, 0);
            // With a slice of one step every step of every entry is a safepoint: the others
            // see that many steps, a slice at a time.
            let (_, _, _, every_step) = observe(Some(1), budget, source);
            for slice in [1, 7, 4096] {
                let (o, e, s, hits) = observe(Some(slice), budget, source);
                let what = format!("slice {slice}, budget {budget}: {source}");
                assert_eq!((&o, &e, s), (&out, &ended, steps), "{what}");
                let expected = every_step / u64::from(slice);
                assert!(
                    hits.abs_diff(expected) <= 1,
                    "{hits} safepoints, not about {expected}, {what}"
                );
            }
        }
    }
}

/// A host that calls in for a few steps at a time (a game's `update()` each frame): the steps of
/// the calls add up toward the slice, so a slice that no single call reaches still ends.
fn host_calls(slice: Option<u32>, calls: u32) -> (u64, u64) {
    let mut b = colibri::Vm::builder()
        .stdout(Box::new(colibri::SharedBuffer::new()))
        .instruction_budget(1_000_000);
    if let Some(n) = slice {
        b = b.safepoint_slice(n);
    }
    let mut vm = b.build();
    vm.load_source(
        "u.colibri",
        "fn update() {\n    let mut t = 0\n    for i in 0..10 {\n        t += i\n    }\n}\n",
    )
    .unwrap();
    let update = vm.get_fn::<(), ()>("update").unwrap();
    let before = vm.safepoints_run();
    let mut total = 0;
    for _ in 0..calls {
        update.call(&mut vm, ()).unwrap();
        total += vm.steps_used();
    }
    (total, vm.safepoints_run() - before)
}

#[test]
fn short_host_calls_add_up_to_safepoints() {
    let (total, none) = host_calls(None, 2000);
    assert_eq!(none, 0);
    assert_eq!(total % 2000, 0, "every call takes the same steps");
    let per_call = total / 2000;
    assert!(per_call < 100, "{per_call} steps a call: below the slice");
    assert_eq!(total, 44_000);
    // The steps of the load before the calls shift the first window; the counts are pinned.
    for (slice, expected) in [
        (1u32, 44_000),
        (7, 6285),
        (100, 439),
        (1000, 43),
        (4096, 10),
    ] {
        let (steps, hits) = host_calls(Some(slice), 2000);
        assert_eq!(steps, total, "slice {slice}");
        assert_eq!(hits, expected, "slice {slice}, {per_call} steps a call");
    }
}

/// Coroutines that run for a few steps between waits: each resumption has a budget of its own,
/// but the steps of all of them count toward the slice.
fn ticks(slice: Option<u32>) -> (String, u64, u64) {
    let out = colibri::SharedBuffer::new();
    let mut b = colibri::Vm::builder()
        .stdout(Box::new(out.clone()))
        .instruction_budget(10_000_000);
    if let Some(n) = slice {
        b = b.safepoint_slice(n);
    }
    let mut vm = b.build();
    vm.load_source(
        "t.colibri",
        "fn ping(a: Signal, b: Signal, n: int) {\n    for i in 0..n {\n        wait_for(a)\n        b.emit()\n    }\n}\nfn pong(a: Signal, b: Signal, n: int) {\n    for i in 0..n {\n        a.emit()\n        wait_for(b)\n    }\n}\nfn main() {\n    let a = Signal()\n    let b = Signal()\n    let p = go ping(a, b, 2000)\n    let q = go pong(a, b, 2000)\n    p.join()\n    q.join()\n    print(\"done\")\n}\n",
    )
    .unwrap();
    vm.run_main().unwrap();
    (out.contents(), vm.steps_used(), vm.safepoints_run())
}

#[test]
fn short_coroutine_resumptions_add_up_to_safepoints() {
    let (out, steps, none) = ticks(None);
    assert_eq!((out.as_str(), none), ("done\n", 0));
    // One slice per step counts every step of every resumption.
    let (out1, steps1, all) = ticks(Some(1));
    assert_eq!((out1.as_str(), steps1), ("done\n", steps));
    assert_eq!(all, 12_011, "every step of every resumption");
    for (slice, expected) in [(7u32, 1715), (100, 119), (1000, 11), (4096, 2)] {
        let (o, s, hits) = ticks(Some(slice));
        assert_eq!((o.as_str(), s), ("done\n", steps), "slice {slice}");
        assert_eq!(hits, expected, "slice {slice}");
    }
}

const BIG_BYTES: &str = "fn big() -> Bytes {\n    let mut b = Bytes([0, 1])\n    for i in 0..22 {\n        let o = BytesBuilder()\n        o.push_bytes(b)\n        o.push_bytes(b)\n        b = o.to_bytes()\n    }\n    return b\n}\n";

#[test]
fn slices_cost_the_range_they_copy_not_the_buffer() {
    let (mut vm, _) = vm_with(1_000_000);
    vm.load_source(
        "slices.colibri",
        &format!(
            "{BIG_BYTES}fn run() -> int {{\n    let b = big()\n    let mut n = 0\n    for i in 0..20 {{\n        n += b.slice(i, i + 10).len()\n    }}\n    return n\n}}\n"
        ),
    )
    .unwrap();
    let run = vm.get_fn::<(), i64>("run").unwrap();
    assert_eq!(run.call(&mut vm, ()).unwrap(), 200);
}

#[test]
fn an_endless_loop_of_large_slices_still_runs_out() {
    let (mut vm, _) = vm_with(1_000_000);
    vm.load_source(
        "spin.colibri",
        &format!(
            "{BIG_BYTES}fn spin() {{\n    let b = big()\n    while true {{\n        let s = b.slice(0, 4000000)\n    }}\n}}\n"
        ),
    )
    .unwrap();
    let spin = vm.get_fn::<(), ()>("spin").unwrap();
    let err = spin.call(&mut vm, ()).unwrap_err();
    let text = err.render(false);
    // The failing call was a 4 MB copy, and the report names it.
    assert!(
        text.contains("note: the last call, `slice` of 4000000 bytes"),
        "{text}"
    );
}

#[test]
fn replace_pad_and_join_are_charged_by_their_output() {
    // 64 KB of `a`, each replaced by 40 bytes: 2.5 MB out per call, ~40k steps; a budget of
    // 1M cannot afford 100 of them.
    let (mut vm, _) = vm_with(1_000_000);
    vm.load_source(
        "rep.colibri",
        "fn spin() {\n    let s = \"\".pad_left(65536)\n    let t = \"\".pad_left(40)\n    for i in 0..100 {\n        let r = s.replace(\" \", t)\n    }\n}\n",
    )
    .unwrap();
    let spin = vm.get_fn::<(), ()>("spin").unwrap();
    assert!(matches!(
        spin.call(&mut vm, ()).unwrap_err(),
        colibri::Error::BudgetExhausted { .. }
    ));
    let (mut vm, _) = vm_with(1_000_000);
    vm.load_source(
        "pad.colibri",
        "fn spin() {\n    for i in 0..100 {\n        let r = \"\".pad_left(10000000)\n    }\n}\n",
    )
    .unwrap();
    let spin = vm.get_fn::<(), ()>("spin").unwrap();
    assert!(matches!(
        spin.call(&mut vm, ()).unwrap_err(),
        colibri::Error::BudgetExhausted { .. }
    ));
}

/// Runs `source`'s `spin()` under `budget` and says whether the budget ran out.
fn runs_out(budget: u64, source: &str) -> bool {
    let (mut vm, _) = vm_with(budget);
    vm.load_source("spin.colibri", source).unwrap();
    let spin = vm.get_fn::<(), ()>("spin").unwrap();
    match spin.call(&mut vm, ()) {
        Ok(()) => false,
        Err(colibri::Error::BudgetExhausted { .. }) => true,
        Err(other) => panic!("{other:?}"),
    }
}

/// A list of `n` ints, as the start of a program.
fn list_of(n: usize) -> String {
    format!(
        "fn make() -> List[int] {{\n    let mut xs: List[int] = []\n    for i in 0..{n} {{\n        xs.push(i)\n    }}\n    return xs\n}}\n"
    )
}

#[test]
fn list_slices_are_charged_by_their_range_and_run_out_when_they_add_up() {
    // 1000-element slices cost about 1000 steps each: 600 of them (600k) fit in 1M, 2000 do
    // not. Charged by the 5000-element receiver, even the first would not fit in a few runs.
    let body = |n: usize| {
        format!(
            "{}fn spin() {{\n    let xs = make()\n    for i in 0..{n} {{\n        let s = xs[0..1000]\n    }}\n}}\n",
            list_of(5000)
        )
    };
    assert!(!runs_out(1_000_000, &body(600)));
    assert!(runs_out(1_000_000, &body(2000)));
}

#[test]
fn extend_and_flat_map_are_charged_by_what_they_add() {
    // `a.extend(xs)` of 2000 elements costs 2000 steps, whatever the length of `a`.
    let extend = |n: usize| {
        format!(
            "{}fn spin() {{\n    let xs = make()\n    for i in 0..{n} {{\n        let mut a: List[int] = []\n        a.extend(xs)\n    }}\n}}\n",
            list_of(2000)
        )
    };
    assert!(!runs_out(1_000_000, &extend(200)));
    assert!(runs_out(1_000_000, &extend(2000)));
    let flat = |n: usize| {
        format!(
            "{}fn spin() {{\n    let xs = make()\n    let one = [1]\n    let r = one.flat_map(fn(x: int) => xs)\n    for i in 0..{n} {{\n        let r = one.flat_map(fn(x: int) => xs)\n    }}\n}}\n",
            list_of(2000)
        )
    };
    assert!(!runs_out(1_000_000, &flat(200)));
    assert!(runs_out(1_000_000, &flat(2000)));
}

#[test]
fn join_is_charged_by_its_output() {
    // Eight 64 KB strings joined: 512 KB out, ~8k steps and the items; 300 of them are over 2M.
    let src = |n: usize| {
        format!(
            "fn spin() {{\n    let big = \"\".pad_left(65536)\n    let parts = [big, big, big, big, big, big, big, big]\n    for i in 0..{n} {{\n        let r = parts.join(\"\")\n    }}\n}}\n"
        )
    };
    assert!(!runs_out(2_000_000, &src(10)));
    assert!(runs_out(2_000_000, &src(1000)));
}

#[test]
fn replace_is_charged_by_what_it_built() {
    // No match: the output is the 64 KB input (1024 steps), however long the replacement is.
    let src = |pat: &str, n: usize| {
        format!(
            "fn spin() {{\n    let s = \"\".pad_left(65536)\n    let t = \"\".pad_left(1000)\n    for i in 0..{n} {{\n        let r = s.replace(\"{pat}\", t)\n    }}\n}}\n"
        )
    };
    assert!(!runs_out(1_000_000, &src("z", 500)));
    // Every byte matches: 64 MB out per call.
    assert!(runs_out(1_000_000, &src(" ", 5)));
}

#[test]
fn string_concatenation_and_interpolation_are_charged_by_the_result() {
    let plus = |n: usize| {
        format!(
            "fn spin() {{\n    let s = \"\".pad_left(65536)\n    for i in 0..{n} {{\n        let r = s + s\n    }}\n}}\n"
        )
    };
    // 128 KB out = 2048 steps per `+`: 100 fit in 1M, 2000 do not.
    assert!(!runs_out(1_000_000, &plus(100)));
    assert!(runs_out(1_000_000, &plus(2000)));
    let interp = |n: usize| {
        format!(
            "fn spin() {{\n    let s = \"\".pad_left(65536)\n    for i in 0..{n} {{\n        let r = \"{{s}}-{{s}}-{{s}}\"\n    }}\n}}\n"
        )
    };
    assert!(!runs_out(1_000_000, &interp(100)));
    assert!(runs_out(1_000_000, &interp(2000)));
}

#[test]
fn repeat_is_charged_by_its_result() {
    // 1 MB out is ~15.6k steps a call: 30 fit in 1M, 100 do not. A call that cost nothing would
    // let the 100 pass.
    let src = |n: usize| {
        format!(
            "fn spin() {{\n    for i in 0..{n} {{\n        let r = \"a\".repeat(1000000)\n    }}\n}}\n"
        )
    };
    assert!(!runs_out(1_000_000, &src(30)));
    assert!(runs_out(1_000_000, &src(100)));
}

#[test]
fn trim_strip_and_lines_are_charged_by_the_text_they_walk() {
    // A 64 KB text is 1024 steps a call: 100 calls fit in 1M, 2000 do not.
    for call in [
        "s.trim_start()",
        "s.trim_end()",
        "s.strip_prefix(\"b\")",
        "s.strip_suffix(\"b\")",
        "s.lines()",
    ] {
        let src = |n: usize| {
            format!(
                "fn spin() {{\n    let s = \"\".pad_left(65536)\n    for i in 0..{n} {{\n        let r = {call}\n    }}\n}}\n"
            )
        };
        assert!(!runs_out(1_000_000, &src(100)), "{call}");
        assert!(runs_out(1_000_000, &src(2000)), "{call}");
    }
}

#[test]
fn iterator_methods_are_charged_for_each_item_they_consume() {
    let src = |body: &str| {
        format!("fn spin() {{\n    let s = \"a\".repeat(100000)\n    let r = {body}\n}}\n")
    };
    for body in [
        "s.chars().count()",
        "s.chars().to_list().len()",
        "s.chars().any(fn(c) => c == 'b')",
        "s.chars().map(fn(c) => c).count()",
        "s.chars().filter(fn(c) => true).count()",
    ] {
        assert!(runs_out(100_000, &src(body)), "{body}");
        assert!(!runs_out(10_000_000, &src(body)), "{body}");
    }
}

#[test]
fn lazy_adapters_charge_only_the_items_taken() {
    // Ten million items would cost far more than the budget, if `map` and `filter` ran ahead.
    assert!(!runs_out(
        100_000,
        "fn spin() {\n    let r = (0..10000000).iter().map(fn(x) => x * 2).filter(fn(x) => x > 4).take(3).to_list()\n}\n"
    ));
    assert!(runs_out(
        100_000,
        "fn spin() {\n    let r = (0..10000000).iter().map(fn(x) => x * 2).count()\n}\n"
    ));
}

#[test]
fn later_iterator_methods_are_charged_for_each_item_they_consume() {
    let src = |body: &str| {
        format!("fn spin() {{\n    let s = \"a\".repeat(100000)\n    let r = {body}\n}}\n")
    };
    for body in [
        "s.chars().skip(1).count()",
        "s.chars().zip(s.chars()).count()",
        "s.chars().chain(s.chars()).count()",
        "s.chars().flat_map(fn(c) => [c]).count()",
        "s.chars().take_while(fn(c) => true).count()",
        "s.chars().skip_while(fn(c) => true).count()",
        "s.chars().for_each(fn(c) => print(c))",
        "s.chars().last()",
        "s.chars().map(fn(c) => 1).sum()",
        "s.chars().map(fn(c) => 1).min()",
        "s.chars().map(fn(c) => 1).max()",
        "s.chars().map(fn(c) => \"a\").join(\",\")",
        "(0..100000).map(fn(x) => x).count()",
        "(0..100000).sum()",
    ] {
        assert!(runs_out(100_000, &src(body)), "{body}");
        assert!(!runs_out(10_000_000, &src(body)), "{body}");
    }
}

#[test]
fn later_lazy_adapters_charge_only_the_items_taken() {
    // Ten million items would cost far more than the budget, if any of these ran ahead.
    for body in [
        "(0..10000000).skip(2).take(3).to_list()",
        "(0..10000000).take_while(fn(x) => x < 3).to_list()",
        "(0..10000000).zip((0..10000000).iter()).take(3).to_list()",
        "(0..10000000).chain((0..10000000).iter()).take(3).to_list()",
        "(0..10000000).flat_map(fn(x) => [x, x]).take(3).to_list()",
        "(0..10000000).skip_while(fn(x) => x < 3).take(3).to_list()",
    ] {
        let src = format!("fn spin() {{\n    let r = {body}\n}}\n");
        assert!(!runs_out(100_000, &src), "{body}");
    }
    for body in [
        "(0..10000000).zip((0..10000000).iter()).count()",
        "(0..10000000).flat_map(fn(x) => [x]).count()",
        "(0..10000000).skip_while(fn(x) => x < 9999999).count()",
        "(0..10000000).chain((0..1).iter()).count()",
    ] {
        let src = format!("fn spin() {{\n    let r = {body}\n}}\n");
        assert!(runs_out(100_000, &src), "{body}");
    }
}
