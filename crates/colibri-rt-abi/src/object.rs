//! The data record that an object file of compiled real-time code carries (real-time design 7.2
//! and 7.4.6), and the reader of it: what the Rust layer of a plugin links against.
//!
//! An object holds one deliberate export for the Rust layer, [`SYM_OBJECT`] (`colibri_object`), a
//! read-only blob in the format below, and three more that tools read without parsing it:
//! [`SYM_LAYOUT`] (the layout numbers, the bytes of `colibri_core::layout::Layout::to_bytes`),
//! [`SYM_LAYOUT_HASH`] (their hash, a little-endian `u64`) and [`SYM_PROGRAM_HASH`] (the program
//! hash the build gave). Every other symbol of the object, the compiled functions included, is
//! local: the code is reached through the blob's tables, so a plugin library exports nothing of it
//! and two plugins cannot clash.
//!
//! The blob is made of offsets from its own start, never of pointers, except for one 8-byte slot
//! per function that holds the function's address (a relocation of the object, so zero until the
//! object is linked). That keeps the tables readable from the object file itself (the build's
//! checks do) and position independent when linked.
//!
//! # The format (version [`OBJECT_ABI`], every integer little-endian)
//!
//! Header, [`HEADER_SIZE`] (120) bytes:
//!
//! | offset | size | field |
//! |---|---|---|
//! | 0 | 8 | [`MAGIC`] |
//! | 8 | 4 | `abi`: [`OBJECT_ABI`] |
//! | 12 | 4 | `io_abi`: the [`IOBLOCK_ABI`](crate::IOBLOCK_ABI) the code was compiled against |
//! | 16 | 8 | `total_len`: the size of the blob, the header included |
//! | 24 | 8 | `layout_hash` |
//! | 32 | 4+4 | `layout`: offset and length of the layout numbers |
//! | 40 | 4+4 | `program_hash`: offset and length (always [`PROGRAM_HASH_LEN`], 32) |
//! | 48 | 4+4 | `entries`: offset and count |
//! | 56 | 4+4 | `fns`: offset and count |
//! | 64 | 8 | `stack_bound`: the static stack bound of the entries, in bytes (7.4.8) |
//! | 72 | 8 | `largest_frame`: the largest frame of any function, in bytes |
//! | 80 | 4+4 | `literals`: offset and count (format 2) |
//! | 88 | 4+4 | `plan`: offset and length of the activation plan (format 3) |
//! | 96 | 4+4 | `options`: offset and length ([`OPTIONS_LEN`](crate::hash::OPTIONS_LEN), 48) of the build options the object was made with, as [`BuildOptions::encode`](crate::hash::BuildOptions::encode) writes them (format 4) |
//! | 104 | 4+4 | `shims`: offset and length of the shim table (format 5, below) |
//! | 112 | 4+4 | `slots`: offset and length ([`SLOT_MASK_LEN`], 32) of the fixed-slot mask (format 6, below) |
//!
//! An entry ([`ENTRY_SIZE`], 48 bytes): `key: u64` (what the embedder keys it by, the `TypeId` of a
//! class for a processor interface the host package declares), `role: u32` (what the embedder calls
//! it: `process`, `reset`, ...), `fn_id: u32`, which names one of the functions below, and the
//! entry's loop budget hint ([`BudgetHint`](crate::BudgetHint)): `base`, `per_frame`, `per_event`
//! (format 4) and `max` (format 5), each a `u64`. No number of a hint is above its `max`, and an
//! object built with the budget has a `max` below `i64::MAX` (`parse` checks both: a hint that
//! would be no limit never reaches a runner). The table is in the order the build gave.
//!
//! The **shim table** (format 5) says which host function each host slot of the
//! [`RtTable`](crate::RtTable) holds, so that a host that is not `colibri` fills them by name and
//! with the signature the code was compiled against ([`ObjectView::check_shims`], and
//! `RtTableBuilder::with_object_shims` of the `rt` feature):
//!
//! ```text
//! u32 count
//! count times, shim number i = 0, 1, .. (slot::HOST + i of the table):
//!   u32 name length, the name (UTF-8, `module.name`, not empty),
//!   u8 result kind, u8 parameter count, a byte per parameter (ShimTy::code)
//! ```
//!
//! The bytes are canonical (one table has one encoding) and the program hash covers them.
//!
//! The **slot mask** (format 6) says which of the fixed slots of the table (`0..slot::HOST`: the
//! math, buffer, string and, in hook mode, TSan ranges) the code calls: four little-endian
//! `u64`s, slot `n` being bit `n % 64` of word `n / 64`. A host that fills the table by the
//! helpers of `RtTableBuilder` and misses one the code calls would leave a null function pointer
//! on the audio thread; `RtTableBuilder::with_object_shims` fills the slots of its own ranges
//! and refuses a used slot that is still null ([`ObjectView::uses_slot`]).
//!
//! The **program hash** at offset 40 is [`crate::hash::program_hash`] of the pack, the `colibri`
//! version, the layout hash, and the options and shim table of this record:
//! [`ObjectView::check_program`] recomputes it from what the runner has (a
//! [`ProgramId`](crate::hash::ProgramId)) and refuses an object that does not match.
//!
//! A function ([`FN_SIZE`], 32 bytes), in strictly ascending `fn_id` order: `code: u64` (the address of the function,
//! written by the linker), `fn_id: u32`, `line_count: u32`, `name_off: u32`, `name_len: u32`,
//! `lines_off: u32`, `frame: u32` (the size of its stack frame). The name is UTF-8, the source
//! name of the function. The lines are `line_count` `u32`s, ascending: the source line of every
//! place where the function can fault; the `line` of a fault record of that function is one of
//! them (the compiler writes the line into the record, the table is how the main thread checks
//! it and lists the places).
//!
//! A literal ([`LITERAL_SIZE`], 8 bytes): `off: u32`, `len: u32` of its UTF-8 bytes. The table is the
//! text of every `panic("literal")` and `assert(cond, "literal")` message of the compiled call
//! graph, once each, in the order the compiler first met them; the `aux` of a `PANIC` or `ASSERT`
//! fault record ([`Fault`](crate::Fault)) is the index into it, so the main thread can print the
//! message without the audio side ever touching a string. A program with no such message has an
//! empty table. Format 2 added it (format 1 had a header of 80 bytes and no table); a reader
//! refuses another version, so an object and a runtime of different formats never meet.
//!
//! The **activation plan** (format 3) is what `activate` needs to check a processor graph without
//! the program or the compiler: for every class its name and the expectation of each field, the
//! sync handle kinds, the table of implementations of interfaces, and the const table (real-time
//! design 8.3). It is a blob of its own whose format `colibri-vm` owns (`activate::plan`; this
//! crate has no types of the checker), so the runner of a plugin, which is built without the
//! compiler, reads it with the same code as the tests do. This crate checks only that it lies
//! inside the record; the decoder in `colibri-vm` checks everything in it (no length it reads is
//! trusted before it is compared with what is left).
//!
//! The reader here is safe over a byte slice and checks every offset and length, the order of the
//! functions and that every entry names one of them, so that a damaged or hostile blob is an
//! error and never a panic or a wrong lookup; the one `unsafe` is [`ObjectView::from_ptr`], which
//! turns the address of the exported symbol into a slice.

use core::fmt;

use crate::hash::{BuildOptions, HashMismatch, OPTIONS_LEN, ProgramId, check_program_hash};
use crate::{BudgetHint, RtShim, ShimTy};

/// The symbol of the blob.
pub const SYM_OBJECT: &str = "colibri_object";
/// The symbol of the layout numbers (the bytes `Layout::to_bytes` makes).
pub const SYM_LAYOUT: &str = "colibri_layout";
/// The symbol of the layout hash (a little-endian `u64`).
pub const SYM_LAYOUT_HASH: &str = "colibri_layout_hash";
/// The symbol of the program hash.
pub const SYM_PROGRAM_HASH: &str = "colibri_program_hash";
/// Every symbol an object exports, and no other (the build's gate checks it).
pub const EXPORTED_SYMBOLS: [&str; 4] = [SYM_OBJECT, SYM_LAYOUT, SYM_LAYOUT_HASH, SYM_PROGRAM_HASH];

/// The version of the format of the blob.
///
/// 4: the build options the object was made with (header offset 96), and a loop budget hint in
/// every entry.
///
/// 5: the shim table (header offset 104), which the program hash covers, and the cap of every
/// entry's budget (`max`, the entry is 48 bytes).
///
/// 6: the mask of the fixed slots of the run-time table that the code calls (header offset 112).
pub const OBJECT_ABI: u32 = 6;
/// The first eight bytes of the blob.
pub const MAGIC: [u8; 8] = *b"COLIBRIO";
/// The size of the header.
pub const HEADER_SIZE: usize = 120;
/// The size of the fixed-slot mask: `slot::HOST` bits.
pub const SLOT_MASK_LEN: usize = 32;
/// The words of a fixed-slot mask (see [`SLOT_MASK_LEN`]).
pub const SLOT_MASK_WORDS: usize = SLOT_MASK_LEN / 8;
const _: () = assert!(SLOT_MASK_LEN * 8 == crate::slot::HOST as usize);
/// The size of an entry.
pub const ENTRY_SIZE: usize = 48;
/// The size of a function record.
pub const FN_SIZE: usize = 32;
/// The size of a literal's record.
pub const LITERAL_SIZE: usize = 8;
/// The size of the program hash (design 7.2): the build computes a 32-byte hash.
pub const PROGRAM_HASH_LEN: usize = 32;

