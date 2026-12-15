//! Row 12, part 2: literal constant folding and the const table in compiled code (real-time design
//! 6.2, 7.3 and 8.3). A `const` made of literals is a constant of the code (`fold.rs`); every
//! other module value that compiled code reads is an entry of `IoBlock.consts`, which `activate`
//! fills. Each test runs the interpreter and the compiled code on the same module values and
//! compares them bit for bit.

use std::rc::Rc;

use colibri_check::hir::GlobalId;
use colibri_core::heap::ListObj;
use colibri_core::release::Release;
use colibri_core::value::Value as CoValue;
use colibri_rt_abi::{
    CONST_BOOL, CONST_FLOAT, CONST_INT, CONST_OBJ, FAULT_BOUNDS, FAULT_FROZEN_WRITE,
};

use super::fold::{Folded, fold};
use super::tests::{Arg, Harness, Outcome};
use crate::activate::{ActivateOptions, Activation, activate};

pub(super) const SRC: &str = r#"
class P { n: int }
fn make() -> P { return P { n: 0 } }

// Literal constant expressions: folded.
const RATE = 48000.0
const N = 4
const HALF = RATE / 2.0
const TWICE = N * 2 + 1
const NEG = -N
const MOD = 17 % 5
const BIG = 9223372036854775807
const LOUD = RATE > 1000.0 && !(N == 3)
const OFF = false || N < 0
const NEGZ = -0.0
const NEGZ_MUL = 0.0 * -1.0
const INF = -1.0 / 0.0

// Not literal constant expressions: read through the table.
fn compute() -> int { return 40 + 2 }
const T0 = compute()
let SCALE = 0.25
let FLIPPED = true
let COUNT = compute() * 2
const TABLE = [0.5, 0.25, 0.125]
const IDS = [1, 2, 3, 4]
const FLAGS = [true, false]
const NESTED = [[1.0, 2.0], [3.0, 4.0]]
struct Tbl { gain: float, n: int }
const CFG = Tbl { gain: 0.5, n: 3 }
// A `nan` an operation makes has the build machine's bits, not the target's: not folded.
const NANISH = 0.0 / 0.0

fn folded_float() -> float { return HALF + RATE }
fn folded_int() -> int { return TWICE + NEG + MOD }
fn folded_bool() -> bool { return LOUD && !OFF }
fn folded_big() -> int { return BIG - 1 }
fn folded_negz() -> float { return NEGZ }
fn folded_negz_mul() -> float { return NEGZ_MUL * 1.0 }
fn folded_inf() -> float { return INF }
fn table_nan() -> bool { return NANISH != NANISH }
fn table_nan_value() -> float { return NANISH }
fn folded_in_loop() -> int {
    let mut s = 0
    for i in 0..N { s += i * TWICE }
    return s
}
fn table_int() -> int { return T0 + COUNT }
fn table_float(x: float) -> float { return x * SCALE }
fn table_bool() -> bool { return FLIPPED }
fn list_sum() -> float {
    let mut a = 0.0
    for i in 0..TABLE.len() { a += TABLE[i] }
    return a
}
fn list_at(i: int) -> float { return TABLE[i] }
fn ids_at(i: int) -> int { return IDS[i] }
fn flag_at(i: int) -> bool { return FLAGS[i] }
fn nested_at(i: int, j: int) -> float { return NESTED[i][j] }
fn nested_len() -> int { return NESTED.len() + NESTED[1].len() }
fn put(xs: List[float], v: float) { xs[0] = v }
fn put_const(v: float) -> float { return TABLE[0] * v }
fn mixed(i: int) -> float { return TABLE[i] * SCALE + HALF + float(T0) }
"#;

pub(super) const ROOTS: [&str; 22] = [
    "folded_float",
    "folded_int",
    "folded_bool",
    "folded_big",
    "folded_negz",
    "folded_negz_mul",
    "folded_inf",
    "table_nan",
    "table_nan_value",
    "folded_in_loop",
    "table_int",
    "table_float",
    "table_bool",
    "list_sum",
    "list_at",
    "ids_at",
    "flag_at",
    "nested_at",
    "nested_len",
    "put",
    "put_const",
    "mixed",
];

