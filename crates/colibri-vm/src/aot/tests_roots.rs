//! The generic choice of roots (`resolve_roots`): functions by name, and the methods of every class
//! that implements an interface.

use super::{RootSpec, resolve_roots};

const SRC: &str = r#"
interface Gain {
    fn apply(self, x: float) -> float
    fn reset(self) -> int { return 0 }
}
class Half { k: float }
impl Gain for Half { fn apply(self, x: float) -> float => x * self.k }
class Other { k: float }
impl Gain for Other {
    fn apply(self, x: float) -> float => x + self.k
    fn reset(self) -> int { return 7 }
}
struct Plain { k: float }
impl Gain for Plain { fn apply(self, x: float) -> float => x }
class Boxed[T] { v: T }
interface Solo { fn once(self) -> int }
fn helper(x: float) -> float { return x }
fn other(x: float) -> float { return x }
"#;

fn program(src: &str) -> colibri_check::hir::Program {
    crate::source::check_source(src)
        .unwrap_or_else(|e| panic!("does not check:\n{e}"))
        .0
}

fn implementors(methods: &[&str]) -> RootSpec {
    RootSpec::Implementors {
        interface: "Gain".into(),
        methods: methods.iter().map(|m| m.to_string()).collect(),
    }
}

#[test]
fn functions_are_roots_by_name_in_the_order_given() {
    let p = program(SRC);
    let roots = resolve_roots(
        &p,
        &[
            RootSpec::Function("other".into()),
            RootSpec::Function("helper".into()),
        ],
    )
    .unwrap();
    assert_eq!(roots.len(), 2);
    assert!(roots.iter().all(|r| r.key == 0));
    let named = |role| {
        let e = roots.iter().find(|r| r.role == role).unwrap();
        p.fns[e.root.0 as usize].name.clone()
    };
    assert_eq!((named(1).as_str(), named(2).as_str()), ("other", "helper"));
}

#[test]
fn every_class_that_implements_the_interface_gets_the_methods_asked_for() {
    let p = program(SRC);
    let roots = resolve_roots(&p, &[implementors(&["apply", "reset"])]).unwrap();
    // Two classes (the struct is not a class), two methods each.
    assert_eq!(roots.len(), 4, "{roots:?}");
    let keys: std::collections::BTreeSet<u64> = roots.iter().map(|r| r.key).collect();
    assert_eq!(keys.len(), 2);
    assert!(keys.iter().all(|k| *k >= 2), "a class id, never 0");
    for r in &roots {
        assert!(r.role == 1 || r.role == 2);
    }
    // `Half` has the interface's default `reset`, `Other` its own: not the same function.
    let reset: Vec<u32> = roots
        .iter()
        .filter(|r| r.role == 2)
        .map(|r| r.root.0)
        .collect();
    assert_ne!(reset[0], reset[1]);
    // The roles follow the order of the methods given.
    let swapped = resolve_roots(&p, &[implementors(&["reset", "apply"])]).unwrap();
    let apply_of = |roots: &[super::EntrySpec], role| {
        roots
            .iter()
            .filter(|r| r.role == role)
            .map(|r| r.root)
            .collect::<Vec<_>>()
    };
    assert_eq!(apply_of(&roots, 1), apply_of(&swapped, 2));
}

#[test]
fn a_root_that_cannot_be_chosen_is_an_error_that_says_why() {
    let p = program(SRC);
    let err = |specs: &[RootSpec]| resolve_roots(&p, specs).unwrap_err();
    assert!(err(&[RootSpec::Function("nope".into())]).contains("no function `nope`"));
    assert!(err(&[]).contains("no root"));
    assert!(err(&[implementors(&["nope"])]).contains("no method `nope`"));
    assert!(err(&[implementors(&[])]).contains("no method"));
    let missing = RootSpec::Implementors {
        interface: "Nothing".into(),
        methods: vec!["x".into()],
    };
    assert!(err(&[missing]).contains("no interface `Nothing`"));
    let unimplemented = RootSpec::Implementors {
        interface: "Solo".into(),
        methods: vec!["once".into()],
    };
    assert!(err(&[unimplemented]).contains("no class implements `Solo`"));
    // The same function twice is the same root asked for twice, which is a mistake.
    assert!(err(&[implementors(&["apply"]), implementors(&["apply"])]).contains("same key"));
    let twice = [
        RootSpec::Function("helper".into()),
        RootSpec::Function("helper".into()),
    ];
    assert!(err(&twice).contains("root twice"), "{}", err(&twice));
    assert!(err(&[implementors(&["apply", "apply"])]).contains("root twice"));
}

#[test]
fn a_generic_class_that_implements_the_interface_is_refused_by_name() {
    let src = format!(
        "{SRC}\nclass Gen[T] {{ v: T }}\nimpl[T] Gain for Gen[T] {{ fn apply(self, x: float) -> float => x }}\n"
    );
    let p = program(&src);
    let e = resolve_roots(&p, &[implementors(&["apply"])]).unwrap_err();
    assert!(e.contains("`Gen`") && e.contains("generic"), "{e}");
}
