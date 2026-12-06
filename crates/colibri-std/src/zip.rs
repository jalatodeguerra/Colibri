//! `zip`: reading, extracting and creating zip archives.
//!
//! The work is done on the archive as `Bytes` (`list`, `read`, `pack`), or on files (`list_file`,
//! `read_file`, `extract_file`, `create_file`, which need the `fs` capability). Only the
//! central directory is read, entries are stored or deflated, and none of it needs a temporary
//! file; an archive is held in memory while it is used.
//!
//! - `list(data) -> Result[List[Entry]]`: the name, the sizes, whether it is a folder and the
//!   CRC-32 of each entry, in the order of the archive. Names are as stored.
//! - `read(data, name) -> Result[Bytes]` and `read_up_to(data, name, max_bytes)`: the contents of
//!   one entry (the last of that name), checked against its CRC-32.
//! - `pack(members) -> Result[Bytes]`: an archive of `Member { name, data }` values. A name that
//!   ends in `/` is a folder (its data must be empty). Names are checked as for `extract_file`.
//! - `extract_file(path, folder)` and `extract_file_up_to(path, folder, max_bytes)`: write every
//!   entry below `folder` (made if it is missing). All the names are checked before anything is
//!   written, and a name that is empty, absolute (`/etc/x`, `C:/x`), has a `..` part, has a `\`
//!   in it (a separator on Windows, never taken for `/`), or is a name Windows cannot keep (a
//!   device name such as `CON`, `nul .txt` or `CONOUT$`, a part ending in `.` or a space) is
//!   `zip.Error.Unsafe` ("zip slip"); the answer is the same on every system. Nothing is ever written through a
//!   symbolic link that is already in `folder`, and an entry that is a symbolic link in the
//!   archive is written as a plain file holding the link text. Files that were written before a
//!   later entry failed (a damaged entry, the size limit) stay.
//! - `create_file(archive, folder, names)`: the files and folders `names` (relative to `folder`)
//!   become an archive, folders with everything in them in the order of their names. Entry
//!   names are the given names, with `/`. Times are fixed (1980-01-01) so the same files give
//!   the same archive.
//! - The size limits: a `max_bytes` (256 MiB when it is not given) bounds what one entry
//!   (`read`) or all the entries together (`extract_file`) may expand to. A size the archive
//!   declares over it is refused before any work, and an entry that turns out longer than it
//!   declared is stopped when it does, so an archive that expands without bound (a
//!   "decompression bomb") is `zip.Error.TooLarge`.
//! - Not supported (`zip.Error.Unsupported`): encryption, Zip64 (archives and entries over 4 GiB or
//!   with over 65535 entries), several disks, and methods other than stored and deflate.
//!   A file that cannot be read or written is `zip.Error.NotFound` (which an entry that is not in the
//!   archive is too), `PermissionDenied` or `Other`.

use std::path::Path;

use colibri_runtime::{Bytes, Cap, Ctx, Error, TypedError, Vm};

use crate::deflate::{DEFAULT_LIMIT, InflateError, Inflater, crc32, deflate};
use crate::errors::error_kind;
use crate::needs;
use crate::plain;
use crate::values::value_struct;

error_kind!(
    "zip",
    /// Why a zip call failed (`zip.Error.Unsafe`).
    Kind {
        /// The data is not a zip archive, or is damaged.
        Invalid,
        /// The archive uses something this module does not read or write.
        Unsupported,
        /// An entry name would write outside the folder (or is not a usable name).
        Unsafe,
        /// The data would be longer than the limit once expanded.
        TooLarge,
        /// The archive has no entry of that name, or a file or folder to read is not there.
        NotFound,
        /// A negative limit.
        Argument,
        /// A file or folder may not be read or written.
        PermissionDenied,
        /// Any other failure to read or write a file or folder.
        Other,
    }
);

/// One entry of an archive, as `list` reports it.
#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub name: String,
    pub size: i64,
    pub compressed_size: i64,
    pub is_dir: bool,
    pub crc32: i64,
}

value_struct!(Entry {
    name: String,
    size: i64,
    compressed_size: i64,
    is_dir: bool,
    crc32: i64,
});

/// A name and the contents to put under it, for `pack`.
#[derive(Clone, Debug)]
pub(crate) struct Member {
    pub name: String,
    pub data: Bytes,
}

value_struct!(Member {
    name: String,
    data: Bytes,
});

const LOCAL: u32 = 0x0403_4b50;
const CENTRAL: u32 = 0x0201_4b50;
const END: u32 = 0x0605_4b50;
/// The Zip64 end of central directory locator, which precedes the end record of a Zip64 archive.
const ZIP64_LOCATOR: u32 = 0x0706_4b50;
/// 1980-01-01 in the DOS date format, and midnight: the time of every entry `create_file` writes.
const DOS_DATE: u16 = 0x0021;

fn invalid(what: impl std::fmt::Display) -> TypedError {
    Kind::Invalid.error(format!("zip: not a valid zip archive: {what}"))
}

fn unsupported(what: impl std::fmt::Display) -> TypedError {
    Kind::Unsupported.error(format!("zip: {what} is not supported"))
}

fn le16(d: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(d.get(at..at + 2)?.try_into().ok()?))
}

fn le32(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(d.get(at..at + 4)?.try_into().ok()?))
}

/// One entry of the central directory.
struct Raw {
    name: String,
    flags: u16,
    method: u16,
    crc: u32,
    compressed: u32,
    size: u32,
    /// Where the local header starts, and where the entry's data starts and ends.
    offset: usize,
    start: usize,
    end: usize,
}

impl Raw {
    fn is_dir(&self) -> bool {
        self.name.ends_with('/')
    }
}

/// The low half of CP437, the character set of a name whose UTF-8 flag is clear, is ASCII; this
/// is the high half.
const CP437: [char; 128] = [
    'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç', 'ê', 'ë', 'è', 'ï', 'î', 'ì', 'Ä', 'Å', 'É', 'æ', 'Æ',
    'ô', 'ö', 'ò', 'û', 'ù', 'ÿ', 'Ö', 'Ü', '¢', '£', '¥', '₧', 'ƒ', 'á', 'í', 'ó', 'ú', 'ñ', 'Ñ',
    'ª', 'º', '¿', '⌐', '¬', '½', '¼', '¡', '«', '»', '░', '▒', '▓', '│', '┤', '╡', '╢', '╖', '╕',
    '╣', '║', '╗', '╝', '╜', '╛', '┐', '└', '┴', '┬', '├', '─', '┼', '╞', '╟', '╚', '╔', '╩', '╦',
    '╠', '═', '╬', '╧', '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫', '╪', '┘', '┌', '█', '▄', '▌', '▐',
    '▀', 'α', 'ß', 'Γ', 'π', 'Σ', 'σ', 'µ', 'τ', 'Φ', 'Θ', 'Ω', 'δ', '∞', 'φ', 'ε', '∩', '≡', '±',
    '≥', '≤', '⌠', '⌡', '÷', '≈', '°', '∙', '·', '√', 'ⁿ', '²', '■', '\u{a0}',
];

