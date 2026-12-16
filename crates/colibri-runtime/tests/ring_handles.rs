//! `Ring[T]` from the host (real-time design 8.4): a host and a script share one queue through an
//! `Arc`, across threads, and the script's own `try_push_from` and `try_pop_or` allocate nothing.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use colibri::{Error, NativeMode, Ring, Vm};
use colibri_runtime as colibri;

struct Counting;

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
}

// SAFETY: every method forwards to `System` unchanged, with the caller's arguments, so the
// contract of `GlobalAlloc` is the one `System` already keeps; the thread-local counters are
// `const`-initialised `Cell`s, which never allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if ARMED.with(Cell::get) {
            ALLOCS.with(|c| c.set(c.get() + 1));
        }
        // SAFETY: the caller of this method upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: the caller of this method upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static A: Counting = Counting;

fn vm_with(src: &str, mode: NativeMode) -> Vm {
    let mut vm = Vm::builder().native(mode).build();
    vm.load_source("main.colibri", src)
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
    vm
}

const MODES: [NativeMode; 2] = [NativeMode::Off, NativeMode::Always];

#[test]
fn a_host_and_a_script_share_the_queue_they_pass() {
    for mode in MODES {
        let q = Ring::<i64>::new(4).unwrap();
        let mut vm = vm_with(
            "fn put(q: Ring[int], v: int) -> bool => q.try_push_from(v)\n\
             fn take(q: Ring[int]) -> int => q.try_pop_or(-1)\n",
            mode,
        );
        let put = vm.get_fn::<(Ring<i64>, i64), bool>("put").unwrap();
        let take = vm.get_fn::<(Ring<i64>,), i64>("take").unwrap();
        for v in 1..=4 {
            assert!(put.call(&mut vm, (q.clone(), v)).unwrap());
        }
        // Full: refused, and nothing is lost.
        assert!(!put.call(&mut vm, (q.clone(), 5)).unwrap());
        assert_eq!(q.len(), 4);
        assert_eq!(q.try_pop(), Ok(Some(1)));
        assert_eq!(take.call(&mut vm, (q.clone(),)).unwrap(), 2);
        assert_eq!(q.try_push(9), Ok(true));
        assert_eq!(q.try_push(10), Ok(true));
        assert_eq!(q.try_push(11), Ok(false));
        let got: Vec<i64> = (0..5)
            .map(|_| take.call(&mut vm, (q.clone(),)).unwrap())
            .collect();
        assert_eq!(got, [3, 4, 9, 10, -1], "{mode:?}");
    }
}

#[test]
fn floats_and_bools_keep_their_bits() {
    let f = Ring::<f64>::new(2).unwrap();
    let b = Ring::<bool>::new(2).unwrap();
    let mut vm = vm_with(
        "fn pf(q: Ring[float]) -> bool => q.try_push_from(-0.0)\n\
         fn pb(q: Ring[bool]) -> bool => q.try_push_from(true)\n",
        NativeMode::Off,
    );
    let pf = vm.get_fn::<(Ring<f64>,), bool>("pf").unwrap();
    let pb = vm.get_fn::<(Ring<bool>,), bool>("pb").unwrap();
    assert!(pf.call(&mut vm, (f.clone(),)).unwrap());
    assert!(pb.call(&mut vm, (b.clone(),)).unwrap());
    let z = f.try_pop().unwrap().unwrap();
    assert!(z == 0.0 && z.is_sign_negative());
    assert_eq!(b.try_pop(), Ok(Some(true)));
}

#[test]
fn a_ring_a_script_made_comes_back_as_the_same_queue() {
    let mut vm = vm_with(
        "let Q = Ring[int](capacity: 8)\nfn q() -> Ring[int] => Q\nfn n() -> int => Q.try_pop_or(0)\n",
        NativeMode::Off,
    );
    let q = vm.get_fn::<(), Ring<i64>>("q").unwrap();
    let n = vm.get_fn::<(), i64>("n").unwrap();
    let ring = q.call(&mut vm, ()).unwrap();
    assert_eq!(ring.capacity(), 8);
    assert_eq!(ring.try_push(7), Ok(true));
    assert_eq!(n.call(&mut vm, ()).unwrap(), 7);
}

#[test]
fn a_producer_thread_pushes_and_the_script_pops_in_order() {
    for mode in MODES {
        const N: i64 = 20_000;
        let q = Ring::<i64>::new(16).unwrap();
        let mut vm = vm_with(
            "fn drain(q: Ring[int], n: int) -> int {\n\
             \x20   let mut next = 0\n\
             \x20   let mut bad = 0\n\
             \x20   while next < n {\n\
             \x20       let v = q.try_pop_or(-1)\n\
             \x20       if v >= 0 {\n\
             \x20           if v != next { bad += 1 }\n\
             \x20           next += 1\n\
             \x20       }\n\
             \x20   }\n\
             \x20   return bad\n}\n",
            mode,
        );
        let drain = vm.get_fn::<(Ring<i64>, i64), i64>("drain").unwrap();
        let p = q.clone();
        let t = std::thread::spawn(move || {
            let mut i = 0;
            while i < N {
                if p.try_push(i).unwrap() {
                    i += 1;
                } else {
                    std::hint::spin_loop();
                }
            }
        });
        assert_eq!(drain.call(&mut vm, (q.clone(), N)).unwrap(), 0, "{mode:?}");
        t.join().unwrap();
        assert!(q.is_empty());
    }
}

