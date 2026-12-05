//! The analysis of the language server as a library: what hover, completion and diagnostics
//! know, asked of a piece of source text without the protocol.
//!
//! ```
//! use colibri_lsp::{Analysis, Options};
//!
//! // The host's interface, as the host's `Vm` writes it.
//! let mut vm = colibri_runtime::Vm::builder().build();
//! vm.register_fn("host_answer", || 42i64).unwrap();
//!
//! let mut analysis = Analysis::new(Options::new().interface_text(vm.interface_text()));
//! let source = "let x: int = host_answer()\nprint(x)\n";
//! assert!(analysis.diagnostics(source).is_empty());
//! let hover = analysis.hover(source, source.find("host_answer").unwrap()).unwrap();
//! assert!(hover.markdown.contains("fn host_answer() -> int"));
//! let items = analysis.completions("let y = host_", "let y = host_".len());
//! assert!(items.iter().any(|i| i.label == "host_answer"));
//! ```
//!
//! # Positions
//!
//! Every offset, in and out, is a **byte offset into the UTF-8 source text** (so it is an index
//! into the `&str` the host holds). An offset that falls inside a character is taken as the
//! start of that character, and one past the end as the end of the text. The protocol's
//! UTF-16 positions stay in the server; [`position_of`] and [`offset_at`] convert for a host
//! whose editor counts lines and UTF-16 units.
//!
//! The source is checked as one script (`script.colibri`) of its own: it can use the standard
//! library and the host modules the interfaces describe, and nothing else.

use std::collections::HashMap;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;

use colibri_check::DEFAULT_STACK_BUDGET;
use colibri_syntax::Severity as CheckSeverity;
use lsp_types::Position;

use crate::analysis::{self as checker, Overlay, Settings, canon};
use crate::convert::LineIndex;
use crate::query;

/// A completion item: [`lsp_types::CompletionItem`], re-exported. It carries a label, kind,
/// detail, documentation and the text to insert, and no position, so it is the same in every
/// offset convention.
pub use lsp_types::CompletionItem;

/// An interface (`.cbi`) that describes a host's modules and functions, as
/// `Vm::interface_text` writes it.
#[derive(Clone, Debug)]
pub enum Interface {
    /// The text of the interface.
    Text(String),
    /// A file to read it from, when the analysis needs it.
    File(PathBuf),
}

/// What an [`Analysis`] is told about the host.
#[derive(Clone, Debug)]
pub struct Options {
    /// The host's interfaces: the same `.cbi` files the server gets in its
    /// `initializationOptions`.
    pub interfaces: Vec<Interface>,
    /// How much native stack checking may use. [`DEFAULT_STACK_BUDGET`] by default.
    pub stack_budget: usize,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            interfaces: Vec::new(),
            stack_budget: DEFAULT_STACK_BUDGET,
        }
    }
}

impl Options {
    /// No host interfaces: only the standard library.
    pub fn new() -> Options {
        Options::default()
    }

    /// Adds an interface given as text.
    pub fn interface_text(mut self, text: impl Into<String>) -> Options {
        self.interfaces.push(Interface::Text(text.into()));
        self
    }

    /// Adds an interface to be read from a file.
    pub fn interface_file(mut self, path: impl Into<PathBuf>) -> Options {
        self.interfaces.push(Interface::File(path.into()));
        self
    }
}

/// How serious a [`Diagnostic`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

/// A diagnostic of the source that was checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    /// The bytes it is about.
    pub range: Range<usize>,
    pub severity: Severity,
    /// The message, with `hint: ..` on a line after it when the checker has one.
    pub message: String,
    /// Unused code: an editor shows it faded.
    pub unnecessary: bool,
    /// A use of a deprecated name: an editor shows it struck through.
    pub deprecated: bool,
    /// Other places in the same source that the message points to.
    pub related: Vec<Related>,
}

/// Another place a [`Diagnostic`] points to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Related {
    pub range: Range<usize>,
    pub message: String,
}

/// What hover shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hover {
    /// Markdown: a `colibri` code block with the type or signature, and a deprecation note.
    pub markdown: String,
    /// The bytes the hover is about.
    pub range: Range<usize>,
}

/// The analysis of one source text after another, with the host's interfaces known.
///
/// The last text is kept, so asking for diagnostics, hover and completions of the same text
/// checks it once. It is not `Send`: keep it on the thread that made it.
pub struct Analysis {
    settings: Settings,
    /// The interfaces given as text, and the text being analysed, by canonical path.
    buffers: HashMap<PathBuf, String>,
    doc: PathBuf,
    /// The last text checked, and the result.
    latest: Option<(String, Rc<checker::Analysis>)>,
    /// The last result that had types, with its text: what completion falls back on while the
    /// source does not check.
    good: Option<(String, Rc<checker::Analysis>)>,
    problems: Vec<String>,
}

