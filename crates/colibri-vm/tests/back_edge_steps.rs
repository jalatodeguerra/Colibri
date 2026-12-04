//! The budget steps a loop charges are part of what programs can observe (the budget, and
//! where it runs out). These pin the exact step count and the place of the failure of loops
//! with different bodies, so a change in how back edges are charged (`Loop`, `ForRangeNext`)
//! cannot go unnoticed. The numbers were taken from the build before back edges were resolved
//! at compile time.

use colibri_vm::{Options, run_source_with};

fn steps(src: &str) -> u64 {
    let out = run_source_with(src, &Options::default());
    assert!(out.panic.is_none(), "{:?}", out.panic);
    out.steps
}

/// A panic with the budget cut short at every possible step: its line, or `-` when the run passes.
fn fingerprint(src: &str) -> String {
    let total = steps(src);
    let mut lines = Vec::new();
    for budget in 0..=total {
        let opts = Options {
            instruction_budget: Some(budget),
            ..Options::default()
        };
        let out = run_source_with(src, &opts);
        lines.push(match (out.panic, out.trace.first()) {
            (None, _) => "-".to_string(),
            (Some(msg), Some((f, line))) => {
                assert_eq!(msg, "the instruction budget is exhausted");
                format!("{f}:{line}")
            }
            (Some(_), None) => "?".to_string(),
        });
    }
    format!("steps {total}\n{}", lines.join(" "))
}

const CASES: &[(&str, &str)] = &[
    (
        "empty range body",
        "fn main() {\n    for i in 0..10 {\n    }\n}\n",
    ),
    (
        "one statement",
        "fn main() {\n    let mut s = 0\n    for i in 0..10 {\n        s += i\n    }\n    print(s)\n}\n",
    ),
    (
        "inclusive",
        "fn main() {\n    let mut s = 0\n    for i in 0..=10 {\n        s += i\n    }\n    print(s)\n}\n",
    ),
    (
        "nested",
        "fn main() {\n    let mut s = 0\n    for i in 0..5 {\n        for j in 0..4 {\n            s += j\n        }\n        s += i\n    }\n    print(s)\n}\n",
    ),
    (
        "continue",
        "fn main() {\n    let mut s = 0\n    for i in 0..10 {\n        if i % 2 == 0 {\n            continue\n        }\n        s += i\n    }\n    print(s)\n}\n",
    ),
    (
        "break",
        "fn main() {\n    let mut s = 0\n    for i in 0..10 {\n        if i == 7 {\n            break\n        }\n        s += i\n    }\n    print(s)\n}\n",
    ),
    (
        "while",
        "fn main() {\n    let mut i = 0\n    while i < 10 {\n        i += 1\n    }\n    print(i)\n}\n",
    ),
    (
        "while let",
        "fn main() {\n    let mut cur: int? = some(5)\n    let mut n = 0\n    while let some(x) = cur {\n        n += 1\n        cur = if x > 0 { some(x - 1) } else { none }\n    }\n    print(n)\n}\n",
    ),
    (
        "loop and break",
        "fn main() {\n    let mut i = 0\n    while true {\n        i += 1\n        if i == 6 {\n            break\n        }\n    }\n    print(i)\n}\n",
    ),
    (
        "range in a callee",
        "fn f(n: int) -> int {\n    let mut s = 0\n    for i in 0..n {\n        s += i\n    }\n    return s\n}\nfn main() {\n    print(f(3) + f(4))\n}\n",
    ),
    (
        "if and else if on both edges",
        "fn sign(n: int) -> int {\n    if n < 0 {\n        return 0 - 1\n    } else if n == 0 {\n        return 0\n    }\n    return 1\n}\nfn main() {\n    print(sign(0 - 5) + sign(0) + sign(7))\n}\n",
    ),
    (
        "recursion with a branch",
        "fn fib(n: int) -> int {\n    if n < 2 {\n        return n\n    }\n    return fib(n - 1) + fib(n - 2)\n}\nfn main() {\n    print(fib(6))\n}\n",
    ),
    (
        "branches in a while",
        "fn main() {\n    let mut i = 0\n    let mut a = 0\n    let mut b = 0\n    while i < 12 {\n        if i % 3 == 0 {\n            a += 1\n        } else {\n            b += 2\n        }\n        i += 1\n    }\n    print(a + b)\n}\n",
    ),
    ("long straight body", LONG),
];

// A body of 300 statements: the target `Step` of the loop is too big for a small field.
const LONG: &str = include_str!("back_edge_long.colibri");

/// Run with `BLESS=1` to write the expected file (only when the compiler of the loops is known to be right).
#[test]
fn loops_charge_the_steps_they_always_did_and_fail_where_they_always_did() {
    let mut got = String::new();
    for (name, src) in CASES {
        got.push_str(&format!("== {name}\n{}\n", fingerprint(src)));
    }
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/back_edge_steps.expected"
    );
    if std::env::var_os("BLESS").is_some() {
        std::fs::write(path, &got).unwrap();
    }
    let want = std::fs::read_to_string(path).expect("back_edge_steps.expected");
    assert_eq!(got, want.replace("\r\n", "\n"));
}
