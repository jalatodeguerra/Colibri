//! Values that a host function receives as Rust values (`Vec<String>`, `Vec<Vec<String>>`, a
//! `BTreeMap`) and that a host reads back from a call are copies. A list that holds one large
//! string many times is small in the `Vm` and large as a copy, so the copy asks the memory limit
//! as it goes. This binary installs the counting allocator.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use colibri_runtime as colibri;

/// The most bytes this test binary may hold at once: a regression that copies without asking
/// aborts it ("memory allocation failed") instead of filling the machine.
const PROCESS_CAP: usize = 768 << 20;

static LIVE: AtomicUsize = AtomicUsize::new(0);

/// Counts `size` bytes in, or refuses them past [`PROCESS_CAP`]. A refused request never shows
/// in `LIVE`, not even for a moment, so it cannot make a small allocation of a test running
/// beside it fail (which aborts the whole binary).
fn take(size: usize) -> bool {
    LIVE.try_update(Ordering::Relaxed, Ordering::Relaxed, |live| {
        live.checked_add(size).filter(|&total| total <= PROCESS_CAP)
    })
    .is_ok()
}

/// `System`, refusing (null) past [`PROCESS_CAP`].
struct Capped;

// SAFETY: every method forwards to `System` with the caller's arguments; the accounting around
// it never touches the memory.
unsafe impl GlobalAlloc for Capped {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if !take(layout.size()) {
            return std::ptr::null_mut();
        }
        // SAFETY: `layout` is the caller's and meets `GlobalAlloc::alloc`'s contract (non-zero
        // size); it is passed on unchanged.
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if !take(layout.size()) {
            return std::ptr::null_mut();
        }
        // SAFETY: `layout` is the caller's and meets `GlobalAlloc::alloc_zeroed`'s contract (non-
        // zero size); it is passed on unchanged.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: `ptr` and `layout` are the caller's, which `GlobalAlloc::dealloc` requires to be
        // a live block of this allocator and its layout; this allocator only forwards, so `System`
        // allocated it.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if new_size > layout.size() {
            if !take(new_size - layout.size()) {
                return std::ptr::null_mut();
            }
        } else {
            LIVE.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
        }
        // SAFETY: `ptr`, `layout` and `new_size` are the caller's and meet `GlobalAlloc::realloc`'s
        // contract; the block came from `System` (this allocator only forwards), and the size is
        // not changed here.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOC: colibri::CountingAlloc<Capped> = colibri::CountingAlloc(Capped);

const MIB: u64 = 1 << 20;

/// A string of 1 MiB, `n` times in one list: 1 MiB in the `Vm`, `n` MiB as a copy.
const PROGRAM: &str = r#"
fn shared(n: int) -> List[str] {
    let s = "x".repeat(1048576)
    let mut xs: List[str] = []
    for i in 0..n {
        xs.push(s)
    }
    return xs
}

fn flat(n: int) -> int => total(shared(n))

fn nested(n: int) -> int {
    let row = shared(1)
    let mut rows: List[List[str]] = []
    for i in 0..n {
        rows.push(row)
    }
    return total_rows(rows)
}

fn keyed(n: int) -> int {
    let mut m: Map[int, List[str]] = {:}
    let row = shared(1)
    for i in 0..n {
        m[i] = row
    }
    return total_map(m)
}
"#;

fn vm(limit: Option<u64>) -> colibri::Vm {
    let mut b = colibri::Vm::builder().stdout(Box::new(std::io::sink()));
    if let Some(limit) = limit {
        b = b.memory_limit(limit);
    }
    let mut vm = b.build();
    vm.register_fn("total", |xs: Vec<String>| -> i64 {
        xs.iter().map(|s| s.len() as i64).sum()
    })
    .unwrap();
    vm.register_fn("total_rows", |rows: Vec<Vec<String>>| -> i64 {
        rows.iter().flatten().map(|s| s.len() as i64).sum()
    })
    .unwrap();
    vm.register_fn("total_map", |m: BTreeMap<i64, Vec<String>>| -> i64 {
        m.values().flatten().map(|s| s.len() as i64).sum()
    })
    .unwrap();
    vm.load_source("convert.colibri", PROGRAM).unwrap();
    vm
}

fn call(vm: &mut colibri::Vm, name: &str, n: i64) -> Result<i64, colibri::Error> {
    vm.get_fn::<(i64,), i64>(name).unwrap().call(vm, (n,))
}

fn is_limit(res: &Result<impl std::fmt::Debug, colibri::Error>) -> bool {
    matches!(res, Err(colibri::Error::MemoryLimit { limit, .. }) if *limit == 8 * MIB)
}

#[test]
fn arguments_that_repeat_a_large_value_stop_at_the_memory_limit() {
    let mut vm = vm(Some(8 * MIB));
    // 300 MiB as copies, under a limit of 8 MiB.
    for name in ["flat", "nested", "keyed"] {
        let res = call(&mut vm, name, 300);
        assert!(is_limit(&res), "{name}: {res:?}");
    }
    // Copies that fit are made as before, and the `Vm` is usable after the refusals.
    for name in ["flat", "nested", "keyed"] {
        assert_eq!(call(&mut vm, name, 2).unwrap(), 2 << 20, "{name}");
    }
    // With no limit, nothing is asked.
    let mut free = self::vm(None);
    assert_eq!(call(&mut free, "flat", 20).unwrap(), 20 << 20);
}

#[test]
fn a_result_that_repeats_a_large_value_stops_at_the_memory_limit() {
    let mut vm = vm(Some(8 * MIB));
    let shared = vm.get_fn::<(i64,), Vec<String>>("shared").unwrap();
    let res = shared.call(&mut vm, (300,));
    assert!(is_limit(&res), "{:?}", res.as_ref().map(Vec::len));
    assert_eq!(shared.call(&mut vm, (2,)).unwrap().len(), 2);
}
