# DSP microbenchmarks

A biquad filter over 48,000 `f64` samples in four shapes, in Colibri only
(`shapes.colibri`), against a Rust reference kernel. They are the numbers behind the per-shape
targets of the real-time design (`realtime-design.md`, section 7.3): the interpreter and the
native tier (`NativeMode::Always`) differ by 10x to 100x on this kind of code, and which shape
the code takes decides how close to Rust the native tier gets.

| Shape | Function | What it measures |
|-------|----------|------------------|
| (a) | `bq_locals` | the state (`z1`, `z2`, the coefficients) hoisted into locals, a `List[float]` filtered in place |
| (b) | `bq_fields` | the state read and written through class fields inside the loop |
| (c) | `bq_tick` | a per-sample method call, `f.tick(x)`, on a class |
| (d) | `bq_chain` | a short call chain per sample: `process` -> `voice.render(x)` -> `osc.next()` and `f.tick(x)` |

The Rust references are the same filter with its state in locals (for a, b and c) and the same
structs and methods as the chain (for d; rustc inlines them).

## Running

```sh
cargo run --release --example dsp_bench -p colibri-lang -- --runs 15
```

Each shape is loaded in its own `Vm` for each mode, warmed up with three calls (the native tier
compiles on the first), then timed `--runs` times, each after an untimed `reset()` that restores
the input and the state. The output is a table of the median in ns per sample and the ratio to
the Rust kernel, then the raw time of every run. The last column gives the native entries and exits
per timed call in `Always`: about one entry per call is the shape's loop running natively; about
one per sample (48,000) is a compiled callee entered from a loop the interpreter runs; none is
the interpreter.

Wall times are noisy on a shared machine: compare ratios, take the median of several runs of the
whole program, and run it on a quiet machine before quoting a number. It is not part of the test
run and not a CI gate; `cargo test` builds it (examples are built with the tests) and does not
run it.

`crates/colibri-cli/examples/rt_measure.rs` measures the other things the design asks of M0
(memory per `Vm`, create time, thread-local first touch); its header says how to run it.
