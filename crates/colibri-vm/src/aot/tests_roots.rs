//! The generic choice of roots (`resolve_roots`): functions by name, and the methods of every class
//! that implements an interface.

use super::{RootSpec, resolve_roots};

const SRC: &str = r#"
interface Gain {
    @realtime fn apply(self, x: float) -> float
    @realtime fn reset(self) -> int { return 0 }
}
class Half { k: float }
impl Gain for Half { @realtime fn apply(self, x: float) -> float => x * self.k }
class Other { k: float }
impl Gain for Other {
    @realtime fn apply(self, x: float) -> float => x + self.k
    @realtime fn reset(self) -> int { return 7 }
}
interface Shape { fn area(self) -> float }
class Square { s: float }
impl Shape for Square { @realtime fn area(self) -> float => self.s * self.s }
struct Plain { k: float }
impl Shape for Plain { fn area(self) -> float => self.k }
class Boxed[T] { v: T }
interface Solo { fn once(self) -> int }
@realtime fn helper(x: float) -> float { return x }
@realtime fn other(x: float) -> float { return x }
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
    // Two classes, two methods each.
    assert_eq!(roots.len(), 4, "{roots:?}");
    // A struct that implements an interface is not a class, and has no entry.
    let shape = RootSpec::Implementors {
        interface: "Shape".into(),
        methods: vec!["area".into()],
    };
    let squares = resolve_roots(&p, &[shape]).unwrap();
    assert_eq!(squares.len(), 1, "{squares:?}");
    assert_eq!(p.fns[squares[0].root.0 as usize].name, "Square.area");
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
        "{SRC}\nclass Gen[T] {{ v: T }}\nimpl[T] Shape for Gen[T] {{ fn area(self) -> float => 1.0 }}\n"
    );
    let p = program(&src);
    let shape = RootSpec::Implementors {
        interface: "Shape".into(),
        methods: vec!["area".into()],
    };
    let e = resolve_roots(&p, &[shape]).unwrap_err();
    assert!(e.contains("`Gen`") && e.contains("generic"), "{e}");
}

#[test]
fn a_root_that_is_not_realtime_is_refused_by_name() {
    // A plain function, and a class whose method of a plain interface is plain.
    let src = format!(
        "{SRC}\nfn plain(x: float) -> float {{ return x }}\ninterface Loose {{ fn step(self) -> int }}\nclass Free {{ k: int }}\nimpl Loose for Free {{ fn step(self) -> int => self.k }}\n"
    );
    let p = program(&src);
    let e = resolve_roots(&p, &[RootSpec::Function("plain".into())]).unwrap_err();
    assert!(e.contains("`plain` is not `@realtime`"), "{e}");
    let loose = RootSpec::Implementors {
        interface: "Loose".into(),
        methods: vec!["step".into()],
    };
    let e = resolve_roots(&p, &[loose]).unwrap_err();
    assert!(e.contains("`Free.step` is not `@realtime`"), "{e}");
    // The same program's `@realtime` roots are fine.
    assert!(resolve_roots(&p, &[RootSpec::Function("helper".into())]).is_ok());
}

const CLAP: &str = "pub interface Processor { @realtime fn process(self, x: float) -> float }\n";

fn spec(interface: &str) -> RootSpec {
    RootSpec::Implementors {
        interface: interface.into(),
        methods: vec!["process".into()],
    }
}

#[test]
fn an_interface_of_an_imported_module_is_named_with_its_module_or_bare_when_unambiguous() {
    let main = "import clap\nclass A { k: float }\n\
                impl clap.Processor for A { @realtime fn process(self, x: float) -> float => x }\n";
    let p = crate::source::check_files(&[("main.colibri", main), ("clap.colibri", CLAP)])
        .unwrap_or_else(|e| panic!("does not check:\n{e}"))
        .0;
    for name in ["clap.Processor", "Processor"] {
        let roots = resolve_roots(&p, &[spec(name)]).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(roots.len(), 1, "{name}: {roots:?}");
    }
    let e = resolve_roots(&p, &[spec("other.Processor")]).unwrap_err();
    assert!(e.contains("no interface `other.Processor`"), "{e}");
}

#[test]
fn a_bare_interface_name_of_two_modules_is_refused_with_the_qualified_names() {
    let main = "import clap\nimport other\nclass A { k: float }\nclass B { k: float }\n\
                impl clap.Processor for A { @realtime fn process(self, x: float) -> float => x }\n\
                impl other.Processor for B { @realtime fn process(self, x: float) -> float => x + 1.0 }\n";
    let p = crate::source::check_files(&[
        ("main.colibri", main),
        ("clap.colibri", CLAP),
        ("other.colibri", CLAP),
    ])
    .unwrap_or_else(|e| panic!("does not check:\n{e}"))
    .0;
    let e = resolve_roots(&p, &[spec("Processor")]).unwrap_err();
    assert!(
        e.contains("more than one interface")
            && e.contains("`clap.Processor`")
            && e.contains("`other.Processor`"),
        "{e}"
    );
    for (name, class) in [("clap.Processor", "A"), ("other.Processor", "B")] {
        let roots = resolve_roots(&p, &[spec(name)]).unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(
            p.fns[roots[0].root.0 as usize].name,
            format!("{class}.process")
        );
    }
}

#[test]
fn a_bare_name_prefers_the_entry_files_own_interface_over_an_imported_one() {
    let main = "import clap\n\
                pub interface Processor { @realtime fn process(self, x: float) -> float }\n\
                class A { k: float }\nclass B { k: float }\n\
                impl Processor for A { @realtime fn process(self, x: float) -> float => x }\n\
                impl clap.Processor for B { @realtime fn process(self, x: float) -> float => x + 1.0 }\n";
    let p = crate::source::check_files(&[("main.colibri", main), ("clap.colibri", CLAP)])
        .unwrap_or_else(|e| panic!("does not check:\n{e}"))
        .0;
    for (name, class) in [("Processor", "A"), ("clap.Processor", "B")] {
        let roots = resolve_roots(&p, &[spec(name)]).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(roots.len(), 1, "{name}");
        assert_eq!(
            p.fns[roots[0].root.0 as usize].name,
            format!("{class}.process")
        );
    }
}

#[test]
fn an_alias_is_not_a_module_name_and_the_error_says_which_name_to_write() {
    let main = "import clap as c\nclass A { k: float }\n\
                impl c.Processor for A { @realtime fn process(self, x: float) -> float => x }\n";
    let p = crate::source::check_files(&[("main.colibri", main), ("clap.colibri", CLAP)])
        .unwrap_or_else(|e| panic!("does not check:\n{e}"))
        .0;
    let e = resolve_roots(&p, &[spec("c.Processor")]).unwrap_err();
    assert!(
        e.contains("no interface `c.Processor`")
            && e.contains("not by an alias")
            && e.contains("`clap.Processor`"),
        "{e}"
    );
    assert!(resolve_roots(&p, &[spec("clap.Processor")]).is_ok());
}
