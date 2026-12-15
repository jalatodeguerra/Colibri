//! The tests of the idiom vectorizer (plan row 8, part 2; design 7.5). Every loop runs in the
//! interpreter, compiled with the vectorizer on and compiled with it off (the scalar loop), on
//! equal buffers; the results, the bytes of every buffer afterwards and the fault record must be
//! the same bit for bit (a float element that is a NaN on both sides of an operation need only
//! be a NaN in the other tier, as in `tests_buf`).

use std::rc::Rc;

use colibri_core::buf::BufObj;
use colibri_rt_abi::{FAULT_BOUNDS, FAULT_FROZEN_WRITE, FAULT_NONE};

use super::Options;
use super::tests::{Arg, Harness, Outcome, Setup};
use super::tests_buf::{bf32, bf32_plain, bf64, bf64_plain, count, faults, same_elements};

pub(super) const LOOPS: &str = r#"
fn gain64(b: Buffer[float], g: float) { for i in 0..b.len() { b[i] = b[i] * g } }
fn gain32(b: SliceMut[f32], g: float) { for i in 0..b.len() { b[i] = f32(float(b[i]) * g) } }
fn mix32(out: SliceMut[f32], a: Slice[f32], b: Slice[f32], g: float) {
    for i in 0..out.len() { out[i] = f32(float(a[i]) + float(b[i]) * g) }
}
fn mix64(out: SliceMut[float], a: Slice[float], b: Slice[float], g: float) {
    for i in 0..out.len() { out[i] = a[i] + b[i] * g }
}
fn arith(out: SliceMut[float], a: Slice[float], b: Slice[float], g: float) {
    for i in 0..out.len() { out[i] = (a[i] - b[i]) / (g + 1.0) - -a[i] }
}
fn unary(out: SliceMut[float], a: Slice[float]) {
    for i in 0..out.len() { out[i] = (-a[i]).abs().sqrt() }
}
fn minmax(out: SliceMut[float], a: Slice[float], lo: float) {
    for i in 0..out.len() { out[i] = a[i].max(lo).min(1.0) }
}
fn minmax2(out: SliceMut[float], a: Slice[float], b: Slice[float]) {
    for i in 0..out.len() { out[i] = a[i].min(b[i]) + a[i].max(b[i]) }
}
fn min2(out: SliceMut[float], a: Slice[float], b: Slice[float]) {
    for i in 0..out.len() { out[i] = a[i].min(b[i]) }
}
fn max2(out: SliceMut[float], a: Slice[float], b: Slice[float]) {
    for i in 0..out.len() { out[i] = a[i].max(b[i]) }
}
fn copy32(out: SliceMut[f32], a: Slice[f32]) { for i in 0..out.len() { out[i] = a[i] } }
fn copy64(out: SliceMut[float], a: Slice[float]) { for i in 0..out.len() { out[i] = a[i] } }
fn widen(out: SliceMut[float], a: Slice[f32]) { for i in 0..out.len() { out[i] = a[i] } }
fn narrow(out: SliceMut[f32], a: Slice[float]) { for i in 0..out.len() { out[i] = f32(a[i]) } }
fn fill64(out: SliceMut[float], k: float) { for i in 0..out.len() { out[i] = k } }
fn const32(out: SliceMut[f32]) { for i in 0..out.len() { out[i] = f32(0.1) } }
fn range(out: SliceMut[float], a: Slice[float], lo: int, hi: int) {
    for i in lo..hi { out[i] = a[i] * 2.0 + 1.0 }
}
fn range32(out: SliceMut[f32], a: Slice[f32], lo: int, hi: int) {
    for i in lo..hi { out[i] = f32(float(a[i]) * 0.5) }
}
fn count_n(b: SliceMut[float], g: float, n: int) { for i in 0..n { b[i] = b[i] * g } }
fn last(out: SliceMut[float], a: Slice[float]) -> float {
    let mut t = 0.0
    for i in 0..out.len() {
        let u = a[i] * 3.0
        out[i] = u
        t = u
    }
    return t
}
fn channels(out: SliceMut[float], a: Slice[float], g: float, trips: int) {
    for c in 0..trips {
        for i in 0..out.len() { out[i] = a[i] * g + out[i] }
    }
}
"#;

/// The functions of [`LOOPS`]: each has one loop of the idiom (`channels` has an outer loop too,
/// which is not).
pub(super) const NAMES: [&str; 21] = [
    "gain64", "gain32", "mix32", "mix64", "arith", "unary", "minmax", "minmax2", "min2", "max2",
    "copy32", "copy64", "widen", "narrow", "fill64", "const32", "range", "range32", "count_n",
    "last", "channels",
];

fn names() -> Vec<&'static str> {
    NAMES.to_vec()
}

fn both(src: &str, roots: &[&str]) -> (Harness, Harness) {
    let off = Setup {
        options: Options {
            vectorize: false,
            ..Options::default()
        },
        ..Setup::default()
    };
    (
        Harness::new(src, roots),
        Harness::build(&off, src, roots).expect("the scalar build"),
    )
}

/// How many loops of `name` the compiler vectorized.
fn taken(h: &Harness, name: &str) -> usize {
    let id = h.program.fn_by_name(name).expect("the function").0;
    h.compiled
        .vectorized
        .iter()
        .filter(|(f, _)| *f == id)
        .count()
}