/// Why a blob is not one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ObjectError {
    /// The blob is shorter than a header, or does not start with [`MAGIC`].
    NotABlob,
    /// The format version of the blob is not [`OBJECT_ABI`].
    Abi { found: u32 },
    /// A table or a string lies outside the blob, or `total_len` is not the slice's.
    Malformed(&'static str),
}

impl fmt::Display for ObjectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ObjectError::NotABlob => f.write_str("not a colibri object record"),
            ObjectError::Abi { found } => write!(
                f,
                "the object record has format {found}, this runtime reads {OBJECT_ABI}"
            ),
            ObjectError::Malformed(what) => write!(f, "malformed object record: {what}"),
        }
    }
}

/// One entry of the object's entry table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub key: u64,
    pub role: u32,
    pub fn_id: u32,
    /// The loop budget of one call of this entry (design 7.4.4).
    pub budget: BudgetHint,
}

/// One compiled function of the object.
#[derive(Clone, Copy, Debug)]
pub struct FnRecord<'a> {
    /// The address of the function: zero in an object that is not linked.
    pub code: u64,
    pub fn_id: u32,
    pub name: &'a str,
    /// The stack frame of the function, in bytes.
    pub frame: u32,
    lines: &'a [u8],
}

impl FnRecord<'_> {
    /// The source lines of the places where the function can fault, ascending.
    pub fn lines(&self) -> impl Iterator<Item = u32> + '_ {
        self.lines
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
    }
}

/// One shim of the shim table: host shim number `index`, which slot [`ShimRecord::slot`] of the
/// table holds, of the host function `name` (`module.name`) with the signature the code calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShimRecord<'a> {
    pub index: u32,
    pub name: &'a str,
    params: &'a [u8],
    pub ret: ShimTy,
}

impl ShimRecord<'_> {
    /// The slot of the table: `slot::HOST + index` (the table's parse checked that it fits).
    pub fn slot(&self) -> u32 {
        crate::slot::HOST + self.index
    }

    /// The parameter kinds, in order.
    pub fn params(&self) -> impl Iterator<Item = ShimTy> + '_ {
        self.params
            .iter()
            .map(|c| ShimTy::from_code(*c).unwrap_or(ShimTy::Unit))
    }

    /// Whether `params -> ret` is the signature the code calls.
    pub fn is(&self, params: &[ShimTy], ret: ShimTy) -> bool {
        self.ret == ret
            && self.params.len() == params.len()
            && self.params.iter().zip(params).all(|(c, p)| *c == p.code())
    }
}

fn write_sig(
    f: &mut fmt::Formatter<'_>,
    params: impl Iterator<Item = ShimTy>,
    ret: ShimTy,
) -> fmt::Result {
    f.write_str("fn(")?;
    for (i, p) in params.enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        write!(f, "{p:?}")?;
    }
    write!(f, ") -> {ret:?}")
}

/// Why the host's shims are not the ones an object calls ([`ObjectView::check_shims`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShimMismatch<'a> {
    /// The host has no shim for a function the object calls.
    Missing(ShimRecord<'a>),
    /// The host's shim has a null function pointer.
    Null(ShimRecord<'a>),
    /// The host's shim has another signature than the one the code was compiled against.
    Signature {
        wanted: ShimRecord<'a>,
        got: (&'static [ShimTy], ShimTy),
    },
}

impl fmt::Display for ShimMismatch<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ShimMismatch::Missing(s) => write!(
                f,
                "the object calls the host function `{}` (shim {}, slot {}) and the host has no \
                 shim for it",
                s.name,
                s.index,
                s.slot()
            ),
            ShimMismatch::Null(s) => write!(
                f,
                "the host's shim for `{}` (shim {}, slot {}) is a null function pointer",
                s.name,
                s.index,
                s.slot()
            ),
            ShimMismatch::Signature { wanted, got } => {
                write!(
                    f,
                    "the object calls the host function `{}` as `",
                    wanted.name
                )?;
                write_sig(f, wanted.params(), wanted.ret)?;
                write!(
                    f,
                    "` (shim {}, slot {}), and the host's shim is `",
                    wanted.index,
                    wanted.slot()
                )?;
                write_sig(f, got.0.iter().copied(), got.1)?;
                f.write_str("`: the program was built against another interface")
            }
        }
    }
}

/// The shims of a table that [`check_shim_table`] accepted, in order.
#[derive(Clone, Debug)]
struct Shims<'a> {
    rest: &'a [u8],
    index: u32,
    left: u32,
}

impl<'a> Iterator for Shims<'a> {
    type Item = ShimRecord<'a>;

    fn next(&mut self) -> Option<ShimRecord<'a>> {
        if self.left == 0 {
            return None;
        }
        let (rec, rest) = next_shim(self.rest, self.index).ok()?;
        self.rest = rest;
        self.index += 1;
        self.left -= 1;
        Some(rec)
    }
}

/// One shim at the start of `b`, and the bytes after it.
fn next_shim(b: &[u8], index: u32) -> Result<(ShimRecord<'_>, &[u8]), &'static str> {
    const SHORT: &str = "the shim table is cut short";
    let name_len = b.get(..4).ok_or(SHORT)?;
    let name_len = u32_at(name_len, 0) as usize;
    let b = &b[4..];
    let name = b.get(..name_len).ok_or(SHORT)?;
    let name = core::str::from_utf8(name).map_err(|_| "a shim's name is not UTF-8")?;
    if name.is_empty() {
        return Err("a shim has no name");
    }
    let b = &b[name_len..];
    let (&ret, b) = b.split_first().ok_or(SHORT)?;
    let ret = ShimTy::from_code(ret).ok_or("a shim's result kind is not one")?;
    let (&n, b) = b.split_first().ok_or(SHORT)?;
    let params = b.get(..usize::from(n)).ok_or(SHORT)?;
    if params.iter().any(|c| ShimTy::from_code(*c).is_none()) {
        return Err("a shim's parameter kind is not one");
    }
    let rec = ShimRecord {
        index,
        name,
        params,
        ret,
    };
    Ok((rec, &b[usize::from(n)..]))
}

/// Checks a shim table (the module documentation has its format): the number of shims, or why
/// it is not one.
pub fn check_shim_table(table: &[u8]) -> Result<u32, &'static str> {
    let count = table.get(..4).ok_or("the shim table is cut short")?;
    let count = u32_at(count, 0);
    if count > u32::MAX - crate::slot::HOST {
        return Err("the shim table has more shims than the table has slots");
    }
    let mut rest = &table[4..];
    for i in 0..count {
        rest = next_shim(rest, i)?.1;
    }
    if !rest.is_empty() {
        return Err("the shim table has bytes after its last shim");
    }
    Ok(count)
}

/// A checked view of a blob.
#[derive(Clone, Copy, Debug)]
pub struct ObjectView<'a> {
    bytes: &'a [u8],
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    let mut w = [0u8; 8];
    w.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(w)
}

