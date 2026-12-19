//! The program hash (real-time design 7.2): the identity of a compiled object and of the pack it
//! was compiled from, computable by anyone who has the pack bytes, **without the compiler**.
//!
//! `H(pack bytes, colibri version, compiler options, layout numbers, host shim table)`. The build computes it from
//! the pack it is about to write and records it in the object; the runner recomputes it from the
//! pack it reads and from its own version and layout numbers, and `activate` refuses an object
//! whose recorded hash differs ([`ProgramId`]). A stale object, an object of another `colibri` build and an object
//! made with other options therefore never run.
//!
//! The function lives here, and not in `colibri-pack` or `colibri-runtime`, because this is the
//! one crate that both the compiler and a runner built without it already depend on, with no
//! dependency of its own and `no_std`: the runner needs no new dependency, and the hash needs no
//! knowledge of the pack's format (it hashes the bytes the caller names; for a pack that is the
//! head, `colibri_pack::Pack::program_bytes`, which holds every source file and the check sum of
//! every asset, but not the bytes of the assets).
//!
//! # The encoding
//!
//! SHA-256 (written here, checked against the FIPS 180-4 vectors) of
//!
//! ```text
//! "colibri-program-hash\0"
//! u32  HASH_FORMAT
//! u32  object abi (colibri_rt_abi::object::OBJECT_ABI)
//! u32  IoBlock abi (IOBLOCK_ABI)
//! u64  layout hash (the hash of the layout numbers, colibri_core::layout)
//! then, each as u64 length and the bytes: the colibri version, the options, the shim table,
//! the pack bytes
//! ```
//!
//! every integer little-endian. The options are [`BuildOptions::encode`], 48 bytes whose layout
//! is fixed (below), so the same options always make the same bytes. The shim table is the
//! record's (format 5, [`crate::object`]): which host function each host slot of the table holds
//! and its signature, which the interface files of the build decided and the pack does not hold.
//! The object record holds the options and the shim table it was built with, so a runner
//! recomputes the hash from them without knowing what each option means; it decodes the options
//! ([`BuildOptions::decode`]) only to apply its own policy (a production runner refuses a
//! hook-mode object, for example), and checks its own shims against the table at `activate`.
//!
//! The hash is **not** a security feature (nothing here is keyed or signed): it detects a pairing
//! of an object with a program it was not made from, by accident.

use core::fmt;

/// The version of the encoding above. A change of it changes every hash.
///
/// 2: the shim table is hashed, after the options.
pub const HASH_FORMAT: u32 = 2;
/// The size of the options as [`BuildOptions::encode`] writes them.
pub const OPTIONS_LEN: usize = 48;
pub use crate::object::PROGRAM_HASH_LEN;

const DOMAIN: &[u8] = b"colibri-program-hash\0";

/// Every compiler option that changes the bytes of an object or what its code means (design
/// 7.2). The object records [`BuildOptions::encode`] and hashes it; a new option is a new field
/// here (and a new [`HASH_FORMAT`] if it changes an existing encoding).
///
/// | bytes | field |
/// |---|---|
/// | 0 | format of this encoding, 1 |
/// | 1 | flags: bit 0 `budget`, bit 1 `vectorize`, bit 2 `tsan`, bit 3 `rt_audit`, bit 4 `promote`; other bits 0 (a record from before row 17 has bit 4 clear, which is what it was: no promotion) |
/// | 2..4 | `inline`, `u16`: the largest callee the compiler inlines, in Cranelift instructions; 0 is no inlining (and what every object made before row 16 has there) |
/// | 4..8 | zero |
/// | 8..16 | `runtime_stack`, `u64` |
/// | 16..48 | `policy`: the digest of the compiler's numbers that are not flags (the budget policy: safety multiple, allowances, scale sources) |
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuildOptions {
    /// Compiled loops charge `io.budget` (design 7.4.4).
    pub budget: bool,
    /// The idiom vectorizer ran (7.5).
    pub vectorize: bool,
    /// The largest callee, in Cranelift instructions, that the compiler inlined; 0 when it did
    /// not inline (plan row 16). A different size gives different machine code, so a different
    /// hash.
    pub inline: u16,
    /// The compiler promoted loop-carried class fields to registers (plan row 17). A different
    /// setting gives different machine code, so a different hash. Off is what every object made
    /// before the row has, and an `encode` with it off is the old encoding byte for byte.
    pub promote: bool,
    /// Hook mode for ThreadSanitizer (7.6): a test-only object whose table needs the sanitizer's
    /// hooks.
    pub tsan: bool,
    /// The debug audit mode of the plugin (6.4). The compiled code is the same with it, but the
    /// object is meant for a build with the audit, so the hash tells the two apart; the compiler
    /// of this crate's row sets it only on request.
    pub rt_audit: bool,
    /// The bytes of stack the run-time functions below a compiled frame may use, which the
    /// recorded stack bound counts.
    pub runtime_stack: u64,
    /// A digest of the other numbers the compiler was given.
    pub policy: [u8; 32],
}

