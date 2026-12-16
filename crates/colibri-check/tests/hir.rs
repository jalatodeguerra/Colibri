//! The shape of the HIR the checker produces: what engines can rely on.

use colibri_check::hir::*;
use colibri_check::types::{IntTy, Ty};
use colibri_syntax::{FileId, Severity, parse_file};

fn check(src: &str) -> (Option<Program>, Vec<String>) {
    let (ast, parse_diags) = parse_file(FileId(0), src);
    assert!(parse_diags.is_empty(), "{parse_diags:?}");
    let checked = colibri_check::check(&ast);
    let messages = checked
        .diagnostics
        .iter()
        .map(|d| d.message.clone())
        .collect();
    (checked.program, messages)
}

fn program(src: &str) -> Program {
    let (program, messages) = check(src);
    program.unwrap_or_else(|| panic!("expected no errors, got {messages:?}"))
}

fn body_of(p: &Program, name: &str) -> std::rc::Rc<Body> {
    let id = p.fn_by_name(name).expect("function exists");
    std::rc::Rc::clone(&p.fns[id.0 as usize].body)
}

/// The tail expression of a function with an `=>` body.
fn tail(body: &Body) -> &Expr {
    body.block.tail.as_deref().expect("an expression body")
}

#[test]
fn locals_are_flat_slots_listed_per_block_in_declaration_order() {
    let p = program(
        "fn f(a: int, b: int) {\n    let x = 1\n    {\n        let y = 2\n        let z = 3\n    }\n    let mut w = 4\n}\n",
    );
    let body = body_of(&p, "f");
    assert_eq!(body.param_count, 2);
    let names: Vec<&str> = body.locals.iter().map(|l| l.name.as_str()).collect();
    assert_eq!(names, ["a", "b", "x", "y", "z", "w"]);
    // The function block's drop list starts with the parameters.
    let top: Vec<u32> = body.block.locals.iter().map(|l| l.0).collect();
    assert_eq!(top, [0, 1, 2, 5]);
    let StmtKind::Expr(Expr {
        kind: ExprKind::Block(inner),
        ..
    }) = &body.block.stmts[1].kind
    else {
        panic!("expected a nested block, got {:?}", body.block.stmts[1]);
    };
    let inner: Vec<u32> = inner.locals.iter().map(|l| l.0).collect();
    assert_eq!(inner, [3, 4]);
    assert!(body.locals[5].mutable && !body.locals[2].mutable);
    assert!(body.locals.iter().all(|l| l.storage == Storage::Slot));
}

#[test]
fn integer_operations_carry_their_width() {
    let p = program("fn f(a: int, b: int) -> int => a + b * 2\nfn g(x: float) -> float => x / 2\n");
    let f = body_of(&p, "f");
    let ExprKind::Binary(op, _, rhs) = &tail(&f).kind else {
        panic!("expected a binary operation");
    };
    assert_eq!(*op, BinOp::Arith(ArithOp::Add, Num::Int(IntTy::I64)));
    let ExprKind::Binary(inner, _, _) = &rhs.kind else {
        panic!("expected a nested operation");
    };
    assert_eq!(*inner, BinOp::Arith(ArithOp::Mul, Num::Int(IntTy::I64)));

    let g = body_of(&p, "g");
    let ExprKind::Binary(op, _, two) = &tail(&g).kind else {
        panic!("expected a binary operation");
    };
    assert_eq!(*op, BinOp::Arith(ArithOp::Div, Num::Float));
    // The untyped literal `2` became a float literal.
    assert!(matches!(two.kind, ExprKind::Lit(Lit::Float(x)) if x == 2.0));
    assert_eq!(two.ty, Ty::Float);
}

#[test]
fn string_plus_is_a_concatenation_and_comparisons_name_their_operand() {
    let p = program("fn f(a: str) -> str => a + \"!\"\nfn g(a: str, b: str) -> bool => a < b\n");
    assert!(matches!(
        tail(&body_of(&p, "f")).kind,
        ExprKind::Binary(BinOp::Concat, ..)
    ));
    assert!(matches!(
        tail(&body_of(&p, "g")).kind,
        ExprKind::Binary(BinOp::Cmp(CmpOp::Lt, Operand::Str), ..)
    ));
}

#[test]
fn literals_are_typed_at_the_binding() {
    let p = program("fn f() {\n    let a = 1\n    let b: float = 1\n    let c = 1.5\n}\n");
    let body = body_of(&p, "f");
    let tys: Vec<&Ty> = body.locals.iter().map(|l| &l.ty).collect();
    assert_eq!(tys, [&Ty::INT, &Ty::Float, &Ty::Float]);
    let StmtKind::Let { init, .. } = &body.block.stmts[1].kind else {
        panic!("expected a let");
    };
    assert!(matches!(init.kind, ExprKind::Lit(Lit::Float(x)) if x == 1.0));
}

