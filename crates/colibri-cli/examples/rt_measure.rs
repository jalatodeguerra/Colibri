//! Measurements for the real-time design (M0): memory per `Vm`, `Vm` create time, and the
//! allocations a thread-local makes on first touch in a new thread.
//!
//! ```text
//! rt_measure mem    minimal|bq off|always [extra-vms]
//! rt_measure create minimal|bq off|always lazy|all [runs]
//! rt_measure tls    minimal|bq off|always
//! ```
//!
//! `minimal` is `fn main() {}`; `bq` is `benchmarks/dsp/shapes.colibri`. Run each command in its
//! own process (the memory numbers are the process's), from a release build for `mem` and
//! `create`, and from a build with debug info (the dev profile) for `tls`, which prints a
//! backtrace for every allocation.
//!
//! * `mem`: the resident set (Linux only, from `/proc/self/status`) and the bytes the global
//!   allocator holds, before and after one `Vm` is built, loaded and called, then after
//!   `extra-vms` more (default 8) of the same, which gives the cost of one more `Vm`.
//! * `create`: the median of `runs` (default 21) of each phase of making a `Vm`: build, load
//!   (parse, check, and compile when `all`: `compile_all_at_load`), `run_main` (the program's
//!   init), the first call of an entry and the second.
//! * `tls`: builds and warms a `Vm` on this thread, then hands it to a fresh thread, which makes
//!   the first entry call it ever makes under an allocator that records every allocation with a
//!   backtrace. A call on the fresh thread that allocates is a thread-local that allocates on
//!   first touch (realtime-design 8.3 item 4). The hand-over is for measuring only: a `Vm` is not
//!   `Send` (that is what #262 is for), the two threads never run at the same time, and the `Vm`
//!   is dropped on this thread again.

use std::alloc::{GlobalAlloc, Layout, System};
use std::backtrace::Backtrace;
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use colibri_runtime::{NativeMode, Vm};

struct Counting;

/// Bytes held by the allocator now, on every thread.
static LIVE: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static IN_HOOK: Cell<bool> = const { Cell::new(false) };
    static FREES: Cell<u64> = const { Cell::new(0) };
    static LOG: RefCell<Vec<(usize, Backtrace)>> = const { RefCell::new(Vec::new()) };
}

fn record(size: usize) {
    if ARMED.try_with(Cell::get) != Ok(true) || IN_HOOK.try_with(Cell::get) != Ok(false) {
        return;
    }
    IN_HOOK.with(|c| c.set(true));
    let bt = Backtrace::force_capture();
    let _ = LOG.try_with(|l| l.borrow_mut().push((size, bt)));
    IN_HOOK.with(|c| c.set(false));
}

fn record_free() {
    // Not the frees of `record`'s own backtrace capture.
    if ARMED.try_with(Cell::get) == Ok(true) && IN_HOOK.try_with(Cell::get) == Ok(false) {
        let _ = FREES.try_with(|c| c.set(c.get() + 1));
    }
}

// SAFETY: every method forwards to `System` unchanged, with the caller's arguments, so the
// contract of `GlobalAlloc` is the one `System` already keeps. The bookkeeping only reads and
// writes `const`-initialised thread-locals and an atomic, and `record` guards against its own
// allocations (`IN_HOOK`).
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        LIVE.fetch_add(l.size() as isize, Relaxed);
        record(l.size());
        // SAFETY: the caller upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { System.alloc(l) }
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        LIVE.fetch_add(l.size() as isize, Relaxed);
        record(l.size());
        // SAFETY: the caller upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { System.alloc_zeroed(l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        LIVE.fetch_add(n as isize - l.size() as isize, Relaxed);
        record(n);
        record_free();
        // SAFETY: the caller upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { System.realloc(p, l, n) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size() as isize, Relaxed);
        record_free();
        // SAFETY: the caller upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static A: Counting = Counting;

fn live() -> isize {
    LIVE.load(Relaxed)
}

/// The resident set in kB (Linux), 0 elsewhere.
fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmRSS:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        })
        .unwrap_or(0)
}

struct Program {
    name: &'static str,
    source: String,
    /// The entry that is called, and the call before it (reset), if any.
    entry: &'static str,
    prepare: Option<&'static str>,
}

