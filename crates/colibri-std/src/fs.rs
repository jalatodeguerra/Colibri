//! `fs`: files and folders. Every function needs the `fs` capability and returns a `Result`
//! whose message says what was attempted and why it failed (`cannot read `x`: no such file or
//! directory`). Paths are used as given: relative ones are relative to the process's current
//! folder.

use std::io::ErrorKind;
use std::path::Path;

use colibri_runtime::{Bytes, Cap, Ctx, Error, TypedError, Vm};

use crate::errors::error_kind;
use crate::needs;
use crate::values::value_struct;

error_kind!(
    "fs",
    /// Why an `fs` function failed: what a script branches on (`fs.Error.NotFound`).
    Kind {
        NotFound,
        PermissionDenied,
        AlreadyExists,
        NotADirectory,
        IsADirectory,
        DirectoryNotEmpty,
        InvalidData,
        /// A `fs.File` that was closed.
        Closed,
        /// Reading a file opened for writing, writing one opened for reading, or seeking in
        /// one opened for appending.
        WrongMode,
        Other,
    }
);

/// What `fs.stat` reports: one look at a path, without following a final symlink
/// (`fs.stat_follow` does follow it).
/// `kind` is `"file"`, `"dir"`, `"symlink"` or `"other"`; times are seconds since the Unix
/// epoch; `created` is `none` where the platform or filesystem does not record it.
#[derive(Clone, Debug)]
pub(crate) struct Stat {
    pub kind: String,
    pub size: i64,
    pub modified: f64,
    pub created: Option<f64>,
    pub readonly: bool,
}

value_struct!(Stat {
    kind: String,
    size: i64,
    modified: f64,
    created: Option<f64>,
    readonly: bool,
});

fn unix_seconds(time: std::time::SystemTime) -> f64 {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_secs_f64(),
        Err(e) => -e.duration().as_secs_f64(),
    }
}

/// Every entry below `dir`, as paths relative to `root` with `/` separators. Symlinks are
/// listed but never entered, so a link cycle cannot loop.
fn walk_into(root: &Path, dir: &Path, out: &mut Vec<String>) -> std::io::Result<()> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let mut subdirs = Vec::new();
        for entry in std::fs::read_dir(&cur)? {
            let entry = entry?;
            let path = entry.path();
            let rel = path.strip_prefix(root).unwrap_or(&path);
            let parts: Vec<_> = rel.iter().map(|p| p.to_string_lossy()).collect();
            out.push(parts.join("/"));
            if entry.file_type()?.is_dir() {
                subdirs.push(path);
            }
        }
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
    }
    Ok(())
}

/// A path the standard library hands to a script (`os.temp_dir`, `os.cwd`): scripts use `/`
/// on every system (see `path`), so on Windows `C:\Users\me` is given as `C:/Users/me`, which
/// Windows accepts everywhere. A path that comes from a script (a name it passed in) is never
/// changed.
pub(crate) fn script_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        windows_script_path(&text)
    } else {
        text.into_owned()
    }
}

/// [`script_path`] for a Windows path: backslashes become `/`, and the verbatim prefix that
/// some system calls add (`\\?\C:\x`, `\\?\UNC\server\share`) is dropped, so that `C:/x` and
/// `//server/share` come out. Pure text, so it is tested on every system.
pub(crate) fn windows_script_path(path: &str) -> String {
    crate::path::from_native(path, true).into_owned()
}

/// 64 random bits from the system (the seed of a fresh `RandomState`).
fn random_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish()
}

/// Makes one folder (its parent must exist) that fails when the path exists, readable only by
/// its owner on Unix.
fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        builder
    };
    #[cfg(not(unix))]
    let builder = std::fs::DirBuilder::new();
    builder.create(dir)
}

/// Opens a file or folder to change its times. Unix lets a read-only handle do it; Windows
/// needs a handle with `FILE_WRITE_ATTRIBUTES` access (a plain read handle gives "permission
/// denied"), and `FILE_FLAG_BACKUP_SEMANTICS` to open a folder at all. That access does not
/// need the file to be writable, nor does it change its contents.
fn open_for_times(path: &str) -> std::io::Result<std::fs::File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        std::fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
    }
    #[cfg(not(windows))]
    {
        std::fs::File::open(path)
    }
}

