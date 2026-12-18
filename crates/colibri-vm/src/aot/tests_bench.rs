//! The benchmarks of the compiler: the idiom vectorizer and inlining.
//!
//! **The idiom vectorizer** (design 7.5): the three shapes of the acceptance (a gain
//! over a `Buffer`, a gain over a `Slice[f32]` and a copy-add-mix of `Slice[f32]`s) compiled
//! through the in-process JIT module, with and without the vectorizer, against a Rust kernel of
//! the same arithmetic (`#[inline(never)]`, over slices, so that rustc vectorizes it as it would
//! in a plugin).
//!
//! **Inlining** (plan row 16, design 7.5, shapes (c) and (d) of M0-d): a per-sample method call and
//! a call chain `process -> render -> next + tick` over 48,000 samples, compiled with and without
//! inlining and against a Rust kernel of the same arithmetic, once with the methods inlined by
//! rustc (the "x Rust" of the design table) and once with every method `#[inline(never)]` (a call
//! per sample, as the compiled code without inlining makes). `the_call_shapes_agree_with_rust`
//! runs in every test run and compares the results bit for bit; the timing is the ignored
//! `bench_inlining`:
//!
//! ```sh
//! cargo test --release -p colibri-vm --features aot --lib bench_inlining -- --ignored --nocapture
//! ```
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

// ---- inlining: the per-sample method and the call chain ----

pub(super) const CALLS_SRC: &str = r#"
class Biquad {
    b0: float = 0.2
    b1: float = 0.4
    b2: float = 0.2
    a1: float = -0.5
    a2: float = 0.1
    z1: float = 0.0
    z2: float = 0.0
}
impl Biquad {
    fn tick(self, x: float) -> float {
        let y = self.b0 * x + self.z1
        self.z1 = self.b1 * x - self.a1 * y + self.z2
        self.z2 = self.b2 * x - self.a2 * y
        return y
    }
}
class Osc {
    phase: float = 0.0
    inc: float = 0.01
}
impl Osc {
    fn next(self) -> float {
        self.phase += self.inc
        if self.phase >= 1.0 { self.phase -= 1.0 }
        return self.phase * 2.0 - 1.0
    }
}
class Voice {
    osc: Osc
    f: Biquad
    gain: float = 0.5
}
impl Voice {
    fn render(self, x: float) -> float {
        let s = self.osc.next()
        return self.f.tick(x + s) * self.gain
    }
}
fn mk_biquad() -> Biquad { return Biquad {} }
fn mk_voice() -> Voice { return Voice { osc: Osc {}, f: Biquad {}, gain: 0.5 } }
fn reload(dst: Buffer[float], src: Buffer[float], f: Biquad, v: Voice) {
    dst.copy_from(src)
    f.z1 = 0.0
    f.z2 = 0.0
    v.osc.phase = 0.0
    v.f.z1 = 0.0
    v.f.z2 = 0.0
}
fn bq_locals(f: Biquad, buf: Buffer[float]) {
    let b0 = f.b0
    let b1 = f.b1
    let b2 = f.b2
    let a1 = f.a1
    let a2 = f.a2
    let mut z1 = f.z1
    let mut z2 = f.z2
    for i in 0..buf.len() {
        let x = buf[i]
        let y = b0 * x + z1
        z1 = b1 * x - a1 * y + z2
        z2 = b2 * x - a2 * y
        buf[i] = y
    }
    f.z1 = z1
    f.z2 = z2
}
fn bq_fields(f: Biquad, buf: Buffer[float]) {
    for i in 0..buf.len() {
        let x = buf[i]
        let y = f.b0 * x + f.z1
        f.z1 = f.b1 * x - f.a1 * y + f.z2
        f.z2 = f.b2 * x - f.a2 * y
        buf[i] = y
    }
}
fn bq_tick(f: Biquad, buf: Buffer[float]) {
    for i in 0..buf.len() { buf[i] = f.tick(buf[i]) }
}
fn shape(x: float, g: float) -> float {
    return x * g + 0.1 * x * x - 0.25 * g
}
fn bq_helper(f: Biquad, buf: Buffer[float]) {
    let g = f.b0
    for i in 0..buf.len() { buf[i] = shape(buf[i], g) }
}
fn process(v: Voice, buf: Buffer[float]) {
    for i in 0..buf.len() { buf[i] = v.render(buf[i]) }
}
fn bq_chain(v: Voice, buf: Buffer[float]) {
    process(v, buf)
}
class Sine {
    phase: float = 0.0
    inc: float = 0.05
    gain: float = 0.5
    n: int = 0
    step: int = 37
}
fn mk_sine() -> Sine { return Sine {} }
fn osc_reload(dst: Buffer[float], src: Buffer[float], o: Sine) {
    dst.copy_from(src)
    o.phase = 0.0
    o.n = 0
}
fn osc_cnt(o: Sine, buf: Buffer[float]) {
    for i in 0..buf.len() {
        o.n = (o.n + o.step) & 1023
        buf[i] = buf[i] * 0.5 + o.gain * (float(o.n) * 0.0061359).sin()
    }
}
fn osc_saw(o: Sine, buf: Buffer[float]) {
    for i in 0..buf.len() {
        o.phase += o.inc
        o.phase = o.phase - o.phase.floor()
        buf[i] = buf[i] * 0.5 + o.gain * (o.phase * 2.0 - 1.0)
    }
}
fn osc_sin(o: Sine, buf: Buffer[float]) {
    for i in 0..buf.len() {
        buf[i] = buf[i] * 0.5 + o.gain * o.phase.sin()
        o.phase += o.inc
        if o.phase >= 6.283185307179586 { o.phase -= 6.283185307179586 }
    }
}
"#;
const CALL_NAMES: [&str; 10] = [
    "reload",
    "bq_locals",
    "bq_fields",
    "bq_tick",
    "bq_chain",
    "bq_helper",
    "osc_reload",
    "osc_sin",
    "osc_saw",
    "osc_cnt",
];

