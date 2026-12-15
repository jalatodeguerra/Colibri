//! `Atomic[T]` and `ParamValues` from the host (real-time design 8.4): a host and a script share
//! one cell through an `Arc`, across threads, and the script's own `load`, `store`, `get` and
//! `set` allocate nothing.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use colibri::{Atomic, Error, NativeMode, ParamValues, Vm};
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

fn vm_with(src: &str, mode: NativeMode) -> Vm {
    let mut vm = Vm::builder().native(mode).build();
    vm.load_source("main.colibri", src)
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
    vm
}

const MODES: [NativeMode; 2] = [NativeMode::Off, NativeMode::Always];

/// The script's own handles, made once, and a long loop: zero allocations and zero frees.
const LOOP: &str = r#"
class Pair {
    level: Atomic[float]
    hits: Atomic[int]
    flag: Atomic[bool]
    params: ParamValues
}

fn make() -> Pair {
    return Pair {
        level: Atomic[float](0.5),
        hits: Atomic[int](0),
        flag: Atomic[bool](false),
        params: ParamValues(4),
    }
}

fn run(p: Pair, n: int) -> float {
    let mut total = 0.0
    for i in 0..n {
        let v = p.params.get(i % 4)
        p.params.set(i % 4, v + 1.0)
        p.level.store(p.level.load() * 0.5 + v)
        p.hits.fetch_add(1)
        if p.hits.compare_exchange(i + 1, i + 1) {
            p.flag.store(!p.flag.load())
        }
        total += p.level.swap(0.25)
    }
    return total
}
"#;

#[test]
fn a_loop_of_handle_operations_allocates_and_frees_nothing() {
    for mode in MODES {
        // The script makes the handles once, at load, and keeps them in a global.
        let mut vm = vm_with(
            &format!(
                "{LOOP}\nlet P = make()\nfn spin(n: int) -> float => run(P, n)\nfn hits() -> int => P.hits.load()\n"
            ),
            mode,
        );
        let spin = vm.get_fn::<(i64,), f64>("spin").unwrap();
        for _ in 0..3 {
            spin.call(&mut vm, (100,)).unwrap();
        }
        let mut r = 0.0;
        let n = count(|| r = spin.call(&mut vm, (100,)).unwrap());
        assert!(r.is_finite());
        assert_eq!(n, (0, 0), "{mode:?}: allocations and frees in 100 rounds");
        let hits = vm.get_fn::<(), i64>("hits").unwrap();
        assert_eq!(hits.call(&mut vm, ()).unwrap(), 400);
    }
}

#[test]
fn a_host_and_a_script_share_the_cells_they_pass() {
    let mut vm = vm_with(
        r#"
fn bump(level: Atomic[float], n: Atomic[int], on: Atomic[bool], p: ParamValues) {
    level.store(level.load() + 0.5)
    n.fetch_add(3)
    on.store(!on.load())
    p.set(1, p.get(0) * 2.0)
}
"#,
        NativeMode::Off,
    );
    let bump = vm
        .get_fn::<(Atomic<f64>, Atomic<i64>, Atomic<bool>, ParamValues), ()>("bump")
        .unwrap();
    let (level, n, on) = (
        Atomic::<f64>::new(1.0),
        Atomic::<i64>::new(10),
        Atomic::<bool>::new(false),
    );
    let p = ParamValues::from_values(&[4.0, 0.0]);
    bump.call(&mut vm, (level.clone(), n.clone(), on.clone(), p.clone()))
        .unwrap();
    bump.call(&mut vm, (level.clone(), n.clone(), on.clone(), p.clone()))
        .unwrap();
    assert_eq!(level.load(), 2.0);
    assert_eq!(n.load(), 16);
    assert!(!on.load());
    assert_eq!(p.get(1), Some(8.0));
}

