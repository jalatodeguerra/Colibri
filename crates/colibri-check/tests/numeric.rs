//! The numeric tower in the checker's output: operators carry their type, literals are
//! resolved and checked, and mistakes come with the hint DESIGN §5.1 promises.

use colibri_check::hir::*;
use colibri_check::types::{IntTy, Ty};
use colibri_syntax::{FileId, parse_file};

fn check(src: &str) -> (Option<Program>, Vec<(String, Option<String>)>) {
    let (ast, parse_diags) = parse_file(FileId(0), src);
    assert!(parse_diags.is_empty(), "{parse_diags:?}");
    let checked = colibri_check::check(&ast);
    let diags = checked
        .diagnostics
        .iter()
        .map(|d| (d.message.clone(), d.hint.clone()))
        .collect();
    (checked.program, diags)
}

fn program(src: &str) -> Program {
    let (program, diags) = check(src);
    program.unwrap_or_else(|| panic!("expected no errors, got {diags:?}"))
}

/// The first error's message and hint.
fn first_error(src: &str) -> (String, String) {
    let (program, diags) = check(src);
    assert!(program.is_none(), "expected an error");
    let (message, hint) = diags.into_iter().next().expect("a diagnostic");
    (message, hint.unwrap_or_default())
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
fn arithmetic_names_its_width() {
    let p = program(
        "fn a(x: u8, y: u8) -> u8 => x + y\nfn b(x: i32) -> i32 => x * 2\nfn c(x: u64) -> u64 => x / 3\nfn d(x: f32) -> f32 => x - 1\n",
    );
    let op = |name: &str| match tail(&body_of(&p, name)).kind {
        ExprKind::Binary(op, ..) => op,
        ref other => panic!("{other:?}"),
    };
    assert_eq!(op("a"), BinOp::Arith(ArithOp::Add, Num::Int(IntTy::U8)));
    assert_eq!(op("b"), BinOp::Arith(ArithOp::Mul, Num::Int(IntTy::I32)));
    assert_eq!(op("c"), BinOp::Arith(ArithOp::Div, Num::Int(IntTy::U64)));
    assert_eq!(op("d"), BinOp::Arith(ArithOp::Sub, Num::F32));
}

#[test]
fn bitwise_operators_name_the_type_of_the_left_operand() {
    let p = program(
        "fn a(x: u8, y: u8) -> u8 => x & y\nfn b(x: i16, n: u8) -> i16 => x << n\nfn c(x: u64) -> u64 => ~x\nfn d(x: i32) -> bool => x & 1 == 0\n",
    );
    assert!(matches!(
        tail(&body_of(&p, "a")).kind,
        ExprKind::Binary(BinOp::Bit(BitOp::And, IntTy::U8), ..)
    ));
    assert!(matches!(
        tail(&body_of(&p, "b")).kind,
        ExprKind::Binary(BinOp::Bit(BitOp::Shl, IntTy::I16), ..)
    ));
    assert!(matches!(
        tail(&body_of(&p, "c")).kind,
        ExprKind::Unary(UnOp::BitNot(IntTy::U64), _)
    ));
    // `&` binds tighter than `==`.
    let body = body_of(&p, "d");
    let ExprKind::Binary(BinOp::Cmp(CmpOp::Eq, Operand::Int(IntTy::I32)), lhs, _) =
        &tail(&body).kind
    else {
        panic!("expected a comparison");
    };
    assert!(matches!(
        lhs.kind,
        ExprKind::Binary(BinOp::Bit(BitOp::And, IntTy::I32), ..)
    ));
}

#[test]
fn literals_take_the_type_they_are_used_as() {
    let p = program(
        "fn a() -> u8 => 255\nfn b() -> f32 => 3\nfn c() -> u64 => 18446744073709551615\nfn d() -> i8 => -128\nfn e() -> f32 => 0.5\n",
    );
    assert!(matches!(
        tail(&body_of(&p, "a")).kind,
        ExprKind::Lit(Lit::Int(255))
    ));
    assert!(matches!(tail(&body_of(&p, "b")).kind, ExprKind::Lit(Lit::F32(x)) if x == 3.0));
    assert!(matches!(
        tail(&body_of(&p, "c")).kind,
        ExprKind::Lit(Lit::U64(u64::MAX))
    ));
    assert!(matches!(
        tail(&body_of(&p, "d")).kind,
        ExprKind::Lit(Lit::Int(-128))
    ));
    assert!(matches!(tail(&body_of(&p, "e")).kind, ExprKind::Lit(Lit::F32(x)) if x == 0.5));
    assert_eq!(tail(&body_of(&p, "b")).ty, Ty::F32);
}

#[test]
fn f32_widens_through_an_explicit_coercion() {
    let p = program("fn a(x: f32) -> float => x\nfn b(x: f32, y: float) -> float => x * y\n");
    assert!(matches!(
        tail(&body_of(&p, "a")).kind,
        ExprKind::Coerce(_, Coercion::F32ToFloat)
    ));
    let body = body_of(&p, "b");
    let ExprKind::Binary(BinOp::Arith(ArithOp::Mul, Num::Float), l, _) = &tail(&body).kind else {
        panic!("expected a float multiplication");
    };
    assert!(matches!(l.kind, ExprKind::Coerce(_, Coercion::F32ToFloat)));
}

#[test]
fn f32_arithmetic_is_not_widened_before_it_runs() {
    // `a * b` is an `f32` product that widens afterwards, not a `float` product.
    let p = program("fn f(a: f32, b: f32) -> float => a * b\n");
    let body = body_of(&p, "f");
    let ExprKind::Coerce(inner, Coercion::F32ToFloat) = &tail(&body).kind else {
        panic!("expected a widening of the product");
    };
    assert!(matches!(
        inner.kind,
        ExprKind::Binary(BinOp::Arith(ArithOp::Mul, Num::F32), ..)
    ));
}

#[test]
fn conversion_calls_name_both_types() {
    let p = program("fn f(x: i32) -> u8 => u8(x)\nfn g(x: f32) -> int => int(x)\n");
    let body = body_of(&p, "f");
    let ExprKind::Call(call) = &tail(&body).kind else {
        panic!("expected a call");
    };
    assert_eq!(
        call.callee,
        Callee::Intrinsic(Intrinsic::Convert {
            from: Num::Int(IntTy::I32),
            to: Num::Int(IntTy::U8)
        })
    );
    let body = body_of(&p, "g");
    let ExprKind::Call(call) = &tail(&body).kind else {
        panic!("expected a call");
    };
    assert_eq!(
        call.callee,
        Callee::Intrinsic(Intrinsic::Convert {
            from: Num::F32,
            to: Num::INT
        })
    );
}

#[test]
fn constants_are_literals_of_their_type() {
    let p = program("fn f() -> u8 => u8.MAX\nfn g() -> i64 => int.MIN\nfn h() -> u64 => u64.MAX\n");
    assert!(matches!(
        tail(&body_of(&p, "f")).kind,
        ExprKind::Lit(Lit::Int(255))
    ));
    assert!(matches!(
        tail(&body_of(&p, "g")).kind,
        ExprKind::Lit(Lit::Int(i64::MIN))
    ));
    assert!(matches!(
        tail(&body_of(&p, "h")).kind,
        ExprKind::Lit(Lit::U64(u64::MAX))
    ));
}

#[test]
fn bool_operands_of_bitwise_operators_point_to_the_logical_ones() {
    let (message, hint) = first_error("fn f(a: bool, b: bool) -> bool => a & b\n");
    assert_eq!(message, "`&` cannot be applied to a value of type `bool`");
    assert!(hint.contains("`&&`"), "{hint}");
    let (_, hint) = first_error("fn f(a: bool, b: bool) -> bool => a | b\n");
    assert!(hint.contains("`||`"), "{hint}");
    let (_, hint) = first_error("fn f(a: bool, b: bool) -> bool => a ^ b\n");
    assert!(hint.contains("`!=`"), "{hint}");
    let (_, hint) = first_error("fn f(a: bool) -> bool => ~a\n");
    assert!(hint.contains("`!`"), "{hint}");
}

#[test]
fn float_does_not_narrow_to_f32_and_the_hint_names_the_conversion() {
    let (message, hint) = first_error("fn f(x: float) -> f32 => x\n");
    assert_eq!(message, "expected `f32`, found `float`");
    assert!(hint.contains("f32(x)"), "{hint}");
    let (message, hint) = first_error("fn f(x: int) -> u8 => x\n");
    assert_eq!(message, "expected `u8`, found `int`");
    assert!(hint.contains("u8(x)"), "{hint}");
}

#[test]
fn mixing_number_types_in_an_operator_explains_the_rule() {
    let (message, hint) = first_error("fn f(a: u8, b: i32) -> bool => a == b\n");
    assert_eq!(message, "cannot apply `==` to `u8` and `i32`");
    assert!(hint.contains("only `f32` widens to `float`"), "{hint}");
}

#[test]
fn literal_errors_say_what_the_type_holds() {
    let (message, hint) = first_error("fn f() -> u8 => 256\n");
    assert_eq!(message, "literal 256 does not fit in `u8`");
    assert_eq!(hint, "`u8` holds 0 to 255");
    let (message, _) = first_error("fn f() -> i8 => -129\n");
    assert_eq!(message, "literal -129 does not fit in `i8`");
    let (message, _) = first_error("fn f() -> int => 18446744073709551615\n");
    assert_eq!(
        message,
        "literal 18446744073709551615 does not fit in `int`"
    );
}

#[test]
fn as_numeric_conversions_point_to_the_call_form() {
    let (message, hint) = first_error("fn f(x: int) -> u8 => x as u8\n");
    assert_eq!(message, "cannot convert to `u8` with `as`");
    assert!(hint.contains("u8(x)"), "{hint}");
}

#[test]
fn i64_is_int_and_f64_is_float() {
    let p = program("fn f(a: i64, b: f64) -> (int, float) => (a, b)\n");
    let id = p.fn_by_name("f").unwrap();
    let sig = &p.fns[id.0 as usize].sig;
    assert_eq!(sig.params, [Ty::INT, Ty::Float]);
}

#[test]
fn converting_text_points_at_the_parse_function_then_the_narrow_type() {
    for (src, parse, then) in [
        (
            "fn main() { let _a = f32(\"2.5\") }",
            "str.parse_float",
            true,
        ),
        ("fn main() { let _a = i32(\"2\") }", "str.parse_int", true),
        (
            "fn main() { let _a = float(\"2.5\") }",
            "str.parse_float",
            false,
        ),
        ("fn main() { let _a = int(\"2\") }", "str.parse_int", false),
    ] {
        let (_, hint) = first_error(src);
        assert!(hint.contains(parse), "{src}: {hint}");
        assert_eq!(hint.contains(", then `"), then, "{src}: {hint}");
    }
}

/// The intrinsic a function with an `=>` body is a call of.
fn math_call(p: &Program, name: &str) -> (MathFn, usize) {
    let body = body_of(p, name);
    let ExprKind::Call(call) = &tail(&body).kind else {
        panic!("{name}: a call");
    };
    match call.callee {
        Callee::Intrinsic(Intrinsic::Math(f)) => (f, call.args.len()),
        ref other => panic!("{name}: {other:?}"),
    }
}

#[test]
fn float_math_methods_are_the_math_intrinsic_with_the_receiver_first() {
    let p = program(
        "fn a(x: float) -> float => x.sin()\nfn b(y: float, x: float) -> float => y.atan2(x)\nfn c(x: float) -> float => x.pow(2.5)\nfn d(x: float) -> float => x.trunc()\nfn e(x: float) -> float => x.hypot(1.0)\nfn f(x: float) -> float => x.ln()\n",
    );
    assert_eq!(math_call(&p, "a"), (MathFn::Sin, 1));
    assert_eq!(math_call(&p, "b"), (MathFn::Atan2, 2));
    assert_eq!(math_call(&p, "c"), (MathFn::Pow, 2));
    assert_eq!(math_call(&p, "d"), (MathFn::Trunc, 1));
    assert_eq!(math_call(&p, "e"), (MathFn::Hypot, 2));
    assert_eq!(math_call(&p, "f"), (MathFn::Ln, 1));
    // The receiver is the first argument, the other operand the second.
    let body = body_of(&p, "b");
    let ExprKind::Call(call) = &tail(&body).kind else {
        panic!("a call");
    };
    let names: Vec<_> = call
        .args
        .iter()
        .map(|a| match a {
            Arg::Value(Expr {
                kind: ExprKind::Read(place),
                ..
            }) => format!("{:?}", place.anchor),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(names.len(), 2);
    assert_ne!(names[0], names[1]);
    assert_eq!(tail(&body_of(&p, "a")).ty, Ty::Float);
}

#[test]
fn every_math_function_is_a_float_method_of_its_own_name() {
    for f in MathFn::ALL {
        let args = if f.arity() == 2 { "1.0" } else { "" };
        let src = format!("fn a(x: float) -> float => x.{}({args})\n", f.name());
        let p = program(&src);
        assert_eq!(math_call(&p, "a"), (f, f.arity()), "{src}");
    }
}

#[test]
fn math_methods_are_for_float_only() {
    let (message, hint) = first_error("fn a(x: f32) -> f32 => x.sin()\n");
    assert!(message.contains("`f32` has no method `sin`"), "{message}");
    assert!(!hint.is_empty());
    let (message, _) = first_error("fn a(x: int) -> int => x.sin()\n");
    assert!(message.contains("`int` has no method `sin`"), "{message}");
    // Integers keep their own `pow`.
    let p = program("fn a(x: int) -> int => x.pow(2)\n");
    assert!(matches!(
        &tail(&body_of(&p, "a")).kind,
        ExprKind::Call(c) if matches!(c.callee, Callee::Intrinsic(Intrinsic::NumMethod(NumMethod::Pow, _)))
    ));
}

#[test]
fn math_methods_check_their_arguments() {
    let (message, _) = first_error("fn a(x: float) -> float => x.sin(1.0)\n");
    assert!(message.contains("sin"), "{message}");
    let (message, _) = first_error("fn a(x: float) -> float => x.pow()\n");
    assert!(message.contains("pow"), "{message}");
    let (message, _) = first_error("fn a(x: float, n: int) -> float => x.pow(n)\n");
    assert!(message.contains("float"), "{message}");
    let (message, hint) = first_error("fn a(x: float) -> float => x.sine()\n");
    assert!(message.contains("no method `sine`"), "{message}");
    assert!(hint.contains("did you mean `sin`"), "{hint}");
}

/// The operand of a binary math method is named as in the `math` module (`atan2(y, x)`,
/// `pow(x, y)`, `hypot(x, y)`), so a named argument reads the same in both forms.
#[test]
fn binary_math_methods_name_their_operand_as_the_math_module_does() {
    let p = program(
        "fn a(y: float, x: float) -> float => y.atan2(x: x)\nfn b(x: float) -> float => x.pow(y: 2.0)\nfn c(x: float) -> float => x.hypot(y: 1.0)\n",
    );
    assert_eq!(math_call(&p, "a"), (MathFn::Atan2, 2));
    assert_eq!(math_call(&p, "b"), (MathFn::Pow, 2));
    assert_eq!(math_call(&p, "c"), (MathFn::Hypot, 2));
    let (message, hint) = first_error("fn a(y: float) -> float => y.atan2(y: 1.0)\n");
    assert!(message.contains("no parameter named `y`"), "{message}");
    assert!(hint.contains("its parameters are: x"), "{hint}");
}
