//! One allocation test per row of the real-time design's allowed-forms table
//! (`tests/realtime/alloc_rows.toml`, design section 6.2), in the interpreter and as native code.
//!
//! The protocol is the one of the review harness: load the program, run `main`, call `row()`
//! three times to warm it up (the first calls fill caches and, natively, compile), then call it
//! once more under a counting allocator and count the allocations and frees of that call. A row
//! with the status `ok` must make none of either. A `pending` row allocates today because of a fix
//! that has not landed, and the test says so when it stops (change the status in the file); a
//! `refused` row is a form the design refuses because it allocates, which also shows that both
//! counters count.
//!
//! The counter counts only on the thread that armed it, so the other trials running in parallel
//! do not disturb a number. The native pass runs only where the tier is built (it is a feature
//! of `colibri-lang`, on by default, and the build leaves it out on targets Cranelift does not
//! cover); on a target where it must be built, its absence is a failure.
//!
//! The harness does not use the `COLIBRI_TEST_NATIVE` hook: each pass names its mode, so a run
//! under that variable measures the same two passes. Under `COLIBRI_TEST_NATIVE_STRESS` (native
//! code leaves every n instructions) the counts are checked, and whether native code ran each
//! row's loop is not (see `exit_stress`).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::path::Path;

use colibri_runtime::realtime::{COMPILED_SINCE, Form, Kind, Since};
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
    /// The milestone whose compiler lowers the row's forms (the **Since** column of the design's
    /// table), or `None` (`"never"`) for a row that the `@realtime` pass refuses.
    since: Option<Since>,
    /// For a row the pass refuses: the kind of refusal the pass must report on it.
    refusal: Option<Kind>,
    /// The row's own code (what follows the prelude), and where it starts in `source`.
    code: String,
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
        let (since, refusal) = match (field("since"), field("refusal")) {
            (Some("never"), Some(kind)) => (
                None,
                Some(Kind::from_name(kind).unwrap_or_else(|| {
                    panic!("row `{id}`: `{kind}` is not a kind of refusal of the pass")
                })),
            ),
            (Some("never"), None) => {
                panic!(
                    "row `{id}`: a row the pass refuses (`since = \"never\"`) names its `refusal`"
                )
            }
            (Some(m), None) => (
                Some(Since::from_name(m).unwrap_or_else(|| {
                    panic!("row `{id}`: since {m:?} is not M1, M2, M3 or never")
                })),
                None,
            ),
            (Some(_), Some(_)) => panic!("row `{id}`: only a refused row names its `refusal`"),
            (None, _) => panic!("row `{id}` has no `since`"),
        };
        // A row that allocates is a form the design refuses (or has not made allocation-free
        // yet): the pass must refuse it, and a row the pass admits must not allocate.
        assert!(
            status == Status::Ok || since.is_none(),
            "row `{id}`: a row that allocates (`refused` or `pending`) cannot have a `since`"
        );
        let code = field("source").unwrap_or_else(|| panic!("row `{id}` has no `source`"));
        out.push(Row {
            id,
            status,
            fix,
            native_declined,
            since,
            refusal,
            code: code.to_string(),
            source: format!("{prelude}\n{code}"),
        });
    }
    out
}

struct Measured {
    allocs: u64,
    frees: u64,
    /// Native entries and exits during the counted call, and the functions declined so far.
    native: Option<(u64, u64, u64)>,
}

/// The most native entries (and exits) a counted call may make when native code runs the row's
/// loop: one for the row, and a few for calls the loop makes before or after it. Every row loops
/// 100 times, so a loop the interpreter runs is far from it: it makes no entry at all (the tier
/// declined the row's function, or retired the loop's entry after 64 exits in the warm-ups) or
/// one per iteration (a callee that was compiled on its own, entered from the interpreted loop).
const NATIVE_PER_CALL: u64 = 10;

/// Whether native code ran the row's loop in the counted call: nothing the program called was
/// declined, and the call entered native code a few times, not once per iteration.
fn ran_native(m: &Measured) -> bool {
    m.native.is_some_and(|(entries, exits, declined)| {
        declined == 0 && (1..=NATIVE_PER_CALL).contains(&entries) && exits <= NATIVE_PER_CALL
    })
}