#[test]
fn the_script_pushes_and_a_host_thread_pops_in_order() {
    for mode in MODES {
        const N: i64 = 20_000;
        let q = Ring::<i64>::new(16).unwrap();
        let mut vm = vm_with(
            "fn fill(q: Ring[int], n: int) {\n\
             \x20   let mut i = 0\n\
             \x20   while i < n {\n\
             \x20       if q.try_push_from(i) { i += 1 }\n\
             \x20   }\n}\n",
            mode,
        );
        let fill = vm.get_fn::<(Ring<i64>, i64), ()>("fill").unwrap();
        let c = q.clone();
        let t = std::thread::spawn(move || {
            let mut next = 0;
            while next < N {
                if let Some(v) = c.try_pop().unwrap() {
                    assert_eq!(v, next);
                    next += 1;
                } else {
                    std::hint::spin_loop();
                }
            }
        });
        fill.call(&mut vm, (q, N)).unwrap();
        t.join().unwrap();
    }
}

#[test]
fn the_signature_says_which_ring() {
    let vm = vm_with("fn f(a: Ring[float]) {}", NativeMode::Off);
    assert!(vm.get_fn::<(Ring<f64>,), ()>("f").is_ok());
    for bad in [
        vm.get_fn::<(Ring<i64>,), ()>("f").err(),
        vm.get_fn::<(Ring<bool>,), ()>("f").err(),
        vm.get_fn::<(colibri::Atomic<f64>,), ()>("f").err(),
    ] {
        assert!(
            matches!(bad, Some(Error::SignatureMismatch { .. })),
            "{bad:?}"
        );
    }
}

#[test]
fn a_ring_of_records_is_not_a_host_ring() {
    let vm = vm_with(
        "class M { a: int, b: float }\nfn f(q: Ring[M]) {}\n",
        NativeMode::Off,
    );
    assert!(matches!(
        vm.get_fn::<(Ring<i64>,), ()>("f").err(),
        Some(Error::SignatureMismatch { .. })
    ));
}

#[test]
fn the_host_ends_work_on_one_thread_and_a_capacity_must_be_a_power_of_two() {
    let q = Ring::<i64>::new(2).unwrap();
    // An end is free again after each call (the busy refusal is tested in the core crate).
    assert_eq!(q.try_push(1), Ok(true));
    assert_eq!(q.try_pop(), Ok(Some(1)));
    assert!(Ring::<i64>::new(3).is_err());
    assert!(Ring::<i64>::new(0).is_err());
}

#[test]
fn a_loop_of_ring_operations_allocates_nothing() {
    for mode in MODES {
        let q = Ring::<f64>::new(8).unwrap();
        let mut vm = vm_with(
            "fn run(q: Ring[float], n: int) -> float {\n\
             \x20   let mut total = 0.0\n\
             \x20   for i in 0..n {\n\
             \x20       q.try_push_from(1.5)\n\
             \x20       total += q.try_pop_or(0.0)\n\
             \x20   }\n\
             \x20   return total\n}\n",
            mode,
        );
        let run = vm.get_fn::<(Ring<f64>, i64), f64>("run").unwrap();
        // Warm up: the first call may build and cache things.
        assert_eq!(run.call(&mut vm, (q.clone(), 4)).unwrap(), 6.0);
        ARMED.with(|c| c.set(true));
        ALLOCS.with(|c| c.set(0));
        let r = run.call(&mut vm, (q.clone(), 100_000)).unwrap();
        ARMED.with(|c| c.set(false));
        assert_eq!(r, 150_000.0);
        // The call itself builds its argument handle (one `Rc`) and nothing per iteration.
        let n = ALLOCS.with(Cell::get);
        eprintln!("ring loop allocations in {mode:?}: {n}");
        assert!(n < 16, "{mode:?}: {n} allocations for 100000 iterations");
    }
}

#[test]
fn host_functions_pass_rings_both_ways() {
    let q = Ring::<i64>::new(4).unwrap();
    let mut vm = Vm::new();
    vm.register_fn_named("put", ["q", "v"], |q: Ring<i64>, v: i64| {
        q.try_push(v).unwrap();
    })
    .unwrap()
    .realtime();
    let c = q.clone();
    vm.register_fn("queue", move || c.clone()).unwrap();
    let text = vm.interface_text();
    assert!(
        text.contains("@realtime fn put(q: Ring[int], v: int)"),
        "{text}"
    );
    assert!(text.contains("fn queue() -> Ring[int]"), "{text}");
    let parsed = colibri::Interface::from_text("host.cbi", &text).unwrap();
    assert_eq!(parsed.canonical_text(), text);
    vm.load_source(
        "main.colibri",
        "fn run() -> int {\n    let q = queue()\n    put(q, 5)\n    put(q, 6)\n    return q.try_pop_or(0) * 10 + q.try_pop_or(0)\n}\n",
    )
    .unwrap_or_else(|e| panic!("{}", e.render(false)));
    let run = vm.get_fn::<(), i64>("run").unwrap();
    assert_eq!(run.call(&mut vm, ()).unwrap(), 56);
    assert!(q.is_empty());
}
