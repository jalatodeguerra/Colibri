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
        errors.iter().any(|m| m.contains("Map") && m.contains("float")),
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
        errors.iter().any(|m| m.contains("Map") && m.contains("float")),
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
