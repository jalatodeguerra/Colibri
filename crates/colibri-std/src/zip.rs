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
//!   written, and a name that is empty, absolute (`/etc/x`, `C:/x`, `\x`) or has a `..` part is
//!   `zip.Error.Unsafe` ("zip slip"); `\` counts as `/`. Nothing is ever written through a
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

use crate::deflate::{DEFAULT_LIMIT, InflateError, crc32, deflate, inflate_prefix};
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
    offset: u32,
}

impl Raw {
    fn is_dir(&self) -> bool {
        self.name.ends_with('/') || self.name.ends_with('\\')
    }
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
    if total == Some(0xFFFF) || dir_size == u32::MAX || dir_at == u32::MAX {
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
        let raw = Raw {
            name: String::from_utf8_lossy(name).into_owned(),
            flags: field16(8)?,
            method: field16(10)?,
            crc: field32(16)?,
            compressed: field32(20)?,
            size: field32(24)?,
            offset: field32(42)?,
        };
        if raw.compressed == u32::MAX || raw.size == u32::MAX || raw.offset == u32::MAX {
            return Err(unsupported("a Zip64 entry"));
        }
        entries.push(raw);
        at += 46 + name_len + extra_len + comment_len;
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

/// The contents of an entry. The entry must expand to at most `limit` bytes.
fn contents(data: &[u8], raw: &Raw, limit: u64) -> Result<Vec<u8>, TypedError> {
    let name = &raw.name;
    if raw.flags & 0x41 != 0 {
        return Err(unsupported(format!("the encrypted entry `{name}`")));
    }
    if u64::from(raw.size) > limit {
        return Err(too_large(limit));
    }
    let broken = |what: &str| invalid(format!("`{name}`: {what}"));
    let at = raw.offset as usize;
    if le32(data, at) != Some(LOCAL) {
        return Err(broken("its local header is missing"));
    }
    let skip = le16(data, at + 26).zip(le16(data, at + 28));
    let Some((name_len, extra_len)) = skip else {
        return Err(broken("its local header is cut short"));
    };
    let start = at + 30 + name_len as usize + extra_len as usize;
    let packed = start
        .checked_add(raw.compressed as usize)
        .and_then(|end| data.get(start..end))
        .ok_or_else(|| broken("its data is outside the file"))?;
    let out = match raw.method {
        0 => {
            if raw.compressed != raw.size {
                return Err(broken("its stored size disagrees with its size"));
            }
            packed.to_vec()
        }
        8 => match inflate_prefix(packed, u64::from(raw.size)) {
            Ok((out, _)) => out,
            Err(InflateError::TooLarge) => {
                return Err(broken("it expands to more than the size it declares"));
            }
            Err(InflateError::Corrupt) => {
                return Err(broken("its compressed data is damaged"));
            }
        },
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

fn read_entry(data: &[u8], name: &str, limit: u64) -> Result<Vec<u8>, TypedError> {
    let entries = read_directory(data)?;
    let raw = entries
        .iter()
        .rev()
        .find(|e| e.name == name)
        .ok_or_else(|| {
            Kind::NotFound.error(format!("zip: the archive has no entry named `{name}`"))
        })?;
    contents(data, raw, limit)
}

fn limit_arg(max: i64) -> Result<u64, TypedError> {
    u64::try_from(max).map_err(|_| {
        Kind::Argument.error(format!("zip: the limit is {max}, it cannot be negative"))
    })
}

/// The parts of an entry name, checked: no empty name, no absolute name, no `..`.
fn safe_parts(name: &str) -> Result<Vec<String>, String> {
    if name.is_empty() {
        return Err("the name is empty".into());
    }
    if name.contains('\0') {
        return Err("the name has a NUL character".into());
    }
    let unified = name.replace('\\', "/");
    let drive = unified.as_bytes();
    if unified.starts_with('/')
        || (drive.len() >= 2 && drive[0].is_ascii_alphabetic() && drive[1] == b':')
    {
        return Err("the name is an absolute path".into());
    }
    let mut parts = Vec::new();
    for part in unified.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err("the name goes up out of the folder with `..`".into()),
            p => parts.push(p.to_string()),
        }
    }
    if parts.is_empty() {
        return Err("the name has no file name".into());
    }
    Ok(parts)
}

fn unsafe_name(name: &str, why: &str) -> TypedError {
    Kind::Unsafe.error(format!(
        "zip: unsafe entry name `{}`: {why}",
        name.escape_debug()
    ))
}

/// Refuses a path whose existing parts under `root` include a symbolic link.
fn check_no_links(root: &Path, parts: &[String]) -> Result<(), TypedError> {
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

fn extract(data: &[u8], folder: &str, limit: u64) -> Result<(), TypedError> {
    let entries = read_directory(data)?;
    // Everything is checked before the first byte is written.
    let mut targets = Vec::with_capacity(entries.len());
    let mut declared = 0u64;
    for raw in &entries {
        let parts = safe_parts(&raw.name).map_err(|why| unsafe_name(&raw.name, &why))?;
        declared = declared.saturating_add(u64::from(raw.size));
        targets.push(parts);
    }
    if declared > limit {
        return Err(too_large(limit));
    }
    let root = Path::new(folder);
    std::fs::create_dir_all(root).map_err(|e| io_error("create the folder", folder, &e))?;
    let mut budget = limit;
    for (raw, parts) in entries.iter().zip(&targets) {
        check_no_links(root, parts)?;
        let mut target = root.to_path_buf();
        target.extend(parts);
        let shown = target.to_string_lossy().into_owned();
        if raw.is_dir() {
            std::fs::create_dir_all(&target)
                .map_err(|e| io_error("create the folder", &shown, &e))?;
            continue;
        }
        let body = contents(data, raw, budget)?;
        budget -= body.len() as u64;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| io_error("create the folder", &parent.to_string_lossy(), &e))?;
        }
        std::fs::write(&target, &body).map_err(|e| io_error("write", &shown, &e))?;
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
        if u32::try_from(data.len()).is_err() || self.out.len() > (u32::MAX / 2) as usize {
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
        let (crc, size, csize) = (crc32(0, data), data.len() as u32, packed.len() as u32);
        let offset = self.out.len() as u32;
        let name_bytes = name.as_bytes();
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
        o.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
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
        c.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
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
        if at
            .checked_add(self.central.len())
            .is_none_or(|n| n > (u32::MAX / 2) as usize)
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
        let dir = m.name.ends_with('/') || m.name.ends_with('\\');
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
fn add_path(w: &mut Writer, path: &Path, name: &str, top: bool) -> Result<(), TypedError> {
    let shown = path.to_string_lossy().into_owned();
    let meta = if top {
        std::fs::metadata(path)
    } else {
        std::fs::symlink_metadata(path)
    }
    .map_err(|e| io_error("look at", &shown, &e))?;
    if meta.file_type().is_symlink() {
        return Err(unsupported(format!(
            "the symbolic link `{shown}` in a folder"
        )));
    }
    if meta.is_dir() {
        w.add(&format!("{name}/"), &[], true)?;
        let mut names = Vec::new();
        for entry in std::fs::read_dir(path).map_err(|e| io_error("list", &shown, &e))? {
            let entry = entry.map_err(|e| io_error("list", &shown, &e))?;
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        names.sort();
        for child in names {
            add_path(w, &path.join(&child), &format!("{name}/{child}"), false)?;
        }
    } else if meta.is_file() {
        let data = std::fs::read(path).map_err(|e| io_error("read", &shown, &e))?;
        w.add(name, &data, false)?;
    } else {
        return Err(unsupported(format!(
            "`{shown}`, which is neither a file nor a folder"
        )));
    }
    Ok(())
}

fn create(archive: &str, folder: &str, names: &[String]) -> Result<(), TypedError> {
    let mut w = Writer::new();
    for name in names {
        let parts = safe_parts(name).map_err(|why| unsafe_name(name, &why))?;
        let mut path = Path::new(folder).to_path_buf();
        path.extend(&parts);
        add_path(&mut w, &path, &parts.join("/"), true)?;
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
        m.register_fn_named("read", ["data", "name"], |data: Bytes, name: String| {
            read_entry(&data, &name, DEFAULT_LIMIT).map(Bytes)
        }),
    )?;
    plain(m.register_fn_named(
        "read_up_to",
        ["data", "name", "max_bytes"],
        |data: Bytes, name: String, max: i64| read_entry(&data, &name, limit_arg(max)?).map(Bytes),
    ))?;
    plain(
        m.register_fn_named("pack", ["members"], |members: Vec<Member>| {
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
            ["path", "name"],
            |cx: &mut Ctx, path: String, name: String| {
                let data = read_file(cx, &path)?;
                read_entry(&data, &name, DEFAULT_LIMIT).map(Bytes)
            },
        ),
    )?;
    needs(
        Cap::Fs,
        m.register_fn_named(
            "read_file_up_to",
            ["path", "name", "max_bytes"],
            |cx: &mut Ctx, path: String, name: String, max: i64| {
                let limit = limit_arg(max)?;
                let data = read_file(cx, &path)?;
                read_entry(&data, &name, limit).map(Bytes)
            },
        ),
    )?;
    needs(
        Cap::Fs,
        m.register_fn_named(
            "extract_file",
            ["path", "folder"],
            |cx: &mut Ctx, path: String, folder: String| {
                let data = read_file(cx, &path)?;
                extract(&data, &folder, DEFAULT_LIMIT)
            },
        ),
    )?;
    needs(
        Cap::Fs,
        m.register_fn_named(
            "extract_file_up_to",
            ["path", "folder", "max_bytes"],
            |cx: &mut Ctx, path: String, folder: String, max: i64| {
                let limit = limit_arg(max)?;
                let data = read_file(cx, &path)?;
                extract(&data, &folder, limit)
            },
        ),
    )?;
    needs(
        Cap::Fs,
        m.register_fn_named(
            "create_file",
            ["archive", "folder", "names"],
            |archive: String, folder: String, names: Vec<String>| create(&archive, &folder, &names),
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
        assert_eq!(read_entry(&archive, "a.txt", 100).unwrap(), b"hello");
        assert_eq!(read_entry(&archive, "dir/b.bin", u64::MAX).unwrap(), big);
        assert_eq!(read_entry(&archive, "empty", 0).unwrap(), b"");
        assert!(read_entry(&archive, "nope", 100).is_err());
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
        assert_eq!(read_entry(&archive, "hi.txt", 100).unwrap(), b"hi\n");
        assert_eq!(
            read_entry(&archive, "d/rep.txt", 1000).unwrap(),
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
        assert_eq!(parts("./a//b/").unwrap(), ["a", "b"]);
        assert_eq!(parts("a\\b").unwrap(), ["a", "b"]);
        for bad in [
            "",
            "/",
            "/etc/passwd",
            "..",
            "../x",
            "a/../../x",
            "a/..",
            "\\x",
            "C:/x",
            "c:\\x",
            "a\0b",
            "./",
            "\\\\server\\share",
        ] {
            assert!(parts(bad).is_err(), "{bad:?}");
        }
        assert!(pack(&[member("../x", b"1")]).is_err());
        assert!(pack(&[member("d/", b"data")]).is_err());
    }

    #[test]
    fn damage_is_found() {
        let archive = pack(&[member("f", &b"some text to damage ".repeat(20))]).unwrap();
        // Flip a byte in the compressed data (after the 30 + 1 byte local header).
        let mut bad = archive.clone();
        bad[35] ^= 0x55;
        assert!(read_entry(&bad, "f", u64::MAX).is_err());
        // Cut short: no end record.
        assert!(read_directory(&archive[..archive.len() - 5]).is_err());
        assert!(read_directory(b"").is_err());
        assert!(read_directory(b"PK\x03\x04 not an archive at all.....").is_err());
        // The CRC is checked.
        let mut crc = archive.clone();
        let at = crc.len() - 22 - 46 - 1 + 16;
        crc[at] ^= 1;
        assert!(read_entry(&crc, "f", u64::MAX).is_err());
    }

    #[test]
    fn the_limit_applies_to_the_declared_and_the_real_size() {
        let archive = pack(&[member("z", &vec![0u8; 5_000_000])]).unwrap();
        assert!(archive.len() < 20_000);
        assert!(matches!(
            read_entry(&archive, "z", 1000).map_err(|e| format!("{e:?}")),
            Err(m) if m.contains("TooLarge")
        ));
        assert_eq!(
            read_entry(&archive, "z", 5_000_000).unwrap().len(),
            5_000_000
        );
        // An entry that lies about its size (the declared size is patched down) is stopped.
        let mut lying = archive.clone();
        let central = lying.len() - 22 - 46 - 1;
        lying[central + 24..central + 28].copy_from_slice(&100u32.to_le_bytes());
        assert!(read_entry(&lying, "z", u64::MAX).is_err());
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
            let err = extract(&archive, out.to_str().unwrap(), u64::MAX).unwrap_err();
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
        // `pack` refuses such names, so the archive is made by patching a good one: the last
        // `b.txt` is the name in the central directory, which is the one that counts.
        let mut archive = pack(&[member("a.txt", b"first"), member("b.txt", b"second")]).unwrap();
        let at = archive.windows(5).rposition(|w| w == b"b.txt").unwrap();
        archive[at..at + 5].copy_from_slice(b"/b.tx");
        let err = extract(&archive, out.to_str().unwrap(), u64::MAX).unwrap_err();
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
        extract(&data, out.to_str().unwrap(), u64::MAX).unwrap();
        assert_eq!(
            std::fs::read_to_string(out.join("d/e/f.txt")).unwrap(),
            "deep"
        );
        assert_eq!(std::fs::read_to_string(out.join("top.txt")).unwrap(), "top");
        std::fs::remove_dir_all(&base).unwrap();
    }
}