/// Runs `name` in the interpreter, vectorized and scalar on arguments `make` gives three times
/// (a buffer shared between two positions of one `make` is an alias in all three tiers) and
/// compares the outcomes, the fault records and the buffers. `loose`: a NaN need only match a NaN.
fn check3(
    (hv, hs): &mut (Harness, Harness),
    name: &str,
    make: &dyn Fn() -> Vec<Arg>,
    loose: bool,
) -> Outcome {
    let (a, b, c) = (make(), make(), make());
    let want = hv.interpret(name, &a);
    let (got, iov) = hv.run_compiled(name, &b);
    let (scalar, ios) = hs.run_compiled(name, &c);
    let nan = |o: &Outcome| matches!(o, Outcome::Float(x) if f64::from_bits(*x).is_nan());
    for (what, out) in [("vector", &got), ("scalar", &scalar)] {
        assert!(
            *out == want || (loose && nan(out) && nan(&want)),
            "{name}: {what} {out:?}, interpreter {want:?}"
        );
    }
    assert_eq!(iov.fault.code, ios.fault.code, "{name}");
    assert_eq!(iov.fault.aux, ios.fault.aux, "{name}: the aux of the fault");
    assert_eq!(iov.fault.line, ios.fault.line, "{name}");
    assert_eq!(iov.fault.fn_id, ios.fault.fn_id, "{name}");
    if let Outcome::Fault(o) = &got {
        assert_eq!(iov.fault.code, o.code);
    } else {
        assert_eq!(iov.fault.code, FAULT_NONE);
    }
    // The two compiled loops run the same instructions per element on the same machine: they
    // agree bit for bit, NaN payloads included, whatever `loose` allows against the interpreter.
    assert_eq!(got, scalar, "{name}: vector and scalar, bit for bit");
    for (i, ((x, y), z)) in a.iter().zip(&b).zip(&c).enumerate() {
        if let (Arg::Buf(x), Arg::Buf(y), Arg::Buf(z)) = (x, y, z) {
            assert!(
                y.to_bytes() == z.to_bytes(),
                "{name}: argument {i}, vector and scalar bit for bit: {:?} and {:?}",
                y.to_bytes(),
                z.to_bytes()
            );
            for (what, o) in [("vector", y), ("scalar", z)] {
                assert!(
                    same_elements(x, o, loose),
                    "{name}: argument {i} after the {what} call: {:?} and {:?}",
                    x.to_bytes(),
                    o.to_bytes()
                );
            }
            assert_eq!(x.is_frozen(), y.is_frozen());
        }
    }
    got
}

type Mk = fn(usize) -> Rc<BufObj>;

/// Buffers with NaNs (checked loosely) and without (bit for bit).
const F64_MAKERS: [(Mk, bool); 2] = [(bf64, true), (bf64_plain, false)];
const F32_MAKERS: [(Mk, bool); 2] = [(bf32, true), (bf32_plain, false)];

const LENGTHS: [usize; 38] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 30, 31, 32, 33, 63, 64, 65, 129,
];

const GAINS: [f64; 6] = [0.5, -1.25, 0.0, f64::NAN, f64::INFINITY, 1e-310];

#[test]
fn the_loops_of_the_idiom_are_vectorized() {
    let h = Harness::new(LOOPS, &names());
    for name in NAMES {
        assert_eq!(taken(&h, name), 1, "{name}");
    }
    assert_eq!(h.compiled.vectorized.len(), NAMES.len());
    let (_, off) = both(LOOPS, &names());
    assert!(off.compiled.vectorized.is_empty());
}

