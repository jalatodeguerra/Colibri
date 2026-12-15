//! `colibri doc --std DIR`: writes the standard library reference as Markdown, one page for
//! each module and an index, from what the toolchain itself knows about the modules.
//!
//! The modules written in Rust are described by their interface (`.cbi`) text, the same text
//! the checker reads, so a signature on a page can never differ from what a program is checked
//! against. The modules written in Colibri (`vec`, `httpd`) are parsed from their source, and
//! only their `pub` items are shown. A `///` comment before an item is its documentation and
//! lands on the page. The interface text has no comments, and its hash must not depend on any,
//! so the docs of the modules written in Rust are a table of their own (`colibri_std::docs`)
//! that [`with_docs`] puts in front of the items before the page is made. Each page also has a
//! one-line summary kept in [`SUMMARIES`].
//!
//! [`std_pages`] is the whole generator and has no side effects. The `guide` tests compare
//! it with the committed pages, so a change to a signature fails the build until the pages are
//! regenerated.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::ExitCode;

use colibri_syntax::ast::{FnBody, Item, ItemKind, Pat, PatKind, StructDecl, TopLevel, TypeKind};
use colibri_syntax::{Diagnostic, FileId, parse_file, parse_interface_file};

/// The name of the index page.
pub const INDEX: &str = "README.md";

/// What each module is for, in a sentence: the interface text carries no description, so this
/// table does. `std_pages` panics for a module that is missing here, so a new module cannot be
/// added without a line.
const SUMMARIES: &[(&str, &str)] = &[
    ("args", "Command-line argument parsing."),
    (
        "assets",
        "The files that ship with the program, listed under `[build] assets` in `colibri.toml`: read from the package folder by `run` and `test`, and from the executable that `colibri build` writes.",
    ),
    (
        "base64",
        "Base64 encoding and decoding of text and of `Bytes`.",
    ),
    (
        "csv",
        "CSV text to records or to rows with a header, and back.",
    ),
    ("datetime", "Dates, times and their formatting."),
    (
        "fs",
        "Files and folders: whole-file reads and writes, listing, metadata, and `File` handles that read or write piece by piece. The whole-file functions hold the thread until they finish and give other coroutines no turn; the methods of `File` wait without blocking.",
    ),
    (
        "gzip",
        "gzip compression and decompression of `Bytes` and of files. The decompressing functions stop at a limit on the size of the result (256 MiB, or the `max_bytes` of the `_up_to` form), so a small file that expands without bound is `gzip.Error.TooLarge`. The functions on files need `fs`; those on `Bytes` need nothing.",
    ),
    (
        "hash",
        "SHA-256 and HMAC-SHA-256 digests of `Bytes`, an incremental `Sha256` hasher, and `constant_time_eq`.",
    ),
    (
        "hex",
        "Hexadecimal encoding and decoding of text and of `Bytes`.",
    ),
    (
        "http",
        "A blocking HTTP client that does not block other coroutines.",
    ),
    (
        "httpd",
        "An HTTP/1.1 server written in Colibri on top of `net`: a router, request bodies, streamed responses, limits and timeouts, and a graceful stop.",
    ),
    ("io", "Standard input and output."),
    (
        "json",
        "JSON: `encode`, typed `decode[T]`, and `Value` for a document of unknown shape.",
    ),
    (
        "log",
        "Leveled messages (`debug`, `info`, `warn`, `error`) to standard error, as `[LEVEL] message key=value`, with optional fields and an optional UTC timestamp. The minimum level is `info`; `set_level` changes it, and so does the environment variable `COLIBRI_LOG` (`COLIBRI_LOG=debug,time`). Levels are given by name, as text.",
    ),
    (
        "math",
        "Math functions and constants. Every function can be called from `@realtime` code, where it gives the same bits as in the interpreter. The `float` methods `min` and `max` ignore a `nan` operand and take `-0.0` and `0.0` for equal zeros.",
    ),
    (
        "net",
        "TCP sockets over IPv4 and IPv6 that read and write lines, bytes and text without blocking other coroutines.",
    ),
    (
        "os",
        "Environment variables, the program's arguments, `exit` and the process's termination signals.",
    ),
    (
        "path",
        "Path manipulation. Paths are `/`-separated text on every system, and what these functions give back uses `/`. On Windows, and only there, a `\\` in a path that comes in is a separator too (`C:\\dir\\file`, `\\\\host\\share\\x`), so a path typed or read the system's way works in every function; on Unix `\\` is an ordinary character of a name. `from_native` and `to_native` convert on purpose.",
    ),
    ("process", "Running subprocesses, with pipes."),
    ("rand", "Random numbers."),
    ("regex", "Regular expressions."),
    ("str", "String helpers and parsing."),
    (
        "term",
        "The terminal: whether the standard streams are one, its size, raw mode (given back at the end of the program, after a panic and after a signal), and keys, pastes, focus changes and resizes as events decoded from what the terminal sends, read without blocking other coroutines. Windows uses the console's virtual terminal input, so the same decoder serves both.",
    ),
    (
        "time",
        "Clocks and sleeping. `sleep` holds the whole thread until it ends; in a coroutine, use `wait`, which lets the others run.",
    ),
    (
        "toml",
        "`toml.parse` into a `json.Value`, typed `toml.decode[T]`, and `toml.encode` / `toml.pretty`.",
    ),
    (
        "url",
        "URLs (RFC 3986): `parse` into a `Url` whose parts stay percent-encoded, `format`, and `join` of a relative reference against a base. Percent-encoding for a component, a path and a form, and query strings as ordered pairs or as a `Map`. IPv6 zone identifiers and IPvFuture hosts are refused.",
    ),
    (
        "vec",
        "Vectors of 2, 3 and 4 components of `f32` and `i32`, written in Colibri on top of the operator interfaces.",
    ),
    (
        "websocket",
        "WebSockets (RFC 6455), client and server, over `ws` and `wss`: `connect` to a URL, `accept` on a `net` connection, and `httpd.websocket` to serve one from an HTTP handler. Messages arrive whole (fragments are put together), pings are answered, and the limits on frames and messages hold against any peer. Waits are the connection's own: no thread for a socket, and a cancel or a timeout loses nothing. No permessage-deflate.",
    ),
    (
        "zip",
        "Reading, extracting and creating zip archives, as `Bytes` or as files (`fs`). Extraction refuses entry names that climb out of the target folder (`..`, absolute names, drive letters), names with a backslash (`\\` is a separator on Windows, so it is never taken for `/`), and names that Windows cannot keep (device names such as `CON`, `nul .txt` or `CONOUT$`, and parts that end in a dot or a space) as `Unsafe`, the same on every system; it writes nothing through a symbolic link, and every expanding function stops at a size limit (256 MiB, or the `max_bytes` of the `_up_to` form). Stored and deflated entries only; Zip64 (over 4 GiB, over 65535 entries, or a writer's Zip64 records even for a small file) is `Unsupported`.",
    ),
];

/// Where a module comes from, which decides what is shown of it.
enum Origin {
    /// A host module: its interface text, every item of which is part of the module.
    Interface(String),
    /// A module written in Colibri: its source, of which only `pub` items are part of the module.
    Source(String),
}

/// One standard module: its name, its capabilities and where its declarations are.
struct Module {
    name: String,
    caps: Vec<String>,
    origin: Origin,
    /// How the capabilities are spread over the items.
    spread: Spread,
    /// Whether a method of one of its types carries a capability of its own.
    methods_need: bool,
}

