//! Encoders and comparisons of values that share their parts: the work of one `json.encode`,
//! `toml.encode`, `json.Value` `==` or `hash()` grows with the value as a tree, not with what
//! the program built, so it is charged to the instruction budget and watches the cancel even
//! when no memory limit is set.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use colibri_runtime as colibri;

// For the memory limit of the test of a file without an end.
#[global_allocator]
static ALLOC: colibri::CountingAlloc<std::alloc::System> =
    colibri::CountingAlloc(std::alloc::System);

/// Far longer than a cancelled run may take.
const PROMPT: Duration = Duration::from_secs(5);

/// Lists that share their parts: small in memory, and many nodes as a tree.
fn shared_lists() -> String {
    let mut src = String::from("fn lists() -> List[List[List[List[List[List[List[int]]]]]]] {\n");
    src.push_str("    let t0 = [1, 2, 3]\n");
    for i in 1..7 {
        src.push_str(&format!(
            "    let t{i} = [{}]\n",
            vec![format!("t{}", i - 1); 16].join(", ")
        ));
    }
    src.push_str("    return t6\n}\n");
    src
}

fn source() -> String {
    let mut src = String::from("import json\nimport toml\n\n");
    src.push_str(&shared_lists());
    src.push_str(
        r#"
// A `json.Value` that shares its parts: it is small and has many nodes as a tree.
fn dag() -> json.Value {
    let mut v = json.Value.int(1)
    for i in 0..40 {
        v = json.Value.list([v, v])
    }
    return v
}

fn encode_lists() -> int {
    walk_begins()
    match json.encode(lists()) {
        ok(s) => return s.len()
        err(_) => return -1
    }
}

fn encode_table() -> int {
    let table: Map[str, List[List[List[List[List[List[List[int]]]]]]]] = {:}
    table["a"] = lists()
    walk_begins()
    match toml.encode(table) {
        ok(s) => return s.len()
        err(_) => return -1
    }
}

fn encode_value() -> int {
    let v = dag()
    walk_begins()
    match json.encode(v) {
        ok(s) => return s.len()
        err(_) => return -1
    }
}

fn value_to_json() -> int {
    let v = dag()
    walk_begins()
    match v.to_json() {
        ok(s) => return s.len()
        err(_) => return -1
    }
}

fn value_equal() -> int {
    let a = dag()
    let b = dag()
    walk_begins()
    return if a == b { 1 } else { 0 }
}

fn value_hash() -> int {
    let a = dag()
    walk_begins()
    return a.hash() % 2
}

// A few elements that write much text: one long string, many times.
fn encode_strings() -> int {
    let s = "x".repeat(1000000)
    let mut xs: List[str] = []
    for i in 0..2500 {
        xs.push(s)
    }
    match json.encode(xs) {
        ok(t) => return t.len()
        err(_) => return -1
    }
}

fn small() -> int {
    let v = json.Value.list([json.Value.int(1), json.Value.str("x")])
    let n = json.encode([[1, 2], [3]]).expect("encodes").len()
    return n + v.to_json().expect("encodes").len() + (if v == v { 1 } else { 0 })
}
"#,
    );
    src
}

const WALKS: [&str; 6] = [
    "encode_lists",
    "encode_table",
    "encode_value",
    "value_to_json",
    "value_equal",
    "value_hash",
];

fn vm(budget: Option<u64>, begins: Arc<AtomicBool>) -> colibri::Vm {
    let mut builder = colibri::Vm::builder().stdout(Box::new(std::io::sink()));
    if let Some(budget) = budget {
        builder = builder.instruction_budget(budget);
    }
    let mut vm = builder.build();
    colibri_std::install(&mut vm).expect("installs");
    // Set by the program just before the walk that the test cancels.
    vm.register_fn("walk_begins", move || -> i64 {
        begins.store(true, Ordering::SeqCst);
        0
    })
    .unwrap();
    if let Err(e) = vm.load_source("walk.colibri", &source()) {
        panic!("{}", e.render(false));
    }
    vm
}

fn call(vm: &mut colibri::Vm, name: &str) -> Result<i64, colibri::Error> {
    vm.get_fn::<(), i64>(name).unwrap().call(vm, ())
}