/// The name of an entry: UTF-8 when its flag says so; otherwise UTF-8 if it happens to be
/// valid (many tools write it without the flag), and CP437, as the format says, if not.
fn entry_name(bytes: &[u8], flags: u16) -> String {
    if flags & 0x0800 != 0 {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => bytes
            .iter()
            .map(|&b| {
                if b < 0x80 {
                    b as char
                } else {
                    CP437[(b - 0x80) as usize]
                }
            })
            .collect(),
    }
}

/// Checks the local header of an entry against its central directory entry and finds where its
/// data is: the name, the flags and the method must agree, and so must the sizes and the CRC
/// unless a data descriptor follows the data (flag bit 3).
fn locate(
    data: &[u8],
    raw: &mut Raw,
    central_name: &[u8],
    dir_at: usize,
) -> Result<(), TypedError> {
    let at = raw.offset;
    let shown = &raw.name;
    let broken = |what: &str| invalid(format!("`{shown}`: {what}"));
    if le32(data, at) != Some(LOCAL) {
        return Err(broken("its local header is missing"));
    }
    let (Some(flags), Some(method), Some(name_len), Some(extra_len)) = (
        le16(data, at + 6),
        le16(data, at + 8),
        le16(data, at + 26),
        le16(data, at + 28),
    ) else {
        return Err(broken("its local header is cut short"));
    };
    let start = at + 30 + name_len as usize;
    if data.get(at + 30..start) != Some(central_name) {
        return Err(broken("its local header names another file"));
    }
    if flags != raw.flags || method != raw.method {
        return Err(broken("its local header disagrees with the directory"));
    }
    // A local header whose sizes are `0xFFFFFFFF` says them in a Zip64 extra field (what a writer
    // that was asked for Zip64 does, such as Python's `force_zip64`, even for a small entry):
    // that is not a header that disagrees.
    if flags & 8 == 0
        && (le32(data, at + 18) == Some(u32::MAX) || le32(data, at + 22) == Some(u32::MAX))
    {
        return Err(unsupported(format!("the Zip64 entry `{shown}`")));
    }
    if flags & 8 == 0
        && (le32(data, at + 14) != Some(raw.crc)
            || le32(data, at + 18) != Some(raw.compressed)
            || le32(data, at + 22) != Some(raw.size))
    {
        return Err(broken("its local header disagrees with the directory"));
    }
    let start = start + extra_len as usize;
    let end = start
        .checked_add(raw.compressed as usize)
        .filter(|&end| end <= dir_at)
        .ok_or_else(|| broken("its data is outside the file"))?;
    raw.start = start;
    raw.end = end;
    Ok(())
}

fn read_directory(data: &[u8]) -> Result<Vec<Raw>, TypedError> {
    let cut = || invalid("the central directory is cut short");
    // The end record is the last 22 bytes, or earlier when the archive has a comment.
    let first = data.len().saturating_sub(22 + 65535);
    let end = (first..=data.len().saturating_sub(22))
        .rev()
        .find(|&at| {
            le32(data, at) == Some(END)
                && le16(data, at + 20).is_some_and(|c| at + 22 + c as usize == data.len())
        })
        .ok_or_else(|| invalid("no end of central directory record was found"))?;
    let (disk, dir_disk) = (le16(data, end + 4), le16(data, end + 6));
    let (here, total) = (le16(data, end + 8).ok_or_else(cut)?, le16(data, end + 10));
    let (dir_size, dir_at) = (
        le32(data, end + 12).ok_or_else(cut)?,
        le32(data, end + 16).ok_or_else(cut)?,
    );
    if disk != Some(0) || dir_disk != Some(0) {
        return Err(unsupported("an archive in several parts"));
    }
    let zip64_locator = end
        .checked_sub(20)
        .is_some_and(|at| le32(data, at) == Some(ZIP64_LOCATOR));
    if zip64_locator || total == Some(0xFFFF) || dir_size == u32::MAX || dir_at == u32::MAX {
        return Err(unsupported("a Zip64 archive"));
    }
    if total != Some(here) {
        return Err(invalid("the entry counts of the end record disagree"));
    }
    let mut at = dir_at as usize;
    if at.checked_add(dir_size as usize).is_none_or(|e| e > end) {
        return Err(invalid("the central directory is outside the file"));
    }
    let mut entries = Vec::with_capacity(here as usize);
    for _ in 0..here {
        if le32(data, at) != Some(CENTRAL) {
            return Err(invalid("a central directory entry is missing or damaged"));
        }
        let field16 = |o: usize| le16(data, at + o).ok_or_else(cut);
        let field32 = |o: usize| le32(data, at + o).ok_or_else(cut);
        let (name_len, extra_len, comment_len) = (
            field16(28)? as usize,
            field16(30)? as usize,
            field16(32)? as usize,
        );
        let name = data.get(at + 46..at + 46 + name_len).ok_or_else(cut)?;
        let flags = field16(8)?;
        let mut raw = Raw {
            name: entry_name(name, flags),
            flags,
            method: field16(10)?,
            crc: field32(16)?,
            compressed: field32(20)?,
            size: field32(24)?,
            offset: field32(42)? as usize,
            start: 0,
            end: 0,
        };
        if raw.compressed == u32::MAX || raw.size == u32::MAX || raw.offset == u32::MAX as usize {
            return Err(unsupported("a Zip64 entry"));
        }
        locate(data, &mut raw, name, dir_at as usize)?;
        entries.push(raw);
        at += 46 + name_len + extra_len + comment_len;
    }
    // No two entries may share bytes. Many entries that point at one stream would make the work
    // grow with the square of the archive.
    let mut spans: Vec<(usize, usize, &str)> = entries
        .iter()
        .map(|e| (e.offset, e.end, e.name.as_str()))
        .collect();
    spans.sort_unstable();
    for pair in spans.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(invalid(format!(
                "the entries `{}` and `{}` overlap",
                pair[0].2, pair[1].2
            )));
        }
    }
    Ok(entries)
}

fn entry_of(raw: &Raw) -> Entry {
    Entry {
        name: raw.name.clone(),
        size: i64::from(raw.size),
        compressed_size: i64::from(raw.compressed),
        is_dir: raw.is_dir(),
        crc32: i64::from(raw.crc),
    }
}