#[test]
fn a_handle_a_script_made_comes_back_as_the_same_cell() {
    let mut vm = vm_with(
        r#"
let LEVEL = Atomic[float](0.25)
let PARAMS = ParamValues(2)
fn level() -> Atomic[float] => LEVEL
fn params() -> ParamValues => PARAMS
fn read() -> float => LEVEL.load() + PARAMS.get(1)
"#,
        NativeMode::Off,
    );
    let level = vm
        .get_fn::<(), Atomic<f64>>("level")
        .unwrap()
        .call(&mut vm, ())
        .unwrap();
    let params = vm
        .get_fn::<(), ParamValues>("params")
        .unwrap()
        .call(&mut vm, ())
        .unwrap();
    let again = vm
        .get_fn::<(), Atomic<f64>>("level")
        .unwrap()
        .call(&mut vm, ())
        .unwrap();
    assert!(Arc::ptr_eq(level.cell(), again.cell()));
    assert_eq!(level.load(), 0.25);
    assert_eq!(params.len(), 2);
    level.store(1.5);
    assert!(params.set(1, 0.5));
    let read = vm.get_fn::<(), f64>("read").unwrap();
    assert_eq!(read.call(&mut vm, ()).unwrap(), 2.0);
}

/// The host thread stores and the script (on this thread) loads, and the other way round, through
/// one `Arc`. The script waits for the host with a loop on the atomic, not a sleep.
#[test]
fn a_host_thread_stores_and_the_script_loads() {
    let mut vm = vm_with(
        r#"
fn await_flag(flag: Atomic[int], level: Atomic[float], p: ParamValues) -> float {
    while flag.load() != 1 {
    }
    return level.load() + p.get(0)
}
"#,
        NativeMode::Off,
    );
    let wait = vm
        .get_fn::<(Atomic<i64>, Atomic<f64>, ParamValues), f64>("await_flag")
        .unwrap();
    let (flag, level, p) = (
        Atomic::<i64>::new(0),
        Atomic::<f64>::new(0.0),
        ParamValues::new(1),
    );
    let host = std::thread::spawn({
        let (flag, level, p) = (flag.clone(), level.clone(), p.clone());
        move || {
            level.store(0.5);
            p.set(0, 0.25);
            flag.store(1);
        }
    });
    let r = wait
        .call(&mut vm, (flag.clone(), level.clone(), p.clone()))
        .unwrap();
    assert_eq!(r, 0.75);
    host.join().unwrap();
}

#[test]
fn the_script_stores_and_a_host_thread_loads() {
    let mut vm = vm_with(
        r#"
fn publish(flag: Atomic[int], level: Atomic[float], p: ParamValues) {
    level.store(0.5)
    p.set(0, 0.25)
    flag.store(1)
}
"#,
        NativeMode::Off,
    );
    let publish = vm
        .get_fn::<(Atomic<i64>, Atomic<f64>, ParamValues), ()>("publish")
        .unwrap();
    let (flag, level, p) = (
        Atomic::<i64>::new(0),
        Atomic::<f64>::new(0.0),
        ParamValues::new(1),
    );
    let started = Arc::new(AtomicBool::new(false));
    let host = std::thread::spawn({
        let (flag, level, p, started) = (flag.clone(), level.clone(), p.clone(), started.clone());
        move || {
            started.store(true, Ordering::Release);
            while flag.load() != 1 {
                std::thread::yield_now();
            }
            level.load() + p.get(0).unwrap()
        }
    });
    while !started.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    publish.call(&mut vm, (flag, level, p)).unwrap();
    assert_eq!(host.join().unwrap(), 0.75);
}

#[test]
fn the_signature_says_which_handle() {
    let vm = vm_with("fn f(a: Atomic[float]) {}", NativeMode::Off);
    assert!(vm.get_fn::<(Atomic<f64>,), ()>("f").is_ok());
    for bad in [
        vm.get_fn::<(Atomic<i64>,), ()>("f").err(),
        vm.get_fn::<(Atomic<bool>,), ()>("f").err(),
        vm.get_fn::<(ParamValues,), ()>("f").err(),
    ] {
        assert!(
            matches!(bad, Some(Error::SignatureMismatch { .. })),
            "{bad:?}"
        );
    }
}

