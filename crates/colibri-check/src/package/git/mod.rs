//! Git dependencies on disk (ARCHITECTURE §11.6b): the cache, and the `git` commands that fill it.
//!
//! ```text
//! <cache>/git/db/<name>-<hash>.git            a bare repository per url: what was fetched
//! <cache>/git/checkouts/<name>-<hash>/<commit>/  the files of one commit, written once and
//!                                                never changed afterwards
//! ```
//!
//! `<cache>` is `$COLIBRI_HOME`, else the platform's cache folder (`$XDG_CACHE_HOME/colibri` or
//! `~/.cache/colibri`; `~/Library/Caches/colibri` on macOS; `%LOCALAPPDATA%\colibri` on
//! Windows). `<hash>` is a fixed hash of the url as written, so two projects that name the same
//! url share their checkouts. Only [`Git`] runs `git`, and only the tool's own commands (not
//! the loader) call it.

mod repo;
mod url;

use std::path::{Path, PathBuf};

pub use repo::Git;
#[cfg(test)]
use repo::pick_commit;
pub(super) use url::{
    credential_diagnostics, credential_spans, last_at_like, lower_scheme, mask_str,
    transport_problem, userinfo_problem, validate_commit,
};
pub use url::{redact, redact_url};

/// The environment variable that overrides the cache folder.
pub const HOME_VAR: &str = "COLIBRI_HOME";

/// The name of the file that says a checkout folder was written completely.
pub const COMPLETE_MARKER: &str = ".colibri-complete";

/// Why a web build has no cache folder (and no file system, and no `git`).
#[cfg_attr(not(target_family = "wasm"), allow(dead_code))]
pub(super) const NO_DISK: &str = "there is no file system on the web";

/// The cache folder, or why there is none.
pub fn cache_root() -> Result<PathBuf, String> {
    // The web has no disk and no `git`: the rest of this file is compiled there but never reached
    // (`sync` and `DiskFs` refuse first), so a browser build cannot panic in it.
    #[cfg(target_family = "wasm")]
    {
        Err(NO_DISK.to_string())
    }
    #[cfg(not(target_family = "wasm"))]
    {
        native_cache_root()
    }
}

#[cfg_attr(target_family = "wasm", allow(dead_code))]
fn native_cache_root() -> Result<PathBuf, String> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    let dir = if let Some(home) = var(HOME_VAR) {
        PathBuf::from(home)
    } else if cfg!(windows) {
        var("LOCALAPPDATA")
            .map(|d| PathBuf::from(d).join("colibri"))
            .ok_or_else(no_cache)?
    } else if cfg!(target_os = "macos") {
        var("HOME")
            .map(|d| PathBuf::from(d).join("Library/Caches/colibri"))
            .ok_or_else(no_cache)?
    } else if let Some(xdg) = var("XDG_CACHE_HOME") {
        PathBuf::from(xdg).join("colibri")
    } else {
        var("HOME")
            .map(|d| PathBuf::from(d).join(".cache/colibri"))
            .ok_or_else(no_cache)?
    };
    Ok(std::path::absolute(&dir).unwrap_or(dir))
}

pub(super) fn no_cache() -> String {
    format!("there is no cache folder for git dependencies: set `{HOME_VAR}` to one")
}

/// Where the files of `commit` of the repository at `url` are (once fetched).
pub fn checkout_dir(cache: &Path, url: &str, commit: &str) -> PathBuf {
    assert!(
        validate_commit(commit).is_ok(),
        "invalid commit hash in checkout_dir: `{}`",
        commit.escape_debug()
    );
    cache
        .join("git")
        .join("checkouts")
        .join(repo::repo_key(url))
        .join(commit)
}

/// Whether the checkout folder `dir` was written completely.
pub fn is_complete(dir: &Path) -> bool {
    dir.join(COMPLETE_MARKER).is_file()
}

#[cfg(test)]
mod tests;