/// Why an operation failed, worded the same on every platform for the common cases.
pub(crate) fn reason(e: &std::io::Error) -> String {
    match e.kind() {
        ErrorKind::NotFound => "no such file or directory".to_string(),
        ErrorKind::PermissionDenied => "permission denied".to_string(),
        ErrorKind::AlreadyExists => "already exists".to_string(),
        ErrorKind::NotADirectory => "not a directory".to_string(),
        ErrorKind::IsADirectory => "is a directory".to_string(),
        ErrorKind::DirectoryNotEmpty => "directory not empty".to_string(),
        ErrorKind::InvalidData => "the data is not valid UTF-8 text".to_string(),
        _ => {
            // "Broken pipe (os error 32)" -> "broken pipe"
            let text = e.to_string();
            let text = text.split(" (os error").next().unwrap_or(&text);
            let mut chars = text.chars();
            match chars.next() {
                Some(first) => first.to_lowercase().chain(chars).collect(),
                None => "unknown error".to_string(),
            }
        }
    }
}

/// The variant of `fs.Error` an I/O error is.
pub(crate) fn kind_of(e: &std::io::Error) -> Kind {
    match e.kind() {
        ErrorKind::NotFound => Kind::NotFound,
        ErrorKind::PermissionDenied => Kind::PermissionDenied,
        ErrorKind::AlreadyExists => Kind::AlreadyExists,
        ErrorKind::NotADirectory => Kind::NotADirectory,
        ErrorKind::IsADirectory => Kind::IsADirectory,
        ErrorKind::DirectoryNotEmpty => Kind::DirectoryNotEmpty,
        ErrorKind::InvalidData => Kind::InvalidData,
        _ => Kind::Other,
    }
}

/// The one rule for a folder that is opened as a file. Windows says "access denied" where Unix
/// says "is a directory": say what is meant, so a script branches on the same variant on every
/// system. Whether it applies is up to the caller (`fail` asks only on Windows).
fn directory_refusal(action: &str, path: &str, e: &std::io::Error) -> Option<TypedError> {
    let opens_a_file = matches!(action, "read" | "write" | "append to" | "open" | "create");
    if e.kind() != ErrorKind::PermissionDenied || !opens_a_file || !Path::new(path).is_dir() {
        return None;
    }
    Some(Kind::IsADirectory.error(format!(
        "cannot {action} `{path}`: {}",
        reason(&std::io::Error::from(ErrorKind::IsADirectory))
    )))
}

pub(crate) fn fail(action: &str, path: &str, e: &std::io::Error) -> TypedError {
    if cfg!(windows)
        && let Some(refused) = directory_refusal(action, path, e)
    {
        return refused;
    }
    kind_of(e).error(format!("cannot {action} `{path}`: {}", reason(e)))
}

fn stat_of(path: &str, meta: &std::fs::Metadata) -> Result<Stat, TypedError> {
    let kind = if meta.file_type().is_symlink() {
        "symlink"
    } else if meta.is_dir() {
        "dir"
    } else if meta.is_file() {
        "file"
    } else {
        "other"
    };
    let size =
        i64::try_from(meta.len()).map_err(|_| Kind::Other.error(format!("`{path}` is too big")))?;
    let modified = meta.modified().map_err(|e| fail("look at", path, &e))?;
    Ok(Stat {
        kind: kind.to_string(),
        size,
        modified: unix_seconds(modified),
        created: meta.created().ok().map(unix_seconds),
        readonly: meta.permissions().readonly(),
    })
}

/// Adds `data` at the end of the file, which is created when it is missing.
fn append_to(path: &str, data: &[u8]) -> Result<(), TypedError> {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| f.write_all(data))
        .map_err(|e| fail("append to", path, &e))
}

/// Asks the memory limit for the room a whole-file read needs (the file, and the Colibri value
/// made from it) before reading it.
pub(crate) fn reserve_file(cx: &mut Ctx, path: &str) {
    reserve_file_up_to(cx, path, u64::MAX);
}

/// [`reserve_file`] for a read of at most `n` bytes.
pub(crate) fn reserve_file_up_to(cx: &mut Ctx, path: &str, n: u64) {
    if let Ok(meta) = std::fs::metadata(path) {
        let len = meta.len().min(n);
        cx.reserve_memory(usize::try_from(len).unwrap_or(usize::MAX).saturating_mul(2));
    }
}