/// Which items of a module need its capabilities. The checker asks for a capability at each
/// call of a function that carries it, so a module can have both kinds.
#[derive(Clone, Copy, PartialEq)]
enum Spread {
    /// No item needs one.
    None,
    /// Every function of the module needs one (the methods of its types do not need their own).
    EveryFunction,
    /// Some functions need one, and each says so.
    SomeFunctions,
    /// A module written in Colibri: it may need what the modules it imports need.
    ThroughImports,
}

fn modules() -> Vec<Module> {
    let mut out = Vec::new();
    for name in colibri_std::MODULES {
        let interface = colibri_std::interface(name).expect("a listed module has an interface");
        let (caps, text) = split_header(&interface.canonical_text());
        let (spread, methods_need) = spread_of(&text);
        let text = with_docs(name, &text);
        out.push(Module {
            name: name.to_string(),
            caps,
            origin: Origin::Interface(text),
            spread,
            methods_need,
        });
    }
    // A module written in Colibri needs what the modules it imports need.
    let host_caps: Vec<(String, Vec<String>)> = out
        .iter()
        .map(|m| (m.name.clone(), m.caps.clone()))
        .collect();
    for source in colibri_std::sources() {
        let mut caps: Vec<String> = Vec::new();
        for line in source.text.lines().filter(|l| l.starts_with("import std.")) {
            let named = line["import std.".len()..]
                .split([' ', '.'])
                .next()
                .unwrap_or_default();
            for (name, c) in &host_caps {
                if name == named {
                    for cap in c {
                        if !caps.contains(cap) {
                            caps.push(cap.clone());
                        }
                    }
                }
            }
        }
        let spread = if caps.is_empty() {
            Spread::None
        } else {
            // What the module's own calls need, not everything its imports could: said by hand.
            caps = through_imports(source.name)
                .2
                .iter()
                .map(|c| c.to_string())
                .collect();
            Spread::ThroughImports
        };
        caps.sort();
        out.push(Module {
            name: source.name.to_string(),
            caps,
            origin: Origin::Source(source.text.to_string()),
            spread,
            methods_need: false,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// What a module written in Colibri needs, said exactly: a short tag for the index and a
/// sentence for the page. The checker asks for a capability where a call is written, and the
/// calls inside such a module are not visible in its interface, so this is written by hand and
/// checked against the checker by a test in `colibri-std` (`httpd_needs_net_and_clock_and_nothing_else`):
/// the tag, the sentence, and the capabilities the module needs.
fn through_imports(module: &str) -> (&'static str, &'static str, &'static [&'static str]) {
    match module {
        "httpd" => (
            "to import",
            "`listen` starts listening with `net.listen` (`net`), and every response reads the clock for its `Date` header with `time.unix` (`clock`, which `os` implies). The checker looks at the whole module, so a program that imports `httpd` needs a host that grants `net` and `clock` (or `os` instead of `clock`), even if it only builds responses.",
            &["clock", "net"],
        ),
        other => panic!("doccmd::through_imports has no description for `{other}`"),
    }
}

/// The text of a module's interface with the doc comment of every item put in front of it
/// (`///` lines), from the table in `colibri_std::docs`. The interface the checker reads and
/// hashes carries no comments; the docs are added here, to the copy the page is made from, so
/// they cannot change what a program is checked against. Panics when an item has no doc or the
/// table names an item that does not exist, so the two cannot drift.
fn with_docs(module: &str, text: &str) -> String {
    with_docs_of(module, colibri_std::docs(module), text)
}

/// [`with_docs`] for a given table.
fn with_docs_of(module: &str, table: &[(&str, &str)], text: &str) -> String {
    let (file, _) = parse_interface_file(FileId(0), text);
    let mut seen: Vec<&str> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    // (offset, text to insert): items go at the start of their line, a variant or a field of a
    // one-line declaration goes on a line of its own in front of it.
    let mut inserts: Vec<(usize, String)> = Vec::new();
    let mut want = |key: String, at: usize, own_line: bool, indent: &str| match table
        .iter()
        .find(|(k, _)| *k == key)
    {
        Some((k, doc)) => {
            seen.push(k);
            let mut lines = String::new();
            for line in doc.lines() {
                if line.is_empty() {
                    let _ = writeln!(lines, "{indent}///");
                } else {
                    let _ = writeln!(lines, "{indent}/// {line}");
                }
            }
            if own_line {
                inserts.push((at, format!("\n{lines}")));
            } else {
                inserts.push((at, lines));
            }
        }
        None => missing.push(key),
    };
    let line_start = |offset: u32| text[..offset as usize].rfind('\n').map_or(0, |i| i + 1);
    for top in &file.items {
        let TopLevel::Item(item) = top else { continue };
        let at = line_start(item.span.start);
        match &item.kind {
            ItemKind::Fn(d) => want(d.name.name.clone(), at, false, ""),
            ItemKind::TypeAlias(d) => want(d.name.name.clone(), at, false, ""),
            ItemKind::Binding(b) => want(binding_name(&b.pat), at, false, ""),
            ItemKind::Struct(d) => {
                want(d.name.name.clone(), at, false, "");
                for f in &d.fields {
                    let key = format!("{}.{}", d.name.name, f.name.name);
                    want(key, f.span.start as usize, true, "");
                }
            }
            ItemKind::Enum(d) => {
                want(d.name.name.clone(), at, false, "");
                for v in &d.variants {
                    let key = format!("{}.{}", d.name.name, v.name.name);
                    want(key, v.span.start as usize, true, "");
                }
            }
            ItemKind::Impl(d) => {
                let TypeKind::Named { path, .. } = &d.target.kind else {
                    continue;
                };
                let owner = path.last().map(|i| i.name.clone()).unwrap_or_default();
                for m in &d.items {
                    if let ItemKind::Fn(f) = &m.kind {
                        let key = format!("{owner}.{}", f.name.name);
                        want(key, line_start(m.span.start), false, "    ");
                    }
                }
            }
            _ => {}
        }
    }
    let unused: Vec<&str> = table
        .iter()
        .map(|(k, _)| *k)
        .filter(|k| !seen.contains(k))
        .collect();
    assert!(
        missing.is_empty() && unused.is_empty(),
        "the docs of the standard module `{module}` (colibri_std::docs) do not match its interface: no doc for {missing:?}, docs for items that do not exist {unused:?}"
    );
    inserts.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    let mut out = text.to_string();
    for (at, lines) in inserts {
        out.insert_str(at, &lines);
    }
    out
}

/// How the `@requires(..)` attributes of an interface are spread over its top-level functions.
fn spread_of(text: &str) -> (Spread, bool) {
    let (file, _) = parse_interface_file(FileId(0), text);
    let (mut with, mut without) = (0, 0);
    let mut methods_need = false;
    for top in &file.items {
        if let TopLevel::Item(item) = top
            && let ItemKind::Impl(decl) = &item.kind
        {
            methods_need |= decl
                .items
                .iter()
                .any(|m| m.attrs.iter().any(|a| a.name.name == "requires"));
        }
        if let TopLevel::Item(item) = top
            && matches!(item.kind, ItemKind::Fn(_))
        {
            if item.attrs.iter().any(|a| a.name.name == "requires") {
                with += 1;
            } else {
                without += 1;
            }
        }
    }
    let spread = match (with, without) {
        (0, _) => Spread::None,
        (_, 0) => Spread::EveryFunction,
        _ => Spread::SomeFunctions,
    };
    (spread, methods_need)
}

/// The byte span `(start, end)` of the `@interface(..)` header in `text`, if any.
fn find_interface_header(text: &str) -> Option<(usize, usize)> {
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("@interface(") {
            let start = offset + (line.len() - trimmed.len());
            let open = start + "@interface".len();
            let mut depth = 0usize;
            let mut in_str = false;
            let mut escape = false;
            let mut in_comment = false;
            for (rel, ch) in text[open..].char_indices() {
                if in_comment {
                    if ch == '\n' {
                        in_comment = false;
                    }
                    continue;
                }
                if in_str {
                    if escape {
                        escape = false;
                    } else if ch == '\\' {
                        escape = true;
                    } else if ch == '"' {
                        in_str = false;
                    }
                    continue;
                }
                if ch == '/' && text[open + rel..].starts_with("//") {
                    in_comment = true;
                    continue;
                }
                match ch {
                    '"' => in_str = true,
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some((start, open + rel + 1));
                        }
                    }
                    _ => {}
                }
            }
            return Some((start, offset + line.len()));
        }
        offset += line.len();
    }
    None
}

