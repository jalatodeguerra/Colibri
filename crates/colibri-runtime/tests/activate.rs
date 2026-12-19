//! The embedding side of handing a graph to compiled code (realtime design 8.3): `Vm::quiesce`,
//! `Vm::activate`, `Vm::deactivate`. The walk itself is tested in `colibri-vm`
//! (`aot::tests_activate`); this checks the door: a value the host got from a call goes in,
//! refusals name a path and free the graph, and the token gives it back.

use std::cell::RefCell;
use std::rc::Rc;

use colibri_runtime as colibri;

const SRC: &str = r#"
let mut drops = 0
class Voice { gain: float, buf: List[float] }
class Proc { xs: List[float], voices: List[Voice], n: int }
impl Drop for Proc { fn drop(self) { drops += 1 } }
class Bad { m: Map[int, int] }
fn voice(g: float) -> Voice { return Voice { gain: g, buf: [g, g] } }
fn make() -> Proc {
    let a = voice(1.0)
    let b = voice(2.0)
    let vs = [a, b]
    let xs = [1.0, 2.0]
    return Proc { xs: xs, voices: vs, n: 0 }
}
fn make_bad() -> Bad {
    let m = Map[int, int]()
    m[1] = 2
    return Bad { m: m }
}
interface Stage { fn step(self) -> int }
impl Stage for Voice { fn step(self) -> int => 1 }
fn make_stage() -> Stage {
    let s: Stage = voice(1.0)
    return s
}
struct Pair { a: int }
fn make_pair() -> Pair => Pair { a: 1 }
fn through_stage(s: Stage) -> int => s.step()
class Tap { s: BufferSlot[float], k: int }
fn make_tap(s: BufferSlot[float]) -> Tap => Tap { s: s, k: 1 }
let mut KEPT: List[BufferSlot[float]] = []
fn make_tap_keeping(s: BufferSlot[float]) -> Tap {
    KEPT.push(s)
    return Tap { s: s, k: 1 }
}
fn kept_latch() -> bool => KEPT[0].latch()
fn kept_len() -> int => KEPT[0].current().len()
fn kept_swapped() -> bool => KEPT[0].swapped()
class RingTap { q: Ring[int], r: Ring[int] }
fn make_ring_tap(q: Ring[int], r: Ring[int]) -> RingTap => RingTap { q: q, r: r }
fn pop_or(q: Ring[int]) -> int => q.try_pop_or(-1)
fn push(q: Ring[int], v: int) -> bool => q.try_push_from(v)
fn grab_make() { grab(make()) }
fn grab_make_bad() { grab(make_bad()) }
fn drops_seen() -> int { return drops }
fn answer() -> int { return 42 }
fn tick(a: Atomic[int], p: ParamValues) -> int { return 1 }
fn grab_atomic() { grab(Atomic[int](1)) }
fn grab_params() { grab(ParamValues(2)) }
const RATE = 0.5
const TABLE = [1.0, 2.0]
fn seven() -> int { return 7 }
const COUNT = -seven()
let ON = true
"#;

/// The audio side's latch of the graph's slots: these tests call it between entries, with no
/// compiled code running.
fn latch_all(act: &colibri::Activation) -> colibri::SlotLatch {
    // SAFETY: nothing runs on the graph (no compiled code in these tests).
    unsafe { act.latch_slots() }
}

type Slot = Rc<RefCell<Option<colibri::Value>>>;

/// A `Vm` with the program loaded and the slot that `grab` fills: how the host gets a class
/// object out of a call (the object is what the host function was given).
fn vm() -> (colibri::Vm, Slot) {
    let mut vm = colibri::Vm::builder().build();
    let slot: Slot = Rc::default();
    let into = Rc::clone(&slot);
    vm.register_fn("grab", move |v: colibri::Value| {
        *into.borrow_mut() = Some(v);
    })
    .unwrap();
    vm.load_source("main.colibri", SRC).expect("loads");
    (vm, slot)
}

/// How many `Drop` hooks of `Proc` have run.
fn drops(vm: &mut colibri::Vm) -> i64 {
    vm.get_fn::<(), i64>("drops_seen")
        .unwrap()
        .call(vm, ())
        .unwrap()
}