pub(super) fn harness() -> Harness {
    Harness::new(SRC, &ROOTS)
}

fn global(h: &Harness, name: &str) -> GlobalId {
    GlobalId(
        h.program
            .globals
            .iter()
            .position(|g| g.name == name)
            .unwrap_or_else(|| panic!("no module value {name}")) as u32,
    )
}

/// Activates a `P` with the compiled const table of the harness, and points the harness's blocks
/// at the entries.
pub(super) fn activated(h: &mut Harness) -> Activation {
    let id = h.fn_id("make");
    let root = h
        .machine
        .call(&mut h.fiber, id, Vec::new())
        .expect("make runs");
    let opts = ActivateOptions {
        const_globals: h.compiled.consts.clone(),
        ..Default::default()
    };
    let act = activate(&mut h.machine, &mut h.fiber, &h.program, root, opts).expect("activates");
    assert_eq!(act.const_entries().len(), h.compiled.consts.len());
    h.consts = act.const_entries().as_ptr();
    act
}

fn finish(h: &mut Harness, act: Activation) {
    h.consts = std::ptr::null();
    act.deactivate(&mut h.machine);
}

#[test]
fn the_literal_consts_fold_and_the_others_take_a_table_slot() {
    let h = harness();
    let want = [
        ("RATE", Folded::Float(48000.0)),
        ("N", Folded::Int(4)),
        ("HALF", Folded::Float(24000.0)),
        ("TWICE", Folded::Int(9)),
        ("NEG", Folded::Int(-4)),
        ("MOD", Folded::Int(2)),
        ("BIG", Folded::Int(i64::MAX)),
        ("LOUD", Folded::Bool(true)),
        ("OFF", Folded::Bool(false)),
        // Exact IEEE results, compared by their bits (`Folded`'s `==`).
        ("NEGZ", Folded::Float(-0.0)),
        ("NEGZ_MUL", Folded::Float(-0.0)),
        ("INF", Folded::Float(f64::NEG_INFINITY)),
    ];
    for (name, v) in want {
        assert_eq!(fold(&h.program, global(&h, name)), Some(v), "{name}");
    }
    assert_ne!(Folded::Float(-0.0), Folded::Float(0.0), "by the bits");
    // Not foldable: a call, a `let`, a list, a struct, a `nan` an operation made.
    for name in [
        "T0", "SCALE", "FLIPPED", "COUNT", "TABLE", "IDS", "FLAGS", "NESTED", "CFG", "NANISH",
    ] {
        assert_eq!(fold(&h.program, global(&h, name)), None, "{name}");
    }
    // What the code read: the folded ones are in `folded`, the others in the table, by id.
    let table: Vec<&str> = h
        .compiled
        .consts
        .iter()
        .map(|g| h.program.globals[g.0 as usize].name.as_str())
        .collect();
    assert_eq!(
        table,
        [
            "T0", "SCALE", "FLIPPED", "COUNT", "TABLE", "IDS", "FLAGS", "NESTED", "NANISH"
        ]
    );
    assert!(h.compiled.consts.windows(2).all(|w| w[0].0 < w[1].0));
    assert!(
        h.compiled
            .folded
            .iter()
            .any(|(g, v)| *g == global(&h, "HALF") && *v == Folded::Float(24000.0))
    );
    assert_eq!(h.gated, 3, "an object for every target passed the gate");
}

