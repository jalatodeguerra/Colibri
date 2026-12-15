//! Reading a pack from a file on disk: the half of the pack code that does not need the `colibri`
//! tool, so that a library or an executable that embeds the engine (`colibri-runtime`) can find
//! and load its program with this crate alone.
//!
//! Three ways to say which file holds the pack:
//!
//! - [`read_path`]: an explicit path. This is the way when the host tells the library where it
//!   is (a plugin host gives the path of the bundle to the library's `init` call).
//! - [`read_own`]: the running executable (`current_exe`).
//! - [`read_this_library`]: the shared library this code is linked into, found with `dladdr`
//!   (Unix). It is the fallback for an embedder that is told nothing about where it was loaded
//!   from. Windows (`GetModuleHandleExW` with `GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS`, then
//!   `GetModuleFileNameW`) is not written yet: there the function says so, and the path-based
//!   reader is the way.
//!
//! All of them find the pack through [`read_from`], which looks for the trailer at the end of
//! the file, or just before a macOS code signature.
//!
//! Not handled (yet): a Windows program signed with Authenticode has the certificate table after
//! the data, like the macOS signature. The reader would parse the PE headers, take the start of
//! the Certificate Table data directory entry as the end of the file, and look for the trailer
//! before it. That is milestone M4 of the real-time plan; until then a signed `.dll` must be
//! signed after the pack is appended and read by a reader that is given the unsigned length, or
//! not signed.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::{Pack, trailer_ending_at};

/// The trailer of a file, if it has one: where the payload is and how long. `Ok(None)` is an
/// ordinary executable (the check is one seek and one read of 32 bytes).
fn trailer<R: Read + Seek>(file: &mut R) -> Result<Option<(u64, u64)>, String> {
    let io = |e: std::io::Error| format!("cannot read the program's data: {e}");
    let size = file.seek(SeekFrom::End(0)).map_err(io)?;
    if let Some(found) = trailer_ending_at(file, size)? {
        return Ok(Some(found));
    }
    // A program signed on macOS has the signature after the data (see `macho`), and up to a few
    // bytes of padding between the trailer and the signature.
    let Some(end) = crate::macho::signed_end(file, size).map_err(io)? else {
        return Ok(None);
    };
    for pad in 0..=crate::macho::SLACK {
        if let Some(at) = end.checked_sub(pad)
            && let Some(found) = trailer_ending_at(file, at)?
        {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// Where the payload of the pack in a file starts and how long it is (the trailer follows it),
/// found as the reader finds it. For tests.
#[doc(hidden)]
pub fn payload_range<R: Read + Seek>(file: &mut R) -> Result<Option<(u64, u64)>, String> {
    trailer(file)
}

/// Whether a file already holds a pack (a runner must not).
pub fn has_pack<R: Read + Seek>(file: &mut R) -> Result<bool, String> {
    trailer(file).map(|t| t.is_some())
}

/// The pack at the end of a file, `Ok(None)` if there is none, `Err` if there is one and it is
/// damaged. Only the head is read: the assets stay where they are, `assets_at` bytes into the
/// file.
pub fn read_from<R: Read + Seek>(file: &mut R) -> Result<Option<Pack>, String> {
    let Some((offset, len)) = trailer(file)? else {
        return Ok(None);
    };
    let io = |e: std::io::Error| format!("cannot read the program's data: {e}");
    let damaged = |what: &str| format!("the program's data is damaged ({what})");
    file.seek(SeekFrom::Start(offset)).map_err(io)?;
    let mut head_len = [0u8; 8];
    if len < 16 {
        return Err(damaged("it is cut short"));
    }
    file.read_exact(&mut head_len).map_err(io)?;
    let head_len = u64::from_le_bytes(head_len);
    // `len` fits the file: the trailer was checked against its size.
    if head_len > len - 16 {
        return Err(damaged("the head is longer than the data"));
    }
    const MAX_HEAD_LEN: u64 = 64 * 1024 * 1024;
    if head_len > MAX_HEAD_LEN {
        return Err(damaged("the head is too large"));
    }
    let mut head =
        vec![0u8; usize::try_from(head_len + 16).map_err(|_| "the program is too large")?];
    head[..8].copy_from_slice(&head_len.to_le_bytes());
    file.read_exact(&mut head[8..]).map_err(io)?;
    let mut pack = Pack::decode_head(&head, len - 16 - head_len)?;
    pack.assets_at += offset;
    Ok(Some(pack))
}

/// The pack at the end of the file at `path`, with the open file the assets are read from,
/// `Ok(None)` if the file holds none. An error is a file that cannot be opened, or a pack that
/// is damaged or of another format version.
pub fn read_path(path: &Path) -> Result<Option<(Pack, File)>, String> {
    let mut file =
        File::open(path).map_err(|e| format!("cannot open `{}`: {e}", path.display()))?;
    Ok(read_from(&mut file)?.map(|pack| (pack, file)))
}

/// The pack at the end of the running executable, with the open file the assets are read from,
/// if it is a built program.
///
/// Failing to locate or open the running executable (for example an execute-only binary without
/// read permission) returns an error so a built program cannot silently fall through to CLI
/// argument parsing; an ordinary `colibri` binary can open itself, finds no pack marker, and
/// returns `Ok(None)`.
pub fn read_own() -> Result<Option<(Pack, File)>, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("cannot locate the running executable: {e}"))?;
    let mut file = File::open(&exe).map_err(|e| {
        format!(
            "cannot open the running executable `{}`: {e}",
            exe.display()
        )
    })?;
    Ok(read_from(&mut file)?.map(|pack| (pack, file)))
}

/// The path of the executable or shared library that this code is linked into, as the dynamic
/// loader knows it (`dladdr` on the address of a function of this crate). A library that embeds
/// this crate gets its own path, whichever program loaded it.
///
/// The loader reports the name it was given: a library opened with a relative path has a
/// relative path here, which means relative to the folder the process was in when it was
/// loaded; the caller must read the file before changing folders, or use [`read_path`] with the
/// path its host gave it.
#[cfg(unix)]
#[allow(unsafe_code)] // `dladdr`
pub fn this_library_path() -> Result<PathBuf, String> {
    use std::ffi::CStr;
    use std::os::unix::ffi::OsStrExt;

    // `#[inline(never)]` below: the address must be one of this crate's code, which the linker
    // placed in the library that holds it (not in a caller's inlined copy of a closure).
    #[inline(never)]
    fn anchor() {}
    // SAFETY: `Dl_info` is plain data that `dladdr` fills; all zeroes is a valid value of it.
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    // SAFETY: `dladdr` reads the address (it need not be valid code) and writes `info`.
    let found = unsafe { libc::dladdr(anchor as *const () as *const libc::c_void, &mut info) };
    if found == 0 || info.dli_fname.is_null() {
        return Err("the dynamic loader does not know which file this code is in".to_string());
    }
    // SAFETY: on success `dli_fname` is a NUL-terminated string that the loader owns and keeps
    // for as long as the library is loaded, which it is: this code is running from it.
    let name = unsafe { CStr::from_ptr(info.dli_fname) };
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(name.to_bytes())))
}