impl BuildOptions {
    /// The 48 bytes the hash covers and the record holds.
    pub fn encode(&self) -> [u8; OPTIONS_LEN] {
        let mut b = [0u8; OPTIONS_LEN];
        b[0] = 1;
        b[1] = u8::from(self.budget)
            | u8::from(self.vectorize) << 1
            | u8::from(self.tsan) << 2
            | u8::from(self.rt_audit) << 3
            | u8::from(self.promote) << 4;
        b[2..4].copy_from_slice(&self.inline.to_le_bytes());
        b[8..16].copy_from_slice(&self.runtime_stack.to_le_bytes());
        b[16..48].copy_from_slice(&self.policy);
        b
    }

    /// The options of 48 bytes, or `None` if they are not what [`BuildOptions::encode`] writes
    /// (another format, a reserved bit or byte set, another length).
    pub fn decode(bytes: &[u8]) -> Option<BuildOptions> {
        let b: &[u8; OPTIONS_LEN] = bytes.try_into().ok()?;
        if b[0] != 1 || b[1] >> 5 != 0 || b[4..8] != [0; 4] {
            return None;
        }
        let mut stack = [0u8; 8];
        stack.copy_from_slice(&b[8..16]);
        let mut policy = [0u8; 32];
        policy.copy_from_slice(&b[16..48]);
        Some(BuildOptions {
            budget: b[1] & 1 != 0,
            vectorize: b[1] & 2 != 0,
            inline: u16::from_le_bytes([b[2], b[3]]),
            promote: b[1] & 16 != 0,
            tsan: b[1] & 4 != 0,
            rt_audit: b[1] & 8 != 0,
            runtime_stack: u64::from_le_bytes(stack),
            policy,
        })
    }
}

/// What a runner knows without the compiler, to compare with an object's recorded hash: the
/// inputs of [`program_hash`] but the options and the shim table (the object holds those).
#[derive(Clone, Copy, Debug)]
pub struct ProgramId<'a> {
    /// The bytes of the pack that name the program (see the module documentation).
    pub pack: &'a [u8],
    /// The version of this `colibri` (`CARGO_PKG_VERSION` of the crate that says it).
    pub version: &'a str,
    /// The hash of the layout numbers of the running binary (`colibri_core::layout`, with the
    /// `io.*` numbers of this crate pushed after).
    pub layout_hash: u64,
}

impl ProgramId<'_> {
    /// The hash with `options` (the 48 bytes of [`BuildOptions::encode`]) and `shims` (the shim
    /// table), as a record holds them.
    pub fn hash(&self, options: &[u8], shims: &[u8]) -> [u8; PROGRAM_HASH_LEN] {
        program_hash_with(self.pack, self.version, self.layout_hash, options, shims)
    }
}

/// The program hash for `pack` (the bytes the module documentation names), the `version` of
/// `colibri`, the layout hash, the options of the build and the shim table of the code.
pub fn program_hash(
    pack: &[u8],
    version: &str,
    layout_hash: u64,
    options: &BuildOptions,
    shims: &[u8],
) -> [u8; PROGRAM_HASH_LEN] {
    program_hash_with(pack, version, layout_hash, &options.encode(), shims)
}