fn too_large(limit: u64) -> TypedError {
    Kind::TooLarge.error(format!(
        "zip: the data would be longer than {limit} bytes once expanded (raise the limit if that is expected)"
    ))
}

/// The contents of an entry. The entry must expand to at most `limit` bytes. `reserve` is asked
/// for the memory first (the declared size, then what the output needs as it grows).
fn contents(
    data: &[u8],
    raw: &Raw,
    limit: u64,
    reserve: &mut dyn FnMut(usize),
) -> Result<Vec<u8>, TypedError> {
    let name = &raw.name;
    if raw.flags & 0x41 != 0 {
        return Err(unsupported(format!("the encrypted entry `{name}`")));
    }
    if u64::from(raw.size) > limit {
        return Err(too_large(limit));
    }
    let broken = |what: &str| invalid(format!("`{name}`: {what}"));
    let packed = &data[raw.start..raw.end];
    reserve((raw.size as usize).saturating_mul(2));
    let out = match raw.method {
        0 => {
            if raw.compressed != raw.size {
                return Err(broken("its stored size disagrees with its size"));
            }
            packed.to_vec()
        }
        8 => {
            let mut out = Vec::new();
            match Inflater::new().run(packed, &mut out, u64::from(raw.size), reserve) {
                Ok(_) => out,
                Err(InflateError::TooLarge) => {
                    return Err(broken("it expands to more than the size it declares"));
                }
                Err(InflateError::Corrupt) => {
                    return Err(broken("its compressed data is damaged"));
                }
            }
        }
        other => {
            return Err(unsupported(format!(
                "compression method {other} (entry `{name}`)"
            )));
        }
    };
    if out.len() != raw.size as usize {
        return Err(broken("it is shorter than the size it declares"));
    }
    if crc32(0, &out) != raw.crc {
        return Err(broken("the checksum does not match (the data is damaged)"));
    }
    Ok(out)
}

fn read_entry(
    data: &[u8],
    name: &str,
    limit: u64,
    reserve: &mut dyn FnMut(usize),
) -> Result<Vec<u8>, TypedError> {
    let entries = read_directory(data)?;
    let raw = entries
        .iter()
        .rev()
        .find(|e| e.name == name)
        .ok_or_else(|| {
            Kind::NotFound.error(format!("zip: the archive has no entry named `{name}`"))
        })?;
    contents(data, raw, limit, reserve)
}

fn limit_arg(max: i64) -> Result<u64, TypedError> {
    u64::try_from(max).map_err(|_| {
        Kind::Argument.error(format!("zip: the limit is {max}, it cannot be negative"))
    })
}

/// Names a Windows system keeps for devices; a file cannot have one of them as its name there,
/// with or without an extension, and spaces before the extension or the end do not help
/// (`nul .txt` is `NUL`).
fn is_device_name(part: &str) -> bool {
    let stem = part
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ((stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem.chars().count() == 4
        // Windows 11 also reserves COM and LPT with the superscript digits 1 to 3.
        && stem.chars().nth(3).is_some_and(|c| matches!(c, '1'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}')))
}

/// The parts of an entry name, checked. Every part must be one plain name on every system: not
/// empty, not `.` or `..`, with no `:` (a drive, or a stream of a file on Windows), `\`, `<`, `>`,
/// `"`, `|`, `?`, `*`, NUL or control character, not ending in `.` or a space (Windows drops
/// them) and not a device name. A name that starts with `/` is absolute. One `/` at the end is
/// allowed (a folder). This is a check of the text and gives the same answer on every system.
fn safe_parts(name: &str) -> Result<Vec<String>, String> {
    if name.is_empty() {
        return Err("the name is empty".into());
    }
    if name.starts_with('/') {
        return Err("the name is an absolute path".into());
    }
    let body = name.strip_suffix('/').unwrap_or(name);
    let mut parts = Vec::new();
    for part in body.split('/') {
        match part {
            "" => return Err("the name has an empty part (`//`)".into()),
            "." => return Err("the name has a `.` part".into()),
            ".." => return Err("the name goes up out of the folder with `..`".into()),
            _ => {}
        }
        if let Some(c) = part.chars().find(|&c| {
            matches!(c, ':' | '\\' | '<' | '>' | '"' | '|' | '?' | '*') || c.is_control()
        }) {
            return Err(match c {
                ':' => "a `:` could name a drive or a stream on Windows".to_string(),
                '\\' => "a `\\` is a separator on Windows".to_string(),
                '<' | '>' | '"' | '|' | '?' | '*' => {
                    format!("`{c}` is not allowed in a file name on Windows")
                }
                _ => "the name has a control character".to_string(),
            });
        }
        if part.ends_with('.') || part.ends_with(' ') {
            return Err("a part ends with `.` or a space, which Windows drops".into());
        }
        if is_device_name(part) {
            return Err(format!("`{part}` is a device name on Windows"));
        }
        parts.push(part.to_string());
    }
    Ok(parts)
}

fn unsafe_name(name: &str, why: &str) -> TypedError {
    Kind::Unsafe.error(format!(
        "zip: unsafe entry name `{}`: {why}",
        name.escape_debug()
    ))
}

/// Refuses `root` itself or any existing prefix of `parts` under `root` that is a symbolic link.
fn check_no_links(root: &Path, parts: &[String]) -> Result<(), TypedError> {
    if let Ok(meta) = std::fs::symlink_metadata(root)
        && meta.file_type().is_symlink()
    {
        return Err(Kind::Unsafe.error(format!(
            "zip: `{}` is a symbolic link, nothing is written through it",
            root.display()
        )));
    }
    let mut at = root.to_path_buf();
    for part in parts {
        at.push(part);
        match std::fs::symlink_metadata(&at) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(Kind::Unsafe.error(format!(
                    "zip: `{}` is a symbolic link, nothing is written through it",
                    at.display()
                )));
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    Ok(())
}

fn ensure_dir_no_links(root: &Path, parts: &[String]) -> Result<(), TypedError> {
    if let Ok(meta) = std::fs::symlink_metadata(root)
        && meta.file_type().is_symlink()
    {
        return Err(Kind::Unsafe.error(format!(
            "zip: `{}` is a symbolic link, nothing is written through it",
            root.display()
        )));
    }
    let mut at = root.to_path_buf();
    for part in parts {
        at.push(part);
        match std::fs::create_dir(&at) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let meta = std::fs::symlink_metadata(&at)
                    .map_err(|err| io_error("create the folder", &at.to_string_lossy(), &err))?;
                if meta.file_type().is_symlink() {
                    return Err(Kind::Unsafe.error(format!(
                        "zip: `{}` is a symbolic link, nothing is written through it",
                        at.display()
                    )));
                }
                if !meta.is_dir() {
                    return Err(io_error("create the folder", &at.to_string_lossy(), &e));
                }
            }
            Err(e) => return Err(io_error("create the folder", &at.to_string_lossy(), &e)),
        }
    }
    Ok(())
}

fn write_extracted_file(target: &Path, body: &[u8], shown: &str) -> Result<(), TypedError> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let symlink_err = || {
            Kind::Unsafe.error(format!(
                "zip: `{shown}` is a symbolic link, nothing is written through it"
            ))
        };
        let mut create_new = std::fs::OpenOptions::new();
        create_new
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW);
        let mut file = match create_new.open(target) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if let Ok(meta) = std::fs::symlink_metadata(target)
                    && meta.file_type().is_symlink()
                {
                    return Err(symlink_err());
                }
                let mut overwrite = std::fs::OpenOptions::new();
                overwrite
                    .write(true)
                    .truncate(true)
                    .custom_flags(libc::O_NOFOLLOW);
                match overwrite.open(target) {
                    Ok(f) => f,
                    Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(symlink_err()),
                    Err(e) => return Err(io_error("write", shown, &e)),
                }
            }
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(symlink_err()),
            Err(e) => return Err(io_error("write", shown, &e)),
        };
        file.write_all(body)
            .map_err(|e| io_error("write", shown, &e))
    }
    #[cfg(not(unix))]
    {
        if let Ok(meta) = std::fs::symlink_metadata(target)
            && meta.file_type().is_symlink()
        {
            return Err(Kind::Unsafe.error(format!(
                "zip: `{shown}` is a symbolic link, nothing is written through it"
            )));
        }
        std::fs::write(target, body).map_err(|e| io_error("write", shown, &e))
    }
}

