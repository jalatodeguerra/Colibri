use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::super::manifest::GitSpec;
use super::url::{
    ALLOWED_SCHEMES, redact, redact_url, transport_problem, userinfo_problem, validate_commit,
};
use super::{COMPLETE_MARKER, checkout_dir, is_complete};

/// A folder name for a repository url: its last path segment and a hash of the whole url.
pub(super) fn repo_key(url: &str) -> String {
    let last: String = url
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\', ':'])
        .next()
        .unwrap_or("")
        .trim_end_matches(".git")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    // FNV-1a: fixed by definition, unlike `DefaultHasher`, so the folder is the same everywhere.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in url.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let last = if last.is_empty() {
        "repo".to_string()
    } else {
        last
    };
    format!("{last}-{hash:016x}")
}

/// `std::fs::remove_dir_all`, and when that is refused, once more after the read-only marks
/// are taken off: Windows will not delete a read-only file, and git writes its pack files
/// read-only.
pub(super) fn remove_tree(dir: &Path) -> std::io::Result<()> {
    fn writable(path: &Path) {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return;
        };
        if meta.is_dir() {
            if let Ok(entries) = std::fs::read_dir(path) {
                for entry in entries.flatten() {
                    writable(&entry.path());
                }
            }
        } else if meta.permissions().readonly() {
            let mut perm = meta.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perm.set_readonly(false);
            let _ = std::fs::set_permissions(path, perm);
        }
    }
    std::fs::remove_dir_all(dir).or_else(|first| {
        writable(dir);
        std::fs::remove_dir_all(dir).map_err(|_| first)
    })
}

/// The file inside a database folder that says which url it holds.
pub(super) const URL_FILE: &str = "colibri-url";

/// Where the database of one url is, or would be made.
pub(super) enum Slot {
    /// A folder that says it holds this url.
    Ours(PathBuf),
    /// The first folder name that is free (or holds nothing usable).
    Free(PathBuf),
}

/// Looks for the database of `url` among `<key>.git`, `<key>-1.git`, `<key>-2.git`, ...: the
/// folder whose [`URL_FILE`] is exactly `url`. Two urls with one key (the key is only a
/// 64-bit hash) must never share a database, because a fetch of one would overwrite the
/// branches and tags of the other: the second goes to the next name.
pub(super) fn find_slot(dbs: &Path, key: &str, url: &str) -> Slot {
    for n in 0.. {
        let name = if n == 0 {
            format!("{key}.git")
        } else {
            format!("{key}-{n}.git")
        };
        let path = dbs.join(name);
        if !path.exists() {
            return Slot::Free(path);
        }
        match std::fs::read_to_string(path.join(URL_FILE)) {
            Ok(held) if held == redact_url(url) => return Slot::Ours(path),
            Ok(_) => {}
            // No url file: made by a run that did not finish, or damaged. Not trusted.
            Err(_) => return Slot::Free(path),
        }
    }
    unreachable!("the slots are endless")
}

pub(super) fn db_dir(cache: &Path, url: &str) -> PathBuf {
    let dbs = cache.join("git").join("db");
    match find_slot(&dbs, &repo_key(url), url) {
        Slot::Ours(p) | Slot::Free(p) => p,
    }
}

