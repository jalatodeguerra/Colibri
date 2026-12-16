//! `Buffer[T]` in the checker (real-time design §3): the element types, the constructor, the
//! element place, the methods, and what a buffer is not (iterable, ordered).

use colibri_check::hir::*;
use colibri_check::types::{BUFFER_TYPE, IntTy, Ty};
use colibri_syntax::{FileId, parse_file};

struct Found {
    program: Option<Program>,
    errors: Vec<(String, Option<String>)>,
}

fn check(src: &str) -> Found {
    let (ast, parse) = parse_file(FileId(0), src);
    assert!(parse.is_empty(), "{parse:?}");
    let checked = colibri_check::check(&ast);
    let errors = checked
        .diagnostics
        .iter()
        .filter(|d| d.severity == colibri_syntax::Severity::Error)
        .map(|d| (d.message.clone(), d.hint.clone()))
        .collect();
    Found {
        program: checked.program,
        errors,
    }
}

fn program(src: &str) -> Program {
    let found = check(src);
    found
        .program
        .unwrap_or_else(|| panic!("expected no errors, got {:?}", found.errors))
}

/// The one error of a program that has exactly one.
fn error(src: &str) -> (String, String) {
    let found = check(src);
    assert!(found.program.is_none(), "expected an error");
    assert_eq!(found.errors.len(), 1, "{:?}", found.errors);
    let (message, hint) = found.errors.into_iter().next().unwrap();
    (message, hint.unwrap_or_default())
}

fn body_of(p: &Program, name: &str) -> std::rc::Rc<Body> {
    let id = p.fn_by_name(name).expect("function exists");
    std::rc::Rc::clone(&p.fns[id.0 as usize].body)
}

/// Every expression in the body of `f`, outer ones first.
fn exprs(p: &Program, f: &str) -> Vec<Expr> {
    fn walk(e: &Expr, out: &mut Vec<Expr>) {
        out.push(e.clone());
        match &e.kind {
            ExprKind::Read(place) => walk_place(place, out),
            ExprKind::Coerce(inner, _) => walk(inner, out),
            ExprKind::Binary(_, a, b) => {
                walk(a, out);
                walk(b, out);
            }
            ExprKind::Call(c) => {
                for a in &c.args {
                    if let Arg::Value(v) = a {
                        walk(v, out);
                    }
                }
            }
            _ => {}
        }
    }
    fn walk_place(p: &Place, out: &mut Vec<Expr>) {
        if let Anchor::BufElem(b, i) = &p.anchor {
            walk(b, out);
            walk(i, out);
        }
    }
    let body = body_of(p, f);
    let mut out = Vec::new();
    for s in &body.block.stmts {
        match &s.kind {
            StmtKind::Let { init, .. } => walk(init, &mut out),
            StmtKind::Expr(e) => walk(e, &mut out),
            StmtKind::Assign { place, rhs, .. } => {
                walk_place(place, &mut out);
                walk(rhs, &mut out);
            }
            _ => {}
        }
    }
    if let Some(t) = &body.block.tail {
        walk(t, &mut out);
    }
    out
}

// ---- the element types ----

#[test]
fn the_five_element_types_are_accepted() {
    for t in ["f32", "float", "i32", "int", "u8", "f64", "i64"] {
        program(&format!(
            "fn make() -> Buffer[{t}] => Buffer[{t}](8)\nfn main() {{ let b: Buffer[{t}] = make()\n let n = b.len() }}\n"
        ));
    }
}

#[test]
fn any_other_element_type_is_refused_with_the_list_of_those_allowed() {
    for t in [
        "str",
        "bool",
        "char",
        "u16",
        "u32",
        "u64",
        "i8",
        "i16",
        "Bytes",
        "List[int]",
    ] {
        let (message, hint) = error(&format!("fn f(b: Buffer[{t}]) {{}}\n"));
        assert!(
            message.starts_with("a `Buffer` cannot hold `"),
            "{t}: {message}"
        );
        for ok in ["`f32`", "`float`", "`i32`", "`int`", "`u8`"] {
            assert!(hint.contains(ok), "{t}: {hint}");
        }
    }
    // The constructor says it once, at the type.
    let (message, _) = error("fn main() { let b = Buffer[str](3)\n print(b.len()) }\n");
    assert_eq!(
        message,
        "a `Buffer` cannot hold `str`: its elements are numbers"
    );
    // So does a class or a user type.
    let (message, _) =
        error("struct P { x: int }\nfn main() { let b = Buffer[P](3)\n print(b.len()) }\n");
    assert!(message.contains("cannot hold `P`"), "{message}");
}

