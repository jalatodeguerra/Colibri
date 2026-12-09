//! Drives the server in-process through `lsp-server`'s in-memory connection.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::Duration;

use colibri_lsp::{Config, serve};
use lsp_server::{Connection, Message, Notification, Request, RequestId};
use serde_json::{Value, json};

struct Client {
    conn: Connection,
    next_id: i32,
    /// The result of `initialize`.
    init: Value,
    /// The latest diagnostics published for each URI.
    diagnostics: HashMap<String, Vec<Value>>,
    /// How many `publishDiagnostics` notifications arrived for each URI.
    publishes: HashMap<String, usize>,
    /// `window/logMessage` texts.
    logs: Vec<String>,
    /// `window/showMessage` texts.
    shown: Vec<String>,
    server: Option<JoinHandle<()>>,
}

impl Client {
    fn start(root: Option<&Path>, options: Value) -> Client {
        Client::start_with(root, options, Config::default())
    }

    /// A client whose server waits `debounce` after a change before it analyses (a very long one
    /// means: only a request analyses).
    fn start_debounced(root: Option<&Path>, debounce: Duration) -> Client {
        let config = Config {
            debounce,
            ..Config::default()
        };
        Client::start_with(root, Value::Null, config)
    }

    fn start_with(root: Option<&Path>, options: Value, config: Config) -> Client {
        let roots: Vec<&Path> = root.into_iter().collect();
        Client::start_with_roots(root, &roots, options, config)
    }

    fn start_folders(roots: &[&Path], options: Value) -> Client {
        Client::start_with_roots(None, roots, options, Config::default())
    }

    fn start_with_roots(
        root_uri: Option<&Path>,
        workspace_folders: &[&Path],
        options: Value,
        config: Config,
    ) -> Client {
        let (server_side, conn) = Connection::memory();
        let server = std::thread::spawn(move || {
            serve(server_side, config).expect("the server runs");
        });
        let mut client = Client {
            conn,
            next_id: 1,
            init: Value::Null,
            diagnostics: HashMap::new(),
            publishes: HashMap::new(),
            logs: Vec::new(),
            shown: Vec::new(),
            server: Some(server),
        };
        let root_uri = root_uri.map(uri);
        let folders: Vec<Value> = workspace_folders
            .iter()
            .enumerate()
            .map(|(i, p)| json!({"uri": uri(p), "name": format!("ws{i}")}))
            .collect();
        let mut init_params = json!({
            "processId": null,
            "rootUri": root_uri,
            "capabilities": {},
            "initializationOptions": options,
        });
        if !folders.is_empty() {
            init_params["workspaceFolders"] = Value::Array(folders);
        }
        let init = client.request("initialize", init_params);
        assert_eq!(init["serverInfo"]["name"], "colibri");
        assert_eq!(init["capabilities"]["hoverProvider"], true);
        assert_eq!(init["capabilities"]["definitionProvider"], true);
        assert_eq!(init["capabilities"]["workspaceSymbolProvider"], true);
        assert_eq!(init["capabilities"]["codeActionProvider"], true);
        assert!(init["capabilities"]["signatureHelpProvider"].is_object());
        client.init = init;
        client.notify("initialized", json!({}));
        client
    }

    fn send(&self, message: impl Into<Message>) {
        self.conn.sender.send(message.into()).expect("server is up");
    }

    fn notify(&self, method: &str, params: Value) {
        self.send(Notification::new(method.to_string(), params));
    }

    fn absorb(&mut self, note: Notification) {
        match note.method.as_str() {
            "textDocument/publishDiagnostics" => {
                let uri = note.params["uri"].as_str().unwrap().to_string();
                let list = note.params["diagnostics"].as_array().unwrap().clone();
                *self.publishes.entry(uri.clone()).or_default() += 1;
                self.diagnostics.insert(uri, list);
            }
            "window/showMessage" => self
                .shown
                .push(note.params["message"].as_str().unwrap().into()),
            "window/logMessage" => self
                .logs
                .push(note.params["message"].as_str().unwrap().into()),
            _ => {}
        }
    }

    /// Sends a request and waits for its response, taking notes of what arrives first.
    fn request_raw(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let id = RequestId::from(self.next_id);
        self.next_id += 1;
        self.send(Request::new(id.clone(), method.to_string(), params));
        loop {
            match self.conn.receiver.recv().expect("the server answers") {
                Message::Response(r) if r.id == id => {
                    return match r.error {
                        Some(e) => Err(json!({"code": e.code, "message": e.message})),
                        None => Ok(r.result.unwrap_or(Value::Null)),
                    };
                }
                Message::Notification(n) => self.absorb(n),
                other => panic!("unexpected message {other:?}"),
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.request_raw(method, params)
            .expect("the request succeeds")
    }

    /// Waits until everything sent so far was handled (a request is answered after the
    /// notifications before it).
    fn sync(&mut self) {
        let _ = self.request_raw("colibri/ping", Value::Null);
    }

    fn open(&mut self, path: &Path, text: &str) {
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {"uri": uri(path), "languageId": "colibri", "version": 1, "text": text}}),
        );
        self.sync();
    }

    fn change(&mut self, path: &Path, text: &str) {
        self.change_without_sync(path, text);
        self.sync();
    }

    fn change_without_sync(&self, path: &Path, text: &str) {
        self.notify(
            "textDocument/didChange",
            json!({"textDocument": {"uri": uri(path), "version": 2}, "contentChanges": [{"text": text}]}),
        );
    }

    fn publish_count(&self, path: &Path) -> usize {
        self.publishes.get(&uri(path)).copied().unwrap_or(0)
    }

    fn diags(&self, path: &Path) -> Vec<Value> {
        self.diagnostics
            .get(&uri(path))
            .cloned()
            .unwrap_or_default()
    }

    /// `(files read, programs checked)` by the server so far.
    fn counters(&mut self) -> (u64, u64) {
        let c = self.request("colibri/counters", Value::Null);
        (
            c["filesRead"].as_u64().expect("a count"),
            c["analyses"].as_u64().expect("a count"),
        )
    }

    fn hover(&mut self, path: &Path, line: u32, character: u32) -> Value {
        self.request(
            "textDocument/hover",
            json!({"textDocument": {"uri": uri(path)}, "position": {"line": line, "character": character}}),
        )
    }

    fn definition(&mut self, path: &Path, line: u32, character: u32) -> Value {
        self.request(
            "textDocument/definition",
            json!({"textDocument": {"uri": uri(path)}, "position": {"line": line, "character": character}}),
        )
    }

    /// The completion items at the end of the first `needle` in `text`.
    fn complete_after(&mut self, path: &Path, text: &str, needle: &str) -> Vec<Value> {
        let (line, col) = pos_after(text, needle);
        let result = self.request(
            "textDocument/completion",
            json!({"textDocument": {"uri": uri(path)}, "position": {"line": line, "character": col}}),
        );
        result.as_array().expect("an array of items").clone()
    }

    fn references(&mut self, path: &Path, pos: (u32, u32), declaration: bool) -> Vec<Value> {
        let result = self.request(
            "textDocument/references",
            json!({"textDocument": {"uri": uri(path)}, "position": {"line": pos.0, "character": pos.1},
                   "context": {"includeDeclaration": declaration}}),
        );
        result.as_array().cloned().unwrap_or_default()
    }

    fn prepare_rename(&mut self, path: &Path, pos: (u32, u32)) -> Result<Value, Value> {
        self.request_raw(
            "textDocument/prepareRename",
            json!({"textDocument": {"uri": uri(path)}, "position": {"line": pos.0, "character": pos.1}}),
        )
    }

    fn rename(&mut self, path: &Path, pos: (u32, u32), new_name: &str) -> Result<Value, Value> {
        self.request_raw(
            "textDocument/rename",
            json!({"textDocument": {"uri": uri(path)}, "position": {"line": pos.0, "character": pos.1},
                   "newName": new_name}),
        )
    }

    fn document_symbols(&mut self, path: &Path) -> Value {
        self.request(
            "textDocument/documentSymbol",
            json!({"textDocument": {"uri": uri(path)}}),
        )
    }

    fn signature_help(&mut self, path: &Path, pos: (u32, u32)) -> Value {
        self.request(
            "textDocument/signatureHelp",
            json!({"textDocument": {"uri": uri(path)}, "position": {"line": pos.0, "character": pos.1}}),
        )
    }

    fn workspace_symbols(&mut self, query: &str) -> Vec<Value> {
        self.request("workspace/symbol", json!({"query": query}))
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn code_actions(&mut self, path: &Path, start: (u32, u32), end: (u32, u32)) -> Vec<Value> {
        self.request(
            "textDocument/codeAction",
            json!({
                "textDocument": {"uri": uri(path)},
                "range": {
                    "start": {"line": start.0, "character": start.1},
                    "end": {"line": end.0, "character": end.1},
                },
                "context": {"diagnostics": []}
            }),
        )
        .as_array()
        .cloned()
        .unwrap_or_default()
    }

    /// `code_actions` with `context.only` set to `only`.
    fn code_actions_only(
        &mut self,
        path: &Path,
        start: (u32, u32),
        end: (u32, u32),
        only: &[&str],
    ) -> Vec<Value> {
        self.request(
            "textDocument/codeAction",
            json!({
                "textDocument": {"uri": uri(path)},
                "range": {
                    "start": {"line": start.0, "character": start.1},
                    "end": {"line": end.0, "character": end.1},
                },
                "context": {"diagnostics": [], "only": only}
            }),
        )
        .as_array()
        .cloned()
        .unwrap_or_default()
    }

    fn shutdown(mut self) {
        assert_eq!(self.request("shutdown", Value::Null), Value::Null);
        self.notify("exit", Value::Null);
        self.server
            .take()
            .unwrap()
            .join()
            .expect("the server exits cleanly");
    }
}

/// The `file:` URI of a path, written the way editors write them (VS Code: `file:///c%3A/dir`):
/// `/` separators, a leading `/` before a Windows drive, everything but letters, digits and
/// `-._~/` percent-encoded. A native path pasted after `file://` (`file://C:\dir`) is not a
/// URI. This is a separate implementation from the server's own, so a mistake in one of them
/// shows as a difference.
fn uri(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let mut out = String::from("file://");
    if !text.starts_with('/') {
        out.push('/');
    }
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `path` for a TOML basic string or a Colibri string: `/` separators, which Windows reads as
/// it reads `\\` (which would start an escape). Never paste `path.display()` into source text.
fn slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// The path a `file:` URI of this server names (the reverse of [`uri`]).
fn uri_path(uri: &str) -> PathBuf {
    let rest = uri.strip_prefix("file://").expect("a file: URI");
    let mut bytes = Vec::new();
    let raw = rest.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' {
            bytes.push(u8::from_str_radix(&rest[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            bytes.push(raw[i]);
            i += 1;
        }
    }
    let text = String::from_utf8(bytes).unwrap();
    // `/C:/dir` is the Windows path `C:/dir`.
    let b = text.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        PathBuf::from(&text[1..])
    } else {
        PathBuf::from(text)
    }
}

/// Makes `link` a link to `target`: a symbolic link on Unix; on Windows a symbolic link too
/// (which needs Developer Mode or an elevated shell, as the CI machines have), and for a
/// folder a junction (no privilege needed) when that is refused. A test that needs a link fails if it cannot be
/// made, it is never skipped.
fn make_link(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        use std::os::windows::{fs::symlink_dir, fs::symlink_file, process::CommandExt};
        // Native separators throughout: the target of a link is stored as written, and a `/`
        // in it (from `join("a/b")`) would not resolve.
        let native = |p: &Path| p.components().collect::<PathBuf>();
        let target = native(target);
        let link = native(link);
        let (target, link) = (target.as_path(), link.as_path());
        if target.is_dir() {
            // A symbolic link for a folder when the account may make one, else a junction
            // (which needs no privilege). The command line is passed as written, with
            // native `\` paths in quotes: `cmd` has its own rules for quotes, so the usual
            // escaping of an argument would break it.
            if symlink_dir(target, link).is_err() {
                let command = format!("mklink /J \"{}\" \"{}\"", link.display(), target.display());
                let made = std::process::Command::new("cmd")
                    .arg("/C")
                    .raw_arg(format!("\"{command}\""))
                    .output()
                    .unwrap();
                assert!(
                    made.status.success(),
                    "{command} failed: {}{}",
                    String::from_utf8_lossy(&made.stdout),
                    String::from_utf8_lossy(&made.stderr)
                );
            }
        } else {
            symlink_file(target, link)
                .expect("a symbolic link needs Developer Mode or an elevated shell");
        }
    }
}

/// A fresh folder for a test.
fn temp_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("lsp-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, text).unwrap();
    path
}

/// `(line, UTF-16 column)` of the first `needle` in `text`.
fn pos_of(text: &str, needle: &str) -> (u32, u32) {
    let at = text.find(needle).expect("the text has it");
    let line = text[..at].matches('\n').count() as u32;
    let start = text[..at].rfind('\n').map_or(0, |i| i + 1);
    let col: usize = text[start..at].chars().map(char::len_utf16).sum();
    (line, col as u32)
}

/// `(line, UTF-16 column)` of the end of the first `needle` in `text`.
fn pos_after(text: &str, needle: &str) -> (u32, u32) {
    let (line, col) = pos_of(text, needle);
    let units: usize = needle.chars().map(char::len_utf16).sum();
    (line, col + units as u32)
}

/// The byte offset of an LSP position in `text`.
fn offset_of(text: &str, pos: &Value) -> usize {
    let line = pos["line"].as_u64().unwrap() as usize;
    let col = pos["character"].as_u64().unwrap() as usize;
    let start: usize = text.split_inclusive('\n').take(line).map(str::len).sum();
    let mut units = 0;
    for (i, c) in text[start..].char_indices() {
        if units >= col {
            return start + i;
        }
        units += c.len_utf16();
    }
    text.len()
}

/// The text with the edits of a `WorkspaceEdit` for `path` applied.
fn apply_edits(edit: &Value, path: &Path, text: &str) -> String {
    let mut edits: Vec<&Value> = edit["changes"][uri(path)]
        .as_array()
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    let mut out = text.to_string();
    edits.sort_by_key(|e| std::cmp::Reverse(offset_of(text, &e["range"]["start"])));
    for e in edits {
        let (s, t) = (
            offset_of(text, &e["range"]["start"]),
            offset_of(text, &e["range"]["end"]),
        );
        out.replace_range(s..t, e["newText"].as_str().unwrap());
    }
    out
}

fn labels(items: &[Value]) -> Vec<&str> {
    items.iter().map(|i| i["label"].as_str().unwrap()).collect()
}

/// The item with this label, panicking with the labels there are.
fn item<'a>(items: &'a [Value], label: &str) -> &'a Value {
    items
        .iter()
        .find(|i| i["label"] == label)
        .unwrap_or_else(|| panic!("no `{label}` among {:?}", labels(items)))
}

fn range_of(d: &Value) -> ((u64, u64), (u64, u64)) {
    let r = &d["range"];
    (
        (
            r["start"]["line"].as_u64().unwrap(),
            r["start"]["character"].as_u64().unwrap(),
        ),
        (
            r["end"]["line"].as_u64().unwrap(),
            r["end"]["character"].as_u64().unwrap(),
        ),
    )
}

const BROKEN: &str = "fn f(a: str, b: int) {}\n\nfn main() {\n    f(\"é😀 ü\", \"x\")\n}\n";
const FIXED: &str = "fn f(a: str, b: int) {}\n\nfn main() {\n    f(\"é😀 ü\", 1)\n}\n";

#[test]
fn diagnostics_have_utf16_ranges_and_clear_when_fixed() {
    let dir = temp_dir("diag");
    let file = dir.join("a.colibri");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, BROKEN);
    let diags = c.diags(&file);
    assert_eq!(diags.len(), 1, "{diags:?}");
    let d = &diags[0];
    assert_eq!(d["severity"], 1);
    assert_eq!(d["source"], "colibri");
    assert!(
        d["message"]
            .as_str()
            .unwrap()
            .contains("expected `int`, found `str`")
    );
    // The literal `"x"` follows non-ASCII characters on its line: é (1 unit), the emoji (2)
    // and ü (1).
    let (line, col) = pos_of(BROKEN, "\"x\"");
    assert_eq!(
        range_of(d),
        ((line as u64, col as u64), (line as u64, col as u64 + 3))
    );
    assert_eq!(
        col, 15,
        "the line has 3 non-ASCII characters of 4 units, 7 bytes more"
    );

    c.change(&file, FIXED);
    assert!(
        c.diagnostics.contains_key(&uri(&file)),
        "an empty list was published"
    );
    assert!(c.diags(&file).is_empty());
    c.shutdown();
}

#[test]
fn syntax_errors_warnings_and_hints() {
    let dir = temp_dir("kinds");
    let file = dir.join("a.colibri");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, "fn main() {\n    let x = \n}\n");
    let diags = c.diags(&file);
    assert!(!diags.is_empty());
    assert_eq!(diags[0]["severity"], 1);

    // A shadowing warning has a label (related information) and a hint.
    let text = "fn main() {\n    let a = 1\n    print(a)\n    let a = 2\n    print(a)\n}\n";
    c.change(&file, text);
    let diags = c.diags(&file);
    assert_eq!(diags.len(), 1, "{diags:?}");
    let d = &diags[0];
    assert_eq!(d["severity"], 2);
    assert!(d["message"].as_str().unwrap().contains("\nhint: "), "{d}");
    let related = d["relatedInformation"].as_array().unwrap();
    assert_eq!(related[0]["message"], "the earlier binding");
    assert_eq!(related[0]["location"]["uri"], uri(&file));
    assert_eq!(related[0]["location"]["range"]["start"]["line"], 1);
    c.shutdown();
}

#[test]
fn an_error_in_another_file_of_the_package_is_published_there() {
    let dir = temp_dir("multi");
    let main = write(
        &dir,
        "main.colibri",
        "import lib\n\nfn main() {\n    print(\"{lib.f()}\")\n}\n",
    );
    let lib_text = "pub fn f() -> int {\n    return \"text\"\n}\n";
    let lib = write(&dir, "lib.colibri", lib_text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, &std::fs::read_to_string(&main).unwrap());
    assert!(c.diags(&main).is_empty());
    let lib_diags = c.diags(&lib);
    assert_eq!(lib_diags.len(), 1, "{lib_diags:?}");
    assert_eq!(range_of(&lib_diags[0]).0.0, 1);

    // Unsaved edits of a second document override the file on disk.
    c.open(&lib, "pub fn f() -> int {\n    return 1\n}\n");
    assert!(c.diags(&lib).is_empty());
    assert!(c.diags(&main).is_empty());

    // Breaking `lib` in its buffer shows up in the package, not just the document.
    c.change(&lib, "pub fn f() -> int {\n    return true\n}\n");
    assert_eq!(c.diags(&lib).len(), 1);

    // Opening the folder's `main` and changing only the buffer of main also reaches lib.
    c.change(
        &main,
        "import lib\n\nfn main() {\n    print(\"{lib.f()}\")\n    print(nope)\n}\n",
    );
    assert_eq!(c.diags(&main).len(), 1);
    assert_eq!(c.diags(&lib).len(), 1);
    c.shutdown();
}

#[test]
fn a_package_with_a_manifest_is_checked_from_a_module() {
    let dir = temp_dir("manifest");
    write(&dir, "colibri.toml", "[package]\nname = \"demo\"\n");
    write(
        &dir,
        "main.colibri",
        "import util\n\nfn main() {\n    print(\"{util.g()}\")\n}\n",
    );
    let util = write(
        &dir,
        "util.colibri",
        "pub fn g() -> int {\n    return \"no\"\n}\n",
    );
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&util, &std::fs::read_to_string(&util).unwrap());
    assert_eq!(c.diags(&util).len(), 1);
    c.shutdown();
}

#[test]
fn a_library_package_is_read_from_its_lib_colibri() {
    let dir = temp_dir("library");
    write(&dir, "colibri.toml", "[package]\nname = \"demo\"\n");
    write(
        &dir,
        "lib.colibri",
        "import sub.util\n\npub fn f() -> int => util.g()\n",
    );
    // Its import names a module by its path from the package root: only the package reading,
    // started at `lib.colibri`, resolves it (read as a script of `sub/` it would not).
    let util = write(
        &dir,
        "sub/util.colibri",
        "import sub.deep\n\npub fn g() -> int => deep.h()\n",
    );
    write(&dir, "sub/deep.colibri", "pub fn h() -> int => 1\n");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&util, &std::fs::read_to_string(&util).unwrap());
    assert!(c.diags(&util).is_empty(), "{:?}", c.diags(&util));
    c.shutdown();
}

#[test]
fn closing_a_document_clears_its_diagnostics() {
    let dir = temp_dir("close");
    let file = dir.join("a.colibri");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, BROKEN);
    assert_eq!(c.diags(&file).len(), 1);
    c.notify(
        "textDocument/didClose",
        json!({"textDocument": {"uri": uri(&file)}}),
    );
    c.sync();
    assert!(c.diags(&file).is_empty());
    c.shutdown();
}

#[test]
fn formatting_returns_one_edit_and_leaves_broken_files_alone() {
    let dir = temp_dir("fmt");
    let file = dir.join("a.colibri");
    let mut c = Client::start(Some(&dir), Value::Null);
    let messy = "fn main(){\nlet x=1+2\nprint(x)\n}\n";
    c.open(&file, messy);
    let edits = c.request(
        "textDocument/formatting",
        json!({"textDocument": {"uri": uri(&file)}, "options": {"tabSize": 4, "insertSpaces": true}}),
    );
    let edits = edits.as_array().unwrap();
    assert_eq!(edits.len(), 1);
    let expected = colibri_syntax::format_source("a", messy).unwrap();
    assert_eq!(edits[0]["newText"], expected);
    assert_eq!(
        edits[0]["range"]["start"],
        json!({"line": 0, "character": 0})
    );
    assert_eq!(edits[0]["range"]["end"], json!({"line": 4, "character": 0}));

    // Already formatted: no edits.
    c.change(&file, &expected);
    let edits = c.request(
        "textDocument/formatting",
        json!({"textDocument": {"uri": uri(&file)}, "options": {"tabSize": 4, "insertSpaces": true}}),
    );
    assert_eq!(edits, json!([]));

    // A syntax error: nothing to do.
    c.change(&file, "fn main( {\n");
    let edits = c.request(
        "textDocument/formatting",
        json!({"textDocument": {"uri": uri(&file)}, "options": {"tabSize": 4, "insertSpaces": true}}),
    );
    assert_eq!(edits, Value::Null);
    c.shutdown();
}

const PROGRAM: &str = "\
struct Point { x: float, y: float }

fn length(p: Point) -> float {
    return p.x * p.x + p.y * p.y
}

impl Point {
    fn scaled(self, k: float) -> Point => Point { x: self.x * k, y: self.y * k }
}

fn main() {
    let origin = Point { x: 0.0, y: 1.5 }
    let n = length(origin)
    let big = origin.scaled(2.0)
    print(\"é {n} {big.y}\")
}
";

fn hover_text(h: &Value) -> String {
    h["contents"]["value"].as_str().unwrap().to_string()
}

#[test]
fn hover_shows_mutable_bindings_as_let_mut() {
    let dir = temp_dir("hover_mut");
    let file = dir.join("a.colibri");
    let text = "let mut total = 0\nlet fixed = 1\n\nfn main() {\n    let mut n = 1\n    n += 1\n    print(n)\n    print(total)\n    print(fixed)\n}\n";
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, text);
    assert!(c.diags(&file).is_empty(), "{:?}", c.diags(&file));
    // A mutable local and a mutable global read the same; globals always show their keyword.
    let (l, col) = pos_of(text, "n)\n    print(total");
    assert_eq!(
        hover_text(&c.hover(&file, l, col)),
        "```colibri\nlet mut n: int\n```"
    );
    let (l, col) = pos_of(text, "total)");
    assert_eq!(
        hover_text(&c.hover(&file, l, col)),
        "```colibri\nlet mut total: int\n```"
    );
    let (l, col) = pos_of(text, "fixed)");
    assert_eq!(
        hover_text(&c.hover(&file, l, col)),
        "```colibri\nlet fixed: int\n```"
    );
}

#[test]
fn hover_shows_a_mut_parameter_as_mut_not_let_mut() {
    let dir = temp_dir("hover_mut_param");
    let file = dir.join("a.colibri");
    let text = "fn bump(mut n: int) -> int {\n    n += 1\n    return n\n}\n\nfn main() {\n    print(bump(1))\n}\n";
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, text);
    assert!(c.diags(&file).is_empty(), "{:?}", c.diags(&file));
    let (l, col) = pos_of(text, "n\n}\n");
    assert_eq!(
        hover_text(&c.hover(&file, l, col)),
        "```colibri\nmut n: int\n```"
    );
}

#[test]
fn hover_shows_types_signatures_and_fields() {
    let dir = temp_dir("hover");
    let file = dir.join("a.colibri");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, PROGRAM);
    assert!(c.diags(&file).is_empty(), "{:?}", c.diags(&file));

    // A local at its use and its declaration.
    let (l, col) = pos_of(PROGRAM, "origin)\n    let big");
    let h = c.hover(&file, l, col + 1);
    assert_eq!(hover_text(&h), "```colibri\norigin: Point\n```");
    assert_eq!(h["range"]["start"], json!({"line": l, "character": col}));
    let (l, col) = pos_of(PROGRAM, "n = length");
    assert_eq!(
        hover_text(&c.hover(&file, l, col)),
        "```colibri\nn: float\n```"
    );

    // A function at a call, and at its declaration.
    let (l, col) = pos_of(PROGRAM, "length(origin)");
    assert_eq!(
        hover_text(&c.hover(&file, l, col + 2)),
        "```colibri\nfn length(p: Point) -> float\n```"
    );
    let (l, col) = pos_of(PROGRAM, "length(p");
    assert_eq!(
        hover_text(&c.hover(&file, l, col)),
        "```colibri\nfn length(p: Point) -> float\n```"
    );

    // A method call.
    let (l, col) = pos_of(PROGRAM, "scaled(2.0)");
    assert_eq!(
        hover_text(&c.hover(&file, l, col)),
        "```colibri\nfn Point.scaled(self, k: float) -> Point\n```"
    );

    // A field in `p.x`, and the variable in front of it.
    let (l, col) = pos_of(PROGRAM, "x * p.x");
    assert_eq!(
        hover_text(&c.hover(&file, l, col + 6)),
        "```colibri\nx: float\n```"
    );
    assert_eq!(
        hover_text(&c.hover(&file, l, col + 4)),
        "```colibri\np: Point\n```"
    );

    // An expression: the product `p.x * p.x`.
    let (l, col) = pos_of(PROGRAM, "* p.x");
    assert_eq!(
        hover_text(&c.hover(&file, l, col)),
        "```colibri\nfloat\n```"
    );

    // After the non-ASCII `é` of the string: the interpolated `n`.
    let (l, col) = pos_of(PROGRAM, "n} {big");
    assert_eq!(
        hover_text(&c.hover(&file, l, col)),
        "```colibri\nn: float\n```"
    );

    // Nothing to say about whitespace outside any expression.
    assert_eq!(c.hover(&file, 1, 0), Value::Null);
    c.shutdown();
}

#[test]
fn hover_still_works_for_a_program_with_a_type_error_elsewhere() {
    let dir = temp_dir("hover_err");
    let file = dir.join("a.colibri");
    let mut c = Client::start(Some(&dir), Value::Null);
    let text = "fn main() {\n    let a = 1\n    let b: str = a\n    print(b)\n}\n";
    c.open(&file, text);
    assert_eq!(c.diags(&file).len(), 1);
    let (l, col) = pos_of(text, "a\n    print(b)");
    assert_eq!(
        hover_text(&c.hover(&file, l, col)),
        "```colibri\na: int\n```"
    );
    c.shutdown();
}

fn location(v: &Value) -> (String, u64, u64, u64) {
    (
        v["uri"].as_str().unwrap().to_string(),
        v["range"]["start"]["line"].as_u64().unwrap(),
        v["range"]["start"]["character"].as_u64().unwrap(),
        v["range"]["end"]["character"].as_u64().unwrap(),
    )
}

