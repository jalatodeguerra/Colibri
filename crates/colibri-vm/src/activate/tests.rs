//! Row 12, part 2: the activation plan and the record path of `activate`. No compiler is built
//! for these tests (they run without the `aot` feature): a runner activates from the object
//! record alone, and the record is what a build wrote.

use std::rc::Rc;

use colibri_check::hir::{FnId, GlobalId, Program};
use colibri_core::layout::Layout;
use colibri_core::value::Value;
use colibri_rt_abi::hash::{BuildOptions, HashMismatch, ProgramId};
use colibri_rt_abi::object::{
    BlobParts, PROGRAM_HASH_LEN, ShimSpec, build_blob, encode_shim_table,
};
use colibri_rt_abi::{RtShim, ShimTy};

use super::{
    ActivateError, ActivateOptions, Activation, Expect, ImplTarget, Plan, Reason, ShimLookup,
    activate, activate_record, contract_layout, program_id, program_id_for,
};
use crate::fiber::VmFiber;
use crate::machine::{Machine, NativeMode};

const SRC: &str = r#"
let mut drops = 0
class Inner { a: float, b: int }
class Voice { gain: float, buf: List[float], inner: Inner, next: Voice? }
class Proc {
    gain: float
    xs: List[float]
    voices: List[Voice]
    table: List[float]
    name: str
    count: int
    flag: bool
    a: Atomic[int]
    p: ParamValues
    b: Buffer[float]
}
impl Drop for Proc { fn drop(self) { drops += 1 } }
interface Gain { fn apply(self, x: float) -> float }
class Half { k: float }
impl Gain for Half { fn apply(self, x: float) -> float => x * self.k }
class Chainer { g: Gain, n: int }
class Box[T] { v: T }
class Bad { m: Map[int, int] }
const TABLE = [0.5, 0.25, 0.125]
const RATE = 48000.0
const LABEL = "colibri"
fn voice(g: float) -> Voice {
    return Voice { gain: g, buf: [g, g], inner: Inner { a: g, b: 1 }, next: none }
}
fn make() -> Proc {
    let a = voice(1.0)
    let b = voice(2.0)
    let vs = [a, b]
    return Proc {
        gain: 0.5, xs: [1.0, 2.0], voices: vs, table: TABLE, name: "p", count: 0, flag: true,
        a: Atomic[int](1), p: ParamValues(4), b: Buffer[float](4),
    }
}
fn make_chainer() -> Chainer { return Chainer { g: Half { k: 0.5 }, n: 1 } }
fn make_bad() -> Bad {
    let m = Map[int, int]()
    m[1] = 2
    return Bad { m: m }
}
fn drops_seen() -> int { return drops }
"#;

struct Rig {
    program: Program,
    machine: Machine,
    fiber: VmFiber,
}

fn rig(src: &str) -> Rig {
    let (program, _sources) =
        crate::source::check_source(src).unwrap_or_else(|e| panic!("the program checks: {e}"));
    let mut machine = Machine::new(Box::new(std::io::sink()), 1000);
    machine.set_native(NativeMode::Off);
    machine.load(&program);
    let mut fiber = VmFiber::new();
    machine
        .run_module(&mut fiber)
        .expect("the module initialises");
    Rig {
        program,
        machine,
        fiber,
    }
}

impl Rig {
    fn fn_id(&self, name: &str) -> FnId {
        self.program
            .fn_by_name(name)
            .unwrap_or_else(|| panic!("no function {name}"))
    }

    fn call(&mut self, name: &str) -> Value {
        let id = self.fn_id(name);
        self.machine
            .call(&mut self.fiber, id, Vec::new())
            .unwrap_or_else(|p| panic!("{name}: {}", p.message))
    }

    fn global(&self, name: &str) -> GlobalId {
        let i = self
            .program
            .globals
            .iter()
            .position(|g| g.name == name)
            .unwrap_or_else(|| panic!("no module value {name}"));
        GlobalId(i as u32)
    }

    fn drops(&mut self) -> i64 {
        let Value::Int(n) = self.call("drops_seen") else {
            panic!("an int")
        };
        n
    }

    fn plan(&self, consts: &[&str]) -> Plan {
        let ids: Vec<GlobalId> = consts.iter().map(|n| self.global(n)).collect();
        Plan::from_program(&self.program, &ids)
    }
}

/// The record of a build for `plan`: no code, the running layout, the plan.
fn record(plan: &Plan) -> Vec<u8> {
    let layout = contract_layout().expect("the running layout");
    record_with(&layout.to_bytes(), layout.hash(), &plan.encode())
}

/// The pack the records of these tests were "built from", and the options they were built with.
const PACK: &[u8] = b"the pack of the tests";

