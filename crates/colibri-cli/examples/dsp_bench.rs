//! DSP microbenchmarks: a biquad filter over 48,000 f64 samples in the shapes of the real-time
//! design's section 7.3, in the interpreter and as native code (`Always`), against a Rust
//! reference kernel. The Colibri side is `benchmarks/dsp/shapes.colibri`.
//!
//! ```text
//! cargo run --release --example dsp_bench -p colibri-lang -- [--runs N]
//! ```
//!
//! Each shape is loaded in a fresh `Vm`, called three times to warm up (the native tier compiles
//! on the first), then called `--runs` times (default 15), each after an untimed `reset()` so that
//! every call filters the same input from the same state. The table gives the median of the runs
//! in ns per sample and the ratio to the Rust kernel's median; the raw times of every run follow.
//! Wall times on a shared machine are noisy: compare ratios, and run it again when the machine
//! is quiet.

use std::hint::black_box;
use std::time::{Duration, Instant};

use colibri_runtime::{NATIVE_AVAILABLE, NativeMode, Vm};

const SAMPLES: usize = 48_000;
const SHAPES: [(&str, &str); 4] = [
    ("bq_locals", "(a) state in locals, List in place"),
    ("bq_fields", "(b) class fields in the loop"),
    ("bq_tick", "(c) per-sample method call"),
    (
        "bq_chain",
        "(d) call chain process -> render -> next + tick",
    ),
];

fn input() -> Vec<f64> {
    (0..SAMPLES).map(|i| 0.001 * ((i % 100) as f64)).collect()
}

/// The reference kernel: the same biquad, state in locals, in place. The coefficients come in
/// through `black_box`, as the Colibri shapes read them from an object: rustc cannot fold them
/// into the arithmetic.
fn rust_biquad(f: &Biquad, buf: &mut [f64]) -> f64 {
    let (b0, b1, b2, a1, a2) = (f.b0, f.b1, f.b2, f.a1, f.a2);
    let (mut z1, mut z2) = (f.z1, f.z2);
    for x in buf.iter_mut() {
        let xi = *x;
        let y = b0 * xi + z1;
        z1 = b1 * xi - a1 * y + z2;
        z2 = b2 * xi - a2 * y;
        *x = y;
    }
    z1 + z2
}

struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}
impl Biquad {
    fn tick(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}
struct Osc {
    phase: f64,
    inc: f64,
}
impl Osc {
    fn next(&mut self) -> f64 {
        self.phase += self.inc;
        if self.phase >= 1.0 {
            self.phase -= 1.0;
        }
        self.phase * 2.0 - 1.0
    }
}
struct Voice {
    osc: Osc,
    f: Biquad,
    gain: f64,
}
impl Voice {
    fn render(&mut self, x: f64) -> f64 {
        let s = self.osc.next();
        self.f.tick(x + s) * self.gain
    }
}

/// The reference for the chain shape: the same arithmetic on the same structs (rustc inlines it).
fn rust_chain(v: &mut Voice, buf: &mut [f64]) -> f64 {
    for x in buf.iter_mut() {
        *x = v.render(*x);
    }
    v.f.z1
}

fn bq() -> Biquad {
    Biquad {
        b0: 0.2,
        b1: 0.4,
        b2: 0.2,
        a1: -0.5,
        a2: 0.1,
        z1: 0.0,
        z2: 0.0,
    }
}

fn voice() -> Voice {
    Voice {
        osc: Osc {
            phase: 0.0,
            inc: 0.01,
        },
        f: bq(),
        gain: 0.5,
    }
}

fn median(v: &mut [Duration]) -> Duration {
    v.sort();
    v[v.len() / 2]
}

fn ns_per_sample(d: Duration) -> f64 {
    d.as_secs_f64() * 1e9 / SAMPLES as f64
}

struct Series {
    median: Duration,
    runs: Vec<Duration>,
}

fn series(mut runs: Vec<Duration>) -> Series {
    let all = runs.clone();
    Series {
        median: median(&mut runs),
        runs: all,
    }
}

fn rust_series(n: usize, f: &mut dyn FnMut() -> Duration) -> Series {
    f(); // warm-up
    series((0..n).map(|_| f()).collect())
}

/// How native code took part in the timed calls of a shape: entries into native code and exits
/// back to the interpreter, per call.
struct NativeUse {
    entries: f64,
    exits: f64,
}

/// The calls of one shape in one mode: the times, and the native entries and exits of the timed
/// calls (an entry per call is the shape's loop running natively; one per sample is a compiled
/// callee entered from an interpreted loop; none is the interpreter).
fn colibri_series(shape: &str, mode: NativeMode, n: usize) -> (Series, NativeUse) {
    let src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../benchmarks/dsp/shapes.colibri"),
    )
    .expect("benchmarks/dsp/shapes.colibri");
    let mut vm = Vm::builder().native(mode).build();
    vm.load_source("shapes.colibri", &src)
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
    vm.run_main()
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
    let reset = vm.get_fn::<(), ()>("reset").expect("reset");
    let f = vm.get_fn::<(), ()>(shape).expect("shape");
    for _ in 0..3 {
        reset.call(&mut vm, ()).expect("reset");
        f.call(&mut vm, ()).expect("warm-up");
    }
    let mut runs = Vec::new();
    let (mut entries, mut exits) = (0, 0);
    for _ in 0..n {
        reset.call(&mut vm, ()).expect("reset");
        let before = vm.native_stats();
        let t0 = Instant::now();
        f.call(&mut vm, ()).expect("call");
        runs.push(t0.elapsed());
        let after = vm.native_stats();
        entries += after.entries - before.entries;
        exits += after.exits - before.exits;
    }
    let native = NativeUse {
        entries: entries as f64 / n as f64,
        exits: exits as f64 / n as f64,
    };
    (series(runs), native)
}