#[test]
fn a_type_parameter_is_not_an_element_type() {
    let (message, _) = error("fn first[T](b: Buffer[T]) {}\n");
    assert_eq!(
        message,
        "a `Buffer` cannot hold `T`: its elements are numbers"
    );
}

#[test]
fn the_type_takes_exactly_one_argument() {
    let (message, _) = error("fn f(b: Buffer) {}\n");
    assert!(
        message.contains("`Buffer` takes 1 type argument"),
        "{message}"
    );
    let (message, _) = error("fn f(b: Buffer[int, int]) {}\n");
    assert!(
        message.contains("`Buffer` takes 1 type argument"),
        "{message}"
    );
}

#[test]
fn the_name_is_reserved_like_the_other_prelude_classes() {
    let (message, _) = error("class Buffer { x: int }\nfn main() {}\n");
    assert_eq!(
        message,
        "`Buffer` is a built-in type and cannot be redefined"
    );
    let (message, _) = error("struct Buffer { x: int }\nfn main() {}\n");
    assert_eq!(
        message,
        "`Buffer` is a built-in type and cannot be redefined"
    );
}

#[test]
fn the_prelude_class_has_its_own_id_after_the_iterator_adapters() {
    let p = program("fn main() {}\n");
    assert_eq!(p.types[BUFFER_TYPE.0 as usize].name, "Buffer");
    assert_eq!(p.types[BUFFER_TYPE.0 as usize].params.len(), 1);
    // `Slice` and `SliceMut` follow it (the lent views, see tests/slice.rs), then `Ring` and
    // `BufferSlot`.
    assert_eq!(BUFFER_TYPE.0 + 7, colibri_check::types::FIRST_USER_TYPE);
}

// ---- the constructor ----

#[test]
fn the_constructor_names_the_element_type_to_the_runtime() {
    let p = program(
        "fn main() {\n let a = Buffer[f32](1)\n let b = Buffer[float](1)\n let c = Buffer[i32](1)\n let d = Buffer[int](1)\n let e = Buffer[u8](1)\n print(a.len() + b.len() + c.len() + d.len() + e.len())\n}\n",
    );
    let body = body_of(&p, "main");
    let mut codes = Vec::new();
    for s in &body.block.stmts {
        let StmtKind::Let { init, .. } = &s.kind else {
            continue;
        };
        let ExprKind::Call(call) = &init.kind else {
            panic!("{init:?}")
        };
        assert_eq!(call.callee, Callee::builtin(Builtin::BufNew));
        let [Arg::Value(len), Arg::Value(kind)] = call.args.as_slice() else {
            panic!("{call:?}")
        };
        assert!(matches!(len.kind, ExprKind::Lit(Lit::Int(1))));
        let ExprKind::Lit(Lit::Int(code)) = kind.kind else {
            panic!("{kind:?}")
        };
        codes.push(code);
    }
    // f32, float, i32, int, u8
    assert_eq!(codes, [0, 1, 2, 3, 4]);
}

#[test]
fn the_constructor_takes_one_int_length() {
    program(
        "fn main() { let n = 4\n let b = Buffer[float](n * 2)\n let c = Buffer[float](len: 3)\n print(b.len() + c.len()) }\n",
    );
    let (m, hint) = error("fn main() { let b = Buffer[float]()\n print(b.len()) }\n");
    assert!(m.contains("takes one argument"), "{m}");
    assert!(hint.contains("Buffer[float](256)"), "{hint}");
    let (m, _) = error("fn main() { let b = Buffer[float](1, 2)\n print(b.len()) }\n");
    assert!(m.contains("takes one argument"), "{m}");
    let (m, _) = error("fn main() { let b = Buffer[float](1.5)\n print(b.len()) }\n");
    assert!(m.contains("expected `int`, found `{float}`"), "{m}");
    let (m, _) = error("fn main() { let b = Buffer[float](size: 3)\n print(b.len()) }\n");
    assert!(m.contains("takes its length, `len`"), "{m}");
    let (m, hint) = error("fn main() { let b = Buffer(3)\n print(b.len()) }\n");
    assert_eq!(m, "`Buffer` needs its element type to be made");
    assert!(hint.contains("Buffer[float](256)"), "{hint}");
}

// ---- elements ----

