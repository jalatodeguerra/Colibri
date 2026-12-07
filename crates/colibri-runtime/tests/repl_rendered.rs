//! `ReplError::rendered()` and `Display` are in the coordinates of the entry: the same place as
//! `span()`, the snippet is the entry's own text, the hints stay.

use colibri::ReplErrorKind as Kind;
use colibri_runtime as colibri;

fn repl() -> colibri::Repl {
    let vm = colibri::Vm::builder()
        .stdout(Box::new(colibri::SharedBuffer::new()))
        .build();
    colibri::Repl::new(vm).expect("session starts")
}

/// Every `<repl>:L:C` in `text`.
fn places(text: &str) -> Vec<(u32, u32)> {
    let mut found = Vec::new();
    for (at, _) in text.match_indices("<repl>:") {
        let rest = &text[at + "<repl>:".len()..];
        let mut nums = rest
            .split(|c: char| !c.is_ascii_digit())
            .take(2)
            .map(|n| n.parse::<u32>());
        if let (Some(Ok(l)), Some(Ok(c))) = (nums.next(), nums.next()) {
            found.push((l, c));
        }
    }
    found
}

/// The error points at `span` in its text, and shows the line of `entry` that it is on.
fn assert_in_entry(e: &colibri::ReplError, entry: &str, expect: (u32, u32)) {
    assert_eq!(e.span(), Some(expect), "{e}");
    let shown = places(e.rendered());
    assert!(!shown.is_empty(), "no place in {}", e.rendered());
    assert_eq!(shown[0], expect, "{}", e.rendered());
    let line = entry.lines().nth(expect.0 as usize - 1).unwrap();
    assert!(
        e.rendered().contains(&format!("{} │ {line}", expect.0)),
        "the snippet is not line {} of the entry:\n{}",
        expect.0,
        e.rendered()
    );
    assert_eq!(e.to_string(), e.rendered().trim_end());
}

/// A trace with the places of the entry, and none of the session's own names.
fn assert_trace_in_entry(e: &colibri::ReplError, expect: (u32, u32)) {
    assert_eq!(e.kind(), Kind::Runtime, "{e}");
    assert_eq!(e.span(), Some(expect), "{e}");
    assert_eq!(places(e.rendered())[0], expect, "{}", e.rendered());
    for internal in ["<init", "__entry", "__last", "<session>"] {
        assert!(
            !e.rendered().contains(internal),
            "`{internal}` in {}",
            e.rendered()
        );
    }
}

#[test]
fn a_type_error_is_rendered_where_span_says_with_its_hint() {
    let mut r = repl();
    r.eval("let a = 1").unwrap();
    let entry = "let y: int = \"no\"";
    let e = r.eval_full(entry).unwrap_err();
    assert_eq!(e.kind(), Kind::Check);
    assert_in_entry(&e, entry, (1, 14));
    assert!(e.rendered().contains("Help:"), "{}", e.rendered());
}

#[test]
fn blank_lines_before_the_entry_count() {
    let mut r = repl();
    let entry = "\n\nprint(zzz)";
    let e = r.eval_full(entry).unwrap_err();
    assert_in_entry(&e, entry, (3, 7));
}

#[test]
fn an_error_after_earlier_definitions_is_not_moved_by_them() {
    let mut r = repl();
    r.eval("struct P { x: int }").unwrap();
    r.eval("fn twice(n: int) -> int {\n  return n * 2\n}")
        .unwrap();
    r.eval("let base = 4").unwrap();
    let entry = "let doubled = twice(base)\nlet p = P { x: doubled }\nlet bad: str = p.x";
    let e = r.eval_full(entry).unwrap_err();
    assert_eq!(e.kind(), Kind::Check, "{e}");
    assert_in_entry(&e, entry, (3, 16));
    // A type error in a declaration of a multi-line entry.
    let entry = "fn good() -> int { return 1 }\n\nfn bad() -> int {\n  return \"s\"\n}";
    let e = r.eval_full(entry).unwrap_err();
    assert_in_entry(&e, entry, (4, 10));
}

