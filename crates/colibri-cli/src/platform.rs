//! The platforms `colibri build` can write for (`--target`), and the checks on a runner that is
//! not the running `colibri` (`--runner`).
//!
//! A runner is looked at without running it, since it may be for another system:
//!
//! - **Format.** The first bytes tell ELF (Linux), PE (Windows) or Mach-O (macOS), and the
//!   machine field tells x86_64 or aarch64. A fat Mach-O is accepted if one of its slices is the
//!   target's architecture (it cannot be signed after the build, see [`crate::macho`]).
//! - **Version.** Every `colibri` holds [`MARKER`], a fixed byte string with its version, in its
//!   data (the build reads it back, so the linker keeps it). [`runner_version`] looks for it in
//!   the file, 1 MiB at a time. A file without it is not a `colibri` of this kind at all.
//!   Two builds of one version number are the same release: a mismatch is judged on the
//!   number alone.

use std::io::{Read, Seek, SeekFrom};

/// The operating systems of the targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    Linux,
    Macos,
    Windows,
}

/// The processors of the targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arch {
    X86_64,
    Aarch64,
}

/// A platform a program can be built for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub os: Os,
    pub arch: Arch,
}

/// Every target, by name.
pub const TARGETS: &[(&str, Target)] = &[
    ("linux-x86_64", Target::new(Os::Linux, Arch::X86_64)),
    ("linux-aarch64", Target::new(Os::Linux, Arch::Aarch64)),
    ("macos-x86_64", Target::new(Os::Macos, Arch::X86_64)),
    ("macos-aarch64", Target::new(Os::Macos, Arch::Aarch64)),
    ("windows-x86_64", Target::new(Os::Windows, Arch::X86_64)),
    ("windows-aarch64", Target::new(Os::Windows, Arch::Aarch64)),
];

impl Target {
    pub const fn new(os: Os, arch: Arch) -> Target {
        Target { os, arch }
    }

    /// The platform this `colibri` runs on, if it is one of the targets.
    pub fn host() -> Option<Target> {
        TARGETS.iter().map(|(_, t)| *t).find(|t| {
            t.os_name() == std::env::consts::OS && t.arch_name() == std::env::consts::ARCH
        })
    }

    /// What `@when(os == "..")` compares with.
    pub fn os_name(self) -> &'static str {
        match self.os {
            Os::Linux => "linux",
            Os::Macos => "macos",
            Os::Windows => "windows",
        }
    }

    /// What `@when(arch == "..")` compares with.
    pub fn arch_name(self) -> &'static str {
        match self.arch {
            Arch::X86_64 => "x86_64",
            Arch::Aarch64 => "aarch64",
        }
    }

    /// `linux-x86_64`.
    pub fn name(self) -> String {
        format!("{}-{}", self.os_name(), self.arch_name())
    }

    /// `.exe` for Windows, nothing elsewhere.
    pub fn exe_suffix(self) -> &'static str {
        if self.os == Os::Windows { ".exe" } else { "" }
    }
}

impl std::str::FromStr for Target {
    type Err = String;

    fn from_str(name: &str) -> Result<Target, String> {
        TARGETS
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, t)| *t)
            .ok_or_else(|| {
                let all: Vec<&str> = TARGETS.iter().map(|(n, _)| *n).collect();
                format!("unknown target `{name}` (one of: {})", all.join(", "))
            })
    }
}

fn describe(os: &str, arch: &str) -> String {
    format!("{os} {arch}")
}

/// What a runner is: the executable `colibri build` copies, or the shared library (`.so`,
/// `.dll`, `.dylib`) that `colibri build --lib` copies. The library is told from an executable
/// by the file's own header: a PE with the DLL flag, a Mach-O dylib or bundle (in a fat file,
/// the slice of the target), and an ELF `ET_DYN` that is no position-independent executable
/// (see [`elf_dyn_kind`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunnerKind {
    Executable,
    Library,
}

impl RunnerKind {
    /// How a message names it.
    pub fn noun(self) -> &'static str {
        match self {
            RunnerKind::Executable => "an executable",
            RunnerKind::Library => "a shared library",
        }
    }

    /// The file name suffix a library of `target` has: `.so`, `.dll` or `.dylib`.
    pub fn library_suffix(target: Target) -> &'static str {
        match target.os {
            Os::Linux => ".so",
            Os::Windows => ".dll",
            Os::Macos => ".dylib",
        }
    }
}

/// Checks that the file is an executable of `target`'s format and processor.
pub fn check_format<R: Read + Seek>(file: &mut R, target: Target) -> Result<(), String> {
    check_format_of(file, target, RunnerKind::Executable)
}