/// A folder no real file is in, so the interfaces and the script are only what the host gave.
fn virtual_root() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from("C:\\__colibri_analysis__")
    } else {
        PathBuf::from("/__colibri_analysis__")
    }
}

impl Analysis {
    /// An analysis that knows the standard library and `options`' interfaces. Nothing is read
    /// until the first question.
    pub fn new(options: Options) -> Analysis {
        let root = virtual_root();
        let mut buffers = HashMap::new();
        let mut interfaces = Vec::new();
        for (n, interface) in options.interfaces.into_iter().enumerate() {
            match interface {
                Interface::Text(text) => {
                    let path = canon(&root.join(format!("interface-{n}.cbi")));
                    buffers.insert(path.clone(), text);
                    interfaces.push(path);
                }
                Interface::File(path) => interfaces.push(path),
            }
        }
        Analysis {
            settings: Settings {
                stack_budget: options.stack_budget,
                interfaces,
                root: None,
                root_shown: None,
            },
            buffers,
            doc: canon(&root.join("script.colibri")),
            latest: None,
            good: None,
            problems: Vec::new(),
        }
    }

    /// The interfaces that could not be read or parsed, as messages, after the questions asked
    /// so far (the analysis carries on without them).
    pub fn interface_problems(&self) -> &[String] {
        &self.problems
    }

    /// Checks `source`, unless it is the text checked last.
    fn check(&mut self, source: &str) -> Rc<checker::Analysis> {
        if let Some((text, analysis)) = &self.latest
            && text == source
        {
            return analysis.clone();
        }
        self.buffers.insert(self.doc.clone(), source.to_string());
        let (analysis, problems) =
            checker::analyze(&self.doc, &Overlay::new(&self.buffers), &self.settings);
        for (path, message) in problems {
            let shown = format!("{}: {message}", path.display());
            if !self.problems.contains(&shown) {
                self.problems.push(shown);
            }
        }
        let analysis = Rc::new(analysis);
        if !analysis.insight.facts().is_empty() {
            self.good = Some((source.to_string(), analysis.clone()));
        }
        self.latest = Some((source.to_string(), analysis.clone()));
        analysis
    }

    /// The errors and warnings of `source`.
    pub fn diagnostics(&mut self, source: &str) -> Vec<Diagnostic> {
        let analysis = self.check(source);
        let Some(file) = analysis.file_of(&self.doc) else {
            return Vec::new();
        };
        let range = |span: colibri_syntax::Span| span.start as usize..span.end as usize;
        query::notes(&analysis, file)
            .into_iter()
            .map(|note| Diagnostic {
                range: range(note.span),
                severity: match note.severity {
                    CheckSeverity::Error => Severity::Error,
                    CheckSeverity::Warning => Severity::Warning,
                },
                message: note.message,
                unnecessary: note.unnecessary,
                deprecated: note.deprecated,
                related: note
                    .related
                    .iter()
                    .filter(|(span, _)| span.file == file)
                    .map(|(span, message)| Related {
                        range: range(*span),
                        message: message.clone(),
                    })
                    .collect(),
            })
            .collect()
    }

    /// The type or signature of the name at `offset`.
    pub fn hover(&mut self, source: &str, offset: usize) -> Option<Hover> {
        let analysis = self.check(source);
        let found = query::hover(&analysis, &self.doc, floor(source, offset))?;
        Some(Hover {
            markdown: found.markdown,
            range: found.start..found.end,
        })
    }

    /// Where the name at `offset` is defined, when that is in `source` itself (a name from
    /// the standard library or from a host interface has no place in it).
    pub fn definition(&mut self, source: &str, offset: usize) -> Option<Range<usize>> {
        let analysis = self.check(source);
        let found = query::definition(&analysis, &self.doc, floor(source, offset))?;
        (found.path == self.doc).then_some(found.start..found.end)
    }

    /// What can be written at `offset`: names in scope, members after a `.`, variants after
    /// `.` where an enum is expected. Works while the source does not check (a half-typed line
    /// is the usual case).
    pub fn completions(&mut self, source: &str, offset: usize) -> Vec<CompletionItem> {
        let analysis = self.check(source);
        let good = self.good.as_ref().map(|(t, a)| (t.as_str(), &**a));
        query::completions(
            &self.doc,
            source,
            floor(source, offset),
            Some(&analysis),
            good,
            &self.buffers,
            &self.settings,
        )
        .unwrap_or_default()
    }
}

/// `offset` clamped to the text and moved back to a character boundary.
fn floor(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// The zero-based line and UTF-16 column of a byte offset, as an editor that follows the
/// language server protocol counts.
pub fn position_of(source: &str, offset: usize) -> (u32, u32) {
    let p = LineIndex::new(source).position(offset);
    (p.line, p.character)
}

/// The byte offset of a zero-based line and UTF-16 column (past the end of a line, its end;
/// past the last line, the end of the text).
pub fn offset_at(source: &str, line: u32, column: u32) -> usize {
    LineIndex::new(source).offset(Position::new(line, column))
}
