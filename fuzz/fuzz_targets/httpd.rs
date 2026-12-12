#![no_main]
//! The request parser of `httpd`, which is Colibri code: bytes sent by a client are fed to the
//! module's `HeadParser` (request line, field lines, the rules of `Host`, framing, `Expect`, the
//! connection), to its `BodyReader` (by length and chunked, with trailers and the body limit), to
//! `parse_query` and the percent-decoders and to a `Router`, through the VM, under a budget and a
//! memory limit. The VM grants `net` and `clock`, only because the checker asks for them before it
//! accepts the module (its server functions call `net.listen` and `time.unix`); the probe never
//! calls those functions, and the input is data, so it cannot make the probe call them (see
//! `probe_vm`). No socket: `probe_http` of `src/httpd_probe.colibri` plays the part of the
//! connection loop (it cuts the input into lines at CRLF as `read_until` does and feeds the parser
//! and the reader the same way). The parser is private, so the module under test is the source of
//! `httpd` itself (`include_str!` of `httpd.colibri`, so it cannot drift from the product) with
//! the probe appended, as the module `httpd_probe`, declared as the library declares `httpd`.
//!
//! Oracle: no host crash and no internal error; a Colibri panic is a bug here too (the program
//! is ours, and a handler of a server must never be reached by one on a client's bytes); every
//! refusal is an error status with a reason; an accepted head agrees with itself; a body is not
//! longer than its limit or its `Content-Length`. See `src/probe.rs`.

use std::cell::RefCell;

use colibri_fuzz::probe::Probe;
use colibri_fuzz::{HTTPD_BUDGET, HTTPD_MODULE, HTTPD_SOURCE, program};
use colibri_runtime::Cap;
use libfuzzer_sys::fuzz_target;

thread_local! {
    static PROBE: RefCell<Probe> = RefCell::new(Probe::new(
        "httpd.colibri",
        HTTPD_SOURCE,
        "probe_http",
        &[("httpd_probe", HTTPD_MODULE)],
        &[Cap::Net, Cap::Clock],
        HTTPD_BUDGET,
    ));
}

fuzz_target!(|data: &[u8]| {
    let Some(text) = program(data) else { return };
    PROBE.with(|p| p.borrow_mut().run(text));
});