#[test]
fn a_cell_made_for_another_type_is_refused_when_read_back() {
    let mut vm = vm_with(
        "let A = Atomic[int](1)\nfn a() -> Atomic[int] => A\n",
        NativeMode::Off,
    );
    // The Rust type asks for a float, the script's function says int: refused at `get_fn`.
    assert!(matches!(
        vm.get_fn::<(), Atomic<f64>>("a").err(),
        Some(Error::SignatureMismatch { .. })
    ));
    let ok = vm.get_fn::<(), Atomic<i64>>("a").unwrap();
    assert_eq!(ok.call(&mut vm, ()).unwrap().load(), 1);
}

#[test]
fn a_parameter_id_out_of_range_is_a_panic_the_host_sees() {
    let mut vm = vm_with(
        "fn get(p: ParamValues, i: int) -> float => p.get(i)\nfn put(p: ParamValues, i: int) { p.set(i, 1.0) }\n",
        NativeMode::Off,
    );
    let get = vm.get_fn::<(ParamValues, i64), f64>("get").unwrap();
    let put = vm.get_fn::<(ParamValues, i64), ()>("put").unwrap();
    let p = ParamValues::new(3);
    for id in [-1, 3, 100] {
        for e in [
            get.call(&mut vm, (p.clone(), id)).err(),
            put.call(&mut vm, (p.clone(), id)).err(),
        ] {
            match e {
                Some(Error::Panic { message, .. }) => {
                    assert!(message.contains("out of bounds"), "{message}");
                    assert!(message.contains(&id.to_string()), "{message}");
                }
                other => panic!("{id}: {other:?}"),
            }
        }
    }
    assert_eq!(get.call(&mut vm, (p.clone(), 2)).unwrap(), 0.0);
    // The panic left the table alone.
    assert!((0..3).all(|i| p.get(i) == Some(0.0)));
}

/// A host function takes a handle and returns one, and an interface file spells the types; one
/// marked realtime may take them (a handle is a leaf of the graph, not a host object).
#[test]
fn host_functions_pass_handles_both_ways() {
    let level = Atomic::<f64>::new(0.25);
    let params = ParamValues::new(2);
    let mut vm = Vm::new();
    vm.register_fn_named("set_level", ["a", "v"], |a: Atomic<f64>, v: f64| a.store(v))
        .unwrap()
        .realtime();
    vm.register_fn_named("scale", ["p", "k"], |p: ParamValues, k: f64| {
        for i in 0..p.len() {
            p.set(i, p.get(i).unwrap_or(0.0) * k);
        }
    })
    .unwrap();
    let l = level.clone();
    vm.register_fn("meter", move || l.clone()).unwrap();
    let p = params.clone();
    vm.register_fn("table", move || p.clone()).unwrap();
    let text = vm.interface_text();
    assert!(
        text.contains("@realtime fn set_level(a: Atomic[float], v: float)"),
        "{text}"
    );
    assert!(
        text.contains("fn scale(p: ParamValues, k: float)"),
        "{text}"
    );
    assert!(text.contains("fn meter() -> Atomic[float]"), "{text}");
    assert!(text.contains("fn table() -> ParamValues"), "{text}");
    // The `.cbi` text reads back to the same text: `.cbi` names both types.
    let parsed = colibri::Interface::from_text("host.cbi", &text).unwrap();
    assert_eq!(parsed.canonical_text(), text);
    vm.load_source(
        "main.colibri",
        "fn run() -> float {
    let a = meter()
    set_level(a, a.load() * 4.0)
    let t = table()
    t.set(0, 1.0)
    t.set(1, 2.0)
    scale(t, 3.0)
    return a.load() + t.get(1)
}
",
    )
    .unwrap_or_else(|e| panic!("{}", e.render(false)));
    let run = vm.get_fn::<(), f64>("run").unwrap();
    assert_eq!(run.call(&mut vm, ()).unwrap(), 7.0);
    assert_eq!(level.load(), 1.0);
    assert_eq!((params.get(0), params.get(1)), (Some(3.0), Some(6.0)));
}