fn extract(
    data: &[u8],
    folder: &str,
    limit: u64,
    reserve: &mut dyn FnMut(usize),
) -> Result<(), TypedError> {
    let entries = read_directory(data)?;
    // Everything is checked before the first byte is written: the names, the sizes and the
    // folders that are there already.
    let root = Path::new(folder);
    if let Ok(meta) = std::fs::symlink_metadata(root)
        && meta.file_type().is_symlink()
    {
        return Err(Kind::Unsafe.error(format!(
            "zip: `{}` is a symbolic link, nothing is written through it",
            root.display()
        )));
    }
    let mut targets = Vec::with_capacity(entries.len());
    let mut declared = 0u64;
    for raw in &entries {
        let parts = safe_parts(&raw.name).map_err(|why| unsafe_name(&raw.name, &why))?;
        check_no_links(root, &parts)?;
        declared = declared.saturating_add(u64::from(raw.size));
        targets.push(parts);
    }
    if declared > limit {
        return Err(too_large(limit));
    }
    std::fs::create_dir_all(root).map_err(|e| io_error("create the folder", folder, &e))?;
    if std::fs::symlink_metadata(root)
        .map_err(|e| io_error("create the folder", folder, &e))?
        .file_type()
        .is_symlink()
    {
        return Err(Kind::Unsafe.error(format!(
            "zip: `{}` is a symbolic link, nothing is written through it",
            root.display()
        )));
    }
    let mut budget = limit;
    for (raw, parts) in entries.iter().zip(&targets) {
        let mut target = root.to_path_buf();
        target.extend(parts);
        let shown = target.to_string_lossy().into_owned();
        if raw.is_dir() {
            ensure_dir_no_links(root, parts)?;
            continue;
        }
        let body = contents(data, raw, budget, reserve)?;
        budget -= body.len() as u64;
        if parts.len() > 1 {
            ensure_dir_no_links(root, &parts[..parts.len() - 1])?;
        }
        write_extracted_file(&target, &body, &shown)?;
    }
    Ok(())
}

/// Builds an archive in memory.
struct Writer {
    out: Vec<u8>,
    central: Vec<u8>,
    count: usize,
}

impl Writer {
    fn new() -> Writer {
        Writer {
            out: Vec::new(),
            central: Vec::new(),
            count: 0,
        }
    }

