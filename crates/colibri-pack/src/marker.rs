//! The marker that says which `colibri` a runner is: every runner (the `colibri` executable, a
//! project runner, a library that embeds the engine) holds [`MARKER`] in its data, and
//! `colibri build --runner` reads it back from the file without running it, so a runner of
//! another version is refused.
//!
//! It lives here, and not in `colibri-lang`, so that a library runner that does not depend on
//! `colibri-lang` carries it too: call [`own_version`] from a function the library keeps (an
//! exported entry point does), which makes the linker keep the bytes. Two builds of one
//! version number are the same release: the check judges the number alone.

pub(crate) const PREFIX: &str = "\u{1}colibri-runner-version=";
const TEXT: &str = concat!(
    "\u{1}colibri-runner-version=",
    env!("CARGO_PKG_VERSION"),
    "\u{2}"
);

const fn bytes_of<const N: usize>(s: &str) -> [u8; N] {
    let b = s.as_bytes();
    let mut out = [0u8; N];
    let mut i = 0;
    while i < N {
        out[i] = b[i];
        i += 1;
    }
    out
}

/// The bytes every runner carries: the prefix, its version, and a 2 byte. [`own_version`] reads
/// them, which keeps them in the file.
#[used]
pub static MARKER: [u8; TEXT.len()] = bytes_of(TEXT);

/// The text before the version in [`MARKER`] (what `runner_version` looks for in a file).
pub const VERSION_PREFIX: &str = PREFIX;

/// The version of this build, as the marker in its own data says. A library that is meant to be
/// a runner calls this from its entry point, so that the marker stays in the file.
pub fn own_version() -> &'static str {
    let bytes: &'static [u8; TEXT.len()] = std::hint::black_box(&MARKER);
    std::str::from_utf8(&bytes[PREFIX.len()..bytes.len() - 1]).expect("the version is text")
}