/// Whether the test hook `COLIBRI_TEST_NATIVE_STRESS` (read with `native-test-env`) makes native
/// code leave every few instructions: then every row's native statistics show exits by the
/// thousand, and which code ran the loop cannot be told. The counts are still checked (an exit
/// must not allocate either).
fn exit_stress() -> bool {
    cfg!(feature = "native-test-env")
        && std::env::var("COLIBRI_TEST_NATIVE_STRESS")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .is_some_and(|n| n > 0)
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
    let before = vm.native_stats();
    let (allocs, frees) = count(|| result = f.call(&mut vm, ()));
    result.map_err(|e| e.render(false))?;
    let after = vm.native_stats();
    if after.panicked != 0 {
        return Err(format!("the native compiler panicked ({after:?})"));
    }
    // The mode must have been the one asked for, or a pass proves nothing about it.
    let native = match mode {
        NativeMode::Always => Some((
            after.entries - before.entries,
            after.exits - before.exits,
            after.declined,
        )),
        _ if after.compiled != 0 || after.entries != 0 => {
            return Err(format!(
                "native code ran in the interpreter pass ({after:?})"
            ));
        }
        _ => None,
    };
    let m = Measured {
        allocs,
        frees,
        native,
    };
    if mode == NativeMode::Always && !exit_stress() {
        let ran = ran_native(&m);
        if row.native_declined && ran {
            return Err(format!(
                "native code runs row `{}` now ({after:?}): remove its `native = \"declined\"` line in tests/realtime/alloc_rows.toml",
                row.id
            ));
        }
        if !row.native_declined && !ran {
            return Err(format!(
                "native code did not run the loop of row `{}` in the counted call ({:?} entries, exits \
                 and functions declined; {after:?}): it was measured in the interpreter. Write the \
                 row so that the tier compiles and keeps it, or add `native = \"declined\"` to say \
                 it does not yet",
                row.id, m.native
            ));
        }
    }
    Ok(m)
}

fn judge(row: &Row, mode: NativeMode) -> Result<(), Failed> {
    let m = measure(row, mode)?;
    let (a, f) = (m.allocs, m.frees);
    // Written for the logs of a run that fails somewhere else: the numbers of every row.
    eprintln!(
        "{:?} {:?} {}: {a} allocations, {f} frees{}",
        row.status,
        mode,
        row.id,
        match m.native {
            Some((e, x, d)) => format!(" (native entries {e}, exits {x}; declined so far {d})"),
            None => String::new(),
        }
    );
    match row.status {
        Status::Ok if a == 0 && f == 0 => Ok(()),
        Status::Ok => Err(format!(
            "row `{}` allocated {a} times and freed {f} times in one call ({mode:?}); an `ok` row makes none",
            row.id
        )
        .into()),
        Status::Pending if a > 0 || f > 0 => Ok(()),
        Status::Pending => Err(format!(
            "row `{}` allocates and frees nothing any more ({mode:?}): the fix `{}` has landed. \
             Change its status to \"ok\" in tests/realtime/alloc_rows.toml",
            row.id, row.fix
        )
        .into()),
        // Both counters must see something: these rows are their positive controls.
        Status::Refused if a > 0 && f > 0 => Ok(()),
        Status::Refused => Err(format!(
            "row `{}` is a refused form but made {a} allocations and {f} frees ({mode:?}): a counter \
             is blind, or the form stopped allocating (then it can move to the allowed rows, and \
             the design table with it)",
            row.id
        )
        .into()),
    }
}

/// The source of a row for the `@realtime` pass: every function of the prelude and of the row
/// (but `main`) is written `@realtime`, so that the row's calls find `@realtime` callees. Returns
/// the source and the offset where the row's own code starts.
fn realtime_source(row: &Row) -> (String, usize) {
    let mark = |text: &str| -> String {
        let mut out = String::new();
        for line in text.lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("fn ") && !trimmed.starts_with("fn main") {
                let indent = &line[..line.len() - trimmed.len()];
                out.push_str(indent);
                out.push_str("@realtime\n");
            }
            out.push_str(line);
            out.push('\n');
        }
        out
    };
    let prelude = row.source[..row.source.len() - row.code.len()].to_string();
    let head = mark(&prelude);
    let start = head.len();
    (format!("{head}{}", mark(&row.code)), start)
}

/// What the pass says about one row: the refusals and the forms of the row's own functions (the
/// prelude's helpers are marked too, so that calls to them are calls of `@realtime` functions,
/// but they are not the row's).
struct Verdict {
    kinds: Vec<(Kind, String)>,
    forms: Vec<Form>,
    required: Since,
}

fn realtime_verdict(row: &Row) -> Result<Verdict, String> {
    let (source, start) = realtime_source(row);
    let config = colibri_runtime::CheckConfig {
        interfaces: colibri_std::interfaces(),
        caps: colibri_runtime::CapSet::all(),
        sources: colibri_std::sources(),
        ..colibri_runtime::CheckConfig::default()
    };
    let report = colibri_runtime::check_source_with("row.colibri", &source, &config);
    let Some(rt) = &report.realtime else {
        return Err(format!(
            "the row did not reach the `@realtime` pass:\n{}",
            report.render(false)
        ));
    };
    let mut kinds = Vec::new();
    let mut forms = Vec::new();
    let mut required = Since::M1;
    for f in rt.fns.iter().filter(|f| f.span.start as usize >= start) {
        required = required.max(f.required_since());
        forms.extend(f.forms.iter().map(|u| u.form));
        for r in &f.refusals {
            kinds.push((r.kind, r.message.clone()));
        }
    }
    Ok(Verdict {
        kinds,
        forms,
        required,
    })
}

