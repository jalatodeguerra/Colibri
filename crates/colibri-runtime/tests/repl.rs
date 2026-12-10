//! The embeddable REPL session (`colibri::Repl`).

use colibri_runtime as colibri;

fn repl() -> (colibri::Repl, colibri::SharedBuffer) {
    let out = colibri::SharedBuffer::new();
    let vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    (colibri::Repl::new(vm).expect("session starts"), out)
}

#[test]
fn expressions_show_value_and_type() {
    let (mut r, _) = repl();
    assert_eq!(r.eval("1 + 2").unwrap().as_deref(), Some("= 3 : int"));
    assert_eq!(r.eval("\"hi\"").unwrap().as_deref(), Some("= \"hi\" : str"));
    assert_eq!(
        r.eval("[1, 2]").unwrap().as_deref(),
        Some("= [1, 2] : List[int]")
    );
    let full = r.eval_full("2.5").unwrap();
    let v = full.value.unwrap();
    assert_eq!((v.value.as_str(), v.ty.as_str()), ("2.5", "float"));
    // A statement that is not an expression, and a unit expression, have no value.
    assert_eq!(r.eval("let a = 1").unwrap(), None);
    assert_eq!(r.eval("print(\"x\")").unwrap(), None);
    assert_eq!(r.eval("   \n").unwrap(), None);
}

#[test]
fn definitions_persist_and_can_be_replaced() {
    let (mut r, _) = repl();
    r.eval("fn double(n: int) -> int { return n * 2 }").unwrap();
    assert_eq!(r.eval("double(21)").unwrap().as_deref(), Some("= 42 : int"));
    r.eval("fn double(n: int) -> int { return n * 3 }").unwrap();
    assert_eq!(r.eval("double(2)").unwrap().as_deref(), Some("= 6 : int"));
    r.eval("struct P { x: int }").unwrap();
    assert_eq!(
        r.eval("P { x: 4 }.x").unwrap().as_deref(),
        Some("= 4 : int")
    );
    let e = r.eval("struct P { y: int }").unwrap_err();
    assert!(e.to_string().contains("already defined"), "{e}");
}

#[test]
fn bindings_persist_and_are_not_rerun() {
    let (mut r, out) = repl();
    r.eval("let x = 10").unwrap();
    r.eval("let mut n = 0").unwrap();
    r.eval("print(\"once\")").unwrap();
    r.eval("n += 1\nn += 1").unwrap();
    assert_eq!(r.eval("n").unwrap().as_deref(), Some("= 2 : int"));
    assert_eq!(r.eval("x * 2").unwrap().as_deref(), Some("= 20 : int"));
    assert_eq!(out.contents(), "once\n");
}

#[test]
fn an_error_keeps_the_session() {
    let (mut r, _) = repl();
    r.eval("let x = 5").unwrap();
    let e = r.eval("x + \"a\"").unwrap_err();
    assert!(e.rendered().contains("<repl>"), "{}", e.rendered());
    let e = r.eval("let y = nope(1)").unwrap_err();
    assert!(!e.to_string().is_empty());
    // A panic in an entry leaves what existed alone.
    assert!(r.eval("let z = 1 / (x - 5)").is_err());
    assert_eq!(r.eval("x").unwrap().as_deref(), Some("= 5 : int"));
    assert!(r.eval("y").is_err(), "a failed entry defined nothing");
    assert!(r.eval("z").is_err());
}

#[test]
fn closures_in_an_entry_outlive_it() {
    let (mut r, _) = repl();
    r.eval("let mut k = 3\nlet add = fn(a: int) -> int => a + k")
        .unwrap();
    r.eval("k = 10").unwrap();
    assert_eq!(r.eval("add(1)").unwrap().as_deref(), Some("= 11 : int"));
}

#[test]
fn is_complete_asks_for_more_lines() {
    assert!(colibri::Repl::is_complete("1 + 2"));
    assert!(colibri::Repl::is_complete(""));
    assert!(!colibri::Repl::is_complete("fn f() {"));
    assert!(!colibri::Repl::is_complete("1 +"));
    assert!(!colibri::Repl::is_complete("\"\"\"open"));
    assert!(colibri::Repl::is_complete("fn f() {\n  1\n}"));
}

