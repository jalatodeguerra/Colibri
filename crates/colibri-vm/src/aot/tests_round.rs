//! Row 20: `floor`, `ceil`, `trunc`, `round`, `min` and `max` of floats in line (design 4).
//!
//! The claim is that the compiled code gives, for every input, the bits of the interpreter's
//! method, which are the `libm` crate's `floor`, `ceil`, `trunc` and `round` and the language's
//! `min`/`max` rule (`colibri_core::num`). Three lowerings are compared with it on the same
//! programs: what the target gets ([`RoundMode::Auto`]: the integer algorithm on x86-64,
//! `frint*` on aarch64), the integer algorithm on whatever the target is ([`RoundMode::Bits`],
//! which is what the aarch64 run of these tests adds to x86-64's), and the call of the wrapper
//! through the table ([`RoundMode::Table`], what rows 19 and before did).
//!
//! * The edge values go through the interpreter itself (`Harness::check`: both tiers, same bits).
//! * The mass tests run the compiled loop over millions of bit patterns and compare with the
//!   `libm` function the interpreter calls: every special value, random patterns over the whole
//!   `f64` space (subnormals included), every exponent with the interesting mantissas, every
//!   power of two and its neighbours, integers and half-integers of every size with their
//!   neighbours. `COLIBRI_ROUND_SAMPLES` scales the random part (default 300,000 patterns per
//!   function; the evidence of the row was a run with 60,000,000).
//! * The same in the floating point environment the plugin layer sets around `process`
//!   (`FTZ`/`DAZ` on x86-64, `FZ` on aarch64: design 3.6), where float instructions read a
//!   subnormal as a zero: the rounding functions stay `libm`'s, `min` and `max` give an operand
//!   (or the zero it was read as).
//! * No call is left: the stack bound of a root that only rounds has no run-time function below
//!   its frame, and every program of the harness is gated as an object for the three targets.

use std::rc::Rc;

use colibri_core::buf::{BufObj, ElemKind};

use super::lower::RoundMode;
use super::tests::{Arg, Harness, Outcome, Setup};
use super::{Options, RUNTIME_STACK};

const MODES: [RoundMode; 3] = [RoundMode::Auto, RoundMode::Table, RoundMode::Bits];

fn harness(mode: RoundMode, src: &str, roots: &[&str]) -> Harness {
    let setup = Setup {
        options: Options {
            round: mode,
            // The mass loops are scalar on purpose: the vectorizer has its own `min`/`max`.
            vectorize: false,
            ..Options::default()
        },
        ..Setup::default()
    };
    Harness::build(&setup, src, roots).unwrap_or_else(|e| panic!("{mode:?}: {e}"))
}

/// A small deterministic generator (xorshift64*), so that a failure repeats.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
}

