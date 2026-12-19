//! The `math` host functions in compiled `@realtime` code (real-time design 4, 7.4.5): each of
//! the 25 that are marked realtime, called from a compiled function, gives the bits the registered
//! function gives in the interpreter, and the ones that check their arguments fault with the code
//! the interpreter's panic stands for, in the same function on the same line.
//!
//! The compiled side is the ahead-of-time compiler into an in-process JIT module (tests only),
//! run on the baseline instruction set of the target (SSE2 on x86-64), so that a rounding that
//! would be a libcall there is seen.

#![cfg(all(
    any(target_arch = "x86_64", target_arch = "aarch64"),
    target_pointer_width = "64",
    not(target_family = "wasm"),
    not(all(windows, target_arch = "aarch64")),
    not(all(target_os = "macos", target_arch = "x86_64"))
))]

use colibri_rt_abi::{FAULT_DIV_ZERO, FAULT_INTRINSIC, FAULT_NONE, FAULT_OVERFLOW, IoBlock};
use colibri_runtime::{Error, Vm};
use colibri_vm::aot::{self, Options};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::Module;

/// The 25 realtime functions of `math`, with the shape of each (`F` float, `I` int, `B` bool, `S`
/// f32, `U` u64, `W` u32;
/// arguments then result).
const FUNCTIONS: [(&str, &str); 25] = [
    ("sqrt", "F>F"),
    ("floor", "F>F"),
    ("ceil", "F>F"),
    ("round", "F>F"),
    ("fract", "F>F"),
    ("radians", "F>F"),
    ("degrees", "F>F"),
    ("signf", "F>F"),
    ("log", "FF>F"),
    ("lerp", "FFF>F"),
    ("is_nan", "F>B"),
    ("is_finite", "F>B"),
    ("clampf", "FFF>F"),
    ("min", "II>I"),
    ("max", "II>I"),
    ("clamp", "III>I"),
    ("abs", "I>I"),
    ("sign", "I>I"),
    ("floor_div", "II>I"),
    ("floor_mod", "II>I"),
    ("gcd", "II>I"),
    ("to_bits", "F>U"),
    ("from_bits", "U>F"),
    ("f32_to_bits", "S>W"),
    ("f32_from_bits", "W>S"),
];

const FLOATS: &[f64] = &[
    0.0,
    -0.0,
    5e-324,
    -5e-324,
    2.2250738585072014e-308,
    0.1,
    0.5,
    -0.5,
    1.0,
    -1.0,
    1.5,
    2.5,
    -2.5,
    3.0,
    100.0,
    1e300,
    -1e300,
    4503599627370496.0,
    4503599627370497.0,
    // The numbers the in-line rounding of row 20 could get wrong: the double just under a half
    // and its mirror, the last halves before 2^52, a negative fraction (the result is `-0.0` or
    // `-1`), a subnormal that is not the smallest, a tie of every parity.
    0.49999999999999994,
    -0.49999999999999994,
    4503599627370495.5,
    -4503599627370495.5,
    -0.3,
    0.3,
    1e-310,
    -1e-310,
    -1.5,
    3.5,
    f64::MAX,
    f64::MIN,
    f64::INFINITY,
    f64::NEG_INFINITY,
    f64::NAN,
    // A quiet NaN with a payload and a negative signaling one: the rounding functions keep their
    // bits (or quiet them) the same way in both tiers.
    f64::from_bits(0x7ff8_0000_0000_beef),
    f64::from_bits(0xfff4_0000_0000_0002),
];

const INTS: &[i64] = &[
    0,
    1,
    -1,
    2,
    -2,
    3,
    7,
    -7,
    12,
    18,
    1 << 32,
    i64::MAX,
    i64::MIN,
    i64::MIN + 1,
];

/// The bit patterns of numbers that the casts must keep: the payloads and signs of a `nan`,
/// zeros, infinities, subnormals (as a `u64`; the low 32 bits of each are the `u32` ones).
const BITS: &[u64] = &[
    0,
    1,
    0x8000_0000_0000_0000,
    0x7ff0_0000_0000_0000,
    0xfff0_0000_0000_0000,
    0x7ff8_0000_0000_0000,
    0x7ff8_0000_0000_beef,
    0xfff4_0000_0000_0002,
    0x7ff0_0000_0000_0001,
    0xffff_ffff_ffff_ffff,
    0x0000_0000_7fc0_0000,
    0x0000_0000_ffc0_0000,
    0x0000_0000_7fc0_beef,
    0x0000_0000_7f80_0001,
    0x0000_0000_ff80_0000,
    0x0000_0000_8000_0000,
    0x0000_0000_ffff_ffff,
    0x3ff0_0000_0000_0000,
    0x0000_0000_3f80_0000,
];