#[test]
fn type_of_load_and_reset() {
    let (mut r, _) = repl();
    r.eval("let x = 1").unwrap();
    assert_eq!(r.type_of("[x]").unwrap(), "List[int]");
    assert!(r.type_of("x +").is_err());
    let out = r.load("fn five() -> int => 5\nprint(\"ignored\")").unwrap();
    assert!(
        out.notes.contains("ignored 1 top-level statement"),
        "{}",
        out.notes
    );
    assert_eq!(r.eval("five()").unwrap().as_deref(), Some("= 5 : int"));
    r.reset().unwrap();
    assert!(r.eval("five()").is_err());
    assert!(r.eval("x").is_err());
}

#[test]
fn host_functions_are_visible_to_entries() {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    vm.register_fn("host_answer", || 42i64).unwrap();
    let mut r = colibri::Repl::new(vm).unwrap();
    assert_eq!(
        r.eval("host_answer() + 1").unwrap().as_deref(),
        Some("= 43 : int")
    );
    assert!(r.vm().coroutine_resumptions() == 0);
}

#[test]
fn a_failed_entry_keeps_the_pieces_before_the_failing_one() {
    let (mut r, out) = repl();
    // `let` after a statement starts a new piece: the first two run and stay.
    assert!(r.eval("let a1 = 1\nprint(a1)\nlet b1 = nope").is_err());
    assert_eq!(out.contents(), "1\n");
    assert_eq!(r.eval("a1").unwrap().as_deref(), Some("= 1 : int"));
    assert!(r.eval("b1").is_err(), "the failing piece defined nothing");
}

#[test]
fn warnings_come_first_in_eval_and_in_the_output_when_there_is_no_sink() {
    let (mut r, _) = repl();
    r.eval("@deprecated(\"old\")\nfn old() -> int => 1")
        .unwrap();
    let out = r.eval_full("old()").unwrap();
    assert!(out.notes.contains("deprecated"), "{}", out.notes);
    assert_eq!(out.value.unwrap().to_string(), "= 1 : int");
    let text = r.eval("old()").unwrap().unwrap();
    assert!(
        text.contains("deprecated") && text.ends_with("= 1 : int"),
        "{text}"
    );
    assert!(text.find("deprecated").unwrap() < text.find("= 1").unwrap());
}

#[test]
fn a_warning_sink_gets_warnings_before_the_entry_runs() {
    let out = colibri::SharedBuffer::new();
    let vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    let mut r = colibri::Repl::new(vm).unwrap();
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let (seen2, out2) = (seen.clone(), out.clone());
    r.set_warning_sink(move |text| seen2.borrow_mut().push((text.to_string(), out2.contents())));
    r.eval("@deprecated(\"old\")\nfn old() => print(\"ran\")")
        .unwrap();
    let full = r.eval_full("old()").unwrap();
    assert_eq!(full.notes, "");
    let seen = seen.borrow();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].0.contains("deprecated"));
    assert_eq!(seen[0].1, "", "the warning came before the entry printed");
    assert_eq!(out.contents(), "ran\n");
}

#[test]
fn a_coroutine_that_panics_is_reported_by_run_due_not_lost() {
    let (mut r, _) = repl();
    r.eval("fn boom() {\n  let xs: List[int] = []\n  print(xs[3])\n}")
        .unwrap();
    assert_eq!(r.eval("let c = go boom()").unwrap_or(None), None);
    let e = r.run_due().unwrap_err();
    assert!(
        e.to_string().contains("panic") || e.to_string().contains("index"),
        "{e}"
    );
    assert!(r.run_due().is_ok());
}

#[test]
fn vars_lists_bindings_and_excludes_last() {
    let (mut r, _) = repl();
    assert_eq!(r.vars().unwrap(), Vec::<(String, String)>::new());
    r.eval("let x = 42").unwrap();
    r.eval("let mut s = \"hi\"").unwrap();
    r.eval("const XS = [1, 2]").unwrap();
    r.eval("1 + 2").unwrap();
    assert_eq!(
        r.vars().unwrap(),
        vec![
            ("x".to_string(), "int".to_string()),
            ("s".to_string(), "str".to_string()),
            ("XS".to_string(), "List[int]".to_string()),
        ]
    );
    r.eval("let x = \"redefined\"").unwrap();
    assert_eq!(
        r.vars().unwrap(),
        vec![
            ("x".to_string(), "str".to_string()),
            ("s".to_string(), "str".to_string()),
            ("XS".to_string(), "List[int]".to_string()),
        ]
    );
    r.reset().unwrap();
    assert_eq!(r.vars().unwrap(), Vec::<(String, String)>::new());
}

