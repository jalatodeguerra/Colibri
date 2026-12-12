//! The type of an expression has a size limit: a type is a tree, and a program of N lines can
//! make one of 2^N parts, so checking it would take forever. Loading source is bounded.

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

/// `let t1 = (t0, t0)` and so on: each line doubles the type of the one before.
fn doubling_lets(lines: usize) -> String {
    let mut src = String::from("fn main() {\n    let t0 = (1, 2)\n");
    for i in 1..lines {
        src.push_str(&format!("    let t{i} = (t{}, t{})\n", i - 1, i - 1));
    }
    src.push_str("    print(\"done\")\n}\n");
    src
}

#[test]
fn a_type_that_doubles_at_each_line_is_refused() {
    assert!(too_large(&messages(&doubling_lets(20))));
}

#[test]
fn a_type_that_doubles_in_a_nested_call_is_refused() {
    let depth = 20;
    let src = format!(
        "fn dup[T](x: T) -> (T, T) {{\n    return (x, x)\n}}\n\nfn main() {{\n    let v = {}1{}\n}}\n",
        "dup(".repeat(depth),
        ")".repeat(depth)
    );
    assert!(too_large(&messages(&src)));
}

#[test]
fn a_type_that_doubles_through_an_inferred_element_is_refused() {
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
fn a_large_but_reasonable_type_is_accepted() {
    // 2^8 leaves and a wide tuple of collections: well within the limit.
    let m = messages(&doubling_lets(8));
    assert!(!too_large(&m), "{m:?}");
    let wide = "fn main() {\n    let t = (1, \"a\", [1, 2], {1: \"x\"}, (2.5, true), [(1, 2)], some(3))\n    print(\"{t}\")\n}\n";
    let m = messages(wide);
    assert!(m.is_empty(), "{m:?}");
}
