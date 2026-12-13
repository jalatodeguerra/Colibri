//! A host-owned numeric buffer lent to a script as a `Buffer`, a `Slice` or a `SliceMut`
//! argument (real-time design §3.1, §3.6 for the interpreter).

use colibri::{Error, NativeMode, NumBuffer, Vm};
use colibri_runtime as colibri;

const MODES: [NativeMode; 2] = [NativeMode::Off, NativeMode::Always];

fn vm_with(src: &str, mode: NativeMode) -> Vm {
    let mut vm = Vm::builder().native(mode).build();
    vm.load_source("main.colibri", src)
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
    vm
}

const GAIN: &str = "fn gain(inp: Slice[f32], out: SliceMut[f32], g: float) {
    for i in 0..out.len() {
        out[i] = f32(float(inp[i]) * g)
    }
}
";

#[test]
fn the_host_lends_a_buffer_it_owns_as_slice_and_slice_mut_and_reads_the_result() {
    for mode in MODES {
        let mut vm = vm_with(GAIN, mode);
        let gain = vm
            .get_fn::<(colibri::Slice<f32>, colibri::SliceMut<f32>, f64), ()>("gain")
            .unwrap();
        let input = NumBuffer::<f32>::from_slice(&[1.0, 2.0, 3.0, 4.0]).unwrap();
        let output = NumBuffer::<f32>::new(4).unwrap();
        gain.call(&mut vm, (input.slice(), output.slice_mut(), 0.5))
            .unwrap();
        assert_eq!(output.to_vec(), [0.5, 1.0, 1.5, 2.0], "{mode:?}");
        // The input is untouched, and the same buffers serve the next call.
        assert_eq!(input.to_vec(), [1.0, 2.0, 3.0, 4.0], "{mode:?}");
        gain.call(&mut vm, (input.slice(), output.slice_mut(), 2.0))
            .unwrap();
        assert_eq!(output.get(3), Some(8.0), "{mode:?}");
    }
}

#[test]
fn a_panic_in_the_script_through_a_lent_buffer_is_an_error_and_the_buffer_is_still_the_hosts() {
    let mut vm = vm_with(
        "fn poke(o: SliceMut[int], i: int) { o[i] = 9 }\n",
        NativeMode::Off,
    );
    let poke = vm
        .get_fn::<(colibri::SliceMut<i64>, i64), ()>("poke")
        .unwrap();
    let b = NumBuffer::<i64>::new(2).unwrap();
    poke.call(&mut vm, (b.slice_mut(), 1)).unwrap();
    let e = poke.call(&mut vm, (b.slice_mut(), 2)).unwrap_err();
    assert!(
        matches!(&e, Error::Panic { message, .. } if message.contains("index 2 out of bounds")),
        "{e}"
    );
    assert_eq!(b.to_vec(), [0, 9]);
}

#[test]
fn the_rust_signature_must_name_the_parameter_types_the_script_declares() {
    let vm = vm_with(GAIN, NativeMode::Off);
    // A `&NumBuffer` is a `Buffer[f32]` argument, not a `Slice[f32]`.
    let e = vm
        .get_fn::<(&NumBuffer<f32>, colibri::SliceMut<f32>, f64), ()>("gain")
        .unwrap_err();
    match e {
        Error::SignatureMismatch { colibri, rust, .. } => {
            assert!(colibri.contains("Slice[f32]"), "{colibri}");
            assert!(rust.contains("Buffer[f32]"), "{rust}");
        }
        other => panic!("{other}"),
    }
    // And the element type counts.
    let e = vm
        .get_fn::<(colibri::Slice<f64>, colibri::SliceMut<f32>, f64), ()>("gain")
        .unwrap_err();
    assert!(matches!(e, Error::SignatureMismatch { .. }), "{e}");
    let e = vm
        .get_fn::<(colibri::Slice<f32>, colibri::Slice<f32>, f64), ()>("gain")
        .unwrap_err();
    assert!(matches!(e, Error::SignatureMismatch { .. }), "{e}");
}

#[test]
fn a_buffer_the_script_keeps_stays_valid_after_the_host_drops_its_handle() {
    for mode in MODES {
        let mut vm = vm_with(
            "let mut KEPT: List[Buffer[int]] = []
fn keep(b: Buffer[int]) { KEPT.push(b) }
fn total() -> int {
    let mut t = 0
    for b in KEPT {
        for i in 0..b.len() { t += b[i] }
    }
    return t
}
",
            mode,
        );
        let keep = vm.get_fn::<(&NumBuffer<i64>,), ()>("keep").unwrap();
        let total = vm.get_fn::<(), i64>("total").unwrap();
        {
            let b = NumBuffer::<i64>::from_slice(&[1, 2, 3]).unwrap();
            keep.call(&mut vm, (&b,)).unwrap();
            // The script shares the host's memory: a later host write is seen.
            assert!(b.set(0, 10));
        }
        assert_eq!(total.call(&mut vm, ()).unwrap(), 15, "{mode:?}");
    }
}

#[test]
fn every_element_type_round_trips() {
    let f = NumBuffer::<f64>::from_slice(&[1.5, -2.5]).unwrap();
    assert_eq!(f.to_vec(), [1.5, -2.5]);
    let i = NumBuffer::<i32>::from_slice(&[i32::MIN, i32::MAX]).unwrap();
    assert_eq!(i.to_vec(), [i32::MIN, i32::MAX]);
    let l = NumBuffer::<i64>::from_slice(&[i64::MIN, 7]).unwrap();
    assert_eq!(l.to_vec(), [i64::MIN, 7]);
    let u = NumBuffer::<u8>::from_slice(&[0, 255]).unwrap();
    assert_eq!(u.to_vec(), [0, 255]);
    assert_eq!(f.len(), 2);
    assert!(!f.is_empty() && NumBuffer::<u8>::new(0).unwrap().is_empty());
}

#[test]
fn access_past_the_end_and_a_wrong_length_are_refused_without_a_panic() {
    let b = NumBuffer::<f32>::new(2).unwrap();
    assert_eq!(b.get(2), None);
    assert!(!b.set(2, 1.0));
    assert_eq!(b.to_vec(), [0.0, 0.0]);
    assert_eq!(
        b.copy_from_slice(&[1.0]),
        Err(colibri::BufferError::Length {
            buffer: 2,
            given: 1
        })
    );
    assert_eq!(b.to_vec(), [0.0, 0.0]);
    assert_eq!(
        NumBuffer::<f64>::new(usize::MAX / 8).err(),
        Some(colibri::BufferError::TooLarge)
    );
}

#[test]
fn the_same_host_buffer_lent_twice_is_one_memory() {
    for mode in MODES {
        let vm = vm_with(
            "fn f(inp: Slice[int], out: SliceMut[int]) -> int {\n    out[0] = 5\n    return inp[0]\n}\n",
            mode,
        );
        let f = vm
            .get_fn::<(colibri::Slice<i64>, colibri::SliceMut<i64>), i64>("f")
            .unwrap();
        let mut vm = vm;
        let b = NumBuffer::<i64>::new(1).unwrap();
        assert_eq!(f.call(&mut vm, (b.slice(), b.slice_mut())).unwrap(), 5);
        assert_eq!(b.get(0), Some(5));
    }
}