/// Makes the database for `url` under the key `key` if there is no usable one (the lock of
/// `key` is held), and returns its folder.
///
/// It is made in a temporary folder, with its url file, and renamed into place, so a crash
/// cannot leave a half-made one under the real name; and a folder under the real name that is
/// not a repository (an older crash, a damaged disk) counts as absent and is made again.
pub(super) fn claim_db(dbs: &Path, key: &str, url: &str) -> Result<PathBuf, String> {
    let db = match find_slot(dbs, key, url) {
        Slot::Ours(p) if is_valid_repo(&p) => return Ok(p),
        Slot::Ours(p) | Slot::Free(p) => p,
    };
    if db.exists() {
        remove_tree(&db)
            .map_err(|e| format!("cannot remove the damaged `{}`: {e}", db.display()))?;
    }
    let name = db.file_name().unwrap_or_default().to_string_lossy();
    let tmp = db.with_file_name(format!(".{name}.tmp{}", std::process::id()));
    let _ = remove_tree(&tmp);
    run(git_command().args(["init", "--bare", "--quiet"]).arg(&tmp))?;
    std::fs::write(tmp.join(URL_FILE), redact_url(url))
        .map_err(|e| format!("cannot write in `{}`: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &db).map_err(|e| {
        let _ = remove_tree(&tmp);
        format!("cannot create `{}`: {e}", db.display())
    })?;
    Ok(db)
}

/// Whether the folder looks like a bare repository (cheap: no `git` process).
fn looks_like_repo(db: &Path) -> bool {
    db.join("HEAD").is_file() && db.join("objects").is_dir()
}

/// Whether the folder is a bare repository that `git` itself accepts.
pub(super) fn is_valid_repo(db: &Path) -> bool {
    db.is_dir()
        && run(git_command()
            .arg("--git-dir")
            .arg(db)
            .args(["rev-parse", "--git-dir"]))
        .is_ok()
}

/// Folders that a crashed run left behind are removed when they are older than this.
const STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Removes the entries of `dir` that are temporary folders (a name that starts with `.` and
/// contains `.tmp`) and were last touched more than a day ago: the work of a run that died.
pub(super) fn remove_stale_tmp(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !(name.starts_with('.') && name.contains(".tmp")) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let old = meta
            .modified()
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > STALE_AFTER);
        if old {
            let _ = if meta.is_dir() {
                remove_tree(&path)
            } else {
                std::fs::remove_file(&path)
            };
        }
    }
}

/// The advisory lock of one repository: held while its database is created or fetched into
/// and while one of its checkouts is written, so concurrent `colibri` processes (parallel
/// builds, an editor and a terminal) take turns. It is released when this is dropped, or when
/// the process dies, so a crash never leaves it held.
///
/// The lock is `std::fs::File::lock` (an `flock`/`LockFileEx` lock; Rust 1.89 and later), so
/// there is no extra dependency.
pub(super) struct DbLock {
    _file: std::fs::File,
}

impl DbLock {
    /// Takes the lock of `url`, saying on stderr that it is waiting when another process
    /// holds it.
    pub(super) fn take(cache: &Path, url: &str) -> Result<DbLock, String> {
        DbLock::take_telling(cache, url, &mut |line| eprintln!("{line}"))
    }

    /// [`DbLock::take`], with `tell` receiving the line to show if the lock has to be waited
    /// for.
    pub(super) fn take_telling(
        cache: &Path,
        url: &str,
        tell: &mut dyn FnMut(&str),
    ) -> Result<DbLock, String> {
        let dbs = cache.join("git").join("db");
        std::fs::create_dir_all(&dbs)
            .map_err(|e| format!("cannot create `{}`: {e}", dbs.display()))?;
        let path = dbs.join(format!("{}.lock", repo_key(url)));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("cannot open `{}`: {e}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                // A fetch can take long (or hang): a process that waits in silence looks
                // stuck, so say what it waits for.
                tell(&format!(
                    "waiting for another colibri process to finish with `{}` (lock file {})",
                    repo_key(url),
                    path.display()
                ));
                file.lock()
                    .map_err(|e| format!("cannot lock `{}`: {e}", path.display()))?;
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(format!("cannot lock `{}`: {e}", path.display()));
            }
        }
        // Whoever holds the lock is the only one working on this repository: this is the
        // moment to remove what a run that was killed left behind.
        remove_stale_tmp(&dbs);
        remove_stale_tmp(&cache.join("git").join("checkouts").join(repo_key(url)));
        Ok(DbLock { _file: file })
    }
}