    fn add(&mut self, name: &str, data: &[u8], dir: bool) -> Result<(), TypedError> {
        let big = |what: &str| unsupported(format!("{what} (it needs Zip64)"));
        if self.count >= 65534 {
            return Err(big("an archive of more than 65534 entries"));
        }
        let name_bytes = name.as_bytes();
        let name_len = u16::try_from(name_bytes.len())
            .map_err(|_| unsupported("an entry name longer than 65535 bytes"))?;
        if u32::try_from(data.len()).is_err()
            || (self.out.len() as u64)
                .checked_add(data.len() as u64)
                .is_none_or(|n| n > u64::from(u32::MAX))
        {
            return Err(big("an archive of this size"));
        }
        let (method, packed) = if data.is_empty() {
            (0u16, Vec::new())
        } else {
            let packed = deflate(data, 6);
            if packed.len() < data.len() {
                (8, packed)
            } else {
                (0, data.to_vec())
            }
        };
        let entry_bytes = 30u64 + u64::from(name_len) + packed.len() as u64;
        let central_bytes = 46u64 + u64::from(name_len);
        if (self.out.len() as u64)
            .checked_add(entry_bytes)
            .is_none_or(|n| n > u64::from(u32::MAX))
            || (self.central.len() as u64)
                .checked_add(central_bytes)
                .is_none_or(|n| n > u64::from(u32::MAX))
        {
            return Err(big("an archive of this size"));
        }
        let (crc, size, csize) = (crc32(0, data), data.len() as u32, packed.len() as u32);
        let offset = self.out.len() as u32;
        let version: u16 = if method == 8 { 20 } else { 10 };
        // Bit 11: the name is UTF-8.
        let flags: u16 = 0x0800;
        let o = &mut self.out;
        o.extend_from_slice(&LOCAL.to_le_bytes());
        for v in [version, flags, method, 0, DOS_DATE] {
            o.extend_from_slice(&v.to_le_bytes());
        }
        for v in [crc, csize, size] {
            o.extend_from_slice(&v.to_le_bytes());
        }
        o.extend_from_slice(&name_len.to_le_bytes());
        o.extend_from_slice(&0u16.to_le_bytes());
        o.extend_from_slice(name_bytes);
        o.extend_from_slice(&packed);
        let c = &mut self.central;
        c.extend_from_slice(&CENTRAL.to_le_bytes());
        // Made on Unix (3), by version 2.0.
        for v in [(3u16 << 8) | 20, version, flags, method, 0, DOS_DATE] {
            c.extend_from_slice(&v.to_le_bytes());
        }
        for v in [crc, csize, size] {
            c.extend_from_slice(&v.to_le_bytes());
        }
        c.extend_from_slice(&name_len.to_le_bytes());
        // Extra, comment, disk, internal attributes.
        for _ in 0..4 {
            c.extend_from_slice(&0u16.to_le_bytes());
        }
        let attrs: u32 = if dir {
            (0o040_755 << 16) | 0x10
        } else {
            0o100_644 << 16
        };
        c.extend_from_slice(&attrs.to_le_bytes());
        c.extend_from_slice(&offset.to_le_bytes());
        c.extend_from_slice(name_bytes);
        self.count += 1;
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<u8>, TypedError> {
        let at = self.out.len();
        if u32::try_from(at).is_err()
            || u32::try_from(self.central.len()).is_err()
            || (at as u64)
                .checked_add(self.central.len() as u64)
                .and_then(|n| n.checked_add(22))
                .is_none_or(|n| n > u64::from(u32::MAX))
        {
            return Err(unsupported("an archive of this size (it needs Zip64)"));
        }
        self.out.extend_from_slice(&self.central);
        self.out.extend_from_slice(&END.to_le_bytes());
        self.out.extend_from_slice(&[0, 0, 0, 0]);
        let count = (self.count as u16).to_le_bytes();
        self.out.extend_from_slice(&count);
        self.out.extend_from_slice(&count);
        self.out
            .extend_from_slice(&(self.central.len() as u32).to_le_bytes());
        self.out.extend_from_slice(&(at as u32).to_le_bytes());
        self.out.extend_from_slice(&[0, 0]);
        Ok(self.out)
    }
}

fn pack(members: &[Member]) -> Result<Vec<u8>, TypedError> {
    let mut w = Writer::new();
    for m in members {
        let parts = safe_parts(&m.name).map_err(|why| unsafe_name(&m.name, &why))?;
        let dir = m.name.ends_with('/');
        if dir && !m.data.is_empty() {
            return Err(Kind::Invalid.error(format!(
                "zip: `{}` is a folder (its name ends with `/`) and cannot have data",
                m.name
            )));
        }
        let mut name = parts.join("/");
        if dir {
            name.push('/');
        }
        w.add(&name, &m.data, dir)?;
    }
    w.finish()
}

/// Adds `path` (a file, or a folder and what is in it) under the entry name `name`.
fn add_path(
    w: &mut Writer,
    path: &Path,
    name: &str,
    reserve: &mut dyn FnMut(usize),
) -> Result<(), TypedError> {
    let mut stack = vec![(path.to_path_buf(), name.to_string(), false)];
    while let Some((cur_path, cur_name, check_name)) = stack.pop() {
        if check_name {
            // A file this module could not extract again is not put in the archive.
            safe_parts(&cur_name).map_err(|why| unsafe_name(&cur_name, &why))?;
        }
        let shown = cur_path.to_string_lossy().into_owned();
        let meta =
            std::fs::symlink_metadata(&cur_path).map_err(|e| io_error("look at", &shown, &e))?;
        if meta.file_type().is_symlink() {
            return Err(unsupported(format!(
                "the symbolic link `{shown}` in a folder"
            )));
        }
        if meta.is_dir() {
            w.add(&format!("{cur_name}/"), &[], true)?;
            let mut names = Vec::new();
            for entry in std::fs::read_dir(&cur_path).map_err(|e| io_error("list", &shown, &e))? {
                let entry = entry.map_err(|e| io_error("list", &shown, &e))?;
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
            names.sort();
            for child in names.into_iter().rev() {
                let entry = format!("{cur_name}/{child}");
                stack.push((cur_path.join(&child), entry, true));
            }
        } else if meta.is_file() {
            reserve(
                usize::try_from(meta.len())
                    .unwrap_or(usize::MAX)
                    .saturating_mul(2),
            );
            let data = std::fs::read(&cur_path).map_err(|e| io_error("read", &shown, &e))?;
            w.add(&cur_name, &data, false)?;
        } else {
            return Err(unsupported(format!(
                "`{shown}`, which is neither a file nor a folder"
            )));
        }
    }
    Ok(())
}

fn create(
    archive: &str,
    folder: &str,
    names: &[String],
    reserve: &mut dyn FnMut(usize),
) -> Result<(), TypedError> {
    let mut w = Writer::new();
    let root = Path::new(folder);
    for name in names {
        let parts = safe_parts(name).map_err(|why| unsafe_name(name, &why))?;
        let mut path = root.to_path_buf();
        for part in &parts {
            path.push(part);
            if let Ok(meta) = std::fs::symlink_metadata(&path)
                && meta.file_type().is_symlink()
            {
                return Err(unsupported(format!(
                    "the symbolic link `{}` in a folder",
                    path.display()
                )));
            }
        }
        add_path(&mut w, &path, &parts.join("/"), reserve)?;
    }
    let bytes = w.finish()?;
    std::fs::write(archive, bytes).map_err(|e| io_error("write", archive, &e))
}

/// A file or folder that could not be read or written, worded as `fs` words it.
fn io_error(action: &str, path: &str, e: &std::io::Error) -> TypedError {
    let kind = match e.kind() {
        std::io::ErrorKind::NotFound => Kind::NotFound,
        std::io::ErrorKind::PermissionDenied => Kind::PermissionDenied,
        _ => Kind::Other,
    };
    kind.error(crate::fs::fail(action, path, e).message().to_string())
}

fn read_file(cx: &mut Ctx, path: &str) -> Result<Vec<u8>, TypedError> {
    crate::fs::reserve_file(cx, path);
    std::fs::read(path).map_err(|e| io_error("read", path, &e))
}

pub(crate) fn register(vm: &mut Vm) -> Result<(), Error> {
    Kind::declare(vm)?;
    let mut m = vm.std_module("zip");
    plain(m.register_fn_named("list", ["data"], |data: Bytes| {
        read_directory(&data).map(|e| e.iter().map(entry_of).collect::<Vec<_>>())
    }))?;
    plain(
        m.register_fn_named(
            "read",
            ["data", "name", "max_bytes"],
            |cx: &mut Ctx, data: Bytes, name: String, max: i64| {
                read_entry(&data, &name, limit_arg(max)?, &mut |n| cx.reserve_memory(n)).map(Bytes)
            },
        )?
        .default("max_bytes", DEFAULT_LIMIT as i64),
    )?;
    plain(m.register_fn_named(
        "read_up_to",
        ["data", "name", "max_bytes"],
        |cx: &mut Ctx, data: Bytes, name: String, max: i64| {
            read_entry(&data, &name, limit_arg(max)?, &mut |n| cx.reserve_memory(n)).map(Bytes)
        },
    ))?;
    plain(
        m.register_fn_named("pack", ["members"], |cx: &mut Ctx, members: Vec<Member>| {
            let estimate = members
                .iter()
                .map(|m| m.data.len().saturating_add(m.name.len()).saturating_add(80))
                .fold(22usize, usize::saturating_add);
            cx.reserve_memory(estimate);
            pack(&members).map(Bytes)
        }),
    )?;
    needs(
        Cap::Fs,
        m.register_fn_named("list_file", ["path"], |cx: &mut Ctx, path: String| {
            let data = read_file(cx, &path)?;
            read_directory(&data).map(|e| e.iter().map(entry_of).collect::<Vec<_>>())
        }),
    )?;
    needs(
        Cap::Fs,
        m.register_fn_named(
            "read_file",
            ["path", "name", "max_bytes"],
            |cx: &mut Ctx, path: String, name: String, max: i64| {
                let limit = limit_arg(max)?;
                let data = read_file(cx, &path)?;
                read_entry(&data, &name, limit, &mut |n| cx.reserve_memory(n)).map(Bytes)
            },
        )?
        .default("max_bytes", DEFAULT_LIMIT as i64),
    )?;
    needs(
        Cap::Fs,
        m.register_fn_named(
            "read_file_up_to",
            ["path", "name", "max_bytes"],
            |cx: &mut Ctx, path: String, name: String, max: i64| {
                let limit = limit_arg(max)?;
                let data = read_file(cx, &path)?;
                read_entry(&data, &name, limit, &mut |n| cx.reserve_memory(n)).map(Bytes)
            },
        ),
    )?;
    needs(
        Cap::Fs,
        m.register_fn_named(
            "extract_file",
            ["path", "folder", "max_bytes"],
            |cx: &mut Ctx, path: String, folder: String, max: i64| {
                let limit = limit_arg(max)?;
                let data = read_file(cx, &path)?;
                extract(&data, &folder, limit, &mut |n| cx.reserve_memory(n))
            },
        )?
        .default("max_bytes", DEFAULT_LIMIT as i64),
    )?;
    needs(
        Cap::Fs,
        m.register_fn_named(
            "extract_file_up_to",
            ["path", "folder", "max_bytes"],
            |cx: &mut Ctx, path: String, folder: String, max: i64| {
                let limit = limit_arg(max)?;
                let data = read_file(cx, &path)?;
                extract(&data, &folder, limit, &mut |n| cx.reserve_memory(n))
            },
        ),
    )?;
    needs(
        Cap::Fs,
        m.register_fn_named(
            "create_file",
            ["archive", "folder", "names"],
            |cx: &mut Ctx, archive: String, folder: String, names: Vec<String>| {
                create(&archive, &folder, &names, &mut |n| cx.reserve_memory(n))
            },
        ),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(name: &str, data: &[u8]) -> Member {
        Member {
            name: name.into(),
            data: Bytes(data.to_vec()),
        }
    }

    #[test]
    fn pack_and_read_back() {
        let big = b"abcdefgh".repeat(1000);
        let archive = pack(&[
            member("a.txt", b"hello"),
            member("dir/", b""),
            member("dir/b.bin", &big),
            member("empty", b""),
        ])
        .unwrap();
        let entries = read_directory(&archive).unwrap();
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["a.txt", "dir/", "dir/b.bin", "empty"]);
        assert!(entries[1].is_dir() && !entries[0].is_dir());
        // The big one is deflated, the tiny one stored.
        assert_eq!(entries[2].method, 8);
        assert!(entries[2].compressed < entries[2].size);
        assert_eq!(entries[0].method, 0);
        assert_eq!(
            read_entry(&archive, "a.txt", 100, &mut |_| {}).unwrap(),
            b"hello"
        );
        assert_eq!(
            read_entry(&archive, "dir/b.bin", u64::MAX, &mut |_| {}).unwrap(),
            big
        );
        assert_eq!(read_entry(&archive, "empty", 0, &mut |_| {}).unwrap(), b"");
        assert!(read_entry(&archive, "nope", 100, &mut |_| {}).is_err());
        // An archive of nothing.
        assert!(read_directory(&pack(&[]).unwrap()).unwrap().is_empty());
    }

    #[test]
    fn an_archive_made_by_another_tool_is_read() {
        // Python's `zipfile`: a stored file, a folder and a deflated file.
        let archive = hex_bytes(
            "504b0304140000000000831822507a7a6fed03000000030000000600000068692e74787468690a504b0304\
             1400000000008318225000000000000000000000000002000000642f504b03041400000008008318225002\
             f0ae9c080000007800000009000000642f7265702e7478744b4c4a4e1c080400504b01021403140000000000\
             831822507a7a6fed030000000300000006000000000000000000000080010000000068692e747874504b0102\
             140314000000000083182250000000000000000000000000020000000000000000000000ed4127000000642f\
             504b010214031400000008008318225002f0ae9c0800000078000000090000000000000000000000800147\
             000000642f7265702e747874504b050600000000030003009b000000760000000000",
        );
        let entries = read_directory(&archive).unwrap();
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["hi.txt", "d/", "d/rep.txt"]);
        assert_eq!(entries[2].method, 8);
        assert_eq!(
            read_entry(&archive, "hi.txt", 100, &mut |_| {}).unwrap(),
            b"hi\n"
        );
        assert_eq!(
            read_entry(&archive, "d/rep.txt", 1000, &mut |_| {}).unwrap(),
            b"abc".repeat(40)
        );
    }

    fn hex_bytes(text: &str) -> Vec<u8> {
        let digits: Vec<u8> = text.bytes().filter(|b| b.is_ascii_hexdigit()).collect();
        digits
            .chunks(2)
            .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap())
            .collect()
    }