/// How many bytes a whole-file read takes from the file at a time, between two asks of the
/// memory limit.
const READ_CHUNK: u64 = 64 * 1024;

/// Reads the whole file at `path`. The size the file says it has is asked of the memory limit
/// first ([`reserve_file`]); the file may be longer than it says, or have no length at all (a
/// device, a pipe), so the limit is asked again as the bytes arrive, and the steps they cost
/// are charged to the budget: a read that never ends is stopped by the limit, the budget or a
/// cancel, not by the end of the memory.
pub(crate) fn read_whole(cx: &mut Ctx, path: &str) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    reserve_file(cx, path);
    let mut file = std::fs::File::open(path)?;
    let mut out = Vec::new();
    loop {
        let before = out.len();
        (&mut file).take(READ_CHUNK).read_to_end(&mut out)?;
        let got = out.len() - before;
        if got == 0 {
            return Ok(out);
        }
        cx.charge_steps(got / 64);
        // The copy that becomes the script's value comes on top of these bytes.
        cx.reserve_memory(out.len());
    }
}

/// [`read_whole`] as text.
pub(crate) fn read_whole_text(cx: &mut Ctx, path: &str) -> std::io::Result<String> {
    String::from_utf8(read_whole(cx, path)?)
        .map_err(|_| std::io::Error::new(ErrorKind::InvalidData, "not valid UTF-8"))
}

/// Windows' "a required privilege is not held": what `CreateSymbolicLink` answers an account
/// that may not make links (no administrator rights, Developer Mode off).
const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;

/// The error for a symbolic link that could not be made. The missing Windows privilege gets a
/// message that says what to do about it; it is `PermissionDenied` like any refusal.
fn symlink_error(link: &str, e: &std::io::Error) -> TypedError {
    if e.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD) {
        return Kind::PermissionDenied.error(format!(
            "cannot create the symbolic link `{link}`: permission denied \
             (Windows lets only an administrator, or a user with Developer Mode turned on, \
             create symbolic links)"
        ));
    }
    fail("create the symbolic link", link, e)
}

/// Makes `link` a symbolic link that holds the text `target`. Windows has two kinds of link, so
/// `to_dir` says whether `target` is a folder there; Unix has one and ignores it.
fn make_symlink(target: &str, link: &Path, to_dir: bool) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let _ = to_dir;
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        // Windows links do not take `/` in what they hold.
        let target = target.replace('/', "\\");
        if to_dir {
            std::os::windows::fs::symlink_dir(target, link)
        } else {
            std::os::windows::fs::symlink_file(target, link)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link, to_dir);
        Err(ErrorKind::Unsupported.into())
    }
}

/// Whether the link text `target`, read from a link at `link`, names a folder (a relative
/// target is relative to the folder of the link).
fn target_is_dir(target: &str, link: &Path) -> bool {
    let target = Path::new(target);
    if target.is_absolute() {
        target.is_dir()
    } else {
        let base = link.parent().filter(|p| !p.as_os_str().is_empty());
        base.unwrap_or(Path::new(".")).join(target).is_dir()
    }
}

/// `path` with the links of its existing part resolved, and the rest worked out as written
/// (`.` dropped, `..` removing the component before it): the form two paths are compared in to
/// tell whether one is inside the other. Nothing in the missing part exists, so none of it can
/// be a link, and the lexical reading is the real one.
fn resolved_for_compare(path: &Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut tail = Vec::new();
    let mut current = path.to_path_buf();
    loop {
        if let Ok(mut done) = current.canonicalize() {
            for part in tail.iter().rev() {
                if part == ".." {
                    done.pop();
                } else if part != "." {
                    done.push(part);
                }
            }
            return done;
        }
        let part = match current.components().next_back() {
            Some(Component::Normal(name)) => name.to_owned(),
            Some(Component::ParentDir) => "..".into(),
            Some(Component::CurDir) => ".".into(),
            _ => return path.to_path_buf(),
        };
        tail.push(part);
        current.pop();
        if current.as_os_str().is_empty() {
            current = Path::new(".").to_path_buf();
        }
    }
}