/// Runs `git` for one tool command: what may touch the network is up to `offline`.
pub struct Git {
    cache: PathBuf,
    offline: bool,
    /// Urls fetched during this run (each is fetched once).
    fetched: HashSet<String>,
    /// `git` was found.
    git_found: bool,
}

impl Git {
    pub fn new(cache: PathBuf, offline: bool) -> Git {
        Git {
            cache,
            offline,
            fetched: HashSet::new(),
            git_found: false,
        }
    }

    /// Fails with "the `git` program was not found" if there is none, so that even `--offline`
    /// (which only reads the cache) says so rather than that something "is not in the cache".
    fn require_git(&mut self) -> Result<(), String> {
        if !self.git_found {
            run(git_command().arg("--version"))?;
            self.git_found = true;
        }
        Ok(())
    }

    /// The commit (full hash) that `spec` means in the repository at `url`.
    ///
    /// A `rev` already in the cache is answered from it, as it cannot change. Anything else
    /// (a branch, a tag, the default branch, or a `rev` not seen yet) fetches first, unless
    /// offline: then only what the cache holds can answer.
    pub fn resolve(&mut self, url: &str, spec: &GitSpec) -> Result<String, String> {
        if let Some(problem) = transport_problem(url) {
            return Err(problem);
        }
        if let Some(why) = userinfo_problem(url) {
            return Err(format!("the url `{}`: {why}", redact_url(url)));
        }
        self.require_git()?;
        if matches!(spec, GitSpec::Rev(_))
            && let Some(commit) = self.lookup(url, spec)?
        {
            return Ok(commit);
        }
        let shown = redact_url(url);
        if self.offline {
            return self.lookup(url, spec)?.ok_or_else(|| {
                format!(
                    "cannot resolve {} of `{shown}` offline: it is not in the cache ({})",
                    spec.describe(),
                    self.cache.display()
                )
            });
        }
        self.fetch(url)?;
        self.lookup(url, spec)?.ok_or_else(|| match spec {
            GitSpec::DefaultBranch => format!("the repository `{shown}` has no commits"),
            GitSpec::Rev(rev) => format!("the repository `{shown}` has no commit `{rev}`"),
            GitSpec::Tag(tag) => format!("the repository `{shown}` has no tag `{tag}`"),
            GitSpec::Branch(b) => format!("the repository `{shown}` has no branch `{b}`"),
        })
    }

    /// The commit `spec` names in the local copy, if the copy has it.
    fn lookup(&self, url: &str, spec: &GitSpec) -> Result<Option<String>, String> {
        let db = db_dir(&self.cache, url);
        let db = db.as_path();
        if !looks_like_repo(db) {
            return Ok(None);
        }
        let name = match spec {
            GitSpec::Rev(rev) => return rev_commit(db, url, rev),
            GitSpec::DefaultBranch => "refs/colibri/head".to_string(),
            GitSpec::Tag(tag) => format!("refs/tags/{tag}"),
            GitSpec::Branch(b) => format!("refs/heads/{b}"),
        };
        let out = run(git_command()
            .arg("--git-dir")
            .arg(db)
            .args(["rev-parse", "--verify", "--quiet"])
            .arg(format!("{name}^{{commit}}")));
        Ok(out.ok().filter(|c| c.len() == 40))
    }

    /// Brings the local copy of the repository at `url` up to date: all branches, all tags and
    /// the remote's default branch.
    fn fetch(&mut self, url: &str) -> Result<(), String> {
        if self.fetched.contains(url) {
            return Ok(());
        }
        let _lock = DbLock::take(&self.cache, url)?;
        self.fetch_locked(url)
    }

