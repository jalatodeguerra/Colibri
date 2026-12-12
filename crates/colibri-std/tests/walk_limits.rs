//! Encoders and comparisons of values that share their parts: the work of one `json.encode`,
//! `toml.encode`, `json.Value` `==` or `hash()` grows with the value as a tree, not with what
//! the program built, so it is charged to the instruction budget and watches the cancel even
//! when no memory limit is set.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use colibri_runtime as colibri;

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

thread_local! {
    /// Set by the program just before the walk that the test cancels (one for each test
    /// thread: the program runs on the thread that calls it).
    static BEGINS: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));
}

fn vm(budget: Option<u64>) -> colibri::Vm {
    let mut builder = colibri::Vm::builder().stdout(Box::new(std::io::sink()));
    if let Some(budget) = budget {
        builder = builder.instruction_budget(budget);
    }
    let mut vm = builder.build();
    colibri_std::install(&mut vm).expect("installs");
    vm.register_fn("walk_begins", || -> i64 {
        BEGINS.with(|flag| flag.store(true, Ordering::SeqCst));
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

#[test]
fn encoding_and_comparing_shared_values_is_charged_to_the_budget() {
    for name in WALKS {
        let mut vm = vm(Some(5_000_000));
        let start = Instant::now();
        let res = call(&mut vm, name);
        assert!(
            matches!(res, Err(colibri::Error::BudgetExhausted { .. })),
            "{name}: {res:?}"
        );
        assert!(
            start.elapsed() < PROMPT,
            "{name}: took {:?}",
            start.elapsed()
        );
    }
}

#[test]
fn encoding_and_comparing_shared_values_sees_a_cancel() {
    for name in WALKS {
        let mut vm = vm(None);
        let begins = BEGINS.with(Arc::clone);
        begins.store(false, Ordering::SeqCst);
        let seen = Arc::clone(&begins);
        let handle = vm.cancel_handle();
        let watchdog = std::thread::spawn(move || {
            let start = Instant::now();
            while !seen.load(Ordering::SeqCst) && start.elapsed() < PROMPT {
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
fn small_values_encode_and_compare_as_before() {
    let mut vm = vm(Some(1_000_000));
    assert_eq!(call(&mut vm, "small").unwrap(), 11 + 7 + 1);
}

/// A file that gives bytes without end, read with only a budget: the bytes are charged to it as
/// they arrive.
#[cfg(unix)]
#[test]
fn reading_a_file_without_an_end_is_charged_to_the_budget() {
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(std::io::sink()))
        .allow(colibri::Cap::Fs)
        .instruction_budget(100_000)
        .build();
    colibri_std::install(&mut vm).expect("installs");
    vm.load_source(
        "zero.colibri",
        "import fs\n\nfn read_zero() -> int {\n    match fs.read_bytes(\"/dev/zero\") {\n        ok(b) => return b.len()\n        err(_) => return -1\n    }\n}\n",
    )
    .unwrap();
    let res = call(&mut vm, "read_zero");
    assert!(
        matches!(res, Err(colibri::Error::BudgetExhausted { .. })),
        "{res:?}"
    );
}