/// The byte index of the closing `"` in `s` (after the opening `"`), respecting `\` escapes.
fn find_string_end(s: &str) -> Option<usize> {
    let mut escape = false;
    for (i, ch) in s.char_indices() {
        if escape {
            escape = false;
        } else if ch == '\\' {
            escape = true;
        } else if ch == '"' {
            return Some(i);
        }
    }
    None
}

/// The capabilities named by the `@interface(..)` header, and the text with that header
/// blanked out (so that offsets stay where they were).
fn split_header(text: &str) -> (Vec<String>, String) {
    let Some((start, end)) = find_interface_header(text) else {
        return (Vec::new(), text.to_string());
    };
    let args = text[start..end]
        .strip_prefix("@interface(")
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or("");
    let mut caps = Vec::new();
    let mut rest = args.trim();
    while !rest.is_empty() {
        let Some((key, after)) = rest.split_once('=') else {
            break;
        };
        let key = key.trim();
        let after = after.trim_start();
        let (value, tail) = if let Some(inner) = after.strip_prefix('[') {
            let Some(close) = inner.find(']') else {
                break;
            };
            (&after[..close + 2], &inner[close + 1..])
        } else if let Some(inner) = after.strip_prefix('"') {
            let Some(close) = find_string_end(inner) else {
                break;
            };
            (&after[..close + 2], &inner[close + 1..])
        } else {
            let close = after.find(',').unwrap_or(after.len());
            (&after[..close], &after[close..])
        };
        if key == "caps" {
            let inner = value
                .trim()
                .strip_prefix('[')
                .and_then(|v| v.strip_suffix(']'))
                .unwrap_or("");
            caps = inner
                .split(',')
                .map(|c| c.trim().trim_matches('"').to_string())
                .filter(|c| !c.is_empty())
                .collect();
            break;
        }
        rest = tail.trim_start().strip_prefix(',').unwrap_or(tail).trim();
    }
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..start]);
    for b in text[start..end].bytes() {
        out.push(if b == b'\n' { '\n' } else { ' ' });
    }
    out.push_str(&text[end..]);
    (caps, out)
}

/// Every page of the reference: the file name (inside the folder) and the text, the index
/// first.
pub fn std_pages() -> Vec<(String, String)> {
    let modules = modules();
    for m in &modules {
        assert!(
            SUMMARIES.iter().any(|(n, _)| *n == m.name),
            "the standard module `{}` has no entry in doccmd::SUMMARIES",
            m.name
        );
    }
    for (name, _) in SUMMARIES {
        assert!(
            modules.iter().any(|m| m.name == *name),
            "doccmd::SUMMARIES has an entry for `{name}`, which is not a standard module"
        );
    }
    let mut pages = vec![(INDEX.to_string(), index(&modules))];
    for m in &modules {
        pages.push((format!("{}.md", m.name), module_page(m)));
    }
    pages
}