fn options() -> BuildOptions {
    BuildOptions {
        budget: true,
        vectorize: true,
        inline: 0,
        promote: false,
        tsan: false,
        rt_audit: false,
        runtime_stack: 64 * 1024,
        policy: [0; 32],
    }
}

/// What the runner computes from the pack it loaded.
fn id() -> ProgramId<'static> {
    program_id(PACK).expect("a 64-bit target")
}

fn record_with(layout: &[u8], hash: u64, plan: &[u8]) -> Vec<u8> {
    record_with_hash(layout, hash, plan, &options(), None)
}

/// The shim table of a record whose code calls no host function.
const NO_SHIMS: [u8; 4] = [0; 4];

/// A record whose program hash is the one of `PACK` and `options` unless `hash` says another.
fn record_with_hash(
    layout: &[u8],
    layout_hash: u64,
    plan: &[u8],
    opts: &BuildOptions,
    hash: Option<[u8; PROGRAM_HASH_LEN]>,
) -> Vec<u8> {
    record_with_shims(layout, layout_hash, plan, opts, hash, &NO_SHIMS)
}

/// [`record_with_hash`] with a shim table.
fn record_with_shims(
    layout: &[u8],
    layout_hash: u64,
    plan: &[u8],
    opts: &BuildOptions,
    hash: Option<[u8; PROGRAM_HASH_LEN]>,
    shims: &[u8],
) -> Vec<u8> {
    let hash = hash.unwrap_or_else(|| id().hash(&opts.encode(), shims));
    build_blob(&BlobParts {
        layout_hash,
        layout,
        program_hash: &hash,
        entries: &[],
        fns: &[],
        stack_bound: 0,
        largest_frame: 0,
        options: &opts.encode(),
        literals: &[],
        plan,
        shims,
        slots: [0; colibri_rt_abi::object::SLOT_MASK_WORDS],
    })
    .expect("a record")
    .0
}

/// The layout numbers with `change` applied to the entry called `name`, re-encoded.
fn layout_with(name: &str, change: impl Fn(u64) -> u64) -> Vec<u8> {
    let layout = contract_layout().expect("the running layout");
    let mut b = (layout.entries().len() as u32).to_le_bytes().to_vec();
    let mut found = false;
    for e in layout.entries() {
        b.extend_from_slice(&(e.name.len() as u32).to_le_bytes());
        b.extend_from_slice(e.name.as_bytes());
        let v = if e.name == name {
            found = true;
            change(e.value)
        } else {
            e.value
        };
        b.extend_from_slice(&v.to_le_bytes());
    }
    assert!(found, "the layout has `{name}`");
    b
}

fn act_record(r: &mut Rig, root: Value, object: &[u8]) -> Result<Activation, ActivateError> {
    activate_record(
        &mut r.machine,
        &mut r.fiber,
        object,
        &id(),
        root,
        Default::default(),
    )
}

#[test]
fn a_plan_carries_the_classes_the_implementations_and_the_const_table() {
    let r = rig(SRC);
    let plan = r.plan(&["TABLE", "RATE"]);
    let back = Plan::decode(&plan.encode()).expect("decodes");
    assert_eq!(back, plan);
    let id = |name: &str| {
        let i = plan.types.iter().position(|t| t == name).expect(name);
        colibri_check::types::TypeId(i as u32)
    };
    // The fields of a class, in order, with what each promises.
    let proc = &plan.classes[&id("Proc").0];
    let names: Vec<&str> = proc.fields.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "gain", "xs", "voices", "table", "name", "count", "flag", "a", "p", "b"
        ]
    );
    let expect = |f: usize| proc.fields[f].expect.clone().expect("allowed");
    assert_eq!(expect(0), Expect::Float);
    assert_eq!(expect(1), Expect::List(Box::new(Expect::Float)));
    assert_eq!(
        expect(2),
        Expect::List(Box::new(Expect::Class(id("Voice"))))
    );
    assert_eq!(expect(4), Expect::Str);
    assert_eq!(expect(6), Expect::Bool);
    assert_eq!(
        expect(7),
        Expect::Handle(colibri_core::sync::KIND_INT),
        "the handle kind of an Atomic[int]"
    );
    assert_eq!(expect(8), Expect::Handle(colibri_core::sync::KIND_PARAMS));
    assert_eq!(expect(9), Expect::Buf(colibri_core::buf::ElemKind::F64));
    assert_eq!(proc.fields[1].ty, "List[float]");
    let voice = &plan.classes[&id("Voice").0];
    assert_eq!(voice.fields[3].expect, Ok(Expect::Option(id("Voice"))));
    // A field is refused by its declared type, here, up front (phase 1).
    let bad = &plan.classes[&id("Bad").0];
    assert!(matches!(&bad.fields[0].expect, Err(Reason::Refused(w)) if w.contains("map")));
    let generic = &plan.classes[&id("Box").0];
    assert!(
        generic.fields[0].expect.is_err(),
        "a type parameter is unresolved"
    );
    // The implementation table: the interface, its (no) arguments, the class.
    let imp = plan
        .impls
        .iter()
        .find(|i| i.target == ImplTarget::Class(id("Half")) && i.iface == id("Gain"))
        .expect("impl Gain for Half");
    assert_eq!(imp.iface_args, "[]");
    assert_eq!(imp.target_name, "Half");
    // The const table, in the order asked, with the declared type of each.
    let names: Vec<(&str, &str)> = plan
        .consts
        .iter()
        .map(|c| (c.name.as_str(), c.ty.as_str()))
        .collect();
    assert_eq!(names, [("TABLE", "List[float]"), ("RATE", "float")]);
    assert_eq!(
        plan.consts[0].expect,
        Ok(Expect::List(Box::new(Expect::Float)))
    );
    assert_eq!(plan.consts[1].expect, Ok(Expect::Float));
}

