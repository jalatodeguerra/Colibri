//! The interpreter's own operations allocate and free nothing in steady state: `assert`,
//! `assert_eq`, `compare`, the `ptr` read and write intrinsics, unit enum variants, a failed
//! `checked_*`, a place hold (`for mut`) and a `Callback` call with scalar arguments. A real-time
//! host runs such code per sample, so a single `malloc` or `free` there is a defect.
//!
//! Each test calls its function three times to warm it up (inline caches, interned values,
//! pooled buffers), then counts the allocations and the frees of further calls. The counters
//! belong to the thread that armed them, so the other tests of this binary do not disturb them.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use colibri::{NativeMode, Vm};
use colibri_runtime as colibri;

struct Counting;

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
    static FREES: Cell<u64> = const { Cell::new(0) };
}

fn bump(counter: &'static std::thread::LocalKey<Cell<u64>>) {
    if ARMED.with(Cell::get) {
        counter.with(|c| c.set(c.get() + 1));
    }
}

// SAFETY: every method forwards to `System` unchanged, with the caller's arguments, so the
// contract of `GlobalAlloc` is the one `System` already keeps; the thread-local counters are
// `const`-initialised `Cell`s, which never allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        bump(&ALLOCS);
        // SAFETY: the caller of this method upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { System.alloc(l) }
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        bump(&ALLOCS);
        // SAFETY: the caller of this method upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { System.alloc_zeroed(l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        bump(&ALLOCS);
        bump(&FREES);
        // SAFETY: the caller of this method upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { System.realloc(p, l, n) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        bump(&FREES);
        // SAFETY: the caller of this method upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static A: Counting = Counting;

/// How many allocations and frees `f` makes on this thread.
fn count(f: impl FnOnce()) -> (u64, u64) {
    ALLOCS.with(|c| c.set(0));
    FREES.with(|c| c.set(0));
    ARMED.with(|c| c.set(true));
    f();
    ARMED.with(|c| c.set(false));
    (ALLOCS.with(Cell::get), FREES.with(Cell::get))
}

const WARM: usize = 3;
const N: i64 = 100;

/// Every test runs in the interpreter and with the native tier forced on (`Always`, which
/// compiles a function at its first call; without the tier built in, it is the interpreter again).
const MODES: [NativeMode; 2] = [NativeMode::Off, NativeMode::Always];

fn vm_with(src: &str, mode: NativeMode) -> Vm {
    let mut vm = Vm::builder().native(mode).build();
    vm.load_source("main.colibri", src)
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
    vm
}

/// Calls `name(N)` three times to warm up, once more under the counter, and returns the result
/// of the counted call with the allocations and frees it made.
fn steady(vm: &mut Vm, name: &str) -> (i64, (u64, u64)) {
    let f = vm.get_fn::<(i64,), i64>(name).unwrap();
    for _ in 0..WARM {
        f.call(vm, (N,)).unwrap();
    }
    let mut result = 0;
    let n = count(|| result = f.call(vm, (N,)).unwrap());
    (result, n)
}

const ASSERTS: &str = r#"
fn asserts(n: int) -> int {
    let mut c = 0
    for i in 0..n {
        assert(i >= 0, "negative")
        assert_eq(i, i)
        assert_eq("a", "a")
        assert_eq(1.5, 1.5)
        c += 1
    }
    return c
}

fn compares(n: int) -> int {
    let mut c = 0
    for i in 0..n {
        c += compare(i, 50)
        c += compare(1.5, 2.5)
        c += compare("a", "b")
    }
    return c
}
"#;

#[test]
fn assert_and_assert_eq_allocate_nothing_when_they_pass() {
    for mode in MODES {
        let mut vm = vm_with(ASSERTS, mode);
        let (r, n) = steady(&mut vm, "asserts");
        assert_eq!(r, N);
        assert_eq!(
            n,
            (0, 0),
            "{mode:?}: allocations and frees in {N} passing asserts"
        );
    }
}

#[test]
fn compare_allocates_nothing() {
    for mode in MODES {
        let mut vm = vm_with(ASSERTS, mode);
        let (r, n) = steady(&mut vm, "compares");
        assert_eq!(r, -50 + 49 - 2 * N);
        assert_eq!(n, (0, 0), "{mode:?}: allocations and frees in {N} compares");
    }
}