#[test]
fn every_vectorized_op_is_the_scalar_loops_over_lengths_0_to_33_and_odd_sizes() {
    let mut h = both(LOOPS, &names());
    for n in LENGTHS {
        for (m64, l64) in F64_MAKERS {
            for g in GAINS {
                check3(
                    &mut h,
                    "gain64",
                    &|| vec![Arg::Buf(m64(n)), Arg::Float(g)],
                    l64,
                );
                check3(
                    &mut h,
                    "mix64",
                    &|| {
                        vec![
                            Arg::Buf(m64(n)),
                            Arg::Buf(m64(n + 1)),
                            Arg::Buf(bf64_plain(n)),
                            Arg::Float(g),
                        ]
                    },
                    l64,
                );
                check3(
                    &mut h,
                    "arith",
                    &|| {
                        vec![
                            Arg::Buf(m64(n)),
                            Arg::Buf(m64(n)),
                            Arg::Buf(bf64_plain(n)),
                            Arg::Float(g),
                        ]
                    },
                    l64,
                );
                check3(
                    &mut h,
                    "fill64",
                    &|| vec![Arg::Buf(m64(n)), Arg::Float(g)],
                    l64,
                );
                check3(
                    &mut h,
                    "minmax",
                    &|| vec![Arg::Buf(m64(n)), Arg::Buf(m64(n + 3)), Arg::Float(g)],
                    l64,
                );
            }
            check3(
                &mut h,
                "unary",
                &|| vec![Arg::Buf(m64(n)), Arg::Buf(m64(n))],
                l64,
            );
            check3(
                &mut h,
                "copy64",
                &|| vec![Arg::Buf(m64(n)), Arg::Buf(m64(n))],
                l64,
            );
            check3(
                &mut h,
                "minmax2",
                &|| vec![Arg::Buf(m64(n)), Arg::Buf(m64(n)), Arg::Buf(bf64(n + 1))],
                l64,
            );
            check3(
                &mut h,
                "last",
                &|| vec![Arg::Buf(m64(n)), Arg::Buf(m64(n))],
                l64,
            );
            check3(
                &mut h,
                "range",
                &|| {
                    vec![
                        Arg::Buf(m64(n)),
                        Arg::Buf(m64(n)),
                        Arg::Int(0),
                        Arg::Int(n as i64),
                    ]
                },
                l64,
            );
            for t in [0, 1, 3] {
                check3(
                    &mut h,
                    "channels",
                    &|| {
                        vec![
                            Arg::Buf(m64(n)),
                            Arg::Buf(m64(n)),
                            Arg::Float(0.5),
                            Arg::Int(t),
                        ]
                    },
                    l64,
                );
            }
        }
        for (m32, l32) in F32_MAKERS {
            for g in GAINS {
                check3(
                    &mut h,
                    "gain32",
                    &|| vec![Arg::Buf(m32(n)), Arg::Float(g)],
                    l32,
                );
                check3(
                    &mut h,
                    "mix32",
                    &|| {
                        vec![
                            Arg::Buf(m32(n)),
                            Arg::Buf(m32(n)),
                            Arg::Buf(bf32_plain(n + 2)),
                            Arg::Float(g),
                        ]
                    },
                    l32,
                );
            }
            check3(
                &mut h,
                "copy32",
                &|| vec![Arg::Buf(m32(n)), Arg::Buf(m32(n))],
                l32,
            );
            check3(
                &mut h,
                "widen",
                &|| vec![Arg::Buf(bf64(n)), Arg::Buf(m32(n))],
                l32,
            );
            check3(
                &mut h,
                "narrow",
                &|| vec![Arg::Buf(m32(n)), Arg::Buf(bf64(n))],
                true,
            );
            check3(&mut h, "const32", &|| vec![Arg::Buf(m32(n))], l32);
            check3(
                &mut h,
                "range32",
                &|| {
                    vec![
                        Arg::Buf(m32(n)),
                        Arg::Buf(m32(n)),
                        Arg::Int(0),
                        Arg::Int(n as i64),
                    ]
                },
                l32,
            );
        }
    }
}

/// A function whose loop returns what its last iteration computed (the registers of the loop
/// hold the scalar loop's values after it), for every length around the vector step.
#[test]
fn the_value_of_the_last_iteration_survives_the_loop() {
    let mut h = both(LOOPS, &["last"]);
    for n in 0..=17 {
        let r = check3(
            &mut h,
            "last",
            &|| vec![Arg::Buf(bf64_plain(n)), Arg::Buf(bf64_plain(n))],
            false,
        );
        if n > 0 {
            assert!(matches!(r, Outcome::Float(_)));
        }
    }
}

/// `out == in`: the same buffer in both positions, every length, every loop shape that takes
/// two buffers. The interpreter and the scalar loop are the references.
#[test]
fn in_place_loops_are_the_scalar_loops_result() {
    let mut h = both(LOOPS, &names());
    for n in LENGTHS {
        for (m64, l64) in F64_MAKERS {
            check3(
                &mut h,
                "unary",
                &|| {
                    let b = m64(n);
                    vec![Arg::Buf(b.clone()), Arg::Buf(b)]
                },
                l64,
            );
            check3(
                &mut h,
                "mix64",
                &|| {
                    let b = m64(n);
                    vec![
                        Arg::Buf(b.clone()),
                        Arg::Buf(b.clone()),
                        Arg::Buf(b),
                        Arg::Float(0.75),
                    ]
                },
                l64,
            );
            check3(
                &mut h,
                "arith",
                &|| {
                    let (b, c) = (m64(n), m64(n));
                    vec![
                        Arg::Buf(b.clone()),
                        Arg::Buf(c.clone()),
                        Arg::Buf(c),
                        Arg::Float(0.75),
                    ]
                },
                l64,
            );
            check3(
                &mut h,
                "channels",
                &|| {
                    let b = m64(n);
                    vec![
                        Arg::Buf(b.clone()),
                        Arg::Buf(b),
                        Arg::Float(0.5),
                        Arg::Int(2),
                    ]
                },
                l64,
            );
        }
        for (m32, l32) in F32_MAKERS {
            check3(
                &mut h,
                "copy32",
                &|| {
                    let b = m32(n);
                    vec![Arg::Buf(b.clone()), Arg::Buf(b)]
                },
                l32,
            );
            check3(
                &mut h,
                "mix32",
                &|| {
                    let (b, c) = (m32(n), m32(n));
                    vec![
                        Arg::Buf(b.clone()),
                        Arg::Buf(b),
                        Arg::Buf(c),
                        Arg::Float(0.125),
                    ]
                },
                l32,
            );
        }
    }
}