/// Removes the link at `to`, if there is one: a copy replaces a link of the destination, it
/// does not write through it (to a file or a folder outside the tree, or to nothing).
fn clear_link(to: &Path) -> Result<(), TypedError> {
    if std::fs::symlink_metadata(to).is_ok_and(|m| m.file_type().is_symlink()) {
        // A Windows link to a folder goes with `remove_dir`, a link to a file with `remove_file`.
        std::fs::remove_file(to)
            .or_else(|_| std::fs::remove_dir(to))
            .map_err(|e| fail("replace", &script_path(to), &e))?;
    }
    Ok(())
}

/// Copies the file `from` over `to`. A read-only file of an earlier copy is removed and made
/// again.
fn copy_file(from: &Path, to: &Path) -> Result<(), TypedError> {
    clear_link(to)?;
    match std::fs::copy(from, to) {
        Err(e) if e.kind() == ErrorKind::PermissionDenied && to.is_file() => {
            std::fs::remove_file(to).map_err(|e| fail("replace", &script_path(to), &e))?;
            std::fs::copy(from, to).map_err(|e| fail("copy", &script_path(from), &e))?;
            Ok(())
        }
        Err(e) => Err(fail("copy", &script_path(from), &e)),
        Ok(_) => Ok(()),
    }
}

/// `fs.copy_tree`: the folder `from` and everything in it, copied into the folder `to`.
fn copy_tree(from: &str, to: &str) -> Result<(), TypedError> {
    let (src, dst) = (Path::new(from), Path::new(to));
    let meta = std::fs::metadata(src).map_err(|e| fail("copy", from, &e))?;
    if !meta.is_dir() {
        return Err(Kind::NotADirectory.error(format!(
            "cannot copy `{from}`: not a folder (use `fs.copy` for a file)"
        )));
    }
    if let Ok(existing) = std::fs::symlink_metadata(dst) {
        if existing.file_type().is_symlink() {
            return Err(Kind::NotADirectory.error(format!(
                "cannot copy `{from}` to `{to}`: `{to}` is a symbolic link"
            )));
        }
        if !existing.is_dir() {
            return Err(Kind::NotADirectory.error(format!(
                "cannot copy `{from}` to `{to}`: `{to}` is not a folder"
            )));
        }
    }
    if resolved_for_compare(dst).starts_with(resolved_for_compare(src)) {
        return Err(Kind::Other.error(format!(
            "cannot copy `{from}` to `{to}`: the destination is the folder itself or inside it"
        )));
    }
    copy_dir(src, dst)
}

enum CopyItem {
    Dir {
        src: std::path::PathBuf,
        dst: std::path::PathBuf,
    },
    Entry {
        entry: Box<std::fs::DirEntry>,
        dst: std::path::PathBuf,
    },
}