/// Text a page has between its opening and its first section: what a table of one-line entries
/// cannot say, such as a sample. (The sample runs as a golden test of the same name.)
const PAGE_NOTES: &[(&str, &str)] = &[
    (
        "json",
        r#"## A field named `type`

Many JSON messages have a `type` field, and `type` is a keyword in Colibri, so it cannot be the name of a field. `@rename("type")` gives the field another name in Colibri (`kind` here) and keeps `type` as the JSON key, for decoding and for encoding:

```colibri
import json

struct Message {
    @rename("type") kind: str
    text: str
}

fn main() {
    let m = json.decode[Message](r"""{"type": "greeting", "text": "hi"}""").expect("decodes")
    print(m.kind)
    print(json.encode(m).expect("encodes"))
}
```

```output
greeting
{"type":"greeting","text":"hi"}
```

`@skip` leaves a field out of the JSON altogether. `@skip_none` is for an optional field: while it is `none` the key is absent (without the attribute an optional field is written as `null`), and when it has a value the field is written as usual. Decoding reads an absent key as `none` either way. `@skip_none` goes with `@rename` in either order: `@skip_none @rename("type") kind: str?`. The field's type has to be optional where it is declared (an alias of `X?` counts); a field of a generic struct whose type is a type parameter, `@skip_none v: T`, is refused even if `T` is an optional type where the struct is used.

## Unknown keys

`json.decode[T]` drops a key that `T` has no field for, so that a document can carry more than a program reads. For a config file that is a trap: a misspelt `timout` is lost, and the field keeps its default. `json.decode_strict[T]` is the same call that refuses such a key, in a struct or in the named fields of an enum variant, with the place and the key it may be a typo of. `toml.decode_strict[T]` does the same for TOML.

```colibri
import json

struct Config {
    timeout: float = 1.0
    retries: int = 3
}

fn main() {
    let text = r"""{"timout": 5, "retries": 2}"""
    print(json.decode[Config](text))
    print(json.decode_strict[Config](text))
}
```

```output
ok(Config { timeout: 1.0, retries: 2 })
err(json: at `$`: unknown key `timout` for `Config` (did you mean `timeout`?))
```

## A schema for a type

`json.schema[T]()` is the JSON Schema (draft 2020-12) of the JSON that `json.encode` writes for a `T` and `json.decode[T]` reads, as a `json.Value`. A program that asks a model or a service for JSON hands it the schema, then decodes the answer into `T`. A struct is an object with `"required"` fields and `"additionalProperties": false`; a field is required unless it is optional (`T?`) or has a default; `@rename` gives the key, `@skip` leaves the field out, and `@describe("text")` is its `"description"`. A type that contains itself is written once under `"$defs"` and referred to by `"$ref"`.

```colibri
import json

struct Reply {
    @describe("what to tell the user") text: str
    @describe("0 for no, 100 for yes") @rename("confidence") score: int
    tags: List[str] = []
    followup: str?
}

fn main() {
    print(json.schema[Reply]())
    let reply = json.decode[Reply](r"""{"text": "hello", "confidence": 90}""").expect("decodes")
    print(reply.score)
}
```

```output
{"type":"object","properties":{"text":{"type":"string","description":"what to tell the user"},"confidence":{"type":"integer","description":"0 for no, 100 for yes"},"tags":{"type":"array","items":{"type":"string"}},"followup":{"anyOf":[{"type":"string"},{"type":"null"}]}},"required":["text","confidence"],"additionalProperties":false}
90
```

A type the format cannot hold (a class, `Bytes`, a `Set`, a `Map` whose keys are not `str`) is a panic, as `json.decode` of it is an error: there is no schema to give.
"#,
    ),
    (
        "term",
        r#"## A program that reads keys

`term.raw()` puts the terminal in raw mode and gives the `Raw` that holds it; `term.read_event()` waits for the next key, paste, resize or focus change. The example echoes keys and quits on `q` or Ctrl-C (in raw mode Ctrl-C is a key, so the program decides what it means):

```colibri, no-run
import term

fn quits(key: term.Key) -> bool {
    return match key.code {
        .Char('q') => true
        .Char('c') => key.ctrl
        _ => false
    }
}

fn main() {
    if !term.is_tty(.Stdin) {
        print("this program needs a terminal")
        return
    }
    let raw = term.raw().expect("raw mode")
    print("press keys; q or Ctrl-C quits")
    while true {
        match term.read_event().expect("an event") {
            .Key(key) => {
                if quits(key) {
                    break
                }
                print("{key.code} ctrl={key.ctrl} alt={key.alt} shift={key.shift}")
            }
            .Resize(cols, rows) => print("resized to {cols}x{rows}")
            _ => {}
        }
    }
    raw.restore()
}
```

`raw()` fails with `term.Error.NotATerminal` when standard input is not a terminal, and `is_tty` is how a program that can also be piped chooses between a full-screen mode and plain text. Escape sequences for output (cursor, colours, the alternate screen) are written with `io.write` as usual; this module is only the input and the mode.

## What raw mode changes

Echo, line editing and the keys that raise signals are off: a key arrives when it is pressed, and Ctrl-C, Ctrl-Z and Ctrl-\ are keys. Flow control is off too (Ctrl-S and Ctrl-Q are keys) and `\r` is not turned into `\n`. Output processing is not touched, so `\n` is still a carriage return and a line feed and `print` works as it does elsewhere.

The terminal gets its mode back when the last `Raw` is let go of (the value is dropped, or `restore()` is called), however the program ends: the end of `main`, `os.exit`, a panic and, in `colibri run`, a SIGTERM, a SIGHUP or a SIGINT that ends the process (a program that holds `os.interrupted()` channels decides what to do with those signals, and gives the mode back through the guard). What `enable_paste`, `enable_focus` and `enable_kitty_keys` switched on is switched off at the same time. A program that is killed with SIGKILL, or an embedder that ends the process without calling `colibri_std::restore_terminal`, leaves the terminal as it was (`stty sane` or `reset` fixes it).

## Waiting for an event with a timeout

`read_event` suspends only the coroutine that calls it, like `io.read_line`, and the two read the same input in order. A cancelled read takes no input with it, so a timeout is a coroutine that is cancelled when a timer wins:

```colibri, no-run
import term

fn fetch(events: Channel[term.Event]) {
    match term.read_event() {
        ok(event) => events.send(event)
        err(_) => events.close()
    }
}

fn next_event(seconds: float) -> term.Event? {
    let events = Channel[term.Event]()
    let reader = go fetch(events)
    return match task.select([events], timeout: seconds) {
        some((_, some(event))) => some(event)
        _ => {
            reader.cancel()
            none
        }
    }
}

fn main() {
    let raw = term.raw().expect("raw mode")
    let mut idle = 0
    while idle < 3 {
        match next_event(1.0) {
            some(_) => idle = 0
            none => idle += 1
        }
    }
    raw.restore()
    print("nothing happened for three seconds")
}
```

## Asking the terminal

A terminal answers some queries written to it: whether it knows a mode (`CSI ? 2026 $ p`), its background colour (`OSC 11 ; ?`), the Kitty keyboard protocol's flags (`CSI ? u`), the cursor position (`CSI 6 n`), its attributes (`CSI c`). `term.query(seq, timeout)` writes the query and gives the replies as `Reply` values. It follows the query with one for the primary device attributes, which every terminal answers and in order, so the end of the replies is known without waiting for the whole timeout, and a terminal that does not know the query gives an empty list at once.

```colibri, no-run
import term

fn main() {
    let raw = term.raw().expect("raw mode")
    // Does the terminal have synchronized output (mode 2026)?
    let replies = term.query("\u{1b}[?2026$p", 0.5).expect("a query")
    let mut known = false
    for reply in replies {
        match reply {
            .Mode(2026, state) => known = state == 1 || state == 2
            _ => {}
        }
    }
    raw.restore()
    print("synchronized output: {known}")
}
```

Keys typed while the query waits are not lost: `read_event` gives them afterwards, in order, and a `read_event` in another coroutine waits for the query to end. A reply that arrives when no query waits (a late one, or one for a query written with `io.write`) is an `Event.Reply`, and not dropped as it was before; the late replies to a query that timed out are not taken for the next query's. A `CSI 1 ; n R` is the cursor's position only while a query that asked for `6n` waits; anywhere else it is the key F3 with a modifier, as it always was.

## Running another program on the terminal

An editor or a pager wants the terminal for itself: the cooked mode it had before `raw()`, the keys, and Ctrl-C. `term.hand_over(f)` gives the terminal back for as long as `f` runs and takes it again after, with the switches as they were, and `process.Options.terminal` starts the program with this program's own streams and in the foreground (Ctrl-C reaches it and not this program, which waits). Keys that were typed before and not read yet would be the program's first input: call `term.discard_input()` before `hand_over` to drop them (it clears the terminal's queue and what the reader has taken and not delivered); `hand_over` does not do it by itself.

```colibri, no-run
import process
import term

fn main() {
    let raw = term.raw().expect("raw mode")
    // ... a full-screen program, and the user asks for an editor ...
    let mut options = process.options()
    options.terminal = true
    // The keys typed so far were not meant for the editor.
    term.discard_input()
    let done = term.hand_over(fn() => process.run_with("vi", ["notes.txt"], options))
    // The terminal is raw again; draw the screen anew.
    raw.restore()
    print("{done}")
}
```

`hand_over` is also what a program does that starts a shell or another program through other means. While it runs, no coroutine reads the input: a `read_event` waits for the end, and what was typed meanwhile is the other program's. If `f` panics, the terminal is taken again first and the panic goes on.

## Stopping and continuing

In raw mode Ctrl-Z is a key and no signal, so a program that wants the usual behaviour calls `term.suspend()` when it sees it. The terminal is given back, the program is stopped, and when the shell continues it the call returns with raw mode and the switches in place; draw the screen anew. It returns `true` for that. When the shell continues the program in the background (`bg`) it returns `false`: the terminal is the shell's, and drawing now would paint over its prompt. Wait for `Event.Resumed` (told at `fg`) before drawing; `term.is_foreground()` tells at any time whether the program owns the terminal. A stop that comes from outside (`kill -TSTP`, a shell's job control) is handled as well: while a `Raw` is held the program gives the terminal back before it stops (SIGTSTP) and takes it again when it is continued, and `read_event` tells `Event.Resumed` so that the program can redraw. (`kill -STOP` sends SIGSTOP, which no program can handle: the terminal stays raw until the program goes on.) A program that is continued in the background does not touch the terminal until it is in the foreground again, nor when it ends there. On Windows there is no job control, and `suspend` is an error.

## Keys, and what a terminal cannot tell

A terminal sends bytes, and the decoder turns them into events: printable characters (UTF-8, also when a character arrives in two reads), the control keys, `Esc` before a key as Alt, the arrows, Home, End, Insert, Delete, Page Up and Down and F1 to F20 with their Shift, Alt and Ctrl, Shift-Tab, bracketed pastes, focus changes and the Kitty keyboard protocol's `CSI u` keys. Some keys are the same byte to an ordinary terminal, and `enable_kitty_keys` is how to ask for more where the terminal has it: Tab and Ctrl-I, Enter and Ctrl-M, Esc and Ctrl-[, and Shift is not reported for a letter. A lone Esc waits 50 milliseconds for the rest of a sequence that might follow it.

Mouse reports are not decoded: nothing here asks the terminal to send them, and one that arrives is dropped.

## Resizes

On Unix a SIGWINCH handler is installed while a `Raw` is held or `read_event` waits (and only then; a handler somebody else installed is called too), and produces `Event.Resize` with the size at the time of the read. On Windows a resize is found by looking at the console's window size every 100 milliseconds while a `Raw` is held or `read_event` waits, so it is told up to that much later, and two sizes between two looks are one resize. Call `size()` at the start: `Event.Resize` only tells of changes.

## On Windows

`raw()` asks the console for virtual terminal input (`ENABLE_VIRTUAL_TERMINAL_INPUT`), so a key arrives as the same bytes as on Unix and the one decoder serves both, and for virtual terminal processing of the output so that the escape sequences a program writes work. That needs Windows 10 or later (a console that cannot do it makes `raw` fail). Ctrl-C is a key in raw mode.
"#,
    ),
];