#[test]
fn a_failing_assert_still_reports_the_failure() {
    for mode in MODES {
        let mut vm = vm_with(
            "fn bad(n: int) -> int {\n    assert(n < 0, \"n is not negative\")\n    return n\n}\nfn bad_eq(n: int) -> int {\n    assert_eq(n, n + 1)\n    return n\n}\n",
            mode,
        );
        let f = vm.get_fn::<(i64,), i64>("bad").unwrap();
        let e = f.call(&mut vm, (1,)).unwrap_err().to_string();
        assert!(e.contains("n is not negative"), "{mode:?}: {e}");
        let f = vm.get_fn::<(i64,), i64>("bad_eq").unwrap();
        let e = f.call(&mut vm, (1,)).unwrap_err().to_string();
        assert!(
            e.contains("left: 1") && e.contains("right: 2"),
            "{mode:?}: {e}"
        );
    }
}

#[cfg(feature = "ffi")]
mod pointers {
    use super::*;

    fn source() -> String {
        // The library path is native text: it goes in through `string_contents`.
        let lib = colibri_ffi_testlib::PATH
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('{', "\\{")
            .replace('}', "\\}");
        r#"
@link("LIB")
extern "C" {
    fn ct_counter_new(start: i32) -> ptr[i32]
    fn ct_counter_free(c: ptr[i32])
}

let p = ct_counter_new(7)

fn pointer_ops(n: int) -> int {
    let mut c = 0
    for i in 0..n {
        unsafe {
            p.write(i32(i))
            c += int(p.read())
            c += int(p.offset(0).read())
            c += int(p.cast[i32]().read())
        }
    }
    return c
}
"#
        .replace("LIB", &lib)
    }

    #[test]
    fn pointer_reads_and_writes_allocate_nothing() {
        for mode in MODES {
            let mut vm = Vm::builder().allow(colibri::Cap::Ffi).native(mode).build();
            vm.load_source("main.colibri", &source())
                .unwrap_or_else(|e| panic!("{}", e.render(false)));
            let (r, n) = steady(&mut vm, "pointer_ops");
            assert_eq!(r, 3 * (N * (N - 1) / 2));
            assert_eq!(
                n,
                (0, 0),
                "{mode:?}: allocations and frees in {N} rounds of pointer operations"
            );
        }
    }
}
const VARIANTS: &str = r#"
enum Color { Red, Green, Blue }

enum Shape { Dot, Circle(float), Square(float) }

fn rank(c: Color) -> int {
    return match c {
        Color.Red => 1
        Color.Green => 2
        Color.Blue => 3
    }
}

// Only unit variants, a call and a `match`: the loop of this one stays in native code.
fn unit_loop(n: int) -> int {
    let mut c = 0
    for i in 0..n {
        let e = Color.Red
        let f = if i % 2 == 0 { Color.Green } else { Color.Blue }
        c += rank(e) + rank(f)
    }
    return c
}

fn units(n: int) -> int {
    let mut c = 0
    for i in 0..n {
        let e = Color.Red
        let f = if i % 2 == 0 { Color.Green } else { Color.Blue }
        c += rank(e) + rank(f)
        if e == Color.Red { c += 10 }
        if f != Color.Red { c += 100 }
        let s = Shape.Dot
        match s {
            Shape.Dot => { c += 1000 }
            Shape.Circle(r) => { c += 0 }
            Shape.Square(r) => { c += 0 }
        }
    }
    return c
}
"#;

#[test]
fn a_unit_enum_variant_allocates_nothing() {
    for mode in MODES {
        let mut vm = vm_with(VARIANTS, mode);
        let (r, n) = steady(&mut vm, "units");
        // Per round: 1 + (2 or 3) + 10 + 100 + 1000; half the rounds are even.
        assert_eq!(r, 50 * 1113 + 50 * 1114);
        assert_eq!(
            n,
            (0, 0),
            "{mode:?}: allocations and frees in {N} unit variants"
        );
        let (r, n) = steady(&mut vm, "unit_loop");
        assert_eq!(r, 50 * 3 + 50 * 4);
        assert_eq!(
            n,
            (0, 0),
            "{mode:?}: allocations and frees in {N} unit variants of a loop"
        );
    }
}