/// [`program_hash`] with the options as bytes (what a record holds).
pub fn program_hash_with(
    pack: &[u8],
    version: &str,
    layout_hash: u64,
    options: &[u8],
    shims: &[u8],
) -> [u8; PROGRAM_HASH_LEN] {
    let mut h = Sha256::new();
    h.update(DOMAIN);
    h.update(&HASH_FORMAT.to_le_bytes());
    h.update(&crate::object::OBJECT_ABI.to_le_bytes());
    h.update(&crate::IOBLOCK_ABI.to_le_bytes());
    h.update(&layout_hash.to_le_bytes());
    for part in [version.as_bytes(), options, shims, pack] {
        h.update(&(part.len() as u64).to_le_bytes());
        h.update(part);
    }
    h.finish()
}

/// Why an object's recorded hash is not the program's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HashMismatch {
    /// The record's options are not 48 bytes of the format this crate reads.
    Options,
    /// The record's options say hook mode, which a production runner refuses (its table has no
    /// sanitizer hooks).
    HookMode,
    /// The hash recomputed from the pack, this build's version and layout and the record's
    /// options and shim table is not the record's: another program, another `colibri`, or a
    /// layout that moved.
    Differs,
}

impl fmt::Display for HashMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HashMismatch::Options => f.write_str("the object's build options are not readable"),
            HashMismatch::HookMode => f.write_str(
                "the object was built in ThreadSanitizer hook mode, a test configuration that \
                 needs the sanitizer's hooks in its table",
            ),
            HashMismatch::Differs => f.write_str(
                "the object was not made from this program by this colibri: the program hash it \
                 recorded is not the one computed from the pack, this colibri's version and \
                 layout, and the options and host shims it records (a stale object, another \
                 colibri build, or other build options)",
            ),
        }
    }
}

/// Compares the hash an object recorded with the one computed from `id` and the object's own
/// options bytes and shim table (`allow_hook_mode` is for the sanitizer's test host).
pub fn check_program_hash(
    recorded: &[u8; PROGRAM_HASH_LEN],
    options: &[u8],
    shims: &[u8],
    id: &ProgramId<'_>,
    allow_hook_mode: bool,
) -> Result<(), HashMismatch> {
    let Some(parsed) = BuildOptions::decode(options) else {
        return Err(HashMismatch::Options);
    };
    if parsed.tsan && !allow_hook_mode {
        return Err(HashMismatch::HookMode);
    }
    // Constant time is not needed: nothing here is secret.
    if &id.hash(options, shims) == recorded {
        Ok(())
    } else {
        Err(HashMismatch::Differs)
    }
}

// ---- SHA-256 (FIPS 180-4) ----

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// An incremental SHA-256.
#[derive(Clone)]
pub struct Sha256 {
    h: [u32; 8],
    block: [u8; 64],
    filled: usize,
    total: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Sha256::new()
    }
}

impl Sha256 {
    pub const fn new() -> Sha256 {
        Sha256 {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            block: [0; 64],
            filled: 0,
            total: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total = self.total.wrapping_add(data.len() as u64);
        if self.filled > 0 {
            let take = (64 - self.filled).min(data.len());
            self.block[self.filled..self.filled + take].copy_from_slice(&data[..take]);
            self.filled += take;
            data = &data[take..];
            if self.filled < 64 {
                return;
            }
            let block = self.block;
            self.compress(&block);
            self.filled = 0;
        }
        let (blocks, rest) = data.as_chunks::<64>();
        for b in blocks {
            self.compress(b);
        }
        self.block[..rest.len()].copy_from_slice(rest);
        self.filled = rest.len();
    }

    pub fn finish(mut self) -> [u8; 32] {
        let bits = self.total.wrapping_mul(8);
        let mut pad = [0u8; 72];
        pad[0] = 0x80;
        // Pad to 56 mod 64, then the length in bits.
        let zeros = if self.filled < 56 {
            56 - self.filled
        } else {
            120 - self.filled
        };
        let total = self.total;
        self.update(&pad[..zeros]);
        self.update(&bits.to_be_bytes());
        self.total = total;
        debug_assert_eq!(self.filled, 0);
        let mut out = [0u8; 32];
        for (o, w) in out.as_chunks_mut::<4>().0.iter_mut().zip(self.h) {
            *o = w.to_be_bytes();
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, c) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*c);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in self.h.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *x = x.wrapping_add(y);
        }
    }
}

