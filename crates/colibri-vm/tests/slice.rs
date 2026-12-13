//! `Slice[T]` and `SliceMut[T]` in the VM: a lent buffer is the owned buffer's own object, so the
//! ops are the buffer ops and the conversion runs nothing.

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

fn dis(src: &str, name: &str) -> String {
    compile_source(src)
        .expect("the program compiles")
        .into_iter()
        .find(|(n, _)| n == name)
        .unwrap_or_else(|| panic!("no function `{name}`"))
        .1
}

#[test]
fn a_slice_is_read_with_the_buffer_ops() {
    let d = dis(
        "fn f(s: Slice[float], i: int) -> float { return s[i] + float(s.len()) }\n",
        "f",
    );
    assert!(d.contains("BufGet r"), "{d}");
    assert!(d.contains("BufLen r"), "{d}");
}

#[test]
fn an_f32_slice_widens_in_one_op_and_a_slice_mut_narrows_in_one_op() {
    let d = dis(
        "fn f(a: Slice[f32], b: SliceMut[f32], i: int, g: float) {\n let x: float = a[i]\n b[i] = f32(x * g)\n}\n",
        "f",
    );
    assert!(d.contains("BufGetW r"), "{d}");
    assert!(d.contains("BufSetN r"), "{d}");
}

#[test]
fn the_conversion_to_a_slice_runs_nothing() {
    let with = dis(
        "fn read(s: Slice[int]) -> int { return s.len() }\nfn pass(b: Buffer[int]) -> int { return read(b) }\n",
        "pass",
    );
    let without = dis(
        "fn read(s: Slice[int]) -> int { return s.len() }\nfn pass(b: Slice[int]) -> int { return read(b) }\n",
        "pass",
    );
    assert!(!with.contains("Coerce"), "{with}");
    assert_eq!(with, without);
}

#[test]
fn the_design_example_gain_runs_in_place_and_between_buffers() {
    let out = ok("fn gain(inp: Slice[f32], out: SliceMut[f32], g: float) {
    for i in 0..out.len() {
        out[i] = f32(float(inp[i]) * g)
    }
}
fn main() {
    let a = Buffer[f32](4)
    a.fill(f32(2.0))
    let b = Buffer[f32](4)
    gain(a, b, 1.5)
    print(b[3])
    gain(b, b, 2.0)
    print(b[0])
    print(a[0])
}
");
    assert_eq!(out, "3.0\n6.0\n2.0\n");
}

#[test]
fn a_slice_mut_writes_the_memory_its_owner_reads() {
    let out = ok("fn fill_ramp(o: SliceMut[int]) {
    for i in 0..o.len() { o[i] = i * i }
}
fn sum(s: Slice[int]) -> int {
    let mut t = 0
    for i in 0..s.len() { t += s[i] }
    return t
}
fn main() {
    let b = Buffer[int](5)
    fill_ramp(b)
    print(sum(b))
    print(b[4])
}
");
    assert_eq!(out, "30\n16\n");
}

#[test]
fn a_slice_mut_passes_on_as_a_slice_and_sees_later_writes() {
    let out = ok("fn peek(s: Slice[float]) -> float { return s[0] }
fn bump(o: SliceMut[float]) -> float {
    o[0] = 1.0
    let before = peek(o)
    o[0] = 2.0
    return before * 10.0 + peek(o)
}
fn main() { print(bump(Buffer[float](1))) }
");
    assert_eq!(out, "12.0\n");
}

#[test]
fn the_bulk_ops_read_from_slices_and_write_through_slice_muts() {
    let out = ok(
        "fn mix(o: SliceMut[float], a: Slice[float], b: Slice[float]) {
    o.copy_from(a)
    o.add_from(b, 0.5)
    o.scale(2.0)
}
fn main() {
    let a = Buffer[float](3)
    a.fill(1.0)
    let b = Buffer[float](3)
    b.fill(4.0)
    let o = Buffer[float](3)
    mix(o, a, b)
    print(o[2])
    o.scale_from(a, 3.0)
    print(o[0])
}
",
    );
    assert_eq!(out, "6.0\n3.0\n");
}