#[test]
fn a_runner_activates_from_the_record_alone_and_the_program_path_agrees() {
    // The record path takes no program: every refusal and every success is the program path's.
    let cases = [("make", true), ("make_chainer", true), ("make_bad", false)];
    for (f, ok) in cases {
        let mut a = rig(SRC);
        let object = record(&a.plan(&["TABLE", "RATE"]));
        let root = a.call(f);
        let by_record = act_record(&mut a, root, &object);
        // The program path gets the same module values to copy.
        let mut b = rig(SRC);
        let root = b.call(f);
        let opts = ActivateOptions {
            const_globals: vec![b.global("TABLE"), b.global("RATE")],
            ..Default::default()
        };
        let by_program = activate(&mut b.machine, &mut b.fiber, &b.program, root, opts);
        match (by_record, by_program) {
            (Ok(x), Ok(y)) => {
                assert!(ok, "{f}");
                assert_eq!(x.stats(), y.stats(), "{f}");
                assert_eq!(x.const_entries().len(), 2);
                assert_eq!(
                    x.const_entries().iter().map(|e| e.kind).collect::<Vec<_>>(),
                    y.const_entries().iter().map(|e| e.kind).collect::<Vec<_>>()
                );
                x.deactivate(&mut a.machine);
                y.deactivate(&mut b.machine);
            }
            (Err(x), Err(y)) => {
                assert!(!ok, "{f}: {x}");
                assert_eq!(x, y, "{f}: the two paths refuse alike");
            }
            (x, y) => panic!("{f}: record {x:?}, program {y:?}"),
        }
    }
}

#[test]
fn the_const_table_holds_scalars_by_value_and_aggregates_as_frozen_copies() {
    let mut r = rig(SRC);
    let object = record(&r.plan(&["TABLE", "RATE", "LABEL"]));
    let root = r.call("make");
    let act = act_record(&mut r, root, &object).expect("activates");
    let entries = act.const_entries();
    assert_eq!(entries.len(), 3);
    assert_eq!(
        entries[0].kind,
        colibri_rt_abi::CONST_OBJ,
        "the list, as the address of its copy"
    );
    let Value::List(copy) = &act.const_table()[0] else {
        panic!("a list")
    };
    assert_eq!(entries[0].payload, Rc::as_ptr(copy) as usize as u64);
    assert!(copy.guard().is_frozen(), "a private frozen copy");
    // It is not the Vm's own list: the global is untouched and still the Vm's.
    let Value::List(own) = r.machine.globals[r.global("TABLE").0 as usize].dup() else {
        panic!("a list")
    };
    assert!(!Rc::ptr_eq(&own, copy));
    assert_eq!(
        (entries[1].kind, entries[1].payload),
        (colibri_rt_abi::CONST_FLOAT, 48000.0f64.to_bits())
    );
    drop(own);
    // A string is a shared payload, not a copy: its entry is `CONST_STR` and carries the address
    // of the `Value` in the table (the table's buffer does not move while the activation lives).
    let Value::Str(text) = &act.const_table()[2] else {
        panic!("a string")
    };
    assert_eq!(&**text, "colibri");
    assert_eq!(entries[2].kind, colibri_rt_abi::CONST_STR);
    assert_eq!(
        entries[2].payload,
        std::ptr::from_ref(&act.const_table()[2]) as usize as u64
    );
    act.deactivate(&mut r.machine);
}

