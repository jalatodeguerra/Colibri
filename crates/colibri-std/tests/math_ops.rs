//! The `math` functions that are VM operations (real-time design section 4): the interface marks
//! them with `@op(name)`, a call from a program is the instruction, and the registered host
//! function stays for whoever calls it by name. Results are `libm`'s, bit for bit.

use colibri_runtime::{Fn, Vm};

type Unary = fn(f64) -> f64;
type Binary = fn(f64, f64) -> f64;

const UNARY: &[(&str, Unary)] = &[
    ("sin", libm::sin),
    ("cos", libm::cos),
    ("tan", libm::tan),
    ("asin", libm::asin),
    ("acos", libm::acos),
    ("atan", libm::atan),
    ("sinh", libm::sinh),
    ("cosh", libm::cosh),
    ("tanh", libm::tanh),
    ("exp", libm::exp),
    ("exp2", libm::exp2),
    ("ln", libm::log),
    ("log2", libm::log2),
    ("log10", libm::log10),
    ("cbrt", libm::cbrt),
    ("trunc", libm::trunc),
];

const BINARY: &[(&str, Binary)] = &[
    ("atan2", libm::atan2),
    ("pow", libm::pow),
    ("hypot", libm::hypot),
];

const EDGES: &[f64] = &[
    0.0,
    -0.0,
    5e-324,
    -5e-324,
    0.1,
    0.5,
    -0.5,
    1.0,
    -1.0,
    2.5,
    -2.5,
    710.0,
    1e300,
    4503599627370496.0,
    f64::INFINITY,
    f64::NEG_INFINITY,
    f64::NAN,
];

fn vm_with(source: &str) -> Vm {
    let mut vm = Vm::builder().build();
    colibri_std::install(&mut vm).expect("installs");
    vm.load_source("main.colibri", source)
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
    vm
}

fn same(a: f64, b: f64) -> bool {
    a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan())
}

#[test]
fn the_math_interface_marks_the_operations_and_nothing_else() {
    let mut vm = Vm::builder().build();
    colibri_std::install(&mut vm).expect("installs");
    let text = vm.std_module("math").interface_text();
    let ops: Vec<&str> = text.lines().filter(|l| l.contains("@op(")).collect();
    assert_eq!(ops.len(), UNARY.len() + BINARY.len(), "{text}");
    for (name, _) in UNARY {
        let line = format!("@op({name}) fn {name}(x: float) -> float");
        assert!(ops.iter().any(|l| l.contains(&line)), "{line}\n{text}");
    }
    let (y, x) = ("y: float", "x: float");
    for (name, params) in [("atan2", (y, x)), ("pow", (x, y)), ("hypot", (x, y))] {
        let line = format!("@op({name}) fn {name}({}, {}) -> float", params.0, params.1);
        assert!(ops.iter().any(|l| l.contains(&line)), "{line}\n{text}");
    }
    // The exact operations and the helpers are still host calls.
    for name in [
        "sqrt",
        "floor",
        "ceil",
        "round",
        "fract",
        "radians",
        "degrees",
        "signf",
        "log",
        "lerp",
        "is_nan",
        "is_finite",
        "clampf",
        "min",
        "max",
        "clamp",
        "abs",
        "sign",
    ] {
        let declared = text
            .lines()
            .find(|l| l.contains(&format!("fn {name}(")))
            .unwrap_or_else(|| panic!("no `{name}` in\n{text}"));
        assert!(!declared.contains("@op"), "{declared}");
    }
}

/// Every operation, called as `math.f(x)` through the registered module: the instruction the
/// checker makes of it gives the `libm` bits of the function of that name.
#[test]
fn the_math_functions_of_a_program_are_the_libm_functions() {
    let mut source = String::from("import math\n");
    for (name, _) in UNARY {
        source.push_str(&format!(
            "fn f_{name}(x: float) -> float => math.{name}(x)\n"
        ));
    }
    for (name, _) in BINARY {
        source.push_str(&format!(
            "fn f_{name}(x: float, y: float) -> float => math.{name}(x, y)\n"
        ));
    }
    let mut vm = vm_with(&source);
    for (name, reference) in UNARY {
        let f: Fn<(f64,), f64> = vm.get_fn(&format!("f_{name}")).unwrap();
        for &x in EDGES {
            let got = f.call(&mut vm, (x,)).unwrap();
            assert!(same(got, reference(x)), "math.{name}({x:e}) = {got:e}");
        }
    }
    for (name, reference) in BINARY {
        let f: Fn<(f64, f64), f64> = vm.get_fn(&format!("f_{name}")).unwrap();
        for &x in EDGES {
            for &y in EDGES {
                let got = f.call(&mut vm, (x, y)).unwrap();
                assert!(
                    same(got, reference(x, y)),
                    "math.{name}({x:e}, {y:e}) = {got:e}"
                );
            }
        }
    }
}

