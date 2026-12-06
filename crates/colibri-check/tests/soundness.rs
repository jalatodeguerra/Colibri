//! Regression tests for type-checker soundness fixes (Phase 0.3b).

use colibri_check::hir::Program;
use colibri_syntax::{FileId, Severity, parse_file};

fn check(src: &str) -> (Option<Program>, Vec<String>) {
    let (ast, parse_diags) = parse_file(FileId(0), src);
    assert!(parse_diags.is_empty(), "{parse_diags:?}");
    let checked = colibri_check::check(&ast);
    let errors = checked
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .map(|d| d.message.clone())
        .collect();
    (checked.program, errors)
}

#[test]
fn generic_recursive_enum_with_float_is_not_hashable() {
    let src = "\
enum Bad[T] {
    A(T),
    B(Bad[float]),
}
fn main() {
    let _m: Map[Bad[int], int] = {:}
}
";
    let (program, errors) = check(src);
    assert!(program.is_none(), "expected error, got compiled program");
    assert!(
        errors
            .iter()
            .any(|m| m.contains("Map") && m.contains("float")),
        "{errors:?}"
    );

    // Order of variants must not bypass the check either.
    let src_rev = "\
enum Bad[T] {
    B(Bad[float]),
    A(T),
}
fn main() {
    let _m: Map[Bad[int], int] = {:}
}
";
    let (program, errors) = check(src_rev);
    assert!(program.is_none(), "expected error, got compiled program");
    assert!(
        errors
            .iter()
            .any(|m| m.contains("Map") && m.contains("float")),
        "{errors:?}"
    );
}

#[test]
fn to_dyn_coercion_verifies_impl_bounds_after_inference() {
    let bad = "\
interface MyIface {
    fn greet(self)
}
class NotOrd { x: int }
struct Box[T] { items: List[T] }
impl[T: Ord] MyIface for Box[T] {
    fn greet(self) {}
}
fn main() {
    let b = Box { items: [] }
    let _d: MyIface = b
    b.items.push(NotOrd { x: 1 })
}
";
    let (program, errors) = check(bad);
    assert!(program.is_none(), "expected error, got compiled program");
    assert!(
        errors
            .iter()
            .any(|m| m.contains("does not implement `MyIface`") && m.contains("NotOrd")),
        "{errors:?}"
    );

    let good = "\
interface MyIface {
    fn greet(self)
}
struct Box[T] { items: List[T] }
impl[T: Ord] MyIface for Box[T] {
    fn greet(self) {}
}
fn main() {
    let b = Box { items: [] }
    let _d: MyIface = b
    b.items.push(1)
}
";
    let (program, errors) = check(good);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(program.is_some());
}

#[test]
fn long_cyclic_by_value_struct_chain_is_rejected() {
    let mut cyclic = String::new();
    for i in 0..35 {
        let next = (i + 1) % 35;
        cyclic.push_str(&format!("struct S{i} {{ f: S{next} }}\n"));
    }
    cyclic.push_str("fn main() {}\n");

    let (program, errors) = check(&cyclic);
    assert!(program.is_none(), "expected error, got compiled program");
    assert!(
        errors.iter().any(|m| m.contains("contains itself")),
        "{errors:?}"
    );

    let mut acyclic = String::new();
    for i in 0..34 {
        let next = i + 1;
        acyclic.push_str(&format!("struct S{i} {{ f: S{next} }}\n"));
    }
    acyclic.push_str("struct S34 { f: int }\nfn main() {}\n");

    let (program, errors) = check(&acyclic);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(program.is_some());
}

#[test]
fn weak_field_compound_assignment_is_rejected() {
    let src = "\
class Node {
    v: int
    next: weak Node
}
impl Add for Node {
    fn add(self, other: Node) -> Node => Node { v: self.v + other.v }
}
fn main() {
    let a = Node { v: 1 }
    let b = Node { v: 2 }
    a.next = b
    a.next += b
}
";
    let (program, errors) = check(src);
    assert!(program.is_none(), "expected error, got compiled program");
    assert!(
        errors
            .iter()
            .any(|m| m.contains("compound assignment") && m.contains("weak")),
        "{errors:?}"
    );
}

