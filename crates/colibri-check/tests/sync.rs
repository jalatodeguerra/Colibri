//! `Atomic[T]` and `ParamValues` in the checker (real-time design 8.4): the types, the
//! constructors, the methods each type has, and what they are not.

use colibri_check::hir::*;
use colibri_check::types::{
    ATOMIC_TYPE, BUFFER_SLOT_TYPE, FIRST_USER_TYPE, PARAM_VALUES_TYPE, RING_TYPE,
};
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

/// The built-ins that the body of `f` calls, in the order of the debug form of its body.
fn builtins(p: &Program, f: &str) -> Vec<Builtin> {
    let id = p.fn_by_name(f).expect("function exists");
    let text = format!("{:?}", p.fns[id.0 as usize].body);
    const ALL: [Builtin; 16] = [
        Builtin::AtomicNew,
        Builtin::AtomicLoad,
        Builtin::AtomicStore,
        Builtin::AtomicSwap,
        Builtin::AtomicFetchAdd,
        Builtin::AtomicCompareExchange,
        Builtin::ParamsNew,
        Builtin::ParamsGet,
        Builtin::ParamsSet,
        Builtin::ParamsLen,
        Builtin::SlotNew,
        Builtin::SlotPublish,
        Builtin::SlotCollect,
        Builtin::SlotLatch,
        Builtin::SlotCurrent,
        Builtin::SlotSwapped,
    ];
    let mut found: Vec<(usize, Builtin)> = Vec::new();
    for b in ALL {
        let name = format!("{b:?}");
        let mut from = 0;
        while let Some(at) = text[from..].find(&name) {
            let end = from + at + name.len();
            // A whole word: `AtomicLoad` is not a prefix of another name.
            if !text[end..].starts_with(|c: char| c.is_alphanumeric()) {
                found.push((from + at, b));
            }
            from = end;
        }
    }
    found.sort_by_key(|(at, _)| *at);
    found.into_iter().map(|(_, b)| b).collect()
}

#[test]
fn the_prelude_classes_have_their_own_ids_after_the_slices() {
    let p = program("fn main() {}\n");
    assert_eq!(p.types[ATOMIC_TYPE.0 as usize].name, "Atomic");
    assert_eq!(p.types[ATOMIC_TYPE.0 as usize].params.len(), 1);
    assert_eq!(p.types[PARAM_VALUES_TYPE.0 as usize].name, "ParamValues");
    assert_eq!(p.types[PARAM_VALUES_TYPE.0 as usize].params.len(), 0);
    assert_eq!(p.types[RING_TYPE.0 as usize].name, "Ring");
    assert_eq!(p.types[RING_TYPE.0 as usize].params.len(), 1);
    assert_eq!(PARAM_VALUES_TYPE.0 + 1, RING_TYPE.0);
    assert_eq!(p.types[BUFFER_SLOT_TYPE.0 as usize].name, "BufferSlot");
    assert_eq!(p.types[BUFFER_SLOT_TYPE.0 as usize].params.len(), 1);
    assert_eq!(RING_TYPE.0 + 1, BUFFER_SLOT_TYPE.0);
    assert_eq!(BUFFER_SLOT_TYPE.0 + 1, FIRST_USER_TYPE);
}

#[test]
fn the_names_are_reserved() {
    for name in ["Atomic", "ParamValues", "Ring", "BufferSlot"] {
        let (message, _) = error(&format!("struct {name} {{ x: int }}\nfn main() {{}}\n"));
        assert_eq!(
            message,
            format!("`{name}` is a built-in type and cannot be redefined")
        );
    }
}

#[test]
fn the_constructors_name_the_kind_to_the_runtime() {
    let p = program(
        "fn main() {\n let a = Atomic[bool](true)\n let b = Atomic[int](1)\n let c = Atomic[float](0.5)\n let d = ParamValues(3)\n let e = Atomic[float](value: 2.0)\n let f = ParamValues(len: 2)\n print(a.load())\n}\n",
    );
    assert_eq!(
        builtins(&p, "main")
            .into_iter()
            .filter(|b| matches!(b, Builtin::AtomicNew | Builtin::ParamsNew))
            .count(),
        6
    );
}

#[test]
fn an_int_literal_makes_an_atomic_float() {
    // As everywhere in the language, a literal takes the type its place wants.
    program("fn main() {\n let a = Atomic[float](1)\n print(a.load())\n}\n");
}