    /// [`Git::fetch`] for a caller that holds the lock of `url`.
    fn fetch_locked(&mut self, url: &str) -> Result<(), String> {
        if self.fetched.contains(url) {
            return Ok(());
        }
        let db = self.ensure_db(url)?;
        let fetched = run(git_command()
            // A transfer that stalls (under 1000 bytes a second for a minute) fails instead
            // of holding the lock of the repository for ever. Not for `ssh`, which asks for
            // pass phrases: that is the user's to answer.
            .args([
                "-c",
                "http.lowSpeedLimit=1000",
                "-c",
                "http.lowSpeedTime=60",
            ])
            .arg("--git-dir")
            .arg(&db)
            .args([
                "fetch",
                "--quiet",
                "--force",
                "--prune",
                "--no-tags",
                "--no-recurse-submodules",
                "--",
                url,
            ])
            .args([
                "+refs/heads/*:refs/heads/*",
                "+refs/tags/*:refs/tags/*",
                "+HEAD:refs/colibri/head",
            ]));
        if let Err(first) = fetched {
            // A repository without commits has no HEAD to fetch: not an error of the url.
            if first.contains("couldn't find remote ref HEAD") {
                return Err(format!(
                    "the repository `{}` has no commits",
                    redact_url(url)
                ));
            }
            let mut message = format!("cannot fetch `{}`: {first}", redact_url(url));
            if first.contains("too slow") {
                message.push_str(
                    " (the transfer stalled: less than 1000 bytes a second for 60 seconds; check the network and run again)",
                );
            }
            return Err(add_damage_hint(message, &first, &db));
        }
        self.fetched.insert(url.to_string());
        Ok(())
    }

    /// The bare repository for `url`, created if there is none (the lock of `url` is held).
    pub(super) fn ensure_db(&self, url: &str) -> Result<PathBuf, String> {
        claim_db(&self.cache.join("git").join("db"), &repo_key(url), url)
    }

    /// Whether `path` (at the top of the repository) is a symbolic link at `commit`.
    pub fn is_symlink_at(&self, url: &str, commit: &str, path: &str) -> bool {
        if validate_commit(commit).is_err() {
            return false;
        }
        let db = db_dir(&self.cache, url);
        looks_like_repo(&db)
            && run(git_command()
                .arg("--git-dir")
                .arg(&db)
                .args(["ls-tree", "--", commit, "--", path]))
            .is_ok_and(|out| out.starts_with("120000 "))
    }

    /// The folder with the files of `commit`, written from the cache if it is not there yet.
    pub fn checkout(&mut self, url: &str, commit: &str) -> Result<PathBuf, String> {
        if let Some(problem) = transport_problem(url) {
            return Err(problem);
        }
        if let Some(why) = userinfo_problem(url) {
            return Err(format!("the url `{}`: {why}", redact_url(url)));
        }
        validate_commit(commit)?;
        let dir = checkout_dir(&self.cache, url, commit);
        if is_complete(&dir) {
            return Ok(dir);
        }
        self.require_git()?;
        let cache = self.cache.clone();
        let have = || {
            let db = db_dir(&cache, url);
            looks_like_repo(&db)
                && run(git_command()
                    .arg("--git-dir")
                    .arg(&db)
                    .args(["cat-file", "-e"])
                    .arg(format!("{commit}^{{commit}}")))
                .is_ok()
        };
        if self.offline && !have() {
            return Err(format!(
                "the commit {commit} of `{}` is not in the cache ({}) and `--offline` was given",
                redact_url(url),
                self.cache.display()
            ));
        }
        let _lock = DbLock::take(&self.cache, url)?;
        // Another process may have written it while this one waited for the lock.
        if is_complete(&dir) {
            return Ok(dir);
        }
        if !have() {
            self.fetch_locked(url)?;
        }
        let db = db_dir(&self.cache, url);
        let parent = dir.parent().unwrap_or(&self.cache).to_path_buf();
        std::fs::create_dir_all(&parent)
            .map_err(|e| format!("cannot create `{}`: {e}", parent.display()))?;
        // A folder without the marker is what an interrupted run left: it is never trusted.
        if dir.exists() {
            remove_tree(&dir)
                .map_err(|e| format!("cannot remove the incomplete `{}`: {e}", dir.display()))?;
        }
        // Written beside the final place, marked complete, and moved into it.
        let tmp = parent.join(format!(".{commit}.tmp{}", std::process::id()));
        let _ = remove_tree(&tmp);
        std::fs::create_dir_all(&tmp)
            .map_err(|e| format!("cannot create `{}`: {e}", tmp.display()))?;
        let written = write_tree(&db, commit, &tmp).and_then(|()| {
            std::fs::write(tmp.join(COMPLETE_MARKER), commit)
                .map_err(|e| format!("cannot write in `{}`: {e}", tmp.display()))
        });
        if let Err(e) = written {
            let _ = remove_tree(&tmp);
            return Err(add_damage_hint(
                format!("cannot check out {commit} of `{}`: {e}", redact_url(url)),
                &e,
                &db,
            ));
        }
        if let Err(e) = std::fs::rename(&tmp, &dir) {
            let _ = remove_tree(&tmp);
            return Err(format!("cannot create `{}`: {e}", dir.display()));
        }
        Ok(dir)
    }
}