fn copy_dir(src: &Path, dst: &Path) -> Result<(), TypedError> {
    let mut stack = vec![CopyItem::Dir {
        src: src.to_path_buf(),
        dst: dst.to_path_buf(),
    }];
    while let Some(item) = stack.pop() {
        match item {
            CopyItem::Dir { src, dst } => {
                let shown = script_path(&src);
                std::fs::create_dir_all(&dst)
                    .map_err(|e| fail("create the folder", &script_path(&dst), &e))?;
                let mut entries = Vec::new();
                for entry in std::fs::read_dir(&src).map_err(|e| fail("list", &shown, &e))? {
                    entries.push(entry.map_err(|e| fail("list", &shown, &e))?);
                }
                // In name order, so the same tree fails at the same entry on every system.
                entries.sort_by_key(|entry| entry.file_name());
                for entry in entries.into_iter().rev() {
                    let to = dst.join(entry.file_name());
                    stack.push(CopyItem::Entry {
                        entry: Box::new(entry),
                        dst: to,
                    });
                }
            }
            CopyItem::Entry { entry, dst: to } => {
                let from = entry.path();
                let from_text = script_path(&from);
                let kind = entry
                    .file_type()
                    .map_err(|e| fail("copy", &from_text, &e))?;
                if kind.is_symlink() {
                    copy_link(&from, &to)?;
                } else if kind.is_dir() {
                    clear_link(&to)?;
                    stack.push(CopyItem::Dir { src: from, dst: to });
                } else if kind.is_file() {
                    copy_file(&from, &to)?;
                } else {
                    return Err(Kind::Other.error(format!(
                        "cannot copy `{from_text}`: it is not a file, a folder or a symbolic link"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Copies the link `from` as a link: the same text, whatever it points to (even nothing). A
/// file or link already at `to` is replaced, a folder is an error.
fn copy_link(from: &Path, to: &Path) -> Result<(), TypedError> {
    let (from_text, to_text) = (script_path(from), script_path(to));
    let target = std::fs::read_link(from).map_err(|e| fail("copy", &from_text, &e))?;
    let target = target.to_string_lossy().into_owned();
    if let Ok(existing) = std::fs::symlink_metadata(to) {
        if existing.is_dir() && !existing.file_type().is_symlink() {
            return Err(Kind::AlreadyExists.error(format!(
                "cannot copy the link `{from_text}` to `{to_text}`: a folder is there"
            )));
        }
        // A Windows link to a folder goes with `remove_dir`, a link to a file with `remove_file`.
        std::fs::remove_file(to)
            .or_else(|_| std::fs::remove_dir(to))
            .map_err(|e| fail("replace", &to_text, &e))?;
    }
    // What the link pointed at in the source decides, on Windows, which kind of link it is.
    let to_dir = std::fs::metadata(from).is_ok_and(|m| m.is_dir());
    make_symlink(&target, to, to_dir).map_err(|e| symlink_error(&to_text, &e))
}

fn validate_temp_prefix(prefix: &str) -> Result<(), TypedError> {
    if prefix.contains(['/', '\\']) {
        return Err(Kind::Other.error(format!(
            "cannot make a temporary folder: the prefix `{prefix}` has a path separator"
        )));
    }
    if prefix.contains(':') {
        return Err(Kind::Other.error(format!(
            "cannot make a temporary folder: the prefix `{prefix}` has a `:`"
        )));
    }
    if prefix.contains("..") {
        return Err(Kind::Other.error(format!(
            "cannot make a temporary folder: the prefix `{prefix}` has `..`"
        )));
    }
    if prefix.chars().any(char::is_control) {
        return Err(Kind::Other.error(format!(
            "cannot make a temporary folder: the prefix `{}` has a control character",
            prefix.escape_debug()
        )));
    }
    Ok(())
}

pub(crate) fn register(vm: &mut Vm) -> Result<(), Error> {
    Kind::declare(vm)?;
    let mut m = vm.std_module("fs");
    macro_rules! fs_fn {
        ($name:literal, [$($p:literal),*], $f:expr) => {
            needs(Cap::Fs, m.register_fn_named($name, [$($p),*], $f))?;
        };
    }
    // The whole-file functions run on the calling thread and return when they are done: a
    // coroutine that calls one does not give the others a turn. Streaming and non-blocking
    // file I/O is what `fs.File` is for.
    fs_fn!("read", ["path"], |cx: &mut Ctx, path: String| {
        read_whole_text(cx, &path).map_err(|e| fail("read", &path, &e))
    });
    fs_fn!("read_bytes", ["path"], |cx: &mut Ctx, path: String| {
        read_whole(cx, &path)
            .map(Bytes)
            .map_err(|e| fail("read", &path, &e))
    });
    fs_fn!("write", ["path", "text"], |path: String, text: String| {
        std::fs::write(&path, text).map_err(|e| fail("write", &path, &e))
    });
    fs_fn!(
        "write_bytes",
        ["path", "data"],
        |path: String, data: Bytes| {
            std::fs::write(&path, &*data).map_err(|e| fail("write", &path, &e))
        }
    );
    fs_fn!("append", ["path", "text"], |path: String, text: String| {
        append_to(&path, text.as_bytes())
    });
    fs_fn!(
        "append_bytes",
        ["path", "data"],
        |path: String, data: Bytes| append_to(&path, &data)
    );
    fs_fn!("exists", ["path"], |path: String| Path::new(&path).exists());
    fs_fn!("is_file", ["path"], |path: String| Path::new(&path)
        .is_file());
    fs_fn!("is_dir", ["path"], |path: String| Path::new(&path).is_dir());
    // The names in the folder (not paths), sorted, so the order never depends on the platform.
    fs_fn!("list", ["path"], |path: String| {
        let entries = std::fs::read_dir(&path).map_err(|e| fail("list", &path, &e))?;
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| fail("list", &path, &e))?;
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        names.sort();
        Ok::<_, TypedError>(names)
    });
    // Like `mkdir -p`: also makes the parents, and is fine when the folder exists already.
    fs_fn!("create_dir", ["path"], |path: String| {
        std::fs::create_dir_all(&path).map_err(|e| fail("create the folder", &path, &e))
    });
    // A new folder with a name nobody else has, under the temporary folder, for this program
    // alone to use (only its owner may enter it on Unix). `create_dir` fails when the name
    // exists, so two calls, in this process or another, never share a folder.
    fs_fn!(
        "make_temp_dir",
        ["prefix"],
        |cx: &mut Ctx, prefix: String| {
            validate_temp_prefix(&prefix)?;
            let base = crate::os::temp_dir_of(cx);
            let mut last = None;
            for _ in 0..100 {
                let dir = base.join(format!("{prefix}{:016x}", random_u64()));
                match make_private_dir(&dir) {
                    Ok(()) => return Ok(script_path(&dir)),
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => last = Some(e),
                    Err(e) => {
                        return Err(fail("make a temporary folder in", &script_path(&base), &e));
                    }
                }
            }
            let e = last.unwrap_or_else(|| ErrorKind::AlreadyExists.into());
            Err(fail("make a temporary folder in", &script_path(&base), &e))
        }
    );
    fs_fn!("remove", ["path"], |path: String| {
        std::fs::remove_file(&path).map_err(|e| fail("remove", &path, &e))
    });
    // Only an empty folder; `remove_tree` is the one that removes a folder with everything
    // in it, and the message of a folder that is not empty says so.
    fs_fn!("remove_dir", ["path"], |path: String| {
        std::fs::remove_dir(&path).map_err(|e| {
            if e.kind() == ErrorKind::DirectoryNotEmpty {
                Kind::DirectoryNotEmpty.error(format!(
                    "cannot remove the folder `{path}`: it is not empty \
                     (use `fs.remove_tree` to remove a folder with its contents)"
                ))
            } else {
                fail("remove the folder", &path, &e)
            }
        })
    });
    // RECURSIVE: a folder and everything in it.
    fs_fn!("remove_tree", ["path"], |path: String| {
        std::fs::remove_dir_all(&path).map_err(|e| fail("remove the folder", &path, &e))
    });
    // Everything below `path`, files and folders, relative to it, sorted. Symlinks are listed
    // and not followed.
    fs_fn!("walk", ["path"], |path: String| {
        let mut out = Vec::new();
        walk_into(Path::new(&path), Path::new(&path), &mut out)
            .map_err(|e| fail("walk", &path, &e))?;
        out.sort();
        Ok::<_, TypedError>(out)
    });
    // One look at a path; a final symlink is described, not followed (`kind` is `"symlink"`
    // and `size` is the link's own). `stat_follow` looks at what it points to.
    fs_fn!("stat", ["path"], |path: String| {
        let meta = std::fs::symlink_metadata(&path).map_err(|e| fail("look at", &path, &e))?;
        stat_of(&path, &meta)
    });
    // `stat`, but a symlink is followed: the kind, size and times are those of its target
    // (an error if the target does not exist).
    fs_fn!("stat_follow", ["path"], |path: String| {
        let meta = std::fs::metadata(&path).map_err(|e| fail("look at", &path, &e))?;
        stat_of(&path, &meta)
    });
    // Sets the modification time, in seconds since the Unix epoch.
    fs_fn!(
        "set_modified",
        ["path", "unix_seconds"],
        |path: String, seconds: f64| {
            let fail_set = |e: &std::io::Error| fail("set the time of", &path, e);
            if !seconds.is_finite() || seconds.abs() > 1e11 {
                return Err(Kind::Other.error(format!(
                    "cannot set the time of `{path}`: {seconds} is not a usable time"
                )));
            }
            let magnitude = std::time::Duration::from_secs_f64(seconds.abs());
            let time = if seconds >= 0.0 {
                std::time::UNIX_EPOCH.checked_add(magnitude)
            } else {
                std::time::UNIX_EPOCH.checked_sub(magnitude)
            }
            .ok_or_else(|| {
                Kind::Other.error(format!(
                    "cannot set the time of `{path}`: {seconds} is not a usable time"
                ))
            })?;
            let file = open_for_times(&path).map_err(|e| fail_set(&e))?;
            file.set_modified(time).map_err(|e| fail_set(&e))
        }
    );
    fs_fn!("copy", ["from", "to"], |from: String, to: String| {
        std::fs::copy(&from, &to)
            .map(|_| ())
            .map_err(|e| fail("copy", &from, &e))
    });
    // RECURSIVE: a folder and everything in it, copied; links are copied as links.
    fs_fn!("copy_tree", ["from", "to"], |from: String, to: String| {
        copy_tree(&from, &to)
    });
    // A new link at `link` that holds the text `target`; the target need not exist.
    fs_fn!(
        "symlink",
        ["target", "link"],
        |target: String, link: String| {
            let path = Path::new(&link);
            let to_dir = target_is_dir(&target, path);
            make_symlink(&target, path, to_dir).map_err(|e| symlink_error(&link, &e))
        }
    );
    fs_fn!("rename", ["from", "to"], |from: String, to: String| {
        std::fs::rename(&from, &to).map_err(|e| fail("rename", &from, &e))
    });
    crate::fsfile::register(&mut m)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{ERROR_PRIVILEGE_NOT_HELD, directory_refusal, symlink_error, windows_script_path};

    #[test]
    fn windows_paths_reach_scripts_with_forward_slashes() {
        assert_eq!(
            windows_script_path(r"C:\Users\RUNNER~1\AppData\Local\Temp"),
            "C:/Users/RUNNER~1/AppData/Local/Temp"
        );
        // Mixed separators, as a path built from a folder and a name can have.
        assert_eq!(windows_script_path(r"C:\a/b\c"), "C:/a/b/c");
        // What canonicalising adds.
        assert_eq!(windows_script_path(r"\\?\C:\x\y"), "C:/x/y");
        assert_eq!(
            windows_script_path(r"\\?\UNC\server\share\x"),
            "//server/share/x"
        );
        assert_eq!(windows_script_path(r"\\server\share"), "//server/share");
        assert_eq!(windows_script_path("relative/already"), "relative/already");
    }

    #[test]
    fn a_refused_open_of_a_directory_is_is_a_directory() {
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let dir = std::env::temp_dir();
        let refused = directory_refusal("open", &dir.to_string_lossy(), &denied)
            .expect("a directory is recognised");
        let shown = format!("{refused:?}");
        assert!(
            shown.contains("IsADirectory") && shown.contains("is a directory"),
            "{shown}"
        );
        // A file that is refused stays a permission error; so does any other failure, and so
        // does a refusal to remove a folder.
        let file = std::env::current_exe().unwrap();
        assert!(directory_refusal("open", &file.to_string_lossy(), &denied).is_none());
        let other = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert!(directory_refusal("open", &dir.to_string_lossy(), &other).is_none());
        assert!(directory_refusal("remove the folder", &dir.to_string_lossy(), &denied).is_none());
    }

    #[test]
    fn a_missing_windows_privilege_is_a_permission_error_that_says_what_to_do() {
        let missing = std::io::Error::from_raw_os_error(ERROR_PRIVILEGE_NOT_HELD);
        let shown = format!("{:?}", symlink_error("C:/x/link", &missing));
        assert!(
            shown.contains("PermissionDenied") && shown.contains("Developer Mode"),
            "{shown}"
        );
        // Any other failure keeps its own kind and the usual message.
        let exists = std::io::Error::from(std::io::ErrorKind::AlreadyExists);
        let shown = format!("{:?}", symlink_error("x/link", &exists));
        assert!(
            shown.contains("AlreadyExists") && !shown.contains("Developer Mode"),
            "{shown}"
        );
    }

    #[test]
    fn make_temp_dir_prefix_rejects_drive_prefixes_traversal_and_control_chars() {
        for bad in ["C:evil", "c:", "a..b", "..", "a\0b", "a\nb", "a/b", "a\\b"] {
            assert!(super::validate_temp_prefix(bad).is_err(), "{bad:?}");
        }
        assert!(super::validate_temp_prefix("job-").is_ok());
        assert!(super::validate_temp_prefix("").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn copy_tree_refuses_a_symbolic_link_destination() {
        let base = std::env::temp_dir().join(format!("colibri-copy-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (src, outside, dst_link) = (base.join("src"), base.join("outside"), base.join("dst"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(src.join("a.txt"), "hello").unwrap();
        std::os::unix::fs::symlink(&outside, &dst_link).unwrap();

        let err = super::copy_tree(src.to_str().unwrap(), dst_link.to_str().unwrap()).unwrap_err();
        assert!(format!("{err:?}").contains("symbolic link"), "{err:?}");
        assert!(!outside.join("a.txt").exists());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