/// Shape (f), the oscillator of a synth: a phase accumulator field, a `sin` per sample through
/// the run-time table, a gain field (row 19: the call is no barrier of the promotion).
#[derive(Clone, Copy)]
struct SineOsc {
    phase: f64,
    inc: f64,
    gain: f64,
    n: i64,
    step: i64,
}

impl SineOsc {
    fn new() -> SineOsc {
        SineOsc {
            phase: 0.0,
            inc: 0.05,
            gain: 0.5,
            n: 0,
            step: 37,
        }
    }
}

/// Shape (h), an integer phase accumulator (a fixed-point oscillator): the same, `sin` per
/// sample, the phase in an integer field, which stays in a callee-saved register across the call
/// on every target.
#[inline(never)]
fn rust_cnt(o: &mut SineOsc, buf: &mut [f64]) {
    for x in buf {
        o.n = (o.n + o.step) & 1023;
        *x = *x * 0.5 + o.gain * colibri_rt_abi::rt::rt_sin(o.n as f64 * 0.0061359);
    }
}

/// Shape (g), a sawtooth: the same fields, a `floor` per sample (a cheap wrapper, so the
/// loop-carried fields are what the loop costs).
#[inline(never)]
fn rust_saw(o: &mut SineOsc, buf: &mut [f64]) {
    for x in buf {
        o.phase += o.inc;
        o.phase -= colibri_rt_abi::rt::rt_floor(o.phase);
        *x = *x * 0.5 + o.gain * (o.phase * 2.0 - 1.0);
    }
}

/// Shape (f) in Rust, the `sin` of the run-time table's wrapper (`libm`).
#[inline(never)]
fn rust_osc(o: &mut SineOsc, buf: &mut [f64]) {
    for x in buf {
        *x = *x * 0.5 + o.gain * colibri_rt_abi::rt::rt_sin(o.phase);
        o.phase += o.inc;
        if o.phase >= std::f64::consts::TAU {
            o.phase -= std::f64::consts::TAU;
        }
    }
}