#[test]
fn definition_finds_locals_functions_methods_fields_and_types() {
    let dir = temp_dir("def");
    let file = dir.join("a.colibri");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, PROGRAM);
    let me = uri(&file);
    let at = |needle: &str, delta: u32| {
        let (l, col) = pos_of(PROGRAM, needle);
        (l, col + delta)
    };

    // local
    let (l, col) = at("origin)\n    let big", 1);
    let (l0, c0) = pos_of(PROGRAM, "origin = Point");
    assert_eq!(
        location(&c.definition(&file, l, col)),
        (me.clone(), l0 as u64, c0 as u64, c0 as u64 + 6)
    );
    // function
    let (l, col) = at("length(origin)", 1);
    let (l0, c0) = pos_of(PROGRAM, "length(p");
    assert_eq!(
        location(&c.definition(&file, l, col)),
        (me.clone(), l0 as u64, c0 as u64, c0 as u64 + 6)
    );
    // method
    let (l, col) = at("scaled(2.0)", 1);
    let (l0, c0) = pos_of(PROGRAM, "scaled(self");
    assert_eq!(
        location(&c.definition(&file, l, col)),
        (me.clone(), l0 as u64, c0 as u64, c0 as u64 + 6)
    );
    // field of `p.x`
    let (l, col) = at("x * p.x", 6);
    let (l0, c0) = pos_of(PROGRAM, "x: float");
    assert_eq!(
        location(&c.definition(&file, l, col)),
        (me.clone(), l0 as u64, c0 as u64, c0 as u64 + 1)
    );
    // the type of a struct literal
    let (l, col) = at("Point { x: 0.0", 1);
    let (l0, c0) = pos_of(PROGRAM, "Point {");
    assert_eq!(
        location(&c.definition(&file, l, col)),
        (me.clone(), l0 as u64, c0 as u64, c0 as u64 + 5)
    );
    // a name with no declaration in source
    let (l, col) = at("print(", 1);
    assert_eq!(c.definition(&file, l, col), Value::Null);
    c.shutdown();
}

#[test]
fn struct_update_and_select_are_understood_by_the_server() {
    let dir = temp_dir("update_select");
    let file = dir.join("a.colibri");
    let src = "struct Point {\n    x: int\n    y: int\n}\n\n\
        fn main() {\n    let base = Point { x: 1, y: 2 }\n    let moved = Point { x: 5, ..base }\n\
        \x20   let a = Channel[int]()\n    let r = task.select([a], timeout: 0)\n\
        \x20   print(\"{moved.y} {r}\")\n}\n";
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, src);
    assert!(c.diags(&file).is_empty(), "{:?}", c.diags(&file));
    let me = uri(&file);

    // The base of the update is a use of the local: definition goes to its `let`.
    let (l, col) = pos_of(src, "..base");
    let (l0, c0) = pos_of(src, "base = Point");
    assert_eq!(
        location(&c.definition(&file, l, col + 2)),
        (me.clone(), l0 as u64, c0 as u64, c0 as u64 + 4)
    );
    // The references of the field are the declaration and the names in both literals.
    let refs = c.references(&file, pos_of(src, "x: int"), true);
    assert_eq!(refs.len(), 3, "{refs:?}");
    // References of the local include the base.
    let refs = c.references(&file, pos_of(src, "base = Point"), true);
    assert_eq!(refs.len(), 2, "{refs:?}");
    // Renaming the local renames the base too, and renaming the field renames the update's.
    let edit = c
        .rename(&file, pos_of(src, "base = Point"), "origin")
        .unwrap();
    let renamed = apply_edits(&edit, &file, src);
    assert_eq!(
        renamed,
        src.replace("let base =", "let origin =")
            .replace("..base", "..origin")
    );
    let edit = c.rename(&file, pos_of(src, "x: 5"), "left").unwrap();
    let renamed = apply_edits(&edit, &file, src);
    assert_eq!(
        renamed,
        src.replace("x: int", "left: int")
            .replace("Point { x: 1", "Point { left: 1")
            .replace("Point { x: 5", "Point { left: 5")
    );
    // The type of the result is known: its fields complete.
    let typing = src.replace("{moved.y}", "{moved.}");
    c.change(&file, &typing);
    let items = c.complete_after(&file, &typing, "{moved.");
    let names = labels(&items);
    assert!(names.contains(&"x") && names.contains(&"y"), "{names:?}");
    // A wrong base is an error at the base.
    let wrong = src.replace("..base", "..5");
    c.change(&file, &wrong);
    let diags = c.diags(&file);
    assert!(
        diags.iter().any(|d| d["message"]
            .as_str()
            .unwrap()
            .contains("`..` needs a `Point`")),
        "{diags:?}"
    );
    // So is a base that is not last, from the parser.
    let early = src.replace("{ x: 5, ..base }", "{ ..base, x: 5 }");
    c.change(&file, &early);
    let diags = c.diags(&file);
    assert!(
        diags.iter().any(|d| d["message"]
            .as_str()
            .unwrap()
            .contains("`..base` must be the last item")),
        "{diags:?}"
    );
    // `task.select` is checked: a list of other things is an error.
    let bad = src.replace("[a]", "[1]");
    c.change(&file, &bad);
    let diags = c.diags(&file);
    assert!(
        diags
            .iter()
            .any(|d| d["message"].as_str().unwrap().contains("`Channel[")),
        "{diags:?}"
    );
    c.shutdown();
}

#[test]
fn definition_and_hover_cross_files() {
    let dir = temp_dir("cross");
    let main_text = "import shapes.{Circle, area}\n\nfn main() {\n    let c = Circle { r: 2 }\n    print(\"{area(c)}\")\n}\n";
    let main = write(&dir, "main.colibri", main_text);
    let shapes = write(
        &dir,
        "shapes.colibri",
        "pub struct Circle { pub r: int }\n\npub fn area(c: Circle) -> int {\n    return c.r * c.r * 3\n}\n",
    );
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, main_text);
    assert!(c.diags(&main).is_empty() && c.diags(&shapes).is_empty());
    let (l, col) = pos_of(main_text, "area(c)");
    assert_eq!(
        hover_text(&c.hover(&main, l, col)),
        "```colibri\nfn shapes.area(c: Circle) -> int\n```"
    );
    let def = c.definition(&main, l, col);
    assert_eq!(location(&def), (uri(&shapes), 2, 7, 11));
    c.shutdown();
}

#[test]
fn interface_files_make_host_functions_check() {
    let dir = temp_dir("iface");
    let mut vm = colibri_runtime::Vm::builder().build();
    vm.register_fn("engine_add", |a: i64, b: i64| a + b)
        .unwrap();
    let cbi = write(&dir, "engine.cbi", &vm.interface_text());
    let file = dir.join("a.colibri");
    let text = "fn main() {\n    print(engine_add(1, 2))\n}\n";

    // Without the interface the host function is unknown.
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, text);
    assert_eq!(c.diags(&file).len(), 1);
    c.shutdown();

    // Named in the initialization options (relative to the workspace folder).
    let mut c = Client::start(Some(&dir), json!({"interfaces": ["engine.cbi"]}));
    c.open(&file, text);
    assert!(c.diags(&file).is_empty(), "{:?}", c.diags(&file));
    let (l, col) = pos_of(text, "engine_add");
    assert!(hover_text(&c.hover(&file, l, col)).contains("fn engine_add(a: int, b: int) -> int"));
    c.shutdown();

    // Not found by sitting next to a `colibri.toml`: only a binding key's `<key>.cbi` is read
    // from a package folder (as `colibri check` does), and `engine` is no key.
    write(&dir, "colibri.toml", "[package]\nname = \"demo\"\n");
    write(&dir, "main.colibri", text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&dir.join("main.colibri"), text);
    assert_eq!(c.diags(&dir.join("main.colibri")).len(), 1);
    c.shutdown();

    // A broken interface file is reported in the log, and checking goes on.
    std::fs::write(&cbi, "this is not an interface").unwrap();
    let mut c = Client::start(Some(&dir), json!({"interfaces": ["engine.cbi"]}));
    c.open(&file, text);
    assert!(
        c.logs.iter().any(|l| l.contains("engine.cbi")),
        "{:?}",
        c.logs
    );
    assert_eq!(c.diags(&file).len(), 1);
    c.shutdown();
}

#[test]
fn a_rust_binding_key_gets_hover_completion_and_the_missing_file_hint() {
    let dir = temp_dir("rust_binding");
    let mut vm = colibri_runtime::Vm::builder().build();
    vm.module("native")
        .register_fn("add", |a: i64, b: i64| a + b)
        .unwrap();
    write(
        &dir,
        "colibri.toml",
        "[package]\nname = \"demo\"\n\n[rust-dependencies]\nnative = { path = \"native/\" }\n",
    );
    let main = dir.join("main.colibri");
    let text = "import native\nfn main() {\n    print(native.add(1, 2))\n}\n";

    // The interface file is not there yet: the manifest says what to run.
    let manifest = dir.join("colibri.toml");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, text);
    let hint = c
        .diagnostics
        .get(&uri(&manifest))
        .map(|d| d.to_vec())
        .unwrap_or_default();
    let all = format!("{hint:?}{:?}", c.diags(&main));
    assert!(
        all.contains("`native` is a Rust binding: run `colibri bindings` to generate `native.cbi`"),
        "{all}"
    );
    c.shutdown();

    // With `native.cbi` next to the manifest the module checks, hovers and completes.
    write(&dir, "native.cbi", &vm.module("native").interface_text());
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, text);
    assert!(c.diags(&main).is_empty(), "{:?}", c.diags(&main));
    let (l, col) = pos_of(text, "add(1");
    assert!(
        hover_text(&c.hover(&main, l, col)).contains("fn add(a: int, b: int) -> int"),
        "{}",
        hover_text(&c.hover(&main, l, col))
    );
    let typing = "import native\nfn main() {\n    native.\n}\n";
    c.change(&main, typing);
    let items = c.complete_after(&main, typing, "    native.");
    assert!(labels(&items).contains(&"add"), "{:?}", labels(&items));
    c.shutdown();
}

#[test]
fn a_dependency_packages_binding_is_read_and_a_stray_interface_is_not() {
    let base = temp_dir("rust_binding_dep");
    let dir = base.join("app");
    let mut vm = colibri_runtime::Vm::builder().build();
    vm.module("native")
        .register_fn("add", |a: i64, b: i64| a + b)
        .unwrap();
    write(
        &dir,
        "colibri.toml",
        "[package]\nname = \"demo\"\n\n[dependencies]\ndep = { path = \"../dep\" }\n",
    );
    write(
        &base,
        "dep/colibri.toml",
        "[package]\nname = \"dep\"\n\n[rust-dependencies]\nnative = { path = \"native/\" }\n",
    );
    let dep_file = base.join("dep/util.colibri");
    let dep_text = "import native\n\npub fn three() -> int {\n    return native.add(1, 2)\n}\n";
    write(&base, "dep/util.colibri", dep_text);
    let main = dir.join("main.colibri");
    let text = "import dep.util\n\nfn main() {\n    print(util.three())\n}\n";
    write(&dir, "main.colibri", text);
    // An interface that no manifest declares as a binding is just a file.
    let mut stray = colibri_runtime::Vm::builder().build();
    stray.module("extra").register_fn("one", || 1_i64).unwrap();
    write(&dir, "extra.cbi", &stray.module("extra").interface_text());

    // The dependency's key has no interface yet: its manifest says what to run.
    let dep_manifest = base.join("dep/colibri.toml");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, text);
    let hint = format!(
        "{:?}{:?}",
        c.diagnostics.get(&uri(&dep_manifest)),
        c.diags(&main)
    );
    assert!(
        hint.contains("run `colibri bindings` to generate `native.cbi`"),
        "{hint}"
    );
    c.shutdown();

    // With the interface in the dependency's own folder, the whole program checks.
    write(
        &base,
        "dep/native.cbi",
        &vm.module("native").interface_text(),
    );
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, text);
    assert!(c.diags(&main).is_empty(), "{:?}", c.diags(&main));
    c.open(&dep_file, dep_text);
    assert!(c.diags(&dep_file).is_empty(), "{:?}", c.diags(&dep_file));
    let uses_stray = "import extra\n\nfn main() {\n    print(extra.one())\n}\n";
    c.change(&main, uses_stray);
    assert!(
        !c.diags(&main).is_empty(),
        "`extra.cbi` is not a binding, so `extra` is no module"
    );
    c.shutdown();
}

#[test]
fn unknown_requests_get_an_error_and_the_server_survives() {
    let mut c = Client::start(None, Value::Null);
    let err = c
        .request_raw("colibri/unknownRequest", json!({}))
        .unwrap_err();
    assert_eq!(err["code"], -32601);
    // Hover in a document that was never opened is just empty.
    let r = c.request(
        "textDocument/hover",
        json!({"textDocument": {"uri": "file:///nowhere/a.colibri"}, "position": {"line": 0, "character": 0}}),
    );
    assert_eq!(r, Value::Null);
    c.shutdown();
}

#[test]
fn the_standard_library_is_checked_and_hovered_like_any_module() {
    let dir = temp_dir("std");
    let file = dir.join("a.colibri");
    let good = "import math\nimport std.json\n\nfn main() {\n    print(math.sqrt(4.0))\n    print(json.encode(1).expect(\"ok\"))\n}\n";
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, good);
    assert!(c.diags(&file).is_empty(), "{:?}", c.diags(&file));
    // A wrong argument type is a diagnostic about the std signature.
    let bad = good.replace("math.sqrt(4.0)", "math.sqrt(\"4\")");
    c.change(&file, &bad);
    let diags = c.diags(&file);
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert!(
        diags[0]["message"]
            .as_str()
            .unwrap()
            .contains("expected `float`, found `str`"),
        "{diags:?}"
    );
    // A module the library does not have is reported as such.
    c.change(&file, "import std.nothing\n\nfn main() {}\n");
    let diags = c.diags(&file);
    assert!(
        diags[0]["message"]
            .as_str()
            .unwrap()
            .contains("the standard library has no module"),
        "{diags:?}"
    );
    c.shutdown();
}

#[test]
fn a_type_error_inside_a_test_block_is_a_diagnostic() {
    let dir = temp_dir("test_block");
    let file = dir.join("a.colibri");
    let text = "fn double(n: int) -> int => n * 2\n\ntest \"doubles\" {\n    let x: str = double(2)\n    assert_eq(x, \"4\")\n}\n";
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, text);
    let diags = c.diags(&file);
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert!(
        diags[0]["message"]
            .as_str()
            .unwrap()
            .contains("expected `str`, found `int`"),
        "{diags:?}"
    );
    let (line, col) = pos_of(text, "double(2)");
    assert_eq!(range_of(&diags[0]).0, (line as u64, col as u64));

    // Hover inside the test body sees the types, and the fix clears the diagnostic.
    let hover = c.hover(&file, line, col);
    assert!(hover.to_string().contains("int"), "{hover}");
    c.change(
        &file,
        &text
            .replace("let x: str", "let x: int")
            .replace("\"4\"", "4"),
    );
    assert!(c.diags(&file).is_empty());
    // An assertion misuse is reported in the test too.
    c.change(&file, "test \"t\" {\n    assert_eq(1, \"one\")\n}\n");
    assert_eq!(c.diags(&file).len(), 1);
    c.shutdown();
}

const FFI_PROGRAM: &str = "\
@repr(C)
struct Point { x: i32, y: i32 }

@link(\"c\")
extern \"C\" {
    fn malloc(n: u64) -> ptr[Point]
    fn free(p: ptr[Point])
}

fn main() {
    let p = malloc(u64(size_of[Point]()))
    unsafe { p.write(Point { x: 1, y: 2 }) }
    free(p)
}
";

#[test]
fn ffi_declarations_check_hover_and_format_in_the_editor() {
    let dir = temp_dir("ffi");
    let file = dir.join("a.colibri");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, FFI_PROGRAM);
    assert!(c.diags(&file).is_empty(), "{:?}", c.diags(&file));
    let (l, col) = pos_of(FFI_PROGRAM, "malloc(u64");
    assert_eq!(
        hover_text(&c.hover(&file, l, col + 2)),
        "```colibri\nfn malloc(n: u64) -> ptr[Point]\n```"
    );
    // Already formatted: the formatter keeps attributes, `extern` blocks and `unsafe`.
    let edits = c.request(
        "textDocument/formatting",
        json!({"textDocument": {"uri": uri(&file)}, "options": {"tabSize": 4, "insertSpaces": true}}),
    );
    assert_eq!(edits, json!([]));
    // Reading through a pointer outside `unsafe` is a diagnostic at the call.
    let unsafe_less = FFI_PROGRAM.replace(
        "unsafe { p.write(Point { x: 1, y: 2 }) }",
        "p.write(Point { x: 1, y: 2 })",
    );
    c.change(&file, &unsafe_less);
    let diags = c.diags(&file);
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert!(
        diags[0]["message"]
            .as_str()
            .unwrap()
            .contains("needs an `unsafe` block")
    );
    c.shutdown();
}

#[test]
fn unused_variables_are_published_as_warnings() {
    let dir = temp_dir("unused");
    let file = dir.join("a.colibri");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, "fn main() {\n    let spare = 1\n}\n");
    let diags = c.diags(&file);
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert_eq!(diags[0]["severity"], 2);
    assert!(
        diags[0]["message"]
            .as_str()
            .unwrap()
            .contains("unused variable `spare`")
    );
    // Editors fade unused code (`DiagnosticTag::Unnecessary` = 1).
    assert_eq!(diags[0]["tags"], serde_json::json!([1]));
    c.shutdown();
}

#[test]
fn deprecated_items_are_struck_through_in_diagnostics_completion_and_hover() {
    let dir = temp_dir("deprecated");
    let file = dir.join("a.colibri");
    let src = "struct S {\n    @deprecated(\"use b\") a: int\n    b: int\n}\n\
        @deprecated(\"use fresh\")\nfn old() -> int => 1\nfn fresh() -> int => 2\n\
        fn main() {\n    let s = S { a: 1, b: 2 }\n    print(old() + fresh() + s.b)\n    let f = fre\n}\n";
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, src);
    let diags = c.diags(&file);
    let old: Vec<&Value> = diags
        .iter()
        .filter(|d| {
            d["message"]
                .as_str()
                .unwrap()
                .contains("`old` is deprecated")
        })
        .collect();
    assert_eq!(old.len(), 1, "{diags:?}");
    assert_eq!(old[0]["severity"], 2);
    // `DiagnosticTag::Deprecated` = 2.
    assert_eq!(old[0]["tags"], json!([2]));
    // The struct literal's field.
    assert!(diags.iter().any(|d| {
        d["message"].as_str().unwrap() == "`a` is deprecated: use b" && d["tags"] == json!([2])
    }));
    // Completion marks the function; its sibling is plain.
    let items = c.complete_after(&file, src, "let f = ");
    assert_eq!(item(&items, "old")["tags"], json!([1]), "{items:?}");
    assert!(item(&items, "fresh").get("tags").is_none());
    // Hover on the use says so.
    let (l, col) = pos_of(src, "old() + fresh");
    let h = hover_text(&c.hover(&file, l, col + 1));
    assert!(h.contains("**Deprecated**: use fresh"), "{h}");
    c.shutdown();
}

#[test]
fn when_conditions_use_the_same_values_as_the_command_line() {
    let dir = temp_dir("when");
    let file = dir.join("a.colibri");
    let mut c = Client::start(Some(&dir), Value::Null);
    // The item that is not taken is not checked; the one that is, is.
    let src = "@when(debug && !debug)\nfn gone() -> int { return \"text\" }\n@when(debug)\nfn here() -> int => 1\nfn main() { print(here()) }\n";
    c.open(&file, src);
    assert!(c.diags(&file).is_empty(), "{:?}", c.diags(&file));
    let bad = src.replace("debug && !debug", "dbg");
    c.change(&file, &bad);
    let diags = c.diags(&file);
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert!(
        diags[0]["message"]
            .as_str()
            .unwrap()
            .contains("unknown name `dbg` in `@when`")
    );
    c.shutdown();
}

const OUTLINE: &str = "\
/// A point.
pub struct Point { x: float, pub y: float }
class Node { next: Node?, parent: weak Node }
enum Shape {
    Circle(radius: float)
    Rect(float, float)
    Empty
}
interface Area {
    fn area(self) -> float
}
impl Point {
    fn new(x: float, y: float) -> Point => Point { x, y }
    fn norm(self) -> float => self.x
}
impl Area for Shape {
    fn area(self) -> float => 0.0
}
type Pair = (int, int)
let limit = 10
let mut counter: int = 0
const NAME = \"colibri\"
let (lo, hi) = (1, 2)
fn main() {
    let local = 1
}
test \"adds up\" {
    assert_eq(1 + 1, 2)
}
";

/// `(name, kind, detail, children)` of a symbol, children recursively.
fn outline(v: &Value) -> Vec<(String, u64, Option<String>, Vec<Value>)> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["name"].as_str().unwrap().to_string(),
                s["kind"].as_u64().unwrap(),
                s["detail"].as_str().map(str::to_string),
                s["children"].as_array().cloned().unwrap_or_default(),
            )
        })
        .collect()
}

#[test]
fn the_outline_lists_declarations_with_their_members() {
    let dir = temp_dir("outline");
    let file = dir.join("a.colibri");
    let mut c = Client::start(Some(&dir), Value::Null);
    assert_eq!(c.init["capabilities"]["documentSymbolProvider"], true);
    c.open(&file, OUTLINE);
    let symbols = c.document_symbols(&file);
    let top = outline(&symbols);
    let names: Vec<(&str, u64)> = top.iter().map(|(n, k, _, _)| (n.as_str(), *k)).collect();
    // LSP kinds: 5 class, 6 method, 8 field, 10 enum, 11 interface, 12 function, 13 variable,
    // 14 constant, 22 enum member, 23 struct, 19 object.
    assert_eq!(
        names,
        [
            ("Point", 23),
            ("Node", 5),
            ("Shape", 10),
            ("Area", 11),
            ("impl Point", 19),
            ("impl Area for Shape", 19),
            ("Pair", 5),
            ("limit", 13),
            ("counter", 13),
            ("NAME", 14),
            ("lo", 13),
            ("hi", 13),
            ("main", 12),
            ("test \"adds up\"", 12),
        ]
    );
    let children = |i: usize| -> Vec<(String, u64, Option<String>)> {
        top[i]
            .3
            .iter()
            .map(|s| {
                (
                    s["name"].as_str().unwrap().to_string(),
                    s["kind"].as_u64().unwrap(),
                    s["detail"].as_str().map(str::to_string),
                )
            })
            .collect()
    };
    assert_eq!(
        children(0),
        [
            ("x".to_string(), 8, Some("float".to_string())),
            ("y".to_string(), 8, Some("float".to_string()))
        ]
    );
    assert_eq!(children(1).len(), 2);
    assert_eq!(
        children(2),
        [
            (
                "Circle".to_string(),
                22,
                Some("(radius: float)".to_string())
            ),
            ("Rect".to_string(), 22, Some("(float, float)".to_string())),
            ("Empty".to_string(), 22, None),
        ]
    );
    assert_eq!(
        children(3),
        [("area".to_string(), 6, Some("(self) -> float".to_string()))]
    );
    assert_eq!(
        children(4),
        [
            (
                "new".to_string(),
                12,
                Some("(x: float, y: float) -> Point".to_string())
            ),
            ("norm".to_string(), 6, Some("(self) -> float".to_string())),
        ]
    );
    assert_eq!(children(5).len(), 1);
    assert_eq!(top[8].2.as_deref(), Some("int"));

    // Ranges: a symbol's selection is its name, inside its range.
    let list = symbols.as_array().unwrap();
    let main = &list[12];
    let (l, col) = pos_of(OUTLINE, "fn main");
    assert_eq!(main["range"]["start"], json!({"line": l, "character": col}));
    assert_eq!(main["range"]["end"]["line"], l + 2);
    assert_eq!(
        main["selectionRange"]["start"],
        json!({"line": l, "character": col + 3})
    );
    assert_eq!(
        main["selectionRange"]["end"],
        json!({"line": l, "character": col + 7})
    );
    let test = &list[13];
    let (l, _) = pos_of(OUTLINE, "test \"adds");
    assert_eq!(test["range"]["start"]["line"], l);
    c.shutdown();
}

#[test]
fn the_outline_works_while_the_file_does_not_parse_or_check() {
    let dir = temp_dir("outline_broken");
    let file = dir.join("a.colibri");
    let mut c = Client::start(Some(&dir), Value::Null);
    // A type error: the outline is the same.
    c.open(&file, "fn a() -> int { return \"x\" }\nfn b() {}\n");
    assert!(!c.diags(&file).is_empty());
    let top = outline(&c.document_symbols(&file));
    assert_eq!(top.len(), 2);
    // A syntax error inside a body: declarations before and after it are listed.
    c.change(
        &file,
        "fn a() {}\nfn broken() {\n    let x = \n}\nstruct S { f: int }\nfn z() {}\n",
    );
    let names: Vec<String> = outline(&c.document_symbols(&file))
        .into_iter()
        .map(|s| s.0)
        .collect();
    assert!(names.contains(&"a".to_string()), "{names:?}");
    assert!(names.contains(&"z".to_string()), "{names:?}");
    assert!(names.contains(&"S".to_string()), "{names:?}");
    // An empty file has an empty outline.
    c.change(&file, "");
    assert_eq!(c.document_symbols(&file), json!([]));
    c.shutdown();
}

const SHAPES: &str = "\
struct Point { x: float, pub y: float }

impl Point {
    fn scaled(self, k: float) -> Point => Point { x: self.x * k, y: self.y * k }
    fn origin() -> Point => Point { x: 0.0, y: 0.0 }
}

enum Shape {
    Circle(radius: float)
    Square(float)
    Empty
}

interface Named {
    fn name(self) -> str
}

impl Named for Point {
    fn name(self) -> str => \"point\"
}

fn describe(s: Shape) -> int {
    return 1
}

