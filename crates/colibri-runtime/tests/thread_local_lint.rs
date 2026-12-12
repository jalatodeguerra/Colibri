//! The list of thread-locals is closed.
//!
//! A `Vm` that is built on one thread and used on others (the realtime design's 8.3.4, issue #262)
//! must not allocate, register a destructor or hold a pointer into another thread's state the
//! first time a new thread touches it. Every `thread_local!` of the engine is therefore a `const`
//! `Cell` of a plain value, with no destructor and no lazy initialisation, except the few that
//! are justified in `thread_locals.txt` next to this file.
//!
//! This test finds every `thread_local!` in `crates/*/src` and compares the list, name by name,
//! with `thread_locals.txt`. A new one fails the test until someone has decided what it is and
//! written it down: add a line to the file (with its kind and why it is safe) only after
//! reading the "Thread-locals" section of the SendVm design (a thread-local that holds an `Rc`,
//! a pointer, or anything with a destructor does not belong in a `Vm`).
//!
//! The kinds, and what the test checks of each:
//!
//! * `const-cell`: initialised by `const { .. }`, of type `Cell<T>` with `T` a plain `Copy`
//!   value (a number, a `bool`, an `Option` of one, a tuple of them). No lazy initialisation and
//!   no destructor: the first touch on a new thread allocates nothing and registers nothing.
//! * `const-destructor`: initialised by `const { .. }` but of a type with a destructor. The
//!   justification must say why no `Vm` that was moved reaches it.
//! * `lazy`: not `const`-initialised. Same obligation.
//! * `test`: in code that is only built for tests (`#[cfg(test)]` before it in its file, or on
//!   the `mod` that declares its file).
//! * `wasm-only`: only built for the web, where there is one thread.
//!
//! Scope: `crates/*/src/**/*.rs`. Files under `tests/`, `benches/` and `fuzz/` are not part of
//! any `Vm`. Thread-locals inside dependencies are not scanned either (`cargo deny` and the
//! dependency list are what watch those).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// One `static NAME: TYPE = INIT` inside a `thread_local!` block.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Found {
    /// Path from the `crates` folder, with `/`.
    file: String,
    name: String,
    ty: String,
    init: String,
    /// The text of the file up to the block, comments removed (for the `cfg(test)` check).
    before: String,
}

impl Found {
    fn key(&self) -> String {
        format!("{}::{}", self.file, self.name)
    }
}

