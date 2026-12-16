//! The part of the Mach-O format that reading a pack needs (the rest, which writes a signable
//! program, is `colibri-lang`'s `macho`).
//!
//! A program signed on macOS has the signature after the pack, so the reader ([`signed_end`])
//! takes a thin Mach-O with an `LC_CODE_SIGNATURE` whose blob reaches the end of the file, and
//! looks for the trailer just before the blob (`codesign` starts the blob at a multiple of 16, so
//! up to [`SLACK`] zero bytes lie between).

use std::io::{Read, Seek, SeekFrom};

pub const MAGIC_64: [u8; 4] = [0xcf, 0xfa, 0xed, 0xfe];
pub const HEADER: usize = 32;
pub const LC_SEGMENT_64: u32 = 0x19;
pub const LC_CODE_SIGNATURE: u32 = 0x1d;
/// More than any real set of load commands (a few KiB).
const MAX_COMMANDS: usize = 1 << 20;
/// How far before the signature the trailer may start (the signature's alignment is 16).
pub const SLACK: u64 = 32;

pub fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("four bytes"))
}

pub fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("eight bytes"))
}

/// Whether the file starts like a thin 64-bit Mach-O.
pub fn is_thin(start: &[u8]) -> bool {
    start.starts_with(&MAGIC_64)
}

/// How many bytes the header and the load commands take, from the first 32 bytes of a file.
pub fn head_len(start: &[u8]) -> Option<usize> {
    if start.len() < HEADER || !is_thin(start) {
        return None;
    }
    let size = u32_at(start, 20) as usize;
    (size <= MAX_COMMANDS).then_some(HEADER + size)
}

/// Where the commands are, found by one walk over them.
pub struct Walk {
    /// `(offset, size)` of the signature command, if any.
    pub sig: Option<(usize, usize)>,
    /// Offset of the `__LINKEDIT` segment command.
    pub linkedit: Option<usize>,
}

pub fn walk(head: &[u8]) -> Result<Walk, String> {
    let bad = |what: &str| format!("the runner is not a Mach-O file that can be signed ({what})");
    if head.len() < HEADER || !is_thin(head) {
        return Err(bad("not a thin 64-bit file"));
    }
    let count = u32_at(head, 16);
    let size = u32_at(head, 20) as usize;
    if head.len() < HEADER + size {
        return Err(bad("the load commands are cut short"));
    }
    let mut at = HEADER;
    let mut found = Walk {
        sig: None,
        linkedit: None,
    };
    for _ in 0..count {
        if at + 8 > HEADER + size {
            return Err(bad("a load command is cut short"));
        }
        let (cmd, cmdsize) = (u32_at(head, at), u32_at(head, at + 4) as usize);
        // `checked_add`: `cmdsize` is any `u32`, which overflows a 32-bit `usize` (this crate
        // builds for the web too).
        if cmdsize < 8
            || at
                .checked_add(cmdsize)
                .is_none_or(|end| end > HEADER + size)
        {
            return Err(bad("a load command has a wrong size"));
        }
        if cmd == LC_SEGMENT_64 && cmdsize >= 72 && head[at + 8..].starts_with(b"__LINKEDIT\0") {
            found.linkedit = Some(at);
        } else if cmd == LC_CODE_SIGNATURE && cmdsize >= 16 {
            found.sig = Some((at, cmdsize));
        }
        at += cmdsize;
    }
    Ok(found)
}

/// Where the data of a signed program ends, when the file is a thin Mach-O with a signature
/// that reaches the end of the file: the start of the signature. `None` for any other file.
pub fn signed_end<R: Read + Seek>(file: &mut R, size: u64) -> std::io::Result<Option<u64>> {
    let mut start = [0u8; HEADER];
    if size < HEADER as u64 {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut start)?;
    let Some(len) = head_len(&start) else {
        return Ok(None);
    };
    if len as u64 > size {
        return Ok(None);
    }
    let mut head = start.to_vec();
    head.resize(len, 0);
    file.read_exact(&mut head[HEADER..])?;
    let Ok(found) = walk(&head) else {
        return Ok(None);
    };
    let Some((at, _)) = found.sig else {
        return Ok(None);
    };
    let (off, len) = (
        u64::from(u32_at(&head, at + 8)),
        u64::from(u32_at(&head, at + 12)),
    );
    Ok((off.saturating_add(len) == size && off > 0).then_some(off))
}
