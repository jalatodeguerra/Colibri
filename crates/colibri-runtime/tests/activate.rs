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
fn grab_make() { grab(make()) }
fn grab_make_bad() { grab(make_bad()) }
fn drops_seen() -> int { return drops }
fn answer() -> int { return 42 }
"#;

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
#[cfg(aot_tier)]
fn drops(vm: &mut colibri::Vm) -> i64 {
    vm.get_fn::<(), i64>("drops_seen")
        .unwrap()
        .call(vm, ())
        .unwrap()
}

/// Runs `f` (a function of the program that passes its object to `grab`) and returns the object.
#[cfg(aot_tier)]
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

#[cfg(aot_tier)]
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
}
