//! Tuples of up to 8 values cross the boundary in both directions, as `Args` goes to 8.

use colibri_runtime as colibri;

const SRC: &str = "
fn describe() -> (int, str, float, float, float, int) {
    return (7, \"gain\", 0.0, 1.0, 0.5, 3)
}

fn eight() -> (int, int, int, int, int, int, int, int) => (1, 2, 3, 4, 5, 6, 7, 8)

fn five() -> (int, bool, str, float, int) => (1, true, \"x\", 2.5, 5)

fn total(t: (int, int, int, int, int, int, int, int)) -> int {
    return t.0 + t.1 + t.2 + t.3 + t.4 + t.5 + t.6 + t.7
}

fn swap(t: (int, int, int, int, int)) -> (int, int, int, int, int) {
    return (t.4, t.3, t.2, t.1, t.0)
}
";

fn vm() -> colibri::Vm {
    let mut vm = colibri::Vm::builder().build();
    vm.load_source("main.colibri", SRC)
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
    vm
}

#[test]
fn a_script_returns_a_six_field_tuple() {
    let mut vm = vm();
    let f = vm
        .get_fn::<(), (i64, String, f64, f64, f64, i64)>("describe")
        .unwrap();
    let got = f.call(&mut vm, ()).unwrap();
    assert_eq!(got, (7, "gain".to_string(), 0.0, 1.0, 0.5, 3));
}

#[test]
fn tuples_of_five_to_eight_come_back() {
    let mut vm = vm();
    let f = vm
        .get_fn::<(), (i64, i64, i64, i64, i64, i64, i64, i64)>("eight")
        .unwrap();
    assert_eq!(f.call(&mut vm, ()).unwrap(), (1, 2, 3, 4, 5, 6, 7, 8));
    let f = vm
        .get_fn::<(), (i64, bool, String, f64, i64)>("five")
        .unwrap();
    assert_eq!(
        f.call(&mut vm, ()).unwrap(),
        (1, true, "x".to_string(), 2.5, 5)
    );
}

#[test]
fn tuples_of_five_to_eight_go_in() {
    let mut vm = vm();
    let total = vm
        .get_fn::<((i64, i64, i64, i64, i64, i64, i64, i64),), i64>("total")
        .unwrap();
    assert_eq!(
        total.call(&mut vm, ((1, 2, 3, 4, 5, 6, 7, 8),)).unwrap(),
        36
    );
    let swap = vm
        .get_fn::<((i64, i64, i64, i64, i64),), (i64, i64, i64, i64, i64)>("swap")
        .unwrap();
    assert_eq!(
        swap.call(&mut vm, ((1, 2, 3, 4, 5),)).unwrap(),
        (5, 4, 3, 2, 1)
    );
}
