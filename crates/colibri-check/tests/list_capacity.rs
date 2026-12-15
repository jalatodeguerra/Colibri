//! `List[T](capacity: n)` in the checker: the constructor and what it is not (a list with
//! values, a list without its type).

use colibri_check::hir::*;
use colibri_check::types::{IntTy, Ty};
use colibri_syntax::{FileId, parse_file};

fn check(src: &str) -> (Option<Program>, Vec<(String, Option<String>)>) {
    let (ast, parse) = parse_file(FileId(0), src);
    assert!(parse.is_empty(), "{parse:?}");
    let checked = colibri_check::check(&ast);
    let errors = checked
        .diagnostics
        .iter()
        .filter(|d| d.severity == colibri_syntax::Severity::Error)
        .map(|d| (d.message.clone(), d.hint.clone()))
        .collect();
    (checked.program, errors)
}

fn error(src: &str) -> (String, String) {
    let (program, errors) = check(src);
    assert!(program.is_none(), "expected an error");
    assert_eq!(errors.len(), 1, "{errors:?}");
    (errors[0].0.clone(), errors[0].1.clone().unwrap_or_default())
}

#[test]
fn the_constructor_makes_a_list_of_the_named_type_with_the_capacity_as_its_argument() {
    let (program, errors) = check(
        "fn main() {\n let n = 3\n let xs = List[int](capacity: n * 2)\n xs.push(1)\n print(xs.len())\n}\n",
    );
    let program = program.unwrap_or_else(|| panic!("{errors:?}"));
    let main = program.fns.iter().find(|f| f.name == "main").expect("main");
    let StmtKind::Let { init, .. } = &main.body.block.stmts[1].kind else {
        panic!("{:?}", main.body.block.stmts[1])
    };
    assert_eq!(init.ty, Ty::List(Box::new(Ty::Int(IntTy::I64))));
    let ExprKind::Call(call) = &init.kind else {
        panic!("{init:?}")
    };
    assert_eq!(call.callee, Callee::builtin(Builtin::ListWithCapacity));
    let [Arg::Value(cap)] = call.args.as_slice() else {
        panic!("{call:?}")
    };
    assert!(matches!(cap.kind, ExprKind::Binary(..)), "{cap:?}");
}

#[test]
fn the_capacity_is_an_int() {
    let (m, _) = error("fn main() { let xs = List[int](capacity: 1.5)\n print(xs.len()) }\n");
    assert!(m.contains("expected `int`, found `{float}`"), "{m}");
    let (m, _) = error("fn main() { let xs = List[int](capacity: \"a\")\n print(xs.len()) }\n");
    assert!(m.contains("expected `int`, found `str`"), "{m}");
}

#[test]
fn the_argument_is_named_capacity_and_there_is_only_one() {
    for call in [
        "List[int](4)",
        "List[int](size: 4)",
        "List[int](capacity: 4, capacity: 5)",
        "List[int](1, 2)",
    ] {
        let (m, hint) = error(&format!(
            "fn main() {{ let xs = {call}\n print(xs.len()) }}\n"
        ));
        assert!(
            m.contains("takes no arguments, or `capacity`"),
            "{call}: {m}"
        );
        assert!(hint.contains("List[int](capacity: 8)"), "{call}: {hint}");
    }
}

#[test]
fn the_other_collections_take_no_capacity() {
    let (m, _) = error("fn main() { let m = Map[str, int](capacity: 4)\n print(m.len()) }\n");
    assert!(m.contains("takes no arguments"), "{m}");
    let (m, _) = error("fn main() { let s = Set[int](capacity: 4)\n print(s.len()) }\n");
    assert!(m.contains("takes no arguments"), "{m}");
}

#[test]
fn the_type_is_needed() {
    let (m, _) = error("fn main() { let xs = List(capacity: 4)\n print(xs.len()) }\n");
    assert!(m.contains("needs its type arguments"), "{m}");
}
