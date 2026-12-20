//! The audit of `colibri test --realtime` (real-time design 6.4), in process: a `Vm` built the way
//! the command builds it, with host functions that are marked `@realtime` and lie about it, which
//! is the only way a function the checker admits can allocate (the checker refuses every form that
//! does). The test binary installs the counting allocator the `colibri` binary has.
//!
//! What it shows: a call that allocates or frees fails the test, naming the function and the line
//! of the call; the counter is armed around the call and not around the test (the same allocation
//! made by the test passes); a call that faults fails with its own panic; and a call that does
//! nothing is clean.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use colibri_lang as lang;
use colibri_lang::rtaudit::{Audit, Auditor};
use colibri_runtime::{self as colibri, SyncBuffer, Vm};

#[global_allocator]
static A: Audit<std::alloc::System> = Audit(std::alloc::System);

/// A function marked `@realtime` that allocates `n` blocks and frees them (a lie).
fn churn(n: i64) -> i64 {
    for _ in 0..n {
        let block: Vec<u8> = Vec::with_capacity(64);
        std::hint::black_box(&block);
    }
    n
}

thread_local! {
    static KEPT: std::cell::RefCell<Option<Vec<u8>>> = const { std::cell::RefCell::new(None) };
}

/// An ordinary host function: makes a block and keeps it.
fn stash(n: i64) -> i64 {
    KEPT.with(|k| *k.borrow_mut() = Some(Vec::with_capacity(64)));
    n
}

/// A function marked `@realtime` that frees what `stash` kept and allocates nothing (a lie: it
/// frees).
fn release(n: i64) -> i64 {
    KEPT.with(|k| drop(k.borrow_mut().take()));
    n
}

fn folder(name: &str, source: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "colibri-rt-audit-{}-{name}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("t.colibri");
    std::fs::write(&file, source).unwrap();
    file
}

/// What one test did: `None` if it passed, else the failure as the command prints it.
fn run(name: &str, source: &str) -> Vec<(String, Option<String>)> {
    run_report(name, source).0
}

struct HostBox;
impl colibri::HostType for HostBox {
    const NAME: &'static str = "HostBox";
    fn describe(d: &mut colibri::TypeBuilder<'_, Self>) {
        d.method("read", [], |_: &HostBox| 1i64).realtime();
    }
}

/// [`run`] with the lines the command ends with (`Auditor::report`).
fn run_report(name: &str, source: &str) -> (Vec<(String, Option<String>)>, Vec<String>) {
    assert!(lang::rtaudit::installed(), "the test binary counts");
    let file = folder(name, source);
    let options = lang::testcmd::Options {
        path: file.clone(),
        filter: None,
        budget: lang::testcmd::DEFAULT_BUDGET,
        nocapture: false,
        leaks: None,
        deps: lang::depscmd::DepFlags::default(),
        profile: None,
        profile_rc: false,
    };
    let captured = SyncBuffer::new();
    let audit = Auditor::new();
    let mut vm: Vm = lang::testcmd::build_test_vm_with(&options, &captured, Some(audit.clone()));
    vm.register_type::<HostBox>().unwrap();
    vm.register_fn("make_box", || HostBox).unwrap().realtime();
    vm.register_fn("churn", churn).unwrap().realtime();
    vm.register_fn("stash", stash).unwrap();
    vm.register_fn("release", release).unwrap().realtime();
    vm.register_fn_named(
        "set_level",
        ["a", "v"],
        |a: colibri::Atomic<f64>, v: f64| a.store(v),
    )
    .unwrap()
    .realtime();
    vm.load_tests(&file)
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
    audit.attach(vm.program_shared().expect("a program"), vm.sources_shared());
    let tests: Vec<colibri::TestInfo> = vm.tests();
    let results = tests
        .iter()
        .map(|t| {
            let result = vm.run_test(t.id);
            (t.name.clone(), result.err().map(|e| e.render(false)))
        })
        .collect();
    (results, audit.report())
}

const SRC: &str = "
@realtime
fn tick(n: int) -> int => churn(n) + 1

@realtime
fn drop_it(n: int) -> int => release(n)

@realtime
fn quiet(n: int) -> int => n * 2

@realtime
fn inverse(n: int) -> int => 100 / n

test \"quiet call\" {
    assert_eq(quiet(21), 42)
}

test \"churning call\" {
    assert_eq(tick(3), 4)
}

test \"a call that makes none\" {
    assert_eq(tick(0), 1)
}

test \"the test may allocate around the call\" {
    let xs = [1, 2, 3]
    let s = \"a\" + \"b\"
    assert_eq(quiet(xs[0]) + s.len(), 4)
}

test \"a free without an allocation\" {
    assert_eq(stash(1), 1)
    assert_eq(drop_it(1), 1)
}

test \"the host function directly is not a realtime call\" {
    assert_eq(churn(2), 2)
}

test \"a fault is its own failure\" {
    let zero = 0
    assert_eq(inverse(zero), 0)
}
";

fn find<'a>(results: &'a [(String, Option<String>)], name: &str) -> &'a Option<String> {
    &results
        .iter()
        .find(|(n, _)| n == name)
        .unwrap_or_else(|| panic!("no test {name}"))
        .1
}

#[test]
fn a_call_that_makes_no_allocation_passes() {
    let r = run("quiet", SRC);
    assert_eq!(find(&r, "quiet call"), &None);
    assert_eq!(find(&r, "a call that makes none"), &None);
}