#[test]
fn the_constructor_refuses_what_it_cannot_make() {
    let (m, h) = error("fn main() {\n let a = Atomic(1)\n}\n");
    assert_eq!(m, "`Atomic` needs its type to be made");
    assert!(h.contains("Atomic[float](0.5)"), "{h}");
    let (m, _) = error("fn main() {\n let a = Atomic[float]()\n}\n");
    assert!(m.contains("takes one argument"), "{m}");
    let (m, _) = error("fn main() {\n let a = Atomic[float](1.0, 2.0)\n}\n");
    assert!(m.contains("takes one argument"), "{m}");
    let (m, _) = error("fn main() {\n let a = Atomic[float](start: 1.0)\n}\n");
    assert!(m.contains("`value`"), "{m}");
    let (m, _) = error("fn main() {\n let a = Atomic[float](true)\n}\n");
    assert!(m.contains("float"), "{m}");
    let (m, _) = error("fn main() {\n let p = ParamValues()\n}\n");
    assert!(m.contains("takes one argument"), "{m}");
    let (m, _) = error("fn main() {\n let p = ParamValues(2.5)\n}\n");
    assert!(m.contains("int"), "{m}");
    let (m, _) = error("fn main() {\n let p = ParamValues(n: 2)\n}\n");
    assert!(m.contains("`len`"), "{m}");
}

#[test]
fn an_atomic_holds_a_bool_an_int_or_a_float() {
    for ty in ["str", "i32", "u8", "f32", "List[int]", "char"] {
        let (m, h) = error(&format!("fn f(a: Atomic[{ty}]) {{}}\nfn main() {{}}\n"));
        assert!(m.contains("cannot hold"), "{ty}: {m}");
        assert!(h.contains("Mutex"), "{ty}: {h}");
    }
    for ty in ["bool", "int", "float"] {
        program(&format!("fn f(a: Atomic[{ty}]) {{}}\nfn main() {{}}\n"));
    }
}

#[test]
fn each_type_has_its_methods_with_their_types() {
    let p = program(
        "fn main() {
 let f = Atomic[float](0.5)
 let i = Atomic[int](1)
 let b = Atomic[bool](false)
 let p = ParamValues(2)
 let x: float = f.load()
 f.store(1.0)
 let old: float = f.swap(2.0)
 let n: int = i.fetch_add(3)
 let was: int = i.swap(4)
 let r: bool = i.compare_exchange(4, 5)
 let t: bool = b.compare_exchange(false, true)
 b.store(true)
 let g: float = p.get(1)
 p.set(1, 2.0)
 let len: int = p.len()
 print(x + old + g)
 print(n + was + len)
 print(r && t)
}
",
    );
    let got = builtins(&p, "main");
    for b in [
        Builtin::AtomicLoad,
        Builtin::AtomicStore,
        Builtin::AtomicSwap,
        Builtin::AtomicFetchAdd,
        Builtin::AtomicCompareExchange,
        Builtin::ParamsGet,
        Builtin::ParamsSet,
        Builtin::ParamsLen,
    ] {
        assert!(got.contains(&b), "{b:?} in {got:?}");
    }
}

#[test]
fn a_method_a_type_does_not_have_is_an_error_naming_the_ones_it_has() {
    let (m, h) = error("fn main() {\n let a = Atomic[float](0.5)\n a.fetch_add(1)\n}\n");
    assert!(m.contains("has no method `fetch_add`"), "{m}");
    assert_eq!(h, "its methods are: load, store, swap");
    let (m, _) =
        error("fn main() {\n let a = Atomic[float](0.5)\n a.compare_exchange(0.5, 1.0)\n}\n");
    assert!(m.contains("has no method `compare_exchange`"), "{m}");
    let (m, h) = error("fn main() {\n let a = Atomic[bool](true)\n a.fetch_add(1)\n}\n");
    assert!(m.contains("has no method"), "{m}");
    assert_eq!(h, "its methods are: load, store, swap, compare_exchange");
    let (m, h) = error("fn main() {\n let p = ParamValues(2)\n p.push(1.0)\n}\n");
    assert!(m.contains("has no method `push`"), "{m}");
    assert_eq!(h, "its methods are: get, set, len");
}

#[test]
fn arguments_have_the_type_of_the_cell() {
    let (m, _) = error("fn main() {\n let a = Atomic[float](0.5)\n a.store(true)\n}\n");
    assert!(m.contains("float"), "{m}");
    let (m, _) = error("fn main() {\n let a = Atomic[int](0)\n a.fetch_add(1.5)\n}\n");
    assert!(m.contains("int"), "{m}");
    let (m, _) = error("fn main() {\n let p = ParamValues(2)\n p.set(0, true)\n}\n");
    assert!(m.contains("float"), "{m}");
    // An int literal adapts to a float parameter.
    program("fn main() {\n let p = ParamValues(2)\n p.set(0, 1)\n}\n");
}