/// Whether what `git` said looks like a damaged repository (an empty or truncated object, a
/// bad pack) rather than a problem of the url or the network.
fn looks_damaged(said: &str) -> bool {
    let said = said.to_ascii_lowercase();
    [
        "object file",
        "is empty",
        "corrupt",
        "bad object",
        "bad tree object",
        "inflate:",
        "unable to read",
        "unable to unpack",
        "loose object",
        "packfile",
        "index-pack failed",
        "missing blob",
        "missing tree",
        "invalid object",
        "did not receive expected object",
        "not a valid object",
        "not a git repository",
        "fatal: bad",
    ]
    .iter()
    .any(|p| said.contains(p))
}

/// `message`, with the advice to delete the database `db` when `said` (what `git` said) looks
/// like damage to it.
pub(super) fn add_damage_hint(message: String, said: &str, db: &Path) -> String {
    if looks_damaged(said) {
        format!(
            "{message} (the cached copy may be damaged; delete `{}` and run again)",
            db.display()
        )
    } else {
        message
    }
}

/// The commit that the object name `rev` (hexadecimal, as written in the manifest) means in
/// the repository `db`, if it has one.
///
/// A `rev` is an object name and nothing else: `git rev-parse <rev>` would prefer a branch or
/// tag of the same name (a repository can add a branch called `73bb2bc`), so the objects whose
/// names start with `rev` are listed and the commits among them taken.
fn rev_commit(db: &Path, url: &str, rev: &str) -> Result<Option<String>, String> {
    let rev = rev.to_ascii_lowercase();
    let candidates: Vec<String> = if rev.len() == 40 {
        vec![rev.clone()]
    } else {
        run(git_command()
            .arg("--git-dir")
            .arg(db)
            .arg("rev-parse")
            .arg(format!("--disambiguate={rev}")))?
        .lines()
        .map(str::to_string)
        .collect()
    };
    let commits = candidates
        .into_iter()
        .filter(|id| {
            run(git_command()
                .arg("--git-dir")
                .arg(db)
                .args(["cat-file", "-t"])
                .arg(id))
            .is_ok_and(|kind| kind == "commit")
        })
        .collect();
    pick_commit(&rev, commits).map_err(|e| format!("the repository `{}`: {e}", redact_url(url)))
}