#[derive(Clone, Copy, Debug)]
enum V {
    F(f64),
    I(i64),
    S(f32),
}

#[derive(Debug, PartialEq, Eq)]
enum Out {
    /// The result by its bits (a bool as 0 or 1).
    Value(u64),
    /// The fault code, the function and the line.
    Fault(u32, String, u32),
}

fn source() -> String {
    let mut s = String::from("import math\n");
    for (name, shape) in FUNCTIONS {
        let (args, ret) = shape.split_once('>').expect("a shape");
        let ty = |c: char| match c {
            'F' => "float",
            'I' => "int",
            'S' => "f32",
            'U' => "u64",
            'W' => "u32",
            _ => "bool",
        };
        let params: Vec<String> = args
            .chars()
            .enumerate()
            .map(|(i, c)| format!("a{i}: {}", ty(c)))
            .collect();
        let names: Vec<String> = (0..args.len()).map(|i| format!("a{i}")).collect();
        s += &format!(
            "@realtime\nfn r_{name}({}) -> {} {{\n    return math.{name}({})\n}}\n",
            params.join(", "),
            ty(ret.chars().next().expect("a result")),
            names.join(", ")
        );
    }
    s
}

fn inputs(shape: &str) -> Vec<Vec<V>> {
    let args = shape.split_once('>').expect("a shape").0;
    let mut all: Vec<Vec<V>> = vec![Vec::new()];
    for c in args.chars() {
        let mut next = Vec::new();
        for prefix in &all {
            let domain: Vec<V> = if c == 'F' {
                FLOATS
                    .iter()
                    .copied()
                    .chain(BITS.iter().map(|b| f64::from_bits(*b)))
                    .map(V::F)
                    .collect()
            } else if c == 'S' {
                BITS.iter()
                    .map(|b| V::S(f32::from_bits(*b as u32)))
                    .collect()
            } else if c == 'U' {
                BITS.iter().map(|b| V::I(*b as i64)).collect()
            } else if c == 'W' {
                BITS.iter().map(|b| V::I(i64::from(*b as u32))).collect()
            } else {
                INTS.iter().map(|i| V::I(*i)).collect()
            };
            // Three-argument forms over the whole product would be thousands of runs: the
            // grid is a subset of the edges for the third position.
            let take = if prefix.len() == 2 { 9 } else { domain.len() };
            for v in domain.iter().take(take) {
                let mut p = prefix.clone();
                p.push(*v);
                next.push(p);
            }
        }
        all = next;
    }
    all
}

fn jit() -> JITModule {
    use cranelift_codegen::isa;
    use cranelift_codegen::settings::{self, Configurable};
    let mut shared = settings::builder();
    for (name, value) in [
        ("opt_level", "speed"),
        ("enable_verifier", "true"),
        ("preserve_frame_pointers", "true"),
    ]
    .into_iter()
    .chain(aot::REQUIRED_FLAGS)
    {
        shared.set(name, value).expect("a flag");
    }
    // The baseline of the target, not the host's own features.
    let triple = JITModule::new(
        JITBuilder::with_flags(&[], cranelift_module::default_libcall_names())
            .expect("a Cranelift backend"),
    )
    .isa()
    .triple()
    .clone();
    let isa = isa::lookup(triple)
        .expect("a Cranelift backend")
        .finish(settings::Flags::new(shared))
        .expect("the flags suit the baseline");
    JITModule::new(JITBuilder::with_isa(
        isa,
        cranelift_module::default_libcall_names(),
    ))
}

fn fault_code(message: &str) -> u32 {
    if message.contains("is empty") {
        FAULT_INTRINSIC
    } else if message == "integer overflow" {
        FAULT_OVERFLOW
    } else if message == "division by zero" || message == "modulo by zero" {
        FAULT_DIV_ZERO
    } else {
        panic!("a panic with no fault code: {message}")
    }
}

type Io = *mut IoBlock;