fn program(name: &str) -> Program {
    match name {
        "minimal" => Program {
            name: "minimal",
            source: "fn noop() {}\nfn main() {}\n".to_string(),
            entry: "noop",
            prepare: None,
        },
        "bq" => Program {
            name: "bq",
            source: std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../benchmarks/dsp/shapes.colibri"),
            )
            .expect("benchmarks/dsp/shapes.colibri"),
            entry: "bq_locals",
            prepare: Some("reset"),
        },
        // Touches what the thread-locals of the engine are for: dropping nested values (the drop
        // depth), comparing and map lookups (the comparison flags), and a collection that
        // crosses to Rust (the conversion depth and room). Its calls allocate (it builds
        // objects, a map and a list): in `tls`, what call 1 allocates and call 2 does not is
        // the first touch.
        "mix" => Program {
            name: "mix",
            source: "class Node { next: Node?, v: int }
fn mix() {
    let mut n = Node { next: none, v: 0 }
    for i in 0..4 { n = Node { next: some(n), v: i } }
    let m = {1: 2.0, 3: 4.0}
    let mut a = 0
    for i in 0..8 {
        a += compare(i, 3)
        if m.contains_key(i) { a += 1 }
        if [i, 1] == [1, i] { a += 1 }
    }
}
fn ret_list() -> List[float] => [1.0, 2.0, 3.0]
fn main() {}
"
            .to_string(),
            entry: "mix",
            prepare: None,
        },
        other => panic!("program {other}: minimal, bq or mix"),
    }
}

fn mode_of(s: &str) -> NativeMode {
    match s {
        "off" => NativeMode::Off,
        "always" => NativeMode::Always,
        other => panic!("mode {other}: off or always"),
    }
}

fn build(mode: NativeMode, compile_all: bool) -> Vm {
    Vm::builder()
        .native(mode)
        .compile_all_at_load(compile_all)
        .build()
}

fn load(vm: &mut Vm, p: &Program) {
    vm.load_source("p.colibri", &p.source)
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
    vm.run_main()
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
}

/// Calls the entry (after `prepare`) `n` times.
fn call_entry(vm: &mut Vm, p: &Program, n: usize) {
    let f = vm.get_fn::<(), ()>(p.entry).expect("entry");
    let prep = p.prepare.map(|r| vm.get_fn::<(), ()>(r).expect("prepare"));
    for _ in 0..n {
        if let Some(r) = &prep {
            r.call(vm, ()).expect("prepare");
        }
        f.call(vm, ()).expect("entry");
    }
}

fn mem(p: &Program, mode: NativeMode, extra: usize) {
    let (r0, l0) = (rss_kb(), live());
    let mut first = build(mode, false);
    load(&mut first, p);
    call_entry(&mut first, p, 3);
    let (r1, l1) = (rss_kb(), live());
    let mut more = Vec::new();
    for _ in 0..extra {
        let mut vm = build(mode, false);
        load(&mut vm, p);
        call_entry(&mut vm, p, 3);
        more.push(vm);
    }
    let (r2, l2) = (rss_kb(), live());
    let n = extra.max(1) as f64;
    println!("program {} native {:?}", p.name, mode);
    println!(
        "process before any Vm      : rss {r0} kB, heap {} kB",
        l0 / 1024
    );
    println!(
        "after 1 Vm (loaded, 3 calls): rss {r1} kB, heap {} kB  (+{} kB rss, +{} kB heap)",
        l1 / 1024,
        r1 - r0,
        (l1 - l0) / 1024
    );
    println!(
        "after {} more Vms          : rss {r2} kB, heap {} kB",
        extra,
        l2 / 1024
    );
    println!(
        "marginal per Vm            : {:.0} kB rss, {:.0} kB heap",
        (r2 - r1) as f64 / n,
        (l2 - l1) as f64 / 1024.0 / n
    );
    drop(more);
    drop(first);
}

fn median(v: &mut [Duration]) -> Duration {
    v.sort();
    v[v.len() / 2]
}