/// The `@realtime` pass and the row agree (design 6.2, 7.3):
///
/// * a row the design allows (`since` is a milestone) is admitted: the pass reports no refusal
///   but the module state its fixtures read (the processor is passed as an argument in real
///   code; the rows share `h`, `G` and `buf` instead), and the milestone it needs is the row's;
///   and it is refused as "not yet supported" exactly when its milestone is later than the one
///   the compiler has (`COMPILED_SINCE`);
/// * a row the design refuses (`since = "never"`, including every row that allocates) is refused,
///   with the kind of refusal the row names.
fn judge_realtime(row: &Row) -> Result<(), Failed> {
    let v = realtime_verdict(row)?;
    let shown: Vec<String> = v
        .kinds
        .iter()
        .map(|(k, m)| format!("  {}: {m}", k.name()))
        .collect();
    let has = |k: Kind| v.kinds.iter().any(|(kind, _)| *kind == k);
    // Written for the logs of a run that fails somewhere else.
    eprintln!(
        "pass {}: needs {}; forms {:?}; refused {:?}",
        row.id,
        v.required.name(),
        v.forms,
        v.kinds.iter().map(|(k, _)| k.name()).collect::<Vec<_>>()
    );
    match (row.since, row.refusal) {
        (Some(since), _) => {
            let other: Vec<&(Kind, String)> = v
                .kinds
                .iter()
                .filter(|(k, _)| !matches!(k, Kind::ModuleState | Kind::NotYet))
                .collect();
            if !other.is_empty() {
                return Err(format!(
                    "row `{}` is allowed (since {}) but the pass refuses it:\n{}",
                    row.id,
                    since.name(),
                    shown.join("\n")
                )
                .into());
            }
            if v.required != since {
                return Err(format!(
                    "row `{}` says `since = \"{}\"`, and the pass needs the compiler of {} for it ({:?})",
                    row.id,
                    since.name(),
                    v.required.name(),
                    v.forms
                )
                .into());
            }
            if has(Kind::NotYet) != (since > COMPILED_SINCE) {
                return Err(format!(
                    "row `{}` (since {}): the compiler of {} is{} said to be missing it:\n{}",
                    row.id,
                    since.name(),
                    COMPILED_SINCE.name(),
                    if has(Kind::NotYet) { "" } else { " not" },
                    shown.join("\n")
                )
                .into());
            }
            Ok(())
        }
        (None, Some(kind)) => {
            if has(kind) {
                Ok(())
            } else {
                Err(format!(
                    "row `{}` is refused by the design as `{}` ({:?}), and the pass does not refuse it for that:\n{}",
                    row.id,
                    kind.name(),
                    row.status,
                    if shown.is_empty() { "  (no refusal)".to_string() } else { shown.join("\n") }
                )
                .into())
            }
        }
        (None, None) => unreachable!("`rows` checks it"),
    }
}

/// Every form of the allow-list has a row that exercises it: a form with no row has no
/// allocation test, and the table of the design is the specification of the compiler.
fn every_form_has_a_row(rows: &[Row]) -> Result<(), Failed> {
    let mut seen: std::collections::HashSet<Form> = std::collections::HashSet::new();
    for row in rows.iter().filter(|r| r.since.is_some()) {
        seen.extend(realtime_verdict(row)?.forms);
    }
    let missing: Vec<&str> = Form::ALL
        .iter()
        .filter(|f| !seen.contains(f))
        .map(|f| f.name())
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "no allowed row of tests/realtime/alloc_rows.toml exercises: {}",
            missing.join(", ")
        )
        .into())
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
    for row in &rows {
        let r = row.clone();
        trials.push(Trial::test(format!("realtime::{}", row.id), move || {
            judge_realtime(&r)
        }));
    }
    let all = rows.clone();
    trials.push(Trial::test("realtime::every_form_has_a_row", move || {
        every_form_has_a_row(&all)
    }));
    // A target where the tier is not built has no native passes to run: they are dropped, not
    // skipped, and a target where it must be built keeps them (and they fail without the tier).
    if !NATIVE_AVAILABLE && !native_must_be_built() {
        trials.retain(|t| !t.name().starts_with("native::"));
    }
    let conclusion = libtest_mimic::run(&Arguments::from_args(), trials);
    conclusion.exit();
}