#[test]
fn a_folded_const_is_a_constant_of_the_code_and_agrees_with_the_interpreter() {
    let mut h = harness();
    // No table at all: the folded reads need none.
    assert!(h.consts.is_null());
    for f in [
        "folded_float",
        "folded_int",
        "folded_bool",
        "folded_big",
        "folded_negz",
        "folded_negz_mul",
        "folded_inf",
        "folded_in_loop",
    ] {
        let got = h.check(f, &[]);
        assert!(!matches!(got, Outcome::Fault(_)), "{f}: {got:?}");
    }
    assert_eq!(h.check("folded_int", &[]), Outcome::Int(9 - 4 + 2));
    assert_eq!(h.check("folded_in_loop", &[]), Outcome::Int(9 * 6));
    assert_eq!(h.check("folded_big", &[]), Outcome::Int(i64::MAX - 1));
    // Bit for bit (`Outcome::Float` holds the bits): the sign of a zero is kept.
    assert_eq!(
        h.check("folded_negz", &[]),
        Outcome::Float((-0.0f64).to_bits())
    );
    assert_eq!(
        h.check("folded_negz_mul", &[]),
        Outcome::Float((-0.0f64).to_bits())
    );
}

#[test]
fn a_table_const_is_read_through_the_entries_and_agrees_with_the_interpreter() {
    let mut h = harness();
    let act = activated(&mut h);
    let kinds: Vec<u32> = act.const_entries().iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        [
            CONST_INT,
            CONST_FLOAT,
            CONST_BOOL,
            CONST_INT,
            CONST_OBJ,
            CONST_OBJ,
            CONST_OBJ,
            CONST_OBJ,
            CONST_FLOAT
        ]
    );
    // The `nan` is the interpreter's own, bit for bit: the entry holds the machine's value.
    let Outcome::Float(bits) = h.check("table_nan_value", &[]) else {
        panic!("a float")
    };
    let CoValue::Float(own) = h.machine.globals[global(&h, "NANISH").0 as usize].dup() else {
        panic!("a float")
    };
    assert!(f64::from_bits(bits).is_nan());
    assert_eq!(bits, own.to_bits());
    assert_eq!(h.check("table_nan", &[]), Outcome::Bool(true));
    assert_eq!(h.check("table_int", &[]), Outcome::Int(42 + 84));
    assert_eq!(h.check("table_bool", &[]), Outcome::Bool(true));
    let Outcome::Float(bits) = h.check("table_float", &[Arg::Float(8.0)]) else {
        panic!("a float")
    };
    assert_eq!(f64::from_bits(bits), 2.0);
    let Outcome::Float(bits) = h.check("list_sum", &[]) else {
        panic!("a float")
    };
    assert_eq!(f64::from_bits(bits), 0.875);
    for i in 0..3 {
        h.check("list_at", &[Arg::Int(i)]);
        h.check("mixed", &[Arg::Int(i)]);
    }
    for i in 0..4 {
        assert_eq!(h.check("ids_at", &[Arg::Int(i)]), Outcome::Int(i + 1));
    }
    assert_eq!(h.check("flag_at", &[Arg::Int(0)]), Outcome::Bool(true));
    assert_eq!(h.check("flag_at", &[Arg::Int(1)]), Outcome::Bool(false));
    for (i, j) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
        h.check("nested_at", &[Arg::Int(i), Arg::Int(j)]);
    }
    assert_eq!(h.check("nested_len", &[]), Outcome::Int(4));
    finish(&mut h, act);
}

#[test]
fn an_index_past_a_const_table_list_is_the_bounds_fault_of_the_interpreter() {
    let mut h = harness();
    let act = activated(&mut h);
    for i in [3, 7, -1, i64::MAX, i64::MIN] {
        let got = h.check("list_at", &[Arg::Int(i)]);
        assert!(
            matches!(got, Outcome::Fault(ref f) if f.code == FAULT_BOUNDS),
            "{i}: {got:?}"
        );
    }
    let got = h.check("nested_at", &[Arg::Int(1), Arg::Int(2)]);
    assert!(
        matches!(got, Outcome::Fault(ref f) if f.code == FAULT_BOUNDS),
        "{got:?}"
    );
    finish(&mut h, act);
}

