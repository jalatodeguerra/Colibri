//! A shared library that is a runner: it holds the version marker `colibri build --runner`
//! looks for, and runs the program that `colibri build --lib` appended to it. It is what an
//! embedder (a plugin host's cdylib) does, with `colibri-pack` and `colibri-runtime` only: no
//! `colibri-lang`, so none of the language server, the debugger, the command line or the
//! network client.
//!
//! The pack is read from an explicit path (what a plugin host gives the library when it
//! initialises it) or, with no path, from the library this code is in (`dladdr`).

use std::cell::RefCell;
use std::ffi::{CStr, c_char};
use std::io::Write;
use std::path::Path;
use std::rc::Rc;

use colibri_pack::Start;
use colibri_runtime::{Entry, Vm};

/// What the program printed, collected.
struct Capture(Rc<RefCell<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Loads the program packed in the file at `path` (this library, when there is none) and runs
/// its `main`, returning what it printed.
pub fn run_packed(path: Option<&Path>) -> Result<String, String> {
    // Keeps the version marker in the library (the linker drops a static nothing reads).
    std::hint::black_box(colibri_pack::marker::own_version());
    let found = match path {
        Some(path) => colibri_pack::read_path(path)?,
        None => colibri_pack::read_this_library()?,
    };
    let Some((pack, _assets)) = found else {
        return Err("the file holds no program".to_string());
    };
    let (fs, start) = pack.file_system();
    let printed = Rc::new(RefCell::new(Vec::new()));
    let mut vm = Vm::builder()
        .thread_free()
        .stdout(Box::new(Capture(Rc::clone(&printed))))
        .build_cfg(pack.cfg.clone())
        .build();
    match &start {
        Start::File(file) => vm.load_from(&fs, Entry::File(Path::new(file))),
        Start::Package(dir) => vm.load_from(&fs, Entry::Package(Path::new(dir))),
    }
    .map_err(|e| e.to_string())?;
    vm.run_main().map_err(|e| e.to_string())?;
    drop(vm);
    let text = String::from_utf8_lossy(&printed.borrow()).into_owned();
    Ok(text)
}

/// `run_packed` for C: `path` is a NUL-terminated path, or null for "this library". The text
/// the program printed, or the error, is copied to `out` (at most `cap` bytes, not terminated).
/// Returns the number of bytes copied, and a negative number (minus that count) when it is an
/// error.
///
/// # Safety
///
/// `path` is null or a NUL-terminated string, and `out` points to `cap` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn colibri_fixture_run(
    path: *const c_char,
    out: *mut u8,
    cap: usize,
) -> isize {
    let path = if path.is_null() {
        None
    } else {
        // SAFETY: the caller promises a NUL-terminated string.
        let text = unsafe { CStr::from_ptr(path) };
        Some(std::path::PathBuf::from(
            text.to_string_lossy().into_owned(),
        ))
    };
    let (text, ok) = match run_packed(path.as_deref()) {
        Ok(text) => (text, true),
        Err(message) => (message, false),
    };
    let n = text.len().min(cap);
    // SAFETY: the caller promises `cap` writable bytes at `out`; `n <= cap`.
    unsafe { std::ptr::copy_nonoverlapping(text.as_ptr(), out, n) };
    let n = isize::try_from(n).unwrap_or(isize::MAX);
    if ok { n } else { -n }
}