#[test]
fn an_allocating_call_fails_and_names_the_function_the_counts_and_the_line_of_the_call() {
    let r = run("churn", SRC);
    let text = find(&r, "churning call").as_deref().expect("it fails");
    assert!(text.contains("realtime audit: `tick`"), "{text}");
    assert!(
        text.contains("allocated 3 times and freed 3 times"),
        "{text}"
    );
    // The call site: the line of `tick(3)` in the test, not the line of the function.
    let line = SRC.lines().position(|l| l.contains("tick(3)")).unwrap() + 1;
    assert!(text.contains(&format!("t.colibri:{line}:")), "{text}");
}

#[test]
fn a_free_alone_fails_the_call_that_makes_it() {
    let r = run("free", SRC);
    let text = find(&r, "a free without an allocation")
        .as_deref()
        .expect("the call frees what the test stashed");
    assert!(text.contains("`drop_it`"), "{text}");
    assert!(
        text.contains("allocated 0 times and freed 1 time"),
        "{text}"
    );
}

#[test]
fn the_counter_is_armed_around_the_call_and_not_around_the_test() {
    let r = run("around", SRC);
    assert_eq!(find(&r, "the test may allocate around the call"), &None);
    // A host function the test calls itself is not a call into `@realtime` code.
    assert_eq!(
        find(&r, "the host function directly is not a realtime call"),
        &None
    );
}

#[test]
fn a_fault_fails_with_its_own_message_and_not_an_audit() {
    let r = run("fault", SRC);
    let text = find(&r, "a fault is its own failure")
        .as_deref()
        .expect("it fails");
    assert!(text.contains("division by zero"), "{text}");
    assert!(!text.contains("realtime audit"), "{text}");
}

#[test]
fn a_binary_without_the_counting_allocator_is_refused() {
    // This binary has it, so the probe says so; `rtaudit`'s own unit test covers the other side
    // (a binary that does not install it).
    assert!(lang::rtaudit::installed());
}

const COMPARED: &str = "
@realtime
fn scale(b: Buffer[float], k: float) -> float {
    let mut s = 0.0
    for i in 0..b.len() {
        b[i] = b[i] * k
        s += b[i]
    }
    return s
}

@realtime
fn add(a: int, b: int) -> int => a + b

class Gain { k: float }

@realtime
fn through(g: Gain, x: float) -> float => g.k * x

test \"a buffer call\" {
    let b = Buffer[float](4)
    for i in 0..4 { b[i] = 1.0 }
    assert_eq(scale(b, 2.0), 8.0)
    assert_eq(b[3], 2.0)
}

test \"a scalar call, twice\" {
    assert_eq(add(1, 2), 3)
    assert_eq(add(3, 4), 7)
}

test \"an object argument\" {
    assert_eq(through(Gain { k: 2.0 }, 4.0), 8.0)
}
";

#[cfg(feature = "aot")]
#[test]
fn calls_are_run_compiled_and_compared_and_what_cannot_be_is_reported_not_failed() {
    let (r, report) = run_report("compared", COMPARED);
    for (name, failure) in &r {
        assert_eq!(failure, &None, "{name}");
    }
    let said = report.join("\n");
    assert!(
        said.contains("`scale` compared with compiled code (1 call)"),
        "{said}"
    );
    assert!(
        said.contains("`add` compared with compiled code (2 calls)"),
        "{said}"
    );
    assert!(said.contains("`through` interpreter only: "), "{said}");
}

#[cfg(not(feature = "aot"))]
#[test]
fn without_the_compiler_the_calls_are_counted_and_the_report_says_so() {
    let (r, report) = run_report("nocompare", COMPARED);
    for (name, failure) in &r {
        assert_eq!(failure, &None, "{name}");
    }
    let said = report.join("\n");
    assert!(
        said.contains("`scale` audited for allocations (no compiled comparison)"),
        "{said}"
    );
}

const REFUSED: &str = "
@realtime
fn bad(b: HostBox) -> int {
    return b.read()
}

test \"a call the compiler cannot lower\" {
    let b = make_box()
    assert_eq(bad(b), 1)
}
";

#[cfg(feature = "aot")]
#[test]
fn a_function_the_compiler_refuses_fails_the_test_in_the_words_of_build_rt() {
    let r = run("refused", REFUSED);
    let text = find(&r, "a call the compiler cannot lower")
        .as_deref()
        .expect("the call fails the test");
    // The function, the line of the refused form, the pc, as `colibri build-rt` says it.
    assert!(
        text.contains("not compilable: bad: line 2: pc 0 (entry)"),
        "{text}"
    );
    assert!(text.contains("a `Value::Host` is never"), "{text}");
    // And the call site is in the test.
    let line = REFUSED
        .lines()
        .position(|l| l.contains("assert_eq(bad(b), 1)"))
        .unwrap()
        + 1;
    assert!(text.contains(&format!("t.colibri:{line}:")), "{text}");
}

#[cfg(not(feature = "aot"))]
#[test]
fn without_the_compiler_a_form_it_would_refuse_is_not_judged() {
    let r = run("refused", REFUSED);
    assert_eq!(find(&r, "a call the compiler cannot lower"), &None);
}

#[cfg(feature = "aot")]
#[test]
fn a_sync_handle_host_shim_passes_compiled_audit() {
    let src = "
@realtime
fn touch(a: Atomic[float]) {
    set_level(a, 1.0)
}

test \"sync handle host shim compiles\" {
    let a = Atomic[float](0.5)
    touch(a)
    assert_eq(a.load(), 1.0)
}
";
    let r = run("sync_shim", src);
    assert_eq!(find(&r, "sync handle host shim compiles"), &None);
}
