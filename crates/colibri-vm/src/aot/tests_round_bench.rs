//! Row 20, the benchmark: `floor`, `round` and `min`/`max` per sample, as a call of the table's
//! wrapper (the lowering of rows 19 and before, `RoundMode::Table`) and in line (the default),
//! against a Rust loop of the same arithmetic.
//!
//! The harness this runs in has a placement noise of up to about 15 % on loops this size (the
//! function sits at a different offset in each JIT module and the loop alignment decides the
//! speed; see `tests_bench`), so each compiled function is timed where the module put it and
//! also copied (its code has no relocation) to four offsets of a fresh page, 0, 16, 32 and
//! 48 modulo 64, and the table reports the best and the median of the five placements.
//!
//! ```sh
//! cargo test --release -p colibri-vm --features aot --lib bench_rounding -- --ignored --nocapture
//! ```

use std::time::Instant;

use super::Options;
use super::harness::view_words;
use super::lower::RoundMode;
use super::tests::{Arg, Harness, Setup};
use super::tests_bench::CALLS_SRC;
use super::tests_buf::bf64_plain;

/// More shapes than `CALLS_SRC` has: a clip (`min` and `max`) and a quantizer (`round`).
const EXTRA: &str = r#"
fn osc_clip(o: Sine, buf: Buffer[float]) {
    for i in 0..buf.len() {
        buf[i] = (buf[i] * o.gain * 3.0).min(o.inc * 10.0).max(-0.5)
    }
}
fn osc_clipk(o: Sine, buf: Buffer[float]) {
    let mut i = 0
    while i < buf.len() {
        buf[i] = (buf[i] * 3.0).min(0.75).max(-0.75)
        i += 1
    }
}
fn osc_quant(o: Sine, buf: Buffer[float]) {
    for i in 0..buf.len() {
        buf[i] = (buf[i] * 8.0 * o.gain).round() * 0.25
    }
}
"#;

const NAMES: [&str; 7] = [
    "osc_reload",
    "osc_sin",
    "osc_saw",
    "osc_cnt",
    "osc_clip",
    "osc_clipk",
    "osc_quant",
];

const N: usize = 48_000;

struct Osc {
    phase: f64,
    inc: f64,
    gain: f64,
}

#[inline(never)]
fn rust_saw(o: &mut Osc, buf: &mut [f64]) {
    for x in buf {
        o.phase += o.inc;
        o.phase -= colibri_rt_abi::rt::rt_floor(o.phase);
        *x = *x * 0.5 + o.gain * (o.phase * 2.0 - 1.0);
    }
}

#[inline(never)]
fn rust_sin(o: &mut Osc, buf: &mut [f64]) {
    for x in buf {
        *x = *x * 0.5 + o.gain * colibri_rt_abi::rt::rt_sin(o.phase);
        o.phase += o.inc;
        if o.phase >= std::f64::consts::TAU {
            o.phase -= std::f64::consts::TAU;
        }
    }
}

/// The language's rule for `min` and `max`, written to be inlined here.
#[inline(always)]
fn fmin(x: f64, y: f64) -> f64 {
    if x.is_nan() {
        y
    } else if y.is_nan() || x < y {
        x
    } else if y < x {
        y
    } else if x.is_sign_negative() {
        x
    } else {
        y
    }
}

#[inline(always)]
fn fmax(x: f64, y: f64) -> f64 {
    if x.is_nan() {
        y
    } else if y.is_nan() || x > y {
        x
    } else if y > x {
        y
    } else if x.is_sign_positive() {
        x
    } else {
        y
    }
}

#[inline(never)]
fn rust_clip(o: &mut Osc, buf: &mut [f64]) {
    for x in buf {
        *x = fmax(fmin(*x * o.gain * 3.0, o.inc * 10.0), -0.5);
    }
}

#[inline(never)]
fn rust_clipk(_o: &mut Osc, buf: &mut [f64]) {
    for x in buf {
        *x = fmax(fmin(*x * 3.0, 0.75), -0.75);
    }
}

#[inline(never)]
fn rust_quant(o: &mut Osc, buf: &mut [f64]) {
    for x in buf {
        *x = colibri_rt_abi::rt::rt_round(*x * 8.0 * o.gain) * 0.25;
    }
}

fn input() -> Vec<f64> {
    (0..N)
        .map(|i| ((i * 7919) % 2001) as f64 * 0.001 - 1.0)
        .collect()
}

fn build(mode: RoundMode) -> Harness {
    let setup = Setup {
        options: Options {
            round: mode,
            ..Options::default()
        },
        ..Setup::default()
    };
    Harness::build(&setup, &format!("{CALLS_SRC}{EXTRA}"), &NAMES).expect("the build")
}

/// Median ns per sample of `run`, `reload` (not timed) before each call.
fn timed(mut reload: impl FnMut(), mut run: impl FnMut()) -> f64 {
    let (runs, reps) = (15, 40);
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
}