/// What the header of a runner says, for a target and the kind of runner asked for.
struct Header {
    /// The file is of the target's system and processor.
    matches: bool,
    /// What it is, for a message (`a Linux (ELF) program for x86_64`).
    what: String,
    /// Whether the header says it is a shared library: `Some(true)` it is, `Some(false)` it is
    /// not, `None` it does not say clearly enough (then either kind is taken).
    lib: Option<bool>,
}

/// [`check_format`] for a runner of `kind`: the executable that `--runner` copies, or the shared
/// library that `--lib --runner` copies. Both have the format and processor of `target`.
pub fn check_format_of<R: Read + Seek>(
    file: &mut R,
    target: Target,
    kind: RunnerKind,
) -> Result<(), String> {
    let io = |e: std::io::Error| format!("cannot read the runner: {e}");
    let wrong = |found: &str| {
        format!(
            "the runner is {found}, not {} for {}",
            kind.noun(),
            target.name()
        )
    };
    let Some(header) = inspect(file, target, kind).map_err(io)? else {
        return Err(wrong(&format!(
            "not {} of a known kind (ELF, PE or Mach-O)",
            kind.noun()
        )));
    };
    if !header.matches {
        return Err(wrong(&header.what));
    }
    match header.lib {
        Some(is_lib) if is_lib != (kind == RunnerKind::Library) => {
            let found = if is_lib {
                RunnerKind::Library
            } else {
                RunnerKind::Executable
            };
            Err(format!(
                "the runner is {} ({}), not {} for {}",
                found.noun(),
                header.what,
                kind.noun(),
                target.name()
            ))
        }
        _ => Ok(()),
    }
}

/// Whether the file is, by its header, a shared library of this platform (and so no runner
/// that `colibri run --runner` can start). A file whose header does not say is not one.
pub fn says_library<R: Read + Seek>(file: &mut R) -> std::io::Result<bool> {
    let Some(host) = Target::host() else {
        return Ok(false);
    };
    Ok(inspect(file, host, RunnerKind::Executable)?
        .is_some_and(|h| h.matches && h.lib == Some(true)))
}

