//! The benchmark of the idiom vectorizer (design 7.5): the three shapes of the acceptance (a gain
//! over a `Buffer`, a gain over a `Slice[f32]` and a copy-add-mix of `Slice[f32]`s) compiled
//! through the in-process JIT module, with and without the vectorizer, against a Rust kernel of
//! the same arithmetic (`#[inline(never)]`, over slices, so that rustc vectorizes it as it would
//! in a plugin).
//!
//! `the_benchmark_kernels_agree_with_rust` runs in every test run and compares the results bit
//! for bit. The timing is the ignored `bench_vectorizer`:
//!
//! ```sh
//! cargo test --release -p colibri-vm --features aot --lib bench_vectorizer -- --ignored --nocapture
//! ```
//!
//! It prints the median ns per sample of each shape and the ratio to Rust. Wall times are noisy on
//! a shared machine: compare the ratios and run it again.

use std::time::Instant;

use super::Options;
use super::tests::{Arg, Harness, Setup};
use super::tests_buf::{bf32_plain, bf64_plain};

const SRC: &str = r#"
fn gain64(b: Buffer[float], g: float) { for i in 0..b.len() { b[i] = b[i] * g } }
fn gain32(b: SliceMut[f32], g: float) { for i in 0..b.len() { b[i] = f32(float(b[i]) * g) } }
fn mix32(out: SliceMut[f32], a: Slice[f32], b: Slice[f32], g: float) {
    for i in 0..out.len() { out[i] = f32(float(a[i]) + float(b[i]) * g) }
}
fn mix64(out: SliceMut[float], a: Slice[float], b: Slice[float], g: float) {
    for i in 0..out.len() { out[i] = a[i] + b[i] * g }
}
"#;
const NAMES: [&str; 4] = ["gain64", "gain32", "mix32", "mix64"];

#[inline(never)]
fn rust_gain64(b: &mut [f64], g: f64) {
    for x in b {
        *x *= g;
    }
}

#[inline(never)]
fn rust_gain32(b: &mut [f32], g: f64) {
    for x in b {
        *x = (f64::from(*x) * g) as f32;
    }
}

#[inline(never)]
fn rust_mix32(out: &mut [f32], a: &[f32], b: &[f32], g: f64) {
    for ((o, x), y) in out.iter_mut().zip(a).zip(b) {
        *o = (f64::from(*x) + f64::from(*y) * g) as f32;
    }
}

#[inline(never)]
fn rust_mix64(out: &mut [f64], a: &[f64], b: &[f64], g: f64) {
    for ((o, x), y) in out.iter_mut().zip(a).zip(b) {
        *o = *x + *y * g;
    }
}

fn bits64(b: &colibri_core::buf::BufObj) -> Vec<u64> {
    b.to_bytes()
        .as_chunks::<8>()
        .0
        .iter()
        .map(|c| u64::from_le_bytes(*c))
        .collect()
}

fn bits32(b: &colibri_core::buf::BufObj) -> Vec<u32> {
    b.to_bytes()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect()
}

fn harnesses() -> (Harness, Harness) {
    let off = Setup {
        options: Options {
            vectorize: false,
            ..Options::default()
        },
        ..Setup::default()
    };
    (
        Harness::new(SRC, &NAMES),
        Harness::build(&off, SRC, &NAMES).expect("the scalar build"),
    )
}

/// The samples of the shapes: `n` elements.
struct Data {
    f64s: [Vec<f64>; 3],
    f32s: [Vec<f32>; 3],
}

impl Data {
    fn new(n: usize) -> Data {
        let v = |k: usize| -> Vec<f64> {
            (0..n)
                .map(|i| ((i * 7919 + k * 104_729) % 2001) as f64 * 0.001 - 1.0)
                .collect()
        };
        Data {
            f64s: [v(0), v(1), v(2)],
            f32s: [0, 1, 2].map(|k| v(k).into_iter().map(|x| x as f32).collect()),
        }
    }
}

impl Data {
    fn b64(&self, k: usize) -> std::rc::Rc<colibri_core::buf::BufObj> {
        let b = bf64_plain(self.f64s[k].len());
        for (i, x) in self.f64s[k].iter().enumerate() {
            b.set(i as i64, &colibri_core::value::Value::Float(*x))
                .unwrap();
        }
        b
    }

    fn b32(&self, k: usize) -> std::rc::Rc<colibri_core::buf::BufObj> {
        let b = bf32_plain(self.f32s[k].len());
        for (i, x) in self.f32s[k].iter().enumerate() {
            b.set(i as i64, &colibri_core::value::Value::F32(*x))
                .unwrap();
        }
        b
    }
}

const G: f64 = 0.8125;

