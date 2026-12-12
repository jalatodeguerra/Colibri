//! One allocation test per row of the real-time design's allowed-forms table
//! (`tests/realtime/alloc_rows.toml`, design section 6.2), in the interpreter and as native code.
//!
//! The protocol is the one of the review harness: load the program, run `main`, call `row()`
//! three times to warm it up (the first calls fill caches and, natively, compile), then call it
//! once more under a counting allocator and count the allocations and frees of that call. A row
//! with the status `ok` must make none of either. A `pending` row allocates today because of a fix
//! that has not landed, and the test says so when it stops (change the status in the file); a
//! `refused` row is a form the design refuses because it allocates, which also shows that the
//! counter counts.
//!
//! The counter counts only on the thread that armed it, so the other trials running in parallel
//! do not disturb a number. The native pass runs only where the tier is built (it is a feature
//! of `colibri-lang`, on by default, and the build leaves it out on targets Cranelift does not
//! cover); on a target where it must be built, its absence is a failure.
//!
//! The harness does not use the `COLIBRI_TEST_NATIVE` hook: each pass names its mode, so a run
//! under that variable measures the same two passes.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::path::Path;

use colibri_runtime::{NATIVE_AVAILABLE, NativeMode, Vm};
use libtest_mimic::{Arguments, Failed, Trial};

struct Counting;

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
    static FREES: Cell<u64> = const { Cell::new(0) };
}

fn note_alloc() {
    if ARMED.with(Cell::get) {
        ALLOCS.with(|c| c.set(c.get() + 1));
    }
}

fn note_free() {
    if ARMED.with(Cell::get) {
        FREES.with(|c| c.set(c.get() + 1));
    }
}

// SAFETY: every method forwards to `System` unchanged, with the caller's arguments, so the
// contract of `GlobalAlloc` is the one `System` already keeps; the thread-local counters are
// `const`-initialised `Cell`s, which never allocate. A `realloc` counts as one allocation and one
// free: it may move the block.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        note_alloc();
        // SAFETY: the caller of this method upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { System.alloc(l) }
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        note_alloc();
        // SAFETY: the caller of this method upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { System.alloc_zeroed(l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        note_alloc();
        note_free();
        // SAFETY: the caller of this method upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { System.realloc(p, l, n) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        note_free();
        // SAFETY: the caller of this method upholds `GlobalAlloc`'s contract, and it is passed on.
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static A: Counting = Counting;

/// The allocations and frees `f` makes on this thread.
fn count(f: impl FnOnce()) -> (u64, u64) {
    ALLOCS.with(|c| c.set(0));
    FREES.with(|c| c.set(0));
    ARMED.with(|c| c.set(true));
    f();
    ARMED.with(|c| c.set(false));
    (ALLOCS.with(Cell::get), FREES.with(Cell::get))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Status {
    Ok,
    Pending,
    Refused,
}

#[derive(Clone)]
struct Row {
    id: String,
    status: Status,
    fix: String,
    /// The native pass is expected to decline the row (it runs in the interpreter).
    native_declined: bool,
    source: String,
}

const WARM_UPS: usize = 3;

/// Loads the rows of `tests/realtime/alloc_rows.toml`, each with the prelude in front of its code.
fn rows() -> Vec<Row> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/realtime/alloc_rows.toml");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let table: toml::Table = text
        .parse()
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let prelude = table["prelude"].as_str().expect("`prelude` is a string");
    let list = table["row"]
        .as_array()
        .expect("`row` is an array of tables");
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for entry in list {
        let field = |name: &str| entry.get(name).and_then(toml::Value::as_str);
        let id = field("id").expect("a row has an `id`").to_string();
        assert!(seen.insert(id.clone()), "row `{id}` appears twice");
        assert!(field("form").is_some(), "row `{id}` has no `form`");
        let status = match field("status") {
            Some("ok") => Status::Ok,
            Some("pending") => Status::Pending,
            Some("refused") => Status::Refused,
            other => panic!("row `{id}`: status {other:?} is not ok, pending or refused"),
        };
        let fix = field("fix").unwrap_or("").to_string();
        assert_eq!(
            status == Status::Pending,
            !fix.is_empty(),
            "row `{id}`: a pending row names its `fix`, and only a pending row does"
        );
        let native_declined = match field("native") {
            None => false,
            Some("declined") => true,
            other => panic!("row `{id}`: native {other:?} is not \"declined\""),
        };
        let code = field("source").unwrap_or_else(|| panic!("row `{id}` has no `source`"));
        out.push(Row {
            id,
            status,
            fix,
            native_declined,
            source: format!("{prelude}\n{code}"),
        });
    }
    out
}