/// The header of the file, as seen for `target` and `kind` (`None`: not ELF, PE or Mach-O, or
/// cut short before its format can be told).
fn inspect<R: Read + Seek>(
    file: &mut R,
    target: Target,
    kind: RunnerKind,
) -> std::io::Result<Option<Header>> {
    let mut start = [0u8; 64];
    file.seek(SeekFrom::Start(0))?;
    let n = read_up_to(file, &mut start)?;
    let start = &start[..n];
    let header = |matches: bool, os: &str, arch: &str, lib: Option<bool>| {
        Ok(Some(Header {
            matches,
            what: describe(os, arch),
            lib,
        }))
    };
    if start.starts_with(b"\x7fELF") && n >= 20 {
        // Class 2 is 64-bit and data 1 little-endian: the only kind `colibri` is built as.
        if start[4] != 2 || start[5] != 1 {
            return Ok(Some(Header {
                matches: false,
                what: "a Linux (ELF) program that is not 64-bit little-endian".to_string(),
                lib: None,
            }));
        }
        let machine = u16::from_le_bytes([start[18], start[19]]);
        let arch = match machine {
            0x3e => "x86_64",
            0xb7 => "aarch64",
            _ => "another processor",
        };
        // `e_type`: 3 is `ET_DYN`, a shared library or a position-independent executable (told
        // apart by `elf_dyn_kind`); 2 is `ET_EXEC`.
        let e_type = u16::from_le_bytes([start[16], start[17]]);
        let lib = match (e_type, kind) {
            (3, _) => elf_dyn_kind(file, start)?,
            (2, _) => Some(false),
            // Another type of file: never a library; not judged for an executable, as before.
            (_, RunnerKind::Library) => Some(false),
            (_, RunnerKind::Executable) => None,
        };
        return header(
            target.os == Os::Linux && arch == target.arch_name(),
            "a Linux (ELF) program for",
            arch,
            lib,
        );
    }
    if start.starts_with(b"MZ") && n >= 64 {
        let at = u32::from_le_bytes([start[60], start[61], start[62], start[63]]);
        let mut pe = [0u8; 24];
        file.seek(SeekFrom::Start(u64::from(at)))?;
        let got = read_up_to(file, &mut pe)?;
        if got >= 6 && &pe[..4] == b"PE\0\0" {
            let arch = match u16::from_le_bytes([pe[4], pe[5]]) {
                0x8664 => "x86_64",
                0xaa64 => "aarch64",
                _ => "another processor",
            };
            // The characteristics of the file header: `IMAGE_FILE_DLL` is 0x2000. A header cut
            // short before them is no library; for an executable it is not judged, as before.
            let lib = if got >= 24 {
                Some(u16::from_le_bytes([pe[22], pe[23]]) & 0x2000 != 0)
            } else {
                (kind == RunnerKind::Library).then_some(false)
            };
            return header(
                target.os == Os::Windows && arch == target.arch_name(),
                "a Windows (PE) program for",
                arch,
                lib,
            );
        }
    }
    let cpu = |t: u32| match t {
        0x0100_0007 => "x86_64",
        0x0100_000c => "aarch64",
        _ => "another processor",
    };
    // `filetype` of a thin Mach-O header: 6 is a dylib and 8 a bundle (what a plug-in is); 2 is
    // an executable. Another kind of file (or a header cut short) is never a library, and is not
    // judged for an executable, as before.
    let macho_lib = |head: &[u8]| {
        let file_type = head
            .get(12..16)
            .map_or(0, |t| u32::from_le_bytes([t[0], t[1], t[2], t[3]]));
        match file_type {
            6 | 8 => Some(true),
            2 => Some(false),
            _ => (kind == RunnerKind::Library).then_some(false),
        }
    };
    if start.starts_with(&[0xcf, 0xfa, 0xed, 0xfe]) && n >= 8 {
        let arch = cpu(u32::from_le_bytes([start[4], start[5], start[6], start[7]]));
        return header(
            target.os == Os::Macos && arch == target.arch_name(),
            "a macOS (Mach-O) program for",
            arch,
            macho_lib(start),
        );
    }
    if start.starts_with(&[0xca, 0xfe, 0xba, 0xbe]) && n >= 8 {
        // A fat file: a list of slices. (Java class files start the same way, with a small
        // number that is not a count of slices.)
        let count = u32::from_be_bytes([start[4], start[5], start[6], start[7]]) as usize;
        if (1..=16).contains(&count) {
            let mut table = vec![0u8; count * 20];
            file.seek(SeekFrom::Start(8))?;
            let got = read_up_to(file, &mut table)?;
            let slices: Vec<(&str, u32)> = table[..got - got % 20]
                .chunks(20)
                .map(|e| {
                    let at = u32::from_be_bytes([e[8], e[9], e[10], e[11]]);
                    (cpu(u32::from_be_bytes([e[0], e[1], e[2], e[3]])), at)
                })
                .collect();
            let archs: Vec<&str> = slices.iter().map(|(arch, _)| *arch).collect();
            // The kind is the one of the slice of the target, from its own header.
            let lib = match slices.iter().find(|(arch, _)| *arch == target.arch_name()) {
                Some((_, at)) => {
                    let mut head = [0u8; 16];
                    file.seek(SeekFrom::Start(u64::from(*at)))?;
                    let got = read_up_to(file, &mut head)?;
                    if head[..got].starts_with(&[0xcf, 0xfa, 0xed, 0xfe]) {
                        macho_lib(&head[..got])
                    } else {
                        (kind == RunnerKind::Library).then_some(false)
                    }
                }
                None => None,
            };
            return header(
                target.os == Os::Macos && archs.contains(&target.arch_name()),
                "a macOS (Mach-O) program for",
                &archs.join("+"),
                lib,
            );
        }
    }
    Ok(None)
}