impl<'a> ObjectView<'a> {
    /// Checks `bytes` (exactly the blob) and makes a view.
    pub fn parse(bytes: &'a [u8]) -> Result<ObjectView<'a>, ObjectError> {
        if bytes.len() < HEADER_SIZE || bytes[..8] != MAGIC {
            return Err(ObjectError::NotABlob);
        }
        let abi = u32_at(bytes, 8);
        if abi != OBJECT_ABI {
            return Err(ObjectError::Abi { found: abi });
        }
        if u64_at(bytes, 16) != bytes.len() as u64 {
            return Err(ObjectError::Malformed("total_len is not the blob's size"));
        }
        let v = ObjectView { bytes };
        v.range(32, 1, "layout")?;
        let (_, hash_len) = v.range(40, 1, "program hash")?;
        if hash_len != PROGRAM_HASH_LEN {
            return Err(ObjectError::Malformed("the program hash is not 32 bytes"));
        }
        v.range(48, ENTRY_SIZE, "entries")?;
        v.range(88, 1, "activation plan")?;
        let (_, options_len) = v.range(96, 1, "build options")?;
        if options_len != OPTIONS_LEN {
            return Err(ObjectError::Malformed("the build options are not 48 bytes"));
        }
        v.range(104, 1, "shim table")?;
        let (_, mask_len) = v.range(112, 1, "slot mask")?;
        if mask_len != SLOT_MASK_LEN {
            return Err(ObjectError::Malformed("the slot mask is not 32 bytes"));
        }
        check_shim_table(v.shim_table()).map_err(ObjectError::Malformed)?;
        let (lit_off, lit_n) = v.range(80, LITERAL_SIZE, "literals")?;
        for i in 0..lit_n {
            let at = lit_off + i * LITERAL_SIZE;
            let text = v.slice(
                u32_at(bytes, at) as usize,
                u32_at(bytes, at + 4) as usize,
                "a literal",
            )?;
            if core::str::from_utf8(text).is_err() {
                return Err(ObjectError::Malformed("a literal is not UTF-8"));
            }
        }
        let (off, n) = v.range(56, FN_SIZE, "functions")?;
        let mut last_id = None;
        for i in 0..n {
            let at = off + i * FN_SIZE;
            let name = (
                u32_at(bytes, at + 16) as usize,
                u32_at(bytes, at + 20) as usize,
            );
            let lines = (
                u32_at(bytes, at + 24) as usize,
                u32_at(bytes, at + 12) as usize,
            );
            v.slice(name.0, name.1, "a function name")?;
            v.slice(lines.0, lines.1.saturating_mul(4), "a line table")?;
            if core::str::from_utf8(&bytes[name.0..name.0 + name.1]).is_err() {
                return Err(ObjectError::Malformed("a function name is not UTF-8"));
            }
            // `function` is a binary search over this order.
            let id = u32_at(bytes, at + 8);
            if last_id.is_some_and(|last| last >= id) {
                return Err(ObjectError::Malformed(
                    "the functions are not in ascending fn_id order",
                ));
            }
            last_id = Some(id);
        }
        if v.entries().any(|e| v.function(e.fn_id).is_none()) {
            return Err(ObjectError::Malformed(
                "an entry names a function the record does not have",
            ));
        }
        let budgeted = v.options().is_some_and(|o| o.budget);
        for e in v.entries() {
            let b = e.budget;
            if b.base > b.max || b.per_frame > b.max || b.per_event > b.max {
                return Err(ObjectError::Malformed("an entry's budget is over its cap"));
            }
            if budgeted && b.max >= i64::MAX as u64 {
                return Err(ObjectError::Malformed(
                    "an entry of an object built with the budget has no cap",
                ));
            }
        }
        Ok(v)
    }

    /// The blob at `ptr` (the address of the symbol [`SYM_OBJECT`]), whose `total_len` is read
    /// from its header, then checked as [`ObjectView::parse`] does.
    ///
    /// # Safety
    /// `ptr` must be the address of a blob that is at least [`HEADER_SIZE`] bytes and has
    /// `total_len` readable bytes, alive and unchanged for `'a`: the symbol of an object that
    /// was linked into the running image.
    pub unsafe fn from_ptr(ptr: *const u8) -> Result<ObjectView<'a>, ObjectError> {
        // SAFETY: the caller promises a header's worth of bytes.
        let head = unsafe { core::slice::from_raw_parts(ptr, HEADER_SIZE) };
        if head[..8] != MAGIC {
            return Err(ObjectError::NotABlob);
        }
        let total = u64_at(head, 16);
        let total = usize::try_from(total).map_err(|_| ObjectError::Malformed("total_len"))?;
        if total < HEADER_SIZE {
            return Err(ObjectError::Malformed("total_len is under the header"));
        }
        // No object is that large, and `from_raw_parts` requires it.
        if total > isize::MAX as usize {
            return Err(ObjectError::Malformed("total_len"));
        }
        // SAFETY: the caller promises `total_len` readable bytes.
        ObjectView::parse(unsafe { core::slice::from_raw_parts(ptr, total) })
    }

    /// The blob this view reads (what [`ObjectView::parse`] was given), for the calls that take
    /// the record as bytes (`Vm::activate_object`).
    pub fn as_bytes(&self) -> &'a [u8] {
        self.bytes
    }

    fn slice(&self, off: usize, len: usize, what: &'static str) -> Result<&'a [u8], ObjectError> {
        off.checked_add(len)
            .and_then(|end| self.bytes.get(off..end))
            .ok_or(ObjectError::Malformed(what))
    }

    /// A table whose offset and count are at `at` of the header, with records of `size` bytes.
    fn range(
        &self,
        at: usize,
        size: usize,
        what: &'static str,
    ) -> Result<(usize, usize), ObjectError> {
        let (off, n) = (
            u32_at(self.bytes, at) as usize,
            u32_at(self.bytes, at + 4) as usize,
        );
        self.slice(off, n.saturating_mul(size), what)?;
        Ok((off, n))
    }

    /// The version of the format.
    pub fn abi(&self) -> u32 {
        u32_at(self.bytes, 8)
    }

    /// The `IOBLOCK_ABI` the code was compiled against.
    pub fn io_abi(&self) -> u32 {
        u32_at(self.bytes, 12)
    }

    pub fn layout_hash(&self) -> u64 {
        u64_at(self.bytes, 24)
    }

    /// The layout numbers, as `Layout::to_bytes` encoded them.
    pub fn layout_bytes(&self) -> &'a [u8] {
        let (off, n) = (
            u32_at(self.bytes, 32) as usize,
            u32_at(self.bytes, 36) as usize,
        );
        &self.bytes[off..off + n]
    }

    /// The program hash (`parse` checked that it is [`PROGRAM_HASH_LEN`] bytes).
    pub fn program_hash(&self) -> &'a [u8; PROGRAM_HASH_LEN] {
        let off = u32_at(self.bytes, 40) as usize;
        self.bytes[off..off + PROGRAM_HASH_LEN]
            .try_into()
            .unwrap_or(&[0; PROGRAM_HASH_LEN])
    }

    /// The build options the object was made with, as the 48 bytes the hash covers
    /// (`parse` checked the length).
    pub fn options_bytes(&self) -> &'a [u8] {
        let (off, n) = (
            u32_at(self.bytes, 96) as usize,
            u32_at(self.bytes, 100) as usize,
        );
        &self.bytes[off..off + n]
    }

    /// The build options, decoded; `None` if they are not in a format this crate reads.
    pub fn options(&self) -> Option<BuildOptions> {
        BuildOptions::decode(self.options_bytes())
    }

    /// The shim table, as the bytes the hash covers (`parse` checked them).
    pub fn shim_table(&self) -> &'a [u8] {
        let (off, n) = (
            u32_at(self.bytes, 104) as usize,
            u32_at(self.bytes, 108) as usize,
        );
        &self.bytes[off..off + n]
    }

    /// The mask of the fixed slots (`0..slot::HOST`) the code calls, as [`SLOT_MASK_WORDS`] words:
    /// slot `n` is bit `n % 64` of word `n / 64`.
    pub fn slot_mask(&self) -> [u64; SLOT_MASK_WORDS] {
        let off = u32_at(self.bytes, 112) as usize;
        core::array::from_fn(|i| u64_at(self.bytes, off + i * 8))
    }

    /// Whether the code calls the fixed slot `slot` (false for a host slot, which the shim table
    /// covers).
    pub fn uses_slot(&self, slot: u32) -> bool {
        slot < crate::slot::HOST && (self.slot_mask()[slot as usize / 64] >> (slot % 64)) & 1 == 1
    }

    /// How many host shims the code calls.
    pub fn shim_count(&self) -> usize {
        self.shim_table()
            .get(..4)
            .map_or(0, |c| u32_at(c, 0) as usize)
    }

    /// The host shims the code calls, by shim number: what the host slots of the table must hold.
    pub fn shims(&self) -> impl Iterator<Item = ShimRecord<'a>> + 'a {
        let table = self.shim_table();
        Shims {
            rest: table.get(4..).unwrap_or(&[]),
            index: 0,
            left: self.shim_count() as u32,
        }
    }

    /// Checks the host's shims against the shim table: `shim_of` is asked for each function the
    /// code calls by its `module.name`, and must give a shim with a function pointer and the
    /// signature the code was compiled against. The first that is missing or differs is the
    /// error. A record with no shims needs none.
    pub fn check_shims(
        &self,
        shim_of: &dyn Fn(&str) -> Option<RtShim>,
    ) -> Result<(), ShimMismatch<'a>> {
        for s in self.shims() {
            let Some(shim) = shim_of(s.name) else {
                return Err(ShimMismatch::Missing(s));
            };
            if !s.is(shim.params, shim.ret) {
                return Err(ShimMismatch::Signature {
                    wanted: s,
                    got: (shim.params, shim.ret),
                });
            }
            if shim.ptr.is_null() {
                return Err(ShimMismatch::Null(s));
            }
        }
        Ok(())
    }

    /// Checks the recorded program hash against the one computed from `id` (the pack, version and
    /// layout this runner has) and this record's own options and shim table. `allow_hook_mode`
    /// is for the test host of the sanitizer: a production runner passes `false`.
    pub fn check_program(
        &self,
        id: &ProgramId<'_>,
        allow_hook_mode: bool,
    ) -> Result<(), HashMismatch> {
        check_program_hash(
            self.program_hash(),
            self.options_bytes(),
            self.shim_table(),
            id,
            allow_hook_mode,
        )
    }

    /// The static stack bound of the entries, in bytes.
    pub fn stack_bound(&self) -> u64 {
        u64_at(self.bytes, 64)
    }

    /// The largest frame of any function, in bytes.
    pub fn largest_frame(&self) -> u64 {
        u64_at(self.bytes, 72)
    }

    /// The number of literals of `panic` and `assert` messages.
    pub fn literal_count(&self) -> usize {
        u32_at(self.bytes, 84) as usize
    }

    /// The `i`th literal (the `aux` of a `PANIC` or `ASSERT` fault).
    pub fn literal(&self, i: usize) -> Option<&'a str> {
        if i >= self.literal_count() {
            return None;
        }
        let at = u32_at(self.bytes, 80) as usize + i * LITERAL_SIZE;
        let off = u32_at(self.bytes, at) as usize;
        let len = u32_at(self.bytes, at + 4) as usize;
        // `parse` checked the range and that it is UTF-8.
        core::str::from_utf8(&self.bytes[off..off + len]).ok()
    }

    /// Every literal, in index order.
    pub fn literals(&self) -> impl Iterator<Item = &'a str> + '_ {
        (0..self.literal_count()).filter_map(|i| self.literal(i))
    }

    /// The activation plan: the bytes `activate::plan` of `colibri-vm` decodes (`parse` checked
    /// that they lie inside the record).
    pub fn plan(&self) -> &'a [u8] {
        let (off, n) = (
            u32_at(self.bytes, 88) as usize,
            u32_at(self.bytes, 92) as usize,
        );
        &self.bytes[off..off + n]
    }

    pub fn entry_count(&self) -> usize {
        u32_at(self.bytes, 52) as usize
    }

    /// The entries, in the order the build gave.
    pub fn entries(&self) -> impl Iterator<Item = Entry> + 'a {
        let bytes = self.bytes;
        let off = u32_at(bytes, 48) as usize;
        (0..self.entry_count()).map(move |i| {
            let at = off + i * ENTRY_SIZE;
            Entry {
                key: u64_at(bytes, at),
                role: u32_at(bytes, at + 8),
                fn_id: u32_at(bytes, at + 12),
                budget: BudgetHint {
                    base: u64_at(bytes, at + 16),
                    per_frame: u64_at(bytes, at + 24),
                    per_event: u64_at(bytes, at + 32),
                    max: u64_at(bytes, at + 40),
                },
            }
        })
    }

    /// The entry with this key and role.
    pub fn entry(&self, key: u64, role: u32) -> Option<Entry> {
        self.entries().find(|e| e.key == key && e.role == role)
    }

    pub fn fn_count(&self) -> usize {
        u32_at(self.bytes, 60) as usize
    }

    /// The `i`th function record (in `fn_id` order).
    pub fn fn_at(&self, i: usize) -> Option<FnRecord<'a>> {
        if i >= self.fn_count() {
            return None;
        }
        let bytes = self.bytes;
        let at = u32_at(bytes, 56) as usize + i * FN_SIZE;
        let name_off = u32_at(bytes, at + 16) as usize;
        let name_len = u32_at(bytes, at + 20) as usize;
        let lines_off = u32_at(bytes, at + 24) as usize;
        let line_count = u32_at(bytes, at + 12) as usize;
        Some(FnRecord {
            code: u64_at(bytes, at),
            fn_id: u32_at(bytes, at + 8),
            // `parse` checked the range and that it is UTF-8.
            name: core::str::from_utf8(&bytes[name_off..name_off + name_len]).unwrap_or(""),
            frame: u32_at(bytes, at + 28),
            lines: &bytes[lines_off..lines_off + line_count * 4],
        })
    }

    /// Every function record, in `fn_id` order.
    pub fn fns(&self) -> impl Iterator<Item = FnRecord<'a>> + '_ {
        (0..self.fn_count()).filter_map(|i| self.fn_at(i))
    }

    /// The record of function `fn_id` (a binary search: the table is in `fn_id` order).
    pub fn function(&self, fn_id: u32) -> Option<FnRecord<'a>> {
        let (mut lo, mut hi) = (0, self.fn_count());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let r = self.fn_at(mid)?;
            match r.fn_id.cmp(&fn_id) {
                core::cmp::Ordering::Less => lo = mid + 1,
                core::cmp::Ordering::Greater => hi = mid,
                core::cmp::Ordering::Equal => return Some(r),
            }
        }
        None
    }

    /// The offset in the blob of the code slot of the `i`th function (what the object's
    /// relocations target).
    pub fn code_slot_offset(&self, i: usize) -> usize {
        u32_at(self.bytes, 56) as usize + i * FN_SIZE
    }
}

