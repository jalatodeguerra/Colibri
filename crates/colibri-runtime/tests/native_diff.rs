//! A differential test on the golden programs, mutated as `mutated_programs.rs` does (a line
//! removed, two swapped, the end cut off): each variant that compiles runs in the interpreter and
//! as native code (`always`), and the two must agree on the output and on how the run ended,
//! panic message and stack included. A variant whose two interpreter runs already differ (time,
//! randomness, thread order) is not compared. Programs with channels, `while` or `loop` are
//! left out, as there: a mutation can make them wait or run for ever. Programs that start thread
//! tasks are compared only as written (a mutation can make their output depend on thread order).
//!
//! A host function `observe(x: float)` logs the bits of every float it is given, and the log is
//! part of what the two runs must agree on: `print` shows every NaN as `nan`, but a host (and C)
//! reads its sign and payload. No golden program calls `observe`, so `FLOAT_PROGRAMS` below are
//! compared, and mutated, with the golden ones.
//!
//! `COLIBRI_NATIVE_DIFF_STRIDE=1` runs every variant (the default is every third).
#![cfg(native_tier)]

use std::io::Write;

use colibri_runtime as colibri;

fn golden_sources() -> Vec<String> {
    fn walk(dir: &std::path::Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "colibri")
                && let Ok(text) = std::fs::read_to_string(&path)
            {
                out.push(text);
            }
        }
    }
    // The float programs come first: a divergence in them fails the run at once.
    let mut out: Vec<String> = FLOAT_PROGRAMS.iter().map(ToString::to_string).collect();
    walk(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/golden"),
        &mut out,
    );
    out
}

/// Programs that give floats to `observe`: NaNs of both signs and of a payload, negated, summed,
/// multiplied, compared, converted through `f32`, and passed through calls, in loops that
/// get hot.
const FLOAT_PROGRAMS: [&str; 3] = [
    "
fn prod(a: float, b: float) -> float {
    return (-a) * (-b)
}
fn quot(a: float, b: float) -> float {
    return (-a) / (-b)
}
fn main() {
    let nan = 0.0 / 0.0
    for i in 0..300 {
        let x = float(i % 3) - 1.0
        observe(prod(nan, x))
        observe(prod(-nan, x))
        observe(quot(nan, x))
        observe(-(-nan * x))
    }
}
",
    "
fn mix(a: float, b: float) -> float {
    let mut x = a
    let mut y = -b
    x = x - y
    y = (-x) * (-y)
    if x < y { x = -x } else { y = -y }
    observe(x)
    return x + y
}
fn main() {
    let inf = 1.0 / 0.0
    let mut s = 0.0
    for i in 0..300 {
        s = s + mix(float(i) - 100.0, inf - inf)
        observe(mix(0.0 / 0.0, float(i % 7)))
        observe(mix(inf, -inf))
    }
    observe(s)
    print(s)
}
",
    "
fn narrow(a: float) -> float {
    let h = f32(a)
    return float((-h) * (-h)) - a
}
fn main() {
    let nan = 0.0 / 0.0
    for i in 0..300 {
        let x = float(i) * 0.1
        observe(narrow(x))
        observe(narrow(nan))
        observe(narrow(-nan))
        observe(-0.0 * x)
    }
}
",
];

/// How a run ended and what it printed, and the bits of the floats the program observed.
fn run(src: &str, mode: colibri::NativeMode) -> String {
    use std::cell::RefCell;
    use std::rc::Rc;
    let out = colibri::SharedBuffer::new();
    let floats: Rc<RefCell<Vec<u64>>> = Rc::default();
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(out.clone()))
        .trace_drops(true)
        .max_call_depth(200)
        // A variant that runs away stops at the same step in both tiers.
        .instruction_budget(3_000_000)
        .native(mode)
        .build();
    let log = Rc::clone(&floats);
    vm.register_fn("observe", move |x: f64| log.borrow_mut().push(x.to_bits()))
        .unwrap();
    let result = vm
        .load_source("mutant.colibri", src)
        .and_then(|()| vm.run_main());
    let end = match result {
        Ok(()) => "ok".to_string(),
        Err(colibri::Error::Panic {
            message,
            stack,
            notes,
            ..
        }) => format!(
            "panic `{message}` stack {:?} notes {notes:?}",
            stack
                .iter()
                .map(|f| format!("{}:{}", f.function, f.location.line))
                .collect::<Vec<_>>()
        ),
        Err(other) => format!("{other:?}"),
    };
    vm.shutdown();
    let bits: Vec<String> = floats
        .borrow()
        .iter()
        .map(|b| format!("{b:016x}"))
        .collect();
    format!("{}--\n{end}\nfloat bits {}", out.contents(), bits.join(" "))
}