/// Bounds faults: a loop that runs past a buffer, or starts below it, faults at the first bad
/// index with the stores of the earlier iterations done, exactly as the scalar loop.
#[test]
fn a_loop_that_leaves_a_buffer_faults_where_the_scalar_loop_does_with_the_same_memory() {
    let mut h = both(LOOPS, &names());
    let mut bounds = 0;
    for len in [0usize, 1, 5, 9, 17] {
        for n in 0..=40i64 {
            let r = check3(
                &mut h,
                "count_n",
                &|| vec![Arg::Buf(bf64_plain(len)), Arg::Float(1.5), Arg::Int(n)],
                false,
            );
            assert_eq!(faults(&r, FAULT_BOUNDS), n > len as i64, "{len} {n}");
            bounds += usize::from(faults(&r, FAULT_BOUNDS));
        }
        for (lo, hi) in [
            (-3, 4),
            (-1, 0),
            (-1, 1),
            (0, 20),
            (3, 3),
            (5, 2),
            (-9, -2),
            (2, 12),
        ] {
            for (olen, alen) in [(len, len), (len, len + 4), (len + 4, len), (len / 2, len)] {
                let r = check3(
                    &mut h,
                    "range",
                    &|| {
                        vec![
                            Arg::Buf(bf64_plain(olen)),
                            Arg::Buf(bf64_plain(alen)),
                            Arg::Int(lo),
                            Arg::Int(hi),
                        ]
                    },
                    false,
                );
                bounds += usize::from(faults(&r, FAULT_BOUNDS));
                let r = check3(
                    &mut h,
                    "range32",
                    &|| {
                        vec![
                            Arg::Buf(bf32_plain(olen)),
                            Arg::Buf(bf32_plain(alen)),
                            Arg::Int(lo),
                            Arg::Int(hi),
                        ]
                    },
                    false,
                );
                bounds += usize::from(faults(&r, FAULT_BOUNDS));
            }
        }
        // The loop's own length is the shorter one: no fault, but the longer source is unread.
        check3(
            &mut h,
            "mix32",
            &|| {
                vec![
                    Arg::Buf(bf32_plain(len)),
                    Arg::Buf(bf32_plain(len)),
                    Arg::Buf(bf32_plain(len / 2)),
                    Arg::Float(2.0),
                ]
            },
            false,
        );
    }
    assert!(bounds > 100, "{bounds}");
}

/// The same fault, record and memory, with the index of the fault on either side of the vector
/// step: a source shorter by 1 to 9 elements than the destination.
#[test]
fn a_source_that_is_short_by_a_few_elements_faults_at_its_end() {
    let mut h = both(LOOPS, &names());
    for n in [8usize, 9, 12, 13, 17, 33] {
        for short in 1..=9usize.min(n) {
            let r = check3(
                &mut h,
                "mix64",
                &|| {
                    vec![
                        Arg::Buf(bf64_plain(n)),
                        Arg::Buf(bf64_plain(n - short)),
                        Arg::Buf(bf64_plain(n)),
                        Arg::Float(2.0),
                    ]
                },
                false,
            );
            assert!(faults(&r, FAULT_BOUNDS), "{n} {short}");
        }
    }
}

/// The bounds part of the hoisted test, with memory on both sides of every view: each view lies
/// in the middle of a block of its own, so a vector loop that ran outside a view would read and
/// write readable memory instead of crashing, and the test fails on the bytes of the block or on
/// the fault record (`aux` holds the faulting index) rather than on a signal. The views start at
/// an odd element, so that the vector accesses are not 16-byte aligned.
#[test]
fn a_loop_past_a_view_inside_a_larger_block_is_the_scalar_loop_byte_for_byte() {
    const GUARD: usize = 17;
    let h = both(LOOPS, &names());
    let mut faulted = 0;
    for (f32s, name) in [(false, "range"), (true, "range32")] {
        let w = if f32s { 4 } else { 8 };
        for len in [0usize, 1, 5, 9, 17] {
            let n = len as i64;
            for (lo, hi) in [
                (-1, n),
                (-2, n + 2),
                (-5, -1),
                (-4, 9),
                (0, n + 1),
                (0, n + 6),
                (1, n + 9),
                (3, n + 13),
                (0, n),
            ] {
                let mut results = Vec::new();
                for hh in [&h.0, &h.1] {
                    let total = (GUARD + len + GUARD) * w;
                    let mut out: Vec<u8> = (0..total).map(|b| (b * 37 % 61) as u8).collect();
                    let mut src: Vec<u8> = (0..total).map(|b| (b * 13 % 59) as u8).collect();
                    // SAFETY: the views are `len` elements at `GUARD` elements into blocks of
                    // `GUARD + len + GUARD` elements.
                    let (o, a) = unsafe {
                        (
                            out.as_mut_ptr().add(GUARD * w),
                            src.as_mut_ptr().add(GUARD * w),
                        )
                    };
                    let args = [
                        Arg::View(o, len as u64),
                        Arg::View(a, len as u64),
                        Arg::Int(lo),
                        Arg::Int(hi),
                    ];
                    let (r, io) = hh.run_compiled(name, &args);
                    results.push((r, io.fault.code, io.fault.aux, io.fault.line, out, src));
                }
                let (v, s) = (&results[0], &results[1]);
                let bad = lo < 0 && lo < hi || hi > n;
                assert_eq!(s.1 == FAULT_BOUNDS, bad, "{name} {len} {lo}..{hi}");
                faulted += usize::from(bad);
                assert_eq!(v.0, s.0, "{name} {len} {lo}..{hi}: the outcome");
                assert_eq!(
                    (v.1, v.2, v.3),
                    (s.1, s.2, s.3),
                    "{name} {len} {lo}..{hi}: code, aux, line"
                );
                assert!(v.4 == s.4, "{name} {len} {lo}..{hi}: the destination block");
                assert!(v.5 == s.5, "{name} {len} {lo}..{hi}: the source block");
            }
        }
    }
    assert!(faulted > 50, "{faulted}");
}