#[test]
fn a_record_for_another_layout_is_refused_and_the_graph_is_released() {
    let plan = rig(SRC).plan(&[]);
    let layout = contract_layout().unwrap();
    let plan_bytes = plan.encode();
    // (what changed, a piece of the message)
    let bad: Vec<(&str, Vec<u8>, &str)> = vec![
        (
            "one number changed, the hash recomputed",
            {
                let l = layout_with("rc.data", |v| v + 8);
                record_with(&l, Layout::from_bytes(&l).unwrap().hash(), &plan_bytes)
            },
            "rc.data",
        ),
        (
            "one number changed, the old hash",
            {
                let l = layout_with("class.frozen", |v| v + 1);
                record_with(&l, layout.hash(), &plan_bytes)
            },
            "hash",
        ),
        (
            "an IoBlock of another size",
            {
                let l = layout_with("io.size", |v| v + 8);
                record_with(&l, Layout::from_bytes(&l).unwrap().hash(), &plan_bytes)
            },
            "IoBlock",
        ),
        (
            "an IoBlock of another abi in the numbers",
            {
                let l = layout_with("io.abi", |v| v + 1);
                record_with(&l, Layout::from_bytes(&l).unwrap().hash(), &plan_bytes)
            },
            "IoBlock",
        ),
        (
            "an IoBlock abi in the header",
            {
                let mut b = record(&plan);
                b[12..16].copy_from_slice(&99u32.to_le_bytes());
                b
            },
            "IoBlock abi 99",
        ),
        (
            "a layout that is not one",
            record_with(&[1, 2, 3], 0, &plan_bytes),
            "layout",
        ),
    ];
    for (what, object, piece) in bad {
        let mut r = rig(SRC);
        let root = r.call("make");
        let e = act_record(&mut r, root, &object).expect_err(what);
        assert_eq!(e.path, "object", "{what}");
        assert!(
            matches!(&e.reason, Reason::Layout(m) if m.contains(piece)),
            "{what}: {e}"
        );
        assert_eq!(r.drops(), 1, "{what}: the refused graph was released");
    }
}

#[test]
fn a_record_that_is_not_one_is_refused_with_the_object_reason() {
    let plan = rig(SRC).plan(&[]);
    let good = record(&plan);
    let mut wrong_abi = good.clone();
    wrong_abi[8..12].copy_from_slice(&2u32.to_le_bytes());
    let mut bad_plan = plan.encode();
    bad_plan.truncate(bad_plan.len() - 3);
    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        ("empty", Vec::new(), "not a colibri object record"),
        ("another format", wrong_abi, "format 2"),
        ("truncated", good[..good.len() - 8].to_vec(), "malformed"),
        (
            "a plan that ends early",
            record_with(
                &contract_layout().unwrap().to_bytes(),
                contract_layout().unwrap().hash(),
                &bad_plan,
            ),
            "activation plan",
        ),
        (
            "a plan of another version",
            record_with(
                &contract_layout().unwrap().to_bytes(),
                contract_layout().unwrap().hash(),
                b"CPLN\x09\x00\x00\x00",
            ),
            "version",
        ),
    ];
    for (what, object, piece) in cases {
        let mut r = rig(SRC);
        let root = r.call("make");
        let e = act_record(&mut r, root, &object).expect_err(what);
        assert_eq!(e.path, "object", "{what}");
        assert!(
            matches!(&e.reason, Reason::Object(m) if m.contains(piece)),
            "{what}: {e}"
        );
        assert_eq!(r.drops(), 1, "{what}: released");
    }
    // Extra const roots have a declared type: the program path's.
    let mut r = rig(SRC);
    let root = r.call("make");
    let opts = ActivateOptions {
        const_roots: vec![(Value::Int(1), colibri_check::types::Ty::INT)],
        ..Default::default()
    };
    let e = activate_record(&mut r.machine, &mut r.fiber, &good, &id(), root, opts)
        .expect_err("extra roots are not for a record");
    assert!(matches!(e.reason, Reason::Object(_)), "{e}");
    assert_eq!(r.drops(), 1);
}

#[test]
fn a_plan_that_names_a_module_value_the_program_lacks_is_refused() {
    let mut r = rig(SRC);
    let mut plan = r.plan(&["RATE"]);
    plan.consts[0].global = 9999;
    let object = record(&plan);
    let root = r.call("make");
    let e = act_record(&mut r, root, &object).expect_err("no such module value");
    assert_eq!(e.path, "const.RATE");
    assert!(matches!(e.reason, Reason::Object(_)), "{e}");
    assert_eq!(r.drops(), 1);
    // The program path, given an id the program does not have (an embedder's list): refused, not
    // an index out of range, and the root is released.
    let root = r.call("make");
    let opts = ActivateOptions {
        const_globals: vec![r.global("RATE"), GlobalId(9999)],
        ..Default::default()
    };
    let e = activate(&mut r.machine, &mut r.fiber, &r.program, root, opts)
        .expect_err("no such module value");
    assert_eq!(e.path, "const#9999");
    assert!(matches!(e.reason, Reason::Object(_)), "{e}");
    assert_eq!(r.drops(), 2);
}