fn main() {
    let p = Point { x: 1.0, y: 2.0 }
    let words = [\"a\", \"b\"]
    let name = \"colibri\"
    print(\"{p.x} {words.len()} {name.len()}\")
}
";

#[test]
fn completion_after_a_dot_lists_the_members_of_the_receiver() {
    let dir = temp_dir("complete_members");
    let file = dir.join("a.colibri");
    let mut c = Client::start(Some(&dir), Value::Null);
    assert_eq!(
        c.init["capabilities"]["completionProvider"]["triggerCharacters"],
        json!(["."])
    );
    c.open(&file, SHAPES);
    assert!(c.diags(&file).is_empty(), "{:?}", c.diags(&file));

    // The user types `p.` in the middle of `main`: the line does not parse.
    let typing = SHAPES.replace("    print(", "    p.\n    print(");
    c.change(&file, &typing);
    assert!(!c.diags(&file).is_empty(), "the buffer does not parse");
    let items = c.complete_after(&file, &typing, "    p.");
    let names = labels(&items);
    for want in ["x", "y", "scaled", "name", "clone", "eq"] {
        assert!(names.contains(&want), "{want} missing from {names:?}");
    }
    // `origin` has no receiver: not a method of a value.
    assert!(!names.contains(&"origin"), "{names:?}");
    assert_eq!(item(&items, "x")["detail"], "x: float");
    assert_eq!(item(&items, "x")["kind"], 5, "a field");
    assert_eq!(
        item(&items, "scaled")["detail"],
        "fn scaled(k: float) -> Point"
    );
    assert_eq!(item(&items, "scaled")["kind"], 2, "a method");
    assert_eq!(item(&items, "name")["detail"], "fn name() -> str");

    // With part of the member written, and the cursor in the middle of a word.
    let typing = SHAPES.replace("    print(", "    p.sca\n    print(");
    c.change(&file, &typing);
    let items = c.complete_after(&file, &typing, "    p.sca");
    assert!(labels(&items).contains(&"scaled"));
    let items = c.complete_after(&file, &typing, "    p.s");
    assert!(labels(&items).contains(&"scaled"));

    // After a call and a field: `words.len().` is an int, `p.scaled(2.0).` a Point.
    let typing = SHAPES.replace("    print(", "    p.scaled(2.0).\n    print(");
    c.change(&file, &typing);
    let items = c.complete_after(&file, &typing, "p.scaled(2.0).");
    assert!(labels(&items).contains(&"scaled"));
    let typing = SHAPES.replace("    print(", "    words.len().\n    print(");
    c.change(&file, &typing);
    let items = c.complete_after(&file, &typing, "words.len().");
    let names = labels(&items);
    assert!(
        names.contains(&"pow") && names.contains(&"checked_add"),
        "{names:?}"
    );
    // Inside an interpolation, in the middle of a line.
    let typing = SHAPES.replace("{p.x}", "{p.}");
    c.change(&file, &typing);
    let items = c.complete_after(&file, &typing, "{p.");
    assert!(labels(&items).contains(&"y"));
    c.shutdown();
}

#[test]
fn completion_knows_the_built_in_types() {
    let dir = temp_dir("complete_builtin");
    let file = dir.join("a.colibri");
    let mut c = Client::start(Some(&dir), Value::Null);
    let program = "\
fn parse(s: str) -> Result[int] {
    return ok(1)
}

fn main() {
    let s = \"abc\"
    let xs = [1, 2, 3]
    let m = {\"a\": 1}
    let set = Set[int]()
    let o = some(1)
    let r = parse(\"1\")
    let mut_buf = StrBuilder()
    let raw = Bytes([1, 2])
    let raw_buf = BytesBuilder()
    let f = 1.5
    let i = 3
    let ch = 'a'
    let it = xs.iter()
    print(\"{s} {xs} {m} {set} {o} {r} {mut_buf} {raw} {raw_buf} {f} {i} {ch} {it.count()}\")
}
";
    c.open(&file, program);
    assert!(c.diags(&file).is_empty(), "{:?}", c.diags(&file));
    let cases: [(&str, &[&str]); 13] = [
        (
            "s",
            &[
                "len",
                "split",
                "trim",
                "contains",
                "to_upper",
                "trim_start",
                "trim_end",
                "strip_prefix",
                "strip_suffix",
                "find_from",
                "is_char_boundary",
                "get",
                "is_ascii",
                "char_count",
                "display_width",
                "graphemes",
                "strip_ansi",
                "truncate_width",
                "repeat",
                "lines",
            ],
        ),
        (
            "ch",
            &[
                "is_digit",
                "is_alphabetic",
                "is_whitespace",
                "to_upper",
                "to_lower",
                "to_str",
            ],
        ),
        (
            "it",
            &[
                "next", "to_list", "count", "map", "filter", "take", "any", "all",
            ],
        ),
        ("xs", &["push", "pop", "map", "filter", "len", "sort"]),
        ("m", &["get", "insert", "keys", "contains_key"]),
        ("set", &["add", "union", "contains"]),
        ("o", &["is_some", "is_none", "map", "expect"]),
        ("r", &["is_ok", "ok", "err", "expect"]),
        ("mut_buf", &["push", "to_str", "len"]),
        (
            "raw",
            &["len", "slice", "to_str", "to_str_lossy", "find", "to_list"],
        ),
        ("raw_buf", &["push", "push_bytes", "push_str", "to_bytes"]),
        ("f", &["sqrt", "floor", "abs", "is_nan", "to_str"]),
        ("i", &["abs", "to_str"]),
    ];
    for (name, expected) in cases {
        let line = format!("    {name}.\n    print(");
        let typing = program.replace("    print(", &line);
        c.change(&file, &typing);
        let items = c.complete_after(&file, &typing, &format!("    {name}."));
        let names = labels(&items);
        for want in expected {
            assert!(
                names.contains(want),
                "{name}: {want} missing from {names:?}"
            );
        }
        // An iterator value has no `clone`.
        assert!(
            name == "it" || names.contains(&"clone"),
            "{name}: {names:?}"
        );
    }
    // The signature is the detail, with the element type filled in.
    let typing = program.replace("    print(", "    xs.\n    print(");
    c.change(&file, &typing);
    let items = c.complete_after(&file, &typing, "    xs.");
    assert_eq!(item(&items, "push")["detail"], "fn push(item: int)");
    assert_eq!(item(&items, "len")["detail"], "fn len() -> int");
    let typing = program.replace("    print(", "    raw.\n    print(");
    c.change(&file, &typing);
    let items = c.complete_after(&file, &typing, "    raw.");
    assert_eq!(
        item(&items, "to_str")["detail"],
        "fn to_str() -> Result[str]"
    );
    assert_eq!(
        item(&items, "slice")["detail"],
        "fn slice(start: int, end: int) -> Bytes"
    );
    let typing = program.replace("    print(", "    xs.\n    print(");
    c.change(&file, &typing);
    let items = c.complete_after(&file, &typing, "    xs.");
    assert_eq!(
        item(&items, "map")["detail"],
        "fn map(f: fn(int) -> U) -> List[U]"
    );
    let typing = program.replace("    print(", "    s.\n    print(");
    c.change(&file, &typing);
    let items = c.complete_after(&file, &typing, "    s.");
    assert_eq!(
        item(&items, "split")["detail"],
        "fn split(sep: str) -> List[str]"
    );
    // An integer has integer methods, not float ones.
    let typing = program.replace("    print(", "    i.\n    print(");
    c.change(&file, &typing);
    let items = c.complete_after(&file, &typing, "    i.");
    assert!(labels(&items).contains(&"pow"));
    assert!(!labels(&items).contains(&"sqrt"));
    c.shutdown();
}

#[test]
fn completion_and_hover_know_tasks_channels_and_shared() {
    let dir = temp_dir("complete_threads");
    let file = dir.join("a.colibri");
    let mut c = Client::start(Some(&dir), Value::Null);
    let program = "\
fn work() -> int {
    return 1
}

fn main() {
    let job = task.run(work)
    let ch = Channel[int](capacity: 2)
    let table = Shared([1, 2])
    print(\"{job.done()} {ch.recv()} {table.get()}\")
}
";
    c.open(&file, program);
    assert!(c.diags(&file).is_empty(), "{:?}", c.diags(&file));
    let cases: [(&str, &[&str]); 3] = [
        ("job", &["join", "done", "try_join"]),
        ("ch", &["send", "try_send", "recv", "try_recv", "close"]),
        ("table", &["get"]),
    ];
    for (name, expected) in cases {
        let line = format!("    {name}.\n    print(");
        let typing = program.replace("    print(", &line);
        c.change(&file, &typing);
        let items = c.complete_after(&file, &typing, &format!("    {name}."));
        let names = labels(&items);
        for want in expected {
            assert!(
                names.contains(want),
                "{name}: {want} missing from {names:?}"
            );
        }
    }
    // The signatures have the element type filled in.
    let typing = program.replace("    print(", "    ch.\n    print(");
    c.change(&file, &typing);
    let items = c.complete_after(&file, &typing, "    ch.");
    assert_eq!(item(&items, "recv")["detail"], "fn recv() -> int?");
    assert_eq!(item(&items, "send")["detail"], "fn send(value: int)");
    let typing = program.replace("    print(", "    job.\n    print(");
    c.change(&file, &typing);
    let items = c.complete_after(&file, &typing, "    job.");
    assert_eq!(item(&items, "join")["detail"], "fn join() -> Result[int]");
    assert_eq!(
        item(&items, "try_join")["detail"],
        "fn try_join() -> Result[int]?"
    );
    // The types of the variables, on hover.
    c.change(&file, program);
    for (needle, shown) in [
        ("job.done", "job: Task[int]"),
        ("ch.recv", "ch: Channel[int]"),
        ("table.get", "table: Shared[List[int]]"),
    ] {
        let (l, col) = pos_of(program, needle);
        assert_eq!(
            hover_text(&c.hover(&file, l, col)),
            format!("```colibri\n{shown}\n```"),
            "{needle}"
        );
    }
    c.shutdown();
}

#[test]
fn completion_after_a_module_or_a_type_name() {
    let dir = temp_dir("complete_paths");
    write(&dir, "colibri.toml", "[package]\nname = \"demo\"\n");
    write(
        &dir,
        "util.colibri",
        "pub fn double(x: int) -> int => x * 2\nfn secret() {}\npub struct Box { v: int }\npub const LIMIT = 10\n",
    );
    let main_text = "import util\nimport math\n\nenum Shape {\n    Circle(float)\n    Empty\n}\n\nimpl Shape {\n    fn unit() -> Shape => Shape.Empty\n    fn area(self) -> float => 0.0\n}\n\nfn main() {\n    HERE\n    print(1)\n}\n";
    let main = write(&dir, "main.colibri", main_text);
    let mut c = Client::start(Some(&dir), Value::Null);
    let typing = |what: &str| main_text.replace("HERE", what);
    c.open(&main, &typing("let a = 1"));

    // An imported module of the package: everything the package can see.
    let main_text = typing("util.");
    c.change(&main, &main_text);
    let items = c.complete_after(&main, &main_text, "    util.");
    let names = labels(&items);
    for want in ["double", "secret", "Box", "LIMIT"] {
        assert!(names.contains(&want), "{want} missing from {names:?}");
    }
    assert_eq!(item(&items, "double")["detail"], "fn double(x: int) -> int");
    assert_eq!(item(&items, "double")["kind"], 3, "a function");
    assert_eq!(item(&items, "Box")["kind"], 22, "a struct");

    // A standard library module.
    let main_text = typing("math.");
    c.change(&main, &main_text);
    let items = c.complete_after(&main, &main_text, "    math.");
    let names = labels(&items);
    assert!(
        names.contains(&"sqrt") && names.contains(&"floor"),
        "{names:?}"
    );
    assert!(!names.contains(&"double"));

    // A type: its variants and associated functions, not its methods.
    let main_text = typing("Shape.");
    c.change(&main, &main_text);
    let items = c.complete_after(&main, &main_text, "    Shape.");
    let names = labels(&items);
    assert_eq!(names.len(), 3, "{names:?}");
    for want in ["Circle", "Empty", "unit"] {
        assert!(names.contains(&want), "{want} missing from {names:?}");
    }
    assert_eq!(item(&items, "Circle")["kind"], 20, "an enum member");
    c.shutdown();
}

#[test]
fn completion_of_names_follows_the_scope_at_the_cursor() {
    let dir = temp_dir("complete_names");
    write(&dir, "colibri.toml", "[package]\nname = \"demo\"\n");
    write(
        &dir,
        "util.colibri",
        "pub fn double(x: int) -> int => x * 2\npub struct Box { v: int }\n",
    );
    let text = "import util.{double, Box}\nimport math\n\nstruct Point { x: int }\nlet LIMIT = 3\n\nfn helper(count: int) -> int {\n    let before = 1\n    if count > 0 {\n        let inner = 2\n    }\n    pri\n    let after = 3\n    return before\n}\n\nfn other() {}\n";
    let main = write(&dir, "main.colibri", text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, text);
    let items = c.complete_after(&main, text, "    pri");
    let names = labels(&items);
    // Parameters and the locals declared before the cursor, in this scope.
    for want in ["count", "before"] {
        assert!(names.contains(&want), "{want} missing from {names:?}");
    }
    for not in ["inner", "after", "var"] {
        assert!(!names.contains(&not), "{not} should not be in {names:?}");
    }
    // Items of the module, imports (names and modules), the prelude and keywords.
    for want in [
        "helper",
        "other",
        "Point",
        "LIMIT",
        "double",
        "Box",
        "math",
        "print",
        "assert_eq",
        "List",
        "Option",
        "Show",
        "int",
        "match",
        "mut",
        "return",
        "while",
    ] {
        assert!(names.contains(&want), "{want} missing from {names:?}");
    }
    assert_eq!(item(&items, "count")["kind"], 6, "a variable");
    assert_eq!(item(&items, "count")["detail"], "count: int");
    assert_eq!(item(&items, "helper")["kind"], 3);
    assert_eq!(
        item(&items, "helper")["detail"],
        "fn helper(count: int) -> int"
    );
    assert_eq!(item(&items, "match")["kind"], 14, "a keyword");
    // A name is listed once; locals sort before the rest.
    assert_eq!(names.iter().filter(|n| **n == "print").count(), 1);
    assert!(
        item(&items, "count")["sortText"].as_str().unwrap()
            < item(&items, "helper")["sortText"].as_str().unwrap()
    );
    // Not offered from the other function: nothing of `helper`'s scope.
    let in_other = text.replace("fn other() {}", "fn other() {\n    pri\n}");
    c.change(&main, &in_other);
    let items = c.complete_after(&main, &in_other, "    pri\n}");
    let names = labels(&items);
    assert!(
        !names.contains(&"count") && !names.contains(&"before"),
        "{names:?}"
    );
    assert!(names.contains(&"helper"));
    c.shutdown();
}

#[test]
fn completion_offers_nothing_in_strings_and_comments() {
    let dir = temp_dir("complete_none");
    let file = dir.join("a.colibri");
    let text = "fn main() {\n    let s = \"hello wor\"\n    // a comm\n    let n = 1.5\n}\n";
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, text);
    assert!(c.complete_after(&file, text, "hello wor").is_empty());
    assert!(c.complete_after(&file, text, "a comm").is_empty());
    assert!(c.complete_after(&file, text, "1.").is_empty());
    assert!(!c.complete_after(&file, text, "let n").is_empty());
    // A document that is not open has nothing, and no error.
    let r = c.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": "file:///nowhere/a.colibri"}, "position": {"line": 0, "character": 0}}),
    );
    assert_eq!(r, Value::Null);
    c.shutdown();
}

#[test]
fn completion_falls_back_to_the_last_good_program() {
    let dir = temp_dir("complete_good");
    let file = dir.join("a.colibri");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, SHAPES);
    assert!(c.diags(&file).is_empty());
    // A syntax error elsewhere keeps the repaired program from loading, as does the typing
    // itself: the receiver, a local, still has the type it had.
    let typing = SHAPES
        .replace("    let name = ", "    let = 4\n    let name = ")
        .replace("    print(", "    p.\n    print(");
    c.change(&file, &typing);
    let errors = c.diags(&file);
    assert!(!errors.is_empty());
    let items = c.complete_after(&file, &typing, "    p.");
    let names = labels(&items);
    assert!(
        names.contains(&"scaled") && names.contains(&"x"),
        "{names:?}"
    );
    // The same for a parameter, in another function.
    let typing = SHAPES
        .replace("    let name = ", "    let = 4\n    let name = ")
        .replace("    return 1", "    s.\n    return 1");
    c.change(&file, &typing);
    let items = c.complete_after(&file, &typing, "    s.");
    // `Shape` has no fields or methods of its own, but it has `clone` and `eq`.
    assert!(labels(&items).contains(&"clone"), "{:?}", labels(&items));
    // A receiver that is not a name and is new text has no known type.
    let typing = SHAPES
        .replace("    let name = ", "    let = 4\n    let name = ")
        .replace("    print(", "    words.len().\n    print(");
    c.change(&file, &typing);
    assert!(c.complete_after(&file, &typing, "words.len().").is_empty());
    c.shutdown();
}

#[test]
fn completion_offers_the_variants_of_the_matched_enum() {
    let dir = temp_dir("complete_variants");
    let file = dir.join("a.colibri");
    let program = "\
enum Shape {
    Circle(float)
    Square(float)
    Empty
}

fn area(s: Shape) -> float {
    return match s {
        Circle(r) => r
        Squ
        Empty => 0.0
    }
}
";
    let good = program.replace("        Squ\n", "        Square(w) => w\n");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, &good);
    assert!(c.diags(&file).is_empty(), "{:?}", c.diags(&file));
    // The first arm is being typed: `S|` between the braces.
    let typing = good.replace(
        "        Circle(r) => r\n",
        "        S\n        Circle(r) => r\n",
    );
    c.change(&file, &typing);
    let items = c.complete_after(&file, &typing, "        S");
    let names = labels(&items);
    for want in ["Circle", "Square", "Empty"] {
        assert!(names.contains(&want), "{want} missing from {names:?}");
    }
    assert_eq!(item(&items, "Circle")["kind"], 20);
    // After a finished arm, and after a dot.
    let typing = good.replace(
        "        Square(w) => w\n",
        "        .\n        Square(w) => w\n",
    );
    c.change(&file, &typing);
    let items = c.complete_after(&file, &typing, "        .");
    let names = labels(&items);
    for want in ["Circle", "Square", "Empty", "sqrt"] {
        assert!(names.contains(&want), "{want} missing from {names:?}");
    }
    // A capitalised name after the dot can only be a variant.
    let typing = good.replace(
        "        Square(w) => w\n",
        "        .S\n        Square(w) => w\n",
    );
    c.change(&file, &typing);
    let items = c.complete_after(&file, &typing, "        .S");
    assert_eq!(labels(&items).len(), 3, "{:?}", labels(&items));
    // In the body of an arm it is an ordinary name.
    let typing = good.replace("Square(w) => w", "Square(w) => w + S");
    c.change(&file, &typing);
    let items = c.complete_after(&file, &typing, "w + S");
    let names = labels(&items);
    assert!(
        !names.contains(&"Circle") && names.contains(&"w"),
        "{names:?}"
    );
    c.shutdown();
}

const RENAMING: &str = "\
import util
import util.{helper}

struct Point { x: float, y: float }

impl Point {
    fn scaled(self, k: float) -> Point => Point { x: self.x * k, y: self.y * k }
    fn len2(self) -> float => self.x * self.x + self.y * self.y
}

enum Shape {
    Circle(float)
    Empty
}

interface Named {
    fn name(self) -> str
}

impl Named for Point {
    fn name(self) -> str => \"name of a point\"
}

let SCALE = 2.0

fn area(s: Shape, factor: float) -> float {
    // the factor of the shape
    return match s {
        .Circle(r) => r * factor * SCALE
        Empty => 0.0
    }
}

fn main() {
    let count = 3
    let mut p = Point { x: 1.0, y: 2.0 }
    p.x = 4.0
    let x = 5.0
    let q = Point { x, y: 1.0 }
    print(\"count is {count} and {p.scaled(2.0).len2()} {q.x}\")
    print(area(.Circle(1.0), factor: 2.0))
    print(\"{util.double(count)} {helper(1)} {p.name()}\")
    let Point { x: px, y } = q
    print(\"{px} {y} {x}\")
}
";
const UTIL: &str = "pub fn double(x: int) -> int => x * 2\npub fn helper(n: int) -> int => n + 1\n";

fn renaming_project(name: &str) -> (PathBuf, PathBuf, PathBuf) {
    let dir = temp_dir(name);
    write(&dir, "colibri.toml", "[package]\nname = \"demo\"\n");
    let util = write(&dir, "util.colibri", UTIL);
    let main = write(&dir, "main.colibri", RENAMING);
    (dir, main, util)
}

/// The renamed text of `main` for a rename at the first `needle` (plus `into` characters).
fn renamed(
    c: &mut Client,
    main: &Path,
    needle: &str,
    into: u32,
    new: &str,
) -> Result<String, String> {
    let (l, col) = pos_of(RENAMING, needle);
    let edit = c
        .rename(main, (l, col + into), new)
        .map_err(|e| e["message"].as_str().unwrap().to_string())?;
    Ok(apply_edits(&edit, main, RENAMING))
}

#[test]
fn rename_and_references_of_locals_and_parameters() {
    let (dir, main, _) = renaming_project("rename_locals");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, RENAMING);
    assert!(
        c.diags(&main).iter().all(|d| d["severity"] != 1),
        "{:?}",
        c.diags(&main)
    );
    assert_eq!(c.init["capabilities"]["referencesProvider"], true);
    assert_eq!(
        c.init["capabilities"]["renameProvider"]["prepareProvider"],
        true
    );

    // `count`: its declaration and the two uses, one inside a string's interpolation.
    let at = pos_of(RENAMING, "count = 3");
    let refs = c.references(&main, at, true);
    assert_eq!(refs.len(), 3, "{refs:?}");
    assert_eq!(c.references(&main, at, false).len(), 2);
    // From a use, the same.
    let use_at = pos_of(RENAMING, "count}");
    assert_eq!(c.references(&main, use_at, true), refs);
    let text = renamed(&mut c, &main, "count = 3", 0, "total").unwrap();
    assert_eq!(
        text,
        RENAMING
            .replace("let count = 3", "let total = 3")
            .replace("count is {count}", "count is {total}")
            .replace("double(count)", "double(total)")
    );
    // The word in the string and in the comment is not touched.
    assert!(text.contains("count is {total}"));

    // A parameter, with the named argument of a call.
    let text = renamed(&mut c, &main, "factor: float", 0, "scale").unwrap();
    assert_eq!(
        text,
        RENAMING
            .replace("factor: float", "scale: float")
            .replace("r * factor *", "r * scale *")
            .replace("factor: 2.0", "scale: 2.0")
    );
    assert!(text.contains("// the factor of the shape"));
    // And from the named argument.
    let text2 = renamed(&mut c, &main, "factor: 2.0", 0, "scale").unwrap();
    assert_eq!(text, text2);

    // prepareRename gives the range of the name and the name as the placeholder.
    let (l, col) = pos_of(RENAMING, "count = 3");
    let prepared = c.prepare_rename(&main, (l, col + 2)).unwrap();
    assert_eq!(prepared["placeholder"], "count");
    assert_eq!(
        prepared["range"],
        json!({"start": {"line": l, "character": col}, "end": {"line": l, "character": col + 5}})
    );
    c.shutdown();
}

#[test]
fn rename_functions_types_and_module_values_across_files() {
    let (dir, main, util) = renaming_project("rename_items");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, RENAMING);
    // `helper` is declared in util and used through an import of the name.
    let refs = c.references(&main, pos_of(RENAMING, "helper(1)"), true);
    assert_eq!(refs.len(), 3, "{refs:?}");
    let in_util: Vec<&Value> = refs.iter().filter(|r| r["uri"] == uri(&util)).collect();
    assert_eq!(in_util.len(), 1);
    let edit = c
        .rename(&main, pos_of(RENAMING, "helper(1)"), "assist")
        .unwrap();
    assert_eq!(
        apply_edits(&edit, &main, RENAMING),
        RENAMING.replace("helper", "assist")
    );
    assert_eq!(
        apply_edits(&edit, &util, UTIL),
        UTIL.replace("helper", "assist")
    );
    // `double`, used as `util.double`.
    let edit = c
        .rename(&main, pos_of(RENAMING, "double(count"), "twice")
        .unwrap();
    assert_eq!(
        apply_edits(&edit, &main, RENAMING),
        RENAMING.replace("util.double", "util.twice")
    );
    assert_eq!(
        apply_edits(&edit, &util, UTIL),
        UTIL.replace("double", "twice")
    );
    // From its declaration in the other file, with only that file open.
    c.open(&util, UTIL);
    let edit = c.rename(&util, pos_of(UTIL, "double"), "twice").unwrap();
    assert_eq!(
        apply_edits(&edit, &main, RENAMING),
        RENAMING.replace("util.double", "util.twice")
    );

    // A type: annotations, literals, impl blocks and constructors all change.
    let text = renamed(&mut c, &main, "Point {", 0, "Vec").unwrap();
    assert_eq!(
        text,
        RENAMING
            .replace("Point", "Vec")
            .replace("name of a vec", "name of a point")
    );
    // A module-level binding, with the same capital letter.
    let text = renamed(&mut c, &main, "SCALE", 0, "FACTOR").unwrap();
    assert_eq!(text, RENAMING.replace("SCALE", "FACTOR"));
    let err = renamed(&mut c, &main, "SCALE", 0, "factor").unwrap_err();
    assert!(err.contains("capital"), "{err}");
    c.shutdown();
}

#[test]
fn rename_fields_methods_and_variants() {
    let (dir, main, _) = renaming_project("rename_members");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, RENAMING);
    // A field: the declaration, `self.x`, a write `p.x = ..`, `q.x`, the literal fields,
    // the shorthand `Point { x, y }` and the pattern `Point { x: px }`.
    let text = renamed(&mut c, &main, "x: float, y: float", 0, "left").unwrap();
    let expected = RENAMING
        .replace("Point { x: float", "Point { left: float")
        .replace("Point { x: self.x * k", "Point { left: self.left * k")
        .replace("self.x * self.x", "self.left * self.left")
        .replace("Point { x: 1.0", "Point { left: 1.0")
        .replace("p.x = 4.0", "p.left = 4.0")
        .replace("Point { x, y: 1.0 }", "Point { left: x, y: 1.0 }")
        .replace("{q.x}", "{q.left}")
        .replace("Point { x: px, y }", "Point { left: px, y }");
    assert_eq!(text, expected);
    // A field from a use.
    let again = renamed(&mut c, &main, "x * k", 0, "left").unwrap();
    assert_eq!(again, expected);

    // A local that is also written as a shorthand field keeps the field's name.
    let text = renamed(&mut c, &main, "x = 5.0", 0, "wide").unwrap();
    assert_eq!(
        text,
        RENAMING
            .replace("let x = 5.0", "let wide = 5.0")
            .replace("Point { x, y: 1.0 }", "Point { x: wide, y: 1.0 }")
            .replace("{px} {y} {x}", "{px} {y} {wide}")
    );

    // A method: the declaration and the call in an interpolation.
    let text = renamed(&mut c, &main, "scaled(self", 0, "stretched").unwrap();
    assert_eq!(text, RENAMING.replace("scaled", "stretched"));
    // An interface method: the declaration, the implementation and the call.
    let text = renamed(&mut c, &main, "name(self) -> str\n}", 0, "title").unwrap();
    assert_eq!(
        text,
        RENAMING
            .replace("fn name(self)", "fn title(self)")
            .replace("p.name()", "p.title()")
    );
    // Starting from the call.
    let from_call = renamed(&mut c, &main, "name()", 0, "title").unwrap();
    assert_eq!(from_call, text);

    // A variant: the declaration, `.Circle(..)` in a pattern and in an expression, and
    // the bare `Empty` pattern.
    let text = renamed(&mut c, &main, "Circle(float)", 0, "Disc").unwrap();
    assert_eq!(text, RENAMING.replace("Circle", "Disc"));
    let text = renamed(&mut c, &main, "Empty", 0, "Nothing").unwrap();
    assert_eq!(text, RENAMING.replace("Empty", "Nothing"));
    c.shutdown();
}

#[test]
fn rename_refuses_bad_names_and_names_outside_the_package() {
    let (dir, main, _) = renaming_project("rename_refuse");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, RENAMING);
    let count = pos_of(RENAMING, "count = 3");
    for (bad, why) in [
        ("fn", "keyword"),
        ("match", "keyword"),
        ("true", "keyword"),
        ("self", "keyword"),
        ("", "empty"),
        ("1x", "not a valid name"),
        ("a b", "not a valid name"),
        ("x-y", "not a valid name"),
        ("x.y", "not a valid name"),
        ("\"x\"", "not a valid name"),
        ("_", "not a valid name"),
        ("Count", "capital"),
    ] {
        let err = c.rename(&main, count, bad).unwrap_err();
        let message = err["message"].as_str().unwrap();
        assert!(message.contains(why), "{bad:?}: {message}");
        assert_eq!(err["code"], -32803, "a refusal, not an invalid request");
    }
    // A type cannot lose its capital letter.
    let err = c
        .rename(&main, pos_of(RENAMING, "Point {"), "point")
        .unwrap_err();
    assert!(err["message"].as_str().unwrap().contains("capital"));
    // Nothing is edited when the name does not change.
    let same = c.rename(&main, count, "count").unwrap();
    assert!(same["changes"].is_null() || same["changes"] == json!({}));

    // Nowhere to rename: white space and a string.
    assert!(c.prepare_rename(&main, (3, 0)).is_err());
    let (l, col) = pos_of(RENAMING, "name of a point");
    assert!(c.prepare_rename(&main, (l, col + 2)).is_err());
    assert!(c.rename(&main, (l, col + 2), "other").is_err());
    c.shutdown();
}

#[test]
fn rename_refuses_the_prelude_the_standard_library_and_dependencies() {
    let dir = temp_dir("rename_outside");
    let dep = dir.join("dep");
    write(&dep, "colibri.toml", "[package]\nname = \"dep\"\n");
    write(
        &dep,
        "lib.colibri",
        "pub fn shout(s: str) -> str => s.to_upper()\n",
    );
    let app = dir.join("app");
    write(
        &app,
        "colibri.toml",
        "[package]\nname = \"app\"\n\n[dependencies]\ndep = { path = \"../dep\" }\n",
    );
    let text = "import math\nimport dep\n\nfn main() {\n    let xs: List[int] = [1, 2]\n    let word = \"a\"\n    print(\"{math.sqrt(4.0)} {xs.len()} {dep.shout(word)}\")\n    let n = xs.len() + 1\n    print(n)\n}\n";
    let main = write(&app, "main.colibri", text);
    let mut c = Client::start(Some(&app), Value::Null);
    c.open(&main, text);
    assert!(
        c.diags(&main).iter().all(|d| d["severity"] != 1),
        "{:?}",
        c.diags(&main)
    );
    for (needle, what) in [
        ("print(\"{math", "the prelude"),
        ("sqrt(4.0)", "the standard library"),
        ("List[int]", "the prelude type"),
        ("shout(", "a dependency"),
    ] {
        let at = pos_of(text, needle);
        let err = c.rename(&main, at, "other").unwrap_err();
        let message = err["message"].as_str().unwrap();
        assert!(
            message.contains("outside") || message.contains("not declared in this package"),
            "{what}: {message}"
        );
        assert!(c.prepare_rename(&main, at).is_err(), "{what}");
    }
    // A local of the same program still renames.
    let at = pos_of(text, "n = xs");
    assert!(c.rename(&main, at, "total").is_ok());
    c.shutdown();
}