/// Calls compiled code of the shape `shape` with `args`.
///
/// # Safety
/// `ptr` is the finalized code of a function with that shape.
unsafe fn call(ptr: *const u8, shape: &str, io: &mut IoBlock, args: &[V]) -> u64 {
    let f = |v: V| match v {
        V::F(f) => f,
        _ => panic!("a float was expected"),
    };
    let i = |v: V| match v {
        V::I(i) => i,
        _ => panic!("an int was expected"),
    };
    let sg = |v: V| match v {
        V::S(x) => x,
        _ => panic!("an f32 was expected"),
    };
    let io: Io = io;
    // SAFETY: the shapes are the C signatures of the compiled functions (`io` first).
    unsafe {
        match shape {
            "F>F" => f64::to_bits(std::mem::transmute::<
                *const u8,
                extern "C" fn(Io, f64) -> f64,
            >(ptr)(io, f(args[0]))),
            "FF>F" => f64::to_bits(std::mem::transmute::<
                *const u8,
                extern "C" fn(Io, f64, f64) -> f64,
            >(ptr)(io, f(args[0]), f(args[1]))),
            "FFF>F" => f64::to_bits(std::mem::transmute::<
                *const u8,
                extern "C" fn(Io, f64, f64, f64) -> f64,
            >(ptr)(io, f(args[0]), f(args[1]), f(args[2]))),
            "F>B" => u64::from(std::mem::transmute::<
                *const u8,
                extern "C" fn(Io, f64) -> bool,
            >(ptr)(io, f(args[0]))),
            "I>I" => {
                std::mem::transmute::<*const u8, extern "C" fn(Io, i64) -> i64>(ptr)(io, i(args[0]))
                    as u64
            }
            "II>I" => std::mem::transmute::<*const u8, extern "C" fn(Io, i64, i64) -> i64>(ptr)(
                io,
                i(args[0]),
                i(args[1]),
            ) as u64,
            "III>I" => std::mem::transmute::<*const u8, extern "C" fn(Io, i64, i64, i64) -> i64>(
                ptr,
            )(io, i(args[0]), i(args[1]), i(args[2])) as u64,
            "F>U" => {
                std::mem::transmute::<*const u8, extern "C" fn(Io, f64) -> u64>(ptr)(io, f(args[0]))
            }
            "U>F" => f64::to_bits(std::mem::transmute::<
                *const u8,
                extern "C" fn(Io, u64) -> f64,
            >(ptr)(io, i(args[0]) as u64)),
            // The compiled ABI: the `int` result and parameter are 64 bits wide, so all of them
            // are read and compared (the interpreter's `u32` is zero-extended).
            "S>W" => std::mem::transmute::<*const u8, extern "C" fn(Io, f32) -> u64>(ptr)(
                io,
                sg(args[0]),
            ),
            "W>S" => u64::from(f32::to_bits(std::mem::transmute::<
                *const u8,
                extern "C" fn(Io, u64) -> f32,
            >(ptr)(io, i(args[0]) as u64))),
            other => panic!("shape {other}"),
        }
    }
}

#[test]
fn the_math_host_functions_are_the_same_in_compiled_code_and_the_interpreter() {
    let src = source();
    let mut vm = Vm::builder().build();
    colibri_std::install(&mut vm).expect("installs");
    vm.load_source("main.colibri", &src)
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
    let program = vm.program().expect("a program is loaded");
    let ids: Vec<_> = FUNCTIONS
        .iter()
        .map(|(n, _)| program.fn_by_name(&format!("r_{n}")).expect("a function"))
        .collect();
    let roots = ids.clone();
    let sources = vm.sources().clone();
    let line_of = |span: colibri_syntax::Span| {
        if sources.contains(span.file) {
            sources.line_col(span.file, span.start).0
        } else {
            0
        }
    };
    let mut module = jit();
    let compiled = aot::compile_with(&mut module, program, &roots, &line_of, &Options::default())
        .unwrap_or_else(|e| panic!("{e}"));
    module.finalize_definitions().expect("finalizes");
    assert!(
        compiled.shims.is_empty(),
        "math is lowered by the compiler, not a shim"
    );
    let table = aot::build_table(&compiled, &|_| None).expect("a table of the math wrappers");
    let (mut runs, mut faults) = (0usize, 0usize);
    for ((name, shape), id) in FUNCTIONS.into_iter().zip(ids) {
        let fn_name = format!("r_{name}");
        let lowered = compiled
            .functions
            .iter()
            .find(|l| l.fn_id == id)
            .expect("compiled");
        let ptr = module.get_finalized_function(lowered.func);
        for args in inputs(shape) {
            let want = interpret(&mut vm, &fn_name, shape, &args, &src);
            let mut io = IoBlock::empty();
            io.rt = table.as_ptr();
            // SAFETY: `ptr` is the finalized code of `fn_name`, whose shape is `shape`.
            let bits = unsafe { call(ptr, shape, &mut io, &args) };
            let got = if io.fault.code != FAULT_NONE {
                let f = io.fault;
                Out::Fault(
                    f.code,
                    compiled
                        .functions
                        .iter()
                        .find(|l| l.fn_id.0 == f.fn_id)
                        .map(|l| l.name.clone())
                        .expect("a faulting function"),
                    f.line,
                )
            } else {
                Out::Value(bits)
            };
            assert_eq!(got, want, "{name}{args:?}");
            runs += 1;
            faults += usize::from(matches!(got, Out::Fault(..)));
        }
    }
    eprintln!("math_compiled: {runs} runs, {faults} faults");
    assert!(runs > 4000 && faults > 50, "{runs} {faults}");
}