/// Runs `f` (a function of the program that passes its object to `grab`) and returns the object.
fn grabbed(vm: &mut colibri::Vm, slot: &Slot, f: &str) -> colibri::Value {
    vm.get_fn::<(), ()>(f).unwrap().call(vm, ()).unwrap();
    // What the finished call left in the registers goes, so only the host's value holds the graph.
    vm.quiesce().expect("idle");
    slot.borrow_mut().take().expect("grab ran")
}

#[test]
fn quiesce_on_an_idle_vm_reports_what_it_dropped_and_is_repeatable() {
    let (mut vm, _slot) = vm();
    let f = vm.get_fn::<(), i64>("answer").unwrap();
    assert_eq!(f.call(&mut vm, ()).unwrap(), 42);
    let first = vm.quiesce().expect("an idle Vm quiesces");
    assert_eq!(first.dropped, 0, "scalars leave nothing behind");
    assert_eq!(vm.quiesce().unwrap().dropped, 0);
}

#[test]
fn quiesce_refuses_while_an_entry_is_running() {
    let mut vm = colibri::Vm::builder().build();
    let mut fs = colibri::MemoryFs::new();
    fs.insert("main.colibri", "wait(1.0)\n");
    vm.load_from_deferred(
        &fs,
        colibri::Entry::File(std::path::Path::new("main.colibri")),
    )
    .unwrap();
    vm.start_entry().unwrap();
    assert!(vm.quiescence().entry_running);
    assert_eq!(
        vm.quiesce().unwrap_err(),
        colibri::QuiesceError::EntryRunning
    );
}

mod activation {
    use super::*;

    #[test]
    fn a_graph_built_through_locals_activates_and_deactivates_cleanly() {
        let (mut vm, slot) = vm();
        let root = grabbed(&mut vm, &slot, "grab_make");
        let act = vm.activate(root).expect("the graph is clean");
        assert!(act.root_addr().is_some());
        assert!(act.stats().nodes >= 5, "{:?}", act.stats());
        assert_eq!(
            drops(&mut vm),
            0,
            "the graph is alive while compiled code may run on it"
        );
        vm.deactivate(act);
        assert_eq!(
            drops(&mut vm),
            1,
            "deactivate frees the graph, here, and its `Drop` ran"
        );
    }

    /// A class value comes out of a call as a `Value` with no host function to hand it to, and
    /// goes to `activate`; an interface value is accepted the same way, and only as a result.
    #[test]
    fn a_class_result_is_taken_with_get_fn_and_activated() {
        let (mut vm, _slot) = vm();
        let make = vm.get_fn::<(), colibri::Value>("make").unwrap();
        vm.get_fn::<(), colibri::Value>("make_stage").unwrap();
        let root = make.call(&mut vm, ()).unwrap();
        let act = vm.activate(root).expect("the graph is clean");
        assert!(act.stats().nodes >= 5, "{:?}", act.stats());
        vm.deactivate(act);
        assert_eq!(drops(&mut vm), 1);
        // A struct and an int are not objects, and an argument is never taken as a `Value`.
        assert!(vm.get_fn::<(), colibri::Value>("make_pair").is_err());
        assert!(vm.get_fn::<(), colibri::Value>("answer").is_err());
        assert!(
            vm.get_fn::<(colibri::Value,), i64>("through_stage")
                .is_err()
        );
    }

    /// The audio side latches every `BufferSlot` of the activated graph through the activation
    /// (design 8.3): a buffer published by the host shows as the slot's current one.
    #[test]
    fn latch_slots_takes_what_the_host_published_into_every_slot_of_the_graph() {
        let (mut vm, _slot) = vm();
        let s = colibri::BufferSlot::<f64>::new();
        let make = vm
            .get_fn::<(colibri::BufferSlot<f64>,), colibri::Value>("make_tap")
            .unwrap();
        let root = make.call(&mut vm, (s.clone(),)).unwrap();
        vm.quiesce().expect("idle");
        let act = vm.activate(root).expect("a slot in a field is accepted");
        assert_eq!(act.slot_count(), 1);
        // Nothing published: nothing swaps.
        assert_eq!(latch_all(&act), colibri::SlotLatch::default());
        s.publish(&[1.0, 2.0, 3.0]).unwrap();
        let report = latch_all(&act);
        assert_eq!(report.swapped, 1);
        assert_eq!(report.busy, 0);
        // A second latch with nothing new leaves the buffer.
        assert_eq!(latch_all(&act).swapped, 0);
        // The audio side is the activation's: the host's own reads of it are busy until it ends.
        assert!(s.current().is_err());
        vm.deactivate(act);
        assert_eq!(s.current().unwrap(), vec![1.0, 2.0, 3.0]);
        assert!(!s.swapped().unwrap(), "the last latch installed nothing");
        drop(s);
    }