fn main() {
    let mut runs = 15;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--runs" => runs = args.next().and_then(|v| v.parse().ok()).expect("--runs N"),
            other => panic!("unknown argument {other}"),
        }
    }

    // The Rust references.
    let mut buf = input();
    let rust_bq = rust_series(runs, &mut || {
        buf.copy_from_slice(&input());
        let t0 = Instant::now();
        black_box(rust_biquad(black_box(&bq()), black_box(&mut buf)));
        t0.elapsed()
    });
    let mut v = voice();
    let rust_ch = rust_series(runs, &mut || {
        buf.copy_from_slice(&input());
        v = voice();
        let t0 = Instant::now();
        black_box(rust_chain(black_box(&mut v), black_box(&mut buf)));
        t0.elapsed()
    });
    println!(
        "rust biquad kernel : {:7.2} ns/sample (median of {runs})",
        ns_per_sample(rust_bq.median)
    );
    println!(
        "rust chain kernel  : {:7.2} ns/sample (median of {runs})\n",
        ns_per_sample(rust_ch.median)
    );

    println!(
        "{:<50} {:>12} {:>9} {:>12} {:>9}  native entries/exits per call",
        "shape", "interp ns/s", "x Rust", "Always ns/s", "x Rust"
    );
    let mut raw = Vec::new();
    for (name, what) in SHAPES {
        let reference = if name == "bq_chain" {
            &rust_ch
        } else {
            &rust_bq
        };
        let (off, _) = colibri_series(name, NativeMode::Off, runs);
        let cell = |s: &Series| {
            (
                ns_per_sample(s.median),
                s.median.as_secs_f64() / reference.median.as_secs_f64(),
            )
        };
        let (a, ar) = cell(&off);
        if NATIVE_AVAILABLE {
            let (on, native) = colibri_series(name, NativeMode::Always, runs);
            let (b, br) = cell(&on);
            println!(
                "{what:<50} {a:12.1} {ar:8.1}x {b:12.1} {br:8.1}x  {:.0}/{:.0}",
                native.entries, native.exits
            );
            raw.push((name, "Always", on));
        } else {
            println!(
                "{what:<50} {a:12.1} {ar:8.1}x {:>12} {:>9}  no native tier",
                "-", "-"
            );
        }
        raw.push((name, "Off", off));
    }

    println!("\nraw times of every timed call, ns per sample:");
    let line = |label: String, s: &Series| {
        let times: Vec<String> = s
            .runs
            .iter()
            .map(|d| format!("{:.2}", ns_per_sample(*d)))
            .collect();
        println!("{label:<24} {}", times.join(" "));
    };
    line("rust biquad".into(), &rust_bq);
    line("rust chain".into(), &rust_ch);
    for (name, mode, s) in &raw {
        line(format!("{name} {mode}"), s);
    }
}