#[test]
fn unit_variants_keep_their_meaning() {
    for mode in MODES {
        let mut vm = Vm::builder().native(mode).build();
        vm.load_source(
            "main.colibri",
            r#"
    enum Color { Red, Green }
    enum Shape { Dot, Circle(float) }

    fn same() -> bool => Color.Red == Color.Red && Color.Red != Color.Green
    fn shown() -> str => "{Color.Green} {Shape.Dot} {Shape.Circle(1.5)} {[Color.Red, Color.Red]}"
    fn payloads_differ() -> bool => Shape.Circle(1.5) != Shape.Circle(2.5) && Shape.Dot != Shape.Circle(1.5)
    fn kept() -> int {
        let mut xs: List[Color] = []
        for i in 0..5 { xs.push(Color.Red) }
        xs[2] = Color.Green
        let mut c = 0
        for x in xs {
            if x == Color.Red { c += 1 }
        }
        return c
    }
    "#,
        )
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
        assert!(
            vm.get_fn::<(), bool>("same")
                .unwrap()
                .call(&mut vm, ())
                .unwrap()
        );
        assert_eq!(
            vm.get_fn::<(), String>("shown")
                .unwrap()
                .call(&mut vm, ())
                .unwrap(),
            "Green Dot Circle(1.5) [Red, Red]"
        );
        assert!(
            vm.get_fn::<(), bool>("payloads_differ")
                .unwrap()
                .call(&mut vm, ())
                .unwrap()
        );
        assert_eq!(
            vm.get_fn::<(), i64>("kept")
                .unwrap()
                .call(&mut vm, ())
                .unwrap(),
            4
        );
    }
}

const CHECKED: &str = r#"
fn checked_none(n: int) -> int {
    let big = 9223372036854775807
    let small = -9223372036854775807 - 1
    let mut c = 0
    for i in 0..n {
        match big.checked_add(i + 1) { some(v) => { c += v } none => { c += 1 } }
        match small.checked_sub(i + 1) { some(v) => { c += v } none => { c += 1 } }
        match big.checked_mul(i + 2) { some(v) => { c += v } none => { c += 1 } }
        match i.checked_div(0) { some(v) => { c += v } none => { c += 1 } }
    }
    return c
}

fn checked_some(n: int) -> int {
    let mut c = 0
    for i in 0..n {
        match i.checked_add(1) { some(v) => { c += v } none => { c += 1000 } }
    }
    return c
}
"#;

#[test]
fn a_failed_checked_operation_allocates_nothing() {
    for mode in MODES {
        let mut vm = vm_with(CHECKED, mode);
        let (r, n) = steady(&mut vm, "checked_none");
        assert_eq!(r, 4 * N);
        assert_eq!(
            n,
            (0, 0),
            "{mode:?}: allocations and frees in {} failed checked_* calls",
            4 * N
        );
        // A `some(scalar)` is still a boxed enum value (it allocates); it works as before.
        let f = vm.get_fn::<(i64,), i64>("checked_some").unwrap();
        assert_eq!(f.call(&mut vm, (10,)).unwrap(), (1..=10).sum::<i64>());
    }
}

const HOLDS: &str = r#"
struct P { x: float }

let mut xs: List[float] = [1.0, 2.0, 3.0]
let mut m: Map[str, float] = {"a": 1.0, "b": 2.0}

fn for_mut(n: int) -> int {
    for i in 0..n {
        for mut x in xs { x += 1.0 }
    }
    return n
}

fn first() -> int => int(xs[0])
"#;

#[test]
fn a_place_hold_allocates_nothing() {
    for mode in MODES {
        let mut vm = vm_with(HOLDS, mode);
        let (r, n) = steady(&mut vm, "for_mut");
        assert_eq!(r, N);
        assert_eq!(
            n,
            (0, 0),
            "{mode:?}: allocations and frees in {N} `for mut` loops"
        );
        // Every pass of the loops added one to each element: 4 calls of 100 loops.
        let first = vm.get_fn::<(), i64>("first").unwrap();
        assert_eq!(first.call(&mut vm, ()).unwrap(), 1 + 4 * N);
    }
}

#[test]
fn a_hold_still_names_the_place_in_its_message() {
    for mode in MODES {
        let mut vm = vm_with(
            "let mut xs: List[float] = [1.0, 2.0]\nfn bad() -> int {\n    for mut x in xs {\n        xs.push(1.0)\n    }\n    return 0\n}\n",
            mode,
        );
        let e = vm
            .get_fn::<(), i64>("bad")
            .unwrap()
            .call(&mut vm, ())
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("`xs`") && e.contains("while an element is being updated"),
            "{mode:?}: {e}"
        );
    }
}

use std::cell::RefCell;
use std::rc::Rc;

use colibri::Callback;

type Kept = Rc<RefCell<Option<Callback<(f64, i64), f64>>>>;