#[derive(Clone, Copy)]
struct Bq {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Bq {
    fn new() -> Bq {
        Bq {
            b0: 0.2,
            b1: 0.4,
            b2: 0.2,
            a1: -0.5,
            a2: 0.1,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline(always)]
    fn tick(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }

    #[inline(never)]
    fn tick_call(&mut self, x: f64) -> f64 {
        self.tick(x)
    }
}

#[derive(Clone, Copy)]
struct Osc {
    phase: f64,
    inc: f64,
}

impl Osc {
    #[inline(always)]
    fn next(&mut self) -> f64 {
        self.phase += self.inc;
        if self.phase >= 1.0 {
            self.phase -= 1.0;
        }
        self.phase * 2.0 - 1.0
    }

    #[inline(never)]
    fn next_call(&mut self) -> f64 {
        self.next()
    }
}

#[derive(Clone, Copy)]
struct Voice {
    osc: Osc,
    f: Bq,
    gain: f64,
}

impl Voice {
    fn new() -> Voice {
        Voice {
            osc: Osc {
                phase: 0.0,
                inc: 0.01,
            },
            f: Bq::new(),
            gain: 0.5,
        }
    }

    #[inline(always)]
    fn render(&mut self, x: f64) -> f64 {
        let s = self.osc.next();
        self.f.tick(x + s) * self.gain
    }

    #[inline(never)]
    fn render_call(&mut self, x: f64) -> f64 {
        let s = self.osc.next_call();
        self.f.tick_call(x + s) * self.gain
    }
}

/// The pure per-sample helper of shape (e), inlined by rustc.
#[inline(always)]
fn rust_shape(x: f64, g: f64) -> f64 {
    x * g + 0.1 * x * x - 0.25 * g
}

/// The same, a call per sample.
#[inline(never)]
fn rust_shape_call(x: f64, g: f64) -> f64 {
    rust_shape(x, g)
}

/// Shape (e) with the helper inlined by rustc.
#[inline(never)]
fn rust_helper(f: &mut Bq, buf: &mut [f64]) {
    let g = f.b0;
    for x in buf {
        *x = rust_shape(*x, g);
    }
}

/// Shape (e) with a call per sample.
#[inline(never)]
fn rust_helper_calls(f: &mut Bq, buf: &mut [f64]) {
    let g = f.b0;
    for x in buf {
        *x = rust_shape_call(*x, g);
    }
}

/// Shape (c) with the method inlined by rustc.
#[inline(never)]
fn rust_tick(f: &mut Bq, buf: &mut [f64]) {
    for x in buf {
        *x = f.tick(*x);
    }
}

/// Shape (c) with a call per sample.
#[inline(never)]
fn rust_tick_calls(f: &mut Bq, buf: &mut [f64]) {
    for x in buf {
        *x = f.tick_call(*x);
    }
}

/// Shape (d) with the chain inlined by rustc.
#[inline(never)]
fn rust_chain(v: &mut Voice, buf: &mut [f64]) {
    for x in buf {
        *x = v.render(*x);
    }
}

/// Shape (d) with a call per method.
#[inline(never)]
fn rust_chain_calls(v: &mut Voice, buf: &mut [f64]) {
    for x in buf {
        *x = v.render_call(*x);
    }
}

fn call_harnesses() -> (Harness, Harness) {
    let off = Setup {
        options: Options {
            inline: 0,
            ..Options::default()
        },
        ..Setup::default()
    };
    (
        Harness::build(&Setup::default(), CALLS_SRC, &CALL_NAMES).expect("the inlining build"),
        Harness::build(&off, CALLS_SRC, &CALL_NAMES).expect("the build with the calls"),
    )
}

/// The state a shape of the calls runs on: the objects (interpreter-made, as the compiled code
/// reads them), the working buffer and the input it is reloaded from.
struct CallState {
    f: colibri_core::value::Value,
    v: colibri_core::value::Value,
    work: std::rc::Rc<colibri_core::buf::BufObj>,
    input: std::rc::Rc<colibri_core::buf::BufObj>,
}

impl CallState {
    fn new(h: &mut Harness, d: &Data) -> CallState {
        CallState {
            f: h.make("mk_biquad"),
            v: h.make("mk_voice"),
            work: d.b64(1),
            input: d.b64(0),
        }
    }