/// `src` without comments (line, block and doc comments), with the inside of string and char
/// literals blanked out.
fn strip_comments(src: &str) -> String {
    let b: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let next = b.get(i + 1).copied();
        if c == '/' && next == Some('/') {
            while i < b.len() && b[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            let mut depth = 1;
            i += 2;
            while i < b.len() && depth > 0 {
                if b[i] == '/' && b.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if b[i] == '*' && b.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            out.push(' ');
        } else if c == '\'' {
            // A char literal (`'"'`, `'\\''`) is blanked so that its quote does not open a
            // string; a lifetime (`'a`) is only the quote.
            if next == Some('\\') {
                // Past the escaped character, which may itself be a quote.
                let mut j = i + 3;
                while j < b.len() && b[j] != '\'' {
                    j += 1;
                }
                out.push_str("'_'");
                i = j + 1;
            } else if b.get(i + 2) == Some(&'\'') {
                out.push_str("'_'");
                i += 3;
            } else {
                out.push(c);
                i += 1;
            }
        } else if c == 'r'
            && matches!(next, Some('"' | '#'))
            && (i == 0 || !(b[i - 1].is_alphanumeric() || b[i - 1] == '_'))
        {
            // A raw string: no escapes, ends at a quote and as many `#` as it began with.
            let mut j = i + 1;
            let mut hashes = 0;
            while b.get(j) == Some(&'#') {
                hashes += 1;
                j += 1;
            }
            if b.get(j) != Some(&'"') {
                out.push(c);
                i += 1;
                continue;
            }
            j += 1;
            loop {
                if j >= b.len() {
                    break;
                }
                if b[j] == '"' && (0..hashes).all(|k| b.get(j + 1 + k) == Some(&'#')) {
                    j += 1 + hashes;
                    break;
                }
                j += 1;
            }
            out.push_str("r\"\"");
            i = j;
        } else if c == '"' {
            // A string literal becomes `""`: what is inside it is not code (a `//` is no comment,
            // a `thread_local!` is no thread-local).
            out.push_str("\"\"");
            i += 1;
            while i < b.len() {
                if b[i] == '\\' && i + 1 < b.len() {
                    i += 2;
                    continue;
                }
                if b[i] == '"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

/// Index of the delimiter that closes the one at `open` (`(`, `[` or `{`), counting all three.
fn close_of(s: &[char], open: usize) -> usize {
    let mut depth = 0i32;
    for (i, &c) in s.iter().enumerate().skip(open) {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
    }
    panic!("an unclosed delimiter in a thread_local! block");
}

/// Splits at the `;` that are not inside brackets.
fn split_items(body: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    for c in body.chars() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            _ => {}
        }
        if c == ';' && depth == 0 {
            items.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    items.push(cur);
    items.into_iter().filter(|s| !s.trim().is_empty()).collect()
}

/// `static NAME: TYPE = INIT` of one item (attributes and `pub` in front are skipped).
fn parse_item(item: &str) -> (String, String, String) {
    let at = item
        .find("static ")
        .unwrap_or_else(|| panic!("no `static` in a thread_local! item: {item:?}"));
    let rest = &item[at + "static ".len()..];
    let colon = rest.find(':').expect("`:` after the name");
    let name = rest[..colon].trim().to_string();
    let after = &rest[colon + 1..];
    // The type ends at the first `=` that is not inside angle brackets (`->` is not a bracket).
    let chars: Vec<char> = after.chars().collect();
    let mut angle = 0i32;
    let mut end = None;
    for (i, &c) in chars.iter().enumerate() {
        match c {
            '<' => angle += 1,
            '>' if i == 0 || chars[i - 1] != '-' => angle -= 1,
            '=' if angle == 0 => {
                end = Some(i);
                break;
            }
            _ => {}
        }
    }
    let end = end.expect("`=` after the type");
    let ty: String = chars[..end].iter().collect();
    let init: String = chars[end + 1..].iter().collect();
    (name, ty.trim().to_string(), init.trim().to_string())
}

/// Every thread-local of `src` (the contents of the file `file`), and a hit for each
/// `#[thread_local]` attribute (written as an item with the name `#[thread_local]`).
fn scan(file: &str, src: &str) -> Vec<Found> {
    let text = strip_comments(src);
    let chars: Vec<char> = text.chars().collect();
    let mut found = Vec::new();
    let needle: Vec<char> = "thread_local".chars().collect();
    let mut i = 0;
    while i + needle.len() <= chars.len() {
        if chars[i..i + needle.len()] != needle[..] {
            i += 1;
            continue;
        }
        // Not part of a longer name (`my_thread_local`, `thread_local_x`).
        let word_before = i > 0 && (chars[i - 1].is_alphanumeric() || chars[i - 1] == '_');
        let after = i + needle.len();
        let word_after = chars
            .get(after)
            .is_some_and(|c| c.is_alphanumeric() || *c == '_');
        if word_before || word_after {
            i += needle.len();
            continue;
        }
        let mut j = after;
        while chars.get(j).is_some_and(|c| c.is_whitespace()) {
            j += 1;
        }
        let before: String = chars[..i].iter().collect();
        if chars.get(j) == Some(&'!') {
            j += 1;
            while chars.get(j).is_some_and(|c| c.is_whitespace()) {
                j += 1;
            }
            assert!(
                matches!(chars.get(j), Some('{' | '(')),
                "{file}: a thread_local! that is not followed by a block"
            );
            let close = close_of(&chars, j);
            let body: String = chars[j + 1..close].iter().collect();
            for item in split_items(&body) {
                let (name, ty, init) = parse_item(&item);
                found.push(Found {
                    file: file.to_string(),
                    name,
                    ty,
                    init,
                    before: before.clone(),
                });
            }
            i = close + 1;
        } else if i >= 2 && chars[i - 1] == '[' && chars[i - 2] == '#' && chars.get(j) == Some(&']')
        {
            found.push(Found {
                file: file.to_string(),
                name: "#[thread_local]".to_string(),
                ty: String::new(),
                init: String::new(),
                before,
            });
            i = j;
        } else {
            i += needle.len();
        }
    }
    found
}

fn crates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the crates folder")
        .to_path_buf()
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Every thread-local of `crates/*/src`.
fn scan_tree(root: &Path) -> (Vec<Found>, usize) {
    let mut crate_dirs: Vec<_> = fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.join("src").is_dir())
        .collect();
    crate_dirs.sort();
    let mut found = Vec::new();
    let mut files = 0;
    for dir in crate_dirs {
        let mut paths = Vec::new();
        rust_files(&dir.join("src"), &mut paths);
        for path in paths {
            files += 1;
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let src = fs::read_to_string(&path).unwrap();
            found.extend(scan(&rel, &src));
        }
    }
    (found, files)
}

#[derive(Debug)]
struct Allowed {
    key: String,
    kind: String,
    why: String,
}

fn read_allow_list() -> Vec<Allowed> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/thread_locals.txt");
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut list = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.splitn(3, '|').map(str::trim).collect();
        assert!(
            parts.len() == 3 && parts.iter().all(|p| !p.is_empty()),
            "thread_locals.txt line {}: `file::NAME | kind | why`, all three parts: {line:?}",
            n + 1
        );
        list.push(Allowed {
            key: parts[0].to_string(),
            kind: parts[1].to_string(),
            why: parts[2].to_string(),
        });
    }
    list
}

/// Whether `ty` is `Cell<T>` of a plain `Copy` value.
fn is_plain_cell(ty: &str) -> bool {
    let ty: String = ty.chars().filter(|c| !c.is_whitespace()).collect();
    let ty = ty.strip_prefix("std::cell::").unwrap_or(&ty);
    let Some(inner) = ty.strip_prefix("Cell<").and_then(|t| t.strip_suffix('>')) else {
        return false;
    };
    let prim = |t: &str| {
        matches!(
            t,
            "bool"
                | "u8"
                | "u16"
                | "u32"
                | "u64"
                | "usize"
                | "i8"
                | "i16"
                | "i32"
                | "i64"
                | "isize"
                | "f32"
                | "f64"
        )
    };
    if prim(inner) {
        return true;
    }
    if let Some(opt) = inner
        .strip_prefix("Option<")
        .and_then(|t| t.strip_suffix('>'))
    {
        return prim(opt);
    }
    if let Some(tuple) = inner.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
        return !tuple.is_empty() && tuple.split(',').filter(|p| !p.is_empty()).all(prim);
    }
    false
}

fn is_const_init(init: &str) -> bool {
    let init = init.trim_start();
    init.strip_prefix("const")
        .is_some_and(|rest| rest.trim_start().starts_with('{'))
}

/// Whether a `#[cfg(test)]` comes anywhere before the block in its file. This is loose: a
/// `#[cfg(test)]` on an earlier, unrelated item passes it too. The kind `test` is the reviewer's
/// statement; this only catches a file that has no test gate before the block at all.
fn after_cfg_test(before: &str) -> bool {
    before.contains("#[cfg(test)]")
}

/// Whether the file's own `mod` declaration (in `mod.rs`, its parent file, `lib.rs` or
/// `main.rs`) has a `#[cfg(test)]` on it.
fn declared_under_cfg_test(root: &Path, file: &str) -> bool {
    let path = root.join(file);
    let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
    let dir = path.parent().unwrap();
    let mut candidates = vec![dir.join("mod.rs"), dir.join("lib.rs"), dir.join("main.rs")];
    if let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) {
        candidates.push(parent.join(format!("{}.rs", name.to_string_lossy())));
    }
    for cand in candidates {
        let Ok(src) = fs::read_to_string(&cand) else {
            continue;
        };
        let text = strip_comments(&src);
        for pattern in [format!("mod {stem};"), format!("mod {stem} {{")] {
            let mut from = 0;
            while let Some(at) = text[from..].find(&pattern) {
                let at = from + at;
                let head = &text[..at];
                let start = head.rfind([';', '}', '{']).map_or(0, |p| p + 1);
                if head[start..].contains("#[cfg(test)]") {
                    return true;
                }
                from = at + pattern.len();
            }
        }
    }
    false
}