#[test]
fn a_script_value_that_has_not_been_initialised_is_not_copied_into_the_table() {
    // A plan names a script-level `let`; the machine loaded the program but never ran the
    // module (or the load stopped before it): the global holds a placeholder, not the value, and
    // the plan refuses it instead of copying whatever is there.
    let src = "class P { n: int }\nlet SCALE = 0.25\nfn make() -> P { return P { n: 0 } }\n";
    let (program, _) = crate::source::check_source(src).expect("checks");
    let mut machine = Machine::new(Box::new(std::io::sink()), 1000);
    machine.set_native(NativeMode::Off);
    machine.load(&program);
    let mut fiber = VmFiber::new();
    let g = GlobalId(
        program
            .globals
            .iter()
            .position(|d| d.name == "SCALE")
            .expect("SCALE") as u32,
    );
    let object = record(&Plan::from_program(&program, &[g]));
    let make = program.fn_by_name("make").expect("make");
    let root = machine.call(&mut fiber, make, Vec::new()).expect("make");
    let e = activate_record(
        &mut machine,
        &mut fiber,
        &object,
        &id(),
        root,
        Default::default(),
    )
    .expect_err("not initialised");
    assert_eq!(e.path, "const.SCALE");
    assert!(
        matches!(&e.reason, Reason::Object(m) if m.contains("not initialised")),
        "{e}"
    );
    // After the load the same record activates, with the value in the table.
    machine.run_module(&mut fiber).expect("the module runs");
    let root = machine.call(&mut fiber, make, Vec::new()).expect("make");
    let act = activate_record(
        &mut machine,
        &mut fiber,
        &object,
        &id(),
        root,
        Default::default(),
    )
    .expect("initialised");
    assert_eq!(act.const_entries().len(), 1);
    assert_eq!(f64::from_bits(act.const_entries()[0].payload), 0.25);
    act.deactivate(&mut machine);
}

#[test]
fn a_const_that_is_not_what_its_declared_type_promises_is_refused() {
    // The record says RATE is a `float`; the Vm's global holds an int (a doctored record or a
    // program that changed): refused with the path, nothing is live.
    let mut r = rig(SRC);
    let mut plan = r.plan(&["RATE"]);
    plan.consts[0].expect = Ok(Expect::Int);
    plan.consts[0].ty = "int".into();
    let object = record(&plan);
    let root = r.call("make");
    let e = act_record(&mut r, root, &object).expect_err("a float is not an int");
    assert_eq!(e.path, "const.RATE");
    assert!(
        matches!(&e.reason, Reason::WrongTag { expected, .. } if expected == "int"),
        "{e}"
    );
    assert_eq!(r.drops(), 1);
}

// ---- the decoder never panics, never reads out of bounds, never allocates on a lie ----

fn decode_all_prefixes_and_flips(bytes: &[u8]) -> (usize, usize) {
    let (mut ok, mut err) = (0, 0);
    let mut note = |r: Result<Plan, super::PlanError>| match r {
        Ok(_) => ok += 1,
        Err(_) => err += 1,
    };
    for n in 0..bytes.len() {
        let r = Plan::decode(&bytes[..n]);
        assert!(r.is_err(), "a prefix of {n} bytes is not a plan");
        note(r);
    }
    for at in 0..bytes.len() {
        for with in [0x00u8, 0x01, 0x7f, 0x80, 0x83, 0xff] {
            let mut bad = bytes.to_vec();
            bad[at] = with;
            note(Plan::decode(&bad));
        }
    }
    (ok, err)
}

#[test]
fn a_damaged_plan_is_an_error_and_never_a_panic() {
    let r = rig(SRC);
    let bytes = r.plan(&["TABLE", "RATE"]).encode();
    let (ok, err) = decode_all_prefixes_and_flips(&bytes);
    assert!(
        err > bytes.len(),
        "most damage is refused: {err} errors, {ok} plans"
    );
    // A whole-record corruption sweep: the same through the record, where `parse` and the plan
    // decoder both look (`activate_record` must refuse or activate, never panic).
    let object = record(&r.plan(&["TABLE", "RATE"]));
    for at in 0..object.len() {
        let mut bad = object.clone();
        bad[at] ^= 0xff;
        if let Ok(view) = colibri_rt_abi::object::ObjectView::parse(&bad) {
            let _ = Plan::decode(view.plan());
            let _ = super::check_layout(view.io_abi(), view.layout_bytes(), view.layout_hash());
        }
    }
}

