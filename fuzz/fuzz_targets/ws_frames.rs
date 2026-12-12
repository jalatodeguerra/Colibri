#![no_main]
//! The WebSocket frame rules of `net` (`crates/colibri-std/src/net/ws_frame.rs`): `peek` over a
//! stream of bytes as a server and as a client, under several frame and message limits, then
//! masking, `encode`, `parse_close`, `utf8_upto` and the handshake key functions. No panic on any
//! bytes; a refusal always says why; "more bytes" is never zero; any prefix of a whole frame waits
//! for exactly what is missing (never a refusal, never a whole frame); a frame that is read, then
//! written by `encode` and read again, is the same frame. See `ws_frame_fuzz.rs` in `colibri-std`.
//!
//! There is no socket in this target and the rest of `websocket` (the message and close state of
//! `ws.rs`) needs one, so it is not covered here: the Rust tests of `colibri-std` run it against
//! `tungstenite`. The entry point exists only with the feature `fuzz-hooks`, which only the fuzz
//! crate turns on.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    colibri_std::ws_frames(data);
});