struct Measured {
    allocs: u64,
    frees: u64,
}

/// The protocol: load, `main`, three warm-up calls, one counted call.
fn measure(row: &Row, mode: NativeMode) -> Result<Measured, String> {
    let mut vm = Vm::builder().native(mode).build();
    colibri_std::install(&mut vm).map_err(|e| format!("install: {e:?}"))?;
    vm.load_source("row.colibri", &row.source)
        .map_err(|e| e.render(false))?;
    vm.run_main().map_err(|e| e.render(false))?;
    let f = vm
        .get_fn::<(), ()>("row")
        .map_err(|e| format!("no `fn row()`: {e:?}"))?;
    for _ in 0..WARM_UPS {
        f.call(&mut vm, ()).map_err(|e| e.render(false))?;
    }
    let mut result = Ok(());
    let (allocs, frees) = count(|| result = f.call(&mut vm, ()));
    result.map_err(|e| e.render(false))?;
    // The mode must have been the one asked for, or a pass proves nothing about it.
    let stats = vm.native_stats();
    match mode {
        NativeMode::Always => {
            if stats.panicked != 0 {
                return Err(format!("the native compiler panicked ({stats:?})"));
            }
            let ran_native = stats.compiled > 0 && stats.entries > 0;
            if row.native_declined && ran_native {
                return Err(format!(
                    "native code runs row `{}` now ({stats:?}): remove its `native = \"declined\"` line in tests/realtime/alloc_rows.toml",
                    row.id
                ));
            }
            if !row.native_declined && !ran_native {
                return Err(format!(
                    "no native code ran row `{}` in the native pass ({stats:?}): the code was measured in the interpreter. \
                     Write the row so that the tier compiles it, or add `native = \"declined\"` to say it does not yet",
                    row.id
                ));
            }
        }
        _ => {
            if stats.compiled != 0 || stats.entries != 0 {
                return Err(format!(
                    "native code ran in the interpreter pass ({stats:?})"
                ));
            }
        }
    }
    Ok(Measured { allocs, frees })
}

fn judge(row: &Row, mode: NativeMode) -> Result<(), Failed> {
    let m = measure(row, mode)?;
    let (a, f) = (m.allocs, m.frees);
    // Written for the logs of a run that fails somewhere else: the numbers of every row.
    eprintln!(
        "{:?} {:?} {}: {a} allocations, {f} frees",
        row.status, mode, row.id
    );
    match row.status {
        Status::Ok if a == 0 && f == 0 => Ok(()),
        Status::Ok => Err(format!(
            "row `{}` allocated {a} times and freed {f} times in one call ({mode:?}); an `ok` row makes none",
            row.id
        )
        .into()),
        Status::Pending if a > 0 => Ok(()),
        Status::Pending => Err(format!(
            "row `{}` allocates nothing any more ({mode:?}): the fix `{}` has landed. \
             Change its status to \"ok\" in tests/realtime/alloc_rows.toml",
            row.id, row.fix
        )
        .into()),
        Status::Refused if a > 0 => Ok(()),
        Status::Refused => Err(format!(
            "row `{}` is a refused form but allocates nothing ({mode:?}): the counter is blind, or the \
             form stopped allocating (then it can move to the allowed rows, and the design table with it)",
            row.id
        )
        .into()),
    }
}

/// Where the native tier must be built, so that its pass cannot go quiet: Linux and Windows on
/// x86_64, Linux and macOS on aarch64 (`colibri-runtime/build.rs` leaves out the others).
fn native_must_be_built() -> bool {
    cfg!(feature = "native")
        && cfg!(target_pointer_width = "64")
        && (cfg!(all(
            target_arch = "x86_64",
            any(target_os = "linux", target_os = "windows")
        )) || cfg!(all(
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "macos")
        )))
}

fn main() {
    let rows = rows();
    let mut trials = Vec::new();
    for row in &rows {
        let r = row.clone();
        trials.push(Trial::test(format!("interpreter::{}", row.id), move || {
            judge(&r, NativeMode::Off)
        }));
        let r = row.clone();
        trials.push(Trial::test(format!("native::{}", row.id), move || {
            if !NATIVE_AVAILABLE {
                return Err("this build has no native tier".into());
            }
            judge(&r, NativeMode::Always)
        }));
    }
    // A target where the tier is not built has no native passes to run: they are dropped, not
    // skipped, and a target where it must be built keeps them (and they fail without the tier).
    if !NATIVE_AVAILABLE && !native_must_be_built() {
        trials.retain(|t| !t.name().starts_with("native::"));
    }
    let conclusion = libtest_mimic::run(&Arguments::from_args(), trials);
    conclusion.exit();
}