#[test]
fn mutated_golden_programs_run_the_same_natively() {
    let stride: usize = std::env::var("COLIBRI_NATIVE_DIFF_STRIDE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3)
        .max(1);
    let (mut compared, mut skipped) = (0, 0);
    let mut seen = 0usize;
    let before = colibri::native_totals();
    for src in golden_sources() {
        if src.contains("while")
            || src.contains("loop")
            || src.contains("0..100000")
            || src.contains("impl Iter")
            || src.contains("Channel")
        {
            continue;
        }
        let lines: Vec<&str> = src.lines().collect();
        let mut variants = vec![src.clone()];
        // A program that starts thread tasks is compared as written only: a mutation can drop
        // the join or the lock that makes its output not depend on thread order, and two
        // interpreter runs agreeing by chance does not make it deterministic.
        if src.contains("task.run") || src.contains("spawn") {
            for variant in variants {
                seen += 1;
                if !seen.is_multiple_of(stride) {
                    continue;
                }
                compare(&variant, &mut compared, &mut skipped);
            }
            continue;
        }
        for skip in 0..lines.len() {
            let kept: Vec<&str> = lines
                .iter()
                .enumerate()
                .filter(|&(i, _)| i != skip)
                .map(|(_, l)| *l)
                .collect();
            variants.push(kept.join("\n"));
        }
        for cut in (1..lines.len()).step_by(2) {
            variants.push(lines[..cut].join("\n"));
        }
        for swap in 0..lines.len().saturating_sub(1) {
            let mut l = lines.clone();
            l.swap(swap, swap + 1);
            variants.push(l.join("\n"));
        }
        for variant in variants {
            seen += 1;
            if !seen.is_multiple_of(stride) {
                continue;
            }
            compare(&variant, &mut compared, &mut skipped);
        }
    }
    let after = colibri::native_totals();
    let _ = writeln!(
        std::io::stderr(),
        "native_diff: {compared} variants compared, {skipped} not deterministic; native tier: compiled {}, entries {}",
        after.compiled - before.compiled,
        after.entries - before.entries
    );
    assert!(compared > 100, "only {compared} variants were compared");
    #[cfg(feature = "native-test-env")]
    assert!(after.entries > before.entries, "nothing ran natively");
}

/// Runs `variant` in the interpreter twice and, when those agree, as native code: the output and
/// the way the run ended must be the same.
fn compare(variant: &str, compared: &mut usize, skipped: &mut usize) {
    let interpreted = run(variant, colibri::NativeMode::Off);
    if interpreted != run(variant, colibri::NativeMode::Off) {
        *skipped += 1;
        return;
    }
    let native = run(variant, colibri::NativeMode::Always);
    if interpreted != native {
        let _ = writeln!(
            std::io::stderr(),
            "--- program\n{variant}\n--- interpreter\n{interpreted}\n--- native\n{native}"
        );
        panic!("native code and the interpreter differ");
    }
    *compared += 1;
}

/// A NaN negated twice and multiplied reaches the host with the interpreter's sign, through a
/// host function's `float` parameter and through the `f64` a call returns. Cranelift rewrites
/// `fneg x * fneg y` to `x * y`: the same number, but the product of a NaN has that NaN's sign,
/// so `(-NaN) * (-2.0)` is `-NaN` (the interpreter, the hardware) and `NaN * 2.0` is `+NaN`. The
/// sign of a NaN is not in what a program prints, but a host (or a C function, `copysign`) reads
/// it, so the native tier negates with a sign-bit `xor`, as the AOT compiler does.
#[test]
fn a_nan_negated_twice_reaches_the_host_with_the_interpreters_sign() {
    use std::cell::RefCell;
    use std::rc::Rc;
    let src = "
fn prod(a: float, b: float) -> float {
    return (-a) * (-b)
}
fn prod32(a: f32, b: f32) -> f32 {
    return (-a) * (-b)
}
fn main() {
    let nan = 0.0 / 0.0
    for i in 0..300 {
        let x = float(i % 3) - 1.0
        seen(prod(nan, x), prod(-nan, x), float(prod32(f32(nan), f32(x))))
    }
}
";
    let run = |mode: colibri::NativeMode| {
        let bits: Rc<RefCell<Vec<u64>>> = Rc::default();
        let put = Rc::clone(&bits);
        let mut vm = colibri::Vm::builder().native(mode).build();
        vm.register_fn("seen", move |a: f64, b: f64, c: f64| {
            put.borrow_mut()
                .extend([a.to_bits(), b.to_bits(), c.to_bits()]);
        })
        .unwrap();
        vm.load_source("nan.colibri", src).unwrap();
        vm.run_main().unwrap();
        let prod = vm.get_fn::<(f64, f64), f64>("prod").unwrap();
        for a in [f64::NAN, -f64::NAN, f64::from_bits(0x7ff4_0000_0000_0007)] {
            for b in [2.0, -3.5, -0.0] {
                for _ in 0..3 {
                    let r = prod.call(&mut vm, (a, b)).unwrap();
                    bits.borrow_mut().push(r.to_bits());
                }
            }
        }
        vm.shutdown();
        bits.take()
    };
    let before = colibri::native_totals();
    let interpreted = run(colibri::NativeMode::Off);
    // Both signs reach the host: the test is not about one NaN only.
    assert!(interpreted.iter().any(|b| b >> 63 == 1));
    assert!(interpreted.iter().any(|b| b >> 63 == 0));
    let native = run(colibri::NativeMode::Always);
    let differ: Vec<String> = interpreted
        .iter()
        .zip(&native)
        .enumerate()
        .filter(|(_, (a, b))| a != b)
        .map(|(i, (a, b))| format!("#{i}: {a:#018x} interpreted, {b:#018x} native"))
        .collect();
    assert!(differ.is_empty(), "{}", differ.join("\n"));
    assert_eq!(interpreted.len(), native.len());
    #[cfg(feature = "native-test-env")]
    {
        let after = colibri::native_totals();
        assert!(after.compiled > before.compiled, "{before:?} {after:?}");
    }
    #[cfg(not(feature = "native-test-env"))]
    let _ = before;
}