fn page_notes(name: &str) -> &'static str {
    PAGE_NOTES
        .iter()
        .find(|(n, _)| *n == name)
        .map_or("", |(_, text)| *text)
}

fn summary(name: &str) -> &'static str {
    SUMMARIES
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, s)| *s)
        .unwrap_or("")
}

const GENERATED: &str = "<!-- Generated by `colibri doc --std guide/std`: do not edit. -->";

fn index(modules: &[Module]) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{GENERATED}\n");
    out.push_str("# Standard library reference\n\n");
    out.push_str(
        "One page for each module of the standard library. A page lists the constants, types and \
         functions of the module as they are declared, with the doc comment of each where the \
         module has one. These pages are generated from the interfaces the checker reads, so a \
         signature here is what `colibri check` holds your program to.\n\n",
    );
    out.push_str("| Module | What it is for | Written in | Needs |\n");
    out.push_str("|--------|----------------|------------|-------|\n");
    for m in modules {
        let kind = match m.origin {
            Origin::Interface(_) => "Rust",
            Origin::Source(_) => "Colibri",
        };
        let list = m
            .caps
            .iter()
            .map(|c| format!("`{c}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let caps = match m.spread {
            Spread::None => "nothing".to_string(),
            Spread::EveryFunction => list,
            Spread::SomeFunctions => format!("{list} (some functions)"),
            Spread::ThroughImports => format!("{list} ({})", through_imports(&m.name).0),
        };
        let _ = writeln!(
            out,
            "| [`{0}`]({0}.md) | {1} | {2} | {3} |",
            m.name,
            summary(&m.name),
            kind,
            caps
        );
    }
    out.push_str(
        "\n## Reading a page\n\n\
         - `import fs` makes the module's names available as `fs.read`, `fs.Error` and so on.\n\
         - `Option[T]` in a signature is the optional type, written `T?` in your own code.\n\
         - `Result[T]` is a result whose error is the language's `Error`. A module's own error \
           type is `Error` on its page, and `fs.Error` in your code.\n\
         - **Needs** is the capability a program must be granted to call a function: the checker \
           asks for it at each call of a function that says it needs one. `colibri run` grants \
           all of them; a Rust program that embeds Colibri chooses which its scripts get.\n\
         - `List`, `Map`, `Set`, `str`, `Result` and the functions that need no `import` are not \
           modules: see [built-in types and functions](../builtins.md).\n\
         - Methods of a type are listed under the type. `self` is the value the method is called on.\n\
         - `@positional` before a function means its \
           parameters have no names to call by: the arguments go in the order of the signature.\n\n\
         These pages are generated: do not edit them by hand.\n",
    );
    out
}

/// What of a module is documented: its declarations, gathered from the syntax tree.
struct Page<'a> {
    text: &'a str,
    host: bool,
}

impl Page<'_> {
    fn slice(&self, start: u32, end: u32) -> &str {
        &self.text[start as usize..end as usize]
    }

    /// Whether the item is part of the module's surface.
    fn visible(&self, item: &Item) -> bool {
        self.host || item.public
    }

    /// The text of an item from the keyword (after attributes and `pub`) up to `end`, with the
    /// indentation of the item removed from its continuation lines.
    fn head(&self, item: &Item, end: u32) -> String {
        let mut start = item.span.start;
        for attr in &item.attrs {
            start = start.max(attr.span.end);
        }
        let column = {
            let before = &self.text[..start as usize];
            let line_start = before.rfind('\n').map_or(0, |i| i + 1);
            self.text[line_start..item.span.start as usize]
                .chars()
                .take_while(|c| *c == ' ')
                .count()
        };
        let raw = self.slice(start, end.max(start)).trim();
        let raw = raw.strip_prefix("pub ").unwrap_or(raw);
        let mut out = String::new();
        for (i, line) in raw.lines().enumerate() {
            if i > 0 {
                out.push('\n');
                let strip = line.len() - line.trim_start_matches(' ').len();
                out.push_str(&line[strip.min(column)..]);
            } else {
                out.push_str(line);
            }
        }
        out.trim_end().to_string()
    }

    /// The signature of a function: everything before its body.
    fn fn_head(&self, item: &Item) -> String {
        let ItemKind::Fn(decl) = &item.kind else {
            return String::new();
        };
        let end = match &decl.body {
            Some(FnBody::Block(b)) => b.span.start,
            Some(FnBody::Expr(e)) => e.span.start,
            None => item.span.end,
        };
        let head = self.head(item, end);
        let head = head.trim_end();
        let head = head.strip_suffix("=>").unwrap_or(head).trim_end();
        // `@positional` says how a call is written (no `name:` for an argument), so it stays in
        // the signature; `@requires` and `@deprecated` are said under it.
        if item.attrs.iter().any(|a| a.name.name == "positional") {
            format!("@positional {head}")
        } else {
            head.to_string()
        }
    }
}

/// The text of an attribute of the item, `requires(fs)` -> `fs`.
fn attr_text(page: &Page, item: &Item, name: &str) -> Option<String> {
    item.attrs.iter().find(|a| a.name.name == name).map(|a| {
        let s = page.slice(a.span.start, a.span.end);
        let open = s.find('(').map_or(s.len(), |i| i + 1);
        s[open..]
            .trim_end_matches(')')
            .trim()
            .trim_matches('"')
            .to_string()
    })
}

/// A doc comment as Markdown: the common indentation of its lines is removed.
fn doc_text(doc: &Option<String>) -> String {
    let Some(doc) = doc else {
        return String::new();
    };
    let indent = doc
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    let mut out = String::new();
    for line in doc.lines() {
        out.push_str(line.get(indent..).unwrap_or("").trim_end());
        out.push('\n');
    }
    out
}