#[test]
fn a_later_piece_of_an_entry_is_in_entry_lines() {
    let mut r = repl();
    r.eval("let first = 1").unwrap();
    let entry = "let a = 1\nprint(a)\nlet b: str = 5";
    let e = r.eval_full(entry).unwrap_err();
    assert_in_entry(&e, entry, (3, 14));
    // Columns count characters, not bytes.
    let entry = "let t = \"éé\"; let u: int = \"x\"";
    let e = r.eval_full(entry).unwrap_err();
    assert_in_entry(&e, entry, (1, 28));
}

#[test]
fn a_syntax_error_is_rendered_in_the_entry() {
    let mut r = repl();
    r.eval("let x = 1").unwrap();
    let entry = "let x = 1\n\nlet = 2";
    let e = r.eval_full(entry).unwrap_err();
    assert_eq!(e.kind(), Kind::Syntax);
    assert_in_entry(&e, entry, (3, 5));
}

#[test]
fn an_entry_with_closures_and_a_const_statement_keeps_its_places() {
    let mut r = repl();
    r.eval("let pad = 0").unwrap();
    // The closure moves the statements into a function and the `const` becomes a `let`.
    let entry = "const _ = 1\nprint((fn() => 2)())\nprint(1 + \"a\")";
    let e = r.eval_full(entry).unwrap_err();
    assert_eq!(e.kind(), Kind::Check, "{e}");
    assert_in_entry(&e, entry, (3, 7));
}

#[test]
fn a_const_statement_in_an_entry_with_closures_does_not_move_what_follows() {
    let mut r = repl();
    r.eval("@deprecated(\"old\")\nfn old() -> int => 1")
        .unwrap();
    // Run and warn from the function that keeps the closures alive, where `const` is a `let`.
    let entry = "const _ = 1\nprint((fn() => 2)())\nprint(old())";
    let out = r.eval_full(entry).unwrap();
    assert_eq!(places(&out.notes), [(3, 7)], "{}", out.notes);
    assert!(out.notes.contains("3 │ print(old())"), "{}", out.notes);
    // Inside the rewritten statement itself.
    let entry = "const _ = old()\nprint((fn() => 2)())";
    let out = r.eval_full(entry).unwrap();
    assert_eq!(places(&out.notes), [(1, 11)], "{}", out.notes);
    assert!(out.notes.contains("1 │ const _ = old()"), "{}", out.notes);
    let entry = "const _ = 1\nprint((fn() => 2)())\n  panic(\"x\")";
    let e = r.eval_full(entry).unwrap_err();
    assert_trace_in_entry(&e, (3, 3));
}

#[test]
fn a_panic_in_an_expression_entry_shows_the_entry_place() {
    let mut r = repl();
    r.eval("let pad = 1").unwrap();
    let e = r.eval_full("let xs: List[int] = []\nxs[4]").unwrap_err();
    assert_trace_in_entry(&e, (2, 1));
    assert!(
        e.rendered().starts_with("panic: index 4"),
        "{}",
        e.rendered()
    );
    let e = r.eval_full("\n\nlet n = [1][3]").unwrap_err();
    assert_trace_in_entry(&e, (3, 9));
}

#[test]
fn a_panic_in_a_statement_entry_and_in_a_function_of_the_entry() {
    let mut r = repl();
    r.eval("let pad = 1").unwrap();
    let e = r.eval_full("print(\"a\")\npanic(\"boom\")").unwrap_err();
    assert_trace_in_entry(&e, (2, 1));
    let entry =
        "fn inner() -> int {\n  panic(\"deep\")\n}\nfn outer() -> int { return inner() }\nouter()";
    let e = r.eval_full(entry).unwrap_err();
    assert_trace_in_entry(&e, (2, 3));
    let shown = places(e.rendered());
    assert_eq!(shown, [(2, 3), (4, 28), (5, 1)], "{}", e.rendered());
    assert!(
        e.rendered().contains("at inner (<repl>:2:3)"),
        "{}",
        e.rendered()
    );
}

#[test]
fn a_panic_in_a_closure_of_the_entry() {
    let mut r = repl();
    let entry = "let f = fn() { panic(\"boom\") }\nf()";
    let e = r.eval_full(entry).unwrap_err();
    assert_trace_in_entry(&e, (1, 16));
    assert_eq!(places(e.rendered()), [(1, 16), (2, 1)], "{}", e.rendered());
}