#[test]
fn rename_refuses_a_name_that_clashes_and_a_program_it_cannot_follow() {
    let (dir, main, _) = renaming_project("rename_clash");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, RENAMING);
    // `q` is declared after `count` and before its uses in the string: `count` would be
    // captured by it.
    let err = renamed(&mut c, &main, "count = 3", 0, "q").unwrap_err();
    assert!(err.contains("break the program"), "{err}");
    // A clash that still type checks: the new name would capture the other variable's use.
    let text = "fn main() {\n    let a = 1\n    let b = 2\n    print(\"{a} {b}\")\n}\n";
    let small = dir.join("small.colibri");
    std::fs::write(&small, text).unwrap();
    c.open(&small, text);
    let err = c.rename(&small, pos_of(text, "a = 1"), "b").unwrap_err();
    let message = err["message"].as_str().unwrap();
    assert!(message.contains("clashes with another name"), "{message}");
    assert!(c.rename(&small, pos_of(text, "a = 1"), "c").is_ok());
    // Two functions of one name is an error.
    let err = renamed(&mut c, &main, "area(s", 0, "main").unwrap_err();
    assert!(
        err.contains("break") || err.contains("change what"),
        "{err}"
    );

    // A field cannot be renamed where a use of one could not be resolved.
    let text = "struct P { x: int }\n\nfn main() {\n    let p = P { x: 1 }\n    let w = unknown()\n    print(\"{p.x} {w.x}\")\n}\n";
    let file = dir.join("broken.colibri");
    std::fs::write(&file, text).unwrap();
    c.open(&file, text);
    let err = c.rename(&file, pos_of(text, "x: int"), "left").unwrap_err();
    let message = err["message"].as_str().unwrap();
    assert!(message.contains("could not be resolved"), "{message}");
    // Fix the program, and it renames.
    let fixed = text.replace("w.x", "p.x").replace("let w = unknown()", "");
    c.change(&file, &fixed);
    assert!(c.rename(&file, pos_of(&fixed, "x: int"), "left").is_ok());
    c.shutdown();
}

#[test]
fn rename_is_refused_while_a_file_of_the_package_has_a_syntax_error() {
    let dir = temp_dir("rename_syntax_error");
    write(&dir, "colibri.toml", "[package]\nname = \"demo\"\n");
    let broken = "pub fn helper(x: int) -> int => x + 1\npub fn other() -> int {\n    let a = helper(2) +\n    let b = helper(3)\n    return a + b + helper(4)\n}\nfn third() -> int {\n    return helper(5) )\n}\n";
    let util = write(&dir, "util.colibri", broken);
    let main_text = "import util\nfn main() {\n    print(util.helper(1))\n}\n";
    let main = write(&dir, "main.colibri", main_text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, main_text);
    let at = pos_of(main_text, "helper(1)");
    for err in [
        c.rename(&main, at, "assist").unwrap_err(),
        c.prepare_rename(&main, at).unwrap_err(),
    ] {
        let message = err["message"].as_str().unwrap();
        assert!(message.contains("util.colibri"), "{message}");
    }
    // References stay best effort.
    assert!(!c.references(&main, at, true).is_empty());
    // Fixing the file (an open buffer) makes it work again.
    let fixed = "pub fn helper(x: int) -> int => x + 1\npub fn other() -> int {\n    let a = helper(2)\n    let b = helper(3)\n    return a + b + helper(4)\n}\nfn third() -> int {\n    return helper(5)\n}\n";
    c.open(&util, fixed);
    let edit = c.rename(&main, at, "assist").expect("renames");
    let renamed = apply_edits(&edit, &util, fixed);
    assert_eq!(renamed.matches("assist").count(), 5, "{renamed}");
    assert!(!renamed.contains("helper"));
    c.shutdown();
}

#[test]
fn rename_is_refused_when_code_left_out_by_when_names_the_thing() {
    let dir = temp_dir("rename_when");
    write(&dir, "colibri.toml", "[package]\nname = \"demo\"\n");
    let util_text = "@when(debug)\npub fn helper(x: int) -> int => x + 1\n@when(!debug)\npub fn helper(x: int) -> int => x + 2\npub fn plain() -> int => 1\n";
    write(&dir, "util.colibri", util_text);
    let main_text = "import util\nfn main() {\n    print(util.helper(1))\n    let helper2 = util.plain()\n    print(helper2)\n}\n";
    let main = write(&dir, "main.colibri", main_text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, main_text);
    let at = pos_of(main_text, "helper(1)");
    for err in [
        c.rename(&main, at, "assist").unwrap_err(),
        c.prepare_rename(&main, at).unwrap_err(),
    ] {
        let message = err["message"].as_str().unwrap();
        assert!(
            message.contains("util.colibri") && message.contains("@when(!debug)"),
            "{message}"
        );
    }
    // A name that no left-out item mentions (as a whole word) still renames.
    assert!(
        c.rename(&main, pos_of(main_text, "plain()"), "simple")
            .is_ok()
    );
    assert!(
        c.rename(&main, pos_of(main_text, "helper2 ="), "h3")
            .is_ok()
    );
    c.shutdown();
}

#[test]
fn rename_is_refused_when_a_left_out_impl_test_or_wildcard_names_the_thing() {
    let never = "@when(os == \"linux\" && os == \"macos\")";
    for (name, extra) in [
        (
            "impl",
            "pub struct P { pub x: int }\nIMPL impl P { pub fn get(self) -> int => helper(self.x) }\n",
        ),
        ("test", "TEST test \"t\" { assert(helper(1) == 2) }\n"),
        ("wild", "WILD let _ = helper(1)\n"),
    ] {
        let dir = temp_dir(&format!("rename_when_{name}"));
        write(&dir, "colibri.toml", "[package]\nname = \"demo\"\n");
        let util_text = format!(
            "pub fn helper(x: int) -> int => x + 1\n{}",
            extra
                .replace("IMPL", never)
                .replace("TEST", never)
                .replace("WILD", never)
        );
        write(&dir, "util.colibri", &util_text);
        let main_text = "import util\nfn main() {\n    print(util.helper(1))\n}\n";
        let main = write(&dir, "main.colibri", main_text);
        let mut c = Client::start(Some(&dir), Value::Null);
        c.open(&main, main_text);
        let at = pos_of(main_text, "helper(1)");
        for err in [
            c.rename(&main, at, "assist").unwrap_err(),
            c.prepare_rename(&main, at).unwrap_err(),
        ] {
            let message = err["message"].as_str().unwrap();
            assert!(
                message.contains("util.colibri") && message.contains("@when("),
                "{name}: {message}"
            );
        }
        c.shutdown();
    }
}

#[test]
fn references_and_rename_cover_every_module_of_the_package() {
    let dir = temp_dir("package_wide");
    write(&dir, "colibri.toml", "[package]\nname = \"demo\"\n");
    let main_text = "import util\nfn main() {\n    print(util.f(1))\n}\n";
    let util_text = "pub fn f(x: int) -> int => x\n";
    let extra_text = "import util\npub fn g() -> int => util.f(2)\n";
    let deep_text = "import util\npub fn h() -> int => util.f(3)\n";
    // A script: top-level statements, imported by nothing.
    let script_text = "import util\nprint(util.f(4))\n";
    let main = write(&dir, "main.colibri", main_text);
    let util = write(&dir, "util.colibri", util_text);
    let extra = write(&dir, "extra.colibri", extra_text);
    let deep = write(&dir, "sub/deep.colibri", deep_text);
    let script = write(&dir, "tool.colibri", script_text);
    let all = [
        (&main, main_text),
        (&util, util_text),
        (&extra, extra_text),
        (&deep, deep_text),
        (&script, script_text),
    ];
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, main_text);
    c.open(&extra, extra_text);
    // From the entry, and from a module the entry does not import: the same answers.
    let want = 5;
    assert_eq!(
        c.references(&main, pos_of(main_text, "f(1)"), true).len(),
        want
    );
    assert_eq!(
        c.references(&extra, pos_of(extra_text, "f(2)"), true).len(),
        want
    );
    for (from, text, needle) in [(&main, main_text, "f(1)"), (&extra, extra_text, "f(2)")] {
        let edit = c.rename(from, pos_of(text, needle), "g2").expect("renames");
        for (path, old) in all {
            let new = apply_edits(&edit, path, old);
            assert!(!new.contains("f("), "{}: {new}", path.display());
            assert_eq!(new.matches("g2").count(), 1, "{}: {new}", path.display());
        }
    }
    // A syntax error in a module the entry does not import refuses the rename too.
    c.change(&extra, "import util\npub fn g() -> int => util.f(2) )\n");
    let err = c
        .rename(&main, pos_of(main_text, "f(1)"), "g2")
        .unwrap_err();
    assert!(err["message"].as_str().unwrap().contains("extra.colibri"));
    c.shutdown();
}

#[test]
fn rename_is_refused_when_it_fixes_one_error_and_adds_another() {
    let dir = temp_dir("rename_error_swap");
    // One type error. Renaming `a` to `b` makes `b` mean the integer from then on: the error
    // at `d` goes, and `g` gets one. The number of errors is the same.
    let text = "fn main() {\n    let b = \"x\"\n    let a = 1\n    let d: int = b\n    let g: str = b\n    print(\"{a} {d} {g}\")\n}\n";
    let file = write(&dir, "swap.colibri", text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, text);
    assert_eq!(
        c.diags(&file).iter().filter(|d| d["severity"] == 1).count(),
        1
    );
    let err = c.rename(&file, pos_of(text, "a = 1"), "b").unwrap_err();
    let message = err["message"].as_str().unwrap();
    assert!(message.contains("break the program"), "{message}");
    c.shutdown();
}

#[test]
fn completion_tells_two_types_that_print_alike_apart() {
    let dir = temp_dir("complete_alike");
    write(
        &dir,
        "other.colibri",
        "pub struct P { pub theirs: int }\npub fn make() -> P => P { theirs: 1 }\n",
    );
    let text = "import other\nstruct P { mine: int }\nfn main() {\n    let t = other.make()\n    let a = P { mine: 1 }\n    print(\"{t.theirs} {a.mine}\")\n    a.\n}\n";
    let file = write(&dir, "main.colibri", text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, text);
    let items = c.complete_after(&file, text, "    a.");
    let names = labels(&items);
    assert!(names.contains(&"mine"), "{names:?}");
    assert!(!names.contains(&"theirs"), "{names:?}");
    // The other type's own value still has the other type's members.
    let text = text.replace("    a.\n", "    t.\n");
    c.change(&file, &text);
    let items = c.complete_after(&file, &text, "    t.");
    let names = labels(&items);
    assert!(names.contains(&"theirs") && !names.contains(&"mine"));

    // Two type parameters named `T`: the impl's has no bounds, the function's is a `Shape`.
    let text = "interface Shape { fn area(self) -> float }\nstruct Box[T] { v: T }\nimpl[T] Box[T] {\n    fn get(self) -> T => self.v\n}\nfn one[T: Shape](t: T) -> float {\n    t.\n    return 0.0\n}\n";
    let generic = write(&dir, "generic.colibri", text);
    c.open(&generic, text);
    let items = c.complete_after(&generic, text, "    t.");
    let names = labels(&items);
    assert!(names.contains(&"area"), "{names:?}");
    c.shutdown();
}

#[test]
fn completion_from_a_stale_analysis_ignores_a_shadowed_binding() {
    let dir = temp_dir("complete_shadow");
    let file = dir.join("a.colibri");
    let good = "struct A { ax: int }\nstruct B { by: int }\nfn main() {\n    let p = A { ax: 1 }\n    print(\"{p.ax}\")\n}\n";
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, good);
    assert!(c.diags(&file).is_empty());
    // Still the binding it was, while the file does not check: `A`'s members.
    let typing = good.replace("\")\n}\n", "\")\n    p.\n    let = (\n}\n");
    assert_ne!(typing, good);
    c.change(&file, &typing);
    let items = c.complete_after(&file, &typing, "    p.");
    assert!(labels(&items).contains(&"ax"), "{:?}", labels(&items));
    // A newer `let p` in between: nothing, rather than `A`'s members.
    let typing = good.replace(
        "\")\n}\n",
        "\")\n    let p = B { by: 2 }\n    p.\n    let = (\n}\n",
    );
    c.change(&file, &typing);
    assert!(!c.diags(&file).is_empty());
    let items = c.complete_after(&file, &typing, "    p.");
    assert!(items.is_empty(), "{:?}", labels(&items));
    c.shutdown();
}

#[test]
fn completion_after_a_parenthesised_receiver_and_a_raw_string() {
    let dir = temp_dir("complete_paren");
    let file = dir.join("a.colibri");
    let text = "struct P { x: int }\nfn main() {\n    let p = P { x: 1 }\n    print(\"{p.x}\")\n    (p).\n    let r = r#\"a\"#\n}\n";
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, text);
    let items = c.complete_after(&file, text, "(p).");
    assert!(labels(&items).contains(&"x"), "{:?}", labels(&items));
    // Right after a finished raw string, names are offered again.
    let text = "fn main() {\n    let r = r#\"a\"#\n    let s = r#\"b\"#\n}\n";
    c.change(&file, text);
    let items = c.complete_after(&file, text, "r#\"b\"#");
    assert!(labels(&items).contains(&"print"), "{:?}", labels(&items));
    c.shutdown();
}

#[test]
fn a_folder_of_scripts_is_one_package_for_references_and_rename() {
    let dir = temp_dir("implicit_package");
    let helpers_text = "pub fn f(x: int) -> int => x\n";
    let a_text = "import helpers\nprint(helpers.f(1))\n";
    let b_text = "import helpers\nprint(helpers.f(2))\n";
    let helpers = write(&dir, "helpers.colibri", helpers_text);
    let a = write(&dir, "a.colibri", a_text);
    let b = write(&dir, "b.colibri", b_text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&a, a_text);
    let at = pos_of(a_text, "f(1)");
    assert_eq!(c.references(&a, at, true).len(), 3);
    assert!(c.prepare_rename(&a, at).is_ok());
    let edit = c.rename(&a, at, "g").expect("renames");
    for (path, old) in [(&helpers, helpers_text), (&a, a_text), (&b, b_text)] {
        let new = apply_edits(&edit, path, old);
        assert!(!new.contains("f("), "{}: {new}", path.display());
        assert_eq!(new.matches('g').count(), 1, "{}: {new}", path.display());
    }
    // A syntax error in the other script refuses it.
    c.change(&b, "import helpers\nprint(helpers.f(2) ))\n");
    for err in [
        c.rename(&a, at, "g").unwrap_err(),
        c.prepare_rename(&a, at).unwrap_err(),
    ] {
        assert!(err["message"].as_str().unwrap().contains("b.colibri"));
    }
    // A file in a subfolder that nothing imports is a script of its own, with its own folder
    // as the root: it is read, and nothing there uses the name.
    c.change(&b, b_text);
    let lost_text = "pub fn h() -> int => 1\n";
    let lost = write(&dir, "sub/lost.colibri", lost_text);
    let edit = c.rename(&a, at, "g").expect("renames");
    assert!(edit["changes"][uri(&lost)].is_null(), "{edit}");
    assert!(!apply_edits(&edit, &helpers, helpers_text).contains("f("));
    // A syntax error in it refuses the rename, naming the file.
    write(&dir, "sub/lost.colibri", "pub fn h( -> int => 1\n");
    let err = c.rename(&a, at, "g").unwrap_err();
    assert!(err["message"].as_str().unwrap().contains("lost.colibri"));
    c.shutdown();
}

#[test]
fn hover_names_the_module_of_a_module_enum() {
    let src = "import fs\n\nfn main() {\n    let kind: fs.Error = fs.Error.NotFound\n    print(kind)\n}\n";
    let dir = temp_dir("hover_module_enum");
    let file = dir.join("a.colibri");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, src);
    assert!(c.diags(&file).is_empty(), "{:?}", c.diags(&file));
    // `kind: fs.Error`, not the bare `Error` that `http.Error` and the prelude share.
    let (l, col) = pos_of(src, "kind)");
    assert_eq!(
        hover_text(&c.hover(&file, l, col)),
        "```colibri\nkind: fs.Error\n```"
    );
    c.shutdown();
}

#[test]
fn hover_names_the_module_of_a_host_class_and_a_host_struct() {
    let src = "import process\nimport fs\n\nfn main() {\n    let stat: fs.Stat = fs.stat(\".\").expect(\"stat\")\n    let child: process.Child? = none\n    print(stat)\n    print(child)\n}\n";
    let dir = temp_dir("hover_module_types");
    let file = dir.join("a.colibri");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, src);
    assert!(c.diags(&file).is_empty(), "{:?}", c.diags(&file));
    let (l, col) = pos_of(src, "stat)");
    assert_eq!(
        hover_text(&c.hover(&file, l, col)),
        "```colibri\nstat: fs.Stat\n```"
    );
    let (l, col) = pos_of(src, "child)");
    assert_eq!(
        hover_text(&c.hover(&file, l, col)),
        "```colibri\nchild: process.Child?\n```"
    );
    c.shutdown();
}

#[test]
fn the_language_server_knows_the_term_module() {
    let src = "import term\n\nfn main() {\n    let guard = term.raw().expect(\"raw mode\")\n    let event = term.read_event().expect(\"an event\")\n    match event {\n        .Key(key) => print(key.code)\n        _ => {}\n    }\n    guard.restore()\n    HERE\n}\n";
    let dir = temp_dir("term_module");
    let file = dir.join("a.colibri");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, &src.replace("HERE", ""));
    assert!(c.diags(&file).is_empty(), "{:?}", c.diags(&file));
    let (l, col) = pos_of(src, "event {");
    assert_eq!(
        hover_text(&c.hover(&file, l, col)),
        "```colibri\nevent: term.Event\n```"
    );
    let typing = src.replace("HERE", "term.");
    c.change(&file, &typing);
    let items = c.complete_after(&file, &typing, "    term.");
    let names = labels(&items);
    for want in [
        "is_tty",
        "size",
        "raw",
        "read_event",
        "query",
        "hand_over",
        "suspend",
        "is_foreground",
        "discard_input",
        "enable_paste",
        "disable_paste",
        "enable_focus",
        "disable_focus",
        "enable_kitty_keys",
        "disable_kitty_keys",
        "Stream",
        "Event",
        "Key",
        "KeyCode",
        "Raw",
        "Reply",
        "Error",
    ] {
        assert!(names.contains(&want), "{want} missing from {names:?}");
    }
    c.shutdown();
}

// ---- references and rename across folders ----

/// The text of `path` after the edit, or the old text if the edit does not touch it.
fn edited(edit: &Value, path: &Path, old: &str) -> String {
    apply_edits(edit, path, old)
}

fn message(err: &Value) -> String {
    err["message"].as_str().unwrap_or_default().to_string()
}

#[test]
fn a_rename_from_a_subfolder_module_reaches_the_importer_in_the_parent_folder() {
    let dir = temp_dir("rename_from_subfolder");
    let main_text = "import sub.foo\nprint(foo.f(1))\n";
    let foo_text = "pub fn f(x: int) -> int => x\n";
    let main = write(&dir, "main.colibri", main_text);
    let foo = write(&dir, "sub/foo.colibri", foo_text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&foo, foo_text);
    let at = pos_of(foo_text, "f(x");
    let refs = c.references(&foo, at, true);
    assert_eq!(refs.len(), 2, "{refs:?}");
    assert!(c.prepare_rename(&foo, at).is_ok());
    let edit = c.rename(&foo, at, "g").expect("renames");
    assert_eq!(
        edited(&edit, &foo, foo_text),
        "pub fn g(x: int) -> int => x\n"
    );
    assert_eq!(
        edited(&edit, &main, main_text),
        "import sub.foo\nprint(foo.g(1))\n"
    );
    // Applied to the files, every way of running them still checks.
    assert_eq!(check_reading(&main), Ok(()));
    apply_to_disk(&edit);
    assert_eq!(check_reading(&main), Ok(()));
    assert_eq!(check_reading(&foo), Ok(()));
    std::fs::write(&main, main_text).unwrap();
    std::fs::write(&foo, foo_text).unwrap();
    // The same from the importer.
    c.open(&main, main_text);
    let edit = c
        .rename(&main, pos_of(main_text, "f(1"), "g")
        .expect("renames");
    assert_eq!(
        edited(&edit, &main, main_text),
        "import sub.foo\nprint(foo.g(1))\n"
    );
    assert_eq!(
        edited(&edit, &foo, foo_text),
        "pub fn g(x: int) -> int => x\n"
    );
    c.shutdown();
}

#[test]
fn a_subfolder_with_its_own_main_does_not_hide_the_importer_above_it() {
    let dir = temp_dir("rename_from_subfolder_main");
    let main_text = "import sub.foo\nprint(foo.f(1))\n";
    let foo_text = "pub fn f(x: int) -> int => x\n";
    let inner_text = "import foo\nprint(foo.f(2))\n";
    let main = write(&dir, "main.colibri", main_text);
    let foo = write(&dir, "sub/foo.colibri", foo_text);
    let inner = write(&dir, "sub/main.colibri", inner_text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&foo, foo_text);
    let edit = c
        .rename(&foo, pos_of(foo_text, "f(x"), "g")
        .expect("renames");
    assert_eq!(
        edited(&edit, &foo, foo_text),
        "pub fn g(x: int) -> int => x\n"
    );
    assert_eq!(
        edited(&edit, &inner, inner_text),
        "import foo\nprint(foo.g(2))\n"
    );
    assert_eq!(
        edited(&edit, &main, main_text),
        "import sub.foo\nprint(foo.g(1))\n"
    );
    c.shutdown();
}

#[test]
fn without_a_workspace_folder_the_scripts_above_are_found_too() {
    let dir = temp_dir("rename_no_workspace");
    let main_text = "import sub.foo\nprint(foo.f(1))\n";
    let foo_text = "pub fn f(x: int) -> int => x\n";
    let main = write(&dir, "main.colibri", main_text);
    let foo = write(&dir, "sub/foo.colibri", foo_text);
    let mut c = Client::start(None, Value::Null);
    c.open(&foo, foo_text);
    let edit = c
        .rename(&foo, pos_of(foo_text, "f(x"), "g")
        .expect("renames");
    assert_eq!(
        edited(&edit, &main, main_text),
        "import sub.foo\nprint(foo.g(1))\n"
    );
    c.shutdown();
}

#[test]
fn an_unrelated_script_in_a_subfolder_does_not_block_a_rename() {
    let dir = temp_dir("rename_unrelated_sub");
    let a_text = "fn helper() -> int => 1\nfn main() {\n    let v = helper()\n    print(v)\n}\n";
    let a = write(&dir, "a.colibri", a_text);
    let old = write(&dir, "old/x.colibri", "print(1)\n");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&a, a_text);
    let refs = c.references(&a, pos_of(a_text, "v ="), true);
    assert_eq!(refs.len(), 2, "{refs:?}");
    let edit = c
        .rename(&a, pos_of(a_text, "v ="), "w")
        .expect("renames a local");
    assert_eq!(
        edited(&edit, &a, a_text),
        "fn helper() -> int => 1\nfn main() {\n    let w = helper()\n    print(w)\n}\n"
    );
    let edit = c
        .rename(&a, pos_of(a_text, "helper"), "h")
        .expect("renames");
    assert!(edited(&edit, &a, a_text).contains("fn h()"));
    assert!(edit["changes"][uri(&old)].is_null());
    // A syntax error in another file does not matter to a local, only to what others can use.
    write(&dir, "old/x.colibri", "print((\n");
    let edit = c
        .rename(&a, pos_of(a_text, "v ="), "w")
        .expect("renames a local");
    assert!(edited(&edit, &a, a_text).contains("let w"));
    let err = c.rename(&a, pos_of(a_text, "helper"), "h").unwrap_err();
    assert!(message(&err).contains("x.colibri"), "{err}");
    // A syntax error in the file itself does.
    let broken = format!("{a_text}fn other() {{\n    print(1 ))\n}}\n");
    c.change(&a, &broken);
    let err = c.rename(&a, pos_of(&broken, "v ="), "w").unwrap_err();
    assert!(message(&err).contains("a.colibri"), "{err}");
    c.shutdown();
}

#[test]
fn a_library_with_tests_and_examples_can_be_renamed() {
    let dir = temp_dir("rename_library");
    write(&dir, "colibri.toml", "[package]\nname = \"demo\"\n");
    let lib_text = "pub fn f(x: int) -> int => x\n";
    let lib = write(&dir, "lib.colibri", lib_text);
    write(&dir, "inner/x.colibri", "pub fn g() -> int => 1\n");
    let y_text = "import x\nprint(x.g())\n";
    let y = write(&dir, "inner/y.colibri", y_text);
    let t_text = "import lib\nprint(lib.f(1))\n";
    let t = write(&dir, "tools/t.colibri", t_text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&lib, lib_text);
    let at = pos_of(lib_text, "f(x");
    // `tools/t.colibri` is a module of the package, as `colibri check` reads it (the package is
    // read from its `lib.colibri`): its `import lib` is the package's own `lib.colibri`.
    assert_eq!(c.references(&lib, at, true).len(), 2);
    let edit = c.rename(&lib, at, "h").expect("renames");
    assert_eq!(
        edited(&edit, &lib, lib_text),
        "pub fn h(x: int) -> int => x\n"
    );
    assert_eq!(edited(&edit, &t, t_text), "import lib\nprint(lib.h(1))\n");
    // A file that imports a sibling of its own folder is read with that folder as the root.
    let x = dir.join("inner/x.colibri");
    let x_text = "pub fn g() -> int => 1\n";
    c.open(&x, x_text);
    let edit = c.rename(&x, pos_of(x_text, "g()"), "k").expect("renames");
    assert_eq!(edited(&edit, &x, x_text), "pub fn k() -> int => 1\n");
    assert_eq!(edited(&edit, &y, y_text), "import x\nprint(x.k())\n");
    c.shutdown();
}

#[test]
fn locals_do_not_need_the_package_and_ignore_the_file_cap() {
    let dir = temp_dir("rename_file_cap");
    let a_text = "fn f() -> int => 1\nfn main() {\n    let v = f()\n    print(v)\n}\n";
    let a = write(&dir, "a.colibri", a_text);
    for i in 0..2001 {
        write(&dir, &format!("many/f{i}.colibri"), "print(1)\n");
    }
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&a, a_text);
    assert_eq!(c.references(&a, pos_of(a_text, "v ="), true).len(), 2);
    assert!(c.rename(&a, pos_of(a_text, "v ="), "w").is_ok());
    let err = c.rename(&a, pos_of(a_text, "f() ->"), "g").unwrap_err();
    assert!(message(&err).contains("2000"), "{err}");
    c.shutdown();
}

#[test]
fn errors_that_drop_no_code_do_not_block_a_rename() {
    let dir = temp_dir("rename_load_errors");
    let text = "import nonexist\nfn mine() -> int => 1\nfn main() {\n    let v = mine()\n    print(v)\n}\n";
    let a = write(&dir, "a.colibri", text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&a, text);
    let edit = c
        .rename(&a, pos_of(text, "v ="), "w")
        .expect("renames a local");
    assert!(edited(&edit, &a, text).contains("let w = mine()"));
    let edit = c
        .rename(&a, pos_of(text, "mine() ->"), "yours")
        .expect("renames");
    assert_eq!(
        edited(&edit, &a, text),
        "import nonexist\nfn yours() -> int => 1\nfn main() {\n    let v = yours()\n    print(v)\n}\n"
    );
    c.shutdown();

    // A git dependency that is not fetched.
    let dir = temp_dir("rename_missing_git");
    write(
        &dir,
        "colibri.toml",
        "[package]\nname = \"demo\"\n\n[dependencies]\na = { git = \"https://example.invalid/a.git\", rev = \"abc\" }\n",
    );
    let main_text = "import a\nfn mine() -> int => 1\nfn main() {\n    print(mine())\n}\n";
    let main = write(&dir, "main.colibri", main_text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, main_text);
    let edit = c
        .rename(&main, pos_of(main_text, "mine()"), "yours")
        .expect("renames");
    assert_eq!(
        edited(&edit, &main, main_text),
        "import a\nfn yours() -> int => 1\nfn main() {\n    print(yours())\n}\n"
    );
    c.shutdown();
}

#[test]
fn an_import_that_matches_two_modules_refuses_a_rename() {
    let dir = temp_dir("rename_ambiguous");
    let dep = temp_dir("rename_ambiguous_dep");
    write(&dep, "colibri.toml", "[package]\nname = \"foo\"\n");
    write(&dep, "lib.colibri", "pub fn z() -> int => 1\n");
    write(
        &dir,
        "colibri.toml",
        &format!(
            "[package]\nname = \"demo\"\n\n[dependencies]\nfoo = {{ path = \"{}\" }}\n",
            slashes(&dep)
        ),
    );
    write(&dir, "foo.colibri", "pub fn mine() -> int => 1\n");
    let main_text = "import foo\nprint(foo.mine())\n";
    let main = write(&dir, "main.colibri", main_text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, main_text);
    let err = c
        .rename(&main, pos_of(main_text, "mine"), "yours")
        .unwrap_err();
    assert!(message(&err).contains("main.colibri"), "{err}");
    assert!(message(&err).contains("more than one module"), "{err}");
    c.shutdown();
}