fn create(p: &Program, mode: NativeMode, all: bool, runs: usize) {
    let mut phases: [Vec<Duration>; 6] = Default::default();
    for _ in 0..runs {
        let t0 = Instant::now();
        let mut vm = build(mode, all);
        let t1 = Instant::now();
        vm.load_source("p.colibri", &p.source)
            .unwrap_or_else(|e| panic!("{}", e.render(false)));
        let t2 = Instant::now();
        vm.run_main()
            .unwrap_or_else(|e| panic!("{}", e.render(false)));
        let t3 = Instant::now();
        call_entry(&mut vm, p, 1);
        let t4 = Instant::now();
        call_entry(&mut vm, p, 1);
        let t5 = Instant::now();
        for (v, d) in phases
            .iter_mut()
            .zip([t1 - t0, t2 - t1, t3 - t2, t4 - t3, t5 - t4, t3 - t0])
        {
            v.push(d);
        }
    }
    let us = |v: &mut Vec<Duration>| median(v).as_secs_f64() * 1e6;
    println!(
        "program {} native {:?} compile_all_at_load {all}, median of {runs}, microseconds:",
        p.name, mode
    );
    let names = [
        "build (Vm::builder().build())",
        "load_source (parse, check, compile if all)",
        "run_main (init)",
        "first call of entry",
        "second call of entry",
        "build + load + run_main",
    ];
    for (n, v) in names.iter().zip(phases.iter_mut()) {
        println!("  {n:<44} {:10.1}", us(v));
    }
}

/// `Vm` is not `Send`; this carries it to a thread for the measurement, see the module docs. It
/// is a `ManuallyDrop` so that the `Vm` cannot be dropped on the measuring thread, not even when
/// that thread panics (it is then leaked).
struct Carried(std::mem::ManuallyDrop<Vm>);
// SAFETY: for this measurement only, and not a pattern for embedders. The `Vm` is built and
// warmed on one thread, used by exactly one other thread while the first waits in `join` (the
// spawn and the join order every access of the second thread between the first thread's
// accesses), never dropped on the second thread (`ManuallyDrop`), and dropped on the first
// thread again. No two threads touch it, or anything it shares an `Rc` with, at once, which is
// what makes this tolerable; whether a `Vm` may do it in general is what the `SendVm` work of
// the design (8.3) is about.
unsafe impl Send for Carried {}

fn tls(p: &Program, mode: NativeMode) {
    let mut vm = build(mode, false);
    load(&mut vm, p);
    call_entry(&mut vm, p, 3);
    // The handle is an id: looked up here, so that the fresh thread's first act is the call.
    let f = vm.get_fn::<(), ()>(p.entry).expect("entry");
    // `mix` also returns a list to Rust, on the fresh thread.
    let ret = (p.name == "mix").then(|| vm.get_fn::<(), Vec<f64>>("ret_list").expect("ret_list"));
    if let Some(ret) = &ret {
        for _ in 0..3 {
            ret.call(&mut vm, ()).expect("ret_list");
        }
    }
    let carried = Carried(std::mem::ManuallyDrop::new(vm));
    let (vm, report) = std::thread::spawn(move || {
        let mut carried = carried;
        let mut out = Vec::new();
        for call in 1..=3 {
            FREES.with(|c| c.set(0));
            LOG.with(|l| l.borrow_mut().clear());
            mark("start");
            ARMED.with(|c| c.set(true));
            let r = f.call(&mut *carried.0, ());
            ARMED.with(|c| c.set(false));
            r.expect("entry");
            if let Some(ret) = &ret {
                ARMED.with(|c| c.set(true));
                let r = ret.call(&mut *carried.0, ());
                ARMED.with(|c| c.set(false));
                assert_eq!(r.expect("ret_list").len(), 3);
            }
            let log = LOG.with(|l| std::mem::take(&mut *l.borrow_mut()));
            let frees = FREES.with(Cell::get);
            out.push((call, log, frees));
        }
        (carried, out)
    })
    .join()
    .expect("the measuring thread");
    println!(
        "program {} native {:?}: entry `{}` on a fresh thread",
        p.name, mode, p.entry
    );
    // Allocations grouped by where they come from (the innermost frames of this repository).
    let keyed: Vec<Vec<(String, usize)>> = report
        .iter()
        .map(|(_, log, _)| {
            log.iter()
                .map(|(size, bt)| (frames(bt, 3).join(" <- "), *size))
                .collect()
        })
        .collect();
    for (call, log, frees) in &report {
        println!(
            "call {call}: {} allocations, {frees} frees, {} bytes",
            log.len(),
            log.iter().map(|(s, _)| s).sum::<usize>()
        );
    }
    // First touch: what call 1 allocates that call 2 does not (by site, with its count).
    if let (Some(first), Some(second)) = (keyed.first(), keyed.get(1)) {
        let count = |keys: &[(String, usize)], k: &str| keys.iter().filter(|(g, _)| g == k).count();
        let mut seen = Vec::new();
        for (k, _) in first {
            if seen.contains(&k) {
                continue;
            }
            seen.push(k);
            let (c1, c2) = (count(first, k), count(second, k));
            if c1 > c2 {
                println!(
                    "FIRST TOUCH ({} more in call 1 than in call 2): {k}",
                    c1 - c2
                );
                let (_, log, _) = &report[0];
                if let Some((_, bt)) = log.iter().find(|(_, bt)| frames(bt, 3).join(" <- ") == *k) {
                    for f in frames(bt, 12) {
                        println!("      {f}");
                    }
                }
            }
        }
        if !seen.iter().any(|k| count(first, k) > count(second, k)) {
            println!("FIRST TOUCH: none (call 1 allocates no site that call 2 does not)");
        }
    }
    drop(std::mem::ManuallyDrop::into_inner(vm.0));
}