/// Whether an ELF `ET_DYN` file is a shared library (`Some(true)`) or a position-independent
/// executable (`Some(false)`), from its program headers: an executable asks for a program
/// interpreter (`PT_INTERP`, the dynamic loader) or says `DF_1_PIE` in its dynamic section
/// (what the loader looks at to refuse to `dlopen` it). Without either, a file whose entry point
/// is 0 is a library; one with an entry point is not judged (`None`): a static
/// position-independent executable built by an old linker looks like that, and so does a library
/// that can also be started (`libc.so.6`). `start` is the first 64 bytes (or fewer) of the file.
fn elf_dyn_kind<R: Read + Seek>(file: &mut R, start: &[u8]) -> std::io::Result<Option<bool>> {
    const PT_DYNAMIC: u32 = 2;
    const PT_INTERP: u32 = 3;
    const DT_NULL: u64 = 0;
    const DT_FLAGS_1: u64 = 0x6fff_fffb;
    const DF_1_PIE: u64 = 0x0800_0000;
    /// More than any real program header table or dynamic section reads.
    const MAX_READ: u64 = 64 * 1024;
    if start.len() < 64 {
        return Ok(None);
    }
    let u16_at = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
    let u32_at = |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().expect("4"));
    let u64_at = |b: &[u8], at: usize| u64::from_le_bytes(b[at..at + 8].try_into().expect("8"));
    let entry = u64_at(start, 24);
    let ph_off = u64_at(start, 32);
    let ph_size = u64::from(u16_at(start, 54));
    let ph_count = u64::from(u16_at(start, 56));
    // A table that is too large to be real, entries too small to hold a 64-bit program header,
    // or a place no file has, say nothing either way.
    let beyond = |offset: u64| i64::try_from(offset).is_err();
    if ph_count > 0 && (ph_size < 56 || ph_size * ph_count > MAX_READ || beyond(ph_off)) {
        return Ok(None);
    }
    let mut table = vec![0u8; usize::try_from(ph_size * ph_count).unwrap_or(0)];
    if !table.is_empty() {
        file.seek(SeekFrom::Start(ph_off))?;
        if read_up_to(file, &mut table)? < table.len() {
            return Ok(None);
        }
    }
    let mut dynamic = None;
    for at in (0..table.len()).step_by(usize::try_from(ph_size.max(1)).unwrap_or(1)) {
        match u32_at(&table, at) {
            PT_INTERP => return Ok(Some(false)),
            PT_DYNAMIC => dynamic = Some((u64_at(&table, at + 8), u64_at(&table, at + 32))),
            _ => {}
        }
    }
    if let Some((offset, size)) = dynamic.filter(|(offset, _)| !beyond(*offset)) {
        let mut section = vec![0u8; usize::try_from(size.min(MAX_READ)).unwrap_or(0)];
        file.seek(SeekFrom::Start(offset))?;
        let got = read_up_to(file, &mut section)?;
        for entry in section[..got - got % 16].chunks(16) {
            let (tag, value) = (u64_at(entry, 0), u64_at(entry, 8));
            if tag == DT_NULL {
                break;
            }
            if tag == DT_FLAGS_1 && value & DF_1_PIE != 0 {
                return Ok(Some(false));
            }
        }
    }
    Ok((entry == 0).then_some(true))
}

/// The header of a shared library of this platform, as the checks read it (for tests that need
/// a library runner of the host).
#[cfg(test)]
pub(crate) fn host_library_header() -> Vec<u8> {
    let host = Target::host().expect("the tests run on a platform that is a target");
    let x86 = host.arch == Arch::X86_64;
    match host.os {
        Os::Linux => {
            // `ET_DYN`, entry point 0, no program headers: a library.
            let mut b = vec![0u8; 64];
            b[..4].copy_from_slice(b"\x7fELF");
            b[4] = 2;
            b[5] = 1;
            b[16..18].copy_from_slice(&3u16.to_le_bytes());
            let machine: u16 = if x86 { 0x3e } else { 0xb7 };
            b[18..20].copy_from_slice(&machine.to_le_bytes());
            b
        }
        Os::Windows => {
            let mut b = vec![0u8; 0x100];
            b[..2].copy_from_slice(b"MZ");
            b[60..64].copy_from_slice(&0x80u32.to_le_bytes());
            b[0x80..0x84].copy_from_slice(b"PE\0\0");
            let machine: u16 = if x86 { 0x8664 } else { 0xaa64 };
            b[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
            b[0x96..0x98].copy_from_slice(&0x2022u16.to_le_bytes());
            b
        }
        Os::Macos => {
            let mut b = vec![0xcf, 0xfa, 0xed, 0xfe];
            let cpu: u32 = if x86 { 0x0100_0007 } else { 0x0100_000c };
            b.extend(cpu.to_le_bytes());
            b.resize(64, 0);
            b[12..16].copy_from_slice(&6u32.to_le_bytes());
            b
        }
    }
}

fn read_up_to<R: Read>(file: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        match file.read(&mut buf[got..])? {
            0 => break,
            n => got += n,
        }
    }
    Ok(got)
}

use colibri_pack::marker::VERSION_PREFIX as PREFIX;
pub use colibri_pack::marker::{MARKER, own_version};

/// The version of the `colibri` in a file, if the marker is there: the text between a prefix and
/// a 2 byte, made of the characters a version has. A prefix followed by anything else (the
/// code that looks for it holds the prefix too) is skipped.
pub fn runner_version<R: Read>(file: &mut R) -> std::io::Result<Option<String>> {
    marker_after(file, PREFIX)
}