    fn reload(&self, h: &Harness) {
        let args = [
            Arg::Buf(self.work.clone()),
            Arg::Buf(self.input.clone()),
            Arg::Ref(self.f.clone()),
            Arg::Ref(self.v.clone()),
        ];
        let (out, io) = h.run_compiled("reload", &args);
        assert!(
            matches!(out, super::tests::Outcome::Unit),
            "{out:?} {:?}",
            io.fault
        );
    }

    fn args(&self, shape: &str) -> Vec<Arg> {
        let obj = if shape == "bq_chain" {
            &self.v
        } else {
            &self.f
        };
        vec![Arg::Ref(obj.clone()), Arg::Buf(self.work.clone())]
    }
}

/// Runs `shape` compiled on the state's input and returns the working buffer as bits.
fn run_shape(h: &Harness, st: &CallState, shape: &str) -> Vec<u64> {
    st.reload(h);
    let (out, io) = h.run_compiled(shape, &st.args(shape));
    assert!(
        matches!(out, super::tests::Outcome::Unit),
        "{out:?} {:?}",
        io.fault
    );
    bits64(&st.work)
}

#[test]
fn the_call_shapes_agree_with_rust() {
    let (mut inl, mut off) = call_harnesses();
    // The calls of the shapes are inlined with the default and none is without.
    assert!(off.compiled.inlined.is_empty());
    eprintln!("body sizes: {:?}", inl.compiled.body_sizes);
    for (caller, callee) in [
        ("bq_tick", "Biquad.tick"),
        ("process", "Voice.render"),
        ("bq_helper", "shape"),
    ] {
        let pair = (inl.fn_id(caller), inl.fn_id(callee));
        assert!(
            inl.compiled.inlined.contains(&pair),
            "{caller} -> {callee} was not inlined: {:?}",
            inl.compiled.inlined
        );
    }
    for n in [0, 1, 5, 64, 1001] {
        let d = Data::new(n);
        let bits_of = |v: &[f64]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
        let mut tick = d.f64s[0].clone();
        rust_tick(&mut Bq::new(), &mut tick);
        let mut tick_calls = d.f64s[0].clone();
        rust_tick_calls(&mut Bq::new(), &mut tick_calls);
        let mut chain = d.f64s[0].clone();
        rust_chain(&mut Voice::new(), &mut chain);
        let mut chain_calls = d.f64s[0].clone();
        rust_chain_calls(&mut Voice::new(), &mut chain_calls);
        let mut helper = d.f64s[0].clone();
        rust_helper(&mut Bq::new(), &mut helper);
        let mut helper_calls = d.f64s[0].clone();
        rust_helper_calls(&mut Bq::new(), &mut helper_calls);
        assert_eq!(bits_of(&helper), bits_of(&helper_calls));
        assert_eq!(bits_of(&tick), bits_of(&tick_calls));
        assert_eq!(bits_of(&chain), bits_of(&chain_calls));
        for h in [&mut inl, &mut off] {
            let st = CallState::new(h, &d);
            // Shapes (a) and (b) are the same arithmetic as (c): the same bits.
            for shape in ["bq_locals", "bq_fields", "bq_tick"] {
                assert_eq!(run_shape(h, &st, shape), bits_of(&tick), "{shape}, n {n}");
            }
            assert_eq!(
                run_shape(h, &st, "bq_helper"),
                bits_of(&helper),
                "helper, n {n}"
            );
            assert_eq!(
                run_shape(h, &st, "bq_chain"),
                bits_of(&chain),
                "chain, n {n}"
            );
        }
    }
}

/// Shapes (f) and (g), with the pass on and off: the bits of the Rust loop over the same wrapper.
#[test]
fn the_oscillators_with_a_math_call_agree_with_rust() {
    for promote in [true, false] {
        let setup = Setup {
            options: Options {
                promote,
                ..Options::default()
            },
            ..Setup::default()
        };
        let mut h = Harness::build(&setup, CALLS_SRC, &CALL_NAMES).expect("the build");
        // The loops carry `phase`, `inc` and `gain` across the call where floats are promoted
        // across one.
        for shape in ["osc_sin", "osc_saw", "osc_cnt"] {
            let fields: u32 = h
                .compiled
                .promoted
                .iter()
                .filter(|(f, _)| h.program.fns[f.0 as usize].name == shape)
                .map(|(_, s)| s.fields)
                .sum();
            // All three are floats: promoted across the call only on the targets that do that
            // (Windows x64, aarch64; not System V x86-64).
            let module = super::harness::jit_module();
            let floats = super::promote::floats_cross_pure_calls({
                use cranelift_module::Module;
                module.isa()
            });
            // `osc_cnt`: the integers `n` and `step`, and the float `gain`. `osc_saw` has no
            // call left (`floor` is in line, row 20): all three on every target.
            let want = match shape {
                "osc_cnt" => 2 + u32::from(floats),
                "osc_saw" => 3,
                _ => u32::from(floats) * 3,
            };
            assert_eq!(fields, if promote { want } else { 0 }, "{shape}");
        }
        for (shape, n) in ["osc_sin", "osc_saw", "osc_cnt"]
            .into_iter()
            .flat_map(|s| [0, 1, 5, 64, 1001, 4000].map(|n| (s, n)))
        {
            let d = Data::new(n);
            let o = h.make("mk_sine");
            let (work, input) = (d.b64(1), d.b64(0));
            let reload = [
                Arg::Buf(work.clone()),
                Arg::Buf(input.clone()),
                Arg::Ref(o.clone()),
            ];
            let (out, io) = h.run_compiled("osc_reload", &reload);
            assert!(matches!(out, super::tests::Outcome::Unit), "{:?}", io.fault);
            let (out, io) = h.run_compiled(shape, &[Arg::Ref(o), Arg::Buf(work.clone())]);
            assert!(matches!(out, super::tests::Outcome::Unit), "{:?}", io.fault);
            let mut want = d.f64s[0].clone();
            if shape == "osc_sin" {
                rust_osc(&mut SineOsc::new(), &mut want);
            } else if shape == "osc_saw" {
                rust_saw(&mut SineOsc::new(), &mut want);
            } else {
                rust_cnt(&mut SineOsc::new(), &mut want);
            }
            assert_eq!(
                bits64(&work),
                want.iter().map(|x| x.to_bits()).collect::<Vec<_>>(),
                "{shape}, promote {promote}, n {n}"
            );
        }
    }
}

#[test]
#[ignore = "a benchmark: cargo test --release ... bench_inlining -- --ignored --nocapture"]
fn bench_inlining() {
    const N: usize = 48_000;
    let (mut inl, mut off) = call_harnesses();
    let d = Data::new(N);
    let (runs, reps) = (15, 40);
    let sizes = |h: &Harness| -> Vec<(String, u32)> {
        h.compiled
            .code
            .iter()
            .map(|c| (h.program.fns[c.fn_id.0 as usize].name.clone(), c.size))
            .collect()
    };
    eprintln!("bytes of code, inlining on: {:?}", sizes(&inl));
    eprintln!("bytes of code, inlining off: {:?}", sizes(&off));
    eprintln!("inlined calls: {:?}", inl.compiled.inlined);
    eprintln!("body sizes: {:?}", inl.compiled.body_sizes);
    // Median ns per call of the timed part of `run`, the state reloaded (not timed) before each.
    let timed = |mut reload: Box<dyn FnMut() + '_>, mut run: Box<dyn FnMut() + '_>| -> f64 {
        let mut t: Vec<f64> = Vec::new();
        for _ in 0..runs {
            let mut total = 0.0;
            for _ in 0..reps {
                reload();
                let t0 = Instant::now();
                run();
                total += t0.elapsed().as_nanos() as f64;
            }
            t.push(total / reps as f64);
        }
        t.sort_by(f64::total_cmp);
        t[t.len() / 2] / N as f64
    };
    let mut rows = Vec::new();
    for (name, shape) in [
        ("(a) state in locals", "bq_locals"),
        ("(b) class fields in the loop", "bq_fields"),
        ("(c) per-sample method", "bq_tick"),
        ("(d) chain process->render->next+tick", "bq_chain"),
        ("(e) pure per-sample helper", "bq_helper"),
    ] {
        let mut compiled = [0.0; 2];
        for (i, h) in [&mut off, &mut inl].into_iter().enumerate() {
            let st = CallState::new(h, &d);
            let h: &Harness = h;
            let args = st.args(shape);
            let call = h.prepare(shape, &args);
            let mut io = h.new_io();
            compiled[i] = timed(
                Box::new(|| st.reload(h)),
                Box::new(|| {
                    h.run_prepared(&call, &mut io);
                }),
            );
        }
        let state = std::cell::RefCell::new((Bq::new(), Voice::new(), d.f64s[0].clone()));
        let mut rust = [0.0; 2];
        for (i, calls) in [false, true].into_iter().enumerate() {
            rust[i] = timed(
                Box::new(|| {
                    let (f, v, work) = &mut *state.borrow_mut();
                    work.copy_from_slice(&d.f64s[0]);
                    *f = Bq::new();
                    *v = Voice::new();
                }),
                Box::new(|| {
                    let (f, v, work) = &mut *state.borrow_mut();
                    match (shape, calls) {
                        ("bq_chain", false) => rust_chain(std::hint::black_box(v), work),
                        ("bq_chain", true) => rust_chain_calls(std::hint::black_box(v), work),
                        ("bq_helper", false) => rust_helper(std::hint::black_box(f), work),
                        ("bq_helper", true) => rust_helper_calls(std::hint::black_box(f), work),
                        // (a), (b) and (c) are the same arithmetic.
                        (_, false) => rust_tick(std::hint::black_box(f), work),
                        (_, true) => rust_tick_calls(std::hint::black_box(f), work),
                    }
                }),
            );
        }
        rows.push((name, compiled[0], compiled[1], rust[0], rust[1]));
    }
    eprintln!("ns per sample over {N} samples (median of {runs} runs of {reps} calls)");
    eprintln!(
        "{:<38} {:>8} {:>8} {:>8} {:>8}   {:>9} {:>9} {:>9}",
        "shape", "calls", "inlined", "rust", "rust-call", "calls/rust", "inl/rust", "inl/r-call"
    );
    for (name, calls, inl, rust, rcall) in rows {
        eprintln!(
            "{name:<38} {calls:>8.3} {inl:>8.3} {rust:>8.3} {rcall:>8.3}   {:>8.2}x {:>8.2}x {:>8.2}x",
            calls / rust,
            inl / rust,
            inl / rcall
        );
    }
}

/// Row 17, promotion of loop-carried fields: shapes (a) to (d) compiled with the pass off and
/// on (inlining on in both), against the Rust kernel with the methods inlined by rustc. The same
/// harness as `bench_inlining`; `the_call_shapes_agree_with_rust` (every test run) checks that the
/// two builds give the same bits as Rust.
///
/// ```sh
/// cargo test --release -p colibri-vm --features aot --lib bench_promotion -- --ignored --nocapture
/// ```
#[test]
#[ignore = "a benchmark: cargo test --release ... bench_promotion -- --ignored --nocapture"]
fn bench_promotion() {
    const N: usize = 48_000;
    let build = |promote: bool| {
        let setup = Setup {
            options: Options {
                promote,
                ..Options::default()
            },
            ..Setup::default()
        };
        Harness::build(&setup, CALLS_SRC, &CALL_NAMES).expect("the build")
    };
    let (mut off, mut on) = (build(false), build(true));
    assert!(off.compiled.promoted.is_empty());
    eprintln!("promoted: {:?}", on.compiled.promoted);
    let d = Data::new(N);
    let (runs, reps) = (15, 40);
    let timed = |mut reload: Box<dyn FnMut() + '_>, mut run: Box<dyn FnMut() + '_>| -> f64 {
        let mut t: Vec<f64> = Vec::new();
        for _ in 0..runs {
            let mut total = 0.0;
            for _ in 0..reps {
                reload();
                let t0 = Instant::now();
                run();
                total += t0.elapsed().as_nanos() as f64;
            }
            t.push(total / reps as f64);
        }
        t.sort_by(f64::total_cmp);
        t[t.len() / 2] / N as f64
    };
    let mut rows = Vec::new();
    for (name, shape) in [
        ("(a) state in locals", "bq_locals"),
        ("(b) class fields in the loop", "bq_fields"),
        ("(c) per-sample method", "bq_tick"),
        ("(d) chain process->render->next+tick", "bq_chain"),
        ("(e) pure per-sample helper", "bq_helper"),
    ] {
        let mut compiled = [0.0; 2];
        for (i, h) in [&mut off, &mut on].into_iter().enumerate() {
            let st = CallState::new(h, &d);
            let h: &Harness = h;
            let args = st.args(shape);
            let call = h.prepare(shape, &args);
            let mut io = h.new_io();
            compiled[i] = timed(
                Box::new(|| st.reload(h)),
                Box::new(|| {
                    h.run_prepared(&call, &mut io);
                }),
            );
        }
        let state = std::cell::RefCell::new((Bq::new(), Voice::new(), d.f64s[0].clone()));
        let rust = timed(
            Box::new(|| {
                let (f, v, work) = &mut *state.borrow_mut();
                work.copy_from_slice(&d.f64s[0]);
                *f = Bq::new();
                *v = Voice::new();
            }),
            Box::new(|| {
                let (f, v, work) = &mut *state.borrow_mut();
                match shape {
                    "bq_chain" => rust_chain(std::hint::black_box(v), work),
                    "bq_helper" => rust_helper(std::hint::black_box(f), work),
                    _ => rust_tick(std::hint::black_box(f), work),
                }
            }),
        );
        rows.push((name, compiled[0], compiled[1], rust));
    }
    // Shapes (f) and (g): oscillators with a pure math call per sample (row 19).
    for (name, shape) in [
        ("(f) oscillator, sin per sample", "osc_sin"),
        ("(g) sawtooth, floor per sample", "osc_saw"),
        ("(h) int phase, sin per sample", "osc_cnt"),
    ] {
        let mut compiled = [0.0; 2];
        for (i, h) in [&mut off, &mut on].into_iter().enumerate() {
            let o = h.make("mk_sine");
            let (work, input) = (d.b64(1), d.b64(0));
            let h: &Harness = h;
            let reload = [
                Arg::Buf(work.clone()),
                Arg::Buf(input.clone()),
                Arg::Ref(o.clone()),
            ];
            let args = [Arg::Ref(o), Arg::Buf(work)];
            let call = h.prepare(shape, &args);
            let mut io = h.new_io();
            compiled[i] = timed(
                Box::new(|| {
                    h.run_compiled("osc_reload", &reload);
                }),
                Box::new(|| {
                    h.run_prepared(&call, &mut io);
                }),
            );
        }
        let state = std::cell::RefCell::new((SineOsc::new(), d.f64s[0].clone()));
        let rust = timed(
            Box::new(|| {
                let (o, work) = &mut *state.borrow_mut();
                work.copy_from_slice(&d.f64s[0]);
                *o = SineOsc::new();
            }),
            Box::new(|| {
                let (o, work) = &mut *state.borrow_mut();
                if shape == "osc_sin" {
                    rust_osc(std::hint::black_box(o), work);
                } else if shape == "osc_saw" {
                    rust_saw(std::hint::black_box(o), work);
                } else {
                    rust_cnt(std::hint::black_box(o), work);
                }
            }),
        );
        rows.push((name, compiled[0], compiled[1], rust));
    }
    eprintln!("ns per sample over {N} samples (median of {runs} runs of {reps} calls)");
    eprintln!(
        "{:<38} {:>9} {:>9} {:>8}   {:>9} {:>9}",
        "shape", "no promo", "promoted", "rust", "off/rust", "on/rust"
    );
    for (name, off, on, rust) in rows {
        eprintln!(
            "{name:<38} {off:>9.3} {on:>9.3} {rust:>8.3}   {:>8.2}x {:>8.2}x",
            off / rust,
            on / rust
        );
    }
}
