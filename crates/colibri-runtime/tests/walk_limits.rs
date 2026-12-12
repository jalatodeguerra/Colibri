//! Printing, comparing and hashing a value that shares its parts: the work of one `"{t}"`, `==`,
//! `<` or `hash()` grows with the value as a tree, not with what the program built, so it is
//! charged to the instruction budget a node at a time, watches the cancel, and (for text) asks the
//! memory limit as the text grows. This binary installs the counting allocator.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use colibri_runtime as colibri;

/// The system allocator that remembers the largest request this thread made.
struct Biggest;

thread_local! {
    static BIGGEST: Cell<usize> = const { Cell::new(0) };
}

fn note(size: usize) {
    let _ = BIGGEST.try_with(|b| b.set(b.get().max(size)));
}

// SAFETY: every method forwards to `System` unchanged.
unsafe impl GlobalAlloc for Biggest {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        // SAFETY: the caller keeps `alloc`'s contract, which is passed on unchanged.
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        // SAFETY: the caller keeps `alloc_zeroed`'s contract, which is passed on unchanged.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from this allocator, so from `System`, with this `layout`.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note(new_size);
        // SAFETY: `ptr` came from `System` with `layout`; the caller keeps `realloc`'s contract.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOC: colibri::CountingAlloc<Biggest> = colibri::CountingAlloc(Biggest);

const MIB: u64 = 1 << 20;

/// Lists are shared: 16 references to one list are cheap, and each level multiplies by 16 the
/// elements a walk visits (3 levels of 16 over 1,000 elements: 4 million).
const SOURCE: &str = r#"
enum T {
    Leaf(List[int])
    Node(List[T])
}

enum P {
    Leaf(int)
    Pair(P, P)
}

fn pairs() -> P {
    let mut t = P.Leaf(1)
    for i in 0..24 {
        t = P.Pair(t, t)
    }
    return t
}

fn mk() -> T {
    let mut t = T.Leaf((0..1000).to_list())
    for i in 0..3 {
        let n = [t, t, t, t, t, t, t, t, t, t, t, t, t, t, t, t]
        t = T.Node(n)
    }
    return t
}

// Few nodes and much text: 16 x 16 x 8 references to a string of 200 KB.
fn bulk() -> int {
    let big = "x".repeat(200000)
    let leaf = [big, big, big, big, big, big, big, big]
    let mid = [leaf, leaf, leaf, leaf, leaf, leaf, leaf, leaf, leaf, leaf, leaf, leaf, leaf, leaf, leaf, leaf]
    let top = [mid, mid, mid, mid, mid, mid, mid, mid, mid, mid, mid, mid, mid, mid, mid, mid]
    let s = "{top}"
    return s.len()
}

fn text() -> int {
    let t = mk()
    let s = "{t}"
    return s.len()
}

fn printed() -> int {
    print(mk())
    return 1
}

fn equal() -> int {
    return if mk() == mk() { 1 } else { 0 }
}

// An enum that holds two references to one value doubles the work at each level.
fn ordered() -> int {
    let a = pairs()
    let b = pairs()
    return if a < b { 1 } else { 0 }
}

fn same() -> int {
    let a = pairs()
    let b = pairs()
    return if a == b { 1 } else { 0 }
}

// A hash visits at most a few thousand nodes, and each call is charged for them.
fn hashed() -> int {
    let a = pairs()
    let mut total = 0
    for i in 0..100 {
        total += a.hash() % 2
    }
    return total
}

// Keys are looked up with no engine to charge, so a lookup gives up after a million nodes (as it
// does for values nested too deeply) and the hash of a key stops after a few thousand.
fn lookup() -> int {
    let a = pairs()
    let b = pairs()
    let mut m: Map[P, int] = {:}
    m[a] = 1
    return if m.contains_key(b) { 1 } else { 0 }
}

fn hashes_agree() -> int {
    let a = pairs()
    let b = pairs()
    return if a.hash() == b.hash() { 1 } else { 0 }
}

// A copy of a value that shares its parts is made as a tree: 2 million enums here.
fn copied() -> int {
    let mut t = P.Leaf(1)
    for i in 0..20 {
        t = P.Pair(t, t)
    }
    let c = t.clone()
    return 1
}

// Sets and maps of large elements: equality looks each element up in the other, and each lookup
// compares 65,000 nodes (100 of them: 6.5 million).
fn sets_equal() -> int {
    let mut t = P.Leaf(1)
    for i in 0..15 {
        t = P.Pair(t, t)
    }
    let a = Set[P]()
    let b = Set[P]()
    let m: Map[P, int] = {:}
    let n: Map[P, int] = {:}
    for i in 0..100 {
        a.add(P.Pair(P.Leaf(i), t))
        b.add(P.Pair(P.Leaf(i), t))
        m[P.Pair(P.Leaf(i), t)] = i
        n[P.Pair(P.Leaf(i), t)] = i
    }
    return if a == b && m == n { 1 } else { 0 }
}

// Keys that agree on their first few thousand nodes hash alike: a lookup compares the key with
// each of them, and all those comparisons share one bound.
fn colliding_keys() -> int {
    let mut t = P.Leaf(1)
    for i in 0..18 {
        t = P.Pair(t, t)
    }
    let s = Set[P]()
    for i in 0..3 {
        s.add(P.Pair(t, P.Leaf(i)))
    }
    return s.len()
}

fn shared_pair(levels: int) -> P {
    let mut t = P.Leaf(1)
    for i in 0..levels {
        t = P.Pair(t, t)
    }
    return t
}

// A run of lookups of one large key, with no hooks to charge them: each compares every node of
// the key (8,000 of them here).
fn many_lookups() -> int {
    let mut m: Map[P, int] = {:}
    m[shared_pair(12)] = 1
    let key = shared_pair(12)
    let mut n = 0
    for i in 0..1000 {
        if m.contains_key(key) {
            n += 1
        }
    }
    return n
}

// The same, for as long as it takes to be stopped (260,000 nodes a lookup).
fn endless_lookups() -> int {
    let mut m: Map[P, int] = {:}
    m[shared_pair(17)] = 1
    let key = shared_pair(17)
    walk_begins()
    let mut n = 0
    for i in 0..10000000 {
        if m.contains_key(key) {
            n += 1
        }
    }
    return n
}

// Four levels over 3,000 elements: 200 million elements to compare, half a minute of work if
// nothing stopped it.
fn deep_equal() -> int {
    let mut a = T.Leaf((0..3000).to_list())
    let mut b = T.Leaf((0..3000).to_list())
    for i in 0..4 {
        a = T.Node([a, a, a, a, a, a, a, a, a, a, a, a, a, a, a, a])
        b = T.Node([b, b, b, b, b, b, b, b, b, b, b, b, b, b, b, b])
    }
    walk_begins()
    return if a == b { 1 } else { 0 }
}

// Four levels: 512 MiB of text if nothing stopped it.
fn deep_text() -> int {
    let mut a = T.Leaf((0..1000).to_list())
    for i in 0..4 {
        a = T.Node([a, a, a, a, a, a, a, a, a, a, a, a, a, a, a, a])
    }
    walk_begins()
    let s = "{a}"
    return s.len()
}
"#;

fn vm(mode: colibri::NativeMode, budget: Option<u64>, limit: Option<u64>) -> colibri::Vm {
    let mut builder = colibri::Vm::builder()
        .stdout(Box::new(std::io::sink()))
        .native(mode);
    if let Some(budget) = budget {
        builder = builder.instruction_budget(budget);
    }
    if let Some(limit) = limit {
        builder = builder.memory_limit(limit);
    }
    let mut vm = builder.build();
    vm.register_fn("walk_begins", || -> i64 {
        WALK_BEGINS.with(|flag| flag.store(true, std::sync::atomic::Ordering::SeqCst));
        0
    })
    .unwrap();
    vm.load_source("walk.colibri", SOURCE).unwrap();
    vm
}

fn call(vm: &mut colibri::Vm, name: &str) -> Result<i64, colibri::Error> {
    vm.get_fn::<(), i64>(name).unwrap().call(vm, ())
}

thread_local! {
    /// Set by the program just before the walk that the test cancels. One for each test thread
    /// (the program runs on the thread that calls it), so that tests that run at once do not
    /// see each other's walks begin.
    static WALK_BEGINS: std::sync::Arc<std::sync::atomic::AtomicBool> =
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
}

/// Far longer than a cancelled walk may take.
const PROMPT: std::time::Duration = std::time::Duration::from_secs(5);

const MODES: [colibri::NativeMode; 2] = [colibri::NativeMode::Off, colibri::NativeMode::Always];

#[test]
fn showing_a_shared_value_is_charged_to_the_budget() {
    for mode in MODES {
        for name in ["text", "printed"] {
            let mut vm = vm(mode, Some(200_000), None);
            let res = call(&mut vm, name);
            assert!(
                matches!(res, Err(colibri::Error::BudgetExhausted { .. })),
                "{name} {mode:?}: {res:?}"
            );
        }
    }
}

#[test]
fn comparing_a_shared_value_is_charged_to_the_budget() {
    for mode in MODES {
        for name in ["equal", "same", "ordered", "hashed", "sets_equal"] {
            let mut vm = vm(mode, Some(200_000), None);
            let res = call(&mut vm, name);
            assert!(
                matches!(res, Err(colibri::Error::BudgetExhausted { .. })),
                "{name} {mode:?}: {res:?}"
            );
        }
    }
}

/// Cancels the run of `vm` once the program says the walk begins (a cancel with nothing running
/// does nothing, so it asks again until it takes).
fn cancel_the_walk(vm: &mut colibri::Vm, name: &str) -> (Result<i64, colibri::Error>, usize) {
    let begins = WALK_BEGINS.with(std::sync::Arc::clone);
    begins.store(false, std::sync::atomic::Ordering::SeqCst);
    let seen = std::sync::Arc::clone(&begins);
    let handle = vm.cancel_handle();
    let watchdog = std::thread::spawn(move || {
        let start = std::time::Instant::now();
        while !seen.load(std::sync::atomic::Ordering::SeqCst) && start.elapsed() < PROMPT {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        while !handle.cancel() && start.elapsed() < 2 * PROMPT {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    });
    BIGGEST.with(|b| b.set(0));
    let start = std::time::Instant::now();
    let res = call(vm, name);
    let took = start.elapsed();
    assert!(
        took < PROMPT,
        "{name}: the cancel was ignored for {took:?}: {res:?}"
    );
    watchdog.join().unwrap();
    // The cancel came while the walk ran, not while the value was built.
    assert!(
        begins.load(std::sync::atomic::Ordering::SeqCst),
        "{name}: the walk did not begin: {res:?}"
    );
    (res, BIGGEST.with(Cell::get))
}

#[test]
fn comparing_a_shared_value_sees_a_cancel() {
    for mode in MODES {
        let mut vm = vm(mode, None, None);
        let (res, _) = cancel_the_walk(&mut vm, "deep_equal");
        assert!(
            matches!(res, Err(colibri::Error::Cancelled { .. })),
            "{mode:?}: {res:?}"
        );
    }
}

#[test]
fn showing_a_shared_value_sees_a_cancel() {
    for mode in MODES {
        let mut vm = vm(mode, None, None);
        let (res, biggest) = cancel_the_walk(&mut vm, "deep_text");
        assert!(
            matches!(res, Err(colibri::Error::Cancelled { .. })),
            "{mode:?}: {res:?}"
        );
        assert!(
            biggest < 64 * MIB as usize,
            "{mode:?}: it allocated {biggest} bytes"
        );
    }
}

#[test]
fn showing_a_shared_value_asks_the_memory_limit_as_the_text_grows() {
    for mode in MODES {
        for name in ["text", "printed", "bulk"] {
            let mut vm = vm(mode, None, Some(MIB));
            BIGGEST.with(|b| b.set(0));
            let res = call(&mut vm, name);
            let biggest = BIGGEST.with(Cell::get);
            assert!(
                matches!(res, Err(colibri::Error::MemoryLimit { .. })),
                "{name} {mode:?}: {res:?}"
            );
            // The text is 16 MiB (`bulk`: 400 MiB); it is stopped long before.
            assert!(
                biggest < 4 * MIB as usize,
                "{name} {mode:?}: it allocated {biggest} bytes"
            );
        }
    }
}

#[test]
fn copying_a_shared_value_is_charged_and_asks_the_memory_limit() {
    for mode in MODES {
        let mut charged = vm(mode, Some(200_000), None);
        let res = call(&mut charged, "copied");
        assert!(
            matches!(res, Err(colibri::Error::BudgetExhausted { .. })),
            "{mode:?}: {res:?}"
        );
        let mut limited = vm(mode, None, Some(MIB));
        let res = call(&mut limited, "copied");
        assert!(
            matches!(res, Err(colibri::Error::MemoryLimit { .. })),
            "{mode:?}: {res:?}"
        );
    }
}

#[test]
fn looking_up_a_large_key_is_charged_to_the_budget() {
    for mode in MODES {
        let mut charged = vm(mode, Some(100_000), None);
        let res = call(&mut charged, "many_lookups");
        assert!(
            matches!(res, Err(colibri::Error::BudgetExhausted { .. })),
            "{mode:?}: {res:?}"
        );
        // Within a budget that covers the nodes, the same lookups all succeed.
        let mut covered = vm(mode, Some(100_000_000), None);
        assert_eq!(
            call(&mut covered, "many_lookups").unwrap(),
            1000,
            "{mode:?}"
        );
    }
}

#[test]
fn a_run_of_lookups_of_a_large_key_sees_a_cancel() {
    for mode in MODES {
        let mut vm = vm(mode, None, None);
        let (res, _) = cancel_the_walk(&mut vm, "endless_lookups");
        assert!(
            matches!(res, Err(colibri::Error::Cancelled { .. })),
            "{mode:?}: {res:?}"
        );
    }
}

#[test]
fn keys_that_hash_alike_share_the_bound_of_one_lookup() {
    for mode in MODES {
        let mut vm = vm(mode, None, None);
        let res = call(&mut vm, "colliding_keys");
        assert!(
            matches!(&res, Err(colibri::Error::Panic { message, .. })
                if message.contains("too deeply to compare")),
            "{mode:?}: {res:?}"
        );
    }
}

#[test]
fn looking_up_a_shared_key_gives_up_instead_of_walking_the_whole_tree() {
    for mode in MODES {
        let mut vm = vm(mode, None, None);
        let res = call(&mut vm, "lookup");
        assert!(
            matches!(&res, Err(colibri::Error::Panic { message, .. })
                if message.contains("too deeply to compare")),
            "{mode:?}: {res:?}"
        );
    }
}

#[test]
fn a_value_within_the_limits_shows_and_compares_as_before() {
    let mut big = vm(colibri::NativeMode::Off, Some(100_000_000), None);
    assert_eq!(call(&mut big, "sets_equal").unwrap(), 1);
    let mut vm = vm(colibri::NativeMode::Off, Some(10_000_000), Some(64 * MIB));
    assert_eq!(call(&mut vm, "hashes_agree").unwrap(), 1);
    let small = r#"
fn main() {
    let a = [1, 2, 3]
    let t = (a, a, (a, a))
    print("{t}")
    print(t == t)
    let u = (1, "x", (2, 3))
    print("{u}")
    print(u == u)
    print(u < u)
}
"#;
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(out.clone()))
        .instruction_budget(1_000)
        .build();
    vm.load_source("small.colibri", small).unwrap();
    vm.run_main().unwrap();
    assert_eq!(
        out.contents(),
        "([1, 2, 3], [1, 2, 3], ([1, 2, 3], [1, 2, 3]))\ntrue\n(1, \"x\", (2, 3))\ntrue\nfalse\n"
    );
}