#[test]
fn an_element_is_a_place_of_the_element_type() {
    let p = program(
        "fn f(b: Buffer[float], i: int) {\n b[i] = 1.0\n b[i + 1] += 2.0\n let x = b[0]\n print(x)\n}\n",
    );
    let body = body_of(&p, "f");
    let mut places = 0;
    for s in &body.block.stmts {
        if let StmtKind::Assign { place, .. } = &s.kind {
            assert!(matches!(place.anchor, Anchor::BufElem(..)));
            assert!(place.path.is_empty());
            assert_eq!(place.ty, Ty::Float);
            places += 1;
        }
    }
    assert_eq!(places, 2);
}

#[test]
fn reads_give_float_and_int_for_the_narrow_types() {
    // `f32` is read as an `f32` that widens to `float`, `i32` and `u8` read as `int`.
    program("fn f(b: Buffer[f32]) -> float => b[0] + 1.0\n");
    program("fn f(b: Buffer[f32]) -> f32 => b[0]\n");
    program("fn f(b: Buffer[i32]) -> int => b[0] * 2\n");
    program("fn f(b: Buffer[u8]) -> int => b[0] + 1\n");
    program("fn f(b: Buffer[int]) -> int => b[0]\n");
    program("fn f(b: Buffer[float]) -> float => b[0]\n");
    let p = program("fn f(b: Buffer[i32]) -> int => b[0]\n");
    let reads: Vec<_> = exprs(&p, "f")
        .into_iter()
        .filter(
            |e| matches!(&e.kind, ExprKind::Read(pl) if matches!(pl.anchor, Anchor::BufElem(..))),
        )
        .collect();
    assert_eq!(reads.len(), 1);
    assert_eq!(reads[0].ty, Ty::INT);
    // The place keeps the element type: it is what a store has to match.
    let ExprKind::Read(pl) = &reads[0].kind else {
        unreachable!()
    };
    assert_eq!(pl.ty, Ty::Int(IntTy::I32));
}

#[test]
fn an_f32_read_is_widened_by_the_checkers_coercion_where_a_float_is_wanted() {
    let p = program("fn f(b: Buffer[f32]) -> float => b[0]\n");
    let all = exprs(&p, "f");
    let widened = all.iter().any(|e| {
        matches!(&e.kind, ExprKind::Coerce(inner, Coercion::F32ToFloat)
            if matches!(&inner.kind, ExprKind::Read(pl) if matches!(pl.anchor, Anchor::BufElem(..))))
    });
    assert!(widened, "{all:?}");
}

#[test]
fn a_store_needs_the_element_type() {
    let (m, hint) = error("fn f(b: Buffer[i32], n: int) { b[0] = n }\n");
    assert!(m.contains("expected `i32`, found `int`"), "{m}");
    assert!(hint.contains("i32(x)"), "{hint}");
    let (m, hint) = error("fn f(b: Buffer[f32], x: float) { b[0] = x }\n");
    assert!(m.contains("expected `f32`, found `float`"), "{m}");
    assert!(hint.contains("f32(x)"), "{hint}");
    let (m, _) = error("fn f(b: Buffer[u8], n: int) { b[0] = n }\n");
    assert!(m.contains("expected `u8`, found `int`"), "{m}");
    let (m, _) = error("fn f(b: Buffer[float], n: int) { b[0] = n }\n");
    assert!(m.contains("expected `float`, found `int`"), "{m}");
    // With the conversion written, each is accepted.
    program("fn f(b: Buffer[i32], n: int) { b[0] = i32(n) }\n");
    program("fn f(b: Buffer[f32], x: float) { b[0] = f32(x) }\n");
    program("fn f(b: Buffer[u8], n: int) { b[0] = u8(n) }\n");
    // A literal takes the type it is stored as.
    program("fn f(b: Buffer[i32], c: Buffer[f32]) { b[0] = 7\n c[0] = 0.5 }\n");
}

#[test]
fn the_index_is_an_int() {
    let (m, _) = error("fn f(b: Buffer[float]) -> float => b[1.5]\n");
    assert!(m.contains("expected `int`, found `{float}`"), "{m}");
    let (m, _) = error("fn f(b: Buffer[float]) { b[\"a\"] = 1.0 }\n");
    assert!(m.contains("expected `int`, found `str`"), "{m}");
    let (m, _) = error("fn f(b: Buffer[float], i: i32) -> float => b[i]\n");
    assert!(m.contains("expected `int`, found `i32`"), "{m}");
}

#[test]
fn a_slice_of_a_buffer_is_not_a_feature_yet() {
    let found = check("fn f(b: Buffer[float]) { let s = b[0..2] }\n");
    assert!(found.program.is_none());
}