    #[test]
    fn names_are_checked() {
        let parts = |n: &str| safe_parts(n);
        assert_eq!(parts("a/b.txt").unwrap(), ["a", "b.txt"]);
        assert_eq!(parts("a/b/").unwrap(), ["a", "b"]);
        assert_eq!(
            parts("..a/b..c/.hidden").unwrap(),
            ["..a", "b..c", ".hidden"]
        );
        assert_eq!(parts("café/ü.txt").unwrap(), ["café", "ü.txt"]);
        // Every part must be one plain name on every system, so this answers the same on all.
        for bad in [
            "",
            "/",
            "/etc/passwd",
            "..",
            "../x",
            "a/../../x",
            "a/..",
            "./a",
            "a/./b",
            "a//b",
            "a//",
            "./",
            "\\x",
            "a\\b",
            "a\\..\\..\\x",
            "\\\\server\\share",
            "C:/x",
            "c:\\x",
            "a/C:/evil",
            "a/C:x",
            "a/b:stream",
            "a/b.txt:hidden",
            "a\0b",
            "a/b\n",
            "a/b.",
            "a/b ",
            "a./b",
            "CON",
            "a/nul.txt",
            "a/COM1",
            "a/lpt9.log",
            "CONIN$",
            "a/conout$",
            "a/CONOUT$.txt",
            "nul .txt",
            "a/con .tar.gz",
            "AUX  ",
            "a/COM\u{b9}",
            "LPT\u{b2}.txt",
            "com\u{b3} ",
            "a<b",
            "a>b",
            "a\"b",
            "a|b",
            "a?b",
            "a*b",
        ] {
            assert!(parts(bad).is_err(), "{bad:?}");
        }
        assert!(parts("COM0").is_ok() && parts("console").is_ok());
        assert!(parts("COM\u{2074}").is_ok() && parts("COM\u{b9}x").is_ok());
        assert!(parts("conin").is_ok() && parts("a nul.txt").is_ok() && parts("nul2 .txt").is_ok());
        assert!(pack(&[member("../x", b"1")]).is_err());
        assert!(pack(&[member("d/", b"data")]).is_err());
    }