#[test]
fn a_rename_reaches_the_packages_of_the_workspace_that_depend_on_it() {
    let dir = temp_dir("rename_dependents");
    write(
        &dir,
        "app/colibri.toml",
        "[package]\nname = \"app\"\n\n[dependencies]\nlibr = { path = \"../libr\" }\n",
    );
    let use_text = "import libr\nfn main() {\n    print(libr.f(1))\n}\n";
    let app = write(&dir, "app/main.colibri", use_text);
    write(&dir, "libr/colibri.toml", "[package]\nname = \"libr\"\n");
    let lib_text =
        "pub fn f(x: int) -> int => x\nfn private() -> int => 1\nfn user() -> int => private()\n";
    let lib = write(&dir, "libr/lib.colibri", lib_text);
    // A third package that depends on the second one only through the first.
    write(
        &dir,
        "top/colibri.toml",
        "[package]\nname = \"top\"\n\n[dependencies]\napp = { path = \"../app\" }\n",
    );
    write(&dir, "top/main.colibri", "import app\nfn main() {\n}\n");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&lib, lib_text);
    let at = pos_of(lib_text, "f(x");
    let refs = c.references(&lib, at, true);
    assert_eq!(refs.len(), 2, "{refs:?}");
    let edit = c.rename(&lib, at, "g").expect("renames");
    assert!(edited(&edit, &lib, lib_text).starts_with("pub fn g("));
    assert_eq!(
        edited(&edit, &app, use_text),
        "import libr\nfn main() {\n    print(libr.g(1))\n}\n"
    );
    // From the package that uses it, the item is a dependency's: not renamed there.
    c.open(&app, use_text);
    let err = c.rename(&app, pos_of(use_text, "f(1"), "g").unwrap_err();
    assert!(message(&err).contains("dependency"), "{err}");
    // A syntax error in a package that depends on this one refuses the rename.
    c.change(
        &app,
        "import libr\nfn main() {\n    print(libr.f(1) ))\n}\n",
    );
    let err = c.rename(&lib, at, "g").unwrap_err();
    assert!(message(&err).contains("main.colibri"), "{err}");
    c.shutdown();
}

#[test]
fn a_workspace_too_big_to_search_refuses_to_rename_what_other_packages_can_name() {
    let dir = temp_dir("rename_big_workspace");
    write(&dir, "p/colibri.toml", "[package]\nname = \"p\"\n");
    let lib_text = "pub fn f(x: int) -> int => x\nfn hidden() -> int => 1\nprint(hidden())\n";
    let lib = write(&dir, "p/lib.colibri", lib_text);
    for i in 0..5100 {
        std::fs::create_dir_all(dir.join(format!("many/d{i}"))).unwrap();
    }
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&lib, lib_text);
    let err = c.rename(&lib, pos_of(lib_text, "f(x"), "g").unwrap_err();
    assert!(message(&err).contains("depend on this one"), "{err}");
    // What no other package can name is still renamed.
    assert!(
        c.rename(&lib, pos_of(lib_text, "hidden()"), "secret")
            .is_ok()
    );
    c.shutdown();
}

// ---- completion and hover on qualified type paths ----

#[test]
fn completion_after_a_qualified_type_path_and_in_a_type_position() {
    let dir = temp_dir("complete_qualified");
    write(&dir, "colibri.toml", "[package]\nname = \"demo\"\n");
    write(
        &dir,
        "util.colibri",
        "pub enum Color {\n    Red\n    Green\n}\n\nimpl Color {\n    pub fn parse(s: str) -> Color => Color.Red\n}\n\npub struct Box { v: int }\npub fn double(x: int) -> int => x * 2\nenum Hidden {\n    A\n}\n",
    );
    let template =
        "import fs\nimport util\n\nfn show(kind: fs.Error, c: util.Color) {\n    HERE\n}\n";
    let main = write(&dir, "main.colibri", template);
    let mut c = Client::start(Some(&dir), Value::Null);
    let typing = |what: &str| template.replace("HERE", what);
    c.open(&main, &typing("print(1)"));

    // The variants of a module's enum after `module.Type.`.
    let text = typing("let k = fs.Error.");
    c.change(&main, &text);
    let items = c.complete_after(&main, &text, "fs.Error.");
    let names = labels(&items);
    assert!(names.contains(&"NotFound"), "{names:?}");
    assert!(names.len() > 1, "{names:?}");

    // And of a user module's enum, with its associated functions but not its methods.
    let text = typing("let k = util.Color.");
    c.change(&main, &text);
    let items = c.complete_after(&main, &text, "util.Color.");
    let names = labels(&items);
    for want in ["Red", "Green", "parse"] {
        assert!(names.contains(&want), "{want} missing from {names:?}");
    }
    assert_eq!(names.len(), 3, "{names:?}");

    // Inside a `match`, at the start of an arm.
    let text = typing("match kind {\n        fs.Error.\n    }");
    c.change(&main, &text);
    let items = c.complete_after(&main, &text, "fs.Error.");
    assert!(labels(&items).contains(&"NotFound"), "{:?}", labels(&items));
    let text = typing("match c {\n        util.Color.\n    }");
    c.change(&main, &text);
    let items = c.complete_after(&main, &text, "util.Color.");
    let names = labels(&items);
    assert!(
        names.contains(&"Red") && names.contains(&"Green"),
        "{names:?}"
    );
    assert_eq!(
        names.iter().filter(|n| **n == "Red").count(),
        1,
        "no duplicates: {names:?}"
    );

    // A type that is not `pub` is offered inside its package, and not from another one.
    let text = typing("let k = util.Hidden.");
    c.change(&main, &text);
    let items = c.complete_after(&main, &text, "util.Hidden.");
    assert_eq!(labels(&items), ["A"]);
    write(
        &dir,
        "other/colibri.toml",
        "[package]\nname = \"other\"\n\n[dependencies]\ndemo = { path = \"..\" }\n",
    );
    let other_text = "import demo.util\n\nfn f() {\n    let k = util.Hidden.\n}\n";
    let other = write(&dir, "other/main.colibri", other_text);
    c.open(&other, other_text);
    let items = c.complete_after(&other, other_text, "util.Hidden.");
    assert!(items.is_empty(), "{:?}", labels(&items));

    // A type position offers the module's types, not its functions.
    let text = typing("let e: util.");
    c.change(&main, &text);
    let items = c.complete_after(&main, &text, "let e: util.");
    let names = labels(&items);
    assert!(
        names.contains(&"Color") && names.contains(&"Box"),
        "{names:?}"
    );
    assert!(!names.contains(&"double"), "{names:?}");
    let text = typing("let e: fs.");
    c.change(&main, &text);
    let items = c.complete_after(&main, &text, "let e: fs.");
    let names = labels(&items);
    assert!(
        names.contains(&"Error") && names.contains(&"Stat"),
        "{names:?}"
    );
    assert!(!names.contains(&"stat"), "{names:?}");
    // An expression position still offers both.
    let text = typing("let e = util.");
    c.change(&main, &text);
    let items = c.complete_after(&main, &text, "let e = util.");
    assert!(labels(&items).contains(&"double"));
    c.shutdown();
}

#[test]
fn hover_on_a_qualified_type_name_shows_the_enum() {
    let src = "import fs\nimport util\n\nfn main() {\n    let kind: fs.Error = fs.Error.NotFound\n    let c: util.Color = util.Color.Red\n    print(kind)\n    print(c)\n}\n";
    let dir = temp_dir("hover_qualified_type");
    write(&dir, "util.colibri", "pub enum Color {\n    Red\n}\n");
    let file = dir.join("a.colibri");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, src);
    assert!(c.diags(&file).is_empty(), "{:?}", c.diags(&file));
    let shown = |c: &mut Client, needle: &str| {
        let (l, col) = pos_of(src, needle);
        hover_text(&c.hover(&file, l, col))
    };
    // In an annotation and in an expression.
    assert_eq!(shown(&mut c, "Error ="), "```colibri\nfs.Error\n```");
    assert_eq!(shown(&mut c, "Error.NotFound"), "```colibri\nfs.Error\n```");
    assert_eq!(shown(&mut c, "Color ="), "```colibri\nenum Color\n```");
    assert_eq!(shown(&mut c, "Color.Red"), "```colibri\nColor\n```");
    c.shutdown();
}

#[test]
fn completion_decides_a_type_position_from_the_syntax_around_the_cursor() {
    let dir = temp_dir("complete_type_position");
    write(&dir, "colibri.toml", "[package]\nname = \"demo\"\n");
    write(
        &dir,
        "util.colibri",
        "pub struct Q { a: int }\npub fn f(level: int) -> int => level\npub fn make() -> int => 1\n",
    );
    let template = "import util\n\nstruct S {\n    a: int\n}\n\nfn show(p: int) {\n    HERE\n}\n";
    let main = write(&dir, "main.colibri", template);
    let mut c = Client::start(Some(&dir), Value::Null);
    let typing = |what: &str| template.replace("HERE", what);
    c.open(&main, &typing("print(1)"));
    // An expression after a `:` that is not a binding's own annotation: functions are offered.
    for (what, at) in [
        ("let q = util.Q { a: util.", "a: util."),
        ("let r = util.f(level: util.", "level: util."),
        ("let m = {\"a\": util.", "\"a\": util."),
    ] {
        let text = typing(what);
        c.change(&main, &text);
        let items = c.complete_after(&main, &text, at);
        let names = labels(&items);
        assert!(names.contains(&"make"), "{what}: {names:?}");
        assert!(names.contains(&"Q"), "{what}: {names:?}");
    }
    // A type position: only types.
    for what in [
        "let x: util.",
        "let mut x : util.",
        "fn inner(a: int, b: util.",
        "let r = 1 -> util.",
    ] {
        let text = typing(what);
        c.change(&main, &text);
        let at = what.rsplit_once(' ').map_or(what, |(_, last)| last);
        let items = c.complete_after(&main, &text, at);
        let names = labels(&items);
        if what.contains("let r") {
            continue;
        }
        assert!(names.contains(&"Q"), "{what}: {names:?}");
        assert!(!names.contains(&"make"), "{what}: {names:?}");
    }
    // A field of a struct declaration.
    let text = "import util\n\nstruct T {\n    a: int\n    b: util.\n}\n";
    c.change(&main, text);
    let items = c.complete_after(&main, text, "b: util.");
    assert!(!labels(&items).contains(&"make"), "{:?}", labels(&items));
    assert!(labels(&items).contains(&"Q"), "{:?}", labels(&items));
    c.shutdown();
}

#[test]
fn completion_after_a_type_hides_what_another_package_may_not_call() {
    let dir = temp_dir("complete_private_members");
    write(&dir, "colibri.toml", "[package]\nname = \"demo\"\n");
    write(
        &dir,
        "util.colibri",
        "pub struct P { v: int }\n\nimpl P {\n    pub fn new() -> P => P { v: 1 }\n    fn secret() -> P => P { v: 2 }\n}\n",
    );
    let main_text = "import util\n\nfn f() {\n    let k = util.P.\n}\n";
    let main = write(&dir, "main.colibri", main_text);
    write(
        &dir,
        "other/colibri.toml",
        "[package]\nname = \"other\"\n\n[dependencies]\ndemo = { path = \"..\" }\n",
    );
    let other = write(
        &dir,
        "other/main.colibri",
        &main_text
            .replace("util", "demo.util")
            .replace("demo.util.P", "util.P"),
    );
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, main_text);
    let items = c.complete_after(&main, main_text, "util.P.");
    let names = labels(&items);
    assert!(
        names.contains(&"new") && names.contains(&"secret"),
        "{names:?}"
    );
    let other_text = "import demo.util\n\nfn f() {\n    let k = util.P.\n}\n";
    c.open(&other, other_text);
    let items = c.complete_after(&other, other_text, "util.P.");
    let names = labels(&items);
    assert_eq!(names, ["new"], "{names:?}");
    c.shutdown();
}

#[test]
fn completion_after_a_host_class_offers_its_functions_without_a_receiver() {
    let dir = temp_dir("complete_host_class");
    let text = "import json\n\nfn f() {\n    let v = json.Value.\n}\n";
    let main = write(&dir, "a.colibri", text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, text);
    let items = c.complete_after(&main, text, "json.Value.");
    let names = labels(&items);
    for want in ["str", "int", "null"] {
        assert!(names.contains(&want), "{want} missing from {names:?}");
    }
    assert!(
        !names.contains(&"kind"),
        "methods need a receiver: {names:?}"
    );
    c.shutdown();
}

// ---- every way a file is read ----

/// `Ok` if the program at `path` (a script file, or a package folder with all its modules)
/// checks, else the first error.
fn check_reading(path: &Path) -> Result<(), String> {
    let config = colibri_runtime::CheckConfig::default();
    let report = if path.is_dir() {
        colibri_runtime::check_package_all_with(path, &config)
    } else {
        colibri_runtime::check_file_with(path, &config)
    };
    match report {
        Ok(r) => match r.diagnostics.iter().find(|d| d.is_error()) {
            Some(d) => Err(d.message.clone()),
            None => Ok(()),
        },
        Err(e) => Err(e.to_string()),
    }
}

/// Writes the edits of a `WorkspaceEdit` to the files they name.
fn apply_to_disk(edit: &Value) {
    let Some(changes) = edit["changes"].as_object() else {
        return;
    };
    for (uri, _) in changes {
        let path = uri_path(uri);
        let text = std::fs::read_to_string(&path).unwrap();
        let new = apply_edits(edit, &path, &text);
        std::fs::write(&path, new).unwrap();
    }
}

/// Renames at `at` in `doc`; a refusal is returned as its message. A rename that is answered
/// is applied to the files, and every reading that checked before must still check: the safety
/// property of a rename. `readings` are the ways the files are run (script files, package
/// folders).
fn rename_keeping_every_reading(
    c: &mut Client,
    doc: &Path,
    text: &str,
    needle: &str,
    new: &str,
    readings: &[&Path],
) -> Result<Value, String> {
    let before: Vec<Result<(), String>> = readings.iter().map(|r| check_reading(r)).collect();
    let at = pos_of(text, needle);
    let edit = c.rename(doc, at, new).map_err(|e| message(&e))?;
    apply_to_disk(&edit);
    for (r, was) in readings.iter().zip(before) {
        if was.is_ok() {
            assert_eq!(
                check_reading(r),
                Ok(()),
                "{} no longer checks after the rename",
                r.display()
            );
        }
    }
    Ok(edit)
}

#[test]
fn a_file_read_under_two_roots_is_edited_in_the_reading_that_works() {
    // `main` reads `sub/x` with `util` meaning the root's, which is an import cycle between
    // packages, so the only reading of `sub/x` that checks is the script one (`util` is
    // `sub/util`): the rename must follow it, as `colibri check sub/x.colibri` passes.
    let dir = temp_dir("rename_two_roots");
    write(
        &dir,
        "main.colibri",
        "import sub.x\nfn main() {\n    print(x.g())\n}\n",
    );
    let util = write(&dir, "util.colibri", "pub fn f() -> int => 1\n");
    let x_text = "import util\npub fn g() -> int => util.f()\nfn main() {\n    print(g())\n}\n";
    let x = write(&dir, "sub/x.colibri", x_text);
    let sub_util_text = "pub fn f() -> int => 2\n";
    let sub_util = write(&dir, "sub/util.colibri", sub_util_text);
    let main = dir.join("main.colibri");
    assert!(check_reading(&main).is_err(), "the root reading is a cycle");
    assert_eq!(check_reading(&x), Ok(()));
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&sub_util, sub_util_text);
    let refs = c.references(&sub_util, pos_of(sub_util_text, "f()"), true);
    assert_eq!(refs.len(), 2, "{refs:?}");
    let edit =
        rename_keeping_every_reading(&mut c, &sub_util, sub_util_text, "f()", "h", &[&main, &x])
            .expect("renames");
    assert!(edit["changes"][uri(&x)].is_array(), "x is edited: {edit}");
    assert!(
        !edit["changes"]
            .as_object()
            .unwrap()
            .contains_key(&uri(&util))
    );
    c.shutdown();
}

#[test]
fn a_script_in_a_subfolder_of_a_package_with_a_main_reads_its_own_folder() {
    let dir = temp_dir("rename_subfolder_script");
    write(&dir, "colibri.toml", "[package]\nname = \"demo\"\n");
    write(
        &dir,
        "main.colibri",
        "import helper\nfn main() {\n    print(helper.f())\n}\n",
    );
    write(&dir, "helper.colibri", "pub fn f() -> int => 1\n");
    write(&dir, "tools/helper.colibri", "pub fn f() -> int => 2\n");
    let t = write(
        &dir,
        "tools/t.colibri",
        "import helper\nfn main() {\n    print(helper.f())\n}\n",
    );
    assert_eq!(check_reading(&dir), Ok(()));
    assert_eq!(check_reading(&t), Ok(()));
    let mut c = Client::start(Some(&dir), Value::Null);
    for target in ["helper.colibri", "tools/helper.colibri"] {
        let path = dir.join(target);
        let text = std::fs::read_to_string(&path).unwrap();
        c.open(&path, &text);
        let err = rename_keeping_every_reading(&mut c, &path, &text, "f()", "h", &[&dir, &t])
            .unwrap_err();
        assert!(err.contains("different things"), "{target}: {err}");
        assert!(err.contains("tools/t.colibri"), "{target}: {err}");
        assert!(err.contains("colibri run"), "{target}: {err}");
        assert!(err.contains("package"), "{target}: {err}");
    }
    // Nothing was edited.
    assert_eq!(check_reading(&dir), Ok(()));
    c.shutdown();
}

#[test]
fn a_folder_reached_through_a_link_is_one_file_with_two_names() {
    let w = temp_dir("rename_symlink");
    let m_text = "pub fn f() -> int => 1\n";
    let m = write(&w, "shared/m.colibri", m_text);
    let a_text = "import link.m\nfn main() {\n    print(m.f())\n}\n";
    let a = write(&w, "proj/a.colibri", a_text);
    make_link(&w.join("shared"), &w.join("proj/link"));
    assert_eq!(check_reading(&a), Ok(()));
    // The folder opened is the project, the one beside it, or both; the file is opened by
    // either of its names.
    // With the project as the folder, `shared` is outside it (the link only leads there): the
    // item is `pub`, other packages may use it, and they are not looked for outside the folder,
    // so the rename is refused; references are still answered.
    for doc in [w.join("proj/link/m.colibri"), m.clone()] {
        let mut c = Client::start(Some(&w.join("proj")), Value::Null);
        c.open(&doc, m_text);
        let refs = c.references(&doc, pos_of(m_text, "f()"), true);
        assert_eq!(refs.len(), 2, "{} {refs:?}", doc.display());
        let r = c.rename(&doc, pos_of(m_text, "f()"), "g");
        let why = message(&r.unwrap_err());
        assert!(why.contains("outside the open folder"), "{why}");
        c.shutdown();
    }
    let cases = [(w.clone(), m.clone())];
    for (root, doc) in cases {
        std::fs::write(&m, m_text).unwrap();
        let mut c = Client::start(Some(&root), Value::Null);
        c.open(&doc, m_text);
        let refs = c.references(&doc, pos_of(m_text, "f()"), true);
        assert_eq!(refs.len(), 2, "{} {refs:?}", doc.display());
        let edit =
            rename_keeping_every_reading(&mut c, &doc, m_text, "f()", "g", &[&a, &m]).unwrap();
        // The edit is addressed to the document as the client opened it.
        assert!(edit["changes"][uri(&doc)].is_array(), "{edit}");
        assert_eq!(
            std::fs::read_to_string(&a).unwrap(),
            a_text.replace("m.f()", "m.g()")
        );
        std::fs::write(&a, a_text).unwrap();
        c.shutdown();
    }
}

#[test]
fn a_rename_is_not_refused_for_an_error_that_was_there_before() {
    let dir = temp_dir("rename_same_error");
    write(&dir, "colibri.toml", "[package]\nname = \"demo\"\n");
    let lib_text = "pub fn x() -> int => 1\n";
    let lib = write(&dir, "lib.colibri", lib_text);
    let main_text = "import lib\nfn bad() -> int => \"s\"\nfn main() {\n    print(lib.x())\n}\n";
    let main = write(&dir, "main.colibri", main_text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&lib, lib_text);
    c.open(&main, main_text);
    let d = c.diags(&main);
    assert!(
        d.iter()
            .any(|d| d["message"].as_str().unwrap().contains("expected")),
        "{d:?}"
    );
    // `x` becomes `y`: the old rewrite of messages turned `expected` into `eypected`.
    let edit = c
        .rename(&lib, pos_of(lib_text, "x()"), "y")
        .expect("renames");
    assert_eq!(edited(&edit, &lib, lib_text), "pub fn y() -> int => 1\n");
    assert_eq!(
        edited(&edit, &main, main_text),
        main_text.replace("lib.x()", "lib.y()")
    );
    c.shutdown();
}

#[test]
fn cache_folders_are_not_walked_and_a_cut_walk_is_said() {
    let dir = temp_dir("folder_cap");
    write(&dir, "p/colibri.toml", "[package]\nname = \"p\"\n");
    let lib_text = "pub fn f(x: int) -> int => x\n";
    let lib = write(&dir, "p/lib.colibri", lib_text);
    // A big cache (a folder with a `CACHEDIR.TAG`) is not walked; `target` and `node_modules`
    // are ordinary folders (here small ones) and are.
    for i in 0..100 {
        std::fs::create_dir_all(dir.join(format!("target/d{i}"))).unwrap();
        std::fs::create_dir_all(dir.join(format!("node_modules/d{i}"))).unwrap();
    }
    for i in 0..6000 {
        std::fs::create_dir_all(dir.join(format!("cache/d{i}"))).unwrap();
    }
    write(
        &dir,
        "cache/CACHEDIR.TAG",
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    );
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&lib, lib_text);
    let at = pos_of(lib_text, "f(x");
    assert!(c.rename(&lib, at, "g").is_ok(), "pub items still rename");
    assert!(c.shown.is_empty(), "{:?}", c.shown);
    c.shutdown();

    // A tree that is too big says that its references may be incomplete.
    let dir = temp_dir("folder_cap_big");
    write(&dir, "p/colibri.toml", "[package]\nname = \"p\"\n");
    let lib = write(&dir, "p/lib.colibri", lib_text);
    for i in 0..5100 {
        std::fs::create_dir_all(dir.join(format!("many/d{i}"))).unwrap();
    }
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&lib, lib_text);
    let refs = c.references(&lib, at, true);
    assert_eq!(refs.len(), 1);
    assert!(
        c.shown.iter().any(|m| m.contains("may be incomplete")),
        "{:?}",
        c.shown
    );
    c.shutdown();
}

// ---- debounce and cancellation ----

/// Long enough that only a request (or the end of the test) ever analyses.
const NEVER: Duration = Duration::from_secs(3600);

#[test]
fn several_rapid_changes_publish_diagnostics_once_for_the_last_text() {
    let dir = temp_dir("debounce_burst");
    let file = dir.join("a.colibri");
    let mut c = Client::start_debounced(Some(&dir), NEVER);
    c.open(&file, "fn main() {}\n");
    assert_eq!(c.publish_count(&file), 1);
    assert!(c.diags(&file).is_empty());
    // Four texts with different errors, then the one that counts.
    for text in [
        "fn main() {\n    print(a)\n}\n",
        "fn main() {\n    print(a)\n    print(b)\n}\n",
        "fn main() {\n    let x: int = \"s\"\n}\n",
        "fn main() {\n    print(1)\n}\n",
        "fn main() {\n    print(last_one)\n}\n",
    ] {
        c.change_without_sync(&file, text);
    }
    // Nothing is analysed until something asks: this request does.
    c.sync();
    assert_eq!(
        c.publish_count(&file),
        2,
        "one publish for the five changes"
    );
    let diags = c.diags(&file);
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert!(
        diags[0]["message"].as_str().unwrap().contains("last_one"),
        "{diags:?}"
    );
    c.shutdown();
}

#[test]
fn the_quiet_period_ends_and_the_diagnostics_arrive_without_any_request() {
    let dir = temp_dir("debounce_timer");
    let file = dir.join("a.colibri");
    let mut c = Client::start_debounced(Some(&dir), Duration::from_millis(20));
    c.open(&file, "fn main() {}\n");
    c.change_without_sync(&file, "fn main() {\n    print(nope)\n}\n");
    // The next message from the server is the publish, whenever the quiet period ends.
    match c
        .conn
        .receiver
        .recv_timeout(Duration::from_secs(30))
        .expect("diagnostics are published")
    {
        Message::Notification(n) => c.absorb(n),
        other => panic!("unexpected message {other:?}"),
    }
    let diags = c.diags(&file);
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert_eq!(c.publish_count(&file), 2);
    c.shutdown();
}

#[test]
fn a_request_right_after_a_change_sees_the_new_text() {
    let dir = temp_dir("debounce_hover");
    let file = dir.join("a.colibri");
    let mut c = Client::start_debounced(Some(&dir), NEVER);
    c.open(&file, "fn one() -> int {\n    return 1\n}\n");
    let after = "fn two() -> str {\n    return \"x\"\n}\n\nfn main() {\n    print(two())\n}\n";
    c.change_without_sync(&file, after);
    let hover = c.hover(&file, 0, 4);
    assert_eq!(
        hover_text(&hover),
        "```colibri\nfn two() -> str\n```",
        "{hover:?}"
    );
    // The same for the outline and for go to definition of a call in the new text.
    let symbols = c.document_symbols(&file);
    let names: Vec<&str> = symbols
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["two", "main"]);
    let (l, col) = pos_of(after, "two())");
    c.change_without_sync(&file, &after.replace("return \"x\"", "return \"y\""));
    let def = c.definition(&file, l, col);
    assert_eq!(location(&def).1, 0, "{def:?}");
    c.shutdown();
}

#[test]
fn rename_and_references_use_the_current_text_and_its_safety_rules() {
    let dir = temp_dir("debounce_rename");
    let file = dir.join("a.colibri");
    let good = "fn helper() -> int => 1\n\nfn main() {\n    print(helper())\n}\n";
    let mut c = Client::start_debounced(Some(&dir), NEVER);
    c.open(&file, good);
    assert_eq!(c.references(&file, pos_of(good, "helper()"), true).len(), 2);
    // An unsaved edit that breaks the file: rename refuses on the new text, even though the
    // last analysis of the old text was fine.
    let broken = "fn helper() -> int => 1\n\nfn main() {\n    print(helper(\n}\n";
    c.change_without_sync(&file, broken);
    assert!(c.prepare_rename(&file, pos_of(broken, "helper()")).is_err());
    // And an edit that adds a use is seen by references at once.
    let more =
        "fn helper() -> int => 1\n\nfn main() {\n    print(helper())\n    print(helper())\n}\n";
    c.change_without_sync(&file, more);
    assert_eq!(c.references(&file, pos_of(more, "helper()"), true).len(), 3);
    c.shutdown();
}

#[test]
fn a_cancelled_request_that_has_not_started_gets_request_cancelled() {
    let dir = temp_dir("cancel");
    let file = dir.join("a.colibri");
    let text = "fn one() -> int {\n    return 1\n}\n";
    let hover = |id: i32| {
        Request::new(
            RequestId::from(id),
            "textDocument/hover".to_string(),
            json!({"textDocument": {"uri": uri(&file)}, "position": {"line": 0, "character": 4}}),
        )
    };
    // Everything is queued before the server reads its first message, so the cancellation of
    // request 2 is waiting behind it when it would start.
    let (server_side, conn) = Connection::memory();
    let send = |m: Message| conn.sender.send(m).unwrap();
    send(
        Request::new(
            RequestId::from(1),
            "initialize".to_string(),
            json!({"processId": null, "rootUri": uri(&dir), "capabilities": {}}),
        )
        .into(),
    );
    send(Notification::new("initialized".to_string(), json!({})).into());
    send(
        Notification::new(
            "textDocument/didOpen".to_string(),
            json!({"textDocument": {"uri": uri(&file), "languageId": "colibri", "version": 1, "text": text}}),
        )
        .into(),
    );
    send(hover(2).into());
    send(Notification::new("$/cancelRequest".to_string(), json!({"id": 2})).into());
    send(hover(3).into());
    send(Request::new(RequestId::from(4), "shutdown".to_string(), Value::Null).into());
    send(Notification::new("exit".to_string(), Value::Null).into());
    let server = std::thread::spawn(move || serve(server_side, Config::default()));
    let mut responses = HashMap::new();
    while responses.len() < 4 {
        let message = conn.receiver.recv_timeout(Duration::from_secs(30)).unwrap();
        if let Message::Response(r) = message {
            responses.insert(r.id.to_string(), r);
        }
    }
    server.join().unwrap().expect("the server exits cleanly");
    let cancelled = &responses["2"];
    assert_eq!(cancelled.error.as_ref().expect("an error").code, -32800);
    assert!(cancelled.result.is_none());
    // The request that was not cancelled is answered as usual.
    let answered = responses["3"].result.clone().expect("a hover");
    assert!(
        hover_text(&answered).contains("fn one() -> int"),
        "{answered:?}"
    );
}