/// The ns per sample of `shape` in `h`: where the module put it, then at four offsets of a page.
fn placements(h: &mut Harness, shape: &str) -> Vec<f64> {
    let data = input();
    let o = h.make("mk_sine");
    let work = bf64_plain(N);
    let src = bf64_plain(N);
    for (i, x) in data.iter().enumerate() {
        let v = colibri_core::value::Value::Float(*x);
        src.set(i as i64, &v).unwrap();
    }
    let h: &Harness = h;
    let reload_args = [Arg::Buf(work.clone()), Arg::Buf(src), Arg::Ref(o.clone())];
    let colibri_core::value::Value::Obj(obj) = &o else {
        panic!("an object")
    };
    let obj = std::rc::Rc::as_ptr(obj) as usize as u64;
    let [a, b, c] = view_words(&work);
    let mut io = h.new_io();
    let mut run_at = |code: *const u8| {
        timed(
            || {
                h.run_compiled("osc_reload", &reload_args);
            },
            || {
                // SAFETY: `code` is the finished code of `shape`, `fn(io, Sine, Buffer[float])`:
                // the block, the object and the three words of the buffer, all alive here.
                unsafe {
                    std::mem::transmute::<
                        *const u8,
                        extern "C" fn(*mut colibri_rt_abi::IoBlock, u64, u64, u64, u64),
                    >(code)(&mut io, obj, a, b, c);
                }
            },
        )
    };
    // Only Linux adds the copies (an unused `mut` elsewhere: CI's clippy on macOS and Windows).
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut out = vec![run_at(h.code_of(shape))];
    #[cfg(target_os = "linux")]
    {
        let id = h.fn_id(shape);
        let size = h
            .compiled
            .code
            .iter()
            .find(|c| c.fn_id == id)
            .expect("compiled")
            .size as usize;
        let from = h.code_of(shape);
        for offset in [0usize, 16, 32, 48] {
            // SAFETY: a fresh anonymous mapping of 8 KiB that nothing else uses, read, write
            // and execute; `size` bytes of finished code, which has no relocation (a function
            // of this shape only reads its own constants and calls through the table),
            // are copied to `offset` bytes into its second page and run from there.
            let at = unsafe {
                let p = libc::mmap(
                    std::ptr::null_mut(),
                    8192,
                    libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                );
                assert_ne!(p, libc::MAP_FAILED);
                let at = p.cast::<u8>().add(4096 + offset);
                std::ptr::copy_nonoverlapping(from, at, size);
                at
            };
            out.push(run_at(at));
        }
    }
    out
}

#[test]
#[ignore = "a benchmark: cargo test --release ... bench_rounding -- --ignored --nocapture"]
fn bench_rounding() {
    let modes = [("table", RoundMode::Table), ("inline", RoundMode::Auto)];
    let mut builds: Vec<Harness> = modes.iter().map(|(_, m)| build(*m)).collect();
    let data = input();
    let state = std::cell::RefCell::new((
        Osc {
            phase: 0.0,
            inc: 0.05,
            gain: 0.5,
        },
        data.clone(),
    ));
    eprintln!(
        "ns per sample over {N} samples (median of 15 runs of 40 calls); best of the 5 placements (median of them in brackets)"
    );
    eprint!("{:<32}", "shape");
    for (n, _) in modes {
        eprint!(" {n:>16}");
    }
    eprintln!(" {:>8} | x of Rust, best", "rust");
    for (name, shape) in [
        ("(g) sawtooth, floor", "osc_saw"),
        ("(f) oscillator, sin", "osc_sin"),
        ("(i) clip, min and max", "osc_clip"),
        ("(k) clip to constants", "osc_clipk"),
        ("(j) quantizer, round", "osc_quant"),
    ] {
        let rust = timed(
            || {
                let (o, work) = &mut *state.borrow_mut();
                work.copy_from_slice(&data);
                o.phase = 0.0;
            },
            || {
                let (o, work) = &mut *state.borrow_mut();
                match shape {
                    "osc_saw" => rust_saw(std::hint::black_box(o), work),
                    "osc_sin" => rust_sin(std::hint::black_box(o), work),
                    "osc_clip" => rust_clip(std::hint::black_box(o), work),
                    "osc_clipk" => rust_clipk(std::hint::black_box(o), work),
                    _ => rust_quant(std::hint::black_box(o), work),
                }
            },
        );
        let mut best = Vec::new();
        eprint!("{name:<32}");
        for h in &mut builds {
            let mut v = placements(h, shape);
            let min = v.iter().copied().fold(f64::MAX, f64::min);
            v.sort_by(f64::total_cmp);
            eprint!(" {min:>8.3} ({:>5.2})", v[v.len() / 2]);
            best.push(min);
        }
        eprint!(" {rust:>8.3} |");
        for b in best {
            eprint!(" {:>5.2}x", b / rust);
        }
        eprintln!();
    }
}
