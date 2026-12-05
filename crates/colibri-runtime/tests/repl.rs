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