/// The part of the page for one type: its declaration, what it implements and its methods.
#[derive(Default)]
struct TypeEntry<'a> {
    implements: Vec<String>,
    methods: Vec<&'a Item>,
}

fn module_page(m: &Module) -> String {
    let (text, host) = match &m.origin {
        Origin::Interface(t) => (t.as_str(), true),
        Origin::Source(t) => (t.as_str(), false),
    };
    let (file, diags) = if host {
        parse_interface_file(FileId(0), text)
    } else {
        parse_file(FileId(0), text)
    };
    assert!(
        !diags.iter().any(Diagnostic::is_error),
        "the standard module `{}` does not parse",
        m.name
    );
    let page = Page { text, host };
    let items: Vec<&Item> = file
        .items
        .iter()
        .filter_map(|t| match t {
            TopLevel::Item(i) => Some(i),
            TopLevel::Stmt(_) => None,
        })
        .collect();

    // The impl blocks, gathered under the type they are for.
    let mut by_type: BTreeMap<String, TypeEntry> = BTreeMap::new();
    for item in &items {
        let ItemKind::Impl(decl) = &item.kind else {
            continue;
        };
        let TypeKind::Named { path, .. } = &decl.target.kind else {
            continue;
        };
        let Some(last) = path.last() else { continue };
        let entry = by_type.entry(last.name.clone()).or_default();
        match &decl.interface {
            Some(iface) => {
                let name = page.slice(iface.span.start, iface.span.end).to_string();
                if !entry.implements.contains(&name) {
                    entry.implements.push(name);
                }
            }
            None => entry
                .methods
                .extend(decl.items.iter().filter(|i| page.visible(i))),
        }
    }

    // The impls for a type the module does not declare (`impl Mul[vec2, vec2] for float`) belong
    // to no type's section, so they get one of their own.
    let declared: Vec<String> = items
        .iter()
        .filter_map(|i| match &i.kind {
            ItemKind::Struct(d) => Some(d.name.name.clone()),
            ItemKind::Enum(d) => Some(d.name.name.clone()),
            ItemKind::Interface(d) => Some(d.name.name.clone()),
            ItemKind::TypeAlias(d) => Some(d.name.name.clone()),
            _ => None,
        })
        .collect();
    let foreign: Vec<&Item> = items
        .iter()
        .copied()
        .filter(|i| match &i.kind {
            ItemKind::Impl(d) => match &d.target.kind {
                TypeKind::Named { path, .. } => {
                    path.last().is_none_or(|l| !declared.contains(&l.name))
                }
                _ => true,
            },
            _ => false,
        })
        .collect();

    let mut out = String::new();
    let _ = writeln!(out, "{GENERATED}\n");
    let _ = writeln!(out, "# `{}`\n", m.name);
    let _ = writeln!(out, "{}\n", summary(&m.name));
    let _ = writeln!(out, "```colibri\nimport {}\n```\n", m.name);
    if !m.caps.is_empty() {
        let caps: Vec<String> = m.caps.iter().map(|c| format!("`{c}`")).collect();
        let (list, noun) = (
            caps.join(" and "),
            if caps.len() > 1 {
                "capabilities"
            } else {
                "capability"
            },
        );
        let _ = match m.spread {
            Spread::EveryFunction => writeln!(
                out,
                "Every function of this module needs the {list} {noun}{}.\n",
                if m.methods_need {
                    "; some methods of its types say what they need"
                } else {
                    "; the methods of its types need none of their own"
                }
            ),
            Spread::SomeFunctions => writeln!(
                out,
                "Some functions of this module need the {list} {noun}, and each of them says so.\n"
            ),
            Spread::ThroughImports => writeln!(
                out,
                "This module is written in Colibri on top of modules that need the {list} {noun}. {}\n",
                through_imports(&m.name).1
            ),
            Spread::None => Ok(()),
        };
    }
    let _ = writeln!(out, "Back to the [standard library index]({INDEX}).\n");
    if !page_notes(&m.name).is_empty() {
        let _ = writeln!(out, "{}", page_notes(&m.name));
    }

    let section = |out: &mut String, title: &str, kinds: &dyn Fn(&Item) -> bool| {
        let chosen: Vec<&&Item> = items
            .iter()
            .filter(|i| page.visible(i) && kinds(i))
            .collect();
        if chosen.is_empty() {
            return;
        }
        let _ = writeln!(out, "## {title}\n");
        for item in chosen {
            render_item(out, &page, item, &by_type);
        }
    };
    section(&mut out, "Constants", &|i| {
        matches!(i.kind, ItemKind::Binding(_))
    });
    section(&mut out, "Types", &|i| {
        matches!(
            i.kind,
            ItemKind::Struct(_)
                | ItemKind::Enum(_)
                | ItemKind::Interface(_)
                | ItemKind::TypeAlias(_)
        )
    });
    section(&mut out, "Functions", &|i| {
        matches!(i.kind, ItemKind::Fn(_))
    });
    if !foreign.is_empty() {
        let _ = writeln!(out, "## Implementations for other types\n");
        let _ = writeln!(
            out,
            "These are written in this module for types it does not declare, so that, for example, a number can be the left side of an operator.\n"
        );
        for item in foreign {
            let ItemKind::Impl(decl) = &item.kind else {
                continue;
            };
            let mut text = decl_head(&page, item);
            text.push_str(" {\n");
            for method in &decl.items {
                if let ItemKind::Fn(_) = method.kind {
                    for line in page.fn_head(method).lines() {
                        let _ = writeln!(text, "    {line}");
                    }
                }
            }
            text.push('}');
            code(&mut out, &text);
        }
    }
    while out.ends_with("\n\n") {
        out.pop();
    }
    out
}

fn binding_name(pat: &Pat) -> String {
    match &pat.kind {
        PatKind::Ident(ident) => ident.name.clone(),
        PatKind::Bind { name, .. } => name.name.clone(),
        _ => String::new(),
    }
}

fn name_of(item: &Item) -> String {
    match &item.kind {
        ItemKind::Fn(d) => d.name.name.clone(),
        ItemKind::Struct(d) => d.name.name.clone(),
        ItemKind::Enum(d) => d.name.name.clone(),
        ItemKind::Interface(d) => d.name.name.clone(),
        ItemKind::TypeAlias(d) => d.name.name.clone(),
        ItemKind::Binding(b) => binding_name(&b.pat),
        _ => String::new(),
    }
}

