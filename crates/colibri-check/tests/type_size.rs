//! The type of an expression has a size limit, so that checking source is bounded in time.

use colibri_syntax::{FileId, parse_file};

fn messages(src: &str) -> Vec<String> {
    let (ast, _) = parse_file(FileId(0), src);
    colibri_check::check(&ast)
        .diagnostics
        .into_iter()
        .map(|d| d.message)
        .collect()
}

fn too_large(messages: &[String]) -> bool {
    messages.iter().any(|m| m.contains("is too large"))
}

/// A chain of lets, each built from two uses of the one before.
fn chained_lets(lines: usize) -> String {
    let mut src = String::from("fn main() {\n    let t0 = (1, 2)\n");
    for i in 1..lines {
        src.push_str(&format!("    let t{i} = (t{}, t{})\n", i - 1, i - 1));
    }
    src.push_str("    print(\"done\")\n}\n");
    src
}

#[test]
fn an_oversized_type_from_a_chain_of_lets_is_refused() {
    assert!(too_large(&messages(&chained_lets(20))));
}

#[test]
fn an_oversized_type_from_nested_calls_is_refused() {
    let depth = 20;
    let src = format!(
        "fn dup[T](x: T) -> (T, T) {{\n    return (x, x)\n}}\n\nfn main() {{\n    let v = {}1{}\n}}\n",
        "dup(".repeat(depth),
        ")".repeat(depth)
    );
    assert!(too_large(&messages(&src)));
}

#[test]
fn an_oversized_inferred_type_is_refused() {
    let mut src = String::from("fn main() {\n    let mut a0 = []\n");
    for i in 1..20 {
        src.push_str(&format!(
            "    let mut a{i} = []\n    a{i}.push((a{}[0], a{}[0]))\n",
            i - 1,
            i - 1
        ));
    }
    src.push_str("    a0.push(1)\n}\n");
    assert!(too_large(&messages(&src)));
}

#[test]
fn an_oversized_type_alias_is_refused() {
    // Each alias doubles the one before it, and the last, which nothing uses, is too large.
    let mut src = String::from("type A0 = int\n");
    for i in 1..13 {
        src.push_str(&format!("type A{i} = (A{}, A{})\n", i - 1, i - 1));
    }
    src.push_str("\nfn main() {\n    print(\"done\")\n}\n");
    assert!(too_large(&messages(&src)));
    // One generic alias, nested in the type of a field.
    let src = format!(
        "type D[T] = (T, T)\n\nstruct S {{\n    x: {}int{}\n}}\n\nfn main() {{\n    print(\"done\")\n}}\n",
        "D[".repeat(14),
        "]".repeat(14)
    );
    assert!(too_large(&messages(&src)));
}

#[test]
fn a_type_that_grows_after_its_expressions_were_checked_is_refused() {
    // The lists are filled from the last to the first: when each `push` is checked, the
    // element type of the list it reads is still open, and only the later pushes make the
    // types of the earlier expressions large.
    let n = 14;
    let mut src = String::from("fn main() {\n");
    for i in 0..=n {
        src.push_str(&format!("    let mut a{i} = []\n"));
    }
    for i in (1..=n).rev() {
        src.push_str(&format!("    a{i}.push((a{}[0], a{}[0]))\n", i - 1, i - 1));
    }
    src.push_str("    a0.push(1)\n}\n");
    assert!(too_large(&messages(&src)));
}

#[test]
fn a_large_but_reasonable_type_is_accepted() {
    // A modest chain and a wide tuple of collections are within the limit.
    let m = messages(&chained_lets(8));
    assert!(!too_large(&m), "{m:?}");
    let wide = "fn main() {\n    let t = (1, \"a\", [1, 2], {1: \"x\"}, (2.5, true), [(1, 2)], some(3))\n    print(\"{t}\")\n}\n";
    let m = messages(wide);
    assert!(m.is_empty(), "{m:?}");
    // Aliases of modest types, and a type that settles late but stays small.
    let aliases = "type Pair[T] = (T, T)\ntype Quad = Pair[Pair[int]]\n\nfn f(q: Pair[Quad]) -> int => q.0.0.1\n\nfn main() {\n    let a = []\n    let b = []\n    b.push((a[0], a[0]))\n    a.push(1)\n    print(\"{f(((((1, 2), (3, 4))), ((5, 6), (7, 8))))} {b.len()}\")\n}\n";
    let m = messages(aliases);
    assert!(m.is_empty(), "{m:?}");
}