fn samples() -> usize {
    std::env::var("COLIBRI_ROUND_SAMPLES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300_000)
}

/// The bits of the values where rounding goes wrong: the specials, every exponent with its
/// extreme mantissas, every power of two and its neighbours, integers and half-integers of
/// every size with their neighbours.
fn structured_bits() -> Vec<u64> {
    let mut v: Vec<u64> = Vec::new();
    let mut add = |b: u64| {
        v.push(b);
        v.push(b ^ (1 << 63));
    };
    // The specials, signaling and quiet NaNs with payloads.
    for b in [
        0u64,
        1,
        2,
        0x000f_ffff_ffff_ffff,
        0x0010_0000_0000_0000,
        0x7fef_ffff_ffff_ffff,
        0x7ff0_0000_0000_0000,
        0x7ff0_0000_0000_0001,
        0x7ff4_0000_0000_0000,
        0x7ff7_ffff_ffff_ffff,
        0x7ff8_0000_0000_0000,
        0x7ff8_0000_0000_0001,
        0x7fff_ffff_ffff_ffff,
        0x7ffc_0000_dead_beef,
    ] {
        add(b);
    }
    // Every exponent, with the mantissas at the ends and in the middle.
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for e in 0u64..2048 {
        for m in [
            0u64,
            1,
            2,
            3,
            0x0008_0000_0000_0000,
            0x0007_ffff_ffff_ffff,
            0x0008_0000_0000_0001,
            0x000f_ffff_ffff_ffff,
            0x000f_ffff_ffff_fffe,
            0x0004_0000_0000_0000,
            0x0000_0000_0000_0800,
            rng.next() & 0x000f_ffff_ffff_ffff,
            rng.next() & 0x000f_ffff_ffff_ffff,
            rng.next() & 0x000f_ffff_ffff_ffff,
        ] {
            add(e << 52 | m);
        }
    }
    // (The powers of two and their neighbours are the exponents above with mantissas 0, 1 and
    // all ones.) Integers and half-integers, small ones in a row and large ones at random, each with
    // the neighbours in the last place, and the numbers just under the next integer.
    let mut ints: Vec<f64> = (0..3000).map(f64::from).collect();
    for j in 1..=53 {
        let p = (1u64 << j) as f64;
        ints.extend([p - 2.0, p - 1.0, p, p + 1.0, p + 2.0]);
    }
    for _ in 0..4000 {
        let k = (rng.next() >> (12 + rng.next() % 52)) as f64;
        ints.push(k);
    }
    for k in ints {
        for frac in [0.0, 0.25, 0.5, 0.75, 0.999_999_999_999_999_9] {
            let x = k + frac;
            let b = x.to_bits();
            for d in [-2i64, -1, 0, 1, 2] {
                add(b.wrapping_add_signed(d));
            }
        }
    }
    v
}

/// `structured_bits` and `n` random patterns.
fn all_bits(n: usize) -> Vec<u64> {
    let mut v = structured_bits();
    let mut rng = Rng(0x0123_4567_89ab_cdef);
    // Random patterns; every fourth one with the exponent of a number below 2^60, where the
    // rounding happens (a uniform pattern is mostly huge, tiny or a NaN).
    v.extend((0..n).map(|i| {
        let b = rng.next();
        if i % 4 == 0 {
            let e = 1023 - 8 + rng.next() % 70;
            b & 0x800f_ffff_ffff_ffff | e << 52
        } else {
            b
        }
    }));
    v
}

fn buf_of(bits: &[u64]) -> Rc<BufObj> {
    let bytes: Vec<u8> = bits.iter().flat_map(|b| b.to_le_bytes()).collect();
    BufObj::from_bytes(ElemKind::F64, &bytes).expect("a buffer")
}

fn bits_of(b: &BufObj) -> Vec<u64> {
    let bytes = b.to_bytes();
    bytes
        .as_chunks::<8>()
        .0
        .iter()
        .map(|c| u64::from_le_bytes(*c))
        .collect()
}

fn run_unit(h: &Harness, name: &str, args: &[Arg]) {
    let (out, io) = h.run_compiled(name, args);
    assert!(
        matches!(out, Outcome::Unit),
        "{name}: {out:?} {:?}",
        io.fault
    );
}

const MASS_SRC: &str = r#"
fn m_floor(b: Buffer[float]) { let mut i = 0
    while i < b.len() { b[i] = b[i].floor()
        i += 1 } }
fn m_ceil(b: Buffer[float]) { let mut i = 0
    while i < b.len() { b[i] = b[i].ceil()
        i += 1 } }
fn m_trunc(b: Buffer[float]) { let mut i = 0
    while i < b.len() { b[i] = b[i].trunc()
        i += 1 } }
fn m_round(b: Buffer[float]) { let mut i = 0
    while i < b.len() { b[i] = b[i].round()
        i += 1 } }
fn m_min(a: Buffer[float], b: Buffer[float], o: Buffer[float]) { let mut i = 0
    while i < a.len() { o[i] = a[i].min(b[i])
        i += 1 } }
fn m_max(a: Buffer[float], b: Buffer[float], o: Buffer[float]) { let mut i = 0
    while i < a.len() { o[i] = a[i].max(b[i])
        i += 1 } }
fn k_min(a: Buffer[float], o: Buffer[float]) { let mut i = 0
    while i < a.len() { o[i] = a[i].min(0.75)
        i += 1 } }
fn k_max(a: Buffer[float], o: Buffer[float]) { let mut i = 0
    while i < a.len() { o[i] = a[i].max(-0.75)
        i += 1 } }
fn k_cmin(a: Buffer[float], o: Buffer[float]) { let mut i = 0
    while i < a.len() { o[i] = (0.75).min(a[i])
        i += 1 } }
fn k_cmax(a: Buffer[float], o: Buffer[float]) { let mut i = 0
    while i < a.len() { o[i] = (-0.75).max(a[i])
        i += 1 } }
fn k_min0(a: Buffer[float], o: Buffer[float]) { let mut i = 0
    while i < a.len() { o[i] = a[i].min(0.0)
        i += 1 } }
fn k_max0(a: Buffer[float], o: Buffer[float]) { let mut i = 0
    while i < a.len() { o[i] = a[i].max(0.0)
        i += 1 } }
fn k_min_n0(a: Buffer[float], o: Buffer[float]) { let mut i = 0
    while i < a.len() { o[i] = a[i].min(-0.0)
        i += 1 } }
fn k_max_n0(a: Buffer[float], o: Buffer[float]) { let mut i = 0
    while i < a.len() { o[i] = a[i].max(-0.0)
        i += 1 } }
fn k_clip(a: Buffer[float], o: Buffer[float]) { let mut i = 0
    while i < a.len() { o[i] = a[i].min(0.75).max(-0.75)
        i += 1 } }
"#;

const MASS_ROOTS: [&str; 15] = [
    "m_floor", "m_ceil", "m_trunc", "m_round", "m_min", "m_max", "k_min", "k_max", "k_cmin",
    "k_cmax", "k_min0", "k_max0", "k_min_n0", "k_max_n0", "k_clip",
];

fn mass_harness(mode: RoundMode) -> Harness {
    harness(mode, MASS_SRC, &MASS_ROOTS)
}

type Unary = fn(f64) -> f64;

/// The `libm` function the interpreter calls for each rounding method.
fn libm_of(name: &str) -> Unary {
    match name {
        "m_floor" => libm::floor,
        "m_ceil" => libm::ceil,
        "m_trunc" => libm::trunc,
        "m_round" => libm::round,
        other => panic!("{other}"),
    }
}

/// Compiled `floor`, `ceil`, `trunc` and `round` over millions of patterns give the
/// bits of `libm`, which are the interpreter's (`rounding_a_nan_gives_the_bits_libm_gives` and
/// `rounding_min_and_max_follow_f64_over_edge_values` of `colibri-core` pin that), in each lowering.
#[test]
fn rounding_in_line_is_libm_for_every_kind_of_bit_pattern() {
    let bits = all_bits(samples());
    for mode in MODES {
        let h = mass_harness(mode);
        for name in &MASS_ROOTS[..4] {
            let want = libm_of(name);
            let b = buf_of(&bits);
            run_unit(&h, name, &[Arg::Buf(b.clone())]);
            let got = bits_of(&b);
            let mut bad = Vec::new();
            for (&x, &g) in bits.iter().zip(&got) {
                let w = want(f64::from_bits(x)).to_bits();
                if g != w {
                    bad.push((x, g, w));
                }
            }
            assert!(
                bad.is_empty(),
                "{mode:?} {name}: {} of {} differ, the first: {:?}",
                bad.len(),
                bits.len(),
                bad.iter()
                    .take(4)
                    .map(|(x, g, w)| format!("{x:#018x} -> {g:#018x}, libm {w:#018x}"))
                    .collect::<Vec<_>>()
            );
        }
    }
}

/// The pairs for `min` and `max`: every pair of the structured values that matter, equal
/// values, zeros of both signs and NaNs of both kinds, and random pairs.
fn pair_bits(n: usize) -> (Vec<u64>, Vec<u64>) {
    let mut xs = Vec::new();
    let mut ys = Vec::new();
    let mut rng = Rng(0xfeed_f00d_dead_beef);
    let base: Vec<u64> = {
        let mut v: Vec<u64> = structured_bits().into_iter().step_by(1499).collect();
        for f in [
            0.0f64,
            -0.0,
            1.0,
            -1.0,
            0.5,
            -0.5,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            f64::MAX,
            f64::MIN_POSITIVE,
            5e-324,
            -5e-324,
        ] {
            v.push(f.to_bits());
        }
        v.push(0x7ff0_0000_0000_0001);
        v.push(0xfff8_0000_0000_0003);
        v
    };
    for &a in &base {
        for &b in &base {
            xs.push(a);
            ys.push(b);
        }
    }
    for i in 0..n {
        let a = rng.next();
        let b = match i % 4 {
            0 => a,
            1 => a ^ (1 << 63),
            2 => a.wrapping_add_signed((rng.next() % 5) as i64 - 2),
            _ => rng.next(),
        };
        xs.push(a);
        ys.push(b);
    }
    (xs, ys)
}

/// Compiled `min` and `max` over the pairs give the bits of the language's rule
/// (`colibri_core::num::fmin`, `fmax`), in each lowering.
#[test]
fn min_and_max_in_line_are_the_languages_rule_for_every_pair_of_patterns() {
    let (xs, ys) = pair_bits(samples());
    for mode in MODES {
        let h = mass_harness(mode);
        for (name, rule) in [
            ("m_min", colibri_core::num::fmin as fn(f64, f64) -> f64),
            ("m_max", colibri_core::num::fmax),
        ] {
            let (a, b) = (buf_of(&xs), buf_of(&ys));
            let o = buf_of(&vec![0; xs.len()]);
            run_unit(&h, name, &[Arg::Buf(a), Arg::Buf(b), Arg::Buf(o.clone())]);
            let got = bits_of(&o);
            let bad: Vec<_> = (0..xs.len())
                .filter(|&i| got[i] != rule(f64::from_bits(xs[i]), f64::from_bits(ys[i])).to_bits())
                .collect();
            assert!(
                bad.is_empty(),
                "{mode:?} {name}: {} of {} differ, the first: {:?}",
                bad.len(),
                xs.len(),
                bad.iter()
                    .take(4)
                    .map(|&i| (
                        format!("{:#018x}", xs[i]),
                        format!("{:#018x}", ys[i]),
                        format!("{:#018x}", got[i])
                    ))
                    .collect::<Vec<_>>()
            );
        }
    }
}

/// `min` and `max` with a constant operand (a nonzero one is a single compare and select; a zero
/// is not, and keeps the rule for the zeros), in either position and chained as a clip.
#[test]
fn min_and_max_with_a_constant_operand_are_the_languages_rule() {
    use colibri_core::num::{fmax, fmin};
    let bits = all_bits(samples());
    type Rule = fn(f64) -> f64;
    let cases: [(&str, Rule); 9] = [
        ("k_min", |x| fmin(x, 0.75)),
        ("k_max", |x| fmax(x, -0.75)),
        ("k_cmin", |x| fmin(0.75, x)),
        ("k_cmax", |x| fmax(-0.75, x)),
        ("k_min0", |x| fmin(x, 0.0)),
        ("k_max0", |x| fmax(x, 0.0)),
        ("k_min_n0", |x| fmin(x, -0.0)),
        ("k_max_n0", |x| fmax(x, -0.0)),
        ("k_clip", |x| fmax(fmin(x, 0.75), -0.75)),
    ];
    // The neighbours of the constants, and the zeros, in front of the patterns.
    let mut inputs: Vec<u64> = Vec::new();
    for c in [0.75f64, -0.75, 0.0, -0.0] {
        for d in -3i64..=3 {
            inputs.push(c.to_bits().wrapping_add_signed(d));
        }
    }
    inputs.extend(bits);
    for mode in MODES {
        let h = mass_harness(mode);
        for (name, rule) in cases {
            let (a, o) = (buf_of(&inputs), buf_of(&vec![0; inputs.len()]));
            run_unit(&h, name, &[Arg::Buf(a), Arg::Buf(o.clone())]);
            let got = bits_of(&o);
            let bad: Vec<_> = (0..inputs.len())
                .filter(|&i| got[i] != rule(f64::from_bits(inputs[i])).to_bits())
                .collect();
            assert!(
                bad.is_empty(),
                "{mode:?} {name}: {} of {} differ, the first: {:?}",
                bad.len(),
                inputs.len(),
                bad.iter()
                    .take(4)
                    .map(|&i| (format!("{:#018x}", inputs[i]), format!("{:#018x}", got[i])))
                    .collect::<Vec<_>>()
            );
        }
    }
}

const EDGE_SRC: &str = r#"
fn f_floor(x: float) -> float { return x.floor() }
fn f_ceil(x: float) -> float { return x.ceil() }
fn f_trunc(x: float) -> float { return x.trunc() }
fn f_round(x: float) -> float { return x.round() }
fn f_min(x: float, y: float) -> float { return x.min(y) }
fn f_max(x: float, y: float) -> float { return x.max(y) }
fn s_floor(x: f32) -> f32 { return x.floor() }
fn s_ceil(x: f32) -> f32 { return x.ceil() }
fn s_round(x: f32) -> f32 { return x.round() }
fn s_min(x: f32, y: f32) -> f32 { return x.min(y) }
fn s_max(x: f32, y: f32) -> f32 { return x.max(y) }
fn saw(x: float) -> float { return x - x.floor() }
fn clampy(x: float) -> float { return x.min(1.0).max(-1.0) }
"#;

const EDGE_ROOTS: [&str; 13] = [
    "f_floor", "f_ceil", "f_trunc", "f_round", "f_min", "f_max", "s_floor", "s_ceil", "s_round",
    "s_min", "s_max", "saw", "clampy",
];

/// The edge values, through the interpreter and the compiled code (`Harness::check` asserts the
/// two agree bit for bit), for every form of the language that is lowered here: the methods,
/// the `f32` ones, and the shapes that use them.
#[test]
fn every_rounding_form_is_the_interpreters_on_the_edge_values() {
    let bits: Vec<u64> = structured_bits().into_iter().step_by(41).collect();
    let pairs: Vec<u64> = structured_bits().into_iter().step_by(1499).collect();
    let singles: Vec<u32> = {
        let mut v = vec![
            0u32,
            0x8000_0000,
            1,
            0x007f_ffff,
            0x0080_0000,
            0x3f00_0000,
            0x3eff_ffff,
            0x3f00_0001,
            0x4b00_0000,
            0x4aff_ffff,
            0x7f80_0000,
            0xff80_0000,
            0x7fc0_0000,
            0x7f80_0001,
            0xffa0_0000,
            0x7fff_ffff,
        ];
        let mut rng = Rng(0x1234_5678_9abc_def1);
        v.extend((0..3000).map(|_| rng.next() as u32));
        for e in 0u32..256 {
            v.extend([
                e << 23,
                e << 23 | 1,
                e << 23 | 0x7f_ffff,
                e << 23 | 0x40_0000,
            ]);
        }
        v
    };
    for mode in MODES {
        let mut h = harness(mode, EDGE_SRC, &EDGE_ROOTS);
        for name in ["f_floor", "f_ceil", "f_trunc", "f_round", "saw", "clampy"] {
            for &b in &bits {
                h.check(name, &[Arg::Float(f64::from_bits(b))]);
            }
        }
        for name in ["f_min", "f_max"] {
            for &a in &pairs {
                for &b in &pairs {
                    h.check(
                        name,
                        &[Arg::Float(f64::from_bits(a)), Arg::Float(f64::from_bits(b))],
                    );
                }
            }
        }
        for name in ["s_floor", "s_ceil", "s_round"] {
            for &b in &singles {
                h.check(name, &[Arg::F32(f32::from_bits(b))]);
            }
        }
        for name in ["s_min", "s_max"] {
            for &a in singles.iter().step_by(23) {
                for &b in singles.iter().step_by(29) {
                    h.check(
                        name,
                        &[Arg::F32(f32::from_bits(a)), Arg::F32(f32::from_bits(b))],
                    );
                }
            }
        }
    }
}

const F32_SRC: &str = r#"
fn n_floor(b: SliceMut[f32]) { let mut i = 0
    while i < b.len() { b[i] = b[i].floor()
        i += 1 } }
fn n_ceil(b: SliceMut[f32]) { let mut i = 0
    while i < b.len() { b[i] = b[i].ceil()
        i += 1 } }
fn n_round(b: SliceMut[f32]) { let mut i = 0
    while i < b.len() { b[i] = b[i].round()
        i += 1 } }
"#;

/// The `f32` forms (widened, rounded as a `float`, narrowed, a NaN kept as `libm::floorf` and the
/// others keep it) over every `f32` pattern with a stride (`COLIBRI_ROUND_F32_STRIDE`, default
/// 2039: about two million patterns; the evidence of the row was stride 1, which is all 2^32 of
/// them), in chunks, and the neighbourhood of every integer up to 70,000, every power of two
/// and every half, and every exponent with its extreme mantissas.
#[test]
fn f32_rounding_in_line_is_libm_floorf_ceilf_roundf() {
    let stride: usize = std::env::var("COLIBRI_ROUND_F32_STRIDE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2039);
    let mut special: Vec<u32> = Vec::new();
    for k in (0u32..70_000).chain((0..24).map(|j| 1u32 << j)) {
        for frac in [0.0f32, 0.25, 0.5, 0.75] {
            let b = (k as f32 + frac).to_bits();
            for d in [-1i32, 0, 1] {
                special.push(b.wrapping_add_signed(d));
                special.push(b.wrapping_add_signed(d) ^ 0x8000_0000);
            }
        }
    }
    for e in 0u32..256 {
        for m in [0u32, 1, 0x40_0000, 0x7f_ffff, 0x3f_ffff] {
            special.push(e << 23 | m);
            special.push(e << 23 | m | 0x8000_0000);
        }
    }
    const CHUNK: usize = 1 << 22;
    // The patterns, a chunk at a time (all of them are 17 GB at stride 1).
    let for_chunks = |f: &mut dyn FnMut(&[u32])| {
        let mut cur: Vec<u32> = Vec::with_capacity(CHUNK);
        for b in (0..=u32::MAX)
            .step_by(stride)
            .chain(special.iter().copied())
        {
            cur.push(b);
            if cur.len() == CHUNK {
                f(&cur);
                cur.clear();
            }
        }
        f(&cur);
    };
    for mode in MODES {
        let h = harness(mode, F32_SRC, &["n_floor", "n_ceil", "n_round"]);
        for (name, want) in [
            ("n_floor", libm::floorf as fn(f32) -> f32),
            ("n_ceil", libm::ceilf),
            ("n_round", libm::roundf),
        ] {
            let mut checked = 0usize;
            for_chunks(&mut |bits| {
                let bytes: Vec<u8> = bits.iter().flat_map(|b| b.to_le_bytes()).collect();
                let b = BufObj::from_bytes(ElemKind::F32, &bytes).expect("a buffer");
                run_unit(&h, name, &[Arg::Buf(b.clone())]);
                let got = b.to_bytes();
                let bad: Vec<_> = bits
                    .iter()
                    .zip(got.as_chunks::<4>().0)
                    .map(|(x, g)| (*x, u32::from_le_bytes(*g)))
                    .filter(|(x, g)| want(f32::from_bits(*x)).to_bits() != *g)
                    .map(|(x, g)| (x, g, want(f32::from_bits(x)).to_bits()))
                    .collect();
                assert!(
                    bad.is_empty(),
                    "{mode:?} {name}: {} of {} differ, the first: {:?}",
                    bad.len(),
                    bits.len(),
                    &bad[..bad.len().min(4)]
                );
                checked += bits.len();
            });
            assert!(checked > 0);
        }
    }
}

/// The values the row names, spelled out: ties away from zero, the number just under a half,
/// a number in `(-0.5, 0)`, a signed zero, 2^52 and what is above it, infinities and NaNs.
#[test]
fn the_named_cases_have_their_bits() {
    let cases: [(f64, [f64; 4]); 12] = [
        // x, then floor, ceil, trunc, round
        (0.5, [0.0, 1.0, 0.0, 1.0]),
        (-0.5, [-1.0, -0.0, -0.0, -1.0]),
        (0.499_999_999_999_999_94, [0.0, 1.0, 0.0, 0.0]),
        (-0.499_999_999_999_999_94, [-1.0, -0.0, -0.0, -0.0]),
        (-0.3, [-1.0, -0.0, -0.0, -0.0]),
        (2.5, [2.0, 3.0, 2.0, 3.0]),
        (-2.5, [-3.0, -2.0, -2.0, -3.0]),
        (-0.0, [-0.0, -0.0, -0.0, -0.0]),
        (4503599627370496.0, [4503599627370496.0; 4]),
        (
            4503599627370495.5,
            [
                4503599627370495.0,
                4503599627370496.0,
                4503599627370495.0,
                4503599627370496.0,
            ],
        ),
        (
            -4503599627370495.5,
            [
                -4503599627370496.0,
                -4503599627370495.0,
                -4503599627370495.0,
                -4503599627370496.0,
            ],
        ),
        (1e300, [1e300; 4]),
    ];
    for mode in MODES {
        let mut h = harness(mode, EDGE_SRC, &EDGE_ROOTS);
        for (x, want) in cases {
            for (name, w) in ["f_floor", "f_ceil", "f_trunc", "f_round"].iter().zip(want) {
                let out = h.check(name, &[Arg::Float(x)]);
                assert_eq!(out, Outcome::Float(w.to_bits()), "{mode:?} {name}({x:e})");
            }
        }
        for x in [f64::INFINITY, f64::NEG_INFINITY] {
            for name in ["f_floor", "f_ceil", "f_trunc", "f_round"] {
                assert_eq!(
                    h.check(name, &[Arg::Float(x)]),
                    Outcome::Float(x.to_bits()),
                    "{mode:?} {name}({x})"
                );
            }
        }
        // `min` and `max`: the zero of the rule, and a NaN operand is ignored, its bits kept
        // on the other side.
        let (z, nz) = (0.0f64, -0.0f64);
        let two =
            |h: &mut Harness, f: &str, a: f64, b: f64| h.check(f, &[Arg::Float(a), Arg::Float(b)]);
        for (a, b) in [(z, nz), (nz, z), (nz, nz)] {
            assert_eq!(
                two(&mut h, "f_min", a, b),
                Outcome::Float(nz.to_bits()),
                "{mode:?}"
            );
        }
        assert_eq!(
            two(&mut h, "f_min", z, z),
            Outcome::Float(z.to_bits()),
            "{mode:?}"
        );
        for (a, b) in [(z, nz), (nz, z), (z, z)] {
            assert_eq!(
                two(&mut h, "f_max", a, b),
                Outcome::Float(z.to_bits()),
                "{mode:?}"
            );
        }
        assert_eq!(
            two(&mut h, "f_max", nz, nz),
            Outcome::Float(nz.to_bits()),
            "{mode:?}"
        );
        let qnan = f64::from_bits(0x7ff8_0000_0000_0007);
        let snan = f64::from_bits(0xfff4_0000_0000_0001);
        for f in ["f_min", "f_max"] {
            assert_eq!(
                two(&mut h, f, qnan, 1.5),
                Outcome::Float(1.5f64.to_bits()),
                "{mode:?}"
            );
            assert_eq!(
                two(&mut h, f, -2.0, snan),
                Outcome::Float((-2.0f64).to_bits()),
                "{mode:?}"
            );
            // Both NaN: the second, bits and all.
            assert_eq!(
                two(&mut h, f, qnan, snan),
                Outcome::Float(snan.to_bits()),
                "{mode:?}"
            );
        }
        // A signaling NaN comes back as it is from floor, ceil and trunc and quiet from round.
        let snan = f64::from_bits(0xfff4_0000_0000_0001);
        for name in ["f_floor", "f_ceil", "f_trunc"] {
            assert_eq!(
                h.check(name, &[Arg::Float(snan)]),
                Outcome::Float(snan.to_bits()),
                "{mode:?} {name}"
            );
        }
        assert_eq!(
            h.check("f_round", &[Arg::Float(snan)]),
            Outcome::Float(snan.to_bits() | 0x0008_0000_0000_0000),
            "{mode:?}"
        );
    }
}

/// Where the code is in line it calls nothing: a root that only rounds, takes a `min`, or does
/// both has no run-time function below its frame in the stack bound. Where the table is the
/// lowering (the forced one) it has. `sin` is a call in every lowering.
#[test]
fn inline_forms_make_no_table_call_and_the_stack_bound_knows() {
    let src = r#"
fn r_floor(x: float) -> float { return x.floor() }
fn r_ceil(x: float) -> float { return x.ceil() }
fn r_round(x: float) -> float { return x.round() }
fn r_trunc(x: float) -> float { return x.trunc() }
fn r_min(x: float, y: float) -> float { return x.min(y) }
fn r_max(x: float, y: float) -> float { return x.max(y) }
fn r_f32(x: f32) -> f32 { return x.floor().ceil().round() }
fn r_sin(x: float) -> float { return x.sin() }
fn r_calls_floor(x: float) -> float { return r_floor(x) + 1.0 }
"#;
    let roots = [
        "r_floor",
        "r_ceil",
        "r_round",
        "r_trunc",
        "r_min",
        "r_max",
        "r_f32",
        "r_sin",
        "r_calls_floor",
    ];
    let bound = |h: &Harness, name: &str| {
        let id = h.fn_id(name);
        h.compiled
            .stack
            .roots
            .iter()
            .find(|(r, _)| *r == id)
            .expect("a root")
            .1
    };
    for mode in MODES {
        let h = harness(mode, src, &roots);
        for name in roots {
            let calls = name == "r_sin" || mode == RoundMode::Table;
            assert_eq!(
                bound(&h, name) >= RUNTIME_STACK,
                calls,
                "{mode:?} {name}: bound {}",
                bound(&h, name)
            );
        }
    }
}

/// Runs `f` in the floating point environment the plugin layer sets around `process` (design
/// 3.6): `FTZ` and `DAZ` on x86-64 (MXCSR), `FZ` on aarch64 (FPCR); the previous one is put
/// back before the result is returned (the caller asserts outside it).
#[allow(unsafe_code)]
fn with_flush_to_zero<R>(f: impl FnOnce() -> R) -> R {
    #[cfg(target_arch = "x86_64")]
    {
        let mut old = 0u32;
        // SAFETY: `stmxcsr` and `ldmxcsr` read and write the 4 bytes given; the bits set are
        // FTZ (15) and DAZ (6), which change no exception mask.
        unsafe {
            std::arch::asm!("stmxcsr [{p}]", p = in(reg) &raw mut old, options(nostack));
            let new = old | 0x8040;
            std::arch::asm!("ldmxcsr [{p}]", p = in(reg) &raw const new, options(nostack));
        }
        let r = f();
        // SAFETY: as above, the saved value.
        unsafe { std::arch::asm!("ldmxcsr [{p}]", p = in(reg) &raw const old, options(nostack)) };
        r
    }
    #[cfg(target_arch = "aarch64")]
    {
        let old: u64;
        // SAFETY: FPCR is the thread's own register; bit 24 is FZ, which traps nothing.
        unsafe {
            std::arch::asm!("mrs {o}, fpcr", o = out(reg) old, options(nostack));
            std::arch::asm!("msr fpcr, {n}", n = in(reg) old | 1 << 24, options(nostack));
        }
        let r = f();
        // SAFETY: as above, the saved value.
        unsafe { std::arch::asm!("msr fpcr, {o}", o = in(reg) old, options(nostack)) };
        r
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    f()
}

/// Whether the environment of [`with_flush_to_zero`] is really in effect (a subnormal added to
/// zero is zero), so that the test below cannot pass on a target where it is not. The addition
/// is a call the optimizer cannot see into, so that it is not moved out of the environment (an
/// optimizer assumes the default one and may move float operations across the `asm`).
#[test]
fn the_flush_to_zero_environment_of_the_tests_flushes() {
    fn add(a: f64, b: f64) -> f64 {
        a + b
    }
    let add = std::hint::black_box(add as fn(f64, f64) -> f64);
    let tiny = f64::from_bits(1);
    assert_eq!(with_flush_to_zero(|| add(tiny, 0.0)).to_bits(), 0);
    assert_eq!(add(tiny, 0.0).to_bits(), 1);
}

/// `x` with a subnormal flushed to the zero of its sign, as `DAZ` and `FZ` read an operand.
fn flushed(x: u64) -> u64 {
    if x & 0x7ff0_0000_0000_0000 == 0 {
        x & 1 << 63
    } else {
        x
    }
}

const TINY_SRC: &str = r#"
fn k_tiny_min(a: Buffer[float], o: Buffer[float]) { let mut i = 0
    while i < a.len() { o[i] = a[i].min(4.9e-324)
        i += 1 } }
fn k_tiny_max(a: Buffer[float], o: Buffer[float]) { let mut i = 0
    while i < a.len() { o[i] = a[i].max(-4.9e-324)
        i += 1 } }
"#;

/// Under the environment of `process` (FTZ/DAZ, FZ: design 3.6) the rounding functions are
/// still the `libm` crate's, a subnormal included (`floor(-tiny)` is `-1.0`, `ceil(tiny)` is
/// `1.0`, as in the interpreter and the table's wrappers, which work on the bits), in `float`
/// and in `f32` (whose widening reads a subnormal as zero there). `min` and `max` compare as
/// every float operation does there, a subnormal as a zero, and give one of the operands (or
/// that zero): never bits of both.
///
/// The in-line forms only. `RoundMode::Table` calls Rust code, which its optimizer compiles for
/// the default environment: in a release build `libm::floor` tests a negative number for zero
/// with a float compare (`cmpeqsd`, `fcmp`), so there `floor(-tiny)` is `-tiny`, in a debug
/// build `-1.0`. What the wrappers give in this environment is not defined.
#[test]
fn rounding_and_min_max_under_flush_to_zero_keep_the_rule() {
    let mut bits = structured_bits();
    for m in [1u64, 2, 3, 5, 0x0008_0000_0000_0000, 0x000f_ffff_ffff_ffff] {
        bits.extend([m, m | 1 << 63]);
    }
    let singles: Vec<u32> = {
        let mut v = Vec::new();
        for m in [
            1u32,
            2,
            3,
            0x40_0000,
            0x7f_ffff,
            0x80_0000,
            0x3f00_0000,
            0x3fc0_0000,
        ] {
            v.extend([m, m | 0x8000_0000]);
        }
        v.extend([0, 0x8000_0000, 0x7f80_0001, 0xffc0_0001]);
        v
    };
    let pairs: Vec<u64> = {
        let mut v: Vec<u64> = [
            0u64,
            1,
            2,
            3,
            5,
            0x000f_ffff_ffff_ffff,
            0x0010_0000_0000_0000,
        ]
        .into_iter()
        .flat_map(|b| [b, b | 1 << 63])
        .collect();
        v.extend([
            0.75f64.to_bits(),
            (-0.75f64).to_bits(),
            1.0f64.to_bits(),
            0x7ff4_0000_0000_0001,
        ]);
        v
    };
    let (xs, ys): (Vec<u64>, Vec<u64>) = pairs
        .iter()
        .flat_map(|&a| pairs.iter().map(move |&b| (a, b)))
        .unzip();
    for mode in [RoundMode::Auto, RoundMode::Bits] {
        let h = mass_harness(mode);
        for name in &MASS_ROOTS[..4] {
            let want = libm_of(name);
            let b = buf_of(&bits);
            let call = h.prepare(name, &[Arg::Buf(b.clone())]);
            let mut io = h.new_io();
            let out = with_flush_to_zero(|| h.run_prepared(&call, &mut io));
            assert!(matches!(out, Outcome::Unit), "{name}: {out:?}");
            let bad: Vec<_> = bits
                .iter()
                .zip(bits_of(&b))
                .filter(|&(&x, g)| want(f64::from_bits(x)).to_bits() != g)
                .map(|(x, g)| format!("{x:#018x} -> {g:#018x}"))
                .collect();
            assert!(bad.is_empty(), "{mode:?} {name} under FZ: {bad:?}");
        }
        for (name, rule) in [
            ("m_min", colibri_core::num::fmin as fn(f64, f64) -> f64),
            ("m_max", colibri_core::num::fmax),
        ] {
            let (a, b) = (buf_of(&xs), buf_of(&ys));
            let o = buf_of(&vec![0; xs.len()]);
            // The arguments live until the call is made (`prepare` takes the buffers' addresses).
            let args = [Arg::Buf(a), Arg::Buf(b), Arg::Buf(o.clone())];
            let call = h.prepare(name, &args);
            let mut io = h.new_io();
            let out = with_flush_to_zero(|| h.run_prepared(&call, &mut io));
            assert!(matches!(out, Outcome::Unit), "{name}: {out:?}");
            let got = bits_of(&o);
            let bad: Vec<_> = (0..xs.len())
                .filter(|&i| {
                    let (x, y, g) = (xs[i], ys[i], got[i]);
                    let want = rule(f64::from_bits(flushed(x)), f64::from_bits(flushed(y)));
                    ![x, y, flushed(x), flushed(y)].contains(&g) || flushed(g) != want.to_bits()
                })
                .map(|i| format!("{:#018x} {:#018x} -> {:#018x}", xs[i], ys[i], got[i]))
                .collect();
            assert!(bad.is_empty(), "{mode:?} {name} under FZ: {bad:?}");
        }
        for (name, rule) in [
            (
                "k_min",
                (|x| colibri_core::num::fmin(x, 0.75)) as fn(f64) -> f64,
            ),
            ("k_max", |x| colibri_core::num::fmax(x, -0.75)),
            ("k_clip", |x| {
                colibri_core::num::fmax(colibri_core::num::fmin(x, 0.75), -0.75)
            }),
        ] {
            let (a, o) = (buf_of(&pairs), buf_of(&vec![0; pairs.len()]));
            let args = [Arg::Buf(a), Arg::Buf(o.clone())];
            let call = h.prepare(name, &args);
            let mut io = h.new_io();
            let out = with_flush_to_zero(|| h.run_prepared(&call, &mut io));
            assert!(matches!(out, Outcome::Unit), "{name}: {out:?}");
            let got = bits_of(&o);
            let bad: Vec<_> = (0..pairs.len())
                .filter(|&i| {
                    let (x, g) = (pairs[i], got[i]);
                    let want = rule(f64::from_bits(flushed(x)));
                    flushed(g) != want.to_bits()
                })
                .map(|i| format!("{:#018x} -> {:#018x}", pairs[i], got[i]))
                .collect();
            assert!(bad.is_empty(), "{mode:?} {name} under FZ: {bad:?}");
        }
        // A subnormal constant is a zero to the compare: not the one-select form.
        let ht = harness(mode, TINY_SRC, &["k_tiny_min", "k_tiny_max"]);
        let tiny = f64::from_bits(1);
        for (name, rule) in [
            (
                "k_tiny_min",
                (|x| colibri_core::num::fmin(x, 0.0)) as fn(f64) -> f64,
            ),
            ("k_tiny_max", |x| colibri_core::num::fmax(x, -0.0)),
        ] {
            let (a, o) = (buf_of(&pairs), buf_of(&vec![0; pairs.len()]));
            let args = [Arg::Buf(a), Arg::Buf(o.clone())];
            let call = ht.prepare(name, &args);
            let mut io = ht.new_io();
            let out = with_flush_to_zero(|| ht.run_prepared(&call, &mut io));
            assert!(matches!(out, Outcome::Unit), "{name}: {out:?}");
            let got = bits_of(&o);
            let bad: Vec<_> = (0..pairs.len())
                .filter(|&i| {
                    let (x, g) = (pairs[i], got[i]);
                    let c = if name == "k_tiny_min" { tiny } else { -tiny };
                    let want = rule(f64::from_bits(flushed(x)));
                    ![x, flushed(x), c.to_bits(), flushed(c.to_bits())].contains(&g)
                        || flushed(g) != want.to_bits()
                })
                .map(|i| format!("{:#018x} -> {:#018x}", pairs[i], got[i]))
                .collect();
            assert!(bad.is_empty(), "{mode:?} {name} under FZ: {bad:?}");
        }
        // The same for `f32` (the pair form on 32 bits).
        let he = harness(mode, EDGE_SRC, &EDGE_ROOTS);
        let flushed32 = |x: u32| {
            if x & 0x7f80_0000 == 0 {
                x & 0x8000_0000
            } else {
                x
            }
        };
        let small: Vec<u32> = [0u32, 1, 2, 3, 0x7f_ffff, 0x80_0000, 0x3f00_0000]
            .into_iter()
            .flat_map(|b| [b, b | 0x8000_0000])
            .chain([0x7fc0_0001, 0xffa0_0001])
            .collect();
        for name in ["s_min", "s_max"] {
            for &x in &small {
                for &y in &small {
                    let args = [Arg::F32(f32::from_bits(x)), Arg::F32(f32::from_bits(y))];
                    let call = he.prepare(name, &args);
                    let mut io = he.new_io();
                    let out = with_flush_to_zero(|| he.run_prepared(&call, &mut io));
                    let Outcome::F32(g) = out else {
                        panic!("{name}: {out:?}")
                    };
                    // The language's rule (`colibri_core::num`'s `fmin32`, `fmax32`) on the
                    // operands as the environment reads them.
                    let (fx, fy) = (f32::from_bits(flushed32(x)), f32::from_bits(flushed32(y)));
                    let min = name == "s_min";
                    let x_wins = if fx.is_nan() {
                        false
                    } else if fy.is_nan() || fx != fy {
                        fy.is_nan() || (fx < fy) == min
                    } else {
                        fx.is_sign_negative() == min
                    };
                    let want = flushed32(if x_wins { x } else { y });
                    assert!(
                        [x, y, flushed32(x), flushed32(y)].contains(&g) && flushed32(g) == want,
                        "{mode:?} {name}({x:#010x}, {y:#010x}) under FZ: {g:#010x}"
                    );
                }
            }
        }
        let hs = harness(mode, F32_SRC, &["n_floor", "n_ceil", "n_round"]);
        for (name, want) in [
            ("n_floor", libm::floorf as fn(f32) -> f32),
            ("n_ceil", libm::ceilf),
            ("n_round", libm::roundf),
        ] {
            let bytes: Vec<u8> = singles.iter().flat_map(|b| b.to_le_bytes()).collect();
            let b = BufObj::from_bytes(ElemKind::F32, &bytes).expect("a buffer");
            let call = hs.prepare(name, &[Arg::Buf(b.clone())]);
            let mut io = hs.new_io();
            let out = with_flush_to_zero(|| hs.run_prepared(&call, &mut io));
            assert!(matches!(out, Outcome::Unit), "{name}: {out:?}");
            let bad: Vec<_> = singles
                .iter()
                .zip(b.to_bytes().as_chunks::<4>().0)
                .map(|(x, g)| (*x, u32::from_le_bytes(*g)))
                .filter(|&(x, g)| want(f32::from_bits(x)).to_bits() != g)
                .map(|(x, g)| format!("{x:#010x} -> {g:#010x}"))
                .collect();
            assert!(bad.is_empty(), "{mode:?} {name} under FZ: {bad:?}");
        }
    }
}