    #[test]
    fn names_without_the_utf8_flag_are_utf8_if_they_are_and_cp437_if_not() {
        assert_eq!(entry_name(b"plain.txt", 0), "plain.txt");
        assert_eq!(entry_name("caf\u{e9}".as_bytes(), 0), "caf\u{e9}");
        assert_eq!(entry_name(b"caf\x82", 0), "caf\u{e9}");
        assert_eq!(
            entry_name(b"\x80\xe1\xf8\xff", 0),
            "\u{c7}\u{df}\u{b0}\u{a0}"
        );
        // With the flag, bytes that are not UTF-8 are replaced.
        assert_eq!(entry_name(b"a\x82", 0x0800), "a\u{fffd}");
    }

    /// An archive of one entry whose central directory is repeated `copies` times.
    fn with_copies(archive: &[u8], copies: usize) -> Vec<u8> {
        let end = archive.len() - 22;
        let dir_at = le32(archive, end + 16).unwrap() as usize;
        let one = &archive[dir_at..end];
        let mut out = archive[..dir_at].to_vec();
        for _ in 0..copies {
            out.extend_from_slice(one);
        }
        let mut record = archive[end..].to_vec();
        record[8..10].copy_from_slice(&(copies as u16).to_le_bytes());
        record[10..12].copy_from_slice(&(copies as u16).to_le_bytes());
        record[12..16].copy_from_slice(&((one.len() * copies) as u32).to_le_bytes());
        out.extend_from_slice(&record);
        out
    }

    #[test]
    fn entries_that_share_data_are_refused_at_once() {
        // 3000 entries pointing at one stream of a million zeros: inflating each would take
        // a time that grows with the square of the archive.
        let one = pack(&[member("z", &vec![0u8; 1_000_000])]).unwrap();
        let many = with_copies(&one, 3000);
        let start = std::time::Instant::now();
        let err = read_directory(&many).err().expect("refused");
        assert!(format!("{err:?}").contains("overlap"), "{err:?}");
        assert!(start.elapsed().as_secs() < 2);
        // Two copies are as bad, and one is fine.
        assert!(read_directory(&with_copies(&one, 2)).is_err());
        assert_eq!(read_directory(&with_copies(&one, 1)).unwrap().len(), 1);
        // Entries that follow each other are fine.
        let two = pack(&[member("a", b"aaaa"), member("b", b"bbbb")]).unwrap();
        assert_eq!(read_directory(&two).unwrap().len(), 2);
    }

    /// An archive of one stored entry `a.txt` (`hello`) written by Python's `zipfile` with
    /// `force_zip64=True`: the local header has `0xFFFFFFFF` sizes and a Zip64 extra field, the
    /// central directory has the real sizes.
    const PYTHON_FORCE_ZIP64: &str = "504b03042d00000000000000210086a61036ffffffffffffffff05001400612e747874010010000500000000000000050000000000000068656c6c6f504b01022d032d00000000000000210086a610360500000005000000050000000000000000000000800100000000612e747874504b05060000000001000100330000003c0000000000";

    fn unhex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn a_zip64_record_is_unsupported_not_invalid() {
        let archive = unhex(PYTHON_FORCE_ZIP64);
        for err in [
            read_directory(&archive).err().expect("refused"),
            read_entry(&archive, "a.txt", u64::MAX, &mut |_| {}).unwrap_err(),
        ] {
            let text = format!("{err:?}");
            assert!(
                text.contains("Unsupported") && text.contains("Zip64"),
                "{text}"
            );
        }
        // A Zip64 end of central directory locator before the end record is one too, though
        // every number of the end record fits.
        let plain = pack(&[member("a", b"x")]).unwrap();
        let end = plain.len() - 22;
        let mut locator = plain[..end].to_vec();
        locator.extend_from_slice(&ZIP64_LOCATOR.to_le_bytes());
        locator.extend_from_slice(&[0u8; 16]);
        locator.extend_from_slice(&plain[end..]);
        let err = read_directory(&locator).err().expect("refused");
        let text = format!("{err:?}");
        assert!(
            text.contains("Unsupported") && text.contains("Zip64"),
            "{text}"
        );
        // The same archive without a Zip64 record is read.
        assert_eq!(read_directory(&plain).unwrap().len(), 1);
    }

    #[test]
    fn a_local_header_that_disagrees_with_the_directory_is_refused() {
        let archive = pack(&[member("name", b"data")]).unwrap();
        // The name in the local header (at 30).
        let mut other = archive.clone();
        other[30] ^= 1;
        let err = read_directory(&other).err().expect("refused");
        assert!(format!("{err:?}").contains("names another file"), "{err:?}");
        // The size, the CRC and the flags in the local header.
        for at in [14, 18, 22, 6] {
            let mut bad = archive.clone();
            bad[at] ^= 1;
            assert!(read_directory(&bad).is_err(), "byte {at}");
        }
    }

    #[test]
    fn damage_is_found() {
        let archive = pack(&[member("f", &b"some text to damage ".repeat(20))]).unwrap();
        // Flip a byte in the compressed data (after the 30 + 1 byte local header).
        let mut bad = archive.clone();
        bad[35] ^= 0x55;
        assert!(read_entry(&bad, "f", u64::MAX, &mut |_| {}).is_err());
        // Cut short: no end record.
        assert!(read_directory(&archive[..archive.len() - 5]).is_err());
        assert!(read_directory(b"").is_err());
        assert!(read_directory(b"PK\x03\x04 not an archive at all.....").is_err());
        // The CRC is checked.
        let mut crc = archive.clone();
        let at = crc.len() - 22 - 46 - 1 + 16;
        crc[at] ^= 1;
        assert!(read_entry(&crc, "f", u64::MAX, &mut |_| {}).is_err());
    }