fn interpret(vm: &mut Vm, name: &str, shape: &str, a: &[V], src: &str) -> Out {
    let f = |v: V| match v {
        V::F(f) => f,
        _ => unreachable!(),
    };
    let i = |v: V| match v {
        V::I(i) => i,
        _ => unreachable!(),
    };
    let sg = |v: V| match v {
        V::S(x) => x,
        _ => unreachable!(),
    };
    let r = match shape {
        "F>F" => vm
            .get_fn::<(f64,), f64>(name)
            .unwrap()
            .call(vm, (f(a[0]),))
            .map(f64::to_bits),
        "FF>F" => vm
            .get_fn::<(f64, f64), f64>(name)
            .unwrap()
            .call(vm, (f(a[0]), f(a[1])))
            .map(f64::to_bits),
        "FFF>F" => vm
            .get_fn::<(f64, f64, f64), f64>(name)
            .unwrap()
            .call(vm, (f(a[0]), f(a[1]), f(a[2])))
            .map(f64::to_bits),
        "F>B" => vm
            .get_fn::<(f64,), bool>(name)
            .unwrap()
            .call(vm, (f(a[0]),))
            .map(u64::from),
        "I>I" => vm
            .get_fn::<(i64,), i64>(name)
            .unwrap()
            .call(vm, (i(a[0]),))
            .map(|v| v as u64),
        "II>I" => vm
            .get_fn::<(i64, i64), i64>(name)
            .unwrap()
            .call(vm, (i(a[0]), i(a[1])))
            .map(|v| v as u64),
        "III>I" => vm
            .get_fn::<(i64, i64, i64), i64>(name)
            .unwrap()
            .call(vm, (i(a[0]), i(a[1]), i(a[2])))
            .map(|v| v as u64),
        "F>U" => vm.get_fn::<(f64,), u64>(name).unwrap().call(vm, (f(a[0]),)),
        "U>F" => vm
            .get_fn::<(u64,), f64>(name)
            .unwrap()
            .call(vm, (i(a[0]) as u64,))
            .map(f64::to_bits),
        "S>W" => vm
            .get_fn::<(f32,), u32>(name)
            .unwrap()
            .call(vm, (sg(a[0]),))
            .map(u64::from),
        "W>S" => vm
            .get_fn::<(u32,), f32>(name)
            .unwrap()
            .call(vm, (i(a[0]) as u32,))
            .map(|x| u64::from(x.to_bits())),
        other => panic!("shape {other}"),
    };
    match r {
        Ok(bits) => Out::Value(bits),
        Err(Error::Panic { message, stack, .. }) => {
            // The innermost frame is the host function's own; the fault names the Colibri
            // function that called it.
            let frame = stack
                .iter()
                .find(|f| f.function == name)
                .unwrap_or_else(|| panic!("no frame of {name} in {stack:?}"));
            assert!(src.lines().count() as u32 >= frame.location.line);
            Out::Fault(
                fault_code(&message),
                frame.function.clone(),
                frame.location.line,
            )
        }
        Err(other) => panic!("{other}"),
    }
}