fn render_item(out: &mut String, page: &Page, item: &Item, by_type: &BTreeMap<String, TypeEntry>) {
    match &item.kind {
        ItemKind::Binding(b) => {
            let head = page.head(item, item.span.end);
            let name = binding_name(&b.pat);
            let _ = writeln!(out, "### `{name}`\n");
            code(out, &head);
            notes(out, page, item);
        }
        ItemKind::Fn(decl) => {
            let _ = writeln!(out, "### `{}`\n", decl.name.name);
            code(out, &page.fn_head(item));
            notes(out, page, item);
        }
        ItemKind::TypeAlias(_) => {
            let _ = writeln!(out, "### `{}`\n", name_of(item));
            code(out, &page.head(item, item.span.end));
            notes(out, page, item);
        }
        ItemKind::Struct(decl) => {
            let _ = writeln!(out, "### `{}`\n", decl.name.name);
            code(out, &struct_head(page, item, decl));
            notes(out, page, item);
            for field in decl.fields.iter().filter(|f| page.host || f.public) {
                if let Some(doc) = &field.doc {
                    let _ = writeln!(
                        out,
                        "- `{}`: {}",
                        field.name.name,
                        doc_text(&Some(doc.clone())).trim().replace('\n', " ")
                    );
                }
            }
            if decl
                .fields
                .iter()
                .any(|f| (page.host || f.public) && f.doc.is_some())
            {
                out.push('\n');
            }
            type_members(out, page, &decl.name.name, by_type);
        }
        ItemKind::Enum(decl) => {
            let _ = writeln!(out, "### `{}`\n", decl.name.name);
            let mut text = decl_head(page, item);
            text.push_str(" {\n");
            for v in &decl.variants {
                let _ = writeln!(text, "    {}", page.slice(v.span.start, v.span.end).trim());
            }
            text.push('}');
            code(out, &text);
            notes(out, page, item);
            let documented: Vec<_> = decl.variants.iter().filter(|v| v.doc.is_some()).collect();
            for v in &documented {
                let _ = writeln!(
                    out,
                    "- `{}`: {}",
                    v.name.name,
                    doc_text(&v.doc).trim().replace('\n', " ")
                );
            }
            if !documented.is_empty() {
                out.push('\n');
            }
            type_members(out, page, &decl.name.name, by_type);
        }
        ItemKind::Interface(decl) => {
            let _ = writeln!(out, "### `{}`\n", decl.name.name);
            let mut text = decl_head(page, item);
            text.push_str(" {\n");
            for method in &decl.items {
                if let ItemKind::Fn(_) = method.kind {
                    for line in page.fn_head(method).lines() {
                        let _ = writeln!(text, "    {line}");
                    }
                }
            }
            text.push('}');
            code(out, &text);
            notes(out, page, item);
            for method in decl.items.iter().filter(|i| i.doc.is_some()) {
                let _ = writeln!(
                    out,
                    "- `{}`: {}",
                    name_of(method),
                    doc_text(&method.doc).trim().replace('\n', " ")
                );
            }
        }
        _ => {}
    }
}

/// The head of a type declaration: its keyword, name and generic parameters.
fn decl_head(page: &Page, item: &Item) -> String {
    let raw = page.head(item, item.span.end);
    let end = raw.find('{').unwrap_or(raw.len());
    raw[..end].trim_end().to_string()
}

/// The declaration of a struct or class: its head and its fields (the `pub` ones of a module
/// written in Colibri).
fn struct_head(page: &Page, item: &Item, decl: &StructDecl) -> String {
    let mut text = decl_head(page, item);
    let fields: Vec<_> = decl
        .fields
        .iter()
        .filter(|f| page.host || f.public)
        .collect();
    let hidden = decl.fields.len() - fields.len();
    if fields.is_empty() && hidden == 0 {
        text.push_str(" {}");
        return text;
    }
    text.push_str(" {\n");
    for f in fields {
        let mut line = format!(
            "    {}: {}",
            f.name.name,
            page.slice(f.ty.span.start, f.ty.span.end)
        );
        if let Some(d) = &f.default {
            let _ = write!(line, " = {}", page.slice(d.span.start, d.span.end));
        }
        text.push_str(&line);
        text.push('\n');
    }
    if hidden > 0 {
        text.push_str("    // and private fields\n");
    }
    text.push('}');
    text
}

/// What a type implements, and its methods.
fn type_members(out: &mut String, page: &Page, name: &str, by_type: &BTreeMap<String, TypeEntry>) {
    let Some(entry) = by_type.get(name) else {
        return;
    };
    if !entry.implements.is_empty() {
        let list: Vec<String> = entry.implements.iter().map(|i| format!("`{i}`")).collect();
        let _ = writeln!(out, "Implements {}.\n", list.join(", "));
    }
    for method in &entry.methods {
        let ItemKind::Fn(decl) = &method.kind else {
            continue;
        };
        let _ = writeln!(out, "#### `{name}.{}`\n", decl.name.name);
        code(out, &page.fn_head(method));
        notes(out, page, method);
    }
}

/// The doc comment of an item, then its deprecation and capability notes.
fn notes(out: &mut String, page: &Page, item: &Item) {
    let doc = doc_text(&item.doc);
    if !doc.is_empty() {
        out.push_str(&doc);
        out.push('\n');
    }
    if item.attrs.iter().any(|a| a.name.name == "positional") {
        out.push_str(
            "Takes its arguments by position only: its parameters have no names to call by.\n\n",
        );
    }
    if let Some(message) = attr_text(page, item, "deprecated") {
        let _ = writeln!(out, "**Deprecated:** {message}\n");
    }
    // The capability is asked for at each call, so each function that needs one says which.
    if let Some(cap) = attr_text(page, item, "requires") {
        let _ = writeln!(out, "Needs the `{cap}` capability.\n");
    }
}

fn code(out: &mut String, text: &str) {
    let _ = writeln!(out, "```text\n{text}\n```\n");
}

/// Whether a file's text starts with the marker of a generated page.
fn is_generated(text: &str) -> bool {
    text.replace("\r\n", "\n").starts_with(GENERATED)
}

