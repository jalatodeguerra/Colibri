//! `BufferSlot[T]` from the host (real-time design 8.4): a host and a script share one slot through
//! an `Arc`, across threads, and the script's own `latch`, `current` and `swapped` allocate nothing.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;
use std::time::Duration;

use colibri::{BufferSlot, CancelHandle, Error, NativeMode, Vm};
use colibri_runtime as colibri;

struct Counting;

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
    static BIGGEST: Cell<usize> = const { Cell::new(0) };
}

/// The allocator under the counters: the runtime's counting allocator, which a memory limit needs.
static INNER: colibri::CountingAlloc<System> = colibri::CountingAlloc(System);

// SAFETY: every method forwards to `INNER` unchanged, with the caller's arguments, so the
// contract of `GlobalAlloc` is the one `INNER` already keeps; the thread-local counters are
// `const`-initialised `Cell`s, which never allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if ARMED.with(Cell::get) {
            ALLOCS.with(|c| c.set(c.get() + 1));
            BIGGEST.with(|c| c.set(c.get().max(l.size())));
        }
        // SAFETY: the caller of this method upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { INNER.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: the caller of this method upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { INNER.dealloc(p, l) }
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

/// How long a two-thread test waits for the other side before it fails: far beyond what a run
/// takes, so that a queue that lost an element fails the test instead of hanging it.
const PATIENCE: Duration = Duration::from_secs(120);

/// Cancels the script's run if it has not ended within [`PATIENCE`]: a script that spins on a
/// ring that lost an element (or on a host thread that failed) ends with `Cancelled` instead of
/// hanging the test. The run ends before [`Watchdog::done`] is called, so a late cancel never
/// reaches another run.
struct Watchdog {
    done: std::sync::mpsc::Sender<()>,
    thread: std::thread::JoinHandle<()>,
}

impl Watchdog {
    fn start(cancel: CancelHandle) -> Watchdog {
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            if wait.recv_timeout(PATIENCE).is_err() {
                // Keep cancelling until the run takes it (it may be between two calls).
                while !cancel.cancel() && wait.try_recv().is_err() {
                    std::thread::yield_now();
                }
            }
        });
        Watchdog { done, thread }
    }

    fn done(self) {
        let _ = self.done.send(());
        self.thread.join().unwrap();
    }
}

#[test]
fn a_host_publishes_and_a_script_latches_and_reads() {
    for mode in MODES {
        let s = BufferSlot::<f64>::new();
        let mut vm = vm_with(
            "fn step(s: BufferSlot[float]) -> float {\n\
             \x20   s.latch()\n\
             \x20   if s.current().len() == 0 { return -1.0 }\n\
             \x20   return s.current()[1]\n}\n\
             fn swapped(s: BufferSlot[float]) -> bool => s.swapped()\n",
            mode,
        );
        let step = vm.get_fn::<(BufferSlot<f64>,), f64>("step").unwrap();
        let swapped = vm.get_fn::<(BufferSlot<f64>,), bool>("swapped").unwrap();
        assert_eq!(step.call(&mut vm, (s.clone(),)).unwrap(), -1.0);
        assert!(!swapped.call(&mut vm, (s.clone(),)).unwrap());
        assert_eq!(s.publish(&[1.0, 2.5]), Ok(false));
        assert_eq!(step.call(&mut vm, (s.clone(),)).unwrap(), 2.5, "{mode:?}");
        assert!(swapped.call(&mut vm, (s.clone(),)).unwrap());
        // Two published before one latch: the newest wins, the older was freed on the spot.
        assert_eq!(s.publish(&[0.0, 7.0]), Ok(false));
        assert_eq!(s.publish(&[0.0, 8.0]), Ok(true));
        assert_eq!(step.call(&mut vm, (s.clone(),)).unwrap(), 8.0);
        // The first buffer came back from the latch; the host frees it.
        assert_eq!(s.collect(), Ok(1));
        assert_eq!(s.collect(), Ok(0));
    }
}

#[test]
fn a_script_publishes_and_the_host_latches_and_reads() {
    for mode in MODES {
        let s = BufferSlot::<i64>::new();
        let mut vm = vm_with(
            "fn make(s: BufferSlot[int], n: int) {\n\
             \x20   let b = Buffer[int](n)\n\
             \x20   for i in 0..n { b[i] = i * 10 }\n\
             \x20   s.publish(b)\n}\n\
             fn reap(s: BufferSlot[int]) -> int => s.collect()\n",
            mode,
        );
        // `publish` and `collect` are main-side: they run in the interpreter in every mode.
        let make = vm.get_fn::<(BufferSlot<i64>, i64), ()>("make").unwrap();
        let reap = vm.get_fn::<(BufferSlot<i64>,), i64>("reap").unwrap();
        make.call(&mut vm, (s.clone(), 3)).unwrap();
        assert_eq!(s.latch(), Ok(true));
        assert_eq!(s.current(), Ok(vec![0, 10, 20]));
        make.call(&mut vm, (s.clone(), 2)).unwrap();
        assert_eq!(s.latch(), Ok(true));
        assert_eq!(s.current(), Ok(vec![0, 10]));
        assert_eq!(s.latch(), Ok(false));
        assert_eq!(s.swapped(), Ok(false));
        assert_eq!(reap.call(&mut vm, (s.clone(),)).unwrap(), 1, "{mode:?}");
    }
}