#[test]
fn show_prints_the_name_it_is_used_under() {
    let out = ok("fn show(a: Slice[f32], b: SliceMut[i32]) {
    print(a)
    print(\"{b} / {a}\")
}
fn main() {
    let x = Buffer[f32](256)
    let y = Buffer[i32](2)
    show(x, y)
    print(x)
    let s: Slice[f32] = x
    print(s)
}
");
    assert_eq!(
        out,
        "Slice[f32](len 256)\nSliceMut[i32](len 2) / Slice[f32](len 256)\nBuffer[f32](len 256)\nSlice[f32](len 256)\n"
    );
}

#[test]
fn an_index_out_of_range_through_a_slice_panics_with_the_index_and_the_length() {
    let m = panic_of(
        "fn at(s: Slice[f32], i: int) -> f32 { return s[i] }\nfn main() { print(at(Buffer[f32](3), 3)) }\n",
    );
    assert!(m.contains("index 3 out of bounds"), "{m}");
    assert!(m.contains("length of 3") || m.contains("length 3"), "{m}");
    let m = panic_of(
        "fn put(s: SliceMut[u8], i: int) { s[i] = u8(1) }\nfn main() { put(Buffer[u8](2), -1) }\n",
    );
    assert!(m.contains("index -1 out of bounds"), "{m}");
}

#[test]
fn lengths_must_match_for_copy_from_through_slices_too() {
    let m = panic_of(
        "fn cp(o: SliceMut[float], s: Slice[float]) { o.copy_from(s) }\nfn main() { cp(Buffer[float](2), Buffer[float](3)) }\n",
    );
    assert!(m.contains("same length"), "{m}");
}

#[test]
fn a_frozen_buffer_lent_as_a_slice_mut_refuses_the_write() {
    let m = panic_of(
        "const B = Buffer[int](2)\nfn put(s: SliceMut[int]) { s[0] = 1 }\nfn main() { put(B) }\n",
    );
    assert!(m.contains("frozen") || m.contains("constant"), "{m}");
}

#[test]
fn a_callback_may_take_a_slice() {
    let out = ok(
        "fn apply(f: fn(Slice[int]) -> int, b: Buffer[int]) -> int { return f(b) }
fn main() {
    let b = Buffer[int](3)
    b.fill(7)
    print(apply(fn(s: Slice[int]) => s[0] + s.len(), b))
}
",
    );
    assert_eq!(out, "10\n");
}

#[test]
fn a_slice_and_a_slice_mut_of_one_buffer_are_the_same_memory() {
    // The host may give one buffer as input and as output: what is written through the output
    // is what the input reads, and neither is a copy.
    let out = ok("fn f(inp: Slice[int], out: SliceMut[int]) -> int {
    out[0] = 5
    let first = inp[0]
    out[0] = 6
    return first * 10 + inp[0]
}
fn main() {
    let b = Buffer[int](1)
    print(f(b, b))
    print(b[0])
}
");
    assert_eq!(out, "56\n6\n");
}

#[test]
fn one_buffer_as_the_input_and_the_output_of_the_bulk_ops_is_processed_in_place() {
    // The host may hand the same memory as input and output (in-place processing). Each bulk op
    // reads the element of an index before it writes it (`memmove` for `copy_from`), so the
    // result is what two separate buffers with the same contents would give.
    let out = ok(
        "fn copy(o: SliceMut[float], i: Slice[float]) { o.copy_from(i) }
fn add(o: SliceMut[float], i: Slice[float]) { o.add_from(i, 0.5) }
fn scale(o: SliceMut[f32], i: Slice[f32]) { o.scale_from(i, 3.0) }
fn show(b: Slice[float]) { print(\"{b[0]} {b[1]} {b[2]}\") }
fn main() {
    let b = Buffer[float](3)
    for i in 0..3 { b[i] = float(i + 1) }
    copy(b, b)
    show(b)
    add(b, b)
    show(b)
    let f = Buffer[f32](2)
    f[0] = f32(1.5)
    f[1] = f32(-2.0)
    scale(f, f)
    print(\"{f[0]} {f[1]}\")
    let o = Buffer[float](3)
    o.fill(1.0)
    let m: SliceMut[float] = o
    m.add_from(m, 2.0)
    print(o[2])
}
",
    );
    assert_eq!(out, "1.0 2.0 3.0\n1.5 3.0 4.5\n4.5 -6.0\n3.0\n");
}
