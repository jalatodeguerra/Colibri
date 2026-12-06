//! Assets: the files of a package that a program reads at run time (`import assets`), and the
//! patterns of `[build] assets` in `colibri.toml` that say which files they are.
//!
//! A pattern is written relative to the package folder, with `/` between the pieces:
//!
//! - a piece may hold `*` (any run of characters, also none) and `?` (one character);
//! - the piece `**` stands for any number of folders, also none;
//! - a pattern selects a file when it matches the file's path or the path of a folder above it,
//!   so `data` and `data/` both select everything below `data`; a trailing `/` insists on a
//!   folder, so `data/` does not select a file called `data`.
//!
//! A path an asset is read by (`assets.read("img/logo.png")`) is the same kind of text without
//! the wildcards: relative, `/`-separated, with no `.` or `..` piece. That is checked by
//! [`path_problem`] before anything is looked up, so a path never leaves the package.

/// Why `path` cannot name an asset, or `None` when it can: a relative path of plain pieces
/// separated by `/`. Written to say the same thing on every system, so a path with `\`, a
/// drive (`C:`), a root, a Windows device name or a trailing dot is refused everywhere.
pub fn path_problem(path: &str) -> Option<&'static str> {
    if path.is_empty() {
        return Some("the path is empty");
    }
    if path.starts_with('/') {
        return Some("the path is absolute: asset paths are relative to the package folder");
    }
    if path.contains('\\') {
        return Some("the path has a `\\`: write `/` between the pieces");
    }
    if path.contains('\0') {
        return Some("the path has a NUL character");
    }
    for piece in path.split('/') {
        match piece {
            "" => return Some("the path has an empty piece (`//` or a `/` at the end)"),
            "." => return Some("the path has a `.` piece"),
            ".." => return Some("the path leaves the package folder with `..`"),
            _ if piece.contains(':') => {
                return Some("a piece of the path has a `:`, which is not portable");
            }
            _ if piece.ends_with(['.', ' ']) => {
                return Some("a piece of the path ends with a `.` or a space, which Windows drops");
            }
            _ if super::fs::is_device_name(piece) => {
                return Some(
                    "a piece of the path is the name of a Windows device (`CON`, `NUL`, `COM1`, ..)",
                );
            }
            _ => {}
        }
    }
    None
}

/// One piece of a pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Piece {
    /// `**`: any number of folders.
    Folders,
    /// A name with `*` and `?` in it.
    Name(Vec<char>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Pattern {
    pieces: Vec<Piece>,
    /// The text ended with `/`: only a folder matches.
    folder: bool,
}

/// The patterns of `[build] assets`: which files of a package are its assets.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AssetPatterns {
    patterns: Vec<Pattern>,
    texts: Vec<String>,
}

/// Why `text` is not a good pattern, or `None` when it is.
pub fn pattern_problem(text: &str) -> Option<String> {
    let body = text.strip_suffix('/').unwrap_or(text);
    if body.is_empty() {
        return Some("a pattern cannot be empty".to_string());
    }
    for piece in body.split('/') {
        if piece == "**" {
            continue;
        }
        if piece.contains("**") {
            return Some("`**` must be a whole piece of the pattern (`a/**/b`)".to_string());
        }
        // The wildcards are not part of a name, so check the rest as a path piece would be.
        let plain = piece.replace(['*', '?'], "x");
        if let Some(problem) = path_problem(&plain) {
            return Some(problem.to_string());
        }
    }
    None
}