/// The one commit among `commits` (full hashes) whose hash starts with `rev`; `None` if there
/// is none, an error if there are several.
pub(in crate::package) fn pick_commit(
    rev: &str,
    commits: Vec<String>,
) -> Result<Option<String>, String> {
    let rev = rev.to_ascii_lowercase();
    let mut matching: Vec<String> = commits
        .into_iter()
        .map(|c| c.to_ascii_lowercase())
        .filter(|c| c.len() == 40 && c.starts_with(&rev))
        .collect();
    matching.sort();
    matching.dedup();
    match matching.len() {
        0 => Ok(None),
        1 => Ok(matching.pop()),
        _ => Err(format!(
            "`{rev}` is ambiguous: it starts the commits {}; write more digits of the hash",
            matching
                .iter()
                .map(|c| format!("`{}`", &c[..12]))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// What a tree entry is, as far as a checkout is concerned.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct TreeFile {
    oid: String,
    pub(super) path: String,
    pub(super) executable: bool,
}

/// Reads the output of `git ls-tree -r -z`: the regular files, in tree order. Symbolic links
/// (mode 120000) and submodules (160000) are not files of the checkout and are left out, and
/// every path that is not safe to write is an error.
pub(super) fn parse_tree(raw: &[u8]) -> Result<Vec<TreeFile>, String> {
    let mut files = Vec::new();
    for entry in raw.split(|&b| b == 0).filter(|e| !e.is_empty()) {
        let text = std::str::from_utf8(entry)
            .map_err(|_| "the repository has a file whose name is not valid UTF-8".to_string())?;
        let (meta, path) = text
            .split_once('\t')
            .ok_or_else(|| format!("unexpected `git ls-tree` output `{text}`"))?;
        let mut parts = meta.split(' ');
        let (mode, kind, oid) = (parts.next(), parts.next(), parts.next());
        let (Some(mode), Some(kind), Some(oid)) = (mode, kind, oid) else {
            return Err(format!("unexpected `git ls-tree` output `{text}`"));
        };
        // Only regular files: a link would let the repository point the loader at any file of
        // the user's disk, and a submodule is another repository.
        if kind != "blob" || !matches!(mode, "100644" | "100755") {
            continue;
        }
        check_path(path)?;
        files.push(TreeFile {
            oid: oid.to_string(),
            path: path.to_string(),
            executable: mode == "100755",
        });
    }
    Ok(files)
}

/// Refuses a path of a repository that must not be written below the checkout folder: one
/// that leaves it, one that a file system would read as `.git`, and, on Windows, one that
/// Windows cannot write as it is named.
pub(super) fn check_path(path: &str) -> Result<(), String> {
    check_path_for(path, cfg!(windows))
}

/// [`check_path`] for a platform: `windows` adds the Windows file name rules (a device name,
/// a `:` in a component, a name ending in a dot or a space). Git checks such files out fine
/// on Linux and macOS, so there they are no reason to refuse a whole dependency; the
/// lookalikes of `.git` and the reserved marker are refused everywhere, since they are a way
/// into the repository's own folder on some file system or the cache's own file.
pub(super) fn check_path_for(path: &str, windows: bool) -> Result<(), String> {
    const ON_WINDOWS: &str = "the repository cannot be checked out on Windows";
    let bad = |why: &str| {
        Err(format!(
            "the repository has a file `{}` ({why})",
            path.escape_debug()
        ))
    };
    if path.is_empty() {
        return bad("empty path");
    }
    if path.contains('\0') {
        return bad("NUL in its name");
    }
    if path.contains('\\') {
        return bad("a backslash in its name");
    }
    if path.starts_with('/') {
        return bad("an absolute path");
    }
    for (i, component) in path.split('/').enumerate() {
        if component.is_empty() {
            return bad("an empty path component");
        }
        if component == "." || component == ".." {
            return bad(&format!("a `{component}` component"));
        }
        if is_dot_git(component) {
            return bad("a `.git` component, or a name the file system reads as one");
        }
        if windows {
            // A `:` is a drive or a data stream on Windows (`C:x`, `a.txt:stream`).
            if component.contains(':') {
                return bad(&format!("a component that contains `:`; {ON_WINDOWS}"));
            }
            if component.ends_with('.') || component.ends_with(' ') {
                return bad(&format!("a name ending in a dot or a space; {ON_WINDOWS}"));
            }
            if is_device_name(component) {
                return bad(&format!(
                    "a name Windows reserves for a device; {ON_WINDOWS}"
                ));
            }
        }
        if i == 0 && component.eq_ignore_ascii_case(COMPLETE_MARKER) {
            return bad("the name is reserved for the cache");
        }
    }
    Ok(())
}

/// The code points that HFS+ and APFS ignore when they compare names (git's
/// `is_hfs_dotgit`): `.g\u{200c}it` is `.git` there.
fn is_hfs_ignorable(c: char) -> bool {
    matches!(c,
        '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}')
}

/// Whether a file system would take `component` for the `.git` folder: any letter case, the
/// code points HFS+ ignores mixed in, the NTFS short name (`git~1`, `git~2`, ...), and on NTFS
/// trailing dots and spaces or a data stream (`.git.`, `.git `, `.git::$INDEX_ALLOCATION`).
fn is_dot_git(component: &str) -> bool {
    let plain: String = component
        .chars()
        .filter(|c| !is_hfs_ignorable(*c))
        .collect::<String>()
        .to_lowercase();
    let name = plain.split(':').next().unwrap_or("");
    let name = name.trim_end_matches(['.', ' ']);
    name == ".git"
        || name
            .strip_prefix("git~")
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

/// Whether `component` is a device name on Windows (`con`, `aux.txt`, `COM1`, ...): the name
/// before the first dot decides, and trailing spaces do not count.
fn is_device_name(component: &str) -> bool {
    let stem = component
        .split('.')
        .next()
        .unwrap_or(component)
        .trim_end_matches(' ')
        .to_ascii_lowercase();
    matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
        || ["com", "lpt"].iter().any(|p| {
            stem.strip_prefix(p)
                .is_some_and(|n| matches!(n.as_bytes(), [b'1'..=b'9']))
        })
}

/// Writes the regular files of `commit` below `dest`, byte for byte as stored.
///
/// This deliberately does not use `git checkout` or `checkout-index`: those apply the
/// repository's `.gitattributes` (running the user's configured filter programs, which may be
/// `git-lfs` talking to a server the repository chose, expanding `$Id$`, changing line
/// endings) and create symbolic links. Here the blobs are copied out as they are.
// `File` has no destructor on the web, where this is never reached; the `drop` is for the others.
#[cfg_attr(target_family = "wasm", allow(clippy::drop_non_drop))]
fn write_tree(db: &Path, commit: &str, dest: &Path) -> Result<(), String> {
    use std::io::{BufRead, BufReader, Read, Write};

    validate_commit(commit)?;
    let listing = run_bytes(
        git_command()
            .arg("--git-dir")
            .arg(db)
            .args(["ls-tree", "-r", "-z", "--full-tree", "--"])
            .arg(commit),
    )?;
    let files = parse_tree(&listing)?;
    if files.is_empty() {
        return Ok(());
    }
    let mut child = git_command()
        .arg("--git-dir")
        .arg(db)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(spawn_error)?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
    let oids: Vec<String> = files.iter().map(|f| f.oid.clone()).collect();
    // Feeding and reading at once: neither pipe may fill up while the other side waits.
    let feeder = std::thread::spawn(move || {
        for oid in oids {
            if writeln!(stdin, "{oid}").is_err() {
                break;
            }
        }
    });
    let result = (|| {
        for file in &files {
            let mut header = String::new();
            stdout
                .read_line(&mut header)
                .map_err(|e| format!("cannot read from `git cat-file`: {e}"))?;
            let mut parts = header.split_whitespace();
            let size = match (parts.next(), parts.next(), parts.next()) {
                (Some(_), Some("blob"), Some(size)) => size.parse::<u64>().ok(),
                _ => None,
            }
            .ok_or_else(|| {
                format!(
                    "the object of `{}` is not in the repository (`git cat-file`: `{}`)",
                    file.path,
                    header.trim()
                )
            })?;
            let target = dest.join(&file.path);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create `{}`: {e}", parent.display()))?;
            }
            // `create_new`: a path that is already there (two names that are one on a
            // case-insensitive disk) is an error, never an overwrite.
            let mut out = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)
                .map_err(|e| format!("cannot write `{}`: {e}", target.display()))?;
            let copied = std::io::copy(&mut (&mut stdout).take(size), &mut out)
                .map_err(|e| format!("cannot write `{}`: {e}", target.display()))?;
            if copied != size {
                return Err(format!("`git cat-file` ended early in `{}`", file.path));
            }
            drop(out);
            #[cfg(unix)]
            if file.executable {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))
                    .map_err(|e| format!("cannot write `{}`: {e}", target.display()))?;
            }
            let mut newline = [0u8; 1];
            stdout
                .read_exact(&mut newline)
                .map_err(|e| format!("cannot read from `git cat-file`: {e}"))?;
        }
        Ok(())
    })();
    drop(stdout);
    let _ = feeder.join();
    let _ = child.kill();
    let _ = child.wait();
    result
}