#[test]
fn calls_are_resolved_with_defaults_and_named_arguments_made_positional() {
    let p = program(
        "fn log(msg: str, level: str = \"info\", n: int = 1) {}\nfn main() {\n    log(n: 5, msg: \"hi\")\n}\n",
    );
    let main = body_of(&p, "main");
    let StmtKind::Expr(Expr {
        kind: ExprKind::Call(call),
        ..
    }) = &main.block.stmts[0].kind
    else {
        panic!("expected a call, got {:?}", main.block.stmts[0]);
    };
    assert_eq!(call.callee, Callee::Fn(p.fn_by_name("log").unwrap()));
    assert!(call.type_args.is_empty());
    assert_eq!(call.args.len(), 3);
    let lits: Vec<String> = call
        .args
        .iter()
        .map(|a| match a {
            Arg::Value(Expr {
                kind: ExprKind::Lit(Lit::Str(s)),
                ..
            }) => s.to_string(),
            Arg::Value(Expr {
                kind: ExprKind::Lit(Lit::Int(i)),
                ..
            }) => i.to_string(),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(lits, ["hi", "info", "5"]);
}

#[test]
fn interpolation_becomes_a_concat_of_resolved_show_operations() {
    let p = program("fn f(n: int, s: str) -> str => \"a{n}b{s}c{n:>4}\"\n");
    let f = body_of(&p, "f");
    let ExprKind::StrConcat(parts) = &tail(&f).kind else {
        panic!("expected a concatenation");
    };
    assert_eq!(parts.len(), 6);
    let kinds: Vec<&str> = parts
        .iter()
        .map(|part| match &part.kind {
            ExprKind::Lit(Lit::Str(_)) => "text",
            ExprKind::Read(_) => "str",
            ExprKind::Call(call) => match &call.callee {
                Callee::Intrinsic(Intrinsic::Show) => "show",
                Callee::Intrinsic(Intrinsic::Format(_)) => "format",
                other => panic!("unexpected callee {other:?}"),
            },
            other => panic!("unexpected part {other:?}"),
        })
        .collect();
    assert_eq!(kinds, ["text", "show", "text", "str", "text", "format"]);
    assert!(parts.iter().all(|p| p.ty == Ty::Str));
}

#[test]
fn while_is_a_loop_around_an_if_with_a_break() {
    let p = program("fn f() {\n    let mut i = 0\n    while i < 3 {\n        i += 1\n    }\n}\n");
    let body = body_of(&p, "f");
    let StmtKind::Expr(Expr {
        kind: ExprKind::Loop { id, body: lp },
        ..
    }) = &body.block.stmts[1].kind
    else {
        panic!("expected a loop");
    };
    let StmtKind::Expr(Expr {
        kind: ExprKind::If { else_, .. },
        ..
    }) = &lp.stmts[0].kind
    else {
        panic!("expected an if");
    };
    let exit = else_.as_ref().expect("an else branch");
    assert!(matches!(exit.stmts[0].kind, StmtKind::Break(target) if target == *id));
}

#[test]
fn assignments_use_explicit_places() {
    let p = program(
        "let mut g = 1\nfn f() {\n    let mut x = 1\n    x = 2\n    x += 3\n    g -= 1\n}\n",
    );
    let body = body_of(&p, "f");
    let StmtKind::Assign { place, op, .. } = &body.block.stmts[1].kind else {
        panic!("expected an assignment");
    };
    assert!(matches!(place.anchor, Anchor::Local(LocalId(0))));
    assert!(place.path.is_empty());
    assert_eq!((place.display.as_str(), op.is_none()), ("x", true));
    let StmtKind::Assign { op, .. } = &body.block.stmts[2].kind else {
        panic!("expected an assignment");
    };
    assert_eq!(*op, Some(BinOp::Arith(ArithOp::Add, Num::Int(IntTy::I64))));
    let StmtKind::Assign { place, .. } = &body.block.stmts[3].kind else {
        panic!("expected an assignment");
    };
    assert!(matches!(place.anchor, Anchor::Global(GlobalId(0))));
}

#[test]
fn globals_are_ordered_by_dependency_and_script_statements_are_a_body() {
    let p = program("let a = b + 1\nlet b = 2\nprint(a)\nfn main() {}\n");
    let order: Vec<&str> = p
        .init_order
        .iter()
        .map(|g| p.globals[g.0 as usize].name.as_str())
        .collect();
    assert_eq!(order, ["b", "a"]);
    assert_eq!(p.script.name, "<script>");
    assert_eq!(p.script.block.stmts.len(), 1);
    assert_eq!(p.main, p.fn_by_name("main"));
    assert_eq!(p.globals[0].ty, Ty::INT);
}

#[test]
fn out_of_order_named_arguments_are_evaluated_in_source_order() {
    let p = program(
        "fn t(n: int) -> int => n\nfn sub(a: int, b: int) -> int => a - b\nfn main() {\n    sub(b: t(1), a: t(2))\n}\n",
    );
    let main = body_of(&p, "main");
    let StmtKind::Expr(Expr {
        kind: ExprKind::Block(block),
        ..
    }) = &main.block.stmts[0].kind
    else {
        panic!("expected the call to be wrapped in temporaries");
    };
    assert_eq!(block.locals.len(), 2);
    assert_eq!(block.stmts.len(), 2);
}

#[test]
fn every_expression_has_a_resolved_type() {
    fn walk(e: &Expr) {
        assert!(!matches!(e.ty, Ty::Infer(_)), "unresolved type in {e:?}");
        match &e.kind {
            ExprKind::Unary(_, a) => walk(a),
            ExprKind::Binary(_, a, b) | ExprKind::And(a, b) | ExprKind::Or(a, b) => {
                walk(a);
                walk(b);
            }
            ExprKind::Call(c) => c.args.iter().for_each(|a| {
                if let Arg::Value(v) = a {
                    walk(v);
                }
            }),
            ExprKind::StrConcat(parts) => parts.iter().for_each(walk),
            ExprKind::If { cond, then, else_ } => {
                walk(cond);
                block(then);
                if let Some(b) = else_ {
                    block(b);
                }
            }
            ExprKind::Block(b) => block(b),
            ExprKind::Loop { body, .. } => block(body),
            _ => {}
        }
    }
    fn block(b: &Block) {
        assert!(!matches!(b.ty, Ty::Infer(_)));
        for s in &b.stmts {
            match &s.kind {
                StmtKind::Let { init, .. } | StmtKind::Expr(init) => walk(init),
                StmtKind::Assign { rhs, .. } => walk(rhs),
                StmtKind::Return(Some(v)) => walk(v),
                _ => {}
            }
        }
        if let Some(t) = &b.tail {
            walk(t);
        }
    }
    let p = program(
        "fn f(n: int) -> float {\n    let a = 1 + 2\n    let b = 2.5 * 4\n    if n > 1 { return b } else { return 1 }\n}\nprint(f(1))\nprint(1 == 1)\n",
    );
    for f in &p.fns {
        block(&f.body.block);
        assert!(f.body.locals.iter().all(|l| !matches!(l.ty, Ty::Infer(_))));
    }
    block(&p.script.block);
}

#[test]
fn errors_prevent_a_program_but_not_more_diagnostics() {
    let (program, messages) = check("let a: int = \"s\"\nlet b = nope\nfn f() -> str => 1\n");
    assert!(program.is_none());
    assert_eq!(messages.len(), 3, "{messages:?}");
}

#[test]
fn warnings_do_not_prevent_a_program() {
    let src = "fn f() {\n    let x = 1\n    print(x)\n    let x = 2\n    print(x)\n}\n";
    let (ast, _) = parse_file(FileId(0), src);
    let checked = colibri_check::check(&ast);
    assert!(checked.program.is_some());
    assert_eq!(checked.diagnostics.len(), 1);
    assert_eq!(checked.diagnostics[0].severity, Severity::Warning);
    assert_eq!(checked.diagnostics[0].labels.len(), 1);
}

#[test]
fn unknown_names_get_suggestions() {
    let src = "fn main() {\n    let counter = 1\n    print(counter)\n    print(countr)\n}\n";
    let (ast, _) = parse_file(FileId(0), src);
    let checked = colibri_check::check(&ast);
    let hint = checked.diagnostics[0].hint.as_deref();
    assert_eq!(hint, Some("did you mean `counter`?"));
}

#[test]
fn mismatches_point_at_the_annotation_too() {
    let src = "let x: int = \"s\"\n";
    let (ast, _) = parse_file(FileId(0), src);
    let checked = colibri_check::check(&ast);
    let d = &checked.diagnostics[0];
    assert_eq!(d.message, "expected `int`, found `str`");
    assert_eq!(d.labels.len(), 1);
    assert_eq!(d.labels[0].1, "expected because of this type annotation");
    assert_eq!(&src[d.span.start as usize..d.span.end as usize], "\"s\"");
    assert_eq!(
        &src[d.labels[0].0.start as usize..d.labels[0].0.end as usize],
        "int"
    );
}

#[test]
fn struct_literals_hold_one_value_per_field_with_defaults_filled() {
    let p =
        program("struct P { a: int, b: int = 7, c: str }\nfn f() -> P => P { c: \"x\", a: 1 }\n");
    let f = body_of(&p, "f");
    let ExprKind::Struct { fields, .. } = &tail(&f).kind else {
        panic!("expected a struct literal, got {:?}", tail(&f));
    };
    assert_eq!(fields.len(), 3);
    assert!(matches!(&fields[1].kind, ExprKind::Lit(Lit::Int(7))));
}

#[test]
fn a_struct_update_reads_the_other_fields_from_one_temporary() {
    let p = program("struct P { a: int, b: str, c: int }\nfn f(p: P) -> P => P { a: 1, ..p }\n");
    let f = body_of(&p, "f");
    // The base is evaluated into a temporary once, and the literal reads `b` and `c` from it.
    let ExprKind::Block(b) = &tail(&f).kind else {
        panic!("expected a block, got {:?}", tail(&f));
    };
    assert_eq!(b.locals.len(), 1, "one temporary for the base");
    assert_eq!(b.stmts.len(), 1);
    let Some(t) = &b.tail else { panic!("no tail") };
    let ExprKind::Struct { fields, .. } = &t.kind else {
        panic!("expected a struct literal, got {t:?}");
    };
    assert_eq!(fields.len(), 3);
    assert!(matches!(&fields[0].kind, ExprKind::Lit(Lit::Int(1))));
    assert!(matches!(&fields[1].kind, ExprKind::Read(_)));
    assert!(matches!(&fields[2].kind, ExprKind::Read(_)));
}

#[test]
fn match_stays_a_match_with_typed_patterns_and_bound_locals() {
    let p = program(
        "enum E { A(int), B }\nfn f(e: E) -> int => match e { A(n) if n > 0 => n, A(_) => 0, B => -1 }\n",
    );
    let f = body_of(&p, "f");
    let ExprKind::Match { arms, .. } = &tail(&f).kind else {
        panic!("expected a match, got {:?}", tail(&f));
    };
    assert_eq!(arms.len(), 3);
    assert!(arms[0].guard.is_some() && arms[1].guard.is_none());
    // The pattern's binding is the first local of the arm's block.
    assert_eq!(arms[0].body.locals.len(), 1);
    assert!(matches!(
        &arms[0].pat.kind,
        PatKind::Variant { variant: 0, args, .. } if matches!(args[0].kind, PatKind::Bind(..))
    ));
    assert!(matches!(
        &arms[2].pat.kind,
        PatKind::Variant { variant: 1, .. }
    ));
}

#[test]
fn for_over_a_range_is_its_own_node_with_a_fresh_binding() {
    let p = program("fn f() {\n    for i in 0..=3 {\n        print(i)\n    }\n}\n");
    let f = body_of(&p, "f");
    let StmtKind::Expr(Expr {
        kind: ExprKind::For(l),
        ..
    }) = &f.block.stmts[0].kind
    else {
        panic!("expected a for loop, got {:?}", f.block.stmts[0]);
    };
    assert!(matches!(
        l.source,
        ForSource::Range {
            inclusive: true,
            ..
        }
    ));
    let ForBinding::Local(binding) = l.binding else {
        panic!("the loop variable is bound");
    };
    assert!(l.body.locals.contains(&binding));
}

#[test]
fn var_self_methods_are_marked_and_take_a_place_receiver() {
    let p = program(
        "struct C { n: int }\nimpl C {\n    fn inc(mut self) {\n        self.n += 1\n    }\n    fn get(self) -> int => self.n\n}\nfn main() {\n    let mut c = C { n: 0 }\n    c.inc()\n}\n",
    );
    assert!(body_of(&p, "C.inc").mutates_self);
    assert!(!body_of(&p, "C.get").mutates_self);
}

#[test]
fn structural_comparison_is_its_own_operand() {
    let p = program("struct P { x: int }\nfn f(a: P, b: P) -> bool => a == b\n");
    let f = body_of(&p, "f");
    let ExprKind::Binary(BinOp::Cmp(CmpOp::Eq, operand), _, _) = &tail(&f).kind else {
        panic!("expected a comparison, got {:?}", tail(&f));
    };
    assert_eq!(*operand, Operand::Structural);
}

#[test]
fn tuple_destructuring_is_a_pattern_statement() {
    let p = program("fn f() -> int {\n    let (a, b) = (1, 2)\n    return a + b\n}\n");
    let f = body_of(&p, "f");
    assert!(matches!(
        &f.block.stmts[0].kind,
        StmtKind::LetPat { pat: Pat { kind: PatKind::Tuple(items), .. }, .. } if items.len() == 2
    ));
}

#[test]
fn non_exhaustive_matches_and_unreachable_arms_are_reported() {
    let (program, messages) = check("enum E { A, B }\nfn f(e: E) -> int => match e { A => 1 }\n");
    assert!(program.is_none());
    assert!(
        messages.iter().any(|m| m.contains("missing case: B")),
        "{messages:?}"
    );
    let (program, _) = check("fn f(n: int) -> int => match n { _ => 1, 0 => 2 }\n");
    assert!(program.is_some(), "an unreachable arm is only a warning");
}

/// The first call expression of a function's body (searching the tail and statements).
fn first_call(body: &Body) -> Option<&Call> {
    fn in_expr(e: &Expr) -> Option<&Call> {
        match &e.kind {
            ExprKind::Call(c) => Some(c),
            ExprKind::Coerce(inner, _) => in_expr(inner),
            _ => None,
        }
    }
    body.block.tail.as_deref().and_then(in_expr).or_else(|| {
        body.block.stmts.iter().find_map(|s| match &s.kind {
            StmtKind::Let { init, .. } | StmtKind::Expr(init) => in_expr(init),
            _ => None,
        })
    })
}

#[test]
fn generic_calls_record_their_type_arguments() {
    let p = program(
        "fn id[T](x: T) -> T => x\nfn pair[A, B](a: A, b: B) -> (A, B) => (a, b)\nfn f() -> int => id(1)\nfn g() -> (int, str) => pair(1, \"s\")\n",
    );
    let f = body_of(&p, "f");
    assert_eq!(first_call(&f).expect("a call").type_args, [Ty::INT]);
    let g = body_of(&p, "g");
    assert_eq!(
        first_call(&g).expect("a call").type_args,
        [Ty::INT, Ty::Str]
    );
    assert_eq!(
        p.fns[p.fn_by_name("pair").unwrap().0 as usize].type_params,
        2
    );
}

#[test]
fn an_interface_value_is_a_coerce_node_naming_the_implementation() {
    let p = program(
        "interface Shape { fn area(self) -> float }\nstruct Sq { s: float }\nimpl Shape for Sq { fn area(self) -> float => self.s }\nfn f() -> Shape => Sq { s: 1.0 }\n",
    );
    let body = body_of(&p, "f");
    let ExprKind::Coerce(_, Coercion::ToDyn(id)) = &tail(&body).kind else {
        panic!("expected a coercion, got {:?}", tail(&body).kind);
    };
    let imp = &p.impls[id.0 as usize];
    assert!(!imp.derived);
    assert_eq!(imp.methods.len(), 1);
    assert!(imp.methods[0].is_some());
}

#[test]
fn calls_through_bounds_and_interface_values_are_dispatched_by_index() {
    let p = program(
        "interface Shape { fn area(self) -> float }\nstruct Sq { s: float }\nimpl Shape for Sq { fn area(self) -> float => self.s }\nfn bound[T: Shape](x: T) -> float => x.area()\nfn dynamic(x: Shape) -> float => x.area()\n",
    );
    let bound = body_of(&p, "bound");
    let call = first_call(&bound).expect("a call");
    assert!(matches!(call.callee, Callee::Bound { method: 0, .. }));
    let dynamic = body_of(&p, "dynamic");
    let call = first_call(&dynamic).expect("a call");
    assert!(matches!(call.callee, Callee::Dyn { method: 0, .. }));
}

#[test]
fn default_methods_fill_the_implementation_table() {
    let p = program(
        "interface Greeter { fn name(self) -> str\n fn greet(self) -> str => \"hi\" }\nstruct A { n: int }\nimpl Greeter for A { fn name(self) -> str => \"a\" }\n",
    );
    let imp = p.impls.iter().find(|i| !i.derived).expect("an impl");
    assert!(imp.methods.iter().all(Option::is_some));
}

#[test]
fn generic_errors_are_diagnosed_not_panicked() {
    let (p, messages) =
        check("fn id[T](x: T) -> T => x\nfn main() {\n    let a = id[int, int](1)\n}\n");
    assert!(p.is_none());
    assert!(
        messages.iter().any(|m| m.contains("takes 1 type argument")),
        "{messages:?}"
    );
}

fn warnings_of(src: &str) -> Vec<String> {
    let (ast, _) = parse_file(FileId(0), src);
    let checked = colibri_check::check(&ast);
    checked
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Warning)
        .map(|d| d.message.clone())
        .collect()
}

#[test]
fn unused_locals_warn_and_underscore_names_do_not() {
    let w = warnings_of(
        "fn f() {\n    let a = 1\n    let mut b = 2\n    b = 3\n    let _c = 4\n    let d = 5\n    print(d)\n}\n",
    );
    assert_eq!(w, ["unused variable `a`", "unused variable `b`"]);
}

#[test]
fn a_local_counts_as_used_when_read_captured_or_changed_through_a_field() {
    let src = "struct P { x: int }\nfn f() {\n    let a = 1\n    let g = fn() => a\n    print(g())\n    let mut p = P { x: 1 }\n    p.x = 2\n    let mut n = 0\n    n += 1\n}\n";
    assert!(warnings_of(src).is_empty(), "{:?}", warnings_of(src));
}

#[test]
fn unused_variable_in_a_closure_body_warns_once() {
    let w = warnings_of("fn f() {\n    let g = fn() {\n        let z = 1\n    }\n    g()\n}\n");
    assert_eq!(w, ["unused variable `z`"]);
}

#[test]
fn converting_text_to_a_number_points_at_the_parse_functions() {
    let hint = |src: &str| {
        let (ast, _) = parse_file(FileId(0), src);
        let checked = colibri_check::check(&ast);
        checked.diagnostics[0].hint.clone().unwrap_or_default()
    };
    let h = hint("let a = int(\"42\")\n");
    assert!(h.contains("str.parse_int(text)"), "{h}");
    let h = hint("let a = float(\"1.5\")\n");
    assert!(h.contains("str.parse_float(text)"), "{h}");
    let h = hint("let a = u8(\"1\")\n");
    assert!(h.contains("parse_int") && h.contains("`u8(..)`"), "{h}");
    // Other types keep the general hint.
    let h = hint("let a = int(true)\n");
    assert!(
        h.contains("converts between number types; this is a `bool`"),
        "{h}"
    );
}

/// The first diagnostic's message and hint.
fn first_diagnostic(src: &str) -> (String, String) {
    let (ast, _) = parse_file(FileId(0), src);
    let checked = colibri_check::check(&ast);
    let d = &checked.diagnostics[0];
    (d.message.clone(), d.hint.clone().unwrap_or_default())
}

#[test]
fn a_str_where_bytes_is_expected_says_how_to_convert() {
    let (message, hint) = first_diagnostic("fn f(b: Bytes) {}\nfn main() {\n    f(\"x\")\n}\n");
    assert_eq!(message, "expected `Bytes`, found `str`");
    assert!(hint.contains("use `s.to_bytes()`"), "{hint}");
    let (_, hint) = first_diagnostic("let b: Bytes = \"x\"\n");
    assert!(hint.contains("use `s.to_bytes()`"), "{hint}");
}

#[test]
fn bytes_where_a_str_is_expected_says_how_to_convert() {
    let (message, hint) = first_diagnostic("fn f(s: str) {}\nfn main() {\n    f(Bytes())\n}\n");
    assert_eq!(message, "expected `str`, found `Bytes`");
    assert!(
        hint.contains("use `b.to_str()`") && hint.contains("`b.to_str_lossy()`"),
        "{hint}"
    );
}

#[test]
fn assigning_to_a_bytes_element_says_it_is_immutable() {
    let (message, hint) =
        first_diagnostic("fn main() {\n    let mut b = Bytes([1, 2])\n    b[0] = 9\n}\n");
    assert_eq!(
        message,
        "cannot assign to an element of a `Bytes`: it is immutable"
    );
    assert!(hint.contains("BytesBuilder"), "{hint}");
}

#[test]
fn assignment_hints_name_the_declaration_that_fixes_it() {
    let first_diagnostic = |src: &str| {
        let (ast, _) = parse_file(FileId(0), src);
        let checked = colibri_check::check(&ast);
        let d = checked.diagnostics.iter().find(|d| d.is_error()).unwrap();
        (d.message.clone(), d.hint.clone().unwrap_or_default())
    };
    let (m, h) = first_diagnostic("fn main() {\n    let x = 1\n    x = 2\n}\n");
    assert_eq!(m, "cannot assign to the variable `x`, which is not mutable");
    assert_eq!(h, "declare it with `let mut x = ...` to allow changing it");
    // A loop variable is changed by `for mut`, not by a `let mut` that does not exist.
    let (_, h) = first_diagnostic("fn main() {\n    for e in [1, 2] {\n        e = 3\n    }\n}\n");
    assert_eq!(
        h,
        "declare the loop variable with `for mut e in ...` to allow changing it"
    );
    // A constant never changes, and its label does not talk about `mut`.
    let src = "const K = 1\nfn main() {\n    K = 2\n}\n";
    let (ast, _) = parse_file(FileId(0), src);
    let checked = colibri_check::check(&ast);
    let d = &checked.diagnostics[0];
    assert_eq!(
        d.hint.as_deref(),
        Some("constants never change; use `let mut` for a value that does")
    );
    assert_eq!(d.labels[0].1, "`K` is declared here as a constant");
    let src = "fn main() {\n    let x = 1\n    x = 2\n}\n";
    let (ast, _) = parse_file(FileId(0), src);
    let checked = colibri_check::check(&ast);
    let d = checked.diagnostics.iter().find(|d| d.is_error()).unwrap();
    assert_eq!(d.labels[0].1, "`x` is declared here without `mut`");
}

#[test]
fn a_mut_parameter_of_a_function_is_a_local_the_body_may_assign() {
    let src = "fn f(mut q: int) -> int {\n    q += 1\n    return q\n}\n";
    let (ast, parse) = parse_file(FileId(0), src);
    assert!(parse.is_empty(), "{parse:?}");
    let checked = colibri_check::check(&ast);
    assert!(checked.diagnostics.is_empty(), "{:#?}", checked.diagnostics);
    // Without `mut` the same body is still refused.
    let (m, _) = first_diagnostic("fn f(q: int) -> int {\n    q += 1\n    return q\n}\n");
    assert_eq!(m, "cannot assign to the parameter `q`");
}

#[test]
fn a_discarded_const_is_a_script_statement_without_the_loader() {
    for src in ["const _ = 1\nfn main() {}\n", "let _ = 1\nfn main() {}\n"] {
        let (ast, parse) = parse_file(FileId(0), src);
        assert!(parse.is_empty(), "{parse:?}");
        let checked = colibri_check::check(&ast);
        assert!(
            checked.diagnostics.iter().all(|d| !d.is_error()),
            "{src:?}: {:#?}",
            checked.diagnostics
        );
    }
}

#[test]
fn the_closure_built_ins_have_a_body_written_in_colibri() {
    let p = program("fn main() {}\n");
    let listed: Vec<Builtin> = p.builtin_fns.iter().map(|(b, _)| *b).collect();
    for b in [
        Builtin::ListMap,
        Builtin::ListFilter,
        Builtin::ListRetain,
        Builtin::ListAny,
        Builtin::ListAll,
        Builtin::ListFind,
        Builtin::ListFindIndex,
        Builtin::ListFold,
        Builtin::ListForEach,
        Builtin::ListFlatMap,
        Builtin::ListFilterMap,
        Builtin::ListTryMap,
        Builtin::ListSortBy,
        Builtin::ListSortByKey,
        Builtin::ListSortedBy,
        Builtin::ListSortedByKey,
        Builtin::MapExtend,
        Builtin::MapUpdate,
        Builtin::IterFlatMap,
        Builtin::IterFlatMapList,
        Builtin::IterJoin,
        Builtin::OptionMap,
        Builtin::OptionAndThen,
        Builtin::OptionFlatten,
        Builtin::ResultMap,
        Builtin::ResultMapErr,
        Builtin::ResultAndThen,
        Builtin::ResultFlatten,
    ] {
        assert!(listed.contains(&b), "{b:?} has no prelude function");
    }
    for (b, f) in &p.builtin_fns {
        let def = &p.fns[f.0 as usize];
        assert!(def.name.starts_with("__"), "{b:?} -> {}", def.name);
        assert!(def.host.is_none());
        assert!(
            def.body.block.stmts.len() + usize::from(def.body.block.tail.is_some()) > 0,
            "{} has no body",
            def.name
        );
    }
}

#[test]
fn a_program_cannot_call_the_hidden_helpers_of_the_prelude() {
    let (program, messages) = check("fn main() {\n    let xs = [1]\n    xs.__guard()\n}\n");
    assert!(program.is_none());
    assert!(
        messages.iter().any(|m| m.contains("no method `__guard`")),
        "{messages:?}"
    );
}

#[test]
fn a_program_cannot_call_the_prelude_functions_of_the_closure_built_ins() {
    let (program, messages) = check("fn main() {\n    print(__list_map([1], fn(x) => x))\n}\n");
    assert!(program.is_none());
    assert!(
        messages
            .iter()
            .any(|m| m.contains("unknown name `__list_map`")),
        "{messages:?}"
    );
}

#[test]
fn a_program_may_define_functions_named_like_the_prelude_ones() {
    let src = "fn __list_map(a: int) -> int => a\nfn __merge_order(a: int) -> int => a\n\
               fn main() {\n    print(__list_map(1))\n    print(__merge_order(2))\n    print([1].map(fn(x) => x))\n}\n";
    let (program, messages) = check(src);
    assert!(messages.is_empty(), "{messages:?}");
    let program = program.expect("it compiles");
    // The built-in still maps to the prelude's function, not to the program's.
    let (_, f) = program
        .builtin_fns
        .iter()
        .find(|(b, _)| matches!(b, colibri_check::hir::Builtin::ListMap))
        .expect("a function for `map`");
    assert!(colibri_check::is_prelude_span(
        program.fns[f.0 as usize].span
    ));
}

#[test]
fn generic_code_that_reads_no_type_is_not_touched() {
    // Hidden type parameters (`tydesc`) exist only for code that needs them: a plain generic
    // function keeps its parameters, its locals and its closures, and the program has no extra
    // function.
    let p = program(
        "fn id[T](x: T) -> T => x\nfn pair[A, B](a: A, b: B) -> (B, A) => (b, a)\nstruct Box[T] { v: T }\nimpl[T] Box[T] {\n    fn get(self) -> T => self.v\n    fn map[U](self, f: fn(T) -> U) -> U => f(self.v)\n}\nfn main() {\n    let b = Box[int] { v: id(1) }\n    let f = id[int]\n    print(b.map(fn(x: int) => f(x)))\n    print(pair(1, \"a\"))\n}\n",
    );
    let declared = p.fns.iter().filter(|f| f.host.is_none()).count();
    assert!(declared > 0);
    for f in &p.fns {
        assert_eq!(
            f.body.param_count as usize,
            f.sig.params.len(),
            "{}",
            f.name
        );
        assert!(
            f.body.locals.iter().all(|l| !l.name.starts_with('$')),
            "{} has a hidden local",
            f.name
        );
    }
    // `id[int]` stays a plain function value.
    let main = body_of(&p, "main");
    let mut found = false;
    for s in &main.block.stmts {
        if let StmtKind::Let { init, .. } = &s.kind
            && matches!(init.kind, ExprKind::FnRef { .. })
        {
            found = true;
        }
    }
    assert!(found, "`id[int]` is a function reference, not a closure");
}

#[test]
fn the_prelude_iterator_adapter_classes_fill_the_ids_up_to_iter_last_type() {
    use colibri_check::types::{FIRST_USER_TYPE, ITER_LAST_TYPE, ITER_MAP_TYPE, ITER_TAKE_TYPE};
    let p = program("fn main() {}\n");
    let name = |id: u32| p.types[id as usize].name.clone();
    assert_eq!(name(ITER_MAP_TYPE.0), "__IterMap");
    assert_eq!(name(ITER_TAKE_TYPE.0), "__IterTake");
    assert_eq!(name(ITER_TAKE_TYPE.0 + 1), "__IterZip");
    assert_eq!(name(ITER_LAST_TYPE.0), "__IterSkipWhile");
    assert_eq!(ITER_LAST_TYPE.0 + 8, FIRST_USER_TYPE);
    assert_eq!(name(ITER_LAST_TYPE.0 + 1), "Buffer");
    assert_eq!(name(ITER_LAST_TYPE.0 + 2), "Slice");
    assert_eq!(name(ITER_LAST_TYPE.0 + 3), "SliceMut");
    assert_eq!(name(ITER_LAST_TYPE.0 + 4), "Atomic");
    assert_eq!(name(ITER_LAST_TYPE.0 + 5), "ParamValues");
    assert_eq!(name(ITER_LAST_TYPE.0 + 6), "Ring");
    assert_eq!(name(ITER_LAST_TYPE.0 + 7), "BufferSlot");
    // every class between them is an adapter
    for id in ITER_MAP_TYPE.0..=ITER_LAST_TYPE.0 {
        assert!(name(id).starts_with("__Iter"), "{id}: {}", name(id));
    }
}

#[test]
fn ok_err_some_none_fields_and_named_args_typecheck() {
    let src = "\
struct ApiStatus {
    ok: bool
    err: str?
    some: int
    none: bool
}
enum Event {
    Status(ok: bool, err: str?)
}
fn inspect(s: ApiStatus) -> Event {
    let _pair = (s.some, s.none)
    match s {
        ApiStatus { ok: true, err: none, .. } => return Event.Status(ok: true, err: none)
        ApiStatus { ok: true, err: some(msg), .. } => return Event.Status(ok: false, err: some(msg))
        ApiStatus { ok: false, .. } => return Event.Status(ok: false, err: s.err)
    }
}
fn main() {
    let s = ApiStatus { ok: true, err: none, some: 1, none: false }
    let _ev = inspect(s)
}
";
    let (program, messages) = check(src);
    assert!(messages.is_empty(), "{messages:?}");
    assert!(program.is_some());
}