/// A damaged plan that still decodes is the walk's input on the runner: every such plan either
/// activates or is refused, never a panic or an index out of range in the walk, and a refusal
/// releases the graph as always.
#[test]
fn a_plan_damaged_into_another_valid_plan_never_makes_the_walk_panic() {
    let mut r = rig(SRC);
    let bytes = r.plan(&["TABLE", "RATE"]).encode();
    let layout = contract_layout().unwrap();
    let (mut walked, mut refused) = (0usize, 0usize);
    for at in 0..bytes.len() {
        for with in [0x00u8, 0x01, 0x02, 0x0c, 0x80, 0xff] {
            let mut bad = bytes.clone();
            if bad[at] == with {
                continue;
            }
            bad[at] = with;
            if Plan::decode(&bad).is_err() {
                continue;
            }
            let object = record_with(&layout.to_bytes(), layout.hash(), &bad);
            let before = r.drops();
            let root = r.call("make");
            match act_record(&mut r, root, &object) {
                Ok(act) => {
                    walked += 1;
                    act.deactivate(&mut r.machine);
                }
                Err(_) => refused += 1,
            }
            assert_eq!(r.drops(), before + 1, "byte {at} = {with:#x}: released");
        }
    }
    assert!(
        walked > 0 && refused > 0,
        "{walked} walked, {refused} refused"
    );
}

#[test]
fn counts_that_the_bytes_cannot_hold_are_refused_before_anything_is_allocated() {
    let head = |n_types: u32| {
        let mut b = b"CPLN".to_vec();
        b.extend_from_slice(&3u32.to_le_bytes());
        b.extend_from_slice(&n_types.to_le_bytes());
        b
    };
    // The plan of version 2 had no `Io` expectation; a runner that reads version 3 refuses it.
    let mut old = head(0);
    old[4..8].copy_from_slice(&2u32.to_le_bytes());
    assert_eq!(
        Plan::decode(&old).unwrap_err().0,
        "another version of the plan"
    );
    // A table of four billion types in a few bytes.
    assert_eq!(
        Plan::decode(&head(u32::MAX)).unwrap_err().0,
        "a table is longer than the bytes that remain"
    );
    // A string of four billion bytes.
    let mut b = head(1);
    b.extend_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(Plan::decode(&b).unwrap_err().0, "the plan ends early");
    // A name that is not UTF-8.
    let mut b = head(1);
    b.extend_from_slice(&1u32.to_le_bytes());
    b.push(0xff);
    assert_eq!(Plan::decode(&b).unwrap_err().0, "a name is not UTF-8");
    // Not a plan.
    assert_eq!(Plan::decode(b"nope").unwrap_err().0, "not a plan");
    assert_eq!(Plan::decode(&[]).unwrap_err().0, "the plan ends early");
}

#[test]
fn a_type_that_nests_without_end_or_names_a_type_that_is_not_there_is_refused() {
    let r = rig(SRC);
    let mut plan = r.plan(&[]);
    let proc = plan.types.iter().position(|t| t == "Proc").unwrap() as u32;
    // A `List[List[...]]` thousands deep: the decoder refuses it, rather than recurse.
    let mut deep = Expect::Float;
    for _ in 0..40 {
        deep = Expect::List(Box::new(deep));
    }
    plan.classes.get_mut(&proc).unwrap().fields[0].expect = Ok(deep);
    assert_eq!(
        Plan::decode(&plan.encode()).unwrap_err().0,
        "types nest too deep"
    );
    // A field that is the class of a type id outside the table.
    let mut plan = r.plan(&[]);
    plan.classes.get_mut(&proc).unwrap().fields[0].expect = Ok(Expect::Class(
        colibri_check::types::TypeId(plan.types.len() as u32),
    ));
    assert_eq!(
        Plan::decode(&plan.encode()).unwrap_err().0,
        "a type id outside the table of types"
    );
    // An unknown handle kind and an unknown buffer element kind.
    let mut plan = r.plan(&[]);
    plan.classes.get_mut(&proc).unwrap().fields[0].expect = Ok(Expect::Handle(77));
    assert_eq!(
        Plan::decode(&plan.encode()).unwrap_err().0,
        "an unknown handle kind"
    );
    // Bytes after the last table.
    let mut bytes = r.plan(&[]).encode();
    bytes.push(0);
    assert_eq!(
        Plan::decode(&bytes).unwrap_err().0,
        "bytes after the last table"
    );
}

// ---- the program hash (design 7.2): an object that was not made from this program never runs ----

/// A record for the plan of `SRC` with the layout of the running binary, made with `opts` and
/// recording `hash` when given (the hash of `PACK` and `opts` otherwise).
fn record_for(opts: &BuildOptions, hash: Option<[u8; PROGRAM_HASH_LEN]>) -> Vec<u8> {
    let layout = contract_layout().expect("the running layout");
    let plan = rig(SRC).plan(&[]).encode();
    record_with_hash(&layout.to_bytes(), layout.hash(), &plan, opts, hash)
}