/// The stores go through a `let` binding: the handle is shared state, not a value that changes.
#[test]
fn a_store_needs_no_mut_binding_and_a_parameter_can_be_stored_through() {
    program(
        "fn f(a: Atomic[int], p: ParamValues) {\n a.store(1)\n p.set(0, 0.5)\n}\nfn main() {}\n",
    );
}

#[test]
fn equality_is_there_and_order_is_not() {
    program("fn f(a: Atomic[int], b: Atomic[int]) -> bool => a == b\nfn main() {}\n");
    program("fn f(a: ParamValues, b: ParamValues) -> bool => a == b\nfn main() {}\n");
    let (m, _) = error("fn f(a: Atomic[int], b: Atomic[int]) -> bool => a < b\nfn main() {}\n");
    assert!(m.contains("Atomic"), "{m}");
}

#[test]
fn the_handles_are_fields_of_a_class_and_a_clone_is_the_same_handle() {
    program(
        "class Proc {\n level: Atomic[float]\n n: Atomic[int]\n params: ParamValues\n}\nfn f(p: Proc) -> Atomic[float] => p.level.clone()\nfn main() {}\n",
    );
}

#[test]
fn a_handle_crosses_to_a_thread_task() {
    program(
        "fn main() {\n let a = Atomic[int](0)\n let t = task.run(fn() => a.fetch_add(1))\n print(t.join())\n}\n",
    );
}

// ---- BufferSlot[T] (row 10 part 2) ----

#[test]
fn the_slot_methods_become_their_builtins() {
    let p = program(
        "fn main() {\n let s = BufferSlot[float]()\n let b = Buffer[float](2)\n s.publish(b)\n print(s.latch())\n print(s.swapped())\n let c = s.current()\n print(c.len())\n print(s.collect())\n}\n",
    );
    assert_eq!(
        builtins(&p, "main"),
        [
            Builtin::SlotNew,
            Builtin::SlotPublish,
            Builtin::SlotLatch,
            Builtin::SlotSwapped,
            Builtin::SlotCurrent,
            Builtin::SlotCollect,
        ]
    );
}

#[test]
fn the_slot_methods_have_the_types_of_the_design() {
    // `current()` is a `Slice` of the slot's element, `latch` and `swapped` are bools and
    // `collect` is an int.
    program(
        "fn f(s: BufferSlot[f32]) -> bool {\n let c: Slice[f32] = s.current()\n let n: int = s.collect()\n return s.latch() && s.swapped() && n >= 0 && c.len() >= 0\n}\n",
    );
    for elem in ["f32", "float", "i32", "int", "u8"] {
        program(&format!(
            "fn f(s: BufferSlot[{elem}], b: Buffer[{elem}]) {{\n s.publish(b)\n}}\n"
        ));
    }
    // A buffer of another element is not published.
    let (m, _) = error("fn f(s: BufferSlot[float], b: Buffer[int]) {\n s.publish(b)\n}\n");
    assert!(m.contains("Buffer[float]"), "{m}");
    // A view cannot be published: it is not a buffer.
    let (m, _) = error("fn f(s: BufferSlot[float], v: Slice[float]) {\n s.publish(v)\n}\n");
    assert!(m.contains("Buffer[float]"), "{m}");
    // The audio side's methods take nothing.
    let (m, _) = error("fn f(s: BufferSlot[float]) {\n s.latch(1)\n}\n");
    assert!(m.contains("argument"), "{m}");
    // And there is no other method.
    let (m, _) = error("fn f(s: BufferSlot[float]) {\n s.push(1)\n}\n");
    assert!(m.contains("push"), "{m}");
}

#[test]
fn the_slot_constructor_refuses_what_it_cannot_make() {
    let (m, h) = error("fn main() {\n let s = BufferSlot()\n}\n");
    assert_eq!(m, "`BufferSlot` needs its element type to be made");
    assert!(h.contains("BufferSlot[float]()"), "{h}");
    let (m, _) = error("fn main() {\n let s = BufferSlot[float](4)\n}\n");
    assert!(m.contains("takes no arguments"), "{m}");
    for elem in ["str", "bool", "List[int]"] {
        let (m, _) = error(&format!(
            "fn main() {{\n let s = BufferSlot[{elem}]()\n}}\n"
        ));
        assert!(m.contains("cannot hold"), "{elem}: {m}");
    }
    // The five element types of a `Buffer` are made.
    for elem in ["f32", "float", "i32", "int", "u8"] {
        program(&format!(
            "fn main() {{\n let s = BufferSlot[{elem}]()\n}}\n"
        ));
    }
}