/// The SHA-256 of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finish()
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::string::String;
    use std::vec::Vec;

    use super::*;

    fn hex(b: &[u8]) -> String {
        use core::fmt::Write;
        let mut s = String::new();
        for x in b {
            write!(s, "{x:02x}").unwrap();
        }
        s
    }

    #[test]
    fn sha256_matches_the_fips_vectors() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let million: Vec<u8> = std::vec![b'a'; 1_000_000];
        assert_eq!(
            hex(&sha256(&million)),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    /// Every length around the padding's edges (55: the length fits the last block; 56: it does
    /// not, and a block of padding follows; 63, 64, 65: a whole block and either side of it),
    /// against Python's `hashlib.sha256` over the same bytes.
    #[test]
    fn sha256_matches_a_reference_at_the_padding_boundaries() {
        let data: Vec<u8> = (0..300u32).map(|i| (i * 7 + 3) as u8).collect();
        for (len, want) in [
            (
                1,
                "084fed08b978af4d7d196a7446a86b58009e636b611db16211b65a9aadff29c5",
            ),
            (
                55,
                "e7313d333c272e639f790978283f9eb392e843d0f29b7016828bb1daa4aac70b",
            ),
            (
                56,
                "4324d65f3c103567f5589c710bc08f8523f929a9272e3af36fc968e52abc6c27",
            ),
            (
                57,
                "35df609437dcfea3279283ab79fd554e2bf78f8f7ae2de532d8ee300b09e8f73",
            ),
            (
                63,
                "81c80242132f230c3bd41b3e63bbcff16107339549214a99614ff26664625055",
            ),
            (
                64,
                "39e3d7b6b5d075d37d053ad89b24b41bef4f3c29760c84447cab3f3be1882241",
            ),
            (
                65,
                "aacca6ff74fdbb296d165a45cecfa04e5127bc008770fbbdd48006f2d2fae95e",
            ),
            (
                119,
                "9ce7368e4daf32341631b492e80359dc9f594b48453cd0dd5bf0b19279cc177e",
            ),
            (
                120,
                "7836b787757e95e58b3ca5aec90b1b004e8deba1e50e9675af9cabf1a13a04b5",
            ),
            (
                127,
                "a8d23e75d936f303d248888d9b165ee543f4cbafcad3c9dd2a79bd84faa11d07",
            ),
            (
                128,
                "d2742f1f4ac6bb7ca2b239ee18402ba8b3f9f8e652d2a72973c2b9ba11c08cf6",
            ),
            (
                129,
                "307f8fc2c1622b92762e818d39a185d4d667ad49a4b07ceae1f4afa008a93ec4",
            ),
            (
                300,
                "04773f8726c81cafcfa1a09a82664b98b00d2021031a1715bca1154f2dad3472",
            ),
        ] {
            assert_eq!(hex(&sha256(&data[..len])), want, "length {len}");
        }
    }

    #[test]
    fn sha256_in_pieces_is_the_same_at_every_split_and_around_the_padding_boundaries() {
        let data: Vec<u8> = (0..300u32).map(|i| (i * 7 + 3) as u8).collect();
        for len in [0, 1, 55, 56, 57, 63, 64, 65, 119, 120, 128, 300] {
            let whole = sha256(&data[..len]);
            for cut in 0..=len {
                let mut h = Sha256::new();
                h.update(&data[..cut]);
                h.update(&data[cut..len]);
                assert_eq!(h.finish(), whole, "len {len} cut {cut}");
            }
        }
    }

    /// A shim table of one shim, `host.gain`, `fn(Float) -> Float` (the format of
    /// `crate::object`, written out here so that the hash's test needs no `rt` feature).
    const SHIMS: &[u8] = b"\x01\0\0\0\x09\0\0\0host.gain\x02\x01\x02";

    fn base_options() -> BuildOptions {
        BuildOptions {
            budget: true,
            vectorize: true,
            inline: 0,
            promote: false,
            tsan: false,
            rt_audit: false,
            runtime_stack: 64 * 1024,
            policy: [7; 32],
        }
    }

    #[test]
    fn the_options_have_a_fixed_encoding_that_reads_back() {
        let o = base_options();
        let b = o.encode();
        assert_eq!(b.len(), OPTIONS_LEN);
        assert_eq!(&b[..16], &[1, 3, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0]);
        assert_eq!(&b[16..], &[7; 32]);
        assert_eq!(BuildOptions::decode(&b), Some(o));
        let all = BuildOptions {
            tsan: true,
            rt_audit: true,
            ..o
        };
        assert_eq!(all.encode()[1], 0b1111);
        // Promotion (row 17) is bit 4 of the flags; a record from before it has the bit clear.
        let promoting = BuildOptions { promote: true, ..o };
        assert_eq!(promoting.encode()[1], 0b1_0011);
        assert_eq!(BuildOptions::decode(&promoting.encode()), Some(promoting));
        assert_eq!(o.encode()[1], 0b11);
        assert_eq!(BuildOptions::decode(&all.encode()), Some(all));
        // Anything else is not an options record.
        assert_eq!(BuildOptions::decode(&b[..47]), None);
        // The inlining size is bytes 2 and 3 (little-endian); 0 is "no inlining", which is what
        // every record from before the option has there.
        let inl = BuildOptions {
            inline: 0x0160,
            ..o
        };
        assert_eq!(&inl.encode()[..4], &[1, 3, 0x60, 0x01]);
        assert_eq!(BuildOptions::decode(&inl.encode()), Some(inl));
        for (at, with) in [(0, 2), (1, 0x23), (1, 0x40), (4, 1), (7, 1)] {
            let mut bad = b;
            bad[at] = with;
            assert_eq!(BuildOptions::decode(&bad), None, "byte {at}");
        }
    }

    /// The hash of a fixed input, written down: a change to the encoding (or to any constant it
    /// covers: the object format, the `IoBlock` abi) changes it, on purpose and visibly.
    #[test]
    fn the_program_hash_has_a_golden_value() {
        let h = program_hash(
            b"pack bytes",
            "0.1.0",
            0x0123_4567_89ab_cdef,
            &base_options(),
            SHIMS,
        );
        assert_eq!(
            hex(&h),
            "d93b0a83782632204696fbd82a82bebb9beafee714190733afabadc2b9e95590",
            "golden (also computed with Python's hashlib over the encoding of the module docs)"
        );
    }

    #[test]
    fn every_input_and_every_option_changes_the_hash() {
        let o = base_options();
        let h = |pack: &[u8], version: &str, layout: u64, o: &BuildOptions| {
            program_hash(pack, version, layout, o, SHIMS)
        };
        let base = h(b"pack", "0.1.0", 5, &o);
        assert_eq!(base, h(b"pack", "0.1.0", 5, &o), "deterministic");
        // The same shim with an `Int` parameter, and no shim at all.
        let mut int_param = SHIMS.to_vec();
        *int_param.last_mut().unwrap() = 1;
        let others = [
            ("pack bytes", h(b"pack2", "0.1.0", 5, &o)),
            (
                "a shim's signature",
                program_hash(b"pack", "0.1.0", 5, &o, &int_param),
            ),
            (
                "no shims",
                program_hash(b"pack", "0.1.0", 5, &o, &[0, 0, 0, 0]),
            ),
            ("version", h(b"pack", "0.1.1", 5, &o)),
            ("layout", h(b"pack", "0.1.0", 6, &o)),
            (
                "budget",
                h(b"pack", "0.1.0", 5, &BuildOptions { budget: false, ..o }),
            ),
            (
                "vectorize",
                h(
                    b"pack",
                    "0.1.0",
                    5,
                    &BuildOptions {
                        vectorize: false,
                        ..o
                    },
                ),
            ),
            (
                "inline",
                h(b"pack", "0.1.0", 5, &BuildOptions { inline: 96, ..o }),
            ),
            (
                "inline, another size",
                h(b"pack", "0.1.0", 5, &BuildOptions { inline: 97, ..o }),
            ),
            (
                "promote",
                h(b"pack", "0.1.0", 5, &BuildOptions { promote: true, ..o }),
            ),
            (
                "tsan",
                h(b"pack", "0.1.0", 5, &BuildOptions { tsan: true, ..o }),
            ),
            (
                "rt_audit",
                h(
                    b"pack",
                    "0.1.0",
                    5,
                    &BuildOptions {
                        rt_audit: true,
                        ..o
                    },
                ),
            ),
            (
                "runtime_stack",
                h(
                    b"pack",
                    "0.1.0",
                    5,
                    &BuildOptions {
                        runtime_stack: 1,
                        ..o
                    },
                ),
            ),
            (
                "policy",
                h(
                    b"pack",
                    "0.1.0",
                    5,
                    &BuildOptions {
                        policy: [8; 32],
                        ..o
                    },
                ),
            ),
        ];
        for (name, other) in &others {
            assert_ne!(*other, base, "{name} must change the hash");
        }
        // And no two of them agree with each other either.
        for (i, (_, a)) in others.iter().enumerate() {
            for (_, b) in &others[i + 1..] {
                assert_ne!(a, b);
            }
        }
        // The parts are length-prefixed: moving a byte from the version to the pack changes it,
        // and so does moving one from the shim table to the pack.
        assert_ne!(h(b"pack", "0.1.0", 5, &o), h(b"0pack", "0.1.", 5, &o));
        assert_ne!(
            program_hash(b"\x02pack", "0.1.0", 5, &o, &SHIMS[..SHIMS.len() - 1]),
            base
        );
    }

    #[test]
    fn the_check_names_what_is_wrong() {
        let o = base_options();
        let id = ProgramId {
            pack: b"pack",
            version: "0.1.0",
            layout_hash: 5,
        };
        let good = program_hash(b"pack", "0.1.0", 5, &o, SHIMS);
        assert_eq!(
            check_program_hash(&good, &o.encode(), SHIMS, &id, false),
            Ok(())
        );
        // A record whose shim table is not the one the hash was made with.
        assert_eq!(
            check_program_hash(&good, &o.encode(), &[0, 0, 0, 0], &id, false),
            Err(HashMismatch::Differs)
        );
        let stale = ProgramId {
            pack: b"pack, edited",
            ..id
        };
        assert_eq!(
            check_program_hash(&good, &o.encode(), SHIMS, &stale, false),
            Err(HashMismatch::Differs)
        );
        let other_version = ProgramId {
            version: "0.2.0",
            ..id
        };
        assert_eq!(
            check_program_hash(&good, &o.encode(), SHIMS, &other_version, false),
            Err(HashMismatch::Differs)
        );
        // Options bytes that are not options.
        assert_eq!(
            check_program_hash(&good, &[0; 47], SHIMS, &id, false),
            Err(HashMismatch::Options)
        );
        // Hook mode: refused unless the host says it is the sanitizer's.
        let hook = BuildOptions { tsan: true, ..o };
        let hooked = program_hash(b"pack", "0.1.0", 5, &hook, SHIMS);
        assert_eq!(
            check_program_hash(&hooked, &hook.encode(), SHIMS, &id, false),
            Err(HashMismatch::HookMode)
        );
        assert_eq!(
            check_program_hash(&hooked, &hook.encode(), SHIMS, &id, true),
            Ok(())
        );
        // A record that claims other options than the hash was made with is refused.
        assert_eq!(
            check_program_hash(&good, &hook.encode(), SHIMS, &id, true),
            Err(HashMismatch::Differs)
        );
    }
}