/// The first `max` frames of the backtrace that are in this repository, innermost first, as
/// `symbol file:line`.
fn frames(bt: &Backtrace, max: usize) -> Vec<String> {
    let text = bt.to_string();
    let mut symbol = String::new();
    let mut out = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if let Some((_, sym)) = t
            .split_once(": ")
            .filter(|(n, _)| n.chars().all(|c| c.is_ascii_digit()))
        {
            symbol = sym.to_string();
        } else if let Some(at) = t.strip_prefix("at ")
            && let Some(i) = at.find("crates/")
            && !at.contains("rt_measure")
        {
            out.push(format!("{symbol} {}", &at[i..]));
            if out.len() == max {
                break;
            }
        }
    }
    out
}

/// With `RT_MARK` set, a line on stderr (no allocation) that tells where in the output of a
/// tracer (`valgrind --trace-malloc=yes`) a measured call starts.
fn mark(what: &str) {
    if std::env::var_os("RT_MARK").is_some() {
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "RT_MARK {what}");
    }
}

thread_local! {
    /// What the walk pool of `colibri-vm` is: a `const` thread-local with a destructor.
    static WITH_DTOR: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    /// What the other thread-locals of the engine are: `const`, no destructor.
    static PLAIN: Cell<u64> = const { Cell::new(0) };
}

/// The control of `tls`: on a fresh thread, the first touch of a `const` thread-local with a
/// destructor and of one without, each between two marks and counted by the Rust allocator.
/// Run under `valgrind --trace-malloc=yes` with `RT_MARK=1`, the libc-level allocations between
/// the marks show what the Rust allocator cannot: the registration of the destructor.
fn tls_control() {
    std::thread::spawn(|| {
        // The harness's own thread-locals first: `LOG` has a destructor too, and its
        // registration must not land between the marks of the first touch measured.
        FREES.with(|c| c.set(0));
        LOG.with(|l| l.borrow_mut().clear());
        for (name, touch) in [
            (
                "const Cell, no destructor",
                &(|| PLAIN.with(|c| c.set(1))) as &dyn Fn(),
            ),
            (
                "const RefCell<Vec>, destructor",
                &(|| WITH_DTOR.with(|v| v.borrow_mut().clear())),
            ),
        ] {
            mark(name);
            FREES.with(|c| c.set(0));
            LOG.with(|l| l.borrow_mut().clear());
            ARMED.with(|c| c.set(true));
            touch();
            ARMED.with(|c| c.set(false));
            let n = LOG.with(|l| l.borrow().len());
            println!("first touch of a {name}: {n} allocations seen by the Rust allocator");
        }
        mark("end");
    })
    .join()
    .expect("control thread");
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("tls-control") {
        return tls_control();
    }
    let arg = |i: usize| args.get(i).map(String::as_str);
    let usage = "usage: rt_measure mem|create|tls minimal|bq off|always [...]";
    let (Some(cmd), Some(prog), Some(mode)) = (arg(0), arg(1), arg(2)) else {
        panic!("{usage}");
    };
    let (p, mode) = (program(prog), mode_of(mode));
    match cmd {
        "mem" => mem(&p, mode, arg(3).and_then(|v| v.parse().ok()).unwrap_or(8)),
        "create" => create(
            &p,
            mode,
            arg(3) == Some("all"),
            arg(4).and_then(|v| v.parse().ok()).unwrap_or(21),
        ),
        "tls" => tls(&p, mode),
        _ => panic!("{usage}"),
    }
}