#[test]
fn shutdown_with_a_change_still_pending_exits_cleanly_and_publishes_nothing_more() {
    let dir = temp_dir("debounce_shutdown");
    let file = dir.join("a.colibri");
    let mut c = Client::start_debounced(Some(&dir), NEVER);
    c.open(&file, "fn main() {}\n");
    c.change_without_sync(&file, "fn main() {\n    print(nope)\n}\n");
    assert_eq!(c.request("shutdown", Value::Null), Value::Null);
    c.notify("exit", Value::Null);
    c.server
        .take()
        .unwrap()
        .join()
        .expect("the server exits cleanly");
    // The pending analysis was dropped, not run on the way out.
    let late: Vec<Message> = c.conn.receiver.try_iter().collect();
    assert!(late.is_empty(), "{late:?}");
    assert_eq!(c.publish_count(&file), 1);
}

/// Starts a server on an in-memory connection and completes the handshake; the thread yields
/// what `serve` returned.
type Served = JoinHandle<Result<(), Box<dyn std::error::Error + Send + Sync>>>;

fn raw_session(config: Config) -> (Connection, Served) {
    let (server_side, conn) = Connection::memory();
    let server = std::thread::spawn(move || serve(server_side, config));
    conn.sender
        .send(
            Request::new(
                RequestId::from(1),
                "initialize".to_string(),
                json!({"processId": null, "rootUri": null, "capabilities": {}}),
            )
            .into(),
        )
        .unwrap();
    let Message::Response(_) = conn.receiver.recv_timeout(Duration::from_secs(30)).unwrap() else {
        panic!("the initialize response comes first");
    };
    conn.sender
        .send(Notification::new("initialized".to_string(), json!({})).into())
        .unwrap();
    (conn, server)
}

fn shutdown_request(conn: &Connection) {
    conn.sender
        .send(Request::new(RequestId::from(2), "shutdown".to_string(), Value::Null).into())
        .unwrap();
    let Message::Response(r) = conn.receiver.recv_timeout(Duration::from_secs(30)).unwrap() else {
        panic!("the shutdown response");
    };
    assert!(r.error.is_none());
}

fn quick_exit_wait() -> Config {
    Config {
        exit_wait: Duration::from_millis(300),
        ..Config::default()
    }
}

#[test]
fn shutdown_without_exit_ends_the_session_with_an_error_after_the_wait() {
    let (conn, server) = raw_session(quick_exit_wait());
    shutdown_request(&conn);
    // The client stays connected and silent: serve still returns (so the process can end
    // instead of waiting for stdin), with an error.
    let started = std::time::Instant::now();
    let result = server.join().unwrap();
    let err = result.expect_err("no exit came");
    assert!(err.to_string().contains("timed out"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(20));
    drop(conn);
}

#[test]
fn a_connection_that_closes_after_shutdown_ends_the_session_with_an_error() {
    let (conn, server) = raw_session(Config::default());
    shutdown_request(&conn);
    drop(conn);
    let err = server.join().unwrap().expect_err("no exit came");
    assert!(err.to_string().contains("closed"), "{err}");
}

#[test]
fn exit_without_shutdown_ends_the_session_with_an_error() {
    let (conn, server) = raw_session(Config::default());
    conn.sender
        .send(Notification::new("exit".to_string(), Value::Null).into())
        .unwrap();
    let err = server.join().unwrap().expect_err("exit without shutdown");
    assert!(err.to_string().contains("without `shutdown`"), "{err}");
    drop(conn);
}

#[test]
fn shutdown_then_exit_is_a_clean_end() {
    let (conn, server) = raw_session(quick_exit_wait());
    shutdown_request(&conn);
    conn.sender
        .send(Notification::new("exit".to_string(), Value::Null).into())
        .unwrap();
    server.join().unwrap().expect("a clean end");
}

#[test]
fn a_burst_that_edits_two_open_files_of_one_package_analyses_and_publishes_it_once() {
    let dir = temp_dir("debounce_two_docs");
    let main = write(
        &dir,
        "main.colibri",
        "import lib\n\nfn main() {\n    print(\"{lib.f()}\")\n}\n",
    );
    let lib = write(
        &dir,
        "lib.colibri",
        "pub fn f() -> int {\n    return 1\n}\n",
    );
    let mut c = Client::start_debounced(Some(&dir), NEVER);
    c.open(&main, &std::fs::read_to_string(&main).unwrap());
    c.open(&lib, "pub fn f() -> int {\n    return 1\n}\n");
    let (main_before, lib_before) = (c.publish_count(&main), c.publish_count(&lib));
    c.change_without_sync(&main, "import lib\n\nfn main() {\n    print(nope)\n}\n");
    c.change_without_sync(&lib, "pub fn f() -> int {\n    return true\n}\n");
    c.change_without_sync(&main, "import lib\n\nfn main() {\n    print(nope2)\n}\n");
    c.sync();
    // One analysis for the package: one publish per file, not one per edited document.
    assert_eq!(c.publish_count(&main), main_before + 1);
    assert_eq!(c.publish_count(&lib), lib_before + 1);
    let main_diags = c.diags(&main);
    assert!(
        main_diags.len() == 1 && main_diags[0]["message"].as_str().unwrap().contains("nope2"),
        "{main_diags:?}"
    );
    assert_eq!(c.diags(&lib).len(), 1);
    // The second document answers from the same analysis.
    let hover = c.hover(&lib, 0, 8);
    assert!(
        hover_text(&hover).contains("fn lib.f() -> int"),
        "{hover:?}"
    );
    c.shutdown();
}

#[test]
fn a_file_only_the_old_analysis_of_a_document_held_loses_its_diagnostics_when_it_adopts_another() {
    // `main` and `util` are open; `util` imports `deep`, which has an error and is not open.
    // Both documents are analysed with `deep` in the package. Then `util` stops importing it
    // and `main` changes in the same burst: `util` is analysed, `main` adopts that analysis,
    // and nothing holds `deep` any more, so its diagnostics are cleared.
    let dir = temp_dir("adopt_clears");
    write(&dir, "colibri.toml", PKG);
    let deep = write(
        &dir,
        "deep.colibri",
        "pub fn g() -> int {\n    return true\n}\n",
    );
    let util_text = "import deep\npub fn f() -> int => deep.g()\n";
    let util = write(&dir, "util.colibri", util_text);
    let main_text = "import util\nfn main() {\n    print(util.f())\n}\n";
    let main = write(&dir, "main.colibri", main_text);
    let mut c = Client::start_debounced(Some(&dir), NEVER);
    c.open(&main, main_text);
    c.open(&util, util_text);
    assert_eq!(c.diags(&deep).len(), 1, "{:?}", c.diags(&deep));
    c.change_without_sync(&util, "pub fn f() -> int => 1\n");
    c.change_without_sync(
        &main,
        "import util\nfn main() {\n    print(util.f())\n    print(2)\n}\n",
    );
    c.sync();
    assert!(c.diags(&deep).is_empty(), "{:?}", c.diags(&deep));
    c.shutdown();
}

#[test]
fn opening_a_manifest_analyses_the_open_documents_of_one_package_once() {
    let dir = temp_dir("manifest_open_once");
    let manifest = write(&dir, "colibri.toml", PKG);
    let util_text = "pub fn f() -> int => 1\n";
    let util = write(&dir, "util.colibri", util_text);
    let main_text = "import util\nfn main() {\n    print(util.f())\n}\n";
    let main = write(&dir, "main.colibri", main_text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, main_text);
    c.open(&util, util_text);
    let before = c.counters();
    c.open(&manifest, PKG);
    let after = c.counters();
    assert_eq!(after.1 - before.1, 1, "one analysis for the package");
    assert!(c.diags(&main).is_empty() && c.diags(&util).is_empty());
    c.shutdown();
}

/// `app` and `app2` both depend on `lib`, which has a second file, `inner`. `app` turns the
/// feature `x` on, which adds a function with a type error to `inner`; `app2` does not. `inner`
/// also has a lint of its own, which only the analysis of `lib` itself reports.
struct Shared {
    dir: PathBuf,
    main: PathBuf,
    main2: PathBuf,
    lib: PathBuf,
    inner: PathBuf,
}

const MAIN_USING_LIB: &str = "import lib\nfn main() {\n    print(lib.f())\n}\n";
const SHARED_LIB: &str = "import inner\npub fn f() -> int => inner.h()\n";
const SHARED_INNER: &str = "pub fn h() -> int {\n    let spare = 1\n    return 2\n}\n\n@when(x)\npub fn g() -> int {\n    return true\n}\n";

fn shared(name: &str) -> Shared {
    let dir = temp_dir(name);
    write(
        &dir,
        "app/colibri.toml",
        "[package]\nname = \"app\"\n\n[dependencies]\nlib = { path = \"../lib\", features = [\"x\"] }\n",
    );
    write(
        &dir,
        "app2/colibri.toml",
        "[package]\nname = \"app2\"\n\n[dependencies]\nlib = { path = \"../lib\" }\n",
    );
    write(
        &dir,
        "lib/colibri.toml",
        "[package]\nname = \"lib\"\n\n[features]\nx = []\n",
    );
    let main = write(&dir, "app/main.colibri", MAIN_USING_LIB);
    let main2 = write(&dir, "app2/main.colibri", MAIN_USING_LIB);
    let lib = write(&dir, "lib/lib.colibri", SHARED_LIB);
    let inner = write(&dir, "lib/inner.colibri", SHARED_INNER);
    Shared {
        dir,
        main,
        main2,
        lib,
        inner,
    }
}

fn has(c: &Client, path: &Path, what: &str) -> bool {
    messages(c, path).iter().any(|m| m.contains(what))
}

const INNER_LINT: &str = "unused variable `spare`";
const INNER_ERROR: &str = "expected `int`";

fn close(c: &mut Client, path: &Path) {
    c.notify(
        "textDocument/didClose",
        json!({"textDocument": {"uri": uri(path)}}),
    );
    c.sync();
}

#[test]
fn a_file_of_an_open_dependency_package_keeps_its_own_lints_while_the_app_opens_and_closes() {
    let w = shared("shared_open_close");
    let mut c = Client::start_debounced(Some(&w.dir), NEVER);
    c.open(&w.lib, SHARED_LIB);
    assert!(
        has(&c, &w.inner, INNER_LINT),
        "{:?}",
        messages(&c, &w.inner)
    );
    assert!(!has(&c, &w.inner, INNER_ERROR));
    // The app, which has the feature on, is analysed after the library: `inner` is not open,
    // but the package of the open `lib.colibri` owns it, and its analysis speaks for it.
    c.open(&w.main, MAIN_USING_LIB);
    assert!(
        has(&c, &w.inner, INNER_LINT),
        "{:?}",
        messages(&c, &w.inner)
    );
    assert!(
        !has(&c, &w.inner, INNER_ERROR),
        "{:?}",
        messages(&c, &w.inner)
    );
    close(&mut c, &w.main);
    assert!(
        has(&c, &w.inner, INNER_LINT),
        "{:?}",
        messages(&c, &w.inner)
    );
    assert!(
        !has(&c, &w.inner, INNER_ERROR),
        "{:?}",
        messages(&c, &w.inner)
    );
    c.shutdown();
}

#[test]
fn a_library_opened_after_its_app_takes_over_the_files_of_its_package_and_gives_them_back() {
    let w = shared("shared_open_order");
    let mut c = Client::start_debounced(Some(&w.dir), NEVER);
    // Nothing of the library is open: the app's analysis shows its view of `inner`.
    c.open(&w.main, MAIN_USING_LIB);
    assert!(
        has(&c, &w.inner, INNER_ERROR),
        "{:?}",
        messages(&c, &w.inner)
    );
    assert!(!has(&c, &w.inner, INNER_LINT));
    // The library is opened: its analysis shows `inner` as the library's own file.
    c.open(&w.lib, SHARED_LIB);
    assert!(
        has(&c, &w.inner, INNER_LINT),
        "{:?}",
        messages(&c, &w.inner)
    );
    assert!(
        !has(&c, &w.inner, INNER_ERROR),
        "{:?}",
        messages(&c, &w.inner)
    );
    // An edit of the app does not take it back.
    c.change(
        &w.main,
        "import lib\nfn main() {\n    print(lib.f())\n    print(1)\n}\n",
    );
    assert!(
        has(&c, &w.inner, INNER_LINT),
        "{:?}",
        messages(&c, &w.inner)
    );
    assert!(
        !has(&c, &w.inner, INNER_ERROR),
        "{:?}",
        messages(&c, &w.inner)
    );
    // The library closes: nothing of it is open, and the app shows `inner` again.
    close(&mut c, &w.lib);
    assert!(
        has(&c, &w.inner, INNER_ERROR),
        "{:?}",
        messages(&c, &w.inner)
    );
    assert!(
        !has(&c, &w.inner, INNER_LINT),
        "{:?}",
        messages(&c, &w.inner)
    );
    // And with the app closed too, nothing is left on it.
    close(&mut c, &w.main);
    assert!(c.diags(&w.inner).is_empty(), "{:?}", messages(&c, &w.inner));
    c.shutdown();
}

#[test]
fn a_dependency_changed_before_its_app_keeps_the_lints_of_its_other_files() {
    let w = shared("shared_changed_together");
    let mut c = Client::start_debounced(Some(&w.dir), NEVER);
    c.open(&w.main, MAIN_USING_LIB);
    c.open(&w.lib, SHARED_LIB);
    c.change_without_sync(&w.lib, "import inner\npub fn f() -> int => inner.h() + 0\n");
    c.change_without_sync(
        &w.main,
        "import lib\nfn main() {\n    print(lib.f())\n    print(1)\n}\n",
    );
    c.sync();
    assert!(
        has(&c, &w.inner, INNER_LINT),
        "{:?}",
        messages(&c, &w.inner)
    );
    assert!(
        !has(&c, &w.inner, INNER_ERROR),
        "{:?}",
        messages(&c, &w.inner)
    );
    // The app alone.
    c.change(
        &w.main,
        "import lib\nfn main() {\n    print(lib.f())\n    print(2)\n}\n",
    );
    assert!(
        has(&c, &w.inner, INNER_LINT),
        "{:?}",
        messages(&c, &w.inner)
    );
    assert!(
        !has(&c, &w.inner, INNER_ERROR),
        "{:?}",
        messages(&c, &w.inner)
    );
    c.shutdown();
}

#[test]
fn closing_one_of_two_apps_gives_the_shared_dependency_back_to_the_other() {
    let w = shared("shared_two_apps");
    let mut c = Client::start_debounced(Some(&w.dir), NEVER);
    c.open(&w.main2, MAIN_USING_LIB);
    assert!(
        !has(&c, &w.inner, INNER_ERROR),
        "{:?}",
        messages(&c, &w.inner)
    );
    c.open(&w.main, MAIN_USING_LIB);
    assert!(
        has(&c, &w.inner, INNER_ERROR),
        "{:?}",
        messages(&c, &w.inner)
    );
    close(&mut c, &w.main);
    // What the closed app found for the feature it turned on is gone.
    assert!(
        !has(&c, &w.inner, INNER_ERROR),
        "{:?}",
        messages(&c, &w.inner)
    );
    c.shutdown();
}

#[test]
fn closing_a_manifest_analyses_the_open_documents_of_one_package_once() {
    let dir = temp_dir("manifest_close_once");
    let manifest = write(&dir, "colibri.toml", PKG);
    let util_text = "pub fn f() -> int => 1\n";
    let util = write(&dir, "util.colibri", util_text);
    let main_text = "import util\nfn main() {\n    print(util.f())\n}\n";
    let main = write(&dir, "main.colibri", main_text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, main_text);
    c.open(&util, util_text);
    c.open(&manifest, PKG);
    let before = c.counters();
    close(&mut c, &manifest);
    let after = c.counters();
    assert_eq!(after.1 - before.1, 1, "one analysis for the package");
    c.shutdown();
}

/// The app turns the feature `x` of `lib` on. `lib` loads `inner` always, then (after the
/// edit the tests make) only with `x`, which its own analysis has off and the app's has on;
/// `inner` has a type error.
fn app_with_a_library_that_drops_a_file(name: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let dir = temp_dir(name);
    write(
        &dir,
        "app/colibri.toml",
        "[package]\nname = \"app\"\n\n[dependencies]\nlib = { path = \"../lib\", features = [\"x\"] }\n",
    );
    write(
        &dir,
        "lib/colibri.toml",
        "[package]\nname = \"lib\"\n\n[features]\nx = []\n",
    );
    write(
        &dir,
        "lib/inner.colibri",
        "pub fn h() -> int {\n    return \"s\"\n}\n",
    );
    let lib = write(&dir, "lib/lib.colibri", LIB_LOADING_INNER);
    let main = write(&dir, "app/main.colibri", APP_USING_LIB);
    let inner = dir.join("lib/inner.colibri");
    (dir, main, lib, inner)
}

const LIB_LOADING_INNER: &str = "import inner\npub fn f() -> int => 2\n";
const LIB_LOADING_INNER_WITH_X: &str = "@when(x)\nimport inner\npub fn f() -> int => 2\n";
const APP_EDITED: &str = "import lib\nfn main() {\n    print(lib.f())\n    print(1)\n}\n";

fn a_library_drops_a_file_the_app_still_loads(main_first: Option<bool>) {
    // A folder for each of the three tests: they run at the same time, and `temp_dir` empties
    // the folder it is given.
    let name = match main_first {
        Some(true) => "drops_a_file_app_first",
        Some(false) => "drops_a_file_library_first",
        None => "drops_a_file_library_alone",
    };
    let (dir, main, lib, inner) = app_with_a_library_that_drops_a_file(name);
    let mut c = Client::start_debounced(Some(&dir), NEVER);
    c.open(&main, APP_USING_LIB);
    c.open(&lib, LIB_LOADING_INNER);
    match main_first {
        Some(true) => {
            c.change_without_sync(&main, APP_EDITED);
            c.change_without_sync(&lib, LIB_LOADING_INNER_WITH_X);
        }
        Some(false) => {
            c.change_without_sync(&lib, LIB_LOADING_INNER_WITH_X);
            c.change_without_sync(&main, APP_EDITED);
        }
        // The library alone: the app was not edited, and its analysis still loads `inner`
        // with `x` on, so the file shows the app's error once the library lets go of it.
        None => c.change_without_sync(&lib, LIB_LOADING_INNER_WITH_X),
    }
    c.sync();
    let shown = messages(&c, &inner);
    assert!(
        shown.iter().any(|m| m.contains("expected `int`")),
        "{main_first:?}: {shown:?}"
    );
    c.shutdown();
}

#[test]
fn a_file_dropped_by_the_library_still_shows_the_apps_error_when_the_app_is_analysed_first() {
    a_library_drops_a_file_the_app_still_loads(Some(true));
}

#[test]
fn a_file_dropped_by_the_library_still_shows_the_apps_error_when_the_library_is_analysed_first() {
    a_library_drops_a_file_the_app_still_loads(Some(false));
}

#[test]
fn a_file_dropped_by_the_library_alone_still_shows_the_apps_error() {
    a_library_drops_a_file_the_app_still_loads(None);
}

// ---- the fourth review: conflicts, one skip rule, links, speed, scope ----

const PKG: &str = "[package]\nname = \"demo\"\n";

/// A package whose root `helper.f` is also a different `helper.f` for `tools/*` read as scripts.
fn helper_tree(name: &str, t_text: &str) -> (PathBuf, PathBuf, String, PathBuf) {
    let dir = temp_dir(name);
    write(&dir, "colibri.toml", PKG);
    write(
        &dir,
        "main.colibri",
        "import helper\nfn main() {\n    print(helper.f())\n}\n",
    );
    let h_text = "pub fn f() -> int => 1\n";
    let h = write(&dir, "helper.colibri", h_text);
    write(
        &dir,
        "tools/helper.colibri",
        "pub fn f() -> int => 2\npub fn h() -> int => 3\n",
    );
    let t = write(&dir, "tools/t.colibri", t_text);
    (dir, h, h_text.to_string(), t)
}

const T_USES: &str = "import helper\nfn main() {\n    print(helper.f())\n}\n";

#[test]
fn a_type_error_elsewhere_in_another_reading_does_not_hide_a_conflict() {
    let t_text = format!("{T_USES}fn wip() -> int => \"not yet\"\n");
    let (dir, h, h_text, t) = helper_tree("rv4_err_conflict", &t_text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&h, &h_text);
    // `tools/t.colibri` as a script has a type error of its own, but its `helper.f` is still
    // the one of `tools/helper.colibri`, which `h` would turn into another function.
    let r = c.rename(&h, pos_of(&h_text, "f()"), "h");
    let m = message(&r.expect_err("a conflict is refused"));
    assert!(m.contains("different things"), "{m}");
    assert!(m.contains("tools/t.colibri"), "{m}");
    // The package reading is the workspace root itself: shown as `.`, not as nothing.
    assert!(m.contains("package in `.`"), "{m}");
    assert!(!m.contains("``"), "{m}");
    assert_eq!(std::fs::read_to_string(&t).unwrap(), t_text);
    // Without the type error it was refused already.
    std::fs::write(&t, T_USES).unwrap();
    let r = c.rename(&h, pos_of(&h_text, "f()"), "h");
    assert!(message(&r.unwrap_err()).contains("different things"));
    c.shutdown();
}

#[test]
fn a_reading_with_errors_is_still_compared_for_a_name_that_is_not_in_a_conflict() {
    // The type error does not stop an ordinary rename, and the new name is checked there.
    let t_text = format!("{T_USES}fn wip() -> int => \"not yet\"\n");
    let (dir, h, h_text, t) = helper_tree("rv4_err_ok", &t_text);
    std::fs::remove_file(dir.join("tools/helper.colibri")).unwrap();
    write(&dir, "tools/helper.colibri", "pub fn f() -> int => 2\n");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&h, &h_text);
    // `f` -> `g` means the same in every reading: `tools/helper.f` is renamed with it? No:
    // that is another declaration, so the script reading of `t` disagrees and it is refused.
    let r = c.rename(&h, pos_of(&h_text, "f()"), "g");
    assert!(message(&r.unwrap_err()).contains("different things"));
    let _ = t;
    c.shutdown();
}

#[test]
fn an_erroneous_script_reading_still_guards_the_meaning() {
    let dir = temp_dir("rv4_err_reading");
    write(&dir, "colibri.toml", PKG);
    write(&dir, "main.colibri", "import sub.x\nprint(x.run())\n");
    let util_text = "pub fn f() -> int => 1\n";
    let util = write(&dir, "util.colibri", util_text);
    let x_text = "import util\npub fn run() -> int => util.f()\n";
    let x = write(&dir, "sub/x.colibri", x_text);
    write(
        &dir,
        "sub/util.colibri",
        "pub fn f() -> int => 2\npub fn g() -> int => 3\npub fn bad() -> int => \"s\"\n",
    );
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&util, util_text);
    let r = c.rename(&util, pos_of(util_text, "f()"), "g");
    let m = message(&r.expect_err("refused"));
    assert!(m.contains("different things"), "{m}");
    assert_eq!(std::fs::read_to_string(&x).unwrap(), x_text);
    c.shutdown();
}

#[test]
fn a_target_folder_is_an_ordinary_folder_with_its_own_script_reading() {
    let dir = temp_dir("rv4_target");
    write(&dir, "colibri.toml", PKG);
    write(&dir, "main.colibri", "import util\nprint(util.f())\n");
    let util_text = "pub fn f() -> int => 1\n";
    let util = write(&dir, "util.colibri", util_text);
    let a_text = "import util\nprint(util.f())\n";
    let a = write(&dir, "target/a.colibri", a_text);
    write(&dir, "target/util.colibri", "pub fn f() -> int => 5\n");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&util, util_text);
    // `target/a.colibri` is a module of the package (as `colibri check <folder>` reads it) and
    // a script (`colibri run`): `util.f` is not the same function in the two.
    let r = c.rename(&util, pos_of(util_text, "f()"), "g");
    let m = message(&r.expect_err("refused"));
    assert!(m.contains("different things"), "{m}");
    assert!(m.contains("target/a.colibri"), "{m}");
    assert_eq!(std::fs::read_to_string(&a).unwrap(), a_text);
    c.shutdown();
}

#[test]
fn a_folder_with_a_cache_tag_is_not_source() {
    let dir = temp_dir("rv4_cache_tag");
    write(&dir, "colibri.toml", PKG);
    write(&dir, "main.colibri", "import util\nprint(util.f())\n");
    let util_text = "pub fn f() -> int => 1\n";
    let util = write(&dir, "util.colibri", util_text);
    let a_text = "import util\nprint(util.f())\n";
    let a = write(&dir, "cache/a.colibri", a_text);
    write(&dir, "cache/util.colibri", "pub fn f() -> int => 5\n");
    write(
        &dir,
        "cache/CACHEDIR.TAG",
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    );
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&util, util_text);
    let edit = c
        .rename(&util, pos_of(util_text, "f()"), "g")
        .expect("the cache is not looked at");
    assert!(edit["changes"][uri(&a)].is_null(), "{edit}");
    assert_eq!(
        edited(
            &edit,
            &dir.join("main.colibri"),
            "import util\nprint(util.f())\n"
        ),
        "import util\nprint(util.g())\n"
    );
    c.shutdown();
}

#[test]
fn a_file_reached_by_a_link_with_another_name_reads_the_unsaved_buffer() {
    let dir = temp_dir("rv4_symfile");
    write(&dir, "colibri.toml", PKG);
    let main_text = "import alias\nprint(alias.f())\n";
    let main = write(&dir, "main.colibri", main_text);
    let util = write(&dir, "util.colibri", "pub fn f() -> int => 1\n");
    make_link(&util, &dir.join("alias.colibri"));
    let mut c = Client::start(Some(&dir), Value::Null);
    // The buffer has two lines more than the file and a second use.
    let buffer = "// a new comment line\n// another\npub fn f() -> int => 1\npub fn k() -> int => f() + f()\n";
    c.open(&util, buffer);
    let refs = c.references(&util, pos_of(buffer, "f()"), true);
    assert_eq!(refs.len(), 4, "{refs:?}");
    let edit = c
        .rename(&util, pos_of(buffer, "f()"), "g")
        .expect("renames");
    assert_eq!(edited(&edit, &util, buffer), buffer.replace("f()", "g()"));
    assert_eq!(
        edited(&edit, &main, main_text),
        "import alias\nprint(alias.g())\n"
    );
    c.shutdown();
}