/// `math.pow` stays a registered host function with its name and parameters (`x`, `y`): the
/// interface an embedder generates still declares it, so a program checked against an interface
/// written before the operations (no `@op`) still calls it, by its place in the interface.
#[test]
fn math_pow_stays_registered_with_its_signature() {
    let mut vm = Vm::builder().build();
    colibri_std::install(&mut vm).expect("installs");
    let text = vm.std_module("math").interface_text();
    assert!(
        text.contains("fn pow(x: float, y: float) -> float"),
        "{text}"
    );
    assert!(
        text.contains("fn hypot(x: float, y: float) -> float"),
        "{text}"
    );
    assert!(
        text.contains("fn atan2(y: float, x: float) -> float"),
        "{text}"
    );
    // Named arguments still bind by name through the operation.
    let mut vm = vm_with(
        "import math\nfn p() -> float => math.pow(y: 3.0, x: 2.0)\nfn a() -> float => math.atan2(x: 1.0, y: 0.0)\n",
    );
    let p: Fn<(), f64> = vm.get_fn("p").unwrap();
    assert_eq!(p.call(&mut vm, ()).unwrap(), 8.0);
    let a: Fn<(), f64> = vm.get_fn("a").unwrap();
    assert_eq!(a.call(&mut vm, ()).unwrap(), 0.0);
}

/// The functions of `math` that `@realtime` code may call and the compiler lowers
/// (`colibri_vm::aot::MATH_HOST_FNS`, real-time design 7.4.5): exactly these are marked, so a
/// function added or marked here is a decision for the compiler's table, not a surprise.
#[test]
fn exactly_the_realtime_functions_the_compiler_lowers_are_marked() {
    let mut vm = Vm::builder().build();
    colibri_std::install(&mut vm).expect("installs");
    let text = vm.std_module("math").interface_text();
    let mut marked: Vec<String> = text
        .lines()
        .filter(|l| l.contains("@realtime"))
        .map(|l| {
            let at = l.find("fn ").expect("a function") + 3;
            l[at..].split('(').next().expect("a name").to_string()
        })
        .collect();
    marked.sort();
    let mut want = vec![
        "sqrt",
        "floor",
        "ceil",
        "round",
        "fract",
        "radians",
        "degrees",
        "signf",
        "log",
        "lerp",
        "is_nan",
        "is_finite",
        "clampf",
        "min",
        "max",
        "clamp",
        "abs",
        "sign",
        "floor_div",
        "floor_mod",
        "gcd",
        "to_bits",
        "from_bits",
        "f32_to_bits",
        "f32_from_bits",
    ];
    want.sort();
    assert_eq!(marked, want, "{text}");
}

/// `x.min(y)` and `x.max(y)` of `float`: a `nan` operand is ignored, and equal zeros give `-0.0`
/// for `min` and `0.0` for `max` in either order (the compiled code gives the same, see
/// `tests/math_compiled.rs` and the tests of `colibri-vm`).
#[test]
fn float_min_and_max_of_zeros_and_nans_have_one_answer() {
    let mut vm = vm_with(
        "fn lo(a: float, b: float) -> float => a.min(b)\nfn hi(a: float, b: float) -> float => a.max(b)\n",
    );
    let lo: Fn<(f64, f64), f64> = vm.get_fn("lo").unwrap();
    let hi: Fn<(f64, f64), f64> = vm.get_fn("hi").unwrap();
    let bits = |f: f64| f.to_bits();
    for (a, b) in [(0.0, -0.0), (-0.0, 0.0)] {
        assert_eq!(
            bits(lo.call(&mut vm, (a, b)).unwrap()),
            bits(-0.0),
            "min({a:?}, {b:?})"
        );
        assert_eq!(
            bits(hi.call(&mut vm, (a, b)).unwrap()),
            bits(0.0),
            "max({a:?}, {b:?})"
        );
    }
    // With the same sign the answer is that zero.
    assert_eq!(bits(lo.call(&mut vm, (0.0, 0.0)).unwrap()), bits(0.0));
    assert_eq!(bits(hi.call(&mut vm, (-0.0, -0.0)).unwrap()), bits(-0.0));
    for (a, b, want) in [
        (f64::NAN, 2.0, 2.0),
        (2.0, f64::NAN, 2.0),
        (-1.0, 3.0, -1.0),
    ] {
        assert_eq!(bits(lo.call(&mut vm, (a, b)).unwrap()), bits(want));
    }
    assert_eq!(
        bits(hi.call(&mut vm, (f64::NAN, -2.0)).unwrap()),
        bits(-2.0)
    );
    assert!(lo.call(&mut vm, (f64::NAN, f64::NAN)).unwrap().is_nan());
}