/// A frozen destination refuses the first store of the loop (and only a loop that runs one).
#[test]
fn a_frozen_destination_faults_on_the_first_store_and_nothing_is_written() {
    let mut h = both(LOOPS, &names());
    let mut frozen = 0;
    for n in [0usize, 1, 3, 4, 5, 8, 9, 33] {
        for (m64, _) in F64_MAKERS {
            let r = check3(
                &mut h,
                "gain64",
                &|| {
                    let b = m64(n);
                    b.freeze();
                    vec![Arg::Buf(b), Arg::Float(2.0)]
                },
                true,
            );
            frozen += usize::from(faults(&r, FAULT_FROZEN_WRITE));
            check3(
                &mut h,
                "copy64",
                &|| {
                    let b = m64(n);
                    b.freeze();
                    vec![Arg::Buf(b), Arg::Buf(m64(n))]
                },
                true,
            );
            // A frozen source is read as ever.
            check3(
                &mut h,
                "copy64",
                &|| {
                    let b = m64(n);
                    b.freeze();
                    vec![Arg::Buf(m64(n)), Arg::Buf(b)]
                },
                true,
            );
        }
        let r = check3(
            &mut h,
            "mix32",
            &|| {
                let b = bf32_plain(n);
                b.freeze();
                vec![
                    Arg::Buf(b),
                    Arg::Buf(bf32_plain(n)),
                    Arg::Buf(bf32_plain(n)),
                    Arg::Float(2.0),
                ]
            },
            false,
        );
        frozen += usize::from(faults(&r, FAULT_FROZEN_WRITE));
        // An out-of-bounds store to a frozen buffer is the frozen fault, as in the scalar loop.
        let r = check3(
            &mut h,
            "count_n",
            &|| {
                let b = bf64_plain(n);
                b.freeze();
                vec![Arg::Buf(b), Arg::Float(2.0), Arg::Int(n as i64 + 3)]
            },
            false,
        );
        // (The read of `b[i]` comes first: on an empty buffer it is the bounds fault.)
        assert!(faults(
            &r,
            if n == 0 {
                FAULT_BOUNDS
            } else {
                FAULT_FROZEN_WRITE
            }
        ));
    }
    assert!(frozen >= 10, "{frozen}");
}

/// `min` and `max` on every pair of the values that tell them apart: the zeros, a NaN, a number
/// and an infinity, in every lane position (the lane of a pair is its position mod 4).
#[test]
fn min_and_max_of_zeros_nans_and_infinities_are_the_languages() {
    let mut h = both(LOOPS, &["minmax2", "minmax", "min2", "max2"]);
    let vals = [
        0.0,
        -0.0,
        f64::NAN,
        -f64::NAN,
        1.0,
        -1.0,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::from_bits(0x7ff4_0000_0000_0007),
    ];
    for shift in 0..4usize {
        let pairs: Vec<(f64, f64)> = vals
            .iter()
            .flat_map(|a| vals.iter().map(move |b| (*a, *b)))
            .collect();
        let n = pairs.len() + shift;
        let make = |side: usize| {
            super::tests_buf::buffer(colibri_core::buf::ElemKind::F64, n, |i| {
                let (a, b) = pairs[i.saturating_sub(shift).min(pairs.len() - 1)];
                colibri_core::value::Value::Float(if side == 0 { a } else { b })
            })
        };
        // `min` and `max` return one of their operands, so the payload is the interpreter's.
        check3(
            &mut h,
            "minmax2",
            &|| vec![Arg::Buf(make(0)), Arg::Buf(make(0)), Arg::Buf(make(1))],
            false,
        );
        for f in ["min2", "max2"] {
            check3(
                &mut h,
                f,
                &|| vec![Arg::Buf(make(0)), Arg::Buf(make(0)), Arg::Buf(make(1))],
                false,
            );
        }
        for lo in vals {
            check3(
                &mut h,
                "minmax",
                &|| vec![Arg::Buf(make(0)), Arg::Buf(make(1)), Arg::Float(lo)],
                false,
            );
        }
    }
}

// ---- partial overlap: views of memory that no buffer object owns (compiled code only) ----

/// Runs `name` compiled, vectorized and scalar, on views at element offsets `(oo, ao)` of one
/// block of `total` elements (so that the destination and the source overlap, partly or not at
/// all, or are the same), and compares the whole block afterwards.
fn overlapping(
    hs: &mut (Harness, Harness),
    name: &str,
    f32s: bool,
    offs: (usize, usize),
    n: usize,
    g: f64,
) {
    let w = if f32s { 4 } else { 8 };
    let total = 64usize;
    let init = |k: usize| -> Vec<u8> {
        let mut bytes = Vec::new();
        for e in 0..total {
            let v = (e * 7 % 13) as f64 * 0.37 - 2.0 + k as f64;
            if f32s {
                bytes.extend_from_slice(&(v as f32).to_le_bytes());
            } else {
                bytes.extend_from_slice(&v.to_le_bytes());
            }
        }
        bytes
    };
    let mut results = Vec::new();
    for h in [&hs.0, &hs.1] {
        let mut mem = init(0);
        let base = mem.as_mut_ptr();
        // SAFETY: both views lie inside `mem`: offset + n <= total (the callers' choice).
        let (dst, src) = unsafe { (base.add(offs.0 * w), base.add(offs.1 * w)) };
        let args = [
            Arg::View(dst, n as u64),
            Arg::View(src, n as u64),
            Arg::Float(g),
        ];
        let args = if name == "copy32" || name == "copy64" {
            &args[..2]
        } else {
            &args[..]
        };
        let (out, io) = h.run_compiled(name, args);
        assert_eq!(io.fault.code, FAULT_NONE, "{name} {offs:?} {n}");
        assert_eq!(out, Outcome::Unit);
        results.push(mem);
    }
    assert_eq!(
        results[0], results[1],
        "{name} on {offs:?}, {n} elements, {f32s}"
    );
}