/// Activates `object` against `id` and returns the refusal; the graph is released.
fn program_refusal(object: &[u8], id: &ProgramId<'_>, allow_hook_mode: bool) -> ActivateError {
    let mut r = rig(SRC);
    let root = r.call("make");
    let opts = ActivateOptions {
        allow_hook_mode,
        ..Default::default()
    };
    let e = activate_record(&mut r.machine, &mut r.fiber, object, id, root, opts)
        .expect_err("a record that was not made from this program");
    assert_eq!(e.path, "object");
    assert_eq!(r.drops(), 1, "the graph was released");
    e
}

#[test]
fn a_record_that_matches_the_program_activates() {
    let mut r = rig(SRC);
    let root = r.call("make");
    let object = record_for(&options(), None);
    let act = act_record(&mut r, root, &object).expect("the hash matches");
    act.deactivate(&mut r.machine);
}

#[test]
fn a_stale_object_another_colibri_and_other_options_are_refused_with_their_own_reason() {
    let object = record_for(&options(), None);
    // The program changed after the object was built: another pack.
    let stale = program_id(b"the pack of the tests, edited").unwrap();
    let e = program_refusal(&object, &stale, false);
    assert_eq!(e.reason, Reason::Program(HashMismatch::Differs));
    assert!(e.to_string().contains("stale object"), "{e}");
    // Another colibri build: the same pack and layout, another version.
    let other = program_id_for(PACK, "0.0.0-another").unwrap();
    let e = program_refusal(&object, &other, false);
    assert_eq!(e.reason, Reason::Program(HashMismatch::Differs));
    // Options that are not the ones the hash was made with: the record says vectorizer off, the
    // hash was computed with it on.
    let off = BuildOptions {
        vectorize: false,
        inline: 0,
        promote: false,
        ..options()
    };
    let mixed = record_for(&off, Some(id().hash(&options().encode(), &NO_SHIMS)));
    let e = program_refusal(&mixed, &id(), false);
    assert_eq!(e.reason, Reason::Program(HashMismatch::Differs));
    // A hash that is simply not the pack's.
    let wrong = record_for(&options(), Some([0x11; PROGRAM_HASH_LEN]));
    let e = program_refusal(&wrong, &id(), false);
    assert_eq!(e.reason, Reason::Program(HashMismatch::Differs));
    // Every one of those objects is fine for the program it was made from.
    {
        let (opts, version) = (&off, VERSION_OF_TESTS);
        let own = program_id_for(PACK, version).unwrap();
        let mut r = rig(SRC);
        let root = r.call("make");
        let object = record_for(opts, Some(own.hash(&opts.encode(), &NO_SHIMS)));
        let act = activate_record(
            &mut r.machine,
            &mut r.fiber,
            &object,
            &own,
            root,
            Default::default(),
        )
        .expect("an object made with these options from this program");
        act.deactivate(&mut r.machine);
    }
}

const VERSION_OF_TESTS: &str = "7.7.7";

#[test]
fn a_hook_mode_object_is_refused_unless_the_host_is_the_sanitizers() {
    let hook = BuildOptions {
        tsan: true,
        ..options()
    };
    let object = record_for(&hook, None);
    let e = program_refusal(&object, &id(), false);
    assert_eq!(e.reason, Reason::Program(HashMismatch::HookMode));
    let mut r = rig(SRC);
    let root = r.call("make");
    let opts = ActivateOptions {
        allow_hook_mode: true,
        ..Default::default()
    };
    let act = activate_record(&mut r.machine, &mut r.fiber, &object, &id(), root, opts)
        .expect("the sanitizer's host");
    act.deactivate(&mut r.machine);
}

/// A record whose code calls `host.gain` (`fn(Float) -> Float`) through shim 0.
fn record_calling_a_host_function(hash_of: Option<&[u8]>) -> Vec<u8> {
    let shims = encode_shim_table(&[ShimSpec {
        name: "host.gain",
        params: &[ShimTy::Float],
        ret: ShimTy::Float,
    }])
    .unwrap();
    let layout = contract_layout().expect("the running layout");
    let plan = rig(SRC).plan(&[]).encode();
    let hash = hash_of.map(|other| id().hash(&options().encode(), other));
    record_with_shims(
        &layout.to_bytes(),
        layout.hash(),
        &plan,
        &options(),
        hash,
        &shims,
    )
}

