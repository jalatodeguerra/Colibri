//! The parts of WebSocket (RFC 6455) that need no socket: SHA-1 for the handshake, frame headers
//! and masking, the rules a frame must keep, and incremental UTF-8 checking. Everything here is a
//! function of bytes, so it is tested without a connection.

use std::hash::BuildHasher;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) const CONTINUATION: u8 = 0x0;
pub(super) const TEXT: u8 = 0x1;
pub(super) const BINARY: u8 = 0x2;
pub(super) const CLOSE: u8 = 0x8;
pub(super) const PING: u8 = 0x9;
pub(super) const PONG: u8 = 0xA;

/// The most a control frame carries (RFC 6455 5.5).
pub(super) const MAX_CONTROL: usize = 125;

/// The close codes of RFC 6455 7.4.1 that this module sends itself.
pub(super) const CLOSE_PROTOCOL: u16 = 1002;
pub(super) const CLOSE_UTF8: u16 = 1007;
pub(super) const CLOSE_TOO_BIG: u16 = 1009;
/// What a close frame without a code stands for. It never goes on the wire.
pub(super) const CLOSE_NO_STATUS: u16 = 1005;

// ---- the handshake ----

/// SHA-1 (RFC 3174). WebSocket uses it only to prove that the server read the handshake, never
/// for security, so a hand-written one is all that is needed.
pub(super) fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut padded = data.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (slot, word) in w.iter_mut().zip(block.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        for (slot, v) in h.iter_mut().zip([a, b, c, d, e]) {
            *slot = slot.wrapping_add(v);
        }
    }
    let mut out = [0u8; 20];
    for (chunk, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        *chunk = word.to_be_bytes();
    }
    out
}

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// The `Sec-WebSocket-Accept` value for a `Sec-WebSocket-Key`.
pub(super) fn accept_key(key: &str) -> String {
    let mut text = String::with_capacity(key.len() + GUID.len());
    text.push_str(key);
    text.push_str(GUID);
    crate::base64::encode_standard(&sha1(text.as_bytes()))
}

/// Whether `key` is what a client may send as `Sec-WebSocket-Key`: the base64 of 16 bytes.
pub(super) fn valid_key(key: &str) -> bool {
    key.len() == 24 && crate::base64::decode_standard(key).is_some_and(|b| b.len() == 16)
}

/// Eight bytes nobody can predict: from the system's random keys (`RandomState` is seeded by the
/// operating system), mixed with a counter. Masking keys must not be guessable by a script on the
/// page that a proxy might otherwise be fooled by (RFC 6455 10.3); they are not secrets after
/// they are sent.
pub(super) fn random_u64() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::collections::hash_map::RandomState::new().hash_one(n)
}

pub(super) fn random_key() -> [u8; 4] {
    let n = random_u64();
    [n as u8, (n >> 8) as u8, (n >> 16) as u8, (n >> 24) as u8]
}

/// A fresh `Sec-WebSocket-Key`.
pub(super) fn new_handshake_key() -> String {
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&random_u64().to_le_bytes());
    bytes[8..].copy_from_slice(&random_u64().to_le_bytes());
    crate::base64::encode_standard(&bytes)
}

// ---- masking ----

/// XORs `buf` with the four-byte `key`, repeated (RFC 6455 5.3). The same call masks and unmasks.
pub(super) fn mask(buf: &mut [u8], key: [u8; 4]) {
    let wide = [
        key[0], key[1], key[2], key[3], key[0], key[1], key[2], key[3],
    ];
    let (chunks, rest) = buf.as_chunks_mut::<8>();
    for chunk in chunks {
        for (b, k) in chunk.iter_mut().zip(wide) {
            *b ^= k;
        }
    }
    for (i, b) in rest.iter_mut().enumerate() {
        *b ^= key[i % 4];
    }
}

// ---- frames ----

/// Why a frame or a message breaks the rules: the close code to answer with, and what to say.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Fault {
    pub(super) code: u16,
    pub(super) why: String,
}