/// Runs every shape once in `h` and in Rust on `n` elements and compares the results.
fn agree(h: &Harness, n: usize) {
    let d = Data::new(n);
    let b64 = |k: usize| {
        let b = bf64_plain(n);
        for (i, x) in d.f64s[k].iter().enumerate() {
            b.set(i as i64, &colibri_core::value::Value::Float(*x))
                .unwrap();
        }
        b
    };
    let b32 = |k: usize| {
        let b = bf32_plain(n);
        for (i, x) in d.f32s[k].iter().enumerate() {
            b.set(i as i64, &colibri_core::value::Value::F32(*x))
                .unwrap();
        }
        b
    };
    let mut want = d.f64s[0].clone();
    rust_gain64(&mut want, G);
    let b = b64(0);
    h.run_compiled("gain64", &[Arg::Buf(b.clone()), Arg::Float(G)]);
    assert_eq!(
        bits64(&b),
        want.iter().map(|x| x.to_bits()).collect::<Vec<_>>()
    );
    let mut want = d.f32s[0].clone();
    rust_gain32(&mut want, G);
    let b = b32(0);
    h.run_compiled("gain32", &[Arg::Buf(b.clone()), Arg::Float(G)]);
    assert_eq!(
        bits32(&b),
        want.iter().map(|x| x.to_bits()).collect::<Vec<_>>()
    );
    let mut want = d.f32s[0].clone();
    rust_mix32(&mut want, &d.f32s[1], &d.f32s[2], G);
    let o = b32(0);
    h.run_compiled(
        "mix32",
        &[
            Arg::Buf(o.clone()),
            Arg::Buf(b32(1)),
            Arg::Buf(b32(2)),
            Arg::Float(G),
        ],
    );
    assert_eq!(
        bits32(&o),
        want.iter().map(|x| x.to_bits()).collect::<Vec<_>>()
    );
    let mut want = d.f64s[0].clone();
    rust_mix64(&mut want, &d.f64s[1], &d.f64s[2], G);
    let o = b64(0);
    h.run_compiled(
        "mix64",
        &[
            Arg::Buf(o.clone()),
            Arg::Buf(b64(1)),
            Arg::Buf(b64(2)),
            Arg::Float(G),
        ],
    );
    assert_eq!(
        bits64(&o),
        want.iter().map(|x| x.to_bits()).collect::<Vec<_>>()
    );
}

#[test]
fn the_benchmark_kernels_agree_with_rust() {
    let (v, s) = harnesses();
    for n in [0, 1, 5, 64, 1001] {
        agree(&v, n);
        agree(&s, n);
    }
}

/// The median of `runs` timings of `f` (each of `reps` calls), in ns per call.
fn median(runs: usize, reps: usize, mut f: impl FnMut()) -> f64 {
    let mut t: Vec<f64> = (0..runs)
        .map(|_| {
            let t0 = Instant::now();
            for _ in 0..reps {
                f();
            }
            t0.elapsed().as_nanos() as f64 / reps as f64
        })
        .collect();
    t.sort_by(f64::total_cmp);
    t[t.len() / 2]
}

#[test]
#[ignore = "a benchmark: cargo test --release ... bench_vectorizer -- --ignored --nocapture"]
fn bench_vectorizer() {
    const N: usize = 48_000;
    let (v, s) = harnesses();
    let d = Data::new(N);
    let (runs, reps) = (15, 200);
    let mut rows = Vec::new();
    for (name, vec_h) in [
        ("gain64 (Buffer[float])", 0),
        ("gain32 (SliceMut[f32])", 1),
        ("mix32 (Slice[f32] x3)", 2),
        ("mix64 (Slice[float] x3)", 3),
    ] {
        let fname = NAMES[vec_h];
        let (a, b, c) = (d.b64(0), d.b64(1), d.b64(2));
        let (fa, fb, fc) = (d.b32(0), d.b32(1), d.b32(2));
        let args: Vec<Arg> = match fname {
            "gain64" => vec![Arg::Buf(a.clone()), Arg::Float(1.0)],
            "gain32" => vec![Arg::Buf(fa.clone()), Arg::Float(1.0)],
            "mix32" => vec![
                Arg::Buf(fa.clone()),
                Arg::Buf(fb.clone()),
                Arg::Buf(fc.clone()),
                Arg::Float(0.0),
            ],
            _ => vec![
                Arg::Buf(a.clone()),
                Arg::Buf(b.clone()),
                Arg::Buf(c.clone()),
                Arg::Float(0.0),
            ],
        };
        let mut io = v.new_io();
        let (cv, cs) = (v.prepare(fname, &args), s.prepare(fname, &args));
        // A gain of 1.0 and a mix of 0.0 keep the data in range over the repeated calls.
        let t_vec = median(runs, reps, || {
            v.run_prepared(&cv, &mut io);
        });
        let mut io = s.new_io();
        let t_scalar = median(runs, reps, || {
            s.run_prepared(&cs, &mut io);
        });
        let mut x64 = d.f64s[0].clone();
        let mut x32 = d.f32s[0].clone();
        let t_rust = median(runs, reps, || match fname {
            "gain64" => rust_gain64(std::hint::black_box(&mut x64), std::hint::black_box(1.0)),
            "gain32" => rust_gain32(std::hint::black_box(&mut x32), std::hint::black_box(1.0)),
            "mix32" => rust_mix32(
                std::hint::black_box(&mut x32),
                std::hint::black_box(&d.f32s[1]),
                std::hint::black_box(&d.f32s[2]),
                std::hint::black_box(0.0),
            ),
            _ => rust_mix64(
                std::hint::black_box(&mut x64),
                std::hint::black_box(&d.f64s[1]),
                std::hint::black_box(&d.f64s[2]),
                std::hint::black_box(0.0),
            ),
        });
        rows.push((
            name,
            t_scalar / N as f64,
            t_vec / N as f64,
            t_rust / N as f64,
        ));
    }
    eprintln!("ns per sample over {N} samples (median of {runs} runs of {reps} calls)");
    eprintln!(
        "{:<26} {:>9} {:>9} {:>9}   {:>8} {:>8}",
        "shape", "scalar", "vector", "rust", "sc/rust", "vec/rust"
    );
    for (name, sc, ve, ru) in rows {
        eprintln!(
            "{name:<26} {sc:>9.3} {ve:>9.3} {ru:>9.3}   {:>7.2}x {:>7.2}x",
            sc / ru,
            ve / ru
        );
    }
}
