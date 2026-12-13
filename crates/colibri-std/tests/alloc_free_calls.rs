//! A call across the embedding boundary with scalar arguments allocates nothing in steady state:
//! a host-to-Colibri entry call, a Colibri-to-host call (`math.sqrt`) and a method call on a host
//! class. A real-time host (audio, games) calls these per sample.
//!
//! The counting allocator counts allocations and frees only on the thread that armed it, so the
//! other tests of this binary and the harness do not disturb the numbers.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use colibri::{Callback, Handle, HostType, TypeBuilder, Vm};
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

struct Buf(Vec<f64>);

impl HostType for Buf {
    const NAME: &'static str = "Buf";
    fn describe(d: &mut TypeBuilder<'_, Self>) {
        d.method("get", ["i"], |this: &Buf, i: i64| this.0[i as usize]);
        d.method_mut("set", ["i", "x"], |this: &mut Buf, i: i64, x: f64| {
            this.0[i as usize] = x;
        });
    }
}

const SRC: &str = "
import math

let mut g_cur = 0.0

fn gain(x: float) -> float {
    g_cur = g_cur + 0.001 * (0.5 - g_cur)
    return x * g_cur
}

fn roots(n: int) -> float {
    let mut acc = 0.0
    for i in 0..n {
        acc = acc + math.sqrt(float(i))
    }
    return acc
}

fn fill(b: Buf, n: int) {
    for i in 0..n {
        b.set(i, b.get(i) * 0.5 + 1.0)
    }
}

fn mix(a: int, b: float, c: bool, d: int, e: float, f: int) -> float {
    return b + float(a + d + f) + e
}

fn hand_over(k: float) {
    keep(fn(x: float, n: int) => x * k + float(n))
}
";

type Kept = Rc<RefCell<Option<Callback<(f64, i64), f64>>>>;

fn vm() -> Vm {
    vm_keeping(Kept::default())
}

/// A `Vm` whose host function `keep` stores the callback it is given in `kept`.
fn vm_keeping(kept: Kept) -> Vm {
    let mut vm = Vm::builder().build();
    colibri_std::install(&mut vm).expect("installs");
    vm.register_type::<Buf>().expect("registers");
    vm.register_fn_named("keep", ["f"], move |f: Callback<(f64, i64), f64>| {
        *kept.borrow_mut() = Some(f);
    })
    .expect("registers");
    vm.load_source("main.colibri", SRC)
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
    vm
}

const WARM: usize = 4;
const CALLS: usize = 200;

#[test]
fn an_entry_call_with_scalar_arguments_allocates_nothing() {
    let mut vm = vm();
    let gain = vm.get_fn::<(f64,), f64>("gain").unwrap();
    let mix = vm
        .get_fn::<(i64, f64, bool, i64, f64, i64), f64>("mix")
        .unwrap();
    for _ in 0..WARM {
        gain.call(&mut vm, (1.0,)).unwrap();
        mix.call(&mut vm, (1, 2.0, true, 3, 4.0, 5)).unwrap();
    }
    let mut sum = 0.0;
    let n = count(|| {
        for i in 0..CALLS {
            sum += gain.call(&mut vm, (i as f64,)).unwrap();
            sum += mix.call(&mut vm, (1, 2.0, true, 3, 4.0, 5)).unwrap();
        }
    });
    assert!(sum > 0.0);
    assert_eq!(n, (0, 0), "allocations and frees in {CALLS} entry calls");
}

#[test]
fn a_host_function_call_allocates_nothing() {
    let mut vm = vm();
    let roots = vm.get_fn::<(i64,), f64>("roots").unwrap();
    for _ in 0..WARM {
        roots.call(&mut vm, (10,)).unwrap();
    }
    let n = count(|| {
        roots.call(&mut vm, (CALLS as i64,)).unwrap();
    });
    assert_eq!(
        n,
        (0, 0),
        "allocations and frees in {CALLS} calls of math.sqrt from a loop"
    );
}

#[test]
fn a_method_call_on_a_host_class_allocates_nothing() {
    let mut vm = vm();
    let buf: Handle<Buf> = vm.insert(Buf(vec![1.0; 256]));
    let fill = vm.get_fn::<(Handle<Buf>, i64), ()>("fill").unwrap();
    for _ in 0..WARM {
        fill.call(&mut vm, (buf, 8)).unwrap();
    }
    let n = count(|| {
        fill.call(&mut vm, (buf, 256)).unwrap();
    });
    assert_eq!(
        n,
        (0, 0),
        "allocations and frees in 256 get/set calls on a host object"
    );
}

#[test]
fn a_callback_call_with_scalar_arguments_allocates_nothing() {
    let kept = Kept::default();
    let mut vm = vm_keeping(Rc::clone(&kept));
    let hand_over = vm.get_fn::<(f64,), ()>("hand_over").unwrap();
    hand_over.call(&mut vm, (0.5,)).unwrap();
    let cb = kept
        .borrow_mut()
        .take()
        .expect("the script handed a callback over");
    for i in 0..WARM {
        cb.call(&mut vm, (1.0, i as i64)).unwrap();
    }
    let mut sum = 0.0;
    let n = count(|| {
        for i in 0..CALLS {
            sum += cb.call(&mut vm, (i as f64, 1)).unwrap();
        }
    });
    assert!(sum > 0.0);
    assert_eq!(n, (0, 0), "allocations and frees in {CALLS} callback calls");
}