#[test]
fn a_panic_in_code_of_an_earlier_entry_does_not_claim_a_place_in_this_one() {
    let mut r = repl();
    r.eval("fn boom() -> int {\n  panic(\"early\")\n}").unwrap();
    let e = r.eval_full("\n\nlet v = boom()").unwrap_err();
    assert_eq!(e.kind(), Kind::Runtime);
    assert_eq!(e.span(), None, "{e}");
    let text = e.rendered();
    assert!(text.contains("at boom (<session>:"), "{text}");
    // The entry's own frame is in the entry.
    assert_eq!(places(text), [(3, 9)], "{text}");
    assert!(!text.contains("<init"), "{text}");
}

#[test]
fn a_warning_is_in_entry_lines_too() {
    let mut r = repl();
    r.eval("@deprecated(\"old\")\nfn old() -> int => 1")
        .unwrap();
    r.eval("let q = 1").unwrap();
    let out = r.eval_full("\nprint(\"x\")\nprint(old())").unwrap();
    assert!(out.notes.contains("deprecated"), "{}", out.notes);
    assert_eq!(places(&out.notes), [(3, 7)], "{}", out.notes);
    assert!(out.notes.contains("3 │ print(old())"), "{}", out.notes);
}

#[test]
fn load_and_type_of_render_in_their_own_text() {
    let mut r = repl();
    r.eval("let pad = 1").unwrap();
    let source = "fn fine() -> int { return 1 }\n\nfn g() -> int {\n  return \"s\"\n}";
    let e = r.load(source).unwrap_err();
    assert_in_entry(&e, source, (4, 10));
    let e = r.type_of("\n  1 + \"a\"").unwrap_err();
    assert_eq!(e.span().map(|s| s.0), Some(2), "{e}");
    assert_eq!(places(e.rendered())[0].0, 2, "{}", e.rendered());
}

#[test]
fn an_unfinished_entry_after_definitions_is_reported_where_it_stops() {
    let mut r = repl();
    r.eval("let pad = 1").unwrap();
    // In the session program the next declaration (`let pad`) follows the entry; the parser
    // must not run on into it.
    for (entry, at) in [
        ("print(1 +", (1, 10)),
        ("let r = 2\nr +", (2, 4)),
        ("if true { print(1) } else", (1, 26)),
        // As `colibri repl` sends it, with the line breaks of the lines typed.
        ("print(1 +\n\n", (1, 10)),
    ] {
        let e = r.eval_full(entry).unwrap_err();
        assert_eq!(e.kind(), Kind::Incomplete, "{e}");
        assert_in_entry(&e, entry, at);
        assert!(e.message().contains("end of file"), "{e}");
        assert!(!e.rendered().contains("<session>"), "{e}");
    }
    // A syntax error that is not at the end is unchanged.
    let entry = "let x = 1\nprint(x) )";
    let e = r.eval_full(entry).unwrap_err();
    assert_eq!(e.kind(), Kind::Syntax, "{e}");
    assert_in_entry(&e, entry, (2, 10));
    // `type_of` puts the expression in parentheses, which an unfinished one would meet.
    let e = r.type_of("1 +").unwrap_err();
    assert_eq!(e.kind(), Kind::Incomplete, "{e}");
    assert_in_entry(&e, "1 +", (1, 4));
    assert!(e.message().contains("end of file"), "{e}");
}

#[test]
fn a_function_whose_name_contains_the_session_word_keeps_its_name() {
    let mut r = repl();
    let entry = "fn log__entry_1() { panic(\"n\") }\nlog__entry_1()";
    let e = r.eval_full(entry).unwrap_err();
    assert!(
        e.rendered().contains("at log__entry_1 (<repl>:1:21)"),
        "{}",
        e.rendered()
    );
    // The session's own wrapper still reads `<repl>`, also in the name of a closure.
    let e = r
        .eval_full("let k = 1\nprint(k)\nprint((fn() => [1][2])())")
        .unwrap_err();
    assert!(
        e.rendered()
            .contains("at <closure in <repl>> (<repl>:3:16)"),
        "{}",
        e.rendered()
    );
}