#[test]
fn extended_or_handlers_typecheck_without_unused_warnings() {
    let src = "\
fn load(flag: bool) -> Result[int, str] {
    if flag { return ok(42) } else { return err(\"bad\") }
}
fn default_val(e: str) -> int => e.len()
fn run(flag: bool) -> int {
    let a = load(flag) or |_| { return 0 }
    let b = load(flag) or |e| => default_val(e)
    let c = load(flag) or |_| => 7
    return a + b + c
}
fn main() {
    print(run(true))
}
";
    let (program, messages) = check(src);
    assert!(messages.is_empty(), "{messages:?}");
    assert!(program.is_some());

    // `or |_|` on an Option still rejects with a clear error because Option has no error value.
    let bad_opt = "\
fn maybe() -> int? => none
fn main() {
    let x = maybe() or |_| => 0
    print(x)
}
";
    let (bad_prog, bad_msgs) = check(bad_opt);
    assert!(bad_prog.is_none());
    assert!(
        bad_msgs
            .iter()
            .any(|m| m.contains("`or |_|` needs a `Result`")),
        "{bad_msgs:?}"
    );
}

#[test]
fn import_braced_self_and_self_alias_resolve_module_and_members() {
    use colibri_check::package::{Entry, MemoryFs, load};
    use colibri_syntax::SourceMap;
    use std::path::Path;

    let mut fs = MemoryFs::new();
    fs.insert(
        "app/model.colibri",
        "\
pub struct Point { x: int, y: int }
pub fn origin() -> Point => Point { x: 0, y: 0 }
pub fn helper() -> int => 9
",
    );
    fs.insert(
        "app/other.colibri",
        "\
pub fn value() -> int => 1
",
    );
    fs.insert(
        "app/main.colibri",
        "\
import model.{self, Point}
import other.{self as o, value}

fn main() {
    let p: Point = model.origin()
    let q: model.Point = Point { x: 1, y: value() }
    let n = model.helper() + o.value() + p.x + q.y
    print(n)
}
",
    );
    let mut sources = SourceMap::new();
    let loaded = load(
        &fs,
        &mut sources,
        Entry::File(Path::new("app/main.colibri")),
        &[],
    )
    .expect("loads");
    assert!(!loaded.has_errors(), "{:?}", loaded.diagnostics);
    let inputs = loaded.inputs();
    let host = colibri_check::HostEnv::new();
    let checked = colibri_check::check_modules(
        &inputs,
        &loaded.packages,
        &host,
        colibri_check::DEFAULT_STACK_BUDGET,
    );
    assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
    assert!(checked.program.is_some());
}

#[test]
fn phase_3_3_builtins_typecheck_with_inference_and_checks() {
    let src = "\
struct Item {
    name: str
    score: int
}

fn parse_even(n: int) -> int? {
    if n % 2 == 0 { return some(n / 2) }
    return none
}

fn check_pos(n: int) -> Result[int, str] {
    if n > 0 { return ok(n) }
    return err(\"non-positive\")
}

fn main() {
    // Result.map_err & Result.flatten
    let r1: Result[int, str] = err(404).map_err(fn(code) => \"err:{code}\")
    let r2: Result[Result[int, str], str] = ok(ok(1))
    let r3: Result[int, str] = r2.flatten()
    let r4: Result[int, str] = ok(ok(2)).flatten()
    let r_inferred = err(\"boom\")
    let r5: Result[int, str] = r_inferred.flatten()

    // Option.flatten
    let o1: int?? = some(some(10))
    let o2: int? = o1.flatten()
    let o_inferred = none
    let o3: int? = o_inferred.flatten()

    // List.sorted_by_key, filter_map, try_map
    let items = [Item { name: \"b\", score: 2 }, Item { name: \"a\", score: 1 }]
    let sorted = items.sorted_by_key(fn(it) => it.score)
    let evens: List[int] = [1, 2, 3, 4].filter_map(parse_even)
    let positives: Result[List[int], str] = [1, 2, 3].try_map(check_pos)

    // Map.extend
    let m1 = {\"a\": 1}
    let m2 = {\"b\": 2}
    m1.extend(m2)

    // Bytes.find_from & Bytes.rfind
    let b = \"abcabc\".to_bytes()
    let pat = \"bc\".to_bytes()
    let i1: int? = b.find_from(pat, 2)
    let i2: int? = b.rfind(pat)

    // str.trim_*_matches
    let s1: str = \"--hi--\".trim_matches(\"-\")
    let s2: str = \"--hi--\".trim_start_matches(\"-\")
    let s3: str = \"--hi--\".trim_end_matches(\"-\")

    // int/float/u8/f32 clamp
    let c1: int = 15.clamp(0, 10)
    let c2: float = 1.5.clamp(0.0, 1.0)
    let c3: u8 = u8(200).clamp(u8(10), u8(100))
    let c4: f32 = f32(3.0).clamp(f32(0.0), f32(2.0))

    print(r1)
    print(r3)
    print(r4)
    print(r5)
    print(o2)
    print(o3)
    print(sorted.len())
    print(evens.len())
    print(positives)
    print(m1.len())
    print(i1)
    print(i2)
    print(s1 + s2 + s3)
    print(c1 + int(c3))
    print(c2 + float(c4))
}
";
    let (prog, messages) = check(src);
    assert!(messages.is_empty(), "{messages:?}");
    let prog = prog.expect("program checks");

    // Verify Result.flatten, Option.flatten, Map.extend, etc. resolved to the expected Builtins.
    let main = body_of(&prog, "main");
    let mut calls: Vec<Builtin> = Vec::new();
    fn collect_calls(b: &Block, out: &mut Vec<Builtin>) {
        fn walk_expr(e: &Expr, out: &mut Vec<Builtin>) {
            match &e.kind {
                ExprKind::Call(c) => {
                    if let Callee::Intrinsic(Intrinsic::Builtin(op)) = c.callee {
                        out.push(op);
                    }
                    for arg in &c.args {
                        if let Arg::Value(v) = arg {
                            walk_expr(v, out);
                        }
                    }
                }
                ExprKind::Binary(_, a, b) => {
                    walk_expr(a, out);
                    walk_expr(b, out);
                }
                _ => {}
            }
        }
        for s in &b.stmts {
            match &s.kind {
                StmtKind::Let { init, .. } | StmtKind::Expr(init) => walk_expr(init, out),
                _ => {}
            }
        }
    }
    collect_calls(&main.block, &mut calls);
    for expected in [
        Builtin::ResultMapErr,
        Builtin::ResultFlatten,
        Builtin::OptionFlatten,
        Builtin::ListSortedByKey,
        Builtin::ListFilterMap,
        Builtin::ListTryMap,
        Builtin::MapExtend,
        Builtin::BytesFindFrom,
        Builtin::BytesRFind,
        Builtin::StrTrimMatches,
        Builtin::StrTrimStartMatches,
        Builtin::StrTrimEndMatches,
    ] {
        assert!(
            calls.contains(&expected),
            "missing {expected:?} in {calls:?}"
        );
    }
}

#[test]
fn map_update_char_join_and_iter_flat_map_typecheck_and_reject_invalid() {
    let src = "\
fn expand_iter(n: int) -> Iter[int] => (0..n).iter()
fn expand_list(n: int) -> List[int] => [n, n * 10]

fn main() {
    let m = {:}
    m.update(\"a\", 0, fn(n) => n + 1)
    m.update(key: \"b\", default: 10, f: fn(n) => n + 5)

    let chars: List[char] = ['a', 'b', 'c']
    let s1: str = chars.join(\"-\")
    let s2: str = \"xyz\".chars().join(\"\")

    let a: List[int] = [1, 2].iter().flat_map(fn(n) => (0..n).iter()).to_list()
    let b: List[int] = [1, 2].iter().flat_map(fn(n) => [n, n]).to_list()
    let c: List[int] = [1, 2].iter().flat_map(expand_iter).to_list()
    let d: List[int] = [1, 2].iter().flat_map(expand_list).to_list()
    let e: List[int] = (1..3).flat_map(fn(n) => (0..n).iter()).to_list()
    let f: str = [\"ab\", \"cd\"].iter().flat_map(fn(s) => s.chars()).join(\":\")

    print(\"{s1} {s2} {f}\")
    print(m.len() + a.len() + b.len() + c.len() + d.len() + e.len())
}
";
    let (prog, messages) = check(src);
    assert!(messages.is_empty(), "{messages:?}");
    let prog = prog.expect("program checks");

    let main = body_of(&prog, "main");
    let mut calls: Vec<Builtin> = Vec::new();
    fn collect_calls_all(b: &Block, out: &mut Vec<Builtin>) {
        fn walk_expr(e: &Expr, out: &mut Vec<Builtin>) {
            match &e.kind {
                ExprKind::Call(c) => {
                    if let Callee::Intrinsic(Intrinsic::Builtin(op)) = c.callee {
                        out.push(op);
                    }
                    for arg in &c.args {
                        if let Arg::Value(v) = arg {
                            walk_expr(v, out);
                        }
                    }
                }
                ExprKind::Binary(_, a, b) => {
                    walk_expr(a, out);
                    walk_expr(b, out);
                }
                _ => {}
            }
        }
        for s in &b.stmts {
            match &s.kind {
                StmtKind::Let { init, .. } | StmtKind::Expr(init) => walk_expr(init, out),
                _ => {}
            }
        }
    }
    collect_calls_all(&main.block, &mut calls);
    for expected in [
        Builtin::MapUpdate,
        Builtin::ListJoin,
        Builtin::IterJoin,
        Builtin::IterFlatMap,
        Builtin::IterFlatMapList,
    ] {
        assert!(
            calls.contains(&expected),
            "missing {expected:?} in {calls:?}"
        );
    }

    // Const map cannot be mutated with update.
    let (p, msgs) = check(
        "const M: Map[str, int] = {\"a\": 1}\nfn main() {\n    M.update(\"a\", 0, fn(n) => n + 1)\n}\n",
    );
    assert!(p.is_none());
    assert!(msgs.iter().any(|m| m.contains("constant")), "{msgs:?}");

    // Map.update rejects mismatched default or closure type.
    let (p, msgs) = check(
        "fn main() {\n    let m: Map[str, int] = {:}\n    m.update(\"a\", \"bad\", fn(n) => n)\n}\n",
    );
    assert!(p.is_none());
    assert!(
        msgs.iter()
            .any(|m| m.contains("expected `int`, found `str`")),
        "{msgs:?}"
    );

    // List[int].join and Iter[int].join still fail with the expected message.
    let (p, msgs) = check("fn main() {\n    let _ = [1, 2].join(\",\")\n}\n");
    assert!(p.is_none());
    assert!(
        msgs.iter()
            .any(|m| m.contains("`join` needs a list of `str`, but this is a list of `{integer}`")),
        "{msgs:?}"
    );
    let (p, msgs) = check(
        "fn main() {\n    let xs: List[int] = [1, 2]\n    let _ = xs.iter().join(\",\")\n}\n",
    );
    assert!(p.is_none());
    assert!(
        msgs.iter()
            .any(|m| m
                .contains("`join` needs an iterator of `str`, but this is an iterator of `int`")),
        "{msgs:?}"
    );

    // Iter.flat_map rejects callbacks returning neither List[U] nor Iter[U].
    let (p, msgs) =
        check("fn main() {\n    let _ = [1, 2].iter().flat_map(fn(x) => x + 1).to_list()\n}\n");
    assert!(p.is_none());
    assert!(
        msgs.iter()
            .any(|m| m.contains("returning `List[U]` or `Iter[U]`")),
        "{msgs:?}"
    );
    let (p, msgs) = check("fn main() {\n    let _ = [1, 2].iter().flat_map(42).to_list()\n}\n");
    assert!(p.is_none());
    assert!(
        msgs.iter()
            .any(|m| m.contains("`flat_map` needs a function")),
        "{msgs:?}"
    );
}

#[test]
fn flatten_and_map_extend_and_sorted_by_key_reject_invalid_types() {
    // Non-nested Result cannot call flatten.
    let (ast, parse_diags) = parse_file(
        FileId(0),
        "fn main() {\n    let r: Result[int, str] = ok(1)\n    print(r.flatten())\n}\n",
    );
    assert!(parse_diags.is_empty(), "{parse_diags:?}");
    let checked = colibri_check::check(&ast);
    assert!(checked.program.is_none());
    assert!(
        checked
            .diagnostics
            .iter()
            .any(|d| d.message.contains("no method `flatten`")
                && d.hint
                    .as_deref()
                    .is_some_and(|h| h.contains("nested results"))),
        "{:?}",
        checked.diagnostics
    );

    // Mismatched Result error types cannot flatten.
    let (p, msgs) = check(
        "fn main() {\n    let inner: Result[int, int] = ok(1)\n    let outer: Result[Result[int, int], str] = ok(inner)\n    print(outer.flatten())\n}\n",
    );
    assert!(p.is_none());
    assert!(
        msgs.iter().any(|m| m.contains("matching error types")),
        "{msgs:?}"
    );

    // Non-nested Option cannot call flatten.
    let (ast, parse_diags) = parse_file(
        FileId(0),
        "fn main() {\n    let o: int? = some(1)\n    print(o.flatten())\n}\n",
    );
    assert!(parse_diags.is_empty(), "{parse_diags:?}");
    let checked = colibri_check::check(&ast);
    assert!(checked.program.is_none());
    assert!(
        checked
            .diagnostics
            .iter()
            .any(|d| d.message.contains("no method `flatten`")
                && d.hint
                    .as_deref()
                    .is_some_and(|h| h.contains("nested optionals"))),
        "{:?}",
        checked.diagnostics
    );

    // Const map cannot be mutated with extend.
    let (p, msgs) =
        check("const M: Map[str, int] = {\"a\": 1}\nfn main() {\n    M.extend({\"b\": 2})\n}\n");
    assert!(p.is_none());
    assert!(msgs.iter().any(|m| m.contains("constant")), "{msgs:?}");

    // sorted_by_key requires Ord key.
    let (p, msgs) = check(
        "struct NoOrd { xs: List[int] }\nfn main() {\n    let xs = [1, 2]\n    print(xs.sorted_by_key(fn(n) => NoOrd { xs: [n] }))\n}\n",
    );
    assert!(p.is_none());
    assert!(
        msgs.iter().any(|m| m.contains("ordered with `<`")),
        "{msgs:?}"
    );
}

#[test]
fn direct_closure_field_calls_work_and_methods_take_precedence() {
    let src = "\
interface Runnable {
    fn run(self, x: int) -> int
}

struct Worker {
    cb: fn(int) -> int
}

impl Worker {
    fn invoke(self, x: int) -> int => self.cb(x)
}

class Sender {
    send: fn(str) -> int
}

impl Sender {
    fn emit(self, out: str) -> int => self.send(out)
}

struct Router {
    handler: fn(str) -> int
}

struct Holder[T] {
    cb: T
}

struct ShadowInherent {
    ping: fn(int) -> int
}

impl ShadowInherent {
    fn ping(self, x: int) -> int => x + 100
}

struct ShadowIface {
    run: fn(int) -> int
}

impl Runnable for ShadowIface {
    fn run(self, x: int) -> int => x + 200
}

fn main() {
    let w = Worker { cb: fn(x: int) => x * 2 }
    let s = Sender { send: fn(msg: str) => msg.len() }
    let r = Router { handler: fn(req: str) => req.len() + 1 }
    let h = Holder { cb: fn(x: int) => x + 1 }
    let si = ShadowInherent { ping: fn(x: int) => x }
    let sf = ShadowIface { run: fn(x: int) => x }

    let a: int = w.invoke(21)
    let b: int = s.emit(\"hi\")
    let c: int = r.handler(\"req\")
    let d: int = h.cb(42)
    let e: int = si.ping(1)
    let f: int = sf.run(2)
    print(a + b + c + d + e + f)
}
";
    let p = program(src);

    // `self.cb(x)` in Worker.invoke lowers to `Callee::Value` with field read as arg 0.
    let invoke = body_of(&p, "Worker.invoke");
    let ExprKind::Call(call) = &tail(&invoke).kind else {
        panic!("expected call in Worker.invoke");
    };
    assert_eq!(call.callee, Callee::Value);
    assert!(matches!(
        &call.args[0],
        Arg::Value(Expr { kind: ExprKind::Read(place), .. })
            if place.path == [ValueProj::Field(FieldIdx(0))]
    ));

    // `self.send(out)` in Sender.emit lowers to `Callee::Value` with `ClassField` read as arg 0.
    let emit = body_of(&p, "Sender.emit");
    let ExprKind::Call(call) = &tail(&emit).kind else {
        panic!("expected call in Sender.emit");
    };
    assert_eq!(call.callee, Callee::Value);
    assert!(matches!(
        &call.args[0],
        Arg::Value(Expr { kind: ExprKind::Read(place), .. })
            if matches!(place.anchor, Anchor::ClassField(_, FieldIdx(0)))
    ));

    // In `main`, `r.handler("req")` and `h.cb(42)` lower to `Callee::Value`, while
    // `si.ping(1)` and `sf.run(2)` call the inherent / interface methods (`Callee::Fn`).
    let main = body_of(&p, "main");
    let callees: Vec<&Callee> = main
        .block
        .stmts
        .iter()
        .filter_map(|st| match &st.kind {
            StmtKind::Let {
                init:
                    Expr {
                        kind: ExprKind::Call(c),
                        ..
                    },
                ..
            } => Some(&c.callee),
            _ => None,
        })
        .collect();
    assert_eq!(callees.len(), 6, "{callees:?}");
    assert!(matches!(callees[0], Callee::Fn(_))); // w.invoke
    assert!(matches!(callees[1], Callee::Fn(_))); // s.emit
    assert_eq!(*callees[2], Callee::Value); // r.handler
    assert_eq!(*callees[3], Callee::Value); // h.cb
    assert!(matches!(callees[4], Callee::Fn(_))); // si.ping (inherent beats field)
    assert!(matches!(callees[5], Callee::Fn(_))); // sf.run (interface beats field)
}

#[test]
fn direct_closure_field_calls_respect_private_field_visibility() {
    use colibri_check::package::{Entry, MemoryFs, load};
    use colibri_syntax::SourceMap;
    use std::path::Path;

    let mut fs = MemoryFs::new();
    fs.insert("dep/colibri.toml", "[package]\nname = \"dep\"\n");
    fs.insert(
        "dep/lib.colibri",
        "\
pub struct Router {
    handler: fn(int) -> int
    pub pub_handler: fn(int) -> int
}

pub fn make_router() -> Router => Router {
    handler: fn(x: int) => x + 1,
    pub_handler: fn(x: int) => x + 2,
}
",
    );
    fs.insert(
        "app/colibri.toml",
        "[package]\nname = \"app\"\n[dependencies]\ndep = { path = \"../dep\" }\n",
    );
    fs.insert(
        "app/main.colibri",
        "\
import dep

fn main() {
    let r = dep.make_router()
    let ok_val = r.pub_handler(10)
    let bad_val = r.handler(10)
    print(ok_val + bad_val)
}
",
    );

    let mut sources = SourceMap::new();
    let loaded = load(
        &fs,
        &mut sources,
        Entry::File(Path::new("app/main.colibri")),
        &[],
    )
    .expect("loads");
    assert!(!loaded.has_errors(), "{:?}", loaded.diagnostics);
    let inputs = loaded.inputs();
    let host = colibri_check::HostEnv::new();
    let checked = colibri_check::check_modules(
        &inputs,
        &loaded.packages,
        &host,
        colibri_check::DEFAULT_STACK_BUDGET,
    );
    assert!(checked.program.is_none());
    let errors: Vec<&str> = checked
        .diagnostics
        .iter()
        .filter(|d| d.is_error())
        .map(|d| d.message.as_str())
        .collect();
    assert_eq!(
        errors,
        ["the field `handler` of `Router` is private to the package `dep`"],
        "{errors:?}"
    );
}

#[test]
fn prelude_testing_helpers_typecheck_and_reject_invalid_args() {
    let src = "\
fn main() {
    assert_ne(1, 2)
    assert_ne(\"a\", \"b\", \"must differ\")
    assert_ne(1, 2, message: \"must differ\")

    let r_ok1: Result[int, str] = ok(42)
    let r_ok2: Result[str, str] = ok(\"hi\")
    let r_ok3: Result[int, str] = ok(7)
    let v: int = assert_ok(r_ok1)
    let v2: str = assert_ok(r_ok2, \"expected ok\")
    let v3: int = assert_ok(r_ok3, message: \"expected ok\")

    let r_err1: Result[int, str] = err(\"boom\")
    let r_err2: Result[str, int] = err(404)
    let r_err3: Result[int, str] = err(\"x\")
    let e: str = assert_err(r_err1)
    let e2: int = assert_err(r_err2, \"expected err\")
    let e3: str = assert_err(r_err3, message: \"expected err\")

    assert_near(1.0, 1.0000001)
    assert_near(1.0, 1.05, 0.1)
    assert_near(1.0, 1.05, eps: 0.1, message: \"close\")
    assert_near(1.0, 1.0000001, message: \"close\")

    print(v + v3 + e2)
    print(v2 + e + e3)
}
";
    let p = program(src);
    let main = body_of(&p, "main");
    let mut prelude_calls = Vec::new();
    for st in &main.block.stmts {
        let expr = match &st.kind {
            StmtKind::Expr(e) | StmtKind::Let { init: e, .. } => e,
            _ => continue,
        };
        if let ExprKind::Call(c) = &expr.kind
            && let Callee::Fn(f) = c.callee
        {
            let fdef = &p.fns[f.0 as usize];
            if colibri_check::is_prelude_span(fdef.span) {
                prelude_calls.push(fdef.name.as_str());
            }
        }
    }
    assert!(prelude_calls.contains(&"assert_ne"), "{prelude_calls:?}");
    assert!(prelude_calls.contains(&"assert_ok"), "{prelude_calls:?}");
    assert!(prelude_calls.contains(&"assert_err"), "{prelude_calls:?}");
    assert!(prelude_calls.contains(&"assert_near"), "{prelude_calls:?}");

    // Negative cases: non-Eq for assert_ne, non-Result for assert_ok/err, non-float for assert_near.
    let (bad, msgs) = check(
        "struct NoEq { f: fn() }\nfn main() {\n    let a = NoEq { f: fn() {} }\n    assert_ne(a, a)\n}\n",
    );
    assert!(bad.is_none());
    assert!(msgs.iter().any(|m| m.contains("Eq")), "{msgs:?}");

    let (bad, msgs) = check("fn main() {\n    let _ = assert_ok(1)\n}\n");
    assert!(bad.is_none());
    assert!(msgs.iter().any(|m| m.contains("Result")), "{msgs:?}");

    let (bad, msgs) = check("fn main() {\n    let _ = assert_err(1)\n}\n");
    assert!(bad.is_none());
    assert!(msgs.iter().any(|m| m.contains("Result")), "{msgs:?}");

    let (bad, msgs) = check("fn main() {\n    assert_near(\"a\", \"b\")\n}\n");
    assert!(bad.is_none());
    assert!(msgs.iter().any(|m| m.contains("float")), "{msgs:?}");
}