const SHIFTS: [(usize, usize); 14] = [
    (0, 0),
    (0, 1),
    (1, 0),
    (0, 2),
    (2, 0),
    (0, 3),
    (3, 0),
    (0, 4),
    (4, 0),
    (0, 5),
    (5, 3),
    (7, 0),
    (0, 16),
    (16, 0),
];

#[test]
fn views_that_partly_overlap_run_the_scalar_loop_and_give_its_result() {
    let src = r#"
fn gain_in(out: SliceMut[float], a: Slice[float], g: float) {
    for i in 0..out.len() { out[i] = a[i] * g + 1.0 }
}
fn gain_in32(out: SliceMut[f32], a: Slice[f32], g: float) {
    for i in 0..out.len() { out[i] = f32(float(a[i]) * g + 1.0) }
}
fn copy64(out: SliceMut[float], a: Slice[float]) { for i in 0..out.len() { out[i] = a[i] } }
fn copy32(out: SliceMut[f32], a: Slice[f32]) { for i in 0..out.len() { out[i] = a[i] } }
"#;
    let mut h = both(src, &["gain_in", "gain_in32", "copy64", "copy32"]);
    assert_eq!(taken(&h.0, "gain_in"), 1);
    for n in [0usize, 1, 3, 4, 5, 7, 8, 9, 16, 17, 31, 40] {
        for offs in SHIFTS {
            for g in [0.5, -2.0] {
                overlapping(&mut h, "gain_in", false, offs, n, g);
                overlapping(&mut h, "gain_in32", true, offs, n, g);
            }
            overlapping(&mut h, "copy64", false, offs, n, 0.0);
            overlapping(&mut h, "copy32", true, offs, n, 0.0);
        }
    }
}

/// Two views of another element width over the same bytes (an `f32` view of the first half of
/// the block read as `float`s): neither equal addresses nor disjoint.
#[test]
fn views_of_different_element_widths_over_the_same_bytes_run_the_scalar_loop() {
    let src = r#"
fn widen_in(out: SliceMut[f32], a: Slice[float], g: float) {
    for i in 0..out.len() { out[i] = f32(a[i] * g) }
}
"#;
    let h = both(src, &["widen_in"]);
    assert_eq!(taken(&h.0, "widen_in"), 1);
    for n in [1usize, 4, 5, 9, 16] {
        for (oo, ao) in [(0usize, 0usize), (0, 2), (2, 0), (0, 4), (6, 0), (0, 24)] {
            let mut results = Vec::new();
            for hh in [&h.0, &h.1] {
                let mut mem: Vec<u8> = (0..400u32).map(|b| (b * 29 % 251) as u8).collect();
                for c in mem.as_chunks_mut::<8>().0.iter_mut().take(48) {
                    *c = (f64::from(c[0]) * 0.25 - 7.0).to_le_bytes();
                }
                let base = mem.as_mut_ptr();
                // SAFETY: the views are inside `mem`: at most 24*4 + 16*8 bytes.
                let (dst, src) = unsafe { (base.add(oo * 4), base.add(ao * 8)) };
                let args = [
                    Arg::View(dst, n as u64),
                    Arg::View(src, n as u64),
                    Arg::Float(1.5),
                ];
                let (out, io) = hh.run_compiled("widen_in", &args);
                assert_eq!(io.fault.code, FAULT_NONE);
                assert_eq!(out, Outcome::Unit);
                results.push(mem);
            }
            assert_eq!(results[0], results[1], "widen_in {oo} {ao} {n}");
        }
    }
}

// ---- what is not vectorized compiles as before ----

