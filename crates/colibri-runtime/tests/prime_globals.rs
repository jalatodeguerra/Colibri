//! `prime_process_globals` builds the lazily initialised process-wide state of the engine up front,
//! so that none of it falls on a thread that must not pay for it. This file has one test and so a
//! process of its own: nothing before it has loaded a program or made a table.

use colibri_runtime as colibri;

#[test]
fn priming_builds_every_lazy_global_and_a_vm_on_a_fresh_thread_finds_them_ready() {
    assert!(!colibri_core::ordered::table_seed_is_set());
    assert!(!colibri_check::globals_are_primed());
    assert!(!colibri_vm::native_layout_is_primed());

    colibri::prime_process_globals();

    assert!(colibri_core::ordered::table_seed_is_set(), "table seed");
    assert!(colibri_check::globals_are_primed(), "prelude and defaults");
    assert_eq!(
        colibri_vm::native_layout_is_primed(),
        colibri::NATIVE_AVAILABLE,
        "the layout probe runs exactly when there is a native tier"
    );
    // Idempotent, and a host-set seed is refused now: the one drawn stays.
    colibri::prime_process_globals();
    assert!(!colibri::set_table_seed(3));

    // A program that makes a map, loaded and run on a thread that never primed anything, works.
    std::thread::spawn(|| {
        let mut vm = colibri::Vm::builder().stdout_null().build();
        vm.load_source(
            "a.colibri",
            "fn f() -> int {\n    let mut m: Map[str, int] = {:}\n    m[\"a\"] = 4\n    return m[\"a\"]\n}\n",
        )
        .unwrap();
        let f = vm.get_fn::<(), i64>("f").unwrap();
        assert_eq!(f.call(&mut vm, ()).unwrap(), 4);
    })
    .join()
    .unwrap();
}