/// Not written for this system yet (Windows: `GetModuleHandleExW`); read the pack with
/// [`read_path`] and the path the host gives.
#[cfg(not(unix))]
pub fn this_library_path() -> Result<PathBuf, String> {
    Err(
        "finding the library this code is in is not supported on this system yet: \
         use the path the host gives (`colibri_pack::read_path`)"
            .to_string(),
    )
}

/// The pack at the end of the shared library (or executable) that this code is linked into, see
/// [`this_library_path`]: the fallback for an embedder that is not told where it was loaded
/// from.
pub fn read_this_library() -> Result<Option<(Pack, File)>, String> {
    read_path(&this_library_path()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Kind, PackAsset, PackFile, Start};
    use colibri_runtime::BuildCfg;
    use std::io::Write;

    fn sample() -> Pack {
        Pack {
            name: "demo".to_string(),
            start: Start::File("main.colibri".to_string()),
            cfg: BuildCfg::default(),
            files: vec![PackFile {
                kind: Kind::Source,
                path: "main.colibri".to_string(),
                name: "main.colibri".to_string(),
                data: b"print(1)\n".to_vec(),
            }],
            assets: vec![PackAsset::held("a.txt", b"hello".to_vec())],
            assets_at: 0,
        }
    }

    /// A folder of this test's own, removed at the end.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir = std::env::temp_dir()
                .join(format!("colibri-pack-disk-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_pack_is_read_from_the_path_of_a_file() {
        let dir = Scratch::new("path");
        let file = dir.0.join("lib.bin");
        let mut bytes = b"library code".to_vec();
        bytes.extend(sample().append_held(bytes.len() as u64).unwrap());
        std::fs::write(&file, &bytes).unwrap();
        let (pack, mut open) = read_path(&file).unwrap().expect("a pack");
        assert_eq!(pack.name, "demo");
        assert_eq!(pack.files, sample().files);
        // The assets are read from the file that comes with it, where the pack says.
        let mut asset = vec![0u8; 5];
        open.seek(SeekFrom::Start(pack.assets_at)).unwrap();
        open.read_exact(&mut asset).unwrap();
        assert_eq!(asset, b"hello");
    }

    #[test]
    fn a_file_without_a_pack_has_none_and_a_missing_file_is_an_error_that_names_it() {
        let dir = Scratch::new("none");
        let plain = dir.0.join("plain.bin");
        std::fs::write(&plain, b"just code").unwrap();
        assert!(read_path(&plain).unwrap().is_none());
        let missing = dir.0.join("missing.bin");
        let err = read_path(&missing).unwrap_err();
        assert!(err.contains("missing.bin"), "{err}");
        // A damaged pack is an error and not "none".
        let mut bytes = b"code".to_vec();
        bytes.extend(sample().append_held(4).unwrap());
        let at = bytes.len() - 20;
        bytes[at] ^= 0x40;
        let damaged = dir.0.join("damaged.bin");
        std::fs::write(&damaged, bytes).unwrap();
        assert!(read_path(&damaged).is_err());
    }

    #[test]
    fn the_running_program_without_a_pack_has_none() {
        assert!(read_own().unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn the_file_this_code_is_in_is_the_running_program_here() {
        // Linked into the test program, this code is in the test program: `dladdr` says so
        // (a library that links this crate is found the same way, which `colibri-lib-fixture`
        // shows with a real one).
        let found = this_library_path().unwrap();
        let found = std::fs::canonicalize(found).unwrap();
        let exe = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        assert_eq!(found, exe);
        assert!(read_this_library().unwrap().is_none());
    }

    #[test]
    fn the_trailer_must_end_the_file_the_path_reader_is_given() {
        // Bytes after the pack that are no macOS signature leave the file with no trailer at
        // its end: it holds no pack (a signed Mach-O is the one case that looks before the end,
        // `macho::signed_end`).
        let dir = Scratch::new("tail");
        let mut bytes = b"code".to_vec();
        bytes.extend(sample().append_held(4).unwrap());
        let ok = dir.0.join("ok.bin");
        std::fs::write(&ok, &bytes).unwrap();
        assert!(read_path(&ok).unwrap().is_some());
        let mut file = std::fs::OpenOptions::new().append(true).open(&ok).unwrap();
        file.write_all(&[0u8; 16]).unwrap();
        drop(file);
        assert!(read_path(&ok).unwrap().is_none());
    }
}