#[test]
fn every_thread_local_of_the_engine_is_on_the_reviewed_list() {
    let root = crates_dir();
    let (found, files) = scan_tree(&root);
    assert!(
        files > 100 && found.len() > 15,
        "the scan looks at nothing: {files} files, {} thread-locals",
        found.len()
    );
    let allowed = read_allow_list();

    // The two lists are the same multiset of `file::NAME`.
    let mut have: BTreeMap<String, usize> = BTreeMap::new();
    for f in &found {
        *have.entry(f.key()).or_default() += 1;
    }
    let mut listed: BTreeMap<String, usize> = BTreeMap::new();
    for a in &allowed {
        *listed.entry(a.key.clone()).or_default() += 1;
    }
    let new: Vec<String> = have
        .iter()
        .filter(|(k, n)| listed.get(*k) != Some(n))
        .map(|(k, n)| {
            format!(
                "{k} (found {n}, listed {})",
                listed.get(k).copied().unwrap_or(0)
            )
        })
        .collect();
    let stale: Vec<String> = listed
        .iter()
        .filter(|(k, n)| have.get(*k) != Some(n))
        .map(|(k, n)| {
            format!(
                "{k} (listed {n}, found {})",
                have.get(k).copied().unwrap_or(0)
            )
        })
        .collect();
    assert!(
        new.is_empty() && stale.is_empty(),
        "the thread-locals of crates/*/src and crates/colibri-runtime/tests/thread_locals.txt differ.\n\
         New (not on the list): {new:#?}\n\
         Stale (on the list, not found): {stale:#?}\n\
         A new thread-local needs a decision before it goes on the list: see the header of this test."
    );

    // Each listed entry is what its kind says.
    for f in &found {
        let a = allowed
            .iter()
            .find(|a| a.key == f.key())
            .expect("compared above");
        assert!(a.why.len() >= 10, "{}: say why ({:?})", a.key, a.why);
        match a.kind.as_str() {
            "const-cell" => {
                assert!(
                    is_const_init(&f.init),
                    "{}: a const-cell must be initialised with `const {{ .. }}`, not `{}`",
                    a.key,
                    f.init
                );
                assert!(
                    is_plain_cell(&f.ty),
                    "{}: a const-cell must be a `Cell` of a plain number or bool, not `{}`",
                    a.key,
                    f.ty
                );
            }
            "const-destructor" => {
                assert!(
                    is_const_init(&f.init),
                    "{}: initialised with `const {{ .. }}`",
                    a.key
                );
                assert!(
                    !is_plain_cell(&f.ty),
                    "{}: `{}` has no destructor: list it as a const-cell",
                    a.key,
                    f.ty
                );
            }
            "lazy" => {
                assert!(
                    !is_const_init(&f.init),
                    "{}: it is const-initialised: list it as a const-cell or const-destructor",
                    a.key
                );
            }
            "test" => {
                let root = &root;
                assert!(
                    after_cfg_test(&f.before) || declared_under_cfg_test(root, &f.file),
                    "{}: listed as test-only but no `#[cfg(test)]` is on it or on its module",
                    a.key
                );
            }
            "wasm-only" => {
                assert!(
                    f.file.starts_with("colibri-web/"),
                    "{}: wasm-only is for the web crate",
                    a.key
                );
            }
            other => panic!("{}: unknown kind `{other}`", a.key),
        }
    }
}