#[test]
fn a_slot_a_script_made_comes_back_as_the_same_slot() {
    let mut vm = vm_with(
        "let S = BufferSlot[u8]()\nfn s() -> BufferSlot[u8] => S\n\
         fn n() -> int {\n    S.latch()\n    return S.current().len()\n}\n",
        NativeMode::Off,
    );
    let s = vm.get_fn::<(), BufferSlot<u8>>("s").unwrap();
    let n = vm.get_fn::<(), i64>("n").unwrap();
    let slot = s.call(&mut vm, ()).unwrap();
    assert_eq!(slot.publish(&[1, 2, 3, 4]), Ok(false));
    assert_eq!(n.call(&mut vm, ()).unwrap(), 4);
    assert_eq!(slot.current(), Ok(vec![1, 2, 3, 4]));
}

#[test]
fn the_signature_says_which_slot() {
    let vm = vm_with("fn f(a: BufferSlot[float]) {}", NativeMode::Off);
    assert!(vm.get_fn::<(BufferSlot<f64>,), ()>("f").is_ok());
    for bad in [
        vm.get_fn::<(BufferSlot<i64>,), ()>("f").err(),
        vm.get_fn::<(BufferSlot<f32>,), ()>("f").err(),
        vm.get_fn::<(colibri::Atomic<f64>,), ()>("f").err(),
        vm.get_fn::<(colibri::Ring<f64>,), ()>("f").err(),
    ] {
        assert!(
            matches!(bad, Some(Error::SignatureMismatch { .. })),
            "{bad:?}"
        );
    }
}

#[test]
fn a_slot_is_taken_as_a_slot_of_its_own_element_only() {
    let ints = BufferSlot::<i64>::new();
    assert!(BufferSlot::<i64>::from_slot(Arc::clone(ints.slot())).is_some());
    assert!(BufferSlot::<f64>::from_slot(Arc::clone(ints.slot())).is_none());
    assert!(BufferSlot::<f32>::from_slot(Arc::clone(ints.slot())).is_none());
}

#[test]
fn a_publish_collects_four_buffers_given_back_and_not_collected() {
    let s = BufferSlot::<i64>::new();
    for i in 0..5 {
        assert_eq!(s.publish(&[i]), Ok(false), "publish {i}");
        assert_eq!(s.latch(), Ok(true));
    }
    assert_eq!(s.current(), Ok(vec![4]));
    // Four were given back (the first latch had nothing to give back): the publish frees them.
    assert_eq!(s.publish(&[9]), Ok(false));
    assert_eq!(s.collect(), Ok(0), "the publish collected them");
    // The current buffer is still the last latched until the next latch.
    assert_eq!(s.current(), Ok(vec![4]));
    assert_eq!(s.latch(), Ok(true));
    assert_eq!(s.current(), Ok(vec![9]));
    assert_eq!(s.collect(), Ok(1));
}

#[test]
fn a_loop_of_slot_reads_allocates_nothing() {
    for mode in MODES {
        let s = BufferSlot::<f64>::new();
        assert_eq!(s.publish(&[1.5, 2.0]), Ok(false));
        let mut vm = vm_with(
            "fn run(s: BufferSlot[float], n: int) -> float {\n\
             \x20   let mut total = 0.0\n\
             \x20   for i in 0..n {\n\
             \x20       s.latch()\n\
             \x20       let c = s.current()\n\
             \x20       total += c[0]\n\
             \x20       if s.swapped() { total += 0.5 }\n\
             \x20   }\n\
             \x20   return total\n}\n",
            mode,
        );
        let run = vm.get_fn::<(BufferSlot<f64>, i64), f64>("run").unwrap();
        // Warm up: the first call latches the buffer and may build and cache things.
        assert_eq!(run.call(&mut vm, (s.clone(), 4)).unwrap(), 6.5);
        ARMED.with(|c| c.set(true));
        ALLOCS.with(|c| c.set(0));
        let r = run.call(&mut vm, (s.clone(), 100_000)).unwrap();
        ARMED.with(|c| c.set(false));
        assert_eq!(r, 150_000.0);
        // The call builds its argument handle (one `Rc`) and nothing per iteration.
        let n = ALLOCS.with(Cell::get);
        eprintln!("slot loop allocations in {mode:?}: {n}");
        assert!(n < 16, "{mode:?}: {n} allocations for 100000 iterations");
    }
}

