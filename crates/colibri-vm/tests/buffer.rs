//! `Buffer[T]` in the VM: the ops the compiler picks (as disassembly), and the behaviour of each
//! op end to end, including the panics.

use colibri_vm::{Options, Outcome, compile_source, run_source_with};

fn run(src: &str) -> Outcome {
    run_source_with(
        src,
        &Options {
            instruction_budget: Some(20_000_000),
            ..Options::default()
        },
    )
}

fn ok(src: &str) -> String {
    let o = run(src);
    assert_eq!(o.panic, None, "unexpected panic");
    o.stdout
}

fn panic_of(src: &str) -> String {
    let o = run(src);
    o.panic.expect("expected a panic").to_string()
}

/// The disassembly of the function `name`.
fn dis(src: &str, name: &str) -> String {
    compile_source(src)
        .expect("the program compiles")
        .into_iter()
        .find(|(n, _)| n == name)
        .unwrap_or_else(|| panic!("no function `{name}`"))
        .1
}

#[test]
fn a_float_element_is_read_and_written_with_the_plain_ops() {
    let d = dis(
        "fn f(b: Buffer[float], i: int) -> float {\n b[i] = 2.0\n return b[i]\n}\n",
        "f",
    );
    assert!(d.contains("BufSet r"), "{d}");
    assert!(d.contains("BufGet r"), "{d}");
    assert!(!d.contains("BufGetW") && !d.contains("BufSetN"), "{d}");
}

#[test]
fn an_f32_read_that_widens_is_one_fused_op() {
    let d = dis(
        "fn f(b: Buffer[f32], i: int) -> float {\n let x: float = b[i]\n return x\n}\n",
        "f",
    );
    assert!(d.contains("BufGetW r"), "{d}");
    assert!(!d.contains("BufGet r"), "{d}");
}

#[test]
fn the_fused_widening_read_gives_a_float_that_float_arithmetic_takes() {
    // The value `BufGetW` leaves is a `float`, not the `f32` it read: the `float` operations
    // after it (which do not convert) work on it, and the result is the one of the widened value.
    let out = ok("fn main() {
 let b = Buffer[f32](2)
 b[0] = f32(0.1)
 b[1] = f32(3.0)
 let i = 0
 let x: float = b[i]
 let y: float = b[i + 1]
 print(x * 10.0)
 print(x * 10.0 == float(f32(0.1)) * 10.0)
 print(y / 2.0)
 print(x < 0.5)
}
");
    assert_eq!(out, "1.0000000149011612\ntrue\n1.5\ntrue\n");
}

#[test]
fn an_f32_store_of_a_narrowed_float_is_one_fused_op() {
    let d = dis(
        "fn f(b: Buffer[f32], i: int, x: float) { b[i] = f32(x) }\n",
        "f",
    );
    assert!(d.contains("BufSetN r"), "{d}");
    assert!(!d.contains("BufSet r"), "{d}");
}

#[test]
fn len_is_one_op() {
    let d = dis("fn f(b: Buffer[u8]) -> int => b.len()\n", "f");
    assert!(d.contains("BufLen r"), "{d}");
}

#[test]
fn every_element_kind_round_trips_its_range() {
    let out = ok("fn main() {
    let f = Buffer[f32](1)
    f[0] = f32(16777217.0)
    print(f[0])
    let i = Buffer[i32](2)
    i[0] = i32(-2147483648)
    i[1] = i32(2147483647)
    print(i[0])
    print(i[1])
    let u = Buffer[u8](2)
    u[0] = u8(0)
    u[1] = u8(255)
    print(u[0])
    print(u[1])
    let n = Buffer[int](2)
    n[0] = -9223372036854775807 - 1
    n[1] = 9223372036854775807
    print(n[0])
    print(n[1])
}\n");
    assert_eq!(
        out,
        "16777216.0\n-2147483648\n2147483647\n0\n255\n-9223372036854775808\n9223372036854775807\n"
    );
}

#[test]
fn the_panic_names_the_index_the_element_type_and_the_length() {
    let m = panic_of("fn main() { let b = Buffer[u8](3)\n let i = 3\n print(b[i]) }\n");
    assert!(
        m.contains("index 3 out of bounds for Buffer[u8] of length 3"),
        "{m}"
    );
    let m = panic_of("fn main() { let b = Buffer[f32](3)\n let i = -1\n b[i] = f32(1.0) }\n");
    assert!(
        m.contains("index -1 out of bounds for Buffer[f32] of length 3"),
        "{m}"
    );
    // The fused ops check the same.
    let m = panic_of(
        "fn main() { let b = Buffer[f32](2)\n let i = 2\n let x: float = b[i]\n print(x) }\n",
    );
    assert!(
        m.contains("index 2 out of bounds for Buffer[f32] of length 2"),
        "{m}"
    );
    let m = panic_of(
        "fn main() { let b = Buffer[f32](2)\n let i = 9\n let x = 1.5\n b[i] = f32(x) }\n",
    );
    assert!(
        m.contains("index 9 out of bounds for Buffer[f32] of length 2"),
        "{m}"
    );
}

#[test]
fn a_buffer_made_in_a_loop_is_fresh_and_zeroed_each_time() {
    // Each pass makes a fresh zeroed buffer: the write of the previous pass is not seen.
    let out = ok("fn main() {
    let mut total = 0
    for i in 0..200 {
        let b = Buffer[u8](1048576)
        total += b[1048575]
        b[1048575] = u8(i % 256)
        total += b[1048575]
    }
    print(total)
}\n");
    let want: i64 = (0..200).map(|i| i % 256).sum::<i64>();
    assert_eq!(out, format!("{want}\n"));
}

#[test]
fn a_buffer_costs_budget_by_its_size() {
    let o = run_source_with(
        "fn main() { let b = Buffer[u8](1000000000)\n print(b.len()) }\n",
        &Options {
            instruction_budget: Some(1000),
            ..Options::default()
        },
    );
    assert!(o.panic.is_some(), "{:?}", o.stdout);
}

#[test]
fn the_fused_widening_read_is_only_for_buffer_elements() {
    // An `f32` out of a list or a struct takes the ordinary widening, not `BufGetW`.
    let d = dis(
        "fn f(xs: List[f32], i: int) -> float {\n let x: float = xs[i]\n return x\n}\n",
        "f",
    );
    assert!(!d.contains("BufGetW"), "{d}");
    let out = ok("fn main() {
    let xs: List[f32] = [f32(1.5), f32(2.5)]
    let x: float = xs[1]
    print(x)
}
");
    assert_eq!(out, "2.5\n");
}

#[test]
fn a_compound_store_of_a_narrowed_float_adds_instead_of_overwriting() {
    // `BufSetN` is for plain `=` only: `+=` must read the old element.
    let out = ok("fn main() {
    let b = Buffer[f32](1)
    let x = 2.0
    b[0] = f32(1.0)
    b[0] += f32(x)
    print(b[0])
}
");
    assert_eq!(out, "3.0\n");
}