#[test]
fn the_element_of_a_constant_buffer_cannot_be_written() {
    let (m, _) = error("const B = Buffer[float](4)\nfn main() { B[0] = 1.0 }\n");
    assert!(m.contains("is a constant"), "{m}");
    let (m, _) = error("const B = Buffer[float](4)\nfn main() { B.fill(1.0) }\n");
    assert!(m.contains("constant"), "{m}");
    // It can be read.
    program("const B = Buffer[float](4)\nfn main() { print(B[0] + float(B.len())) }\n");
}

// ---- methods ----

#[test]
fn the_methods_have_the_signatures_of_the_design() {
    program(
        "fn f(a: Buffer[float], b: Buffer[float]) -> int {\n a.fill(0.0)\n a.copy_from(b)\n a.scale(0.5)\n a.add_from(b, 0.25)\n a.scale_from(b, 2.0)\n return a.len()\n}\n",
    );
    program(
        "fn f(a: Buffer[f32], b: Buffer[f32]) {\n a.fill(f32(0.5))\n a.copy_from(b)\n a.scale(0.5)\n a.add_from(b, 2.0)\n a.scale_from(b, 0.5)\n}\n",
    );
    program("fn f(a: Buffer[u8], b: Buffer[u8]) {\n a.fill(u8(7))\n a.copy_from(b)\n}\n");
    program("fn f(a: Buffer[i32], b: Buffer[i32]) {\n a.fill(i32(7))\n a.copy_from(b)\n}\n");
    let (m, _) = error("fn f(a: Buffer[f32]) { a.fill(1.5.abs() + 0.0) }\n");
    assert!(m.contains("expected `f32`, found `float`"), "{m}");
    let (m, _) = error("fn f(a: Buffer[int]) { a.fill(1.5) }\n");
    assert!(m.contains("expected `int`, found `{float}`"), "{m}");
}

#[test]
fn the_bulk_methods_are_the_builtin_tags_of_the_design() {
    let p = program(
        "fn f(a: Buffer[float], b: Buffer[float]) {\n a.fill(0.0)\n a.copy_from(b)\n a.scale(0.5)\n a.add_from(b, 0.25)\n a.scale_from(b, 4.0)\n print(a.len())\n}\n",
    );
    let tags: Vec<Builtin> = exprs(&p, "f")
        .iter()
        .filter_map(|e| match &e.kind {
            ExprKind::Call(c) => match &c.callee {
                Callee::Intrinsic(Intrinsic::Builtin(b)) => Some(*b),
                _ => None,
            },
            _ => None,
        })
        .collect();
    for want in [
        Builtin::BufFill,
        Builtin::BufCopyFrom,
        Builtin::BufScale,
        Builtin::BufAddFrom,
        Builtin::BufScaleFrom,
        Builtin::BufLen,
    ] {
        assert!(tags.contains(&want), "{want:?} in {tags:?}");
    }
}

#[test]
fn copy_from_and_add_from_need_a_buffer_of_the_same_type() {
    let (m, _) = error("fn f(a: Buffer[f32], b: Buffer[float]) { a.copy_from(b) }\n");
    assert!(
        m.contains("expected `Slice[f32]`, found `Buffer[float]`"),
        "{m}"
    );
    let (m, _) = error("fn f(a: Buffer[float], b: List[float]) { a.copy_from(b) }\n");
    assert!(m.contains("expected `Slice[float]`"), "{m}");
    let (m, _) = error("fn f(a: Buffer[float], b: Buffer[int]) { a.add_from(b, 1.0) }\n");
    assert!(
        m.contains("expected `Slice[float]`, found `Buffer[int]`"),
        "{m}"
    );
}

#[test]
fn scale_and_add_from_are_for_the_floating_point_buffers() {
    for t in ["int", "i32", "u8"] {
        let (m, hint) = error(&format!("fn f(a: Buffer[{t}]) {{ a.scale(2.0) }}\n"));
        assert!(
            m.contains(&format!(
                "`scale` works on buffers of `f32` or `float`, not `Buffer[{t}]`"
            )),
            "{m}"
        );
        assert!(hint.contains("loop"), "{hint}");
        let (m, _) = error(&format!(
            "fn f(a: Buffer[{t}], b: Buffer[{t}]) {{ a.add_from(b, 2.0) }}\n"
        ));
        assert!(
            m.contains("`add_from` works on buffers of `f32` or `float`"),
            "{m}"
        );
        let (m, _) = error(&format!(
            "fn f(a: Buffer[{t}], b: Buffer[{t}]) {{ a.scale_from(b, 2.0) }}\n"
        ));
        assert!(
            m.contains("`scale_from` works on buffers of `f32` or `float`"),
            "{m}"
        );
    }
    // The factor is a `float`.
    let (m, _) = error("fn f(a: Buffer[float], n: int) { a.scale(n) }\n");
    assert!(m.contains("expected `float`, found `int`"), "{m}");
}