#[test]
fn nested_and_dependent_packages_are_edited_within_the_workspace_only() {
    let ws = temp_dir("rv4_deps");
    write(&ws, "lib/colibri.toml", "[package]\nname = \"lib\"\n");
    let u_text = "pub fn f() -> int => 1\n";
    let u = write(&ws, "lib/util.colibri", u_text);
    let use_text = "import lib.util\nprint(util.f())\n";
    let own_text = "import util\nprint(util.f())\n";
    let t = write(&ws, "lib/tests/t.colibri", own_text);
    write(&ws, "lib/main.colibri", own_text);
    let dep = |p: &str| {
        format!("[package]\nname = \"x\"\n\n[dependencies]\nlib = {{ path = \"{p}\" }}\n")
    };
    write(&ws, "app/colibri.toml", &dep("../lib"));
    let app = write(&ws, "app/main.colibri", use_text);
    write(&ws, "app2/colibri.toml", &dep("vendor/lib"));
    let app2 = write(&ws, "app2/main.colibri", use_text);
    std::fs::create_dir_all(ws.join("app2/vendor")).unwrap();
    make_link(&ws.join("lib"), &ws.join("app2/vendor/lib"));
    write(&ws, "mid/colibri.toml", &dep("../lib"));
    let mid = write(&ws, "mid/s.colibri", use_text);
    write(&ws, "lib/ex/colibri.toml", &dep(".."));
    let ex = write(&ws, "lib/ex/main.colibri", use_text);

    // Open at the folder that holds everything: every dependent is edited.
    let mut c = Client::start(Some(&ws), Value::Null);
    c.open(&u, u_text);
    let edit = c.rename(&u, pos_of(u_text, "f()"), "g").expect("renames");
    assert_eq!(
        edited(&edit, &t, own_text),
        "import util\nprint(util.g())\n",
        "a module of the package itself"
    );
    for file in [&app, &app2, &mid, &ex] {
        assert_eq!(
            edited(&edit, file, use_text),
            "import lib.util\nprint(util.g())\n",
            "{}",
            file.display()
        );
    }
    c.shutdown();

    // Open at `lib`: the package and the package nested in it, nothing outside.
    let mut c = Client::start(Some(&ws.join("lib")), Value::Null);
    c.open(&u, u_text);
    let edit = c.rename(&u, pos_of(u_text, "f()"), "g").expect("renames");
    assert_eq!(
        edited(&edit, &t, own_text),
        "import util\nprint(util.g())\n"
    );
    assert_eq!(
        edited(&edit, &ex, use_text),
        "import lib.util\nprint(util.g())\n"
    );
    assert!(edit["changes"][uri(&app)].is_null());
    c.shutdown();

    // Open at `app`: `lib` is outside the open folder and its `pub fn f` is used by packages
    // nobody looked for, so the rename is refused and says to open the folder. (The rule: every
    // file a rename edits is inside the open folder, except the document it is asked in.)
    let mut c = Client::start(Some(&ws.join("app")), Value::Null);
    c.open(&u, u_text);
    let m = message(&c.rename(&u, pos_of(u_text, "f()"), "g").unwrap_err());
    assert!(m.contains("outside the open folder"), "{m}");
    assert!(m.contains("open"), "{m}");
    // A name that nothing outside the package can use (private to its file) is renamed in the
    // document it was asked in: that file is the only one edited, though it is outside.
    let private = "fn p() -> int => 1\npub fn q() -> int => p()\n";
    let pu = write(&ws, "lib/priv.colibri", private);
    c.open(&pu, private);
    let edit = c
        .rename(&pu, pos_of(private, "p()"), "r")
        .expect("a private item of the open document is renamed in it");
    assert_eq!(
        edited(&edit, &pu, private),
        "fn r() -> int => 1\npub fn q() -> int => r()\n"
    );
    assert_eq!(edit["changes"].as_object().unwrap().len(), 1, "{edit}");
    c.shutdown();

    // No workspace folder: the document's own package.
    let mut c = Client::start(None, Value::Null);
    c.open(&u, u_text);
    let edit = c.rename(&u, pos_of(u_text, "f()"), "g").expect("renames");
    assert_eq!(
        edited(&edit, &t, own_text),
        "import util\nprint(util.g())\n"
    );
    // The package nested in the document's own folder is still found.
    assert_eq!(
        edited(&edit, &ex, use_text),
        "import lib.util\nprint(util.g())\n"
    );
    assert!(edit["changes"][uri(&app)].is_null());
    c.shutdown();
}

/// A package with `n` modules (in subfolders, or all in the root), each using `util.f`;
/// renames `f` and returns how long that took.
fn big_tree(n: usize, flat: bool, name: &str) -> (std::time::Duration, (u64, u64)) {
    let dir = temp_dir(name);
    write(&dir, "colibri.toml", PKG);
    write(&dir, "main.colibri", "import util\nprint(util.f())\n");
    let util_text = "pub fn f() -> int => 1\n";
    let util = write(&dir, "util.colibri", util_text);
    for i in 0..n {
        write(
            &dir,
            &if flat {
                format!("s{i}.colibri")
            } else {
                format!("sub{}/s{i}.colibri", i % 10)
            },
            &format!("import util\npub fn s{i}() -> int => util.f()\n"),
        );
    }
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&util, util_text);
    let before = c.counters();
    let t = std::time::Instant::now();
    let edit = c.rename(&util, pos_of(util_text, "f()"), "g");
    let took = t.elapsed();
    let after = c.counters();
    let work = (after.0 - before.0, after.1 - before.1);
    eprintln!("rename in {n} files ({name}): {work:?}");
    eprintln!("rename in {n} files: {took:?}");
    let edit = edit.expect("the rename is answered");
    // Deterministic: every module (n), `main` and `util` are edited, so every file was
    // found and read whatever the time taken.
    let changes = edit["changes"].as_object().expect("changes");
    assert_eq!(changes.len(), n + 2, "{name}");
    c.shutdown();
    (took, work)
}

#[test]
fn rename_in_a_big_tree_does_work_linear_in_its_size() {
    // Counted, not timed: a rename read every file and checked the program a number of times
    // that grew with the square of the files when each lookup scanned all the others (11.5 s
    // at this size). Now it reads each file a few times and checks the program a few times
    // per file at most (measured: 4 reads and 2 checks per file in subfolders, 2 reads and
    // no more than a couple of checks flat).
    for (flat, name) in [(false, "rv4_big_sub"), (true, "rv4_big_flat")] {
        let (small, big) = (475, 1900);
        let (_, (small_reads, small_checks)) = big_tree(small, flat, &format!("{name}_small"));
        let (took, (reads, checks)) = big_tree(big, flat, name);
        let files = big as u64 + 2;
        assert!(
            reads <= 6 * files,
            "{name}: {reads} reads for {files} files"
        );
        assert!(
            checks <= 3 * files,
            "{name}: {checks} checks for {files} files"
        );
        // Four times the files, about four times the work (and not sixteen).
        assert!(
            reads <= 5 * small_reads && checks <= 5 * small_checks.max(1) + 2,
            "{name}: {small_reads} reads and {small_checks} checks at {small} files, {reads} and {checks} at {big}"
        );
        // The time is only a safety net for a machine that is far too slow for the counts.
        assert!(
            took < std::time::Duration::from_secs(30),
            "{name}: {took:?}"
        );
    }
}

#[test]
fn a_masked_non_ascii_credential_keeps_the_columns_after_it() {
    // The manifest text the loader keeps for the error printer has the credential masked; the
    // masks must be as long as the characters in UTF-16, or the end column of a diagnostic on
    // the value is wrong (`éé` is two units, a 4-byte character two for itself).
    let dir = temp_dir("masked_columns");
    let manifest =
        "[package]\nname = \"demo\"\n\n[dependencies]\nfoo = { git = \"https://éé😀:p@h/r\" }\n";
    let toml = write(&dir, "colibri.toml", manifest);
    let main_text = "fn main() {}\n";
    let main = write(&dir, "main.colibri", main_text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, main_text);
    let d = c.diags(&toml);
    assert_eq!(d.len(), 1, "{d:?}");
    let value = "\"https://éé😀:p@h/r\"";
    let (line, col) = pos_of(manifest, value);
    let units: u32 = value.encode_utf16().count() as u32;
    assert_eq!(
        d[0]["range"]["start"],
        json!({"line": line, "character": col})
    );
    assert_eq!(
        d[0]["range"]["end"],
        json!({"line": line, "character": col + units}),
        "{d:?}"
    );
    let shown = d[0].to_string();
    assert!(!shown.contains(":p@"), "{shown}");
    c.shutdown();
}

/// Values of a manifest that are not urls and have a credential written in them: the messages
/// about them quote them, and must not show it.
const CREDENTIAL_VALUES: [&str; 18] = [
    "x = { path = \"https://u:SeCrEt@h.invalid/r\" }",
    "x = { path = \"git:SeCrEt@h.invalid:r\" }",
    "x = { git = \"https://h.invalid/r\", branch = \"https://u:SeCrEt@h\" }",
    "x = { git = \"https://h.invalid/r\", tag = \"https://u:SeCrEt@h\" }",
    "x = { git = \"https://h.invalid/r\", rev = \"https://u:SeCrEt@h\" }",
    "x = { version = \"https://u:SeCrEt@h\" }",
    "\"https://u:SeCrEt@h\" = { path = \"p\" }",
    "x = { git = \"https://h.invalid/r\", features = [\"https://u:SeCrEt@h\"] }",
    "x = { path = \"p\", name = \"https://u:SeCrEt@h\" }",
    "x = { path = \"https://u:a/./SeCrEt@h/r\" }",
    "x = { path = \"https://u:a/b/../SeCrEt@h/r\" }",
    "x = { path = \"https://u:a///SeCrEt@h/r\" }",
    "x = { \"https://v:SeCrEt@h\" = \"1\", \"https://v:SeCrEt@h\" = \"2\" }",
    "x = { \"https://v:SeCrEt@h\" = \"1\", \"https://w:SeCrEt@h\" = \"2\"",
    "a = \"git:SeCrEt@h:r\", b = \"https://u:SeCrEt@h/r\", c = \"u:SeCrEt@h\"",
    // A file that does not parse because of an escape.
    "lib = { git = \"https\\u003a//ghp_SeCrEtToKeN@github.com/me/r\" }",
    "lib = { git = \"https\\x3a//ghp_SeCrEtToKeN@github.com/me/r\" }",
    "lib = { git = \"ghp\\u003aSeCrEt@github.com\" }",
];

#[test]
fn a_credential_in_any_value_of_a_manifest_is_in_no_message_about_it() {
    for (i, dependency) in CREDENTIAL_VALUES.iter().enumerate() {
        let dir = temp_dir(&format!("secret_in_messages{i}"));
        let manifest = format!("[package]\nname = \"demo\"\n\n[dependencies]\n{dependency}\n");
        let toml = write(&dir, "colibri.toml", &manifest);
        let main_text = "fn main() {}\n";
        let main = write(&dir, "main.colibri", main_text);
        let mut c = Client::start(Some(&dir), Value::Null);
        c.open(&main, main_text);
        // The manifest is reported on its own file, and on nothing else is it quoted.
        let d = c.diags(&toml);
        assert!(!d.is_empty(), "{dependency}: nothing was reported");
        let shown = c
            .diagnostics
            .values()
            .map(|d| serde_json::to_string(d).unwrap())
            .collect::<String>();
        assert!(!shown.contains("SeCrEt"), "{dependency}: {shown}");
        c.shutdown();
    }
}

#[test]
fn a_local_variable_in_an_open_file_outside_the_folder_is_renamed_in_that_file_only() {
    let top = temp_dir("rename_local_outside");
    let ws = top.join("ws");
    write(&ws, "colibri.toml", "[package]\nname = \"p\"\n");
    write(&ws, "main.colibri", "fn main() {}\n");
    let text = "fn main() {\n    let count = 3\n    print(count + count)\n}\n";
    let other_text = "fn main() {\n    let count = 4\n}\n";
    let outside = write(&top, "elsewhere/script.colibri", text);
    let other = write(&top, "elsewhere/other.colibri", other_text);
    let mut c = Client::start(Some(&ws), Value::Null);
    c.open(&outside, text);
    c.open(&other, other_text);
    let edit = c
        .rename(&outside, pos_of(text, "count = 3"), "total")
        .expect("a local variable of the open document is renamed in it");
    assert_eq!(
        edited(&edit, &outside, text),
        "fn main() {\n    let total = 3\n    print(total + total)\n}\n"
    );
    let files = edit["changes"].as_object().expect("changes");
    assert_eq!(files.len(), 1, "no other file is edited: {edit}");
    assert!(edit["changes"][uri(&other)].is_null());
    c.shutdown();
}

#[test]
fn a_manifest_the_editor_opened_is_not_colibri_source_and_the_server_survives_odd_ones() {
    let dir = temp_dir("manifest_buffer");
    let main_text = "fn main() {}\n";
    let main = write(&dir, "main.colibri", main_text);
    let manifest = "[package]\nname = \"app\"\n\n\nu:SeCrEt@host:r = 1\n";
    let toml = write(&dir, "colibri.toml", "[package]\nname = \"app\"\n");
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, main_text);
    // Never parsed as Colibri: no syntax errors for TOML text; a credential shown nowhere.
    c.open(&toml, manifest);
    let shown: String = c
        .diagnostics
        .values()
        .map(|d| serde_json::to_string(d).unwrap())
        .collect();
    assert!(!shown.contains("SeCrEt"), "{shown}");
    for d in c.diags(&toml) {
        let m = d["message"].as_str().unwrap();
        assert!(!m.contains("expected") || m.contains("not shown"), "{m}");
    }
    // Odd text in a manifest does not stop the server: it answers the next request.
    for odd in [
        "[package]\nname = \"app\"\nffi = 1\n# owner: me@example.com = Jane\n",
        "[package]\nname = \"app\"\n# contact jane@example.com: thanks\n",
        "v = 1\n# me@x = y\n",
        "[package]\nname = \"p1\"\nx = \"\\é\"\n",
        "x = \"\\😀\" # a@b\n",
        "x = \"\\",
    ] {
        c.change(&toml, odd);
        let _ = c.hover(&main, 0, 3);
    }
    assert!(
        c.diags(&toml)
            .iter()
            .all(|d| !d["message"].as_str().unwrap().contains("@"))
    );
    c.shutdown();
}

#[test]
fn no_request_about_a_document_that_is_not_colibri_source_is_answered_from_its_text() {
    let dir = temp_dir("manifest_requests");
    let main_text = "fn main() {\n    let count = 3\n    print(count)\n}\n";
    let main = write(&dir, "main.colibri", main_text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, main_text);
    let mut answers = String::new();
    for (i, text) in [
        "[package]\nname = \"app\"\nurl = \"https://user:SeCrEt@example.invalid/r\"\n",
        "test   \"https://user:SeCrEt@example.invalid/r\"   {\n}\n",
    ]
    .iter()
    .enumerate()
    {
        let toml = write(
            &dir,
            &format!("pkg{i}/colibri.toml"),
            "[package]\nname = \"app\"\n",
        );
        c.open(&toml, text);
        let at =
            json!({"textDocument": {"uri": uri(&toml)}, "position": {"line": 2, "character": 3}});
        let with = |extra: Value| {
            let mut v = at.clone();
            for (k, x) in extra.as_object().unwrap() {
                v[k] = x.clone();
            }
            v
        };
        for (method, params) in [
            (
                "textDocument/formatting",
                json!({"textDocument": {"uri": uri(&toml)}, "options": {"tabSize": 4, "insertSpaces": true}}),
            ),
            (
                "textDocument/documentSymbol",
                json!({"textDocument": {"uri": uri(&toml)}}),
            ),
            ("textDocument/completion", at.clone()),
            ("textDocument/hover", at.clone()),
            ("textDocument/definition", at.clone()),
            (
                "textDocument/references",
                with(json!({"context": {"includeDeclaration": true}})),
            ),
            ("textDocument/prepareRename", at.clone()),
            ("textDocument/rename", with(json!({"newName": "other"}))),
        ] {
            let answer = c.request_raw(method, params).expect(method);
            assert!(
                answer.is_null() || answer == json!([]),
                "{method}: {answer}"
            );
            answers.push_str(&answer.to_string());
        }
    }
    assert!(!answers.contains("SeCrEt"), "{answers}");
    let shown = format!("{:?} {:?} {:?}", c.diagnostics, c.logs, c.shown);
    assert!(!shown.contains("SeCrEt"), "{shown}");
    // The server still answers about a Colibri document.
    let hover = c.hover(&main, 1, 9);
    assert!(
        hover["contents"]["value"].as_str().unwrap().contains("int"),
        "{hover}"
    );
    c.shutdown();
}

#[test]
fn a_rename_never_edits_a_file_outside_the_open_folder_even_through_a_link() {
    // `ws/ext` is a link to a folder outside `ws`: `main` imports `ext.x`, but the file is
    // not in the workspace. Whatever the name renamed, nothing outside is edited.
    let top = temp_dir("rename_outside_link");
    let ws = top.join("ws");
    let x_text =
        "pub fn f() -> int => 1\nfn helper() -> int => 2\npub fn g() -> int => f() + helper()\n";
    let x = write(&top, "out/x.colibri", x_text);
    write(&ws, "colibri.toml", "[package]\nname = \"p\"\n");
    make_link(&top.join("out"), &ws.join("ext"));
    let main_text = "import ext.x\nfn main() {\n    print(x.f())\n}\n";
    let main = write(&ws, "main.colibri", main_text);
    assert_eq!(check_reading(&ws), Ok(()));
    let mut c = Client::start(Some(&ws), Value::Null);
    c.open(&main, main_text);
    // The same file opened by its other name, through the link.
    let linked = ws.join("ext/x.colibri");
    // `f` and `g` are `pub`: other files can name them, and they are declared outside, so the
    // rename is refused. `helper` is private to the file: asked in that very document it edits
    // that document only (by the name the editor has it under), and nothing else.
    for (doc, text, needle, allowed) in [
        (&main, main_text, "f()", false),
        (&x, x_text, "g()", false),
        (&linked, x_text, "g()", false),
        (&linked, x_text, "helper()", true),
        (&x, x_text, "helper()", true),
    ] {
        if doc != &main {
            c.open(doc, text);
        }
        match (c.rename(doc, pos_of(text, needle), "h"), allowed) {
            (Err(e), false) => {
                let why = message(&e);
                assert!(why.contains("outside the open folder"), "{why}");
            }
            (Ok(edit), true) => {
                let changes = edit["changes"].as_object().expect("changes");
                assert_eq!(changes.len(), 1, "only the document is edited: {edit}");
                let (u, _) = changes.iter().next().unwrap();
                assert_eq!(
                    std::fs::canonicalize(uri_path(u)).unwrap(),
                    std::fs::canonicalize(&x).unwrap(),
                    "{u}"
                );
                assert_eq!(
                    edited(&edit, &uri_path(u), x_text),
                    x_text.replace("helper", "h"),
                );
            }
            (other, allowed) => panic!("{needle} (allowed: {allowed}): {other:?}"),
        }
    }
    assert_eq!(std::fs::read_to_string(&x).unwrap(), x_text);
    c.shutdown();
}

#[test]
fn the_refusal_for_left_out_code_names_the_file_by_its_path_in_the_folder() {
    // A workspace can have two files with one name: the message gives the path in the folder.
    let dir = temp_dir("left_out_path");
    write(&dir, "colibri.toml", "[package]\nname = \"demo\"\n");
    write(&dir, "util.colibri", "pub fn other() -> int => 0\n");
    let sub = "pub fn helper(x: int) -> int => x + 1\n@when(os == \"linux\" && os == \"macos\")\npub fn helper(x: int) -> int => x + 2\n";
    write(&dir, "sub/util.colibri", sub);
    let main_text = "import sub.util\nfn main() {\n    print(util.helper(1))\n}\n";
    let main = write(&dir, "main.colibri", main_text);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main, main_text);
    let err = c
        .prepare_rename(&main, pos_of(main_text, "helper(1)"))
        .unwrap_err();
    let message = err["message"].as_str().unwrap();
    assert!(message.contains("`sub/util.colibri` (line 2)"), "{message}");
    assert!(!message.contains('\\'), "{message}");
    c.shutdown();
}

#[test]
fn a_package_and_its_dependency_changed_together_are_each_analysed_as_themselves() {
    let dir = temp_dir("debounce_dependency");
    write(
        &dir,
        "app/colibri.toml",
        "[package]\nname = \"app\"\n\n[dependencies]\nlib = { path = \"../lib\" }\n",
    );
    write(&dir, "lib/colibri.toml", "[package]\nname = \"lib\"\n");
    let lib_text = "pub fn f() -> int {\n    let spare = 1\n    return 2\n}\n";
    let lib = write(&dir, "lib/lib.colibri", lib_text);
    let main_text = "import lib\nfn main() {\n    print(lib.f())\n}\n";
    let main = write(&dir, "app/main.colibri", main_text);
    let mut c = Client::start_debounced(Some(&dir), NEVER);
    c.open(&main, main_text);
    c.open(&lib, lib_text);
    let lints = |c: &Client| -> Vec<String> {
        c.diags(&lib)
            .iter()
            .map(|d| d["message"].as_str().unwrap().to_string())
            .collect()
    };
    assert!(
        lints(&c)
            .iter()
            .any(|m| m.contains("unused variable `spare`")),
        "{:?}",
        lints(&c)
    );
    // Both change before the quiet period ends: the library is analysed as its own package, so
    // its own lint is still there, and the app is not told about the library's code.
    let main2 = "import lib\nfn main() {\n    print(lib.f())\n    print(1)\n}\n";
    let lib2 = "pub fn f() -> int {\n    let spare = 1\n    return 3\n}\n";
    c.change_without_sync(&main, main2);
    c.change_without_sync(&lib, lib2);
    c.sync();
    assert!(
        lints(&c)
            .iter()
            .any(|m| m.contains("unused variable `spare`")),
        "the library's own lints: {:?}",
        lints(&c)
    );
    assert!(c.diags(&main).is_empty(), "{:?}", c.diags(&main));
    c.shutdown();
}

/// An app in `app` that imports the library in `lib`, as the two folders of one workspace.
/// Returns the folder, the main file and the library file.
fn app_with_library(name: &str, lib_text: &str, main_text: &str) -> (PathBuf, PathBuf, PathBuf) {
    let dir = temp_dir(name);
    write(
        &dir,
        "app/colibri.toml",
        "[package]\nname = \"app\"\n\n[dependencies]\nlib = { path = \"../lib\" }\n",
    );
    write(&dir, "lib/colibri.toml", "[package]\nname = \"lib\"\n");
    let lib = write(&dir, "lib/lib.colibri", lib_text);
    let main = write(&dir, "app/main.colibri", main_text);
    (dir, main, lib)
}

const LIB_WITH_A_LINT: &str = "pub fn f() -> int {\n    let spare = 1\n    return 2\n}\n";
const APP_USING_LIB: &str = "import lib\nfn main() {\n    print(lib.f())\n}\n";