// ---- the scanner itself: it must not pass by finding nothing ----

#[test]
fn the_scanner_finds_the_forms_a_thread_local_comes_in() {
    let src = r##"
// thread_local! { static IN_COMMENT: Cell<u8> = const { Cell::new(0) }; }
const NOT_ONE: &str = "thread_local! { static IN_STRING: Cell<u8> = const { Cell::new(0) }; }";
fn my_thread_local() {}
fn quotes() {
    let _ = ('"', '\'', '\\', "a\"thread_local!{}", r#"thread_local! { static R: Cell<u8> = const { Cell::new(0) }; }"#);
}
thread_local! {
    /// A doc comment, with a ; inside.
    static A: Cell<u32> = const { Cell::new(0) };
    pub static B: RefCell<Vec<(u8, u8)>> = const { RefCell::new(Vec::new()) }
}
std::thread_local! {
    static C: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}
mod m {
    thread_local!(static D: Counters = Counters::default());
}
#[thread_local]
static E: u8 = 0;
"##;
    let found = scan("x/src/y.rs", src);
    let names: Vec<_> = found.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["A", "B", "C", "D", "#[thread_local]"], "{found:#?}");
    assert_eq!(found[0].ty, "Cell<u32>");
    assert!(is_const_init(&found[0].init) && is_plain_cell(&found[0].ty));
    assert_eq!(found[1].ty, "RefCell<Vec<(u8, u8)>>");
    assert!(!is_plain_cell(&found[1].ty));
    assert!(is_plain_cell(&found[2].ty) && is_const_init(&found[2].init));
    assert!(!is_const_init(&found[3].init));
}

#[test]
fn what_counts_as_a_plain_cell() {
    for ok in [
        "Cell<u64>",
        "std::cell::Cell<bool>",
        "Cell<Option<usize>>",
        "Cell<(u32, u16, u16)>",
        "Cell<f64>",
    ] {
        assert!(is_plain_cell(ok), "{ok}");
    }
    for bad in [
        "RefCell<u64>",
        "Cell<String>",
        "Cell<Vec<u8>>",
        "Cell<Rc<u8>>",
        "Cell<Option<String>>",
        "Cell<Box<u8>>",
        "Cell<()>",
        "Counters",
        "OnceCell<u8>",
    ] {
        assert!(!is_plain_cell(bad), "{bad}");
    }
    assert!(is_const_init("const { Cell::new(0) }"));
    assert!(is_const_init("const{ Cell::new(0) }"));
    assert!(!is_const_init("Cell::new(0)"));
    assert!(!is_const_init("Counters::default()"));
}