/// `colibri doc --std DIR`: writes the pages into `dir`, creating it. With `check`, writes
/// nothing and fails when a page differs, is missing or is not one the generator makes.
///
/// It only ever overwrites or deletes a file that starts with the marker of a generated page.
/// When a file it would overwrite or delete (a `.md` that is not a page) has no marker, it
/// touches nothing and fails: `--std guide` instead of `--std guide/std` must not eat a README.
pub fn run(dir: &Path, check: bool) -> ExitCode {
    let pages = std_pages();
    if check {
        let mut stale = Vec::new();
        for (name, text) in &pages {
            if read_page(&dir.join(name)).as_deref() != Some(text.as_str()) {
                stale.push(name.clone());
            }
        }
        for extra in extra_files(dir, &pages) {
            stale.push(format!("{extra} (not a page of the reference)"));
        }
        if stale.is_empty() {
            return ExitCode::SUCCESS;
        }
        eprintln!(
            "the reference in `{}` is out of date: {}\nrun `colibri doc --std {}`",
            dir.display(),
            stale.join(", "),
            dir.display()
        );
        return ExitCode::from(1);
    }
    // Everything it would overwrite or delete must be one of its own pages.
    let mut touched: Vec<String> = pages.iter().map(|(n, _)| n.clone()).collect();
    touched.extend(extra_files(dir, &pages));
    let foreign: Vec<&String> = touched
        .iter()
        .filter(|n| fs::read_to_string(dir.join(n)).is_ok_and(|text| !is_generated(&text)))
        .collect();
    if !foreign.is_empty() {
        eprintln!(
            "error: `{}` holds files that `colibri doc --std` did not generate: {}\nnothing was written or deleted; use an empty folder, or one that only holds the generated pages",
            dir.display(),
            foreign
                .iter()
                .map(|n| n.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        return ExitCode::from(1);
    }
    if let Err(e) = fs::create_dir_all(dir) {
        eprintln!("error: cannot create `{}`: {e}", dir.display());
        return ExitCode::from(1);
    }
    for (name, text) in &pages {
        let path = dir.join(name);
        if read_page(&path).as_deref() == Some(text.as_str()) {
            continue;
        }
        if let Err(e) = write_atomic(&path, text) {
            eprintln!("error: cannot write `{}`: {e}", path.display());
            return ExitCode::from(1);
        }
    }
    // A page of a module that no longer exists is removed.
    for extra in extra_files(dir, &pages) {
        let path = dir.join(extra);
        if let Err(e) = fs::remove_file(&path) {
            eprintln!("error: cannot remove `{}`: {e}", path.display());
            return ExitCode::from(1);
        }
    }
    ExitCode::SUCCESS
}

/// Writes `text` to `path` via a unique temporary file in the same directory and `rename`.
fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("page");
    let pid = std::process::id();
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{file_name}.{pid}.{seq}.tmp"));
    let res = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.flush()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// A page on disk, with the line ends of a checkout on Windows turned back into `\n`.
fn read_page(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|t| t.replace("\r\n", "\n"))
}

/// The `.md` files of `dir` that are not among `pages` (dotfiles such as `.DS_Store` and other
/// kinds of file are not the reference's business).
pub fn extra_files(dir: &Path, pages: &[(String, String)]) -> Vec<String> {
    let mut extra = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".md")
                && !name.starts_with('.')
                && !pages.iter().any(|(n, _)| *n == name)
            {
                extra.push(name);
            }
        }
    }
    extra.sort();
    extra
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_for_every_module_and_an_index() {
        let pages = std_pages();
        assert_eq!(pages.len(), 1 + colibri_std::MODULES.len() + 2);
        assert_eq!(pages[0].0, INDEX);
    }

    #[test]
    fn only_pub_items_of_a_source_module_are_shown() {
        let pages = std_pages();
        let httpd = &pages.iter().find(|(n, _)| n == "httpd.md").unwrap().1;
        assert!(httpd.contains("### `fail`"));
        assert!(
            !httpd.contains("HeadParser"),
            "a private type is not documented"
        );
        assert!(
            !httpd.contains("`Headers.lines`"),
            "a private method is not documented"
        );
    }

    #[test]
    fn impls_for_other_types_are_on_the_page() {
        let pages = std_pages();
        let vec = &pages.iter().find(|(n, _)| n == "vec.md").unwrap().1;
        assert!(vec.contains("impl Mul[vec2, vec2] for float"), "{vec}");
        assert!(vec.contains("impl Mul[ivec2, ivec2] for i32"));
    }

    #[test]
    fn what_needs_a_capability_is_said_per_function() {
        let pages = std_pages();
        let page = |n: &str| &pages.iter().find(|(p, _)| p == n).unwrap().1;
        // `datetime.now` needs `clock`, `datetime.parse` does not.
        assert!(page("datetime.md").contains("Some functions of this module need"));
        assert!(page("time.md").contains("Some functions of this module need"));
        assert!(page("math.md").find("Needs the").is_none());
        assert!(
            page("httpd.md").contains("may be")
                || page("httpd.md").contains("depends on what it does")
        );
    }

    /// A module page made from an interface text, for the tests of how items are shown.
    fn page_of(text: &str) -> String {
        let m = Module {
            name: "demo".to_string(),
            caps: Vec::new(),
            origin: Origin::Interface(text.to_string()),
            spread: Spread::None,
            methods_need: false,
        };
        module_page(&m)
    }

    #[test]
    fn a_positional_function_says_so_in_its_signature_and_under_it() {
        let page = page_of(
            "@positional fn spawn(a: f32, b: f32) -> int\n@requires(fs) @positional fn read_save(a: str) -> str\nfn named(x: int) -> int\n",
        );
        assert!(
            page.contains("@positional fn spawn(a: f32, b: f32) -> int"),
            "{page}"
        );
        assert!(
            page.contains("@positional fn read_save(a: str) -> str"),
            "{page}"
        );
        assert!(!page.contains("@positional fn named"), "{page}");
        // Said once for each of the two, and not for the one with names.
        assert_eq!(
            page.matches("Takes its arguments by position only").count(),
            2
        );
    }

    #[test]
    fn every_item_of_a_rust_module_has_a_doc_and_the_checker_never_sees_one() {
        for name in colibri_std::MODULES {
            let text = colibri_std::interface(name).unwrap().canonical_text();
            assert!(
                !text.contains("///"),
                "`{name}`: the interface carries docs"
            );
            let documented = with_docs(name, &split_header(&text).1);
            assert!(documented.contains("///"), "`{name}` has no docs");
            for (key, doc) in colibri_std::docs(name) {
                assert!(
                    doc.trim_end().ends_with(['.', ')']) && doc.len() > 8,
                    "`{name}.{key}`: a doc is a sentence that ends with a full stop: {doc:?}"
                );
            }
        }
    }

    #[test]
    #[should_panic(expected = "no doc for [\"b\"]")]
    fn an_item_without_a_doc_is_refused() {
        // The check is the same for a new function of a real module, which fails the build
        // until it is documented.
        let _ = with_docs_of("demo", &[("a", "Doc.")], "fn a()\nfn b()\n");
    }

    #[test]
    fn pub_and_attributed_bindings_keep_their_names_in_docs_and_pages() {
        let src = "pub const PUB_LIMIT: int = 10\n@deprecated(\"use NEW\") const OLD_LIMIT: int = 5\n@deprecated(\"old\") pub const BOTH: int = 1\n";
        let documented = with_docs_of(
            "demo",
            &[
                ("PUB_LIMIT", "Public limit."),
                ("OLD_LIMIT", "Old limit."),
                ("BOTH", "Both."),
            ],
            src,
        );
        assert!(
            documented.contains("/// Public limit.\npub const PUB_LIMIT: int = 10"),
            "{documented}"
        );
        assert!(
            documented
                .contains("/// Old limit.\n@deprecated(\"use NEW\") const OLD_LIMIT: int = 5"),
            "{documented}"
        );
        assert!(
            documented.contains("/// Both.\n@deprecated(\"old\") pub const BOTH: int = 1"),
            "{documented}"
        );

        let page = page_of(&documented);
        assert!(page.contains("### `PUB_LIMIT`"), "{page}");
        assert!(page.contains("### `OLD_LIMIT`"), "{page}");
        assert!(page.contains("### `BOTH`"), "{page}");

        let source_page = module_page(&Module {
            name: "demo_src".to_string(),
            caps: Vec::new(),
            origin: Origin::Source(
                "/// Public limit.\npub const PUB_LIMIT: int = 10\n/// Both.\n@deprecated(\"old\") pub const BOTH: int = 1\n".to_string(),
            ),
            spread: Spread::None,
            methods_need: false,
        });
        assert!(source_page.contains("### `PUB_LIMIT`"), "{source_page}");
        assert!(source_page.contains("### `BOTH`"), "{source_page}");
        assert!(!source_page.contains("### `const`"), "{source_page}");
    }

    #[test]
    fn multiline_interface_header_is_split_and_parsed() {
        let src = "@interface(\n    format = 1,\n    module = \"fs\",\n    hash = \"abc\",\n    caps = [\n        \"fs\",\n        \"os\",\n    ],\n)\nfn read(path: str) -> str\n";
        let (caps, stripped) = split_header(src);
        assert_eq!(caps, vec!["fs", "os"]);
        assert_eq!(stripped.len(), src.len());
        assert_eq!(stripped.lines().count(), src.lines().count());
        assert!(!stripped.contains("@interface"));
        let (file, diags) = parse_interface_file(FileId(0), &stripped);
        assert!(!diags.iter().any(Diagnostic::is_error), "{diags:?}");
        assert_eq!(file.items.len(), 1);
    }
}