#[test]
fn loops_outside_the_idiom_stay_scalar_and_agree_with_the_interpreter() {
    let src = r#"
fn sum(a: Slice[float]) -> float {
    let mut s = 0.0
    for i in 0..a.len() { s += a[i] }
    return s
}
fn carried(out: SliceMut[float], a: Slice[float]) {
    let mut p = 0.0
    for i in 0..out.len() { out[i] = a[i] + p; p = a[i] }
}
fn shifted(b: SliceMut[float]) { for i in 0..b.len() - 1 { b[i] = b[i + 1] } }
fn reverse(out: SliceMut[float], a: Slice[float]) {
    for i in 0..out.len() { out[i] = a[a.len() - 1 - i] }
}
fn index_value(out: SliceMut[float]) { for i in 0..out.len() { out[i] = float(i) } }
fn ints(out: SliceMut[int], a: Slice[int], k: int) { for i in 0..out.len() { out[i] = a[i] + k } }
fn copy_ints(out: SliceMut[int], a: Slice[int]) { for i in 0..out.len() { out[i] = a[i] } }
fn branchy(out: SliceMut[float], a: Slice[float]) {
    for i in 0..out.len() { if a[i] > 0.0 { out[i] = a[i] } else { out[i] = 0.0 } }
}
fn breaks(out: SliceMut[float], a: Slice[float]) {
    for i in 0..out.len() { if a[i] > 100.0 { break }
        out[i] = a[i] }
}
fn calls(out: SliceMut[float], a: Slice[float]) { for i in 0..out.len() { out[i] = twice(a[i]) } }
fn twice(x: float) -> float { return x * 2.0 }
fn whiles(out: SliceMut[float], a: Slice[float]) {
    let mut i = 0
    while i < out.len() { out[i] = a[i] * 2.0
        i += 1 }
}
fn inclusive(out: SliceMut[float], a: Slice[float]) {
    for i in 0..=out.len() - 1 { out[i] = a[i] * 2.0 }
}
fn stepped(out: SliceMut[float], a: Slice[float]) {
    for i in 0..out.len() { out[i] = a[i] * 2.0
        out[i] = out[i] + 1.0 }
}
fn two_indices(out: SliceMut[float], a: Slice[float], j: int) {
    for i in 0..out.len() { out[i] = a[j] }
}
fn floors(out: SliceMut[float], a: Slice[float]) { for i in 0..out.len() { out[i] = a[i].floor() } }
fn no_store(a: Slice[float], k: float) { for i in 0..a.len() { let t = a[i] * k } }
fn reassigned(out: Buffer[float], a: Buffer[float], b: Buffer[float]) {
    let mut src = a
    for i in 0..out.len() { out[i] = src[i] * 2.0
        src = b }
}
fn end_in_body(out: SliceMut[float], a: Slice[float]) {
    let mut n = out.len()
    for i in 0..n { out[i] = a[i]
        n = 0 }
}
"#;
    let roots = [
        "sum",
        "carried",
        "shifted",
        "reverse",
        "index_value",
        "ints",
        "copy_ints",
        "branchy",
        "breaks",
        "calls",
        "whiles",
        "inclusive",
        "stepped",
        "two_indices",
        "floors",
        "no_store",
        "reassigned",
        "end_in_body",
    ];
    let mut h = both(src, &roots);
    // Only `stepped` is in the idiom, and it is vectorized.
    let not: Vec<&str> = roots.iter().copied().filter(|n| *n != "stepped").collect();
    for n in &not {
        assert_eq!(taken(&h.0, n), 0, "{n}");
    }
    assert_eq!(taken(&h.0, "stepped"), 1);
    for n in [0usize, 1, 4, 5, 9, 17] {
        let f = |b: usize| Arg::Buf(bf64_plain(b));
        check3(&mut h, "sum", &|| vec![f(n)], false);
        check3(&mut h, "carried", &|| vec![f(n), f(n)], false);
        check3(&mut h, "shifted", &|| vec![f(n)], false);
        check3(&mut h, "reverse", &|| vec![f(n), f(n)], false);
        check3(&mut h, "index_value", &|| vec![f(n)], false);
        check3(&mut h, "branchy", &|| vec![f(n), f(n)], false);
        check3(&mut h, "breaks", &|| vec![f(n), f(n)], false);
        check3(&mut h, "calls", &|| vec![f(n), f(n)], false);
        check3(&mut h, "whiles", &|| vec![f(n), f(n)], false);
        check3(&mut h, "inclusive", &|| vec![f(n), f(n)], false);
        check3(&mut h, "stepped", &|| vec![f(n), f(n)], false);
        check3(&mut h, "floors", &|| vec![f(n), f(n)], false);
        // A buffer variable assigned in the body (scalar: the body writes the register), and the
        // variable of the range's end assigned in the body (the end was evaluated once, before
        // the loop, into a register of its own; the `int` write keeps the loop scalar).
        check3(&mut h, "reassigned", &|| vec![f(n), f(n), f(n + 1)], false);
        check3(&mut h, "end_in_body", &|| vec![f(n), f(n)], false);
        for j in [0, 3, -1, 20] {
            check3(
                &mut h,
                "two_indices",
                &|| vec![f(n), f(n), Arg::Int(j)],
                false,
            );
        }
    }
}

// ---- the compiled loop allocates nothing ----

#[test]
fn a_vectorized_loop_allocates_and_frees_nothing() {
    let h = Harness::new(LOOPS, &["gain64", "mix32", "mix64", "copy32", "channels"]);
    let (a, b, c) = (bf64(100), bf64(100), bf64(100));
    let (f, f2, f3) = (bf32(101), bf32(101), bf32(101));
    let calls = [
        h.prepare("gain64", &[Arg::Buf(a.clone()), Arg::Float(0.5)]),
        h.prepare(
            "mix64",
            &[
                Arg::Buf(a.clone()),
                Arg::Buf(b.clone()),
                Arg::Buf(c.clone()),
                Arg::Float(0.25),
            ],
        ),
        h.prepare(
            "mix32",
            &[
                Arg::Buf(f.clone()),
                Arg::Buf(f2.clone()),
                Arg::Buf(f3.clone()),
                Arg::Float(0.25),
            ],
        ),
        h.prepare("copy32", &[Arg::Buf(f.clone()), Arg::Buf(f2.clone())]),
        h.prepare(
            "channels",
            &[
                Arg::Buf(a.clone()),
                Arg::Buf(b.clone()),
                Arg::Float(0.5),
                Arg::Int(3),
            ],
        ),
    ];
    let mut io = h.new_io();
    let mut done = 0;
    let (allocs, frees) = count(|| {
        for _ in 0..200 {
            for c in &calls {
                if h.run_prepared(c, &mut io) == Outcome::Unit {
                    done += 1;
                }
            }
        }
    });
    assert_eq!(done, 1000);
    assert_eq!((allocs, frees), (0, 0));
    // The positive control: the counter does count.
    let (allocs, _) = count(|| drop(std::hint::black_box(vec![1u8; 64])));
    assert!(allocs > 0);
}