#[test]
fn a_host_thread_publishes_while_the_script_latches() {
    for mode in MODES {
        const N: i64 = 5_000;
        let s = BufferSlot::<i64>::new();
        // Every published buffer is `[k, k, k, k]`; a torn or freed buffer shows as a mix.
        let mut vm = vm_with(
            "fn watch(s: BufferSlot[int], last: int) -> int {\n\
             \x20   let mut seen = 0\n\
             \x20   let mut bad = 0\n\
             \x20   let mut prev = 0\n\
             \x20   while seen < last {\n\
             \x20       if s.latch() {\n\
             \x20           let c = s.current()\n\
             \x20           let k = c[0]\n\
             \x20           if c.len() != 4 || c[1] != k || c[2] != k || c[3] != k || k <= prev { bad += 1 }\n\
             \x20           prev = k\n\
             \x20           seen = k\n\
             \x20       }\n\
             \x20   }\n\
             \x20   return bad\n}\n",
            mode,
        );
        let watch = vm.get_fn::<(BufferSlot<i64>, i64), i64>("watch").unwrap();
        let p = s.clone();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = std::sync::Arc::clone(&done);
        let dog = Watchdog::start(vm.cancel_handle());
        let t = std::thread::spawn(move || {
            // No `collect()` between publishes: a publish that finds the return queue full
            // collects it.
            for k in 1..=N {
                p.publish(&[k, k, k, k]).unwrap();
            }
            // A latch that raced the last publish may have filled the queue, and a latch with
            // no room leaves the last buffer pending: collect (as a plug-in's timer does) until
            // the script has seen it.
            while !stop.load(std::sync::atomic::Ordering::Acquire) {
                p.collect().unwrap();
                std::thread::yield_now();
            }
        });
        let bad = watch.call(&mut vm, (s.clone(), N));
        done.store(true, std::sync::atomic::Ordering::Release);
        dog.done();
        t.join().unwrap();
        assert_eq!(bad.unwrap(), 0, "{mode:?}");
    }
}

#[test]
fn host_functions_pass_slots_both_ways() {
    let s = BufferSlot::<f64>::new();
    let mut vm = Vm::new();
    vm.register_fn_named("put", ["s"], |s: BufferSlot<f64>| {
        s.publish(&[3.0]).unwrap();
    })
    .unwrap();
    // The host's latch, and a real-time read of the audio side.
    vm.register_fn_named("flip", ["s"], |s: BufferSlot<f64>| s.latch().unwrap())
        .unwrap();
    vm.register_fn_named("take", ["s"], |s: BufferSlot<f64>| s.swapped().unwrap())
        .unwrap()
        .realtime();
    let c = s.clone();
    vm.register_fn("slot", move || c.clone()).unwrap();
    let text = vm.interface_text();
    assert!(
        text.contains("@realtime fn take(s: BufferSlot[float])"),
        "{text}"
    );
    assert!(text.contains("fn slot() -> BufferSlot[float]"), "{text}");
    let parsed = colibri::Interface::from_text("host.cbi", &text).unwrap();
    assert_eq!(parsed.canonical_text(), text);
    vm.load_source(
        "main.colibri",
        "fn run() -> float {\n    let s = slot()\n    put(s)\n    flip(s)\n    assert(take(s))\n    return s.current()[0]\n}\n",
    )
    .unwrap_or_else(|e| panic!("{}", e.render(false)));
    let run = vm.get_fn::<(), f64>("run").unwrap();
    assert_eq!(run.call(&mut vm, ()).unwrap(), 3.0);
    assert_eq!(s.current(), Ok(vec![3.0]));
}

#[test]
fn a_buffer_over_the_memory_limit_is_refused_before_it_is_allocated_and_published_memory_stays_counted()
 {
    let mut vm = Vm::builder().memory_limit(1 << 20).build();
    vm.load_source(
        "main.colibri",
        "fn make(s: BufferSlot[float], n: int) {\n    let b = Buffer[float](n)\n    s.publish(b)\n}\n",
    )
    .unwrap_or_else(|e| panic!("{}", e.render(false)));
    let make = vm.get_fn::<(BufferSlot<f64>, i64), ()>("make").unwrap();
    let s = BufferSlot::<f64>::new();
    // 32 MiB of floats against a 1 MiB limit: refused, and the block was never asked for.
    BIGGEST.with(|c| c.set(0));
    ARMED.with(|c| c.set(true));
    let r = make.call(&mut vm, (s.clone(), 4_194_304));
    ARMED.with(|c| c.set(false));
    assert!(matches!(r, Err(Error::MemoryLimit { .. })), "{r:?}");
    let biggest = BIGGEST.with(Cell::get);
    assert!(biggest < 1 << 22, "an allocation of {biggest} bytes");
    assert_eq!(s.latch(), Ok(false), "nothing was published");
    // A buffer that fits is published, and the memory it holds is still the program's: filling
    // the limit with published buffers that are never collected is refused, not unbounded.
    let mut published = 0;
    let mut refused = None;
    for _ in 0..64 {
        match make.call(&mut vm, (s.clone(), 65_536)) {
            Ok(()) => {
                published += 1;
                // The audio side latches (giving the old one back); the host does not collect.
                let _ = s.latch();
            }
            Err(e) => {
                refused = Some(e);
                break;
            }
        }
    }
    assert!(published >= 1, "a buffer of 512 KiB fits in 1 MiB");
    assert!(
        matches!(refused, Some(Error::MemoryLimit { .. })),
        "{published} published, then {refused:?}"
    );
    assert!(s.collect().unwrap() <= 4);
}