impl AssetPatterns {
    /// The patterns, or the first that is not valid and why.
    pub fn new(texts: &[String]) -> Result<AssetPatterns, String> {
        let mut patterns = Vec::new();
        for text in texts {
            if let Some(problem) = pattern_problem(text) {
                return Err(format!("`{text}`: {problem}"));
            }
            let (body, folder) = match text.strip_suffix('/') {
                Some(body) => (body, true),
                None => (text.as_str(), false),
            };
            let mut pieces = Vec::new();
            for p in body.split('/') {
                if p == "**" {
                    if !matches!(pieces.last(), Some(Piece::Folders)) {
                        pieces.push(Piece::Folders);
                    }
                } else {
                    pieces.push(Piece::Name(p.chars().collect()));
                }
            }
            patterns.push(Pattern { pieces, folder });
        }
        Ok(AssetPatterns {
            patterns,
            texts: texts.to_vec(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// The patterns as they were written.
    pub fn texts(&self) -> &[String] {
        &self.texts
    }

    /// Whether the file at `path` (valid by [`path_problem`]) is selected by any pattern.
    pub fn selects(&self, path: &str) -> bool {
        let pieces: Vec<&str> = path.split('/').collect();
        self.patterns.iter().any(|p| p.selects(&pieces))
    }

    /// Whether some file below the folder `dir` (valid by [`path_problem`]; `""` is the top) can
    /// be selected: a walk of the package needs to go no deeper than where this says yes.
    pub fn may_select_below(&self, dir: &str) -> bool {
        let pieces: Vec<&str> = if dir.is_empty() {
            Vec::new()
        } else {
            dir.split('/').collect()
        };
        self.patterns.iter().any(|p| p.may_select_below(&pieces))
    }

    /// The patterns that select none of `files`, for the build to name them.
    pub fn unmatched<'a>(&'a self, files: &[String]) -> Vec<&'a str> {
        let split: Vec<Vec<&str>> = files.iter().map(|f| f.split('/').collect()).collect();
        self.patterns
            .iter()
            .zip(&self.texts)
            .filter(|(p, _)| !split.iter().any(|f| p.selects(f)))
            .map(|(_, t)| t.as_str())
            .collect()
    }
}

impl Pattern {
    fn may_select_below(&self, dir: &[&str]) -> bool {
        // The folder or one above it is selected: so is everything below.
        (1..=dir.len()).any(|n| matches_pieces(&self.pieces, &dir[..n]))
            || starts_like(&self.pieces, dir)
    }

    fn selects(&self, file: &[&str]) -> bool {
        // The pattern against the whole path, and against every folder above the file.
        (1..=file.len()).any(|n| {
            let is_file = n == file.len();
            !(self.folder && is_file) && matches_pieces(&self.pieces, &file[..n])
        })
    }
}

/// Whether the folders `dir` can be the start of a path that the pieces match.
fn starts_like(pattern: &[Piece], dir: &[&str]) -> bool {
    let p_len = pattern.len();
    // `cur[i]` is `starts_like(&pattern[i..], &dir[j..])`, starting from `j = dir.len()`.
    let mut cur = vec![true; p_len + 1];
    cur[p_len] = false;
    let mut next = vec![false; p_len + 1];
    for &segment in dir.iter().rev() {
        next[p_len] = false;
        for i in (0..p_len).rev() {
            next[i] = match &pattern[i] {
                Piece::Folders => next[i + 1] || cur[i],
                Piece::Name(name) => cur[i + 1] && matches_name(name, segment),
            };
        }
        std::mem::swap(&mut cur, &mut next);
    }
    cur[0]
}

fn matches_pieces(pattern: &[Piece], path: &[&str]) -> bool {
    // `dp[j]` is whether `pattern[..i]` matches `path[..j]`.
    let mut dp = vec![false; path.len() + 1];
    dp[0] = true;
    for piece in pattern {
        match piece {
            Piece::Folders => {
                let mut seen = false;
                for slot in &mut dp {
                    seen |= *slot;
                    *slot = seen;
                }
            }
            Piece::Name(name) => {
                for j in (1..=path.len()).rev() {
                    dp[j] = dp[j - 1] && matches_name(name, path[j - 1]);
                }
                dp[0] = false;
            }
        }
    }
    dp[path.len()]
}

/// `*` and `?` against one name, by the usual two-pointer walk with one place to go back to.
fn matches_name(pattern: &[char], name: &str) -> bool {
    let name: Vec<char> = name.chars().collect();
    let (mut p, mut n) = (0, 0);
    let mut back: Option<(usize, usize)> = None;
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                back = Some((p, n));
                p += 1;
            }
            Some(&c) if c == '?' || c == name[n] => {
                p += 1;
                n += 1;
            }
            _ => match back {
                Some((bp, bn)) => {
                    back = Some((bp, bn + 1));
                    p = bp + 1;
                    n = bn + 1;
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patterns(texts: &[&str]) -> AssetPatterns {
        AssetPatterns::new(&texts.iter().map(|t| t.to_string()).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn paths_that_leave_the_package_are_refused() {
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../../x",
            "a/..",
            "./x",
            "a/./b",
            "a//b",
            "a/",
            "a\\b",
            "C:/x",
            "C:x",
            "a\0b",
            "x.",
            "x..",
            "a/b ",
            "a./b",
            "con",
            "CON",
            "data/Nul.txt",
            "aux.tar.gz",
            "a/COM1",
            "lpt9.log",
            "PRN ",
        ] {
            assert!(path_problem(bad).is_some(), "{bad:?}");
        }
        for good in [
            "a",
            "a/b.txt",
            "img/logo.png",
            ".hidden",
            "a b/c",
            "..x",
            "console",
            "com10",
            "x.y",
        ] {
            assert_eq!(path_problem(good), None, "{good:?}");
        }
    }

    #[test]
    fn a_folder_pattern_selects_what_is_below_it() {
        let p = patterns(&["data/", "logo.png"]);
        assert!(p.selects("data/a.txt"));
        assert!(p.selects("data/deep/er/a.txt"));
        assert!(p.selects("logo.png"));
        assert!(!p.selects("other/logo.png"));
        assert!(!p.selects("database/a.txt"));
        assert!(!p.selects("data"));
        // Without the slash the name selects the same folder, and a file of that name.
        let p = patterns(&["data"]);
        assert!(p.selects("data/a.txt"));
        assert!(p.selects("data"));
        // With it, only a folder.
        assert!(!patterns(&["data/"]).selects("data"));
    }

    #[test]
    fn wildcards_stay_inside_a_piece_and_double_star_crosses_folders() {
        let p = patterns(&["img/*.png"]);
        assert!(p.selects("img/a.png"));
        assert!(p.selects("img/.png"));
        assert!(!p.selects("img/a.jpg"));
        assert!(!p.selects("img/sub/a.png"));
        let p = patterns(&["t/**/*.html"]);
        assert!(p.selects("t/a.html"));
        assert!(p.selects("t/x/y/a.html"));
        assert!(!p.selects("t/x/y/a.txt"));
        assert!(!p.selects("u/a.html"));
        let p = patterns(&["f?.txt"]);
        assert!(p.selects("f1.txt"));
        assert!(!p.selects("f.txt"));
        assert!(!p.selects("f12.txt"));
        assert!(patterns(&["**"]).selects("a/b/c"));
        assert!(patterns(&["a*b*c"]).selects("aXXbYYc"));
        assert!(!patterns(&["a*b*c"]).selects("aXXbYY"));
    }

    #[test]
    fn a_walk_goes_only_where_a_pattern_can_match() {
        let below = |texts: &[&str], dir: &str| patterns(texts).may_select_below(dir);
        // A folder pattern: its folder and what is above it, and below it.
        assert!(below(&["data/"], ""));
        assert!(below(&["data/"], "data"));
        assert!(below(&["data/"], "data/deep/er"));
        assert!(!below(&["data/"], ".git"));
        assert!(!below(&["data/"], "target/debug"));
        assert!(!below(&["data/"], "database"));
        // A path: the folders on the way.
        assert!(below(&["a/b/c.txt"], "a"));
        assert!(below(&["a/b/c.txt"], "a/b"));
        assert!(!below(&["a/b/c.txt"], "a/x"));
        assert!(!below(&["a/b/c.txt"], "x"));
        // Wildcards and `**`.
        assert!(below(&["img/*.png"], "img"));
        assert!(!below(&["img/*.png"], "other"));
        assert!(below(&["t/**/*.html"], "t/x/y/z"));
        assert!(!below(&["t/**/*.html"], "u"));
        assert!(below(&["**/*.png"], "any/where"));
        assert!(below(&["*/logo.png"], "x"));
        assert!(!below(&["*/logo.png"], "x/y"));
        assert!(!below(&[], ""));
    }

    #[test]
    fn bad_patterns_are_named() {
        for bad in [
            "", "/", "/abs", "../x", "a/../b", "a\\b", "a**", "**b/c", "a//b", "./a", "C:/x",
        ] {
            assert!(pattern_problem(bad).is_some(), "{bad:?}");
            assert!(AssetPatterns::new(&[bad.to_string()]).is_err(), "{bad:?}");
        }
        for good in ["a", "a/", "a/**", "**/x", "a/*/b", "*.txt", "d?/x.*"] {
            assert_eq!(pattern_problem(good), None, "{good:?}");
        }
    }

    #[test]
    fn a_pattern_that_selects_nothing_is_found() {
        let p = patterns(&["a/", "b.txt", "c/*.png"]);
        let files = vec!["a/x".to_string(), "c/y.jpg".to_string()];
        assert_eq!(p.unmatched(&files), ["b.txt", "c/*.png"]);
    }

    #[test]
    fn pathological_double_star_patterns_finish_quickly() {
        let repeated = format!("{}x", "**/".repeat(30));
        let alternating = format!("{}x", "**/a/".repeat(20));
        let p = patterns(&[&repeated, &alternating]);
        assert_eq!(p.patterns[0].pieces.len(), 2);

        let start = std::time::Instant::now();
        assert!(!p.selects("a/a/a/a/a/a/a/a/a/a/a/a/a/a/a/a/a/a/a/a/y"));
        assert!(p.selects("a/a/a/a/a/a/a/a/a/a/a/a/a/a/a/a/a/a/a/a/x"));
        assert!(p.may_select_below("a/a/a/a/a/a/a/a/a/a/a/a/a/a/a/a/a/a/a/a"));
        assert!(
            start.elapsed() < std::time::Duration::from_millis(10),
            "glob matching took {:?}",
            start.elapsed()
        );
    }
}