impl Fault {
    pub(super) fn protocol(why: impl Into<String>) -> Fault {
        Fault {
            code: CLOSE_PROTOCOL,
            why: why.into(),
        }
    }
}

/// What the receiver needs to judge a frame while its header is read.
#[derive(Clone, Copy)]
pub(super) struct Rules {
    /// This end is the client: its peer's frames must be unmasked (and a server's must be masked).
    pub(super) client: bool,
    /// The most a frame of data may carry.
    pub(super) max_frame: usize,
    /// How many more bytes of data the message being read may take (the message limit less what
    /// the frames before this one gave).
    pub(super) room: usize,
}

/// A frame header, parsed.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(super) struct Header {
    pub(super) fin: bool,
    pub(super) opcode: u8,
    pub(super) mask: Option<[u8; 4]>,
    /// The bytes of the header; the payload follows.
    pub(super) head_len: usize,
    pub(super) payload: usize,
}

/// What a look at the start of the buffered bytes says about the next frame.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Peek {
    /// This many more bytes are needed before the frame is whole (header or payload).
    More(usize),
    /// The frame is whole: `head_len + payload` bytes at the start of the buffer.
    Whole(Header),
    /// The frame is not allowed. Nothing more of the stream can be trusted.
    Bad(Fault),
}

/// Looks at the bytes of the next frame. A frame that is refused is refused as soon as its header
/// says so, so a peer cannot make the receiver wait for (or hold) a payload it will not accept.
pub(super) fn peek(buf: &[u8], rules: Rules) -> Peek {
    if buf.len() < 2 {
        return Peek::More(2 - buf.len());
    }
    let (b0, b1) = (buf[0], buf[1]);
    if b0 & 0x70 != 0 {
        return Peek::Bad(Fault::protocol(
            "a frame sets a reserved bit, and no extension was agreed",
        ));
    }
    let fin = b0 & 0x80 != 0;
    let opcode = b0 & 0x0F;
    let control = opcode & 0x8 != 0;
    if !matches!(opcode, CONTINUATION | TEXT | BINARY | CLOSE | PING | PONG) {
        return Peek::Bad(Fault::protocol(format!(
            "a frame has the reserved opcode {opcode}"
        )));
    }
    let masked = b1 & 0x80 != 0;
    if masked == rules.client {
        return Peek::Bad(Fault::protocol(if rules.client {
            "the server sent a masked frame (a server's frames are never masked)"
        } else {
            "the client sent a frame that is not masked (a client's frames must be)"
        }));
    }
    let short = usize::from(b1 & 0x7F);
    let len_bytes = match short {
        126 => 2,
        127 => 8,
        _ => 0,
    };
    let head_len = 2 + len_bytes + if masked { 4 } else { 0 };
    if control && (!fin || short > MAX_CONTROL) {
        return Peek::Bad(Fault::protocol(if fin {
            "a control frame carries more than 125 bytes"
        } else {
            "a control frame is fragmented"
        }));
    }
    if buf.len() < head_len {
        return Peek::More(head_len - buf.len());
    }
    let payload = match len_bytes {
        0 => short as u64,
        2 => {
            let n = u64::from(u16::from_be_bytes([buf[2], buf[3]]));
            if n < 126 {
                return Peek::Bad(Fault::protocol(
                    "a frame length is not in its shortest form",
                ));
            }
            n
        }
        _ => {
            let n = u64::from_be_bytes([
                buf[2], buf[3], buf[4], buf[5], buf[6], buf[7], buf[8], buf[9],
            ]);
            if n >> 63 != 0 {
                return Peek::Bad(Fault::protocol(
                    "a frame length has its most significant bit set",
                ));
            }
            if n < 65536 {
                return Peek::Bad(Fault::protocol(
                    "a frame length is not in its shortest form",
                ));
            }
            n
        }
    };
    if !control {
        if payload > rules.max_frame as u64 {
            return Peek::Bad(Fault {
                code: CLOSE_TOO_BIG,
                why: format!(
                    "a frame of {payload} bytes is over the frame limit of {} bytes",
                    rules.max_frame
                ),
            });
        }
        if payload > rules.room as u64 {
            return Peek::Bad(Fault {
                code: CLOSE_TOO_BIG,
                why: "the message is over the message limit".to_string(),
            });
        }
    }
    // Both limits are well under `usize::MAX` here, and a control frame has at most 125.
    let payload = payload as usize;
    let mask = masked.then(|| {
        let at = head_len - 4;
        [buf[at], buf[at + 1], buf[at + 2], buf[at + 3]]
    });
    let header = Header {
        fin,
        opcode,
        mask,
        head_len,
        payload,
    };
    match (head_len + payload).checked_sub(buf.len()) {
        Some(more) if more > 0 => Peek::More(more),
        _ => Peek::Whole(header),
    }
}