// ---- Structured errors (ReplError::kind / message / span) ----

use colibri::ReplErrorKind as Kind;

#[test]
fn an_entry_that_is_not_whole_yet_is_incomplete() {
    let (mut r, _) = repl();
    for input in ["foo(1,", "1 +", "let x = [1, 2", "@when(true)"] {
        assert!(!colibri::Repl::is_complete(input), "{input}");
        let e = r.eval(input).unwrap_err();
        assert_eq!(e.kind(), Kind::Incomplete, "{input}: {e}");
        assert!(!e.message().is_empty(), "{input}");
    }
}

#[test]
fn a_parse_error_is_syntax_with_its_place() {
    let (mut r, _) = repl();
    // A closed bracket that is not allowed there: whole, but it does not parse.
    let e = r.eval("let x = 1\nlet = 2").unwrap_err();
    assert_eq!(e.kind(), Kind::Syntax, "{e}");
    assert_eq!(e.span().map(|s| s.0), Some(2), "{e}");
    assert!(!e.message().contains('\n') && !e.message().contains("<repl>"));
    assert!(e.rendered().contains("<repl>"), "{}", e.rendered());
    // An unterminated one-line string is a lexical error of a whole entry.
    let e = r.eval("let s = \"abc").unwrap_err();
    assert_eq!(e.kind(), Kind::Syntax, "{e}");
    assert_eq!(e.span(), Some((1, 9)));
}

#[test]
fn a_type_error_is_check_with_the_place_in_the_entry_and_nothing_ran() {
    let (mut r, out) = repl();
    let e = r
        .eval("fn id(x: int) -> int { return x }\nlet n: int = \"s\"\nprint(\"ran\")")
        .unwrap_err();
    assert_eq!(e.kind(), Kind::Check, "{e}");
    assert_eq!(e.message(), "expected `int`, found `str`");
    assert_eq!(e.span(), Some((2, 14)), "{e}");
    assert!(!out.contents().contains("ran"));
    // The text of the first line of the rendering is the message.
    assert!(e.rendered().contains(e.message()), "{}", e.rendered());
    assert_eq!(e.to_string(), e.rendered().trim_end());
    // A name that is not defined, in an expression entry.
    let e = r.eval("  nothing_here + 1").unwrap_err();
    assert_eq!(e.kind(), Kind::Check);
    assert_eq!(e.span(), Some((1, 3)), "{e}");
    // A type cannot be defined twice: a refusal of the whole entry, with no place.
    r.eval("struct P { x: int }").unwrap();
    let e = r.eval("struct P { y: int }").unwrap_err();
    assert_eq!(e.kind(), Kind::Check);
    assert_eq!(e.span(), None);
    assert!(e.message().contains("already defined"), "{}", e.message());
}

#[test]
fn the_place_is_in_the_entry_not_in_its_piece() {
    let (mut r, _) = repl();
    // The second `let` after a statement starts a second piece: its error is on line 3 of the
    // entry, not line 1 of the piece.
    let e = r.eval("let a = 1\nprint(a)\nlet b: str = 5").unwrap_err();
    assert_eq!(e.kind(), Kind::Check, "{e}");
    assert_eq!(e.span(), Some((3, 14)), "{e}");
    // The first piece stays.
    assert_eq!(r.eval("a").unwrap().as_deref(), Some("= 1 : int"));
    // Columns count characters (in bytes the `"x"` would be at 30, the `[` at 18).
    let e = r.eval("let t = \"éé\"; let u: int = \"x\"").unwrap_err();
    assert_eq!(e.kind(), Kind::Check);
    assert_eq!(e.span(), Some((1, 28)), "{e}");
    let e = r.eval("\"ééé\".len() + [0][5]").unwrap_err();
    assert_eq!(e.kind(), Kind::Runtime, "{e}");
    assert_eq!(e.span(), Some((1, 15)), "{e}");
}

