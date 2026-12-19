//! A function with more variables than the bytecode VM can number, a list literal with more
//! elements, or a string with more parts, is an error at the function or the literal, not a failure when it first runs.

use colibri_syntax::{FileId, Severity, parse_file};

/// The errors of `src` with the byte range each one points at.
fn errors(src: &str) -> Vec<(String, std::ops::Range<usize>)> {
    let (ast, parse) = parse_file(FileId(0), src);
    assert!(parse.is_empty(), "{parse:?}");
    colibri_check::check(&ast)
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .map(|d| {
            (
                d.message.clone(),
                d.span.start as usize..d.span.end as usize,
            )
        })
        .collect()
}

fn lets(n: usize) -> String {
    (0..n).fold(String::new(), |s, i| s + &format!("    let a{i} = {i}\n"))
}

#[test]
fn a_function_with_too_many_variables_is_an_error_at_the_function() {
    let src = format!("fn main() {{\n{}    print(a0)\n}}\n", lets(60_001));
    let found = errors(&src);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0]
            .0
            .starts_with("this function has too many local variables (60001;"),
        "{found:?}"
    );
    // At the name of the function, not the whole of it.
    assert_eq!(found[0].1, 3..7);
}

#[test]
fn the_most_variables_a_function_may_have_are_allowed() {
    let src = format!("fn main() {{\n{}    print(a0)\n}}\n", lets(60_000));
    assert_eq!(errors(&src), []);
}

#[test]
fn a_closure_with_too_many_variables_is_an_error() {
    let src = format!(
        "fn main() {{\n    let f = fn() {{\n{}        print(a0)\n    }}\n    f()\n}}\n",
        lets(60_001)
    );
    let found = errors(&src);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0]
            .0
            .starts_with("this function has too many local variables")
    );
}

#[test]
fn a_list_literal_with_too_many_elements_is_an_error_at_the_literal() {
    let items = |n: usize| (0..n).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
    let src = format!(
        "fn main() {{\n    let x = [{}]\n    print(x.len())\n}}\n",
        items(60_001)
    );
    let found = errors(&src);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0]
            .0
            .starts_with("this list has too many elements (60001;"),
        "{found:?}"
    );
    let literal = src.find('[').unwrap();
    assert_eq!(found[0].1, literal..src.find(']').unwrap() + 1);
    let ok = format!(
        "fn main() {{\n    let x = [{}]\n    print(x.len())\n}}\n",
        items(60_000)
    );
    assert_eq!(errors(&ok), []);
}

#[test]
fn a_string_with_too_many_parts_is_an_error_at_the_string() {
    let string = |n: usize| (0..n).map(|_| "{1}").collect::<String>();
    let src = format!(
        "fn main() {{\n    let x = \"{}\"\n    print(x.len())\n}}\n",
        string(60_001)
    );
    let found = errors(&src);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0]
            .0
            .starts_with("this string has too many parts (60001;"),
        "{found:?}"
    );
    let ok = format!(
        "fn main() {{\n    let x = \"{}\"\n    print(x.len())\n}}\n",
        string(60_000)
    );
    assert_eq!(errors(&ok), []);
}