#[cfg(feature = "rt")]
pub use build::{BlobFn, BlobParts, ShimSpec, build_blob, encode_shim_table};

/// The writer of the blob (feature `rt`, which has `alloc`): the one place that knows the offsets.
#[cfg(feature = "rt")]
mod build {
    use alloc::string::String;
    use alloc::vec::Vec;

    use super::{
        ENTRY_SIZE, Entry, FN_SIZE, HEADER_SIZE, LITERAL_SIZE, MAGIC, OBJECT_ABI, OPTIONS_LEN,
        PROGRAM_HASH_LEN, SLOT_MASK_LEN, check_shim_table,
    };
    use crate::ShimTy;

    /// One host shim the code calls, for [`encode_shim_table`]: shim number `i` is the `i`th.
    #[derive(Clone, Copy, Debug)]
    pub struct ShimSpec<'a> {
        /// `module.name`.
        pub name: &'a str,
        pub params: &'a [ShimTy],
        pub ret: ShimTy,
    }

    /// The shim table of `shims` (the module documentation has the format), the bytes the record
    /// holds and the program hash covers. `Err` for a shim with no name or more than 255
    /// parameters, or a table too long for the format.
    pub fn encode_shim_table(shims: &[ShimSpec<'_>]) -> Result<Vec<u8>, &'static str> {
        let count = u32::try_from(shims.len()).map_err(|_| "too many shims")?;
        let mut b = Vec::new();
        b.extend_from_slice(&count.to_le_bytes());
        for s in shims {
            if s.name.is_empty() {
                return Err("a shim has no name");
            }
            let len = u32::try_from(s.name.len()).map_err(|_| "a shim's name is too long")?;
            let n = u8::try_from(s.params.len()).map_err(|_| "a shim has over 255 parameters")?;
            b.extend_from_slice(&len.to_le_bytes());
            b.extend_from_slice(s.name.as_bytes());
            b.push(s.ret.code());
            b.push(n);
            b.extend(s.params.iter().map(|p| p.code()));
        }
        check_shim_table(&b)?;
        Ok(b)
    }

    /// One function of the blob.
    pub struct BlobFn {
        pub fn_id: u32,
        pub name: String,
        /// The source lines of its fault sites; the writer sorts and deduplicates them.
        pub lines: Vec<u32>,
        pub frame: u32,
    }

    /// What the blob holds.
    pub struct BlobParts<'a> {
        pub layout_hash: u64,
        pub layout: &'a [u8],
        pub program_hash: &'a [u8; PROGRAM_HASH_LEN],
        /// Each names one of `fns` (the writer checks).
        pub entries: &'a [Entry],
        /// In ascending `fn_id` order, no duplicates (the writer checks).
        pub fns: &'a [BlobFn],
        pub stack_bound: u64,
        pub largest_frame: u64,
        /// The build options, [`BuildOptions::encode`](crate::hash::BuildOptions::encode).
        pub options: &'a [u8; OPTIONS_LEN],
        /// The messages of `panic` and `assert`, by the index the fault's `aux` carries.
        pub literals: &'a [String],
        /// The activation plan (format 3), opaque to this crate.
        pub plan: &'a [u8],
        /// The shim table ([`encode_shim_table`], format 5).
        pub shims: &'a [u8],
        /// The fixed slots the code calls (format 6; the module documentation has the layout).
        pub slots: [u64; super::SLOT_MASK_WORDS],
    }

    fn align(v: &mut Vec<u8>, to: usize) {
        while !v.len().is_multiple_of(to) {
            v.push(0);
        }
    }

    fn put32(v: &mut [u8], at: usize, x: u32) {
        v[at..at + 4].copy_from_slice(&x.to_le_bytes());
    }

    /// The blob, and the offset of each function's code slot in it (in the order of `fns`), for
    /// the relocations that fill them. `Err` if a part does not fit the format's `u32`s, the
    /// functions are not in ascending `fn_id` order or an entry names no function of them.
    pub fn build_blob(parts: &BlobParts<'_>) -> Result<(Vec<u8>, Vec<usize>), &'static str> {
        if parts.fns.windows(2).any(|w| w[0].fn_id >= w[1].fn_id) {
            return Err("the functions must be in ascending fn_id order");
        }
        if parts.entries.iter().any(|e| {
            parts
                .fns
                .binary_search_by_key(&e.fn_id, |f| f.fn_id)
                .is_err()
        }) {
            return Err("an entry names a function the record does not have");
        }
        check_shim_table(parts.shims)?;
        let mut b = alloc::vec![0u8; HEADER_SIZE];
        let at =
            |v: &Vec<u8>| u32::try_from(v.len()).map_err(|_| "the object record is over 4 GiB");
        let len32 = |n: usize| u32::try_from(n).map_err(|_| "a table of the record is too long");
        let layout_off = at(&b)?;
        b.extend_from_slice(parts.layout);
        align(&mut b, 8);
        let hash_off = at(&b)?;
        b.extend_from_slice(parts.program_hash.as_slice());
        align(&mut b, 8);
        let options_off = at(&b)?;
        b.extend_from_slice(parts.options);
        align(&mut b, 8);
        let entries_off = at(&b)?;
        for e in parts.entries {
            b.extend_from_slice(&e.key.to_le_bytes());
            b.extend_from_slice(&e.role.to_le_bytes());
            b.extend_from_slice(&e.fn_id.to_le_bytes());
            b.extend_from_slice(&e.budget.base.to_le_bytes());
            b.extend_from_slice(&e.budget.per_frame.to_le_bytes());
            b.extend_from_slice(&e.budget.per_event.to_le_bytes());
            b.extend_from_slice(&e.budget.max.to_le_bytes());
        }
        debug_assert_eq!(
            b.len(),
            entries_off as usize + parts.entries.len() * ENTRY_SIZE
        );
        align(&mut b, 8);
        let fns_off = at(&b)?;
        let mut slots = Vec::new();
        b.resize(b.len() + parts.fns.len() * FN_SIZE, 0);
        for i in 0..parts.fns.len() {
            slots.push(fns_off as usize + i * FN_SIZE);
        }
        // Lines, then names, filling the function records as they go.
        for (i, f) in parts.fns.iter().enumerate() {
            let mut lines = f.lines.clone();
            lines.sort_unstable();
            lines.dedup();
            let lines_off = at(&b)?;
            for l in &lines {
                b.extend_from_slice(&l.to_le_bytes());
            }
            let name_off = at(&b)?;
            b.extend_from_slice(f.name.as_bytes());
            align(&mut b, 4);
            let rec = fns_off as usize + i * FN_SIZE;
            put32(&mut b, rec + 8, f.fn_id);
            put32(&mut b, rec + 12, len32(lines.len())?);
            put32(&mut b, rec + 16, name_off);
            put32(&mut b, rec + 20, len32(f.name.len())?);
            put32(&mut b, rec + 24, lines_off);
            put32(&mut b, rec + 28, f.frame);
        }
        align(&mut b, 8);
        // The literals: the table of records, then the texts.
        let literals_off = at(&b)?;
        b.resize(b.len() + parts.literals.len() * LITERAL_SIZE, 0);
        for (i, text) in parts.literals.iter().enumerate() {
            let off = at(&b)?;
            b.extend_from_slice(text.as_bytes());
            let rec = literals_off as usize + i * LITERAL_SIZE;
            put32(&mut b, rec, off);
            put32(&mut b, rec + 4, len32(text.len())?);
        }
        align(&mut b, 8);
        let plan_off = at(&b)?;
        b.extend_from_slice(parts.plan);
        align(&mut b, 8);
        let shims_off = at(&b)?;
        b.extend_from_slice(parts.shims);
        align(&mut b, 8);
        let slots_off = at(&b)?;
        for w in parts.slots {
            b.extend_from_slice(&w.to_le_bytes());
        }
        let total = b.len() as u64;
        b[..8].copy_from_slice(&MAGIC);
        put32(&mut b, 8, OBJECT_ABI);
        put32(&mut b, 12, crate::IOBLOCK_ABI);
        b[16..24].copy_from_slice(&total.to_le_bytes());
        b[24..32].copy_from_slice(&parts.layout_hash.to_le_bytes());
        put32(&mut b, 32, layout_off);
        put32(&mut b, 36, len32(parts.layout.len())?);
        put32(&mut b, 40, hash_off);
        put32(&mut b, 44, len32(parts.program_hash.len())?);
        put32(&mut b, 48, entries_off);
        put32(&mut b, 52, len32(parts.entries.len())?);
        put32(&mut b, 56, fns_off);
        put32(&mut b, 60, len32(parts.fns.len())?);
        b[64..72].copy_from_slice(&parts.stack_bound.to_le_bytes());
        b[72..80].copy_from_slice(&parts.largest_frame.to_le_bytes());
        put32(&mut b, 80, literals_off);
        put32(&mut b, 84, len32(parts.literals.len())?);
        put32(&mut b, 88, plan_off);
        put32(&mut b, 92, len32(parts.plan.len())?);
        put32(&mut b, 96, options_off);
        put32(&mut b, 100, len32(parts.options.len())?);
        put32(&mut b, 104, shims_off);
        put32(&mut b, 108, len32(parts.shims.len())?);
        put32(&mut b, 112, slots_off);
        put32(&mut b, 116, len32(SLOT_MASK_LEN)?);
        Ok((b, slots))
    }
}

#[cfg(all(test, feature = "rt"))]
mod tests {
    use alloc::string::ToString;
    use alloc::vec;
    use alloc::vec::Vec;

    use super::*;
    use crate::hash::{BuildOptions, program_hash};

    /// Two shims: `host.gain` `fn(Float) -> Float` and `host.note` `fn(Int, Bool) -> Unit`.
    fn shim_table() -> Vec<u8> {
        encode_shim_table(&[
            ShimSpec {
                name: "host.gain",
                params: &[ShimTy::Float],
                ret: ShimTy::Float,
            },
            ShimSpec {
                name: "host.note",
                params: &[ShimTy::Int, ShimTy::Bool],
                ret: ShimTy::Unit,
            },
        ])
        .unwrap()
    }

    const OPTIONS: [u8; OPTIONS_LEN] = {
        let mut o = [0u8; OPTIONS_LEN];
        o[0] = 1;
        o[1] = 3;
        o
    };

    /// A mask of these fixed slots.
    fn mask_of(slots: &[u32]) -> [u64; SLOT_MASK_WORDS] {
        let mut m = [0u64; SLOT_MASK_WORDS];
        for s in slots {
            m[*s as usize / 64] |= 1 << (s % 64);
        }
        m
    }

    /// The slots `sample` says its code calls: `sin`, `buf_fill` and `str_eq`.
    const SAMPLE_SLOTS: [u64; SLOT_MASK_WORDS] = [
        1 << crate::slot::SIN,
        1 << (crate::slot::BUF_FILL - 64),
        0,
        1 << (crate::slot::STR_EQ - 192),
    ];

    /// A record with no shims that calls `used` of the fixed slots.
    fn blob_calling(used: &[u32]) -> Vec<u8> {
        let fns = [BlobFn {
            fn_id: 1,
            name: "f".to_string(),
            lines: vec![],
            frame: 0,
        }];
        build_blob(&BlobParts {
            layout_hash: 0,
            layout: &[],
            program_hash: &[0; PROGRAM_HASH_LEN],
            entries: &[],
            fns: &fns,
            stack_bound: 0,
            largest_frame: 0,
            options: &OPTIONS,
            literals: &[],
            plan: &[],
            shims: &[0; 4],
            slots: mask_of(used),
        })
        .unwrap()
        .0
    }

    fn sample() -> (Vec<u8>, Vec<usize>) {
        let fns = vec![
            BlobFn {
                fn_id: 2,
                name: "alpha".to_string(),
                lines: vec![9, 3, 9],
                frame: 48,
            },
            BlobFn {
                fn_id: 7,
                name: "Béta.process".to_string(),
                lines: vec![],
                frame: 16,
            },
            BlobFn {
                fn_id: 40,
                name: "gamma".to_string(),
                lines: vec![12],
                frame: 64,
            },
        ];
        let entries = [
            Entry {
                key: 0xdead_beef_0000_0001,
                role: 1,
                fn_id: 7,
                budget: BudgetHint {
                    base: 1000,
                    per_frame: 11,
                    per_event: 222,
                    max: 1 << 32,
                },
            },
            Entry {
                key: 0xdead_beef_0000_0001,
                role: 2,
                fn_id: 40,
                budget: BudgetHint {
                    base: 1 << 32,
                    per_frame: 0,
                    per_event: 0,
                    max: 1 << 32,
                },
            },
        ];
        let shims = shim_table();
        build_blob(&BlobParts {
            layout_hash: 0x1122_3344_5566_7788,
            layout: b"layout-bytes",
            program_hash: &[0xab; 32],
            entries: &entries,
            fns: &fns,
            stack_bound: 1234,
            largest_frame: 64,
            options: &OPTIONS,
            literals: &[
                "negative".to_string(),
                "".to_string(),
                "Béta ≠ α".to_string(),
            ],
            plan: b"plan-bytes",
            shims: &shims,
            slots: SAMPLE_SLOTS,
        })
        .unwrap()
    }

    #[test]
    fn a_blob_reads_back_as_it_was_written() {
        let (blob, slots) = sample();
        let v = ObjectView::parse(&blob).unwrap();
        assert_eq!((v.abi(), v.io_abi()), (OBJECT_ABI, crate::IOBLOCK_ABI));
        assert_eq!(v.layout_hash(), 0x1122_3344_5566_7788);
        assert_eq!(v.layout_bytes(), b"layout-bytes");
        assert_eq!(v.program_hash(), &[0xab; 32]);
        assert_eq!((v.stack_bound(), v.largest_frame()), (1234, 64));
        assert_eq!(v.plan(), b"plan-bytes");
        // The literals read back in order, the empty one and the non-ASCII one included.
        assert_eq!(v.literal_count(), 3);
        assert_eq!(
            v.literals().collect::<Vec<_>>(),
            ["negative", "", "Béta ≠ α"]
        );
        assert_eq!(v.literal(2), Some("Béta ≠ α"));
        assert_eq!(v.literal(3), None);
        assert_eq!(v.entries().count(), 2);
        assert_eq!(v.entry(0xdead_beef_0000_0001, 2).unwrap().fn_id, 40);
        // The budget hints are the entries' own, and the options are the 48 bytes given.
        assert_eq!(
            v.entry(0xdead_beef_0000_0001, 1).unwrap().budget,
            BudgetHint {
                base: 1000,
                per_frame: 11,
                per_event: 222,
                max: 1 << 32,
            }
        );
        assert_eq!(
            v.entry(0xdead_beef_0000_0001, 2)
                .unwrap()
                .budget
                .for_call(u32::MAX, u32::MAX),
            1 << 32
        );
        // The shims read back by number, with their slots and signatures, and the table is the
        // bytes it was given.
        assert_eq!(v.shim_table(), &shim_table()[..]);
        assert_eq!(v.shim_count(), 2);
        let shims: Vec<ShimRecord<'_>> = v.shims().collect();
        assert_eq!((shims[0].index, shims[0].name), (0, "host.gain"));
        assert_eq!((shims[1].index, shims[1].name), (1, "host.note"));
        assert_eq!(
            (shims[0].slot(), shims[1].slot()),
            (crate::slot::HOST, crate::slot::HOST + 1)
        );
        assert!(shims[0].is(&[ShimTy::Float], ShimTy::Float));
        assert!(shims[1].is(&[ShimTy::Int, ShimTy::Bool], ShimTy::Unit));
        assert!(!shims[1].is(&[ShimTy::Int], ShimTy::Unit));
        assert_eq!(
            shims[1].params().collect::<Vec<_>>(),
            [ShimTy::Int, ShimTy::Bool]
        );
        assert_eq!(v.options_bytes(), &OPTIONS);
        assert!(v.entry(0xdead_beef_0000_0001, 3).is_none());
        let a = v.function(2).unwrap();
        assert_eq!((a.name, a.frame), ("alpha", 48));
        assert_eq!(a.lines().collect::<Vec<_>>(), [3, 9]);
        let b = v.function(7).unwrap();
        assert_eq!(b.name, "Béta.process");
        assert_eq!(b.lines().count(), 0);
        assert_eq!(v.function(40).unwrap().lines().collect::<Vec<_>>(), [12]);
        assert!(v.function(3).is_none());
        assert!(v.function(41).is_none());
        assert_eq!(v.fns().map(|f| f.fn_id).collect::<Vec<_>>(), [2, 7, 40]);
        // The code slots are where the object's relocations go, 8-aligned, zero until linked.
        assert_eq!(slots.len(), 3);
        for (i, s) in slots.iter().enumerate() {
            assert_eq!(*s, v.code_slot_offset(i));
            assert_eq!(s % 8, 0);
            assert_eq!(v.fn_at(i).unwrap().code, 0);
        }
        // A linked object: the slot holds the address, and the reader gives it back.
        let mut linked = blob.clone();
        linked[slots[1]..slots[1] + 8].copy_from_slice(&0x7f00_1000u64.to_le_bytes());
        assert_eq!(
            ObjectView::parse(&linked)
                .unwrap()
                .function(7)
                .unwrap()
                .code,
            0x7f00_1000
        );
        // From the address of the symbol, as the Rust layer reads it.
        // SAFETY: `blob` is a whole blob and outlives the view.
        let p = unsafe { ObjectView::from_ptr(blob.as_ptr()) }.unwrap();
        assert_eq!(p.fn_count(), 3);
    }

    #[test]
    fn a_damaged_blob_is_an_error_and_never_a_panic() {
        let (blob, _) = sample();
        assert_eq!(
            ObjectView::parse(&blob[..40]).unwrap_err(),
            ObjectError::NotABlob
        );
        let mut bad = blob.clone();
        bad[0] = b'X';
        assert_eq!(ObjectView::parse(&bad).unwrap_err(), ObjectError::NotABlob);
        let mut bad = blob.clone();
        bad[8] = 9;
        assert_eq!(
            ObjectView::parse(&bad).unwrap_err(),
            ObjectError::Abi { found: 9 }
        );
        assert!(matches!(
            ObjectView::parse(&blob[..blob.len() - 8]),
            Err(ObjectError::Malformed(_))
        ));
        // Every field that holds an offset or a count, set to something huge.
        for at in (32..64)
            .step_by(4)
            .chain([80, 84, 88, 92, 96, 100, 104, 108])
        {
            let mut bad = blob.clone();
            bad[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(ObjectView::parse(&bad).is_err(), "field at {at}");
        }
        // Every field of a function record that holds an offset or a length, set to something
        // huge: the name's and the line table's.
        let rec = ObjectView::parse(&blob).unwrap().code_slot_offset(0);
        for at in [12, 16, 20, 24] {
            let mut bad = blob.clone();
            bad[rec + at..rec + at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(ObjectView::parse(&bad).is_err(), "record field at {at}");
        }
        // Every field of a literal's record, set to something huge; and a literal that is not
        // UTF-8.
        let v = ObjectView::parse(&blob).unwrap();
        let lits = u32::from_le_bytes(blob[80..84].try_into().unwrap()) as usize;
        for at in [lits, lits + 4] {
            let mut bad = blob.clone();
            bad[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(ObjectView::parse(&bad).is_err(), "literal field at {at}");
        }
        let first = u32::from_le_bytes(blob[lits..lits + 4].try_into().unwrap()) as usize;
        let mut bad = blob.clone();
        bad[first] = 0xff;
        assert_eq!(
            ObjectView::parse(&bad).unwrap_err(),
            ObjectError::Malformed("a literal is not UTF-8")
        );
        // A function name that is not UTF-8.
        let name_off = u32::from_le_bytes(
            blob[v.code_slot_offset(0) + 16..v.code_slot_offset(0) + 20]
                .try_into()
                .unwrap(),
        ) as usize;
        let mut bad = blob.clone();
        bad[name_off] = 0xff;
        assert_eq!(
            ObjectView::parse(&bad).unwrap_err(),
            ObjectError::Malformed("a function name is not UTF-8")
        );
    }

    /// Every accessor of a view, so that a view `parse` accepted is shown never to panic.
    fn touch_all(v: &ObjectView<'_>) {
        let _ = (
            v.abi(),
            v.io_abi(),
            v.layout_hash(),
            v.stack_bound(),
            v.largest_frame(),
        );
        let _ = (
            v.layout_bytes().len(),
            v.program_hash().len(),
            v.plan().len(),
        );
        assert_eq!(v.literals().count(), v.literal_count());
        let _ = v.entries().count();
        for f in v.fns() {
            let _ = (f.name.len(), f.frame, f.code, f.lines().count());
            assert!(v.function(f.fn_id).is_some());
        }
        for i in 0..v.fn_count() {
            let _ = v.code_slot_offset(i);
        }
        for e in v.entries() {
            assert!(v.entry(e.key, e.role).is_some());
            let _ = e.budget.for_call(u32::MAX, u32::MAX);
        }
        assert_eq!(v.shims().count(), v.shim_count());
        for s in v.shims() {
            let _ = (s.slot(), s.name.len(), s.params().count(), s.ret);
        }
        let _ = v.check_shims(&|_| None);
    }

    #[test]
    fn a_truncated_or_corrupted_record_is_an_error_or_a_view_that_never_panics() {
        let (blob, _) = sample();
        // Every prefix: `total_len` is not the slice's, or the header is not there.
        for n in 0..blob.len() {
            assert!(ObjectView::parse(&blob[..n]).is_err(), "prefix of {n}");
        }
        // Every byte, replaced by each of four values, one at a time: either refused, or a view
        // whose every accessor is safe (the bytes of a table that `parse` did not look at, such
        // as padding and the text of a name, may change without making the record invalid).
        let mut refused = 0usize;
        for at in 0..blob.len() {
            for with in [0x00u8, 0x01, 0x80, 0xff] {
                let mut bad = blob.clone();
                bad[at] = with;
                match ObjectView::parse(&bad) {
                    Ok(v) => touch_all(&v),
                    Err(_) => refused += 1,
                }
            }
        }
        assert!(
            refused > blob.len(),
            "the checks refuse most header damage: {refused}"
        );
        // The same with a length or an offset set to a boundary value in every table field.
        for at in (8..HEADER_SIZE).step_by(4) {
            for with in [
                0u32,
                1,
                u32::MAX - 1,
                u32::MAX,
                blob.len() as u32,
                blob.len() as u32 + 1,
            ] {
                let mut bad = blob.clone();
                bad[at..at + 4].copy_from_slice(&with.to_le_bytes());
                if let Ok(v) = ObjectView::parse(&bad) {
                    touch_all(&v);
                }
            }
        }
    }

    #[test]
    fn the_budget_is_base_plus_frames_and_events_and_never_below_base() {
        let h = BudgetHint {
            base: 100,
            per_frame: 3,
            per_event: 50,
            max: u64::MAX,
        };
        assert_eq!(h.for_call(0, 0), 100);
        // An event-only part (`frames == 0`) is not given a budget of zero (7.4.4).
        assert_eq!(h.for_call(0, 1024), 100 + 50 * 1024);
        assert_eq!(h.for_call(512, 0), 100 + 3 * 512);
        assert_eq!(h.for_call(512, 2), 100 + 3 * 512 + 100);
        // Saturating, never negative, never under `base`.
        let big = BudgetHint {
            base: u64::MAX,
            per_frame: u64::MAX,
            per_event: u64::MAX,
            max: u64::MAX,
        };
        assert_eq!(big.for_call(u32::MAX, u32::MAX), i64::MAX);
        assert_eq!(BudgetHint::UNLIMITED.for_call(u32::MAX, u32::MAX), i64::MAX);
        for frames in [0, 1, 4096, u32::MAX] {
            for events in [0, 1, 1024, u32::MAX] {
                assert!(h.for_call(frames, events) >= 100);
            }
        }
        // The cap: no call is given more, whatever its counts.
        let capped = BudgetHint { max: 5000, ..h };
        assert_eq!(capped.for_call(0, 0), 100);
        assert_eq!(capped.for_call(512, 0), 100 + 3 * 512);
        assert_eq!(capped.for_call(0, 1024), 5000);
        assert_eq!(capped.for_call(u32::MAX, u32::MAX), 5000);
    }

    #[test]
    fn the_record_checks_its_program_hash_against_the_pack_it_is_given() {
        let options = BuildOptions {
            budget: true,
            vectorize: true,
            inline: 0,
            promote: false,
            tsan: false,
            rt_audit: false,
            runtime_stack: 0,
            policy: [0; 32],
        };
        let shims = shim_table();
        let mut hash = program_hash(b"pack", "1.2.3", 77, &options, &shims);
        let build = |hash: &[u8; 32], opts: &[u8; OPTIONS_LEN]| {
            build_blob(&BlobParts {
                layout_hash: 77,
                layout: b"x",
                program_hash: hash,
                entries: &[],
                fns: &[],
                stack_bound: 0,
                largest_frame: 0,
                options: opts,
                literals: &[],
                plan: &[],
                shims: &shims,
                slots: SAMPLE_SLOTS,
            })
            .unwrap()
            .0
        };
        let blob = build(&hash, &options.encode());
        let v = ObjectView::parse(&blob).unwrap();
        assert_eq!(v.options(), Some(options));
        let id = crate::hash::ProgramId {
            pack: b"pack",
            version: "1.2.3",
            layout_hash: 77,
        };
        assert_eq!(v.check_program(&id, false), Ok(()));
        let stale = crate::hash::ProgramId {
            pack: b"pack2",
            ..id
        };
        assert_eq!(
            v.check_program(&stale, false),
            Err(crate::hash::HashMismatch::Differs)
        );
        // A recorded hash that is not the pack's.
        hash[0] ^= 1;
        let blob = build(&hash, &options.encode());
        assert_eq!(
            ObjectView::parse(&blob).unwrap().check_program(&id, false),
            Err(crate::hash::HashMismatch::Differs)
        );
    }

    #[test]
    fn functions_out_of_order_are_refused_by_the_writer() {
        let f = |id| BlobFn {
            fn_id: id,
            name: "f".to_string(),
            lines: vec![],
            frame: 0,
        };
        let r = build_blob(&BlobParts {
            layout_hash: 0,
            layout: &[],
            program_hash: &[0; PROGRAM_HASH_LEN],
            entries: &[],
            fns: &[f(5), f(5)],
            stack_bound: 0,
            largest_frame: 0,
            options: &OPTIONS,
            literals: &[],
            plan: &[],
            shims: &[0; 4],
            slots: [0; SLOT_MASK_WORDS],
        });
        assert!(r.is_err());
        // An entry must name one of the functions.
        let entry = |fn_id| Entry {
            key: 1,
            role: 1,
            fn_id,
            budget: BudgetHint::default(),
        };
        let fns = [f(5), f(9)];
        let build = |entries: &[Entry]| {
            build_blob(&BlobParts {
                layout_hash: 0,
                layout: &[],
                program_hash: &[0; PROGRAM_HASH_LEN],
                entries,
                fns: &fns,
                stack_bound: 0,
                largest_frame: 0,
                options: &OPTIONS,
                literals: &[],
                plan: &[],
                shims: &[0; 4],
                slots: [0; SLOT_MASK_WORDS],
            })
        };
        assert!(build(&[entry(9), entry(5)]).is_ok());
        assert_eq!(
            build(&[entry(5), entry(7)]).unwrap_err(),
            "an entry names a function the record does not have"
        );
    }

    #[test]
    fn a_blob_whose_tables_disagree_is_an_error() {
        let (blob, _) = sample();
        let v = ObjectView::parse(&blob).unwrap();
        let rec = |i| v.code_slot_offset(i);
        // The program hash is 32 bytes: a shorter one (inside the blob) is refused.
        let mut bad = blob.clone();
        bad[44..48].copy_from_slice(&31u32.to_le_bytes());
        assert_eq!(
            ObjectView::parse(&bad).unwrap_err(),
            ObjectError::Malformed("the program hash is not 32 bytes")
        );
        // The functions out of order: `function` would miss one of them.
        let mut bad = blob.clone();
        bad[rec(1) + 8..rec(1) + 12].copy_from_slice(&50u32.to_le_bytes());
        assert_eq!(
            ObjectView::parse(&bad).unwrap_err(),
            ObjectError::Malformed("the functions are not in ascending fn_id order")
        );
        let mut bad = blob.clone();
        bad[rec(1) + 8..rec(1) + 12].copy_from_slice(&2u32.to_le_bytes());
        assert!(ObjectView::parse(&bad).is_err(), "a duplicate fn_id");
        // An entry that names no function.
        let entries = u32::from_le_bytes(blob[48..52].try_into().unwrap()) as usize;
        let mut bad = blob.clone();
        bad[entries + 12..entries + 16].copy_from_slice(&8u32.to_le_bytes());
        assert_eq!(
            ObjectView::parse(&bad).unwrap_err(),
            ObjectError::Malformed("an entry names a function the record does not have")
        );
        // A `total_len` no slice can have is refused by `from_ptr` before it makes the slice.
        let mut bad = blob.clone();
        bad[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
        // SAFETY: the header is readable; `from_ptr` must refuse the length before it reads on.
        assert!(unsafe { ObjectView::from_ptr(bad.as_ptr()) }.is_err());
    }

    #[test]
    fn a_shim_table_that_is_not_one_is_refused_by_the_reader_and_the_writer() {
        let good = shim_table();
        assert_eq!(check_shim_table(&good), Ok(2));
        assert_eq!(check_shim_table(&[0; 4]), Ok(0));
        // Every prefix is cut short; a byte after the last shim is one too many.
        for n in 0..good.len() {
            assert!(check_shim_table(&good[..n]).is_err(), "prefix of {n}");
        }
        let mut long = good.clone();
        long.push(0);
        assert!(check_shim_table(&long).is_err());
        // A kind that is not one, a name that is not UTF-8, a shim with no name.
        let name = 8;
        let ret = name + "host.gain".len();
        for (at, with, why) in [
            (ret, 32, "a shim's result kind is not one"),
            (ret + 2, 32, "a shim's parameter kind is not one"),
            (name, 0xff, "a shim's name is not UTF-8"),
        ] {
            let mut bad = good.clone();
            bad[at] = with;
            assert_eq!(check_shim_table(&bad), Err(why));
        }
        assert_eq!(
            check_shim_table(&[1, 0, 0, 0, 0, 0, 0, 0, 1, 0]),
            Err("a shim has no name")
        );
        assert!(
            encode_shim_table(&[ShimSpec {
                name: "",
                params: &[],
                ret: ShimTy::Unit
            }])
            .is_err()
        );
        // The writer refuses a record with such a table, and the reader one that holds it.
        let (blob, _) = sample();
        let off = u32::from_le_bytes(blob[104..108].try_into().unwrap()) as usize;
        let mut bad = blob.clone();
        bad[off + ret] = 32;
        assert_eq!(
            ObjectView::parse(&bad).unwrap_err(),
            ObjectError::Malformed("a shim's result kind is not one")
        );
        let fns = [BlobFn {
            fn_id: 1,
            name: "f".to_string(),
            lines: vec![],
            frame: 0,
        }];
        let parts = |shims: &[u8]| {
            build_blob(&BlobParts {
                layout_hash: 0,
                layout: &[],
                program_hash: &[0; PROGRAM_HASH_LEN],
                entries: &[],
                fns: &fns,
                stack_bound: 0,
                largest_frame: 0,
                options: &OPTIONS,
                literals: &[],
                plan: &[],
                shims,
                slots: [0; SLOT_MASK_WORDS],
            })
            .map(|_| ())
        };
        assert_eq!(parts(&[1, 0, 0]), Err("the shim table is cut short"));
        assert_eq!(parts(&good), Ok(()));
    }

    #[test]
    fn the_slot_mask_reads_back_and_must_be_32_bytes() {
        let (blob, _) = sample();
        let v = ObjectView::parse(&blob).unwrap();
        assert_eq!(v.slot_mask(), SAMPLE_SLOTS);
        for s in 0..crate::slot::HOST {
            let want = [crate::slot::SIN, crate::slot::BUF_FILL, crate::slot::STR_EQ].contains(&s);
            assert_eq!(v.uses_slot(s), want, "slot {s}");
        }
        // A host slot is the shim table's business, never the mask's.
        assert!(!v.uses_slot(crate::slot::HOST) && !v.uses_slot(u32::MAX));
        let mut bad = blob.clone();
        bad[116..120].copy_from_slice(&24u32.to_le_bytes());
        assert_eq!(
            ObjectView::parse(&bad).unwrap_err(),
            ObjectError::Malformed("the slot mask is not 32 bytes")
        );
    }

    /// A host that fills only the math and buffer ranges still gets `str_eq` when the record
    /// is what it fills the table from.
    #[test]
    fn a_table_from_a_record_gets_the_string_slot_without_with_strings() {
        let blob = blob_calling(&[crate::slot::STR_EQ, crate::slot::SIN, crate::slot::BUF_FILL]);
        let v = ObjectView::parse(&blob).unwrap();
        let mut b = crate::rt::RtTableBuilder::new();
        b.with_math().with_buffers();
        b.with_object_shims(&v, &|_| None).unwrap();
        let t = b.finish();
        type StrEq = unsafe extern "C" fn(*const u8, u64, *const u8, u64) -> u64;
        assert_eq!(
            t.get(crate::slot::STR_EQ),
            crate::rt::rt_str_eq as StrEq as *const ()
        );
        // A slot the host set itself is not replaced.
        extern "C" fn mine() {}
        let mut b = crate::rt::RtTableBuilder::new();
        b.set(crate::slot::STR_EQ, mine as *const ()).unwrap();
        b.with_object_shims(&v, &|_| None).unwrap();
        assert_eq!(b.finish().get(crate::slot::STR_EQ), mine as *const ());
    }

    /// A used slot that nothing fills is refused, and is filled by what the host calls first.
    #[test]
    fn a_used_slot_that_stays_null_is_refused() {
        use crate::rt::{RtTableBuilder, TableError};
        // A TSan hook (hook mode, `with_tsan` not called) and a slot that no range has.
        for slot in [crate::slot::TSAN_ACQUIRE, crate::slot::TSAN_FUNC_ENTRY, 100] {
            let blob = blob_calling(&[crate::slot::STR_EQ, slot]);
            let v = ObjectView::parse(&blob).unwrap();
            assert_eq!(
                RtTableBuilder::new()
                    .with_math()
                    .with_object_shims(&v, &|_| None)
                    .map(|_| ())
                    .unwrap_err(),
                TableError::NullSlot(slot)
            );
        }
        // A slot the host nulled in a range this crate fills is filled again, not refused.
        let blob = blob_calling(&[crate::slot::STR_EQ]);
        let v = ObjectView::parse(&blob).unwrap();
        let mut b = RtTableBuilder::new();
        b.set(crate::slot::STR_EQ, core::ptr::null()).unwrap();
        assert!(b.with_object_shims(&v, &|_| None).is_ok());
        assert!(!b.finish().get(crate::slot::STR_EQ).is_null());
        // The slots of a record that calls none are not demanded.
        let blob = blob_calling(&[]);
        let v = ObjectView::parse(&blob).unwrap();
        assert!(
            RtTableBuilder::new()
                .with_object_shims(&v, &|_| None)
                .is_ok()
        );
    }

    #[test]
    fn the_host_shims_are_checked_against_the_table_by_name_and_signature() {
        extern "C" fn any() {}
        let (blob, _) = sample();
        let v = ObjectView::parse(&blob).unwrap();
        let shim = |params: &'static [ShimTy], ret| RtShim {
            ptr: any as *const (),
            params,
            ret,
        };
        let right = |name: &str| match name {
            "host.gain" => Some(shim(&[ShimTy::Float], ShimTy::Float)),
            "host.note" => Some(shim(&[ShimTy::Int, ShimTy::Bool], ShimTy::Unit)),
            _ => None,
        };
        assert_eq!(v.check_shims(&right), Ok(()));
        // A host with none of them: the first is missing.
        let e = v.check_shims(&|_| None).unwrap_err();
        assert!(matches!(e, ShimMismatch::Missing(s) if s.name == "host.gain"));
        assert_eq!(
            e.to_string(),
            "the object calls the host function `host.gain` (shim 0, slot 256) and the host has \
             no shim for it"
        );
        // Another signature: the interface the program was built against was another.
        let wrong = |name: &str| match name {
            "host.note" => Some(shim(&[ShimTy::Int], ShimTy::Unit)),
            other => right(other),
        };
        let e = v.check_shims(&wrong).unwrap_err();
        assert!(matches!(e, ShimMismatch::Signature { wanted, .. } if wanted.index == 1));
        assert_eq!(
            e.to_string(),
            "the object calls the host function `host.note` as `fn(Int, Bool) -> Unit` (shim 1, \
             slot 257), and the host's shim is `fn(Int) -> Unit`: the program was built against \
             another interface"
        );
        let other_ret = |name: &str| match name {
            "host.gain" => Some(shim(&[ShimTy::Float], ShimTy::Int)),
            other => right(other),
        };
        assert!(matches!(
            v.check_shims(&other_ret),
            Err(ShimMismatch::Signature { .. })
        ));
        // A null function pointer.
        let null = |name: &str| {
            right(name).map(|s| RtShim {
                ptr: core::ptr::null(),
                ..s
            })
        };
        assert!(matches!(v.check_shims(&null), Err(ShimMismatch::Null(_))));
        // The table the builder makes from the record holds each shim at its slot.
        let mut b = crate::rt::RtTableBuilder::new();
        b.with_object_shims(&v, &right).unwrap();
        let table = b.finish();
        assert_eq!(table.get(crate::slot::HOST), any as *const ());
        assert_eq!(table.get(crate::slot::HOST + 1), any as *const ());
        assert!(
            crate::rt::RtTableBuilder::new()
                .with_object_shims(&v, &wrong)
                .is_err()
        );
        assert!(
            crate::rt::RtTableBuilder::new()
                .with_object_shims(&v, &|_| None)
                .is_err()
        );
    }

    #[test]
    fn extended_shim_types_round_trip_and_mismatch() {
        extern "C" fn any() {}
        let shims = encode_shim_table(&[
            ShimSpec {
                name: "host.narrow",
                params: &[ShimTy::I8, ShimTy::F32],
                ret: ShimTy::U8,
            },
            ShimSpec {
                name: "host.view",
                params: &[ShimTy::SliceF32],
                ret: ShimTy::SliceMutF32,
            },
            ShimSpec {
                name: "host.sync",
                params: &[ShimTy::AtomicInt, ShimTy::SlotF32],
                ret: ShimTy::ParamValues,
            },
        ])
        .unwrap();
        let fns = [BlobFn {
            fn_id: 1,
            name: "f".to_string(),
            lines: vec![],
            frame: 0,
        }];
        let (blob, _) = build_blob(&BlobParts {
            layout_hash: 0,
            layout: &[],
            program_hash: &[0; PROGRAM_HASH_LEN],
            entries: &[],
            fns: &fns,
            stack_bound: 0,
            largest_frame: 0,
            options: &OPTIONS,
            literals: &[],
            plan: &[],
            shims: &shims,
            slots: [0; SLOT_MASK_WORDS],
        })
        .unwrap();
        let v = ObjectView::parse(&blob).unwrap();
        let shim = |params: &'static [ShimTy], ret: ShimTy| RtShim {
            ptr: any as *const (),
            params,
            ret,
        };
        let right = |name: &str| match name {
            "host.narrow" => Some(shim(&[ShimTy::I8, ShimTy::F32], ShimTy::U8)),
            "host.view" => Some(shim(&[ShimTy::SliceF32], ShimTy::SliceMutF32)),
            "host.sync" => Some(shim(
                &[ShimTy::AtomicInt, ShimTy::SlotF32],
                ShimTy::ParamValues,
            )),
            _ => None,
        };
        assert_eq!(v.check_shims(&right), Ok(()));
        for (bad_name, bad_shim) in [
            ("host.narrow", shim(&[ShimTy::U8, ShimTy::F32], ShimTy::U8)),
            (
                "host.view",
                shim(&[ShimTy::SliceMutF32], ShimTy::SliceMutF32),
            ),
            (
                "host.sync",
                shim(&[ShimTy::AtomicFloat, ShimTy::SlotF32], ShimTy::ParamValues),
            ),
            (
                "host.sync",
                shim(&[ShimTy::AtomicInt, ShimTy::SlotF64], ShimTy::ParamValues),
            ),
        ] {
            let wrong = |name: &str| {
                if name == bad_name {
                    Some(bad_shim)
                } else {
                    right(name)
                }
            };
            assert!(
                matches!(v.check_shims(&wrong), Err(ShimMismatch::Signature { .. })),
                "expected signature mismatch for {bad_name}: {bad_shim:?}"
            );
        }
    }

    #[test]
    fn a_budget_over_its_cap_or_with_no_cap_is_refused() {
        let fns = [BlobFn {
            fn_id: 1,
            name: "f".to_string(),
            lines: vec![],
            frame: 0,
        }];
        let blob = |budget: BudgetHint, budget_on: bool| {
            let mut options = OPTIONS;
            options[1] = u8::from(budget_on);
            build_blob(&BlobParts {
                layout_hash: 0,
                layout: &[],
                program_hash: &[0; PROGRAM_HASH_LEN],
                entries: &[Entry {
                    key: 0,
                    role: 1,
                    fn_id: 1,
                    budget,
                }],
                fns: &fns,
                stack_bound: 0,
                largest_frame: 0,
                options: &options,
                literals: &[],
                plan: &[],
                shims: &[0; 4],
                slots: [0; SLOT_MASK_WORDS],
            })
            .unwrap()
            .0
        };
        let capped = BudgetHint {
            base: 10,
            per_frame: 2,
            per_event: 3,
            max: 100,
        };
        assert!(ObjectView::parse(&blob(capped, true)).is_ok());
        for over in [
            BudgetHint {
                base: 101,
                ..capped
            },
            BudgetHint {
                per_frame: 101,
                ..capped
            },
            BudgetHint {
                per_event: 101,
                ..capped
            },
        ] {
            assert_eq!(
                ObjectView::parse(&blob(over, true)).unwrap_err(),
                ObjectError::Malformed("an entry's budget is over its cap")
            );
        }
        // No limit is what an object without the budget records, and only such an object.
        assert!(ObjectView::parse(&blob(BudgetHint::UNLIMITED, false)).is_ok());
        assert_eq!(
            ObjectView::parse(&blob(BudgetHint::UNLIMITED, true)).unwrap_err(),
            ObjectError::Malformed("an entry of an object built with the budget has no cap")
        );
    }
}