fn table_list(act: &Activation, i: usize) -> Rc<ListObj> {
    let CoValue::List(l) = &act.const_table()[i] else {
        panic!("not a list: {:?}", act.const_table()[i])
    };
    Rc::clone(l)
}

#[test]
fn a_write_to_a_const_table_list_is_the_frozen_write_fault() {
    let mut h = harness();
    let act = activated(&mut h);
    // `TABLE` is the fifth entry; the copy `activate` made is frozen.
    let table = CoValue::List(table_list(&act, 4));
    let got = h.check("put", &[Arg::Ref(table.clone()), Arg::Float(9.0)]);
    assert!(
        matches!(got, Outcome::Fault(ref f) if f.code == FAULT_FROZEN_WRITE),
        "{got:?}"
    );
    // Nothing was written: the code still reads the old element.
    let Outcome::Float(bits) = h.check("put_const", &[Arg::Float(1.0)]) else {
        panic!("a float")
    };
    assert_eq!(f64::from_bits(bits), 0.5);
    drop(table);
    finish(&mut h, act);
}

#[test]
fn the_entries_hold_the_values_of_the_machine_not_a_second_copy_of_the_scalars() {
    let mut h = harness();
    let act = activated(&mut h);
    let e = act.const_entries();
    assert_eq!(e[0].payload as i64, 42);
    assert_eq!(f64::from_bits(e[1].payload), 0.25);
    assert_eq!(e[2].payload, 1);
    assert_eq!(e[3].payload as i64, 84);
    for (i, entry) in e.iter().enumerate().skip(4).take(4) {
        let CoValue::List(l) = &act.const_table()[i] else {
            panic!("entry {i} is a list")
        };
        assert_eq!(entry.payload, Rc::as_ptr(l) as usize as u64);
        assert!(l.guard().is_frozen(), "entry {i}: a private frozen copy");
    }
    // The copy is not the interpreter's own list: a Vm iterating its const leaves the guard of
    // the copy alone.
    let CoValue::List(own) = h.machine.globals[global(&h, "TABLE").0 as usize].dup() else {
        panic!("a list")
    };
    assert!(!Rc::ptr_eq(&own, &table_list(&act, 4)));
    h.machine.release_in_entry(CoValue::List(own));
    finish(&mut h, act);
}

#[test]
fn the_guard_words_of_a_const_table_list_are_restored_after_a_fault() {
    let mut h = harness();
    let mut act = activated(&mut h);
    let lists: Vec<Rc<ListObj>> = (4..8).map(|i| table_list(&act, i)).collect();
    let recorded: Vec<(Rc<ListObj>, (u32, u32))> = act
        .recorded_guards()
        .map(|(l, w)| (Rc::clone(l), w))
        .collect();
    for l in &lists {
        assert!(
            recorded
                .iter()
                .any(|(r, w)| Rc::ptr_eq(r, l) && w.0 & (1 << 31) != 0),
            "a table list is recorded as frozen"
        );
    }
    // What a compiled `for x in list` that faulted leaves behind: the hold taken, never given
    // back (the compiled `for x in list` is refused in this milestone, so the words are written
    // as that code would).
    for (l, w) in &recorded {
        l.guard().restore_words((w.0 + 1, w.1));
    }
    act.mark_faulted();
    act.restore_guards();
    for (l, w) in &recorded {
        assert_eq!(l.guard().words(), *w);
    }
    for l in &lists {
        assert!(l.guard().is_frozen(), "restored, not zeroed");
    }
    // The table still reads and still refuses a write.
    h.check("list_sum", &[]);
    let got = h.check(
        "put",
        &[
            Arg::Ref(CoValue::List(Rc::clone(&lists[0]))),
            Arg::Float(1.0),
        ],
    );
    assert!(
        matches!(got, Outcome::Fault(ref f) if f.code == FAULT_FROZEN_WRITE),
        "{got:?}"
    );
    drop((lists, recorded));
    finish(&mut h, act);
}