/// Runs `body` on a thread of its own and fails the test when it has not ended after `limit`:
/// a walk that nothing stops would otherwise hang the test (the thread is left behind).
fn within<R: Send + 'static>(limit: Duration, body: impl FnOnce() -> R + Send + 'static) -> R {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(body());
    });
    rx.recv_timeout(limit)
        .expect("the walk was not stopped by the budget or the cancel")
}

#[test]
fn encoding_and_comparing_shared_values_is_charged_to_the_budget() {
    for name in WALKS {
        let (res, took) = within(4 * PROMPT, move || {
            let mut vm = vm(Some(5_000_000), Arc::new(AtomicBool::new(false)));
            let start = Instant::now();
            let res = call(&mut vm, name);
            (res, start.elapsed())
        });
        assert!(
            matches!(res, Err(colibri::Error::BudgetExhausted { .. })),
            "{name}: {res:?}"
        );
        assert!(took < PROMPT, "{name}: took {took:?}");
    }
}

#[test]
fn encoding_and_comparing_shared_values_sees_a_cancel() {
    for name in WALKS {
        let begins = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&begins);
        let (res, took) = within(4 * PROMPT, move || {
            let mut vm = vm(None, Arc::clone(&flag));
            let handle = vm.cancel_handle();
            let watchdog = std::thread::spawn(move || {
                let start = Instant::now();
                while !flag.load(Ordering::SeqCst) && start.elapsed() < PROMPT {
                    std::thread::sleep(Duration::from_millis(1));
                }
                while !handle.cancel() && start.elapsed() < 2 * PROMPT {
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
            let start = Instant::now();
            let res = call(&mut vm, name);
            let took = start.elapsed();
            watchdog.join().unwrap();
            (res, took)
        });
        assert!(
            took < PROMPT,
            "{name}: the cancel was ignored for {took:?}: {res:?}"
        );
        assert!(
            begins.load(Ordering::SeqCst),
            "{name}: the walk did not begin"
        );
        assert!(
            matches!(res, Err(colibri::Error::Cancelled { .. })),
            "{name}: {res:?}"
        );
    }
}

#[test]
fn the_text_an_encoder_writes_is_charged_to_the_budget() {
    let res = within(4 * PROMPT, || {
        // The memory limit is far above what the budget lets the text take: it only stops an
        // encoding that the budget does not.
        let mut vm = colibri::Vm::builder()
            .stdout(Box::new(std::io::sink()))
            .instruction_budget(200_000)
            .memory_limit(256 << 20)
            .build();
        colibri_std::install(&mut vm).expect("installs");
        vm.register_fn("walk_begins", || -> i64 { 0 }).unwrap();
        vm.load_source("walk.colibri", &source()).unwrap();
        call(&mut vm, "encode_strings")
    });
    assert!(
        matches!(res, Err(colibri::Error::BudgetExhausted { .. })),
        "{res:?}"
    );
}

#[test]
fn small_values_encode_and_compare_as_before() {
    let mut vm = vm(Some(1_000_000), Arc::new(AtomicBool::new(false)));
    assert_eq!(call(&mut vm, "small").unwrap(), 11 + 7 + 1);
}

/// A file that gives bytes without end, read with only a budget: the bytes are charged to it as
/// they arrive.
#[cfg(unix)]
#[test]
fn reading_a_file_without_an_end_is_charged_to_the_budget() {
    let res = within(4 * PROMPT, || {
        // The memory limit is far above what the budget lets the read take: it only stops a
        // read that the budget does not.
        let mut vm = colibri::Vm::builder()
            .stdout(Box::new(std::io::sink()))
            .allow(colibri::Cap::Fs)
            .instruction_budget(100_000)
            .memory_limit(256 << 20)
            .build();
        colibri_std::install(&mut vm).expect("installs");
        vm.load_source(
            "zero.colibri",
            "import fs\n\nfn read_zero() -> int {\n    match fs.read_bytes(\"/dev/zero\") {\n        ok(b) => return b.len()\n        err(_) => return -1\n    }\n}\n",
        )
        .unwrap();
        call(&mut vm, "read_zero")
    });
    assert!(
        matches!(res, Err(colibri::Error::BudgetExhausted { .. })),
        "{res:?}"
    );
}