#[test]
fn a_callback_call_with_scalar_arguments_allocates_nothing() {
    for mode in MODES {
        let kept = Kept::default();
        let mut vm = Vm::builder().native(mode).build();
        let k = Rc::clone(&kept);
        vm.register_fn_named("keep", ["f"], move |f: Callback<(f64, i64), f64>| {
            *k.borrow_mut() = Some(f);
        })
        .unwrap();
        vm.load_source(
            "main.colibri",
            "fn hand_over(k: float) {\n    keep(fn(x: float, n: int) => x * k + float(n))\n}\n",
        )
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
        vm.get_fn::<(f64,), ()>("hand_over")
            .unwrap()
            .call(&mut vm, (0.5,))
            .unwrap();
        let cb = kept
            .borrow_mut()
            .take()
            .expect("a callback was handed over");
        for i in 0..WARM {
            cb.call(&mut vm, (1.0, i as i64)).unwrap();
        }
        let mut sum = 0.0;
        let n = count(|| {
            for i in 0..N {
                sum += cb.call(&mut vm, (i as f64, 1)).unwrap();
            }
        });
        assert!(sum > 0.0);
        assert_eq!(
            n,
            (0, 0),
            "{mode:?}: allocations and frees in {N} callback calls"
        );
    }
}

const CONVERT: &str = r#"
fn float_to_int(n: int) -> int {
    let mut c = 0
    for i in 0..n {
        c += int(float(i) * 1.5)
        c += int(f32(float(i)) * f32(0.5))
    }
    return c
}
"#;

#[test]
fn a_successful_float_to_int_conversion_allocates_nothing() {
    for mode in MODES {
        let mut vm = vm_with(CONVERT, mode);
        let (r, n) = steady(&mut vm, "float_to_int");
        let expect: i64 = (0..N)
            .map(|i| (i as f64 * 1.5) as i64 + (i as f32 * 0.5) as i64)
            .sum();
        assert_eq!(r, expect);
        assert_eq!(
            n,
            (0, 0),
            "{mode:?}: allocations and frees in {N} int(float) calls"
        );
    }
}

const CAPACITY: &str = r#"
fn with_capacity(n: int) -> int {
    let xs = List[int](capacity: n)
    for i in 0..n { xs.push(i) }
    return xs.len()
}

fn grown(n: int) -> int {
    let xs: List[int] = []
    for i in 0..n { xs.push(i) }
    return xs.len()
}

fn reserved_then_one_more(n: int) -> int {
    let xs = List[int](capacity: n)
    for i in 0..n { xs.push(i) }
    xs.push(n)
    return xs.len()
}

let fixed: List[float] = List[float](capacity: 256)

fn refill(n: int) -> int {
    for i in 0..n { fixed.push(float(i)) }
    let mut total = 0
    while fixed.len() > 0 { total += int(fixed.remove(fixed.len() - 1)) }
    return total
}
"#;

#[test]
fn pushes_within_a_reserved_capacity_allocate_nothing() {
    for mode in MODES {
        let mut vm = vm_with(CAPACITY, mode);
        // The list, its block and the argument vector of the constructor call, whatever the number
        // of pushes: three allocations and three frees.
        for n in [1, 10, 100, 1000] {
            let f = vm.get_fn::<(i64,), i64>("with_capacity").unwrap();
            for _ in 0..WARM {
                f.call(&mut vm, (n,)).unwrap();
            }
            let mut r = 0;
            let counted = count(|| r = f.call(&mut vm, (n,)).unwrap());
            assert_eq!(r, n);
            assert_eq!(counted, (3, 3), "{mode:?}: {n} pushes into a reserved list");
        }
        // The control: the same pushes into a list that has to grow allocate more as n grows.
        let f = vm.get_fn::<(i64,), i64>("grown").unwrap();
        f.call(&mut vm, (1000,)).unwrap();
        let counted = count(|| {
            f.call(&mut vm, (1000,)).unwrap();
        });
        assert!(counted.0 > 4, "{mode:?}: a growing list made {counted:?}");
    }
}

#[test]
fn a_push_past_the_capacity_grows_the_list_as_before() {
    for mode in MODES {
        let mut vm = vm_with(CAPACITY, mode);
        let f = vm.get_fn::<(i64,), i64>("reserved_then_one_more").unwrap();
        f.call(&mut vm, (100,)).unwrap();
        let mut r = 0;
        let counted = count(|| r = f.call(&mut vm, (100,)).unwrap());
        assert_eq!(r, 101);
        assert_eq!(
            counted.0, 4,
            "{mode:?}: the three of a reserved list, and the one growth"
        );
    }
}

#[test]
fn a_reserved_list_that_is_reused_allocates_nothing() {
    for mode in MODES {
        let mut vm = vm_with(CAPACITY, mode);
        let (r, n) = steady(&mut vm, "refill");
        assert_eq!(r, (0..N).sum::<i64>());
        assert_eq!(n, (0, 0), "{mode:?}: {N} pushes and removes");
    }
}