/// A whole frame, to send. `mask` is the key of a client's frame (and `None` for a server's).
pub(super) fn encode(opcode: u8, payload: &[u8], mask_key: Option<[u8; 4]>) -> Vec<u8> {
    let len = payload.len();
    let mut out = Vec::with_capacity(14 + len);
    out.push(0x80 | opcode);
    let flag = if mask_key.is_some() { 0x80 } else { 0 };
    if len < 126 {
        out.push(flag | len as u8);
    } else if len < 65536 {
        out.push(flag | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(flag | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    match mask_key {
        Some(key) => {
            out.extend_from_slice(&key);
            let start = out.len();
            out.extend_from_slice(payload);
            mask(&mut out[start..], key);
        }
        None => out.extend_from_slice(payload),
    }
    out
}

// ---- text ----

/// How much of `buf[from..]` is valid UTF-8 so far: the length of `buf` up to which the text is
/// known to be good. A character that is cut at the end is allowed unless `last` says no more
/// comes. `Err` when the bytes cannot be UTF-8 whatever follows.
pub(super) fn utf8_upto(buf: &[u8], from: usize, last: bool) -> Result<usize, ()> {
    match std::str::from_utf8(&buf[from..]) {
        Ok(_) => Ok(buf.len()),
        Err(e) if e.error_len().is_none() && !last => Ok(from + e.valid_up_to()),
        Err(_) => Err(()),
    }
}

/// Whether a code may be in a close frame that arrives (RFC 6455 7.4): the registered ones that
/// mean something on the wire, and the ranges for applications.
pub(super) fn valid_received_code(code: u16) -> bool {
    matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999)
}

/// Whether a script may send `code`: the same, less the ones only the library sends.
pub(super) fn valid_sent_code(code: i64) -> bool {
    matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999)
}

/// The code and the reason of a close frame's payload. A frame with no payload says nothing
/// (`CLOSE_NO_STATUS`).
pub(super) fn parse_close(payload: &[u8]) -> Result<(u16, String), Fault> {
    match payload.len() {
        0 => Ok((CLOSE_NO_STATUS, String::new())),
        1 => Err(Fault::protocol("a close frame has a body of one byte")),
        _ => {
            let code = u16::from_be_bytes([payload[0], payload[1]]);
            if !valid_received_code(code) {
                return Err(Fault::protocol(format!(
                    "a close frame carries the code {code}, which no peer may send"
                )));
            }
            match std::str::from_utf8(&payload[2..]) {
                Ok(reason) => Ok((code, reason.to_string())),
                Err(_) => Err(Fault {
                    code: CLOSE_UTF8,
                    why: "the reason of a close frame is not UTF-8 text".to_string(),
                }),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn sha1_matches_the_published_vectors() {
        assert_eq!(hex(&sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(
            hex(&sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex(&sha1(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        // 55, 56 and 64 bytes straddle the padding of the length.
        for n in [55usize, 56, 63, 64, 65] {
            let data = vec![b'a'; n];
            assert_eq!(sha1(&data).len(), 20);
        }
        assert_eq!(
            hex(&sha1(&vec![b'a'; 1_000_000])),
            "34aa973cd4c4daa4f61eeb2bdbad27316534016f"
        );
    }

    #[test]
    fn the_accept_key_of_the_rfc_example() {
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        assert!(valid_key("dGhlIHNhbXBsZSBub25jZQ=="));
        assert!(!valid_key("dGhlIHNhbXBsZSBub25j"));
        assert!(!valid_key("short"));
        let fresh = new_handshake_key();
        assert!(valid_key(&fresh));
        assert_ne!(fresh, new_handshake_key());
    }

    #[test]
    fn masking_is_its_own_inverse_for_every_length() {
        let key = [0x12, 0x34, 0x56, 0x78];
        for n in 0..40usize {
            let original: Vec<u8> = (0..n as u8).collect();
            let mut data = original.clone();
            mask(&mut data, key);
            for (i, b) in data.iter().enumerate() {
                assert_eq!(*b, original[i] ^ key[i % 4], "byte {i} of {n}");
            }
            mask(&mut data, key);
            assert_eq!(data, original);
        }
    }

    const SERVER_SIDE: Rules = Rules {
        client: false,
        max_frame: 1000,
        room: 1000,
    };
    const CLIENT_SIDE: Rules = Rules {
        client: true,
        max_frame: 1000,
        room: 1000,
    };

    fn bad(p: Peek) -> Fault {
        match p {
            Peek::Bad(f) => f,
            other => panic!("expected a refused frame, got {other:?}"),
        }
    }

    #[test]
    fn a_frame_is_read_from_its_header_to_its_end() {
        let key = [1, 2, 3, 4];
        let wire = encode(TEXT, b"hello", Some(key));
        assert_eq!(wire.len(), 2 + 4 + 5);
        for cut in 0..wire.len() {
            assert!(
                matches!(peek(&wire[..cut], SERVER_SIDE), Peek::More(n) if n > 0),
                "cut {cut}"
            );
        }
        let Peek::Whole(h) = peek(&wire, SERVER_SIDE) else {
            panic!("whole")
        };
        assert_eq!((h.fin, h.opcode, h.payload, h.head_len), (true, TEXT, 5, 6));
        assert_eq!(h.mask, Some(key));
        let mut payload = wire[h.head_len..].to_vec();
        mask(&mut payload, key);
        assert_eq!(payload, b"hello");
        // The client's side wants the opposite masking.
        assert_eq!(bad(peek(&wire, CLIENT_SIDE)).code, CLOSE_PROTOCOL);
        let plain = encode(TEXT, b"hello", None);
        assert_eq!(bad(peek(&plain, SERVER_SIDE)).code, CLOSE_PROTOCOL);
        assert!(matches!(peek(&plain, CLIENT_SIDE), Peek::Whole(_)));
    }

    #[test]
    fn lengths_have_their_three_forms() {
        for n in [0usize, 125, 126, 127, 65535, 65536, 70000] {
            let wire = encode(BINARY, &vec![7u8; n], None);
            let rules = Rules {
                client: true,
                max_frame: 1 << 20,
                room: 1 << 20,
            };
            let Peek::Whole(h) = peek(&wire, rules) else {
                panic!("whole {n}")
            };
            assert_eq!(h.payload, n);
            assert_eq!(h.head_len + n, wire.len());
        }
    }

    #[test]
    fn the_rules_of_a_frame_header() {
        let mk = |b0: u8, b1: u8| vec![b0, b1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        // reserved bits
        for bit in [0x40u8, 0x20, 0x10] {
            assert_eq!(bad(peek(&mk(0x81 | bit, 0x80), SERVER_SIDE)).code, 1002);
        }
        // reserved opcodes
        for op in [3u8, 4, 5, 6, 7, 11, 12, 13, 14, 15] {
            assert_eq!(
                bad(peek(&mk(0x80 | op, 0x80), SERVER_SIDE)).code,
                1002,
                "op {op}"
            );
        }
        // a fragmented control frame, an oversize one
        assert_eq!(bad(peek(&mk(0x09, 0x80), SERVER_SIDE)).code, 1002);
        assert_eq!(bad(peek(&mk(0x89, 0x80 | 126), SERVER_SIDE)).code, 1002);
        assert_eq!(bad(peek(&mk(0x88, 0x80 | 127), SERVER_SIDE)).code, 1002);
        // a 64-bit length with the top bit, and lengths that are not minimal
        let mut f = mk(0x82, 0x80 | 127);
        f[2] = 0x80;
        assert_eq!(bad(peek(&f, SERVER_SIDE)).code, 1002);
        let mut f = mk(0x82, 0x80 | 126);
        f[3] = 5;
        assert_eq!(bad(peek(&f, SERVER_SIDE)).code, 1002);
        let mut f = mk(0x82, 0x80 | 127);
        f[9] = 200;
        assert_eq!(bad(peek(&f, SERVER_SIDE)).code, 1002);
    }

    #[test]
    fn a_frame_over_a_limit_is_refused_at_its_header() {
        // Only the header is there: the payload (1001 bytes) is never waited for.
        let mut head = vec![0x82, 0x80 | 126, 0x03, 0xE9, 0, 0, 0, 0];
        assert_eq!(bad(peek(&head, SERVER_SIDE)).code, CLOSE_TOO_BIG);
        head[3] = 0xE8;
        assert!(matches!(peek(&head, SERVER_SIDE), Peek::More(1000)));
        let tight = Rules {
            room: 999,
            ..SERVER_SIDE
        };
        assert_eq!(bad(peek(&head, tight)).code, CLOSE_TOO_BIG);
        // A control frame is not counted against the room of a message.
        let none = Rules {
            room: 0,
            ..SERVER_SIDE
        };
        let ping = encode(PING, b"", Some([0; 4]));
        assert!(matches!(peek(&ping, none), Peek::Whole(_)));
        // A length near 2^63 is a limit error, not an overflow.
        let mut huge = vec![
            0x82,
            0x80 | 127,
            0x7F,
            0xFF,
            0xFF,
            0xFF,
            0xFF,
            0xFF,
            0xFF,
            0xFF,
        ];
        huge.extend_from_slice(&[0; 4]);
        assert_eq!(bad(peek(&huge, SERVER_SIDE)).code, CLOSE_TOO_BIG);
    }

    #[test]
    fn utf8_is_checked_in_pieces() {
        let text = "héllo €".as_bytes();
        // Every cut of the text is fine until the last piece.
        for cut in 0..text.len() {
            let upto = utf8_upto(&text[..cut], 0, false).unwrap();
            assert!(upto <= cut && cut - upto < 4);
            assert!(std::str::from_utf8(&text[..upto]).is_ok());
        }
        assert_eq!(utf8_upto(text, 0, true), Ok(text.len()));
        // A character that stops is an error at the end, and one that cannot be is at once.
        assert!(utf8_upto(&text[..2], 0, true).is_err());
        assert!(utf8_upto(&[0xFF], 0, false).is_err());
        assert!(utf8_upto(&[b'a', 0xC0, 0x80], 0, false).is_err());
        // From a point inside the buffer.
        assert_eq!(utf8_upto(b"ab\xC3", 2, false), Ok(2));
    }

    #[test]
    fn close_frames_are_judged_by_their_code_and_reason() {
        assert_eq!(parse_close(b""), Ok((1005, String::new())));
        assert!(parse_close(b"\x03").is_err());
        assert_eq!(parse_close(b"\x03\xE8bye"), Ok((1000, "bye".to_string())));
        for code in [0u16, 999, 1004, 1005, 1006, 1015, 1016, 2999, 5000] {
            let f = parse_close(&code.to_be_bytes()).unwrap_err();
            assert_eq!(f.code, 1002, "code {code}");
        }
        for code in [1000u16, 1001, 1003, 1007, 1011, 1012, 3000, 4999] {
            assert!(parse_close(&code.to_be_bytes()).is_ok(), "code {code}");
        }
        let f = parse_close(b"\x03\xE8\xFF").unwrap_err();
        assert_eq!(f.code, 1007);
    }
}