    #[test]
    fn the_limit_applies_to_the_declared_and_the_real_size() {
        let archive = pack(&[member("z", &vec![0u8; 5_000_000])]).unwrap();
        assert!(archive.len() < 20_000);
        assert!(matches!(
            read_entry(&archive, "z", 1000, &mut |_| {}).map_err(|e| format!("{e:?}")),
            Err(m) if m.contains("TooLarge")
        ));
        assert_eq!(
            read_entry(&archive, "z", 5_000_000, &mut |_| {})
                .unwrap()
                .len(),
            5_000_000
        );
        // An entry that lies about its size (the declared size is patched down) is stopped.
        let mut lying = archive.clone();
        let central = lying.len() - 22 - 46 - 1;
        lying[central + 24..central + 28].copy_from_slice(&100u32.to_le_bytes());
        assert!(read_entry(&lying, "z", u64::MAX, &mut |_| {}).is_err());
    }

    /// A folder of this test's own under the system's temporary folder.
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("colibri_zip_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn nothing_is_written_through_a_symbolic_link() {
        let base = scratch("symlink");
        let (out, outside) = (base.join("out"), base.join("outside"));
        std::fs::create_dir_all(&out).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        // `out/dir` leads outside, and so does the file `out/file`.
        std::os::unix::fs::symlink(&outside, out.join("dir")).unwrap();
        std::fs::write(outside.join("target.txt"), "original").unwrap();
        std::os::unix::fs::symlink(outside.join("target.txt"), out.join("file")).unwrap();
        for name in ["dir/evil.txt", "file"] {
            let archive = pack(&[member(name, b"overwritten")]).unwrap();
            let err = extract(&archive, out.to_str().unwrap(), u64::MAX, &mut |_| {}).unwrap_err();
            assert!(format!("{err:?}").contains("Unsafe"), "{name}: {err:?}");
        }
        assert!(!outside.join("evil.txt").exists());
        assert_eq!(
            std::fs::read_to_string(outside.join("target.txt")).unwrap(),
            "original"
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_bad_name_late_in_the_archive_writes_nothing_at_all() {
        let base = scratch("late");
        let out = base.join("out");
        // `pack` refuses such names, so the archive is made by patching a good one, in the local
        // header and in the central directory.
        let mut archive = pack(&[member("a.txt", b"first"), member("b.txt", b"second")]).unwrap();
        for at in [
            archive.windows(5).position(|w| w == b"b.txt").unwrap(),
            archive.windows(5).rposition(|w| w == b"b.txt").unwrap(),
        ] {
            archive[at..at + 5].copy_from_slice(b"/b.tx");
        }
        let err = extract(&archive, out.to_str().unwrap(), u64::MAX, &mut |_| {}).unwrap_err();
        assert!(format!("{err:?}").contains("Unsafe"), "{err:?}");
        assert!(!out.exists() && !out.join("a.txt").exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn create_and_extract_agree_on_a_tree() {
        let base = scratch("tree");
        let src = base.join("src");
        std::fs::create_dir_all(src.join("d/e")).unwrap();
        std::fs::write(src.join("d/e/f.txt"), "deep").unwrap();
        std::fs::write(src.join("top.txt"), "top").unwrap();
        let archive = base.join("a.zip");
        create(
            archive.to_str().unwrap(),
            src.to_str().unwrap(),
            &["d".into(), "top.txt".into()],
            &mut |_| {},
        )
        .unwrap();
        let data = std::fs::read(&archive).unwrap();
        let names: Vec<_> = read_directory(&data)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["d/", "d/e/", "d/e/f.txt", "top.txt"]);
        let out = base.join("out");
        extract(&data, out.to_str().unwrap(), u64::MAX, &mut |_| {}).unwrap();
        assert_eq!(
            std::fs::read_to_string(out.join("d/e/f.txt")).unwrap(),
            "deep"
        );
        assert_eq!(std::fs::read_to_string(out.join("top.txt")).unwrap(), "top");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn create_refuses_a_top_level_or_intermediate_symbolic_link() {
        let base = scratch("create_symlink");
        let (src, outside) = (base.join("src"), base.join("outside"));
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "secret").unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), src.join("link.txt")).unwrap();
        std::os::unix::fs::symlink(&outside, src.join("dir_link")).unwrap();
        let archive = base.join("out.zip");

        for bad in ["link.txt", "dir_link", "dir_link/secret.txt"] {
            let err = create(
                archive.to_str().unwrap(),
                src.to_str().unwrap(),
                &[bad.into()],
                &mut |_| {},
            )
            .unwrap_err();
            assert!(format!("{err:?}").contains("Unsupported"), "{bad}: {err:?}");
            assert!(!archive.exists(), "{bad} should not create an archive");
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn extract_refuses_when_root_is_a_symbolic_link() {
        let base = scratch("extract_root_symlink");
        let outside = base.join("outside");
        let link = base.join("link");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let archive = pack(&[member("evil.txt", b"pwned")]).unwrap();
        let err = extract(&archive, link.to_str().unwrap(), u64::MAX, &mut |_| {}).unwrap_err();
        assert!(format!("{err:?}").contains("Unsafe"), "{err:?}");
        assert!(!outside.join("evil.txt").exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn writer_refuses_entry_names_longer_than_u16_max() {
        let long_name = "a".repeat(usize::from(u16::MAX) + 1);
        let err = pack(&[member(&long_name, b"x")]).unwrap_err();
        assert!(format!("{err:?}").contains("Unsupported"), "{err:?}");
    }

    #[test]
    fn create_handles_a_deep_directory_tree_iteratively() {
        let base = scratch("deep_tree");
        let src = base.join("src");
        let mut cur = src.join("d");
        for i in 0..120 {
            cur = cur.join(format!("l{i}"));
        }
        std::fs::create_dir_all(&cur).unwrap();
        std::fs::write(cur.join("leaf.txt"), "ok").unwrap();
        let archive = base.join("deep.zip");
        create(
            archive.to_str().unwrap(),
            src.to_str().unwrap(),
            &["d".into()],
            &mut |_| {},
        )
        .unwrap();
        let data = std::fs::read(&archive).unwrap();
        let entries = read_directory(&data).unwrap();
        assert!(entries.last().unwrap().name.ends_with("/leaf.txt"));
        std::fs::remove_dir_all(&base).unwrap();
    }
}