/// The text of a marker in a file: what follows `prefix` up to a 2 byte (see [`runner_version`],
/// which is this with the version prefix; the bindings marker of a project runner is read the
/// same way).
pub fn marker_after<R: Read>(file: &mut R, prefix: &str) -> std::io::Result<Option<String>> {
    const CHUNK: usize = 1 << 20;
    const KEEP: usize = 96;
    let prefix = prefix.as_bytes();
    let mut buf: Vec<u8> = Vec::with_capacity(CHUNK + KEEP);
    loop {
        let old = buf.len();
        buf.resize(old + CHUNK, 0);
        let got = read_up_to(file, &mut buf[old..])?;
        buf.truncate(old + got);
        let end = buf.len();
        let mut at = 0;
        // A prefix is only judged when its whole version is in the buffer, or the file ended.
        while let Some(found) = buf[at..].windows(prefix.len()).position(|w| w == prefix) {
            let start = at + found + prefix.len();
            let room = &buf[start..end.min(start + 64)];
            match room.iter().position(|b| *b == 2) {
                Some(len)
                    if len > 0
                        && room[..len]
                            .iter()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(b)) =>
                {
                    return Ok(Some(String::from_utf8_lossy(&room[..len]).into_owned()));
                }
                None if got == CHUNK && end - start < 64 => {
                    // The version may go on in the next chunk: keep from here.
                    at += found;
                    break;
                }
                _ => at = start,
            }
        }
        if got < CHUNK {
            return Ok(None);
        }
        let keep_from = at.max(end.saturating_sub(KEEP));
        buf.drain(..keep_from);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn elf(machine: u16) -> Vec<u8> {
        let mut b = vec![0u8; 64];
        b[..4].copy_from_slice(b"\x7fELF");
        b[4] = 2;
        b[5] = 1;
        b[18..20].copy_from_slice(&machine.to_le_bytes());
        b
    }

    fn pe(machine: u16) -> Vec<u8> {
        let mut b = vec![0u8; 0x100];
        b[..2].copy_from_slice(b"MZ");
        b[60..64].copy_from_slice(&0x80u32.to_le_bytes());
        b[0x80..0x84].copy_from_slice(b"PE\0\0");
        b[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
        b
    }

    fn macho(cpu: u32) -> Vec<u8> {
        let mut b = vec![0xcf, 0xfa, 0xed, 0xfe];
        b.extend(cpu.to_le_bytes());
        b.resize(64, 0);
        b
    }

    fn fat(cpus: &[u32]) -> Vec<u8> {
        let mut b = vec![0xca, 0xfe, 0xba, 0xbe];
        b.extend((cpus.len() as u32).to_be_bytes());
        for c in cpus {
            b.extend(c.to_be_bytes());
            b.extend([0u8; 16]);
        }
        b
    }

    fn ok(bytes: &[u8], target: &str) -> Result<(), String> {
        check_format(&mut Cursor::new(bytes), target.parse().unwrap())
    }

    #[test]
    fn a_runner_must_match_the_format_and_the_processor() {
        assert!(ok(&elf(0x3e), "linux-x86_64").is_ok());
        assert!(ok(&elf(0xb7), "linux-aarch64").is_ok());
        assert!(ok(&pe(0x8664), "windows-x86_64").is_ok());
        assert!(ok(&pe(0xaa64), "windows-aarch64").is_ok());
        assert!(ok(&macho(0x0100_0007), "macos-x86_64").is_ok());
        assert!(ok(&macho(0x0100_000c), "macos-aarch64").is_ok());
        assert!(ok(&fat(&[0x0100_0007, 0x0100_000c]), "macos-aarch64").is_ok());
        assert!(ok(&fat(&[0x0100_0007, 0x0100_000c]), "macos-x86_64").is_ok());
        // A 32-bit or big-endian ELF is not taken even when the machine matches.
        let mut small = elf(0x3e);
        small[4] = 1;
        assert!(ok(&small, "linux-x86_64").is_err());
        let mut big = elf(0x3e);
        big[5] = 2;
        assert!(ok(&big, "linux-x86_64").is_err());
        // Wrong processor, wrong system, not an executable.
        assert!(ok(&elf(0x3e), "linux-aarch64").is_err());
        assert!(ok(&pe(0xaa64), "windows-x86_64").is_err());
        assert!(ok(&macho(0x0100_000c), "macos-x86_64").is_err());
        assert!(ok(&fat(&[0x0100_0007]), "macos-aarch64").is_err());
        assert!(ok(&elf(0x3e), "macos-x86_64").is_err());
        assert!(ok(&elf(0x3e), "windows-x86_64").is_err());
        assert!(ok(&pe(0x8664), "linux-x86_64").is_err());
        assert!(ok(&macho(0x0100_0007), "linux-x86_64").is_err());
        assert!(ok(b"#!/bin/sh\necho hi\n", "linux-x86_64").is_err());
        assert!(ok(b"", "linux-x86_64").is_err());
        // A Java class file looks like a fat file with 52 slices.
        assert!(ok(&[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 52], "macos-aarch64").is_err());
        // The message names both sides.
        let e = ok(&elf(0x3e), "windows-aarch64").unwrap_err();
        assert!(e.contains("Linux") && e.contains("windows-aarch64"), "{e}");
    }

    fn lib_ok(bytes: &[u8], target: &str) -> Result<(), String> {
        check_format_of(
            &mut Cursor::new(bytes),
            target.parse().unwrap(),
            RunnerKind::Library,
        )
    }

    fn elf_type(machine: u16, e_type: u16) -> Vec<u8> {
        let mut b = elf(machine);
        b[16..18].copy_from_slice(&e_type.to_le_bytes());
        b
    }

    fn dll(machine: u16, is_dll: bool) -> Vec<u8> {
        let mut b = pe(machine);
        let flags: u16 = if is_dll { 0x2022 } else { 0x0022 };
        b[0x96..0x98].copy_from_slice(&flags.to_le_bytes());
        b
    }

    fn macho_type(cpu: u32, file_type: u32) -> Vec<u8> {
        let mut b = macho(cpu);
        b[12..16].copy_from_slice(&file_type.to_le_bytes());
        b
    }

    #[test]
    fn a_library_runner_must_be_a_shared_library_of_the_target() {
        // The three formats: a shared object, a DLL, a dylib or a bundle.
        assert!(lib_ok(&elf_type(0x3e, 3), "linux-x86_64").is_ok());
        assert!(lib_ok(&elf_type(0xb7, 3), "linux-aarch64").is_ok());
        assert!(lib_ok(&dll(0x8664, true), "windows-x86_64").is_ok());
        assert!(lib_ok(&dll(0xaa64, true), "windows-aarch64").is_ok());
        assert!(lib_ok(&macho_type(0x0100_000c, 6), "macos-aarch64").is_ok());
        assert!(lib_ok(&macho_type(0x0100_0007, 8), "macos-x86_64").is_ok());
        // A fat file: the slice of the target says (see `the_slice_of_the_target_says_...`).
        let both = fat_of(&[(0x0100_0007, 2), (0x0100_000c, 6)]);
        assert!(lib_ok(&both, "macos-aarch64").is_ok());
        // An executable is not a library: a program (`ET_EXEC`), an EXE, a Mach-O executable.
        for (bytes, target) in [
            (elf_type(0x3e, 2), "linux-x86_64"),
            (dll(0x8664, false), "windows-x86_64"),
            (macho_type(0x0100_000c, 2), "macos-aarch64"),
            // What a header that says nothing is (all zeros in `macho`): not a library.
            (macho(0x0100_000c), "macos-aarch64"),
        ] {
            let e = lib_ok(&bytes, target).unwrap_err();
            assert!(e.contains("not a shared library"), "{target}: {e}");
        }
        // And a library is not an executable, where the header tells (a PE, a Mach-O).
        let exe_ok = |bytes: &[u8], target: &str| ok(bytes, target);
        for (bytes, target) in [
            (dll(0x8664, true), "windows-x86_64"),
            (macho_type(0x0100_000c, 6), "macos-aarch64"),
            (macho_type(0x0100_000c, 8), "macos-aarch64"),
        ] {
            let e = exe_ok(&bytes, target).unwrap_err();
            assert!(e.contains("a shared library"), "{target}: {e}");
            assert!(e.contains("not an executable"), "{target}: {e}");
        }
        assert!(exe_ok(&macho_type(0x0100_000c, 2), "macos-aarch64").is_ok());
        assert!(exe_ok(&dll(0x8664, false), "windows-x86_64").is_ok());
        // The platform is still judged: processor and system.
        assert!(lib_ok(&elf_type(0x3e, 3), "linux-aarch64").is_err());
        assert!(lib_ok(&dll(0x8664, true), "windows-aarch64").is_err());
        assert!(lib_ok(&elf_type(0x3e, 3), "windows-x86_64").is_err());
        assert!(lib_ok(b"#!/bin/sh\n", "linux-x86_64").is_err());
        // A 32-bit ELF library is no better than a 32-bit executable.
        let mut small = elf_type(0x3e, 3);
        small[4] = 1;
        assert!(lib_ok(&small, "linux-x86_64").is_err());
        // The file names follow the system.
        let suffix = |t: &str| RunnerKind::library_suffix(t.parse().unwrap());
        assert_eq!(
            [
                suffix("linux-x86_64"),
                suffix("windows-aarch64"),
                suffix("macos-aarch64")
            ],
            [".so", ".dll", ".dylib"]
        );
    }

    /// A fat file whose slices are thin headers of these processors and file types.
    fn fat_of(slices: &[(u32, u32)]) -> Vec<u8> {
        let mut b = vec![0xca, 0xfe, 0xba, 0xbe];
        b.extend((slices.len() as u32).to_be_bytes());
        let at = |i: usize| 0x100 + 0x40 * i as u32;
        for (i, (cpu, _)) in slices.iter().enumerate() {
            b.extend(cpu.to_be_bytes());
            b.extend([0u8; 4]);
            b.extend(at(i).to_be_bytes());
            b.extend(0x40u32.to_be_bytes());
            b.extend([0u8; 4]);
        }
        for (i, (cpu, file_type)) in slices.iter().enumerate() {
            b.resize(at(i) as usize, 0);
            b.extend(macho_type(*cpu, *file_type));
        }
        b
    }

    #[test]
    fn the_slice_of_the_target_says_what_a_fat_file_is() {
        let exe_ok = |bytes: &[u8], target: &str| ok(bytes, target);
        // A dylib for aarch64 next to an executable for x86_64: each target sees its own slice.
        let mixed = fat_of(&[(0x0100_0007, 2), (0x0100_000c, 6)]);
        assert!(lib_ok(&mixed, "macos-aarch64").is_ok());
        let e = lib_ok(&mixed, "macos-x86_64").unwrap_err();
        assert!(
            e.contains("an executable") && e.contains("not a shared library"),
            "{e}"
        );
        assert!(exe_ok(&mixed, "macos-x86_64").is_ok());
        let e = exe_ok(&mixed, "macos-aarch64").unwrap_err();
        assert!(
            e.contains("a shared library") && e.contains("not an executable"),
            "{e}"
        );
        // A slice whose header cannot be read is no library, and not judged as an executable.
        let broken = fat(&[0x0100_000c]);
        assert!(lib_ok(&broken, "macos-aarch64").is_err());
        assert!(exe_ok(&broken, "macos-aarch64").is_ok());
    }

    /// An ELF `ET_DYN` for x86_64 with this entry point, and program headers that ask for an
    /// interpreter (`PT_INTERP`) or not, and a dynamic section with these `DT_FLAGS_1`.
    fn elf_dyn(entry: u64, interp: bool, flags_1: u64) -> Vec<u8> {
        let mut b = elf_type(0x3e, 3);
        let count: u16 = if interp { 2 } else { 1 };
        b[24..32].copy_from_slice(&entry.to_le_bytes());
        b[32..40].copy_from_slice(&64u64.to_le_bytes());
        b[54..56].copy_from_slice(&56u16.to_le_bytes());
        b[56..58].copy_from_slice(&count.to_le_bytes());
        let dynamic = 64 + 56 * u64::from(count);
        let header = |p_type: u32, offset: u64, size: u64| {
            let mut h = vec![0u8; 56];
            h[..4].copy_from_slice(&p_type.to_le_bytes());
            h[8..16].copy_from_slice(&offset.to_le_bytes());
            h[32..40].copy_from_slice(&size.to_le_bytes());
            h
        };
        if interp {
            b.extend(header(3, 0, 0));
        }
        b.extend(header(2, dynamic, 48));
        for (tag, value) in [(0x1e_u64, 8_u64), (0x6fff_fffb, flags_1), (0, 0)] {
            b.extend(tag.to_le_bytes());
            b.extend(value.to_le_bytes());
        }
        b
    }

    #[test]
    fn a_position_independent_executable_is_no_library_and_a_library_no_executable() {
        let exe_ok = |bytes: &[u8]| ok(bytes, "linux-x86_64");
        let lib = |bytes: &[u8]| lib_ok(bytes, "linux-x86_64");
        // What `cargo` makes of a `cdylib`: no interpreter, `DF_1_NOW` only, entry point 0.
        let cdylib = elf_dyn(0, false, 0x1);
        assert!(lib(&cdylib).is_ok());
        let e = exe_ok(&cdylib).unwrap_err();
        assert!(
            e.contains("a shared library") && e.contains("not an executable"),
            "{e}"
        );
        // What it makes of a program (`colibri` itself): an interpreter, `DF_1_PIE`, an entry.
        for pie in [
            elf_dyn(0x1000, true, 0x0800_0001),
            elf_dyn(0x1000, true, 0x1),
            elf_dyn(0x1000, false, 0x0800_0001),
            // A static position-independent program from a linker that sets `DF_1_PIE`.
            elf_dyn(0, false, 0x0800_0000),
        ] {
            assert!(exe_ok(&pie).is_ok());
            let e = lib(&pie).unwrap_err();
            assert!(
                e.contains("an executable") && e.contains("not a shared library"),
                "{e}"
            );
        }
        // Neither an interpreter nor the flag, but an entry point: either kind is taken.
        let unclear = elf_dyn(0x1000, false, 0x1);
        assert!(exe_ok(&unclear).is_ok() && lib(&unclear).is_ok());
        // Program headers that cannot be real are not judged, and never read past their end.
        let mut huge = elf_dyn(0, false, 0);
        huge[56..58].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(exe_ok(&huge).is_ok() && lib(&huge).is_ok());
        let mut small = elf_dyn(0, false, 0);
        small[54..56].copy_from_slice(&8u16.to_le_bytes());
        assert!(exe_ok(&small).is_ok() && lib(&small).is_ok());
        let mut cut = elf_dyn(0x1000, true, 0x0800_0000);
        cut.truncate(100);
        assert!(exe_ok(&cut).is_ok() && lib(&cut).is_ok());
        let mut far = elf_dyn(0, false, 0);
        far[32..40].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(exe_ok(&far).is_ok() && lib(&far).is_ok());
    }

    #[test]
    fn the_running_test_program_is_an_executable_and_no_library() {
        // A real file of this platform: the test program, as the linker made it.
        let host = Target::host().expect("the tests run on a platform that is a target");
        let mut file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
        assert_eq!(check_format(&mut file, host), Ok(()));
        assert!(!says_library(&mut file).unwrap());
        let e = check_format_of(&mut file, host, RunnerKind::Library).unwrap_err();
        assert!(e.contains("not a shared library"), "{e}");
        // And the header of a library of this platform says it is one.
        assert!(says_library(&mut Cursor::new(host_library_header())).unwrap());
    }

    #[test]
    fn the_version_is_found_wherever_the_marker_is() {
        let marker = |v: &str| format!("{PREFIX}{v}\u{2}").into_bytes();
        for pad in [0usize, 5, 1 << 20, (1 << 20) - 3, (2 << 20) + 17] {
            let mut file = vec![7u8; pad];
            file.extend(marker("1.2.3-rc.1+x"));
            file.extend(vec![9u8; 100]);
            let got = runner_version(&mut Cursor::new(&file)).unwrap();
            assert_eq!(got.as_deref(), Some("1.2.3-rc.1+x"), "pad {pad}");
        }
        // Each position around the edge of a chunk.
        for pad in (1 << 20) - 40..(1 << 20) + 2 {
            let mut file = vec![7u8; pad];
            file.extend(marker("0.9.9"));
            let got = runner_version(&mut Cursor::new(&file)).unwrap();
            assert_eq!(got.as_deref(), Some("0.9.9"), "pad {pad}");
        }
    }

    #[test]
    fn a_file_without_a_real_marker_has_no_version() {
        assert_eq!(runner_version(&mut Cursor::new(b"nothing")).unwrap(), None);
        // The prefix alone, or followed by what is not a version, is not a marker.
        let mut file = PREFIX.as_bytes().to_vec();
        file.extend(b"not a version\x02 and more");
        file.extend(PREFIX.as_bytes());
        assert_eq!(runner_version(&mut Cursor::new(&file)).unwrap(), None);
        // A real one after a false one is found.
        file.extend(b"4.5.6\x02");
        assert_eq!(
            runner_version(&mut Cursor::new(&file)).unwrap().as_deref(),
            Some("4.5.6")
        );
    }

    #[test]
    fn this_program_carries_its_own_marker() {
        let exe = std::env::current_exe().unwrap();
        let mut file = std::fs::File::open(exe).unwrap();
        assert_eq!(
            runner_version(&mut file).unwrap().as_deref(),
            Some(env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(own_version(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn targets_have_names_suffixes_and_a_helpful_error() {
        for (name, t) in TARGETS {
            assert_eq!(&t.name(), name);
            assert_eq!(name.parse::<Target>().unwrap(), *t);
        }
        assert_eq!(
            "windows-x86_64".parse::<Target>().unwrap().exe_suffix(),
            ".exe"
        );
        assert_eq!("linux-x86_64".parse::<Target>().unwrap().exe_suffix(), "");
        let e = "plan9-mips".parse::<Target>().unwrap_err();
        assert!(
            e.contains("plan9-mips") && e.contains("macos-aarch64"),
            "{e}"
        );
    }
}