fn messages(c: &Client, path: &Path) -> Vec<String> {
    c.diags(path)
        .iter()
        .map(|d| d["message"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn a_dependency_changed_before_its_app_keeps_its_own_lints() {
    let (dir, main, lib) =
        app_with_library("debounce_dependency_first", LIB_WITH_A_LINT, APP_USING_LIB);
    let mut c = Client::start_debounced(Some(&dir), NEVER);
    c.open(&main, APP_USING_LIB);
    c.open(&lib, LIB_WITH_A_LINT);
    // The library is changed first, the app second: the analysis of the app comes last and
    // must not take the library's diagnostics over.
    c.change_without_sync(
        &lib,
        "pub fn f() -> int {\n    let spare = 1\n    return 3\n}\n",
    );
    c.change_without_sync(
        &main,
        "import lib\nfn main() {\n    print(lib.f())\n    print(1)\n}\n",
    );
    c.sync();
    let lints = messages(&c, &lib);
    assert!(
        lints.iter().any(|m| m.contains("unused variable `spare`")),
        "{lints:?}"
    );
    assert!(c.diags(&main).is_empty(), "{:?}", c.diags(&main));
    c.shutdown();
}

#[test]
fn an_edit_of_the_app_alone_leaves_its_open_dependency_its_own_lints() {
    let (dir, main, lib) = app_with_library("debounce_app_alone", LIB_WITH_A_LINT, APP_USING_LIB);
    let mut c = Client::start_debounced(Some(&dir), NEVER);
    c.open(&main, APP_USING_LIB);
    c.open(&lib, LIB_WITH_A_LINT);
    c.change(
        &main,
        "import lib\nfn main() {\n    print(lib.f())\n    print(1)\n}\n",
    );
    let lints = messages(&c, &lib);
    assert!(
        lints.iter().any(|m| m.contains("unused variable `spare`")),
        "{lints:?}"
    );
    // What the library's own analysis says is also what a request about it sees.
    c.change(
        &main,
        "import lib\nfn main() {\n    print(lib.f())\n    print(2)\n}\n",
    );
    let lints = messages(&c, &lib);
    assert!(
        lints.iter().any(|m| m.contains("unused variable `spare`")),
        "{lints:?}"
    );
    c.shutdown();
}

#[test]
fn a_dependency_that_is_not_open_is_published_by_the_analysis_of_its_app() {
    let broken = "pub fn f() -> int {\n    return true\n}\n";
    let (dir, main, lib) = app_with_library("debounce_dependency_closed", broken, APP_USING_LIB);
    let mut c = Client::start_debounced(Some(&dir), NEVER);
    c.open(&main, APP_USING_LIB);
    assert_eq!(c.diags(&lib).len(), 1, "{:?}", c.diags(&lib));
    c.change(
        &main,
        "import lib\nfn main() {\n    print(lib.f())\n    print(1)\n}\n",
    );
    assert_eq!(c.diags(&lib).len(), 1, "{:?}", c.diags(&lib));
    c.shutdown();
}

#[test]
fn closing_an_open_dependency_gives_its_diagnostics_back_to_its_app() {
    let broken = "pub fn f() -> int {\n    return true\n}\n";
    let (dir, main, lib) = app_with_library("debounce_dependency_close", broken, APP_USING_LIB);
    let mut c = Client::start_debounced(Some(&dir), NEVER);
    c.open(&main, APP_USING_LIB);
    c.open(&lib, broken);
    assert_eq!(c.diags(&lib).len(), 1, "{:?}", c.diags(&lib));
    c.change(
        &main,
        "import lib\nfn main() {\n    print(lib.f())\n    print(1)\n}\n",
    );
    c.notify(
        "textDocument/didClose",
        json!({"textDocument": {"uri": uri(&lib)}}),
    );
    c.sync();
    // Nobody holds the closed document's own analysis now; the app's analysis publishes it.
    assert_eq!(c.diags(&lib).len(), 1, "{:?}", c.diags(&lib));
    c.shutdown();
}

/// `vec` is Colibri source embedded in the toolchain (`<std>/vec.colibri`, not a file): the
/// editor reads types and signatures from it, completes its members, and is never sent to it.
#[test]
fn std_source_modules_hover_and_complete_but_have_no_location_and_no_rename() {
    let dir = temp_dir("std_source");
    let file = dir.join("a.colibri");
    let text = "import vec\n\nfn main() {\n    let a = vec.vec2(3, 4)\n    let n = a.len()\n    print(a.x + n)\n}\n";
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, text);
    assert!(c.diags(&file).is_empty(), "{:?}", c.diags(&file));

    // The constructor and a method of a type that the library declares.
    let (l, col) = pos_of(text, "vec2(3");
    assert_eq!(
        hover_text(&c.hover(&file, l, col)),
        "```colibri\nfn std.vec.vec2(x: float, y: float) -> vec2\n```\n\n---\n\n`vec2(x, y, ..)`: an untyped literal, an `f32` or a `float` is accepted, rounded to `f32`."
    );
    let (l, col) = pos_of(text, "len()");
    assert_eq!(
        hover_text(&c.hover(&file, l, col)),
        "```colibri\nfn std.vec.vec2.len(self) -> f32\n```\n\n---\n\nThe length, the square root of `len_sq`."
    );
    let (l, col) = pos_of(text, "x + n");
    assert_eq!(
        hover_text(&c.hover(&file, l, col)),
        "```colibri\nx: f32\n```"
    );

    // Completion offers the module's names and the members of its types.
    let items = c.complete_after(&file, text, "vec.");
    let labels: Vec<&str> = items.iter().filter_map(|i| i["label"].as_str()).collect();
    for want in ["vec2", "ivec4", "from_angle", "angle"] {
        assert!(labels.contains(&want), "{want} in {labels:?}");
    }
    let items = c.complete_after(&file, text, "a.");
    let labels: Vec<&str> = items.iter().filter_map(|i| i["label"].as_str()).collect();
    for want in ["x", "y", "len", "dot", "normalize", "to_ivec"] {
        assert!(labels.contains(&want), "{want} in {labels:?}");
    }

    // The definition is in a text that is not a file, so there is nowhere to go.
    let (l, col) = pos_of(text, "len()");
    let def = c.definition(&file, l, col);
    assert!(def.is_null() || def == json!([]), "{def}");
    let (l, col) = pos_of(text, "vec2(3");
    let def = c.definition(&file, l, col);
    assert!(def.is_null() || def == json!([]), "{def}");

    // Renaming a name that the library declares is refused.
    let err = c
        .rename(&file, pos_of(text, "len()"), "length")
        .unwrap_err();
    let message = err["message"].as_str().unwrap();
    assert!(message.contains("standard library"), "{message}");

    // So is renaming the module itself, at the import and where it is used: there is no file.
    for at in ["vec\n\nfn main", "vec.vec2(3"] {
        let err = c.rename(&file, pos_of(text, at), "vector").unwrap_err();
        assert_eq!(
            err["message"].as_str().unwrap(),
            "`vec` cannot be renamed: it is a module of the standard library, which has no file to rename",
            "{err}"
        );
        let prep = c.request_raw(
            "textDocument/prepareRename",
            json!({"textDocument": {"uri": uri(&file)},
                   "position": {"line": pos_of(text, at).0, "character": pos_of(text, at).1}}),
        );
        let err = prep.unwrap_err();
        assert_eq!(
            err["message"].as_str().unwrap(),
            "`vec` cannot be renamed: it is a module of the standard library, which has no file to rename",
            "{err}"
        );
    }
    c.shutdown();
}

#[test]
fn hover_shows_doc_comments_and_stdlib_docs() {
    let dir = temp_dir("hover_docs");
    let file = dir.join("a.colibri");
    let src = "\
import fs
import math
import rand

/// A 2D point.
struct Point {
    /// Horizontal coordinate.
    x: float
    y: float
}

impl Point {
    /// Scales the point by `k`.
    fn scale(self, k: float) -> Point => Point { x: self.x * k, y: self.y * k }
}

/// Computes the sum of two ints.
fn add(a: int, b: int) -> int => a + b

fn take(p: Point) -> float => p.x

fn main() {
    let p = Point { x: 1.0, y: 2.0 }
    let q = p.scale(2.0)
    let total = add(1, 2)
    let root = math.sqrt(4.0)
    let pi = math.PI
    let stat = fs.stat(\".\").expect(\"stat\")
    let sz = stat.size
    let fs_err = fs.Error.NotFound
    let rng = rand.Rng.new(1)
    let n = rng.int(0, 10)
    print(\"{take(q)} {total} {root} {pi} {sz} {fs_err} {n}\")
}
";
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, src);
    assert!(c.diags(&file).is_empty(), "{:?}", c.diags(&file));

    let shown = |c: &mut Client, needle: &str| {
        let (l, col) = pos_of(src, needle);
        hover_text(&c.hover(&file, l, col))
    };

    // User doc comments: function, struct literal, type annotation, field, method.
    assert_eq!(
        shown(&mut c, "add(1"),
        "```colibri\nfn add(a: int, b: int) -> int\n```\n\n---\n\nComputes the sum of two ints."
    );
    assert_eq!(
        shown(&mut c, "Point { x: 1.0"),
        "```colibri\nstruct Point\n```\n\n---\n\nA 2D point."
    );
    assert_eq!(
        shown(&mut c, "Point) -> float"),
        "```colibri\nstruct Point\n```\n\n---\n\nA 2D point."
    );
    assert_eq!(
        shown(&mut c, "x\n\nfn main"),
        "```colibri\nx: float\n```\n\n---\n\nHorizontal coordinate."
    );
    assert_eq!(
        shown(&mut c, "scale(2.0)"),
        "```colibri\nfn Point.scale(self, k: float) -> Point\n```\n\n---\n\nScales the point by `k`."
    );

    // Rust stdlib docs: function, constant, field, enum variant, associated fn, method.
    assert_eq!(
        shown(&mut c, "sqrt(4.0)"),
        "```colibri\nfn sqrt(x: float) -> float\n```\n\n---\n\nThe square root of `x`; `nan` for a negative number."
    );
    assert_eq!(
        shown(&mut c, "PI\n"),
        "```colibri\nlet PI: float\n```\n\n---\n\nThe ratio of a circle's circumference to its diameter."
    );
    assert_eq!(
        shown(&mut c, "size\n"),
        "```colibri\nsize: int\n```\n\n---\n\nThe size in bytes."
    );
    assert_eq!(
        shown(&mut c, "NotFound"),
        "```colibri\nfs.Error.NotFound: fs.Error\n```\n\n---\n\nThe file or folder is not there."
    );
    assert_eq!(
        shown(&mut c, "new(1)"),
        "```colibri\nfn Rng.new(seed: int) -> rand.Rng\n```\n\n---\n\nA generator for `seed`. Any seed is fine, zero included."
    );
    assert_eq!(
        shown(&mut c, "int(0, 10)"),
        "```colibri\nfn Rng.int(self, lo: int, hi: int) -> int\n```\n\n---\n\nAn `int` from `lo` up to but not including `hi`. An empty range (`lo` not below `hi`) is a panic."
    );

    c.shutdown();
}

#[test]
fn completion_handles_char_literals_escaped_backslashes_and_line_comment_stars() {
    let dir = temp_dir("complete_edge_cases");
    let file = dir.join("a.colibri");
    let mut c = Client::start(Some(&dir), Value::Null);

    // Char-literal member completion: `'a'.|`
    let char_src = "fn main() {\n    'a'.\n}\n";
    c.open(&file, char_src);
    let items = c.complete_after(&file, char_src, "'a'.");
    let names = labels(&items);
    assert!(
        names.contains(&"to_str") && names.contains(&"clone"),
        "{names:?}"
    );

    // String ending with an escaped backslash: `"\\".|`
    let slash_src = "fn main() {\n    \"\\\\\".\n}\n";
    c.change(&file, slash_src);
    let items = c.complete_after(&file, slash_src, "\"\\\\\".");
    let names = labels(&items);
    assert!(
        names.contains(&"len") && names.contains(&"contains"),
        "{names:?}"
    );

    // `/*` inside a `//` line comment does not suppress completion on the next line.
    let comment_src = "fn main() {\n    let local_val = 1\n    // /*\n    loc\n}\n";
    c.change(&file, comment_src);
    let items = c.complete_after(&file, comment_src, "    loc");
    let names = labels(&items);
    assert!(names.contains(&"local_val"), "{names:?}");

    c.shutdown();
}

#[test]
fn qualified_struct_and_enum_patterns_resolve_for_definition_and_references() {
    let dir = temp_dir("qualified_patterns");
    let m_src = "\
pub struct Point { pub x: int, pub y: int }
pub enum Color { Red, Blue }
";
    let m_file = write(&dir, "m.colibri", m_src);
    let main_src = "\
import m

fn inspect_point(p: m.Point) -> int {
    match p {
        m.Point { x, y } => return x + y
    }
}

fn inspect_color(c: m.Color) -> int {
    match c {
        m.Color.Red => return 1
        m.Color.Blue => return 2
    }
}

fn main() {
    let pt = m.Point { x: 1, y: 2 }
    print(\"{inspect_point(pt)} {inspect_color(m.Color.Red)}\")
}
";
    let main_file = write(&dir, "main.colibri", main_src);
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main_file, main_src);
    assert!(c.diags(&main_file).is_empty(), "{:?}", c.diags(&main_file));

    // Go-to-definition from `m.Point { x, y }` pattern.
    let (l, col) = pos_of(main_src, "Point { x, y }");
    let (pl, pc) = pos_of(m_src, "Point {");
    assert_eq!(
        location(&c.definition(&main_file, l, col)),
        (uri(&m_file), pl as u64, pc as u64, pc as u64 + 5)
    );

    // Go-to-definition from `m.Color.Red` pattern (`Color` and `Red`).
    let (l, col) = pos_of(main_src, "Color.Red =>");
    let (cl, cc) = pos_of(m_src, "Color {");
    assert_eq!(
        location(&c.definition(&main_file, l, col)),
        (uri(&m_file), cl as u64, cc as u64, cc as u64 + 5)
    );
    let (l, col) = pos_of(main_src, "Red =>");
    let (rl, rc) = pos_of(m_src, "Red,");
    assert_eq!(
        location(&c.definition(&main_file, l, col)),
        (uri(&m_file), rl as u64, rc as u64, rc as u64 + 3)
    );

    // References to `Color.Red` find declaration, pattern use, and expression use.
    let refs = c.references(&main_file, pos_of(main_src, "Red =>"), true);
    assert_eq!(refs.len(), 3, "{refs:?}");

    // References to `Point` find declaration, type annotation, pattern, and struct literal.
    let refs = c.references(&main_file, pos_of(main_src, "Point { x, y }"), true);
    assert_eq!(refs.len(), 4, "{refs:?}");

    c.shutdown();
}

#[test]
fn signature_help_covers_user_functions_methods_stdlib_and_nesting() {
    let dir = temp_dir("sig_help");
    let file = dir.join("main.colibri");
    let src = "\
import fs
import math

struct Point { x: float, y: float }

impl Point {
    /// Scales the point by `k`.
    fn scale(self, k: float) -> Point => Point { x: self.x * k, y: self.y * k }
}

/// Adds two integers.
fn add(a: int, b: int) -> int => a + b

fn foo(x: int, y: int) -> int => x * y

fn main() {
    let p = Point { x: 1.0, y: 2.0 }
    let total = add(foo(1, 2), 3)
    let q = p.scale(2.0)
    let c = math.clamp(5, 0, 10)
    let r = fs.read(\"a.txt\") or \"\"
    print(\"{total} {q.x} {c} {r}\")
}
";
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, src);
    assert!(c.diags(&file).is_empty(), "{:?}", c.diags(&file));

    // User function with `///` doc, activeParameter 0 vs 1 across nested `foo(1, 2)`.
    let sh0 = c.signature_help(&file, pos_after(src, "let total = add("));
    assert_eq!(sh0["activeParameter"], 0, "{sh0}");
    let sig0 = &sh0["signatures"][0];
    assert_eq!(sig0["label"], "fn add(a: int, b: int) -> int");
    assert_eq!(
        sig0["parameters"],
        json!([{"label": "a: int"}, {"label": "b: int"}])
    );
    assert!(
        sig0["documentation"]["value"]
            .as_str()
            .unwrap()
            .contains("Adds two integers.")
    );

    let sh_nested = c.signature_help(&file, pos_after(src, "foo(1, "));
    assert_eq!(sh_nested["activeParameter"], 1, "{sh_nested}");
    assert_eq!(
        sh_nested["signatures"][0]["label"],
        "fn foo(x: int, y: int) -> int"
    );

    let sh1 = c.signature_help(&file, pos_after(src, "add(foo(1, 2), "));
    assert_eq!(sh1["activeParameter"], 1, "{sh1}");
    assert_eq!(
        sh1["signatures"][0]["label"],
        "fn add(a: int, b: int) -> int"
    );

    // Method call on `Point` (with `self` stripped and `///` doc).
    let sh_method = c.signature_help(&file, pos_after(src, "p.scale("));
    assert_eq!(sh_method["activeParameter"], 0, "{sh_method}");
    assert_eq!(
        sh_method["signatures"][0]["parameters"],
        json!([{"label": "k: float"}])
    );
    assert!(
        sh_method["signatures"][0]["documentation"]["value"]
            .as_str()
            .unwrap()
            .contains("Scales the point by `k`.")
    );

    // Stdlib calls: `math.clamp` and `fs.read`.
    let sh_clamp = c.signature_help(&file, pos_after(src, "math.clamp(5, 0, "));
    assert_eq!(sh_clamp["activeParameter"], 2, "{sh_clamp}");
    assert_eq!(
        sh_clamp["signatures"][0]["parameters"],
        json!([{"label": "x: int"}, {"label": "lo: int"}, {"label": "hi: int"}])
    );
    assert!(
        !sh_clamp["signatures"][0]["documentation"]["value"]
            .as_str()
            .unwrap()
            .is_empty()
    );

    let sh_fs = c.signature_help(&file, pos_after(src, "fs.read(\"a"));
    assert_eq!(sh_fs["activeParameter"], 0, "{sh_fs}");
    assert_eq!(
        sh_fs["signatures"][0]["parameters"],
        json!([{"label": "path: str"}])
    );
    assert!(
        !sh_fs["signatures"][0]["documentation"]["value"]
            .as_str()
            .unwrap()
            .is_empty()
    );

    // Unclosed calls while actively typing (`add(foo(1, 2), |`, `p.scale(|`, `math.clamp(5, |`).
    let typing = "\
import math

struct Point { x: float, y: float }

impl Point {
    /// Scales the point by `k`.
    fn scale(self, k: float) -> Point => Point { x: self.x * k, y: self.y * k }
}

/// Adds two integers.
fn add(a: int, b: int) -> int => a + b

fn foo(x: int, y: int) -> int => x * y

fn main() {
    let p = Point { x: 1.0, y: 2.0 }
    add(foo(1, 2), 
}
";
    c.change(&file, typing);
    let sh_unclosed = c.signature_help(&file, pos_after(typing, "add(foo(1, 2), "));
    assert_eq!(sh_unclosed["activeParameter"], 1, "{sh_unclosed}");
    assert_eq!(
        sh_unclosed["signatures"][0]["label"],
        "fn add(a: int, b: int) -> int"
    );

    let typing_method = typing.replace("add(foo(1, 2), ", "p.scale(");
    c.change(&file, &typing_method);
    let sh_unclosed_method = c.signature_help(&file, pos_after(&typing_method, "p.scale("));
    assert_eq!(
        sh_unclosed_method["activeParameter"], 0,
        "{sh_unclosed_method}"
    );
    assert_eq!(
        sh_unclosed_method["signatures"][0]["parameters"],
        json!([{"label": "k: float"}])
    );
    assert!(
        sh_unclosed_method["signatures"][0]["documentation"]["value"]
            .as_str()
            .unwrap()
            .contains("Scales the point by `k`.")
    );

    let typing_std = typing.replace("add(foo(1, 2), ", "math.clamp(5, ");
    c.change(&file, &typing_std);
    let sh_unclosed_std = c.signature_help(&file, pos_after(&typing_std, "math.clamp(5, "));
    assert_eq!(sh_unclosed_std["activeParameter"], 1, "{sh_unclosed_std}");
    assert_eq!(
        sh_unclosed_std["signatures"][0]["parameters"],
        json!([{"label": "x: int"}, {"label": "lo: int"}, {"label": "hi: int"}])
    );

    c.shutdown();
}

#[test]
fn workspace_symbol_searches_across_package_files_case_insensitively() {
    let dir = temp_dir("ws_symbols");
    write(&dir, "colibri.toml", "[package]\nname = \"demo\"\n");
    let main_src = "\
import model

const APP_VERSION = 1

fn run_app() {
    let p = model.Point { x: 1, y: 2 }
    print(p.sum_coords())
}
";
    let model_src = "\
pub struct Point { pub x: int, pub y: int }

impl Point {
    pub fn sum_coords(self) -> int => self.x + self.y
}

pub enum Status { Ok, Err }

pub interface Named {
    fn label(self) -> str
}

pub type Count = int
";
    let extra_src = "pub fn helper_util() -> int => 42\n";
    let main_file = write(&dir, "main.colibri", main_src);
    let model_file = write(&dir, "model.colibri", model_src);
    let extra_file = write(&dir, "extra.colibri", extra_src);

    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main_file, main_src);
    assert!(c.diags(&main_file).is_empty(), "{:?}", c.diags(&main_file));

    let all = c.workspace_symbols("");
    let names: Vec<&str> = all.iter().map(|s| s["name"].as_str().unwrap()).collect();
    for expected in [
        "APP_VERSION",
        "run_app",
        "Point",
        "sum_coords",
        "Status",
        "Named",
        "label",
        "Count",
        "helper_util",
    ] {
        assert!(names.contains(&expected), "missing {expected} in {names:?}");
    }
    // No synthetic `<std>` files leak into workspace symbols.
    assert!(
        all.iter()
            .all(|s| !s["location"]["uri"].as_str().unwrap().contains("<std>"))
    );

    // Case-insensitive substring match across files.
    let points = c.workspace_symbols("POINT");
    assert_eq!(points.len(), 1, "{points:?}");
    assert_eq!(points[0]["name"], "Point");
    assert_eq!(points[0]["location"]["uri"], uri(&model_file));

    let coords = c.workspace_symbols("COORD");
    assert_eq!(coords.len(), 1, "{coords:?}");
    assert_eq!(coords[0]["name"], "sum_coords");
    assert_eq!(coords[0]["containerName"], "Point");

    let helpers = c.workspace_symbols("helper");
    assert_eq!(helpers.len(), 1, "{helpers:?}");
    assert_eq!(helpers[0]["name"], "helper_util");
    assert_eq!(helpers[0]["location"]["uri"], uri(&extra_file));

    c.shutdown();
}

#[test]
fn code_action_offers_quick_fixes_for_unused_variable_mut_and_result() {
    let dir = temp_dir("code_actions");
    let file = dir.join("a.colibri");
    let src = "\
fn fallible() -> Result[int] => ok(1)

fn main() {
    let unused_var = 1
    let mut no_assign = 2
    print(no_assign)
    fallible()
}
";
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, src);
    let diags = c.diags(&file);
    assert_eq!(diags.len(), 3, "{diags:?}");

    // Unused variable -> Prefix with `_`.
    let var_pos = pos_of(src, "unused_var");
    let actions = c.code_actions(&file, var_pos, pos_after(src, "unused_var"));
    let fix_var = actions
        .iter()
        .find(|a| a["title"] == "Prefix `unused_var` with `_`")
        .unwrap_or_else(|| panic!("no unused variable quick fix in {actions:?}"));
    assert_eq!(fix_var["kind"], "quickfix");
    let after_var = apply_edits(&fix_var["edit"], &file, src);
    assert!(after_var.contains("let _unused_var = 1"), "{after_var}");

    // Unused `mut` -> Remove `mut`.
    let mut_pos = pos_of(src, "no_assign");
    let actions = c.code_actions(&file, mut_pos, pos_after(src, "no_assign"));
    let fix_mut = actions
        .iter()
        .find(|a| a["title"] == "Remove `mut`")
        .unwrap_or_else(|| panic!("no unused mut quick fix in {actions:?}"));
    assert_eq!(fix_mut["kind"], "quickfix");
    let after_mut = apply_edits(&fix_mut["edit"], &file, src);
    assert!(after_mut.contains("    let no_assign = 2"), "{after_mut}");

    // Unused `Result` -> Ignore with `let _ = ...`.
    let res_pos = pos_of(src, "fallible()\n");
    let actions = c.code_actions(&file, res_pos, (res_pos.0, res_pos.1 + 10));
    let fix_res = actions
        .iter()
        .find(|a| a["title"] == "Ignore with `let _ = ...`")
        .unwrap_or_else(|| panic!("no unused Result quick fix in {actions:?}"));
    assert_eq!(fix_res["kind"], "quickfix");
    let after_res = apply_edits(&fix_res["edit"], &file, src);
    assert!(after_res.contains("    let _ = fallible()"), "{after_res}");

    // Applying all three fixes resolves every warning.
    let fixed = apply_edits(&fix_res["edit"], &file, &after_mut);
    let fixed = apply_edits(&fix_var["edit"], &file, &fixed);
    c.change(&file, &fixed);
    assert!(c.diags(&file).is_empty(), "{:?}", c.diags(&file));

    c.shutdown();
}

#[test]
fn the_only_filter_of_code_actions_matches_whole_kinds() {
    let dir = temp_dir("code_actions_only");
    let file = dir.join("a.colibri");
    let src = "fn main() {\n    let unused_var = 1\n}\n";
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, src);
    assert_eq!(c.diags(&file).len(), 1);
    let at = pos_of(src, "unused_var");
    let end = pos_after(src, "unused_var");
    for only in [&["quickfix"][..], &[""][..], &["refactor", "quickfix"][..]] {
        let actions = c.code_actions_only(&file, at, end, only);
        assert_eq!(actions.len(), 1, "only {only:?}: {actions:?}");
    }
    // A prefix of the kind's name is not the kind, and nor is a kind below it.
    for only in [
        &["q"][..],
        &["quick"][..],
        &["quickfix.extra"][..],
        &["refactor"][..],
    ] {
        let actions = c.code_actions_only(&file, at, end, only);
        assert!(actions.is_empty(), "only {only:?}: {actions:?}");
    }
    c.shutdown();
}

#[test]
fn ignoring_an_unused_result_in_a_match_arm_wraps_it_in_a_block() {
    let dir = temp_dir("code_actions_arm");
    let file = dir.join("a.colibri");
    let src = "\
fn fallible() -> Result[int] => ok(1)

fn main() {
    let n = 1
    match n {
        1 => fallible()
        _ => {}
    }
}
";
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, src);
    let diags = c.diags(&file);
    assert_eq!(diags.len(), 1, "{diags:?}");
    let at = pos_of(src, "fallible()\n");
    let actions = c.code_actions(&file, at, (at.0, at.1 + 10));
    let fix = actions
        .iter()
        .find(|a| a["title"] == "Ignore with `let _ = ...`")
        .unwrap_or_else(|| panic!("no quick fix in {actions:?}"));
    let fixed = apply_edits(&fix["edit"], &file, src);
    assert!(fixed.contains("1 => { let _ = fallible() }"), "{fixed}");
    c.change(&file, &fixed);
    assert!(c.diags(&file).is_empty(), "{:?}", c.diags(&file));
    c.shutdown();
}

#[test]
fn ignoring_an_unused_result_in_a_closure_body_gives_code_that_checks() {
    let dir = temp_dir("code_actions_closure");
    let file = dir.join("a.colibri");
    // Arrow closures (whose `=>` cannot be followed by a block), a block closure, a match arm
    // body after a comment, and an arrow closure in a match arm.
    let src = "\
fn fallible() -> Result[int] => ok(1)

fn main() {
    let n = 1
    let k: fn() = fn() => fallible()
    [1, 2].for_each(fn(x: int) use(n) => fallible())
    let g = fn() { fallible() }
    match n {
        1 => /* c */ fallible()
        _ => [3].for_each(fn(y: int) => fallible())
    }
    k()
    g()
}
";
    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&file, src);
    let mut text = src.to_string();
    // Fix one warning at a time, as an editor would, until none is left.
    for _ in 0..6 {
        let diags = c.diags(&file);
        let Some(d) = diags.first() else { break };
        let start = (
            d["range"]["start"]["line"].as_u64().unwrap() as u32,
            d["range"]["start"]["character"].as_u64().unwrap() as u32,
        );
        let end = (
            d["range"]["end"]["line"].as_u64().unwrap() as u32,
            d["range"]["end"]["character"].as_u64().unwrap() as u32,
        );
        let actions = c.code_actions(&file, start, end);
        let fix = actions
            .iter()
            .find(|a| a["title"] == "Ignore with `let _ = ...`")
            .unwrap_or_else(|| panic!("no quick fix for {d:?} in {actions:?}"));
        text = apply_edits(&fix["edit"], &file, &text);
        c.change(&file, &text);
    }
    assert!(c.diags(&file).is_empty(), "{text}\n{:?}", c.diags(&file));
    for want in [
        "let k: fn() = fn() { let _ = fallible() }",
        "for_each(fn(x: int) use(n) { let _ = fallible() })",
        "let g = fn() { let _ = fallible() }",
        "1 => /* c */ { let _ = fallible() }",
        "_ => [3].for_each(fn(y: int) { let _ = fallible() })",
    ] {
        assert!(text.contains(want), "no `{want}` in:\n{text}");
    }
    c.shutdown();
}

#[test]
fn multi_root_workspace_folders_allow_rename_across_second_folder() {
    let top = temp_dir("multi_root");
    let ws1 = top.join("ws1");
    let ws2 = top.join("ws2");

    write(
        &ws1,
        "colibri.toml",
        "[package]\nname = \"app1\"\n\n[dependencies]\nutil = { path = \"../ws2\" }\n",
    );
    let main1_src = "import util\n\nfn main() {\n    print(util.compute(10))\n}\n";
    let main1 = write(&ws1, "main.colibri", main1_src);

    write(&ws2, "colibri.toml", "[package]\nname = \"util\"\n");
    let util_src = "pub fn compute(x: int) -> int => x + 1\n";
    let util_file = write(&ws2, "lib.colibri", util_src);
    let helper2_src = "import lib\n\npub fn doubled() -> int => lib.compute(5) * 2\n";
    let helper2 = write(&ws2, "helper.colibri", helper2_src);

    let mut c = Client::start_folders(&[&ws1, &ws2], Value::Null);
    c.open(&util_file, util_src);
    c.open(&main1, main1_src);

    // Rename inside the second workspace folder (`ws2`) and across its dependent in `ws1`.
    let edit = c
        .rename(&util_file, pos_of(util_src, "compute(x"), "calc")
        .expect("rename across multi-root folders succeeds");
    assert_eq!(
        apply_edits(&edit, &util_file, util_src),
        util_src.replace("compute", "calc")
    );
    assert_eq!(
        apply_edits(&edit, &helper2, helper2_src),
        helper2_src.replace("compute", "calc")
    );
    assert_eq!(
        apply_edits(&edit, &main1, main1_src),
        main1_src.replace("compute", "calc")
    );

    // Workspace symbols also span both workspace folders.
    let syms = c.workspace_symbols("");
    let names: Vec<&str> = syms.iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"main"), "{names:?}");
    assert!(names.contains(&"compute"), "{names:?}");
    assert!(names.contains(&"doubled"), "{names:?}");

    c.shutdown();
}

#[test]
fn workspace_symbol_finds_unopened_files_in_nested_subpackages() {
    let dir = temp_dir("ws_symbols_subpkg");
    write(&dir, "colibri.toml", "[package]\nname = \"root_pkg\"\n");
    let main_src = "fn root_entry() -> int => 1\n";
    let main_file = write(&dir, "main.colibri", main_src);

    // Nested subpackage with its own `colibri.toml` (not opened in the editor).
    write(
        &dir,
        "subpkg/colibri.toml",
        "[package]\nname = \"subpkg\"\n",
    );
    let sub_src = "\
pub struct NestedSubType { pub x: int }

pub fn nested_subpackage_fn() -> int => 7
";
    let sub_file = write(&dir, "subpkg/sub_mod.colibri", sub_src);

    // Folders that the workspace symbol walker must still skip.
    write(
        &dir,
        "target/ignored_target.colibri",
        "pub fn ignored_target_fn() {}\n",
    );
    write(
        &dir,
        "node_modules/ignored_nm.colibri",
        "pub fn ignored_nm_fn() {}\n",
    );
    write(
        &dir,
        ".hidden/ignored_dot.colibri",
        "pub fn ignored_dot_fn() {}\n",
    );

    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&main_file, main_src);

    let syms = c.workspace_symbols("nested");
    let names: Vec<&str> = syms.iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"NestedSubType"), "{names:?}");
    assert!(names.contains(&"nested_subpackage_fn"), "{names:?}");
    assert!(
        syms.iter().all(|s| s["location"]["uri"] == uri(&sub_file)),
        "{syms:?}"
    );

    let ignored = c.workspace_symbols("ignored_");
    assert!(ignored.is_empty(), "{ignored:?}");

    c.shutdown();
}

#[test]
fn closing_dirty_manifest_or_cbi_restores_disk_state_in_open_docs() {
    // 1. Unsaved `.cbi` edits are discarded when closed.
    let dir = temp_dir("close_dirty_cbi");
    let mut vm1 = colibri_runtime::Vm::builder().build();
    vm1.register_fn("engine_add", |a: i64, b: i64| a + b)
        .unwrap();
    let disk_cbi = vm1.interface_text();
    vm1.register_fn("engine_extra", |x: i64| x).unwrap();
    let dirty_cbi = vm1.interface_text();
    let cbi = write(&dir, "engine.cbi", &disk_cbi);
    let main_src = "\
fn main() {
    let _ = engine_add(1, 2)
    let _ = engine_extra(3)
}
";
    let main = write(&dir, "main.colibri", main_src);
    let mut c = Client::start(Some(&dir), json!({"interfaces": ["engine.cbi"]}));
    c.open(&main, main_src);
    assert!(
        !c.diags(&main).is_empty(),
        "engine_extra is missing on disk"
    );

    c.open(&cbi, &dirty_cbi);
    assert!(c.diags(&main).is_empty(), "{:?}", c.diags(&main));

    close(&mut c, &cbi);
    assert!(
        !c.diags(&main).is_empty(),
        "closing dirty .cbi must restore disk diagnostics"
    );
    c.shutdown();

    // 2. Unsaved `colibri.toml` edits are discarded when closed.
    let dir = temp_dir("close_dirty_manifest");
    write(&dir, "lib/colibri.toml", "[package]\nname = \"lib\"\n");
    write(&dir, "lib/lib.colibri", "pub fn answer() -> int => 42\n");
    let manifest = write(&dir, "app/colibri.toml", "[package]\nname = \"app\"\n");
    let app_src = "import lib\nfn main() {\n    print(lib.answer())\n}\n";
    let app_main = write(&dir, "app/main.colibri", app_src);

    let mut c = Client::start(Some(&dir), Value::Null);
    c.open(&app_main, app_src);
    assert!(
        !c.diags(&app_main).is_empty(),
        "lib dependency missing on disk"
    );

    c.open(
        &manifest,
        "[package]\nname = \"app\"\n\n[dependencies]\nlib = { path = \"../lib\" }\n",
    );
    assert!(c.diags(&app_main).is_empty(), "{:?}", c.diags(&app_main));

    close(&mut c, &manifest);
    assert!(
        !c.diags(&app_main).is_empty(),
        "closing dirty colibri.toml must restore disk diagnostics"
    );
    c.shutdown();
}