#[test]
fn the_host_shims_must_be_the_ones_the_record_names() {
    extern "C" fn gain() {}
    let object = record_calling_a_host_function(None);
    let activate_with = |shims: Option<ShimLookup>| {
        let mut r = rig(SRC);
        let root = r.call("make");
        let opts = ActivateOptions {
            host_shims: shims,
            ..Default::default()
        };
        let got = activate_record(&mut r.machine, &mut r.fiber, &object, &id(), root, opts);
        match got {
            Ok(act) => {
                act.deactivate(&mut r.machine);
                None
            }
            Err(e) => {
                assert_eq!(e.path, "object");
                assert_eq!(r.drops(), 1, "the graph was released");
                Some(e)
            }
        }
    };
    let shim = |params: &'static [ShimTy], ret| RtShim {
        ptr: gain as *const (),
        params,
        ret,
    };
    // A host with no shims: the record's code calls one, so it never runs.
    let e = activate_with(None).expect("refused");
    assert!(
        matches!(&e.reason, Reason::Shim(m) if m.contains("`host.gain`") && m.contains("no shim")),
        "{e}"
    );
    // A shim of another signature: the program was built against another interface.
    let wrong = |name: &str| (name == "host.gain").then(|| shim(&[ShimTy::Int], ShimTy::Float));
    let e = activate_with(Some(&wrong)).expect("refused");
    assert!(
        matches!(&e.reason, Reason::Shim(m) if m.contains("another interface")),
        "{e}"
    );
    // A null function pointer.
    let null = |name: &str| {
        (name == "host.gain").then(|| RtShim {
            ptr: std::ptr::null(),
            ..shim(&[ShimTy::Float], ShimTy::Float)
        })
    };
    let e = activate_with(Some(&null)).expect("refused");
    assert!(
        matches!(&e.reason, Reason::Shim(m) if m.contains("null")),
        "{e}"
    );
    // The host the code was compiled for.
    let right = |name: &str| (name == "host.gain").then(|| shim(&[ShimTy::Float], ShimTy::Float));
    assert!(activate_with(Some(&right)).is_none(), "activates");
}

#[test]
fn the_program_hash_covers_the_shim_table() {
    // The record names `host.gain`, but its hash was made with no shims: the table was not the
    // build's, and the hash says so before any shim is looked at.
    let object = record_calling_a_host_function(Some(&NO_SHIMS));
    let e = program_refusal(&object, &id(), false);
    assert_eq!(e.reason, Reason::Program(HashMismatch::Differs));
}

#[test]
fn options_that_are_not_options_are_refused() {
    // 48 bytes of the right length that no `BuildOptions` encodes (a reserved bit set).
    let layout = contract_layout().expect("the running layout");
    let plan = rig(SRC).plan(&[]).encode();
    let mut bad = options().encode();
    bad[1] |= 0x80;
    let object = build_blob(&BlobParts {
        layout_hash: layout.hash(),
        layout: &layout.to_bytes(),
        program_hash: &id().hash(&bad, &NO_SHIMS),
        entries: &[],
        fns: &[],
        stack_bound: 0,
        largest_frame: 0,
        options: &bad,
        literals: &[],
        plan: &plan,
        shims: &NO_SHIMS,
        slots: [0; colibri_rt_abi::object::SLOT_MASK_WORDS],
    })
    .expect("a record")
    .0;
    let e = program_refusal(&object, &id(), false);
    assert_eq!(e.reason, Reason::Program(HashMismatch::Options));
}

#[test]
fn the_header_io_abi_is_compared_even_when_the_numbers_say_otherwise() {
    // The `io_abi` of the header (offset 12) is refused on its own: the layout numbers and the
    // program hash are all right.
    let mut object = record_for(&options(), None);
    object[12..16].copy_from_slice(&(colibri_rt_abi::IOBLOCK_ABI + 1).to_le_bytes());
    let e = program_refusal(&object, &id(), false);
    assert!(
        matches!(&e.reason, Reason::Layout(m) if m.contains("IoBlock abi")),
        "{e}"
    );
}

#[test]
fn the_plan_of_a_record_carries_the_parameters_of_its_entries() {
    let r = rig(SRC);
    let plan = r.plan(&[]).with_entries(&r.program, &[r.fn_id("make")]);
    assert_eq!(plan.entries.len(), 1);
    let back = Plan::decode(&plan.encode()).expect("decodes");
    assert_eq!(back, plan);
    // A function the program lacks is left out; a repeated entry is one.
    let plan = r.plan(&[]).with_entries(
        &r.program,
        &[FnId(99_999), r.fn_id("make"), r.fn_id("make")],
    );
    assert_eq!(plan.entries.len(), 1);
    // The decoder refuses a count that the bytes cannot hold.
    let mut bytes = Plan::default().encode();
    let n = bytes.len();
    bytes[n - 4..].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(Plan::decode(&bytes).is_err());
}
