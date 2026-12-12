#![no_main]
//! `json.decode[T]` and `json.decode_strict[T]` on any text, for a dozen types (a struct with
//! `@rename`, `@skip`, defaults, options and a `json.Value` field; enums with and without data; a
//! recursive enum and struct; a generic enum; collections, tuples and numbers of every size), and
//! `json.parse` for the untyped tree. It runs `probe_json` of `src/decode.colibri` (see there for
//! what is checked): no panic, no host crash, an error is a value, strict implies lenient, and a
//! value that came out of a decode is itself after `encode` and `decode` again.
//!
//! The layer is the one a program uses: a Colibri call of `json.decode[T]`, which reads the type
//! of the call at run time (`Ctx::type_args`) and decodes into Colibri values of that type. The
//! text parser alone (`json.parse`) would leave out everything that makes a typed value.

use std::cell::RefCell;

use colibri_fuzz::probe::Probe;
use colibri_fuzz::{DECODE_BUDGET, DECODE_SOURCE, program};
use libfuzzer_sys::fuzz_target;

thread_local! {
    static PROBE: RefCell<Probe> = RefCell::new(Probe::new(
        "decode.colibri",
        DECODE_SOURCE,
        "probe_json",
        &[],
        &[],
        DECODE_BUDGET,
    ));
}

fuzz_target!(|data: &[u8]| {
    let Some(text) = program(data) else { return };
    PROBE.with(|p| p.borrow_mut().run(text));
});