#[test]
fn an_unknown_method_lists_the_ones_there_are() {
    let (m, hint) = error("fn f(a: Buffer[float]) { a.push(1.0) }\n");
    assert_eq!(m, "`Buffer[float]` has no method `push`");
    for name in [
        "len",
        "fill",
        "copy_from",
        "scale",
        "add_from",
        "scale_from",
    ] {
        assert!(hint.contains(name), "{hint}");
    }
    // `slice` is a later part of the design.
    let (m, _) = error("fn f(a: Buffer[float]) { let s = a.slice(0, 2) }\n");
    assert_eq!(m, "`Buffer[float]` has no method `slice`");
    // `clone` is the one every type has.
    program("fn f(a: Buffer[float]) -> Buffer[float] => a.clone()\n");
}

// ---- what a buffer is not ----

#[test]
fn a_buffer_is_not_iterable() {
    let (m, _) = error("fn f(a: Buffer[float]) { for x in a { print(x) } }\n");
    assert_eq!(m, "cannot loop over a value of type `Buffer[float]`");
    let (m, _) = error("fn f(a: Buffer[float]) { let it = a.iter()\n print(it.count()) }\n");
    assert_eq!(m, "`Buffer[float]` has no method `iter`");
    let (m, _) = error("fn f(a: Buffer[float]) -> int { return a.map(fn(x) => x).len() }\n");
    assert_eq!(m, "`Buffer[float]` has no method `map`");
    // An index loop is the way.
    program("fn f(a: Buffer[float]) { for i in 0..a.len() { a[i] = 0.0 } }\n");
}

#[test]
fn a_buffer_has_no_order_and_equals_only_itself() {
    let (m, hint) = error("fn f(a: Buffer[float], b: Buffer[float]) -> bool => a < b\n");
    assert!(
        m.contains("cannot compare values of type `Buffer[float]`"),
        "{m}"
    );
    // The hint does not suggest an `impl Ord`, which the orphan rule refuses for a built-in type.
    assert!(
        hint.contains("no order") && hint.contains("elements") && !hint.contains("impl Ord"),
        "{hint}"
    );
    let (_, hint) = error("fn f(a: List[Buffer[float]]) { a.sort() }\n");
    assert!(
        hint.contains("no order") && !hint.contains("impl Ord"),
        "{hint}"
    );
    program("fn f(a: Buffer[float], b: Buffer[float]) -> bool => a == b\n");
    program("fn f(a: Buffer[float], b: Buffer[float]) -> bool => a != b\n");
}

// ---- where a buffer can be stored ----

#[test]
fn a_buffer_is_storable_like_a_list() {
    program(
        "class Delay {\n line: Buffer[float]\n pos: int\n}\nfn make(n: int) -> Delay => Delay { line: Buffer[float](n), pos: 0 }\nfn tick(d: Delay, x: float) -> float {\n let y = d.line[d.pos]\n d.line[d.pos] = x\n d.pos = (d.pos + 1) % d.line.len()\n return y\n}\n",
    );
    program("fn f(xs: List[Buffer[f32]]) -> int => xs[0].len()\n");
    program("fn f(x: Option[Buffer[u8]]) -> bool => x.is_some()\n");
    program("fn f(b: Buffer[float]) -> (Buffer[float], int) => (b, b.len())\n");
    program("struct S { b: Buffer[float] }\nfn f(s: S) -> int => s.b.len()\n");
    program("fn f(m: Map[str, Buffer[float]]) -> int => m[\"a\"].len()\n");
}

#[test]
fn a_buffer_can_be_a_map_key_by_identity() {
    program("fn f(m: Map[Buffer[float], int], b: Buffer[float]) -> int => m[b]\n");
}

#[test]
fn a_buffer_crosses_to_a_task_as_a_copy() {
    program(
        "fn f(b: Buffer[float]) {\n let t = task.run(fn() => b[0] + 1.0)\n print(t.join())\n}\n",
    );
}