#[test]
fn closure_loop_break_does_not_leak_into_outer_divergence_check() {
    let src = "\
fn outer() -> int {
    while true {
        let f = fn() {
            while true {
                break
            }
        }
        f()
    }
}
fn main() {
    if false {
        print(outer())
    }
}
";
    let (program, errors) = check(src);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(program.is_some());
}

#[test]
fn deferred_dyn_coercion_selects_matching_operator_impl() {
    use colibri_check::hir::{Arg, Coercion, ExprKind, StmtKind, TypeKey};
    use colibri_check::types::{ADD, Ty};

    fn find_to_dyn(expr: &colibri_check::hir::Expr) -> Vec<colibri_check::hir::Coercion> {
        let mut out = Vec::new();
        match &expr.kind {
            ExprKind::Coerce(inner, c) => {
                out.push(*c);
                out.extend(find_to_dyn(inner));
            }
            ExprKind::Call(call) => {
                for a in &call.args {
                    if let Arg::Value(v) = a {
                        out.extend(find_to_dyn(v));
                    }
                }
            }
            ExprKind::Block(b) => {
                for s in &b.stmts {
                    if let StmtKind::Let { init, .. } | StmtKind::Expr(init) = &s.kind {
                        out.extend(find_to_dyn(init));
                    }
                }
                if let Some(t) = &b.tail {
                    out.extend(find_to_dyn(t));
                }
            }
            _ => {}
        }
        out
    }

    let src = "\
struct Box { n: int }
impl Add[int, int] for Box {
    fn add(self, other: int) -> int => self.n + other
}
impl Add[str, int] for Box {
    fn add(self, other: str) -> int => self.n
}
fn call_add[R](a: Add[R, int], rhs: R) -> int => a.add(rhs)
fn run() -> int => call_add(Box { n: 10 }, \"hello\")
";
    let (program, errors) = check(src);
    assert!(errors.is_empty(), "{errors:?}");
    let program = program.expect("program");
    let run_fn = program.fn_by_name("run").expect("run");
    let run_body = &program.fns[run_fn.0 as usize].body;
    let coercions = find_to_dyn(run_body.block.tail.as_deref().expect("tail"));
    let [Coercion::ToDyn(id)] = coercions.as_slice() else {
        panic!("expected single ToDyn coercion, got {coercions:?}");
    };
    let imp = &program.impls[id.0 as usize];
    assert_eq!(imp.iface, ADD);
    assert_eq!(imp.rhs, Some(TypeKey::Str));
    assert_eq!(imp.iface_args, [Ty::Str, Ty::INT]);
    assert!(!imp.derived);

    // Also test an inferred receiver coerced to an operator interface (`as Add[str, int]`):
    // must resolve to `Coercion::ToDyn(add_str_id)` rather than leaving `ToDynBound(ADD)`.
    let inferred_src = "\
struct Box { n: int }
impl Add[int, int] for Box {
    fn add(self, other: int) -> int => self.n + other
}
impl Add[str, int] for Box {
    fn add(self, other: str) -> int => self.n
}
fn run() -> int {
    let mut opt = none
    opt = some(Box { n: 10 })
    let d = opt.expect(\"x\") as Add[str, int]
    return d.add(\"hello\")
}
";
    let (program, errors) = check(inferred_src);
    assert!(errors.is_empty(), "{errors:?}");
    let program = program.expect("program");
    let run_fn = program.fn_by_name("run").expect("run");
    let run_body = &program.fns[run_fn.0 as usize].body;
    let mut found = Vec::new();
    for s in &run_body.block.stmts {
        if let StmtKind::Let { init, .. } = &s.kind {
            found.extend(find_to_dyn(init));
        }
    }
    let [Coercion::ToDyn(id)] = found.as_slice() else {
        panic!("expected resolved ToDyn coercion, got {found:?}");
    };
    let imp = &program.impls[id.0 as usize];
    assert_eq!(imp.iface, ADD);
    assert_eq!(imp.rhs, Some(TypeKey::Str));
    assert_eq!(imp.iface_args, [Ty::Str, Ty::INT]);
    assert!(!imp.derived);

    // Built-in primitives do not have a derived dynamic `Add` ImplDef fabricated.
    let prim_src = "\
fn run() -> int {
    let d = 1 as Add[int, int]
    return d.add(2)
}
";
    let (program, errors) = check(prim_src);
    assert!(program.is_none(), "expected error, got compiled program");
    assert!(!errors.is_empty());
}