/// A module whose `const`s the interpreter does not all survive: only a program that is checked
/// (and never run) has them, so `fold` is asked on the program alone.
#[test]
fn an_expression_that_errors_in_the_interpreter_is_not_folded() {
    let src = r#"
const BIG = 9223372036854775807
const OVER = BIG + 1
const UNDER = -BIG - 2
const ZERO = 0
const DIV = 1 / ZERO
const REM = 1 % ZERO
const MIN = -9223372036854775807 - 1
const NEGMIN = -MIN
const OK = BIG - 1
const FDIV = 1.0 / 0.0
fn f() -> int { return OVER + UNDER + DIV + REM + NEGMIN + OK + MIN }
fn g() -> float { return FDIV }
"#;
    let (program, _) = crate::source::check_source(src).expect("checks");
    let at = |name: &str| {
        let g = program
            .globals
            .iter()
            .position(|d| d.name == name)
            .unwrap_or_else(|| panic!("no {name}"));
        fold(&program, GlobalId(g as u32))
    };
    for name in ["OVER", "UNDER", "DIV", "REM", "NEGMIN"] {
        assert_eq!(at(name), None, "{name} errors at load: left to the load");
    }
    assert_eq!(at("OK"), Some(Folded::Int(i64::MAX - 1)));
    assert_eq!(at("MIN"), Some(Folded::Int(i64::MIN)));
    let Some(Folded::Float(inf)) = at("FDIV") else {
        panic!("a float division folds")
    };
    assert!(inf.is_infinite());
}

/// What compiled code cannot read: a `let mut`, and a `let` that is not a scalar.
#[test]
fn a_mutable_or_aggregate_module_value_is_refused_with_the_reason() {
    for (decl, read, reason) in [
        ("let mut G = 1", "G", "`let mut` `G`"),
        ("let G = [1, 2]", "G[0]", "`G` of type `List[int]`"),
        ("let G = Cell { n: 1 }", "G.n", "`G` of type `Cell`"),
        (
            "const G = (1, 2)",
            "G.0",
            "`G`: no compiled form for the type (int, int)",
        ),
    ] {
        let src = format!("class Cell {{ n: int }}\n{decl}\nfn f() -> int {{ return {read} }}\n");
        let Err(e) = Harness::try_new(&src, &["f"]) else {
            panic!("{decl}: compiled")
        };
        let msg = e.to_string();
        assert!(msg.contains(reason), "{decl}: {msg}");
    }
}

/// The object of every target carries the plan of what the compiler made: the program's classes
/// and the const table in the compiler's order, decoding to the plan the program gives.
#[test]
fn the_record_of_every_target_carries_the_plan_with_the_const_table() {
    use super::Target;
    use super::tests_obj::{blob_of, emit};
    use crate::activate::Plan;
    use colibri_rt_abi::object::ObjectView;

    let h = harness();
    let entry_roots: Vec<_> = ROOTS.iter().map(|n| h.fn_id(n)).collect();
    // The record's plan also lists the parameters of the entries (what a runner checks an
    // argument against without the program).
    let want = Plan::from_program(&h.program, &h.compiled.consts)
        .with_entries(&h.program, &entry_roots);
    assert_eq!(want.entries.len(), ROOTS.len());
    let names: Vec<&str> = want.consts.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "T0", "SCALE", "FLIPPED", "COUNT", "TABLE", "IDS", "FLAGS", "NESTED", "NANISH"
        ]
    );
    for target in Target::ALL {
        let e = emit(&h, target, &ROOTS, super::Exports::Hidden);
        assert_eq!(e.compiled.consts, h.compiled.consts, "{}", target.triple());
        let file = object::File::parse(&*e.bytes).unwrap();
        let blob = blob_of(&file);
        let view = ObjectView::parse(&blob).unwrap();
        let got = Plan::decode(view.plan()).expect("the plan decodes");
        assert_eq!(got, want, "{}", target.triple());
        assert_eq!(view.plan(), &want.encode()[..]);
    }
}