/// A `git` command with the tool's settings: no prompt, English messages, only the allowed
/// transports, and nothing inherited that could send git to another repository (the tool may
/// be started by a git hook, which sets `GIT_DIR` and friends for its own repository).
fn git_command() -> Command {
    let mut cmd = Command::new("git");
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_CEILING_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_PREFIX",
        "GIT_QUARANTINE_PATH",
    ] {
        cmd.env_remove(var);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .env("GIT_ALLOW_PROTOCOL", ALLOWED_SCHEMES.join(":"))
        // The user's other settings stay (credential helpers, `url.<base>.insteadOf`, ssh):
        // these are the ones that would make a fetch into the cache do something else.
        .args([
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "protocol.ext.allow=never",
        ])
        .args([
            "-c",
            if cfg!(windows) {
                "core.hooksPath=NUL"
            } else {
                "core.hooksPath=/dev/null"
            },
        ]);
    cmd
}

fn spawn_error(e: std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        "the `git` program was not found: install git (and put it on the PATH) to use git dependencies"
            .to_string()
    } else {
        format!("cannot run `git`: {e}")
    }
}

/// Runs a command with a prompt-free, English-speaking `git`; its trimmed stdout, or what it
/// said on stderr.
fn run(cmd: &mut Command) -> Result<String, String> {
    run_bytes(cmd).map(|out| String::from_utf8_lossy(&out).trim().to_string())
}

