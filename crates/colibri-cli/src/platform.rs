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
/// by the file's own header (an ELF `ET_DYN`, a PE with the DLL flag, a Mach-O dylib or bundle);
/// an ELF position-independent executable is `ET_DYN` too, so a library given as an
/// executable runner on Linux is not told apart here (a file that cannot be started is what the
/// program that results from it says).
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

/// [`check_format`] for a runner of `kind`: the executable that `--runner` copies, or the shared
/// library that `--lib --runner` copies. Both have the format and processor of `target`.
pub fn check_format_of<R: Read + Seek>(
    file: &mut R,
    target: Target,
    kind: RunnerKind,
) -> Result<(), String> {
    let io = |e: std::io::Error| format!("cannot read the runner: {e}");
    let mut start = [0u8; 64];
    file.seek(SeekFrom::Start(0)).map_err(io)?;
    let n = read_up_to(file, &mut start).map_err(io)?;
    let start = &start[..n];
    let wrong = |found: String| {
        format!(
            "the runner is {found}, not {} for {}",
            kind.noun(),
            target.name()
        )
    };
    // `lib`: whether the file's header says it is a shared library (`None`: it does not say,
    // as in a fat Mach-O, which holds one header per slice).
    let want = |ok: bool, os: &str, arch: &str, lib: Option<bool>| {
        if !ok {
            return Err(wrong(describe(os, arch)));
        }
        match lib {
            Some(is_lib) if is_lib != (kind == RunnerKind::Library) => {
                let found = if is_lib {
                    RunnerKind::Library
                } else {
                    RunnerKind::Executable
                };
                Err(format!(
                    "the runner is {} ({}), not {} for {}",
                    found.noun(),
                    describe(os, arch),
                    kind.noun(),
                    target.name()
                ))
            }
            _ => Ok(()),
        }
    };
    if start.starts_with(b"\x7fELF") && n >= 20 {
        // Class 2 is 64-bit and data 1 little-endian: the only kind `colibri` is built as.
        if start[4] != 2 || start[5] != 1 {
            return Err(wrong(
                "a Linux (ELF) program that is not 64-bit little-endian".to_string(),
            ));
        }
        let machine = u16::from_le_bytes([start[18], start[19]]);
        let arch = match machine {
            0x3e => "x86_64",
            0xb7 => "aarch64",
            _ => "another processor",
        };
        // `e_type`: 3 is `ET_DYN`, which is a shared library or a position-independent
        // executable; 2 is `ET_EXEC`.
        let e_type = u16::from_le_bytes([start[16], start[17]]);
        let lib = match (kind, e_type) {
            (RunnerKind::Library, 3) => Some(true),
            (RunnerKind::Library, _) => Some(false),
            // A PIE and a library are both `ET_DYN`: nothing to say against either.
            (RunnerKind::Executable, _) => None,
        };
        return want(
            target.os == Os::Linux && arch == target.arch_name(),
            "a Linux (ELF) program for",
            arch,
            lib,
        );
    }
    if start.starts_with(b"MZ") && n >= 64 {
        let at = u32::from_le_bytes([start[60], start[61], start[62], start[63]]);
        let mut pe = [0u8; 24];
        file.seek(SeekFrom::Start(u64::from(at))).map_err(io)?;
        let got = read_up_to(file, &mut pe).map_err(io)?;
        if got >= 6 && &pe[..4] == b"PE\0\0" {
            let arch = match u16::from_le_bytes([pe[4], pe[5]]) {
                0x8664 => "x86_64",
                0xaa64 => "aarch64",
                _ => "another processor",
            };
            // The characteristics of the file header: `IMAGE_FILE_DLL` is 0x2000.
            let lib = (got >= 24).then(|| u16::from_le_bytes([pe[22], pe[23]]) & 0x2000 != 0);
            return want(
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
    if start.starts_with(&[0xcf, 0xfa, 0xed, 0xfe]) && n >= 8 {
        let arch = cpu(u32::from_le_bytes([start[4], start[5], start[6], start[7]]));
        // `filetype`: 6 is a dylib and 8 a bundle (what a plug-in is); 2 is an executable.
        let file_type = match start.get(12..16) {
            Some(t) => u32::from_le_bytes([t[0], t[1], t[2], t[3]]),
            None => 0,
        };
        let lib = match file_type {
            6 | 8 => Some(true),
            2 => Some(false),
            // Another kind of file (or a header cut short): not judged for an executable, as
            // before; never a library.
            _ => (kind == RunnerKind::Library).then_some(false),
        };
        return want(
            target.os == Os::Macos && arch == target.arch_name(),
            "a macOS (Mach-O) program for",
            arch,
            lib,
        );
    }
    if start.starts_with(&[0xca, 0xfe, 0xba, 0xbe]) && n >= 8 {
        // A fat file: a list of slices. (Java class files start the same way, with a small
        // number that is not a count of slices.)
        let count = u32::from_be_bytes([start[4], start[5], start[6], start[7]]) as usize;
        if (1..=16).contains(&count) {
            let mut table = vec![0u8; count * 20];
            file.seek(SeekFrom::Start(8)).map_err(io)?;
            let got = read_up_to(file, &mut table).map_err(io)?;
            let archs: Vec<&str> = table[..got - got % 20]
                .chunks(20)
                .map(|e| cpu(u32::from_be_bytes([e[0], e[1], e[2], e[3]])))
                .collect();
            return want(
                target.os == Os::Macos && archs.contains(&target.arch_name()),
                "a macOS (Mach-O) program for",
                &archs.join("+"),
                None,
            );
        }
    }
    Err(wrong(format!(
        "not {} of a known kind (ELF, PE or Mach-O)",
        kind.noun()
    )))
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
        // A fat file does not say what each slice is: its processors are what is looked at.
        assert!(lib_ok(&fat(&[0x0100_0007, 0x0100_000c]), "macos-aarch64").is_ok());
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