    #[test]
    fn a_refused_graph_names_the_path_and_is_freed() {
        let (mut vm, slot) = vm();
        let root = grabbed(&mut vm, &slot, "grab_make_bad");
        let Err(err) = vm.activate(root) else {
            panic!("a map is refused")
        };
        assert!(err.to_string().contains("root.m"), "{err}");
    }

    #[test]
    fn activate_refuses_while_an_entry_is_running() {
        let mut vm = colibri::Vm::builder().build();
        let mut fs = colibri::MemoryFs::new();
        fs.insert("main.colibri", "wait(1.0)\n");
        vm.load_from_deferred(
            &fs,
            colibri::Entry::File(std::path::Path::new("main.colibri")),
        )
        .unwrap();
        vm.start_entry().unwrap();
        assert!(vm.quiescence().entry_running);
        // An error, as from `quiesce`, not the machine's debug-build panic on a live frame.
        let Err(err) = vm.activate(colibri::Value::int(1)) else {
            panic!("an entry is running")
        };
        assert!(err.to_string().contains("entry"), "{err}");
    }

    /// The pack bytes the records of this file were built from, and what a runner computes from
    /// them (no compiler is needed for that).
    const PACK: &[u8] = b"the pack of the runtime tests";

    fn id() -> colibri::ProgramId<'static> {
        colibri::program_id(PACK).expect("a 64-bit target")
    }

    fn options() -> colibri_rt_abi::hash::BuildOptions {
        colibri_rt_abi::hash::BuildOptions {
            budget: true,
            vectorize: true,
            inline: 0,
            promote: false,
            tsan: false,
            rt_audit: false,
            runtime_stack: 65536,
            policy: [0; 32],
        }
    }

    /// The record of a build for the loaded program: the running layout, the activation plan
    /// (`consts` are module values by name), no code. What a plug-in host's build links into a
    /// plugin, minus the functions.
    fn record(vm: &colibri::Vm, consts: &[&str]) -> Vec<u8> {
        record_with_shims(vm, consts, &[0; 4])
    }

    /// [`record`] whose code calls the host functions of the shim table `shims`.
    fn record_with_shims(vm: &colibri::Vm, consts: &[&str], shims: &[u8]) -> Vec<u8> {
        use colibri_vm::activate::{Plan, contract_layout};
        let options = options().encode();
        let program = vm.program().expect("a program is loaded");
        let ids: Vec<_> = consts
            .iter()
            .map(|n| {
                let i = program.globals.iter().position(|g| g.name == *n).expect(n);
                colibri_check::hir::GlobalId(i as u32)
            })
            .collect();
        let layout = contract_layout().expect("the running layout");
        colibri_rt_abi::object::build_blob(&colibri_rt_abi::object::BlobParts {
            layout_hash: layout.hash(),
            layout: &layout.to_bytes(),
            program_hash: &id().hash(&options, shims),
            entries: &[],
            fns: &[],
            stack_bound: 0,
            largest_frame: 0,
            options: &options,
            literals: &[],
            plan: &Plan::from_program(program, &ids).encode(),
            shims,
            slots: [0; colibri_rt_abi::object::SLOT_MASK_WORDS],
        })
        .expect("a record")
        .0
    }

    #[test]
    fn a_runner_without_the_compiler_activates_from_the_record() {
        // This test file is built without the `aot` feature: no compiler is in the build, and
        // the object record alone carries what the walk needs (design 8.3, 7.4.6).
        let (mut vm, slot) = vm();
        let object = record(&vm, &["RATE", "TABLE"]);
        let root = grabbed(&mut vm, &slot, "grab_make");
        let act = vm
            .activate_object(root, &object, &id())
            .expect("the record fits");
        assert!(act.root_addr().is_some());
        // The key that selects the root's entries is its class's type number, as a build's
        // `--implements` keys the entries of each implementing class.
        let proc_type = vm
            .program()
            .expect("a program is loaded")
            .types
            .iter()
            .position(|t| t.name == "Proc")
            .expect("the class Proc");
        assert_eq!(act.entry_key(), proc_type as u64);
        let entries = act.const_entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            (entries[0].kind, entries[0].payload),
            (colibri_rt_abi::CONST_FLOAT, 0.5f64.to_bits())
        );
        assert_eq!(entries[1].kind, colibri_rt_abi::CONST_OBJ);
        assert_ne!(entries[1].payload, 0);
        assert_eq!(drops(&mut vm), 0);
        vm.deactivate(act);
        assert_eq!(drops(&mut vm), 1);
    }

    /// The ids of module values by name, as the compiler's `Compiled::consts` gives them.
    fn ids(vm: &colibri::Vm, names: &[&str]) -> Vec<colibri::reflect::GlobalId> {
        let program = vm.program().expect("a program is loaded");
        names
            .iter()
            .map(|n| {
                let i = program.globals.iter().position(|g| g.name == *n).expect(n);
                colibri::reflect::GlobalId(i as u32)
            })
            .collect()
    }

    #[test]
    fn the_program_path_fills_the_const_table_as_the_record_path_does() {
        // An embedder that compiled the program in this process (no record) gives the module
        // values its code reads; the table must be the one a runner gets from the record.
        let names = ["TABLE", "RATE", "COUNT", "ON"];
        let (mut a, slot_a) = vm();
        let object = record(&a, &names);
        let root = grabbed(&mut a, &slot_a, "grab_make");
        let by_record = a
            .activate_object(root, &object, &id())
            .expect("the record fits");
        let (mut b, slot_b) = vm();
        let consts = ids(&b, &names);
        let root = grabbed(&mut b, &slot_b, "grab_make");
        let by_program = b
            .activate_with_consts(root, &consts)
            .expect("the program path fits");
        let (x, y) = (by_record.const_entries(), by_program.const_entries());
        assert_eq!(x.len(), names.len());
        assert_eq!(y.len(), names.len());
        for (i, (x, y)) in x.iter().zip(y).enumerate() {
            assert_eq!(x.kind, y.kind, "{}", names[i]);
            if x.kind == colibri_rt_abi::CONST_OBJ {
                // Each instance's own private copy.
                assert!(x.payload != 0 && y.payload != 0, "{}", names[i]);
            } else {
                assert_eq!(x.payload, y.payload, "{}: bit for bit", names[i]);
            }
        }
        assert_eq!(
            [y[1].kind, y[2].kind, y[3].kind],
            [
                colibri_rt_abi::CONST_FLOAT,
                colibri_rt_abi::CONST_INT,
                colibri_rt_abi::CONST_BOOL
            ]
        );
        assert_eq!(
            (y[1].payload, y[2].payload, y[3].payload),
            (0.5f64.to_bits(), (-7i64) as u64, 1)
        );
        assert_eq!(by_record.stats(), by_program.stats());
        a.deactivate(by_record);
        b.deactivate(by_program);
        assert_eq!((drops(&mut a), drops(&mut b)), (1, 1));
        // Without the list, the program path checks the graph and has no table.
        let root = grabbed(&mut b, &slot_b, "grab_make");
        let plain = b.activate(root).expect("the graph is clean");
        assert!(plain.const_entries().is_empty());
        b.deactivate(plain);
        // A list that names a module value the program does not have is refused, not a panic.
        let root = grabbed(&mut b, &slot_b, "grab_make");
        let err = b
            .activate_with_consts(root, &[colibri::reflect::GlobalId(u32::MAX)])
            .err()
            .expect("no such module value");
        assert!(
            matches!(err.reason, colibri::ActivateReason::Object(_)),
            "{err}"
        );
        assert_eq!(drops(&mut b), 3, "the refused graph was released");
    }

    #[test]
    fn an_embedder_can_match_on_the_reason_of_a_refusal() {
        let (mut vm, slot) = vm();
        let root = grabbed(&mut vm, &slot, "grab_make_bad");
        let err = vm.activate(root).err().expect("a map is refused");
        assert_eq!(err.path, "root.m");
        match &err.reason {
            colibri::ActivateReason::Refused(what) => assert!(what.contains("map"), "{what}"),
            other => panic!("{other:?}"),
        }
        // A record for another layout: the reason says so, the path is the object, and the
        // graph that was handed over is released.
        let mut object = record(&vm, &[]);
        object[12..16].copy_from_slice(&1u32.to_le_bytes());
        let root = grabbed(&mut vm, &slot, "grab_make");
        let err = vm
            .activate_object(root, &object, &id())
            .err()
            .expect("an IoBlock of another abi");
        assert_eq!(err.path, "object");
        assert!(
            matches!(err.reason, colibri::ActivateReason::Layout(_)),
            "{err}"
        );
        assert_eq!(drops(&mut vm), 1);
        let root = grabbed(&mut vm, &slot, "grab_make");
        let err = vm
            .activate_object(root, b"not a record", &id())
            .err()
            .expect("not a record");
        assert!(
            matches!(err.reason, colibri::ActivateReason::Object(_)),
            "{err}"
        );
        assert_eq!(drops(&mut vm), 2);
    }

    #[test]
    fn a_record_made_from_another_program_never_runs() {
        // No compiler here either: the runner knows the pack it loaded and the record it links.
        let (mut vm, slot) = vm();
        let object = record(&vm, &[]);
        // The pack it loaded is not the one the object was made from (a stale object).
        let stale = colibri::program_id(b"the pack, edited since").unwrap();
        let root = grabbed(&mut vm, &slot, "grab_make");
        let err = vm
            .activate_object(root, &object, &stale)
            .err()
            .expect("a stale object");
        assert_eq!(err.path, "object");
        assert_eq!(
            err.reason,
            colibri::ActivateReason::Program(colibri::HashMismatch::Differs)
        );
        assert!(err.to_string().contains("stale object"), "{err}");
        assert_eq!(drops(&mut vm), 1, "the graph was released");
        // The right pack runs.
        let root = grabbed(&mut vm, &slot, "grab_make");
        let act = vm.activate_object(root, &object, &id()).expect("its own");
        vm.deactivate(act);
    }

    /// A host that is not `colibri` gives its shims by name; the record says which the code calls
    /// and with what signature, and a host without them, or with another signature, never runs
    /// the code.
    #[test]
    fn a_record_whose_code_calls_a_host_function_needs_the_hosts_shim() {
        use colibri::{RtShim, ShimTy};
        extern "C" fn gain() {}
        let shims =
            colibri_rt_abi::object::encode_shim_table(&[colibri_rt_abi::object::ShimSpec {
                name: "host.gain",
                params: &[ShimTy::Float],
                ret: ShimTy::Float,
            }])
            .unwrap();
        let (mut vm, slot) = vm();
        let object = record_with_shims(&vm, &[], &shims);
        // `activate_object` is a host with no shims.
        let root = grabbed(&mut vm, &slot, "grab_make");
        let err = vm
            .activate_object(root, &object, &id())
            .err()
            .expect("no shim for host.gain");
        assert_eq!(err.path, "object");
        assert!(
            matches!(&err.reason, colibri::ActivateReason::Shim(m) if m.contains("`host.gain`")),
            "{err}"
        );
        assert_eq!(drops(&mut vm), 1, "the graph was released");
        let shim = |ret| RtShim {
            ptr: gain as *const (),
            params: &[ShimTy::Float],
            ret,
        };
        let root = grabbed(&mut vm, &slot, "grab_make");
        let err = vm
            .activate_object_with_shims(root, &object, &id(), &|_| Some(shim(ShimTy::Int)))
            .err()
            .expect("another signature");
        assert!(
            matches!(&err.reason, colibri::ActivateReason::Shim(m) if m.contains("another interface")),
            "{err}"
        );
        assert_eq!(drops(&mut vm), 2);
        let root = grabbed(&mut vm, &slot, "grab_make");
        let act = vm
            .activate_object_with_shims(root, &object, &id(), &|name| {
                (name == "host.gain").then(|| shim(ShimTy::Float))
            })
            .expect("the host the code was built for");
        vm.deactivate(act);
    }

    #[test]
    fn the_handle_check_of_an_argument_needs_the_record_and_not_the_program() {
        use colibri_vm::activate::Plan;
        let (mut vm, slot) = vm();
        let program = vm.program().expect("loaded");
        let tick = program.fn_by_name("tick").expect("tick");
        let plan = Plan::from_program(program, &[]).with_entries(program, &[tick]);
        // Out of the record, as a runner has it.
        let layout = colibri_vm::activate::contract_layout().unwrap();
        let options = options().encode();
        let object = colibri_rt_abi::object::build_blob(&colibri_rt_abi::object::BlobParts {
            layout_hash: layout.hash(),
            layout: &layout.to_bytes(),
            program_hash: &id().hash(&options, &[0; 4]),
            entries: &[],
            fns: &[],
            stack_bound: 0,
            largest_frame: 0,
            options: &options,
            literals: &[],
            plan: &plan.encode(),
            shims: &[0; 4],
            slots: [0; colibri_rt_abi::object::SLOT_MASK_WORDS],
        })
        .unwrap()
        .0;
        let plan = colibri::plan_of(&object).expect("the plan of the record");
        let atomic = grabbed(&mut vm, &slot, "grab_atomic");
        let params = grabbed(&mut vm, &slot, "grab_params");
        colibri::check_handle_param(&plan, tick.0, 0, &atomic).expect("an Atomic[int]");
        colibri::check_handle_param(&plan, tick.0, 1, &params).expect("a ParamValues");
        let err = colibri::check_handle_param(&plan, tick.0, 1, &atomic).expect_err("not params");
        assert!(
            matches!(err.reason, colibri::ActivateReason::WrongHandleKind { .. }),
            "{err}"
        );
        let err = colibri::check_handle_param(&plan, tick.0, 5, &atomic).expect_err("no such");
        assert!(
            matches!(err.reason, colibri::ActivateReason::Object(_)),
            "{err}"
        );
        assert!(colibri::plan_of(b"nope").is_err());
    }

    #[test]
    fn a_fault_stops_the_root_and_the_guards_come_back() {
        let (mut vm, slot) = vm();
        let root = grabbed(&mut vm, &slot, "grab_make");
        let mut act = vm.activate(root).unwrap();
        act.mark_faulted();
        assert!(act.is_faulted());
        assert_eq!(act.root_addr(), None);
        act.restore_guards();
        vm.deactivate(act);
    }

    /// A copy of a slot's handle outside the graph (kept in a module global by the function that
    /// built it) is the interpreter's way to latch, read and so free the buffer compiled code
    /// reads: for as long as the graph is active the audio side is held, so those calls fail.
    #[test]
    fn a_copy_of_a_slot_outside_the_graph_is_busy_while_active() {
        let (mut vm, _slot) = vm();
        let s = colibri::BufferSlot::<f64>::new();
        let make = vm
            .get_fn::<(colibri::BufferSlot<f64>,), colibri::Value>("make_tap_keeping")
            .unwrap();
        let latch = vm.get_fn::<(), bool>("kept_latch").unwrap();
        let len = vm.get_fn::<(), i64>("kept_len").unwrap();
        let swapped = vm.get_fn::<(), bool>("kept_swapped").unwrap();
        let root = make.call(&mut vm, (s.clone(),)).unwrap();
        vm.quiesce().expect("idle");
        let act = vm.activate(root).expect("a slot in a field is accepted");
        s.publish(&[1.0, 2.0]).unwrap();
        for e in [
            latch.call(&mut vm, ()).unwrap_err().to_string(),
            len.call(&mut vm, ()).unwrap_err().to_string(),
            swapped.call(&mut vm, ()).unwrap_err().to_string(),
        ] {
            assert!(e.contains("audio side") && e.contains("in use"), "{e}");
        }
        // The host's own copy is the same slot, so it is refused as well; the host latches
        // through the activation, and publishes and collects as before.
        assert!(s.latch().is_err());
        assert!(s.current().is_err());
        assert_eq!(s.collect(), Ok(0));
        assert_eq!(latch_all(&act).swapped, 1);
        s.publish(&[3.0]).unwrap();
        assert_eq!(latch_all(&act).swapped, 1);
        assert_eq!(s.collect(), Ok(1), "the first buffer came back");
        vm.deactivate(act);
        // Deactivated: the sides are free again and the buffer is the one last latched.
        assert_eq!(len.call(&mut vm, ()).unwrap(), 1);
        assert_eq!(s.current().unwrap(), vec![3.0]);
        assert!(!latch.call(&mut vm, ()).unwrap());
        assert!(swapped.call(&mut vm, ()).is_ok());
    }

    /// A slot that is in the graph of a live activation cannot be activated again, and a refusal
    /// leaves the first activation's hold alone and takes none of its own.
    #[test]
    fn a_slot_shared_by_two_activations_refuses_the_second() {
        let (mut vm, _slot) = vm();
        let s = colibri::BufferSlot::<f64>::new();
        let make = vm
            .get_fn::<(colibri::BufferSlot<f64>,), colibri::Value>("make_tap")
            .unwrap();
        let first = make.call(&mut vm, (s.clone(),)).unwrap();
        let second = make.call(&mut vm, (s.clone(),)).unwrap();
        vm.quiesce().expect("idle");
        let act = vm.activate(first).expect("the first holds the slot");
        // `second` is held by a local of the host only; the vm is idle.
        let Err(err) = vm.activate(second) else {
            panic!("the slot is held")
        };
        assert!(
            matches!(err.reason, colibri::ActivateReason::SlotInUse),
            "{err}"
        );
        assert!(err.to_string().contains("root.s"), "{err}");
        assert!(s.latch().is_err(), "still held by the first");
        vm.deactivate(act);
        assert_eq!(s.latch(), Ok(false), "released by deactivate");
    }

    /// The walk lists the rings; a host holds the end its processor uses, and the interpreter's
    /// use of that end (a copy outside the graph) is busy while the other end works.
    #[test]
    fn a_held_ring_end_is_busy_for_the_interpreter_only() {
        let (mut vm, _slot) = vm();
        let q = colibri::Ring::<i64>::new(4).unwrap();
        let r = colibri::Ring::<i64>::new(4).unwrap();
        let make = vm
            .get_fn::<(colibri::Ring<i64>, colibri::Ring<i64>), colibri::Value>("make_ring_tap")
            .unwrap();
        let pop = vm.get_fn::<(colibri::Ring<i64>,), i64>("pop_or").unwrap();
        let push = vm
            .get_fn::<(colibri::Ring<i64>, i64), bool>("push")
            .unwrap();
        let root = make.call(&mut vm, (q.clone(), r.clone())).unwrap();
        vm.quiesce().expect("idle");
        let act = vm.activate(root).expect("rings in fields are accepted");
        assert_eq!(act.ring_count(), 2);
        let hold = act
            .hold_ring_end(0, colibri::RingEnd::Consumer)
            .expect("in range")
            .expect("free");
        assert!(act.hold_ring_end(2, colibri::RingEnd::Consumer).is_none());
        assert_eq!(hold.end(), colibri::RingEnd::Consumer);
        // Held twice: refused.
        assert_eq!(
            act.hold_ring_end(0, colibri::RingEnd::Consumer)
                .unwrap()
                .unwrap_err(),
            colibri::RingBusy { producer: false }
        );
        // The producer end still works from a script, and the consumer end does not.
        assert!(push.call(&mut vm, (q.clone(), 5)).unwrap());
        let e = pop.call(&mut vm, (q.clone(),)).unwrap_err().to_string();
        assert!(e.contains("consumer end") && e.contains("in use"), "{e}");
        assert!(q.try_pop().is_err());
        // The other ring is not held.
        assert_eq!(pop.call(&mut vm, (r.clone(),)).unwrap(), -1);
        drop(hold);
        assert_eq!(pop.call(&mut vm, (q.clone(),)).unwrap(), 5);
        // A producer hold from the ring type itself, with no activation.
        let hold = q.hold_end(colibri::RingEnd::Producer).unwrap();
        assert!(push.call(&mut vm, (q.clone(), 6)).is_err());
        assert!(q.try_push(7).is_err());
        drop(hold);
        assert_eq!(q.try_push(7), Ok(true));
        vm.deactivate(act);
    }
}