/// [`run`], with the output as it is.
fn run_bytes(cmd: &mut Command) -> Result<Vec<u8>, String> {
    let output = cmd.stdin(Stdio::null()).output().map_err(spawn_error)?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    Err(failure_text(&output.stderr)
        .unwrap_or_else(|| format!("git exited with {}", output.status)))
}

/// What a failed command said, for a message: the credentials in it hidden first, and then the
/// last lines cut to length, so that a cut can never fall between a password and its `@`.
pub(super) fn failure_text(stderr: &[u8]) -> Option<String> {
    stderr_tail(&redact(&String::from_utf8_lossy(stderr)))
}

/// How many lines of git's stderr an error message keeps, and how long each may be.
const STDERR_LINES: usize = 4;
const STDERR_LINE_CHARS: usize = 300;

/// The last few lines of what a command said, joined with `; `: git can be very chatty (a
/// failed fetch of a big repository prints a line for every ref), and the end is where the
/// reason is.
pub(super) fn stderr_tail(stderr: &str) -> Option<String> {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let skipped = lines.len().saturating_sub(STDERR_LINES);
    let mut out: Vec<String> = Vec::new();
    if skipped > 0 {
        out.push(format!("({skipped} earlier lines left out)"));
    }
    for line in &lines[skipped..] {
        out.push(match line.char_indices().nth(STDERR_LINE_CHARS) {
            Some((end, _)) => format!("{}...", &line[..end]),
            None => (*line).to_string(),
        });
    }
    Some(out.join("; "))
}