// ---- the vector loop runs when it may, and only then ----

/// A harness whose vector loops count their steps in the returned cell.
fn probed(src: &str, roots: &[&str]) -> (Harness, Box<u64>) {
    let mut cell = Box::new(0u64);
    let setup = Setup {
        options: Options {
            vector_probe: Some(std::ptr::from_mut(&mut *cell) as usize),
            ..Options::default()
        },
        ..Setup::default()
    };
    (Harness::build(&setup, src, roots).expect("builds"), cell)
}

/// The steps the vector loop of `name` made in one call.
fn steps(h: &Harness, cell: &u64, name: &str, args: &[Arg]) -> u64 {
    // SAFETY: `cell` is the live box the compiled code adds to; a volatile read sees its stores.
    unsafe { std::ptr::from_ref(cell).cast_mut().write_volatile(0) };
    let _ = h.run_compiled(name, args);
    // SAFETY: as above.
    unsafe { std::ptr::from_ref(cell).read_volatile() }
}

/// The steps for a loop of `n` elements that nothing stops: `i + 4 < n` is the condition of a
/// step, so that the scalar loop always has an iteration to run.
fn expected(n: u64) -> u64 {
    if n <= 4 { 0 } else { (n - 1) / 4 }
}

#[test]
fn the_vector_loop_runs_exactly_when_the_test_passes() {
    let src = format!(
        "{LOOPS}{}",
        r#"
fn widen_in(out: SliceMut[f32], a: Slice[float], g: float) {
    for i in 0..out.len() { out[i] = f32(a[i] * g) }
}
"#
    );
    let (h, cell) = probed(
        &src,
        &["gain64", "count_n", "range", "mix64", "copy32", "widen_in"],
    );
    let c: &u64 = &cell;
    for n in 0..=40u64 {
        let a = Arg::Buf(bf64_plain(n as usize));
        assert_eq!(
            steps(&h, c, "gain64", &[a, Arg::Float(2.0)]),
            expected(n),
            "{n}"
        );
        let b = bf32_plain(n as usize);
        assert_eq!(
            steps(&h, c, "copy32", &[Arg::Buf(b.clone()), Arg::Buf(b)]),
            expected(n),
            "in place, {n}"
        );
    }
    // A start above zero: the elements counted are the range's.
    let r = |lo: i64, hi: i64, ol: usize, al: usize| {
        steps(
            &h,
            c,
            "range",
            &[
                Arg::Buf(bf64_plain(ol)),
                Arg::Buf(bf64_plain(al)),
                Arg::Int(lo),
                Arg::Int(hi),
            ],
        )
    };
    assert_eq!(r(3, 20, 20, 20), expected(17));
    assert_eq!(r(0, 20, 20, 20), expected(20));
    // The test fails, the scalar loop runs everything: a negative start, an end past either
    // buffer, a frozen destination, an empty range.
    assert_eq!(r(-2, 20, 20, 20), 0);
    assert_eq!(r(0, 21, 20, 20), 0);
    assert_eq!(r(0, 20, 19, 20), 0);
    assert_eq!(r(0, 20, 20, 19), 0);
    assert_eq!(r(5, 5, 20, 20), 0);
    assert_eq!(r(8, 3, 20, 20), 0);
    let frozen = bf64_plain(20);
    frozen.freeze();
    let args = [Arg::Buf(frozen), Arg::Float(2.0), Arg::Int(20)];
    assert_eq!(steps(&h, c, "count_n", &args), 0);
    // Views of one block: the same memory and disjoint ranges vector, a partial overlap does
    // not, nor do two widths over the same bytes.
    let mut mem = vec![0u64; 64];
    let p = mem.as_mut_ptr().cast::<u8>();
    let view = |o: usize, n: u64| {
        // SAFETY: inside the 512 bytes of `mem`.
        Arg::View(unsafe { p.add(o * 8) }, n)
    };
    let two = |h: &Harness, o1: usize, o2: usize, n: u64| {
        steps(
            h,
            c,
            "mix64",
            &[view(o1, n), view(o2, n), view(o2, n), Arg::Float(1.0)],
        )
    };
    assert_eq!(two(&h, 0, 0, 20), expected(20));
    assert_eq!(two(&h, 0, 20, 20), expected(20));
    assert_eq!(two(&h, 20, 0, 20), expected(20));
    assert_eq!(two(&h, 0, 1, 20), 0);
    assert_eq!(two(&h, 3, 0, 20), 0);
    assert_eq!(two(&h, 0, 19, 20), 0);
    assert_eq!(
        steps(
            &h,
            c,
            "widen_in",
            &[view(0, 12), view(0, 12), Arg::Float(1.0)]
        ),
        0
    );
    assert_eq!(
        steps(
            &h,
            c,
            "widen_in",
            &[view(0, 12), view(30, 12), Arg::Float(1.0)]
        ),
        expected(12)
    );
}
