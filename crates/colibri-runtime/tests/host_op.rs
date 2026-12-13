//! `Registration::op`: marking a standard-library function as a VM operation (`@op(name)` in the
//! interface), and what it refuses.

use colibri_runtime::{Error, Vm};

fn refused(r: Result<(), Error>, wanted: &str) {
    match r {
        Err(Error::Registration { message, .. }) => {
            assert!(message.contains(wanted), "{message}");
        }
        other => panic!("expected a refusal containing {wanted:?}, got {other:?}"),
    }
}

#[test]
fn a_standard_function_marked_as_an_operation_says_so_in_its_interface() {
    let mut vm = Vm::builder().build();
    let mut m = vm.std_module("demo");
    m.register_fn_named("sin", ["x"], |x: f64| x.sin())
        .unwrap()
        .op("sin")
        .unwrap();
    m.register_fn_named("pow", ["x", "y"], |x: f64, y: f64| x.powf(y))
        .unwrap()
        .op("pow")
        .unwrap();
    m.register_fn_named("plain", ["x"], |x: f64| x).unwrap();
    let text = m.interface_text();
    assert!(
        text.contains("@op(sin) fn sin(x: float) -> float"),
        "{text}"
    );
    assert!(
        text.contains("@op(pow) fn pow(x: float, y: float) -> float"),
        "{text}"
    );
    assert!(text.contains("\nfn plain(x: float) -> float"), "{text}");
}

#[test]
fn an_operation_is_refused_where_the_checker_would_refuse_its_interface() {
    let mut vm = Vm::builder().build();
    // Not a standard module: the engine owns the operations.
    let mut mine = vm.module("physics");
    let r = mine
        .register_fn_named("sin", ["x"], |x: f64| x.sin())
        .unwrap()
        .op("sin");
    refused(r.map(|_| ()), "standard module");
    let mut m = vm.std_module("demo");
    // Not an operation of the VM.
    let r = m
        .register_fn_named("sine", ["x"], |x: f64| x.sin())
        .unwrap()
        .op("sine");
    refused(r.map(|_| ()), "not an operation");
    // Not the operation's signature: arity, parameter and result types.
    let r = m
        .register_fn_named("sin2", ["x", "y"], |x: f64, _y: f64| x.sin())
        .unwrap()
        .op("sin");
    refused(r.map(|_| ()), "takes 1 `float`");
    let r = m
        .register_fn_named("pow1", ["x"], |x: f64| x)
        .unwrap()
        .op("pow");
    refused(r.map(|_| ()), "takes 2 `float`");
    let r = m
        .register_fn_named("sin_int", ["x"], |x: i64| x as f64)
        .unwrap()
        .op("sin");
    refused(r.map(|_| ()), "returns a `float`");
    let r = m
        .register_fn_named("sin_f32", ["x"], |x: f32| x)
        .unwrap()
        .op("sin");
    refused(r.map(|_| ()), "returns a `float`");
    // What a refusal leaves behind is no operation: the interface still checks.
    let text = m.interface_text();
    assert!(!text.contains("@op"), "{text}");
}