#[test]
fn a_panic_is_runtime_with_its_message_and_place() {
    let (mut r, _) = repl();
    let e = r.eval("let xs: List[int] = []\nxs[3]").unwrap_err();
    assert_eq!(e.kind(), Kind::Runtime, "{e}");
    assert!(!e.message().starts_with("panic"), "{}", e.message());
    assert!(!e.message().contains('\n'));
    assert!(e.rendered().contains(e.message()), "{}", e.rendered());
    assert_eq!(e.span().map(|s| s.0), Some(2), "{e}");
    // A statement entry too, and an entry with a closure keeps its place.
    let e = r.eval("let f = fn() { panic(\"boom\") }\nf()").unwrap_err();
    assert_eq!(e.kind(), Kind::Runtime, "{e}");
    assert_eq!(e.message(), "boom");
    let e = r.eval("panic(\"later\")").unwrap_err();
    assert_eq!(e.message(), "later");
    assert_eq!(e.span(), Some((1, 1)), "{e}");
    // The session still works.
    assert_eq!(r.eval("1 + 1").unwrap().as_deref(), Some("= 2 : int"));
}

#[test]
fn a_failing_coroutine_is_runtime_without_a_place() {
    let (mut r, _) = repl();
    r.eval("fn bad() { panic(\"late\") }").unwrap();
    r.eval("go bad()").unwrap();
    let e = r.run_due().unwrap_err();
    assert_eq!(e.kind(), Kind::Runtime, "{e}");
    assert_eq!(e.message(), "late");
    assert_eq!(e.span(), None);
    assert!(e.rendered().contains("late"));
}

#[test]
fn type_of_and_load_report_kinds_too() {
    let (mut r, _) = repl();
    let e = r.type_of("1 +").unwrap_err();
    assert_eq!(e.kind(), Kind::Incomplete, "{e}");
    let e = r.type_of("  1 + \"a\"").unwrap_err();
    assert_eq!(e.kind(), Kind::Check, "{e}");
    assert_eq!(e.span().map(|s| s.0), Some(1), "{e}");
    let e = r.load("fn g() -> int { return \"s\" }").unwrap_err();
    assert_eq!(e.kind(), Kind::Check, "{e}");
    assert_eq!(e.span().map(|s| s.0), Some(1), "{e}");
}

#[test]
fn load_refuses_source_that_does_not_parse() {
    let (mut r, out) = repl();
    r.eval("fn keep() -> int => 7").unwrap();
    // The first declaration is fine, the second does not parse: nothing of the text is taken,
    // neither the good declaration nor the top-level statement that would print.
    let source = "fn good() -> int => 1\nprint(\"must not run\")\nfn bad(x: int,, y: int) => 1\n";
    let e = r.load(source).unwrap_err();
    assert_eq!(e.kind(), Kind::Syntax, "{e}");
    assert_eq!(e.span().map(|s| s.0), Some(3), "{e}");
    assert!(e.rendered().contains("fn bad("), "{}", e.rendered());
    assert!(
        r.eval("good()").is_err(),
        "a declaration of the refused text was kept"
    );
    assert_eq!(out.contents(), "", "the refused text ran");
    // The session is as it was: the earlier definition works, and a good load goes through.
    assert_eq!(r.eval("keep()").unwrap().as_deref(), Some("= 7 : int"));
    r.load("fn good() -> int => 1\n").unwrap();
    assert_eq!(r.eval("good()").unwrap().as_deref(), Some("= 1 : int"));
    // A lexical error is refused the same way.
    let e = r.load("fn other() -> str => \"unterminated\n").unwrap_err();
    assert_eq!(e.kind(), Kind::Syntax, "{e}");
    assert!(r.eval("other()").is_err());
}

#[test]
fn a_cancelled_run_is_cancelled_and_the_session_stays_usable() {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder().stdout(Box::new(out)).build();
    let handle = vm.cancel_handle();
    let mut r = colibri::Repl::new(vm).unwrap();
    let canceller = {
        let handle = handle.clone();
        std::thread::spawn(move || {
            // A cancel only counts while a run is in progress: keep asking until it is.
            let start = std::time::Instant::now();
            while !handle.cancel() && start.elapsed() < std::time::Duration::from_secs(20) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        })
    };
    let e = r.eval("let mut i = 0\nwhile true { i += 1 }").unwrap_err();
    canceller.join().unwrap();
    assert_eq!(e.kind(), Kind::Cancelled, "{e}");
    assert_eq!(e.message(), "the run was cancelled");
    assert!(e.rendered().contains("cancelled"), "{}", e.rendered());
    assert_eq!(r.eval("2 + 2").unwrap().as_deref(), Some("= 4 : int"));
}
