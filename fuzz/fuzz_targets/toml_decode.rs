#![no_main]
//! `toml.decode[T]` and `toml.decode_strict[T]` on any text, for the same kinds of type as
//! `json_decode` (a struct with `@rename`, `@skip`, defaults, options and a `json.Value` field;
//! enums with data; a recursive struct; a generic enum; tables of them) and `toml.parse` for the
//! untyped tree. It runs `probe_toml` of `src/decode.colibri`: no panic, no host crash, an error
//! is a value, strict implies lenient, and a value that came out of a decode is itself after
//! `toml.encode` and `decode` again (where TOML can hold the value at all: `encode` is an error
//! for a NaN, a `null` in a list or a document that is not a table, and nothing is compared then).
//!
//! `toml.decode` is the `toml` crate's parser followed by the decoder of `json.decode`, so a
//! finding here may be in either.

use std::cell::RefCell;

use colibri_fuzz::probe::Probe;
use colibri_fuzz::{DECODE_BUDGET, DECODE_SOURCE, program};
use libfuzzer_sys::fuzz_target;

thread_local! {
    static PROBE: RefCell<Probe> = RefCell::new(Probe::new(
        "decode.colibri",
        DECODE_SOURCE,
        "probe_toml",
        &[],
        &[],
        DECODE_BUDGET,
    ));
}

fuzz_target!(|data: &[u8]| {
    let Some(text) = program(data) else { return };
    PROBE.with(|p| p.borrow_mut().run(text));
});
