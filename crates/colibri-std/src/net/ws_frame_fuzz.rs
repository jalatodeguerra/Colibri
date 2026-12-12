//! The entry point of the `ws_frame` fuzz target (`fuzz/fuzz_targets/ws_frames.rs`); built only
//! with the feature `fuzz-hooks`. It reads the bytes as a stream of frames the way `websocket`
//! does (`ws_frame::peek` on what is buffered, then unmask), and checks what the functions of
//! `ws_frame` owe each other. A broken rule panics, which is what the fuzzer reports.

use super::ws_frame::{
    Fault, Header, Peek, Rules, accept_key, encode, mask, parse_close, peek, utf8_upto, valid_key,
};

/// `data` is one byte of choices, then the stream: bit 0 is "this end is the client", the rest
/// pick a frame limit and a message limit.
pub fn ws_frames(data: &[u8]) {
    let Some((&choice, stream)) = data.split_first() else {
        return;
    };
    let client = choice & 1 != 0;
    let max_frame = [0usize, 125, 1000, 70_000, usize::MAX >> 1][usize::from(choice >> 1) % 5];
    let room = [0usize, 10, 4096, 1 << 20, usize::MAX >> 1][usize::from(choice >> 4) % 5];
    let rules = Rules {
        client,
        max_frame,
        room,
    };

    // The headers of this text are judged by the handshake too: no panic on any key.
    if let Ok(text) = std::str::from_utf8(stream) {
        let _ = valid_key(text);
        let _ = accept_key(text);
        let _ = utf8_upto(stream, 0, true);
    }

    let mut rest = stream;
    while !rest.is_empty() {
        match peek(rest, rules) {
            Peek::Bad(Fault { why, .. }) => {
                assert!(!why.is_empty());
                break;
            }
            Peek::More(n) => {
                assert!(n > 0, "a frame that needs 0 more bytes is whole");
                break;
            }
            Peek::Whole(header) => {
                let total = header.head_len + header.payload;
                assert!(total <= rest.len(), "a whole frame longer than the buffer");
                check_prefixes(&rest[..total], rules, &header);
                let mut payload = rest[header.head_len..total].to_vec();
                if let Some(key) = header.mask {
                    // The word-at-a-time `mask` against the definition (RFC 6455 5.3).
                    let naive: Vec<u8> = payload
                        .iter()
                        .enumerate()
                        .map(|(i, b)| b ^ key[i % 4])
                        .collect();
                    mask(&mut payload, key);
                    assert_eq!(payload, naive, "mask differs from the definition");
                }
                check_round_trip(&header, &payload, rules);
                if header.opcode == super::ws_frame::CLOSE {
                    let _ = parse_close(&payload);
                }
                let _ = utf8_upto(&payload, 0, true);
                let _ = utf8_upto(&payload, payload.len() / 2, false);
                rest = &rest[total..];
            }
        }
    }
}

/// Fewer bytes of a whole frame are never a refusal and never a whole frame: the peer is waited
/// for, for exactly what is missing (a refusal comes from the header, so a prefix with the header
/// in it must have been refused as a whole).
fn check_prefixes(frame: &[u8], rules: Rules, header: &Header) {
    let step = (frame.len() / 24).max(1);
    for cut in (0..frame.len()).step_by(step) {
        match peek(&frame[..cut], rules) {
            Peek::More(n) => assert!(
                n > 0 && cut + n <= frame.len(),
                "a prefix of {cut} bytes of a frame of {} wants {n} more",
                frame.len()
            ),
            other => panic!(
                "a prefix of {cut} bytes of a whole frame of {} bytes ({header:?}) is {other:?}",
                frame.len()
            ),
        }
    }
}

/// What `encode` writes is read back as the frame it was made from (a sender's rules are the
/// reverse of the receiver's: a client's frames are masked).
fn check_round_trip(header: &Header, payload: &[u8], rules: Rules) {
    // This end read the frame under `rules`; its peer wrote it masked if this end is a server.
    let peer_key = (!rules.client).then_some([9, 8, 7, 6]);
    let written = encode(header.opcode, payload, peer_key);
    match peek(&written, rules) {
        Peek::Whole(h) => {
            assert_eq!(h.opcode, header.opcode);
            assert_eq!(h.payload, header.payload);
            assert!(h.fin, "encode writes a final frame");
            assert_eq!(h.mask, peer_key);
            let mut back = written[h.head_len..].to_vec();
            if let Some(k) = h.mask {
                mask(&mut back, k);
            }
            assert_eq!(back, payload);
        }
        other => panic!("a frame that encode wrote is read as {other:?}"),
    }
}
