//! An embeddable REPL session (ARCHITECTURE §21): what `colibri repl` does between two entries.
//!
//! The session is one growing program. `Repl::items` holds the source of every declaration
//! and module-level binding entered so far; each entry is checked together with all of them
//! (`Vm::session_check`) and, if it checks, put to work in the running `Vm`
//! (`Vm::session_commit`), which keeps the module-level values and runs only the new code.
//!
//! Nothing is printed here: values, warnings and errors come back as text for the host (a
//! console widget, a terminal) to show. Reading lines, history and `:commands` are the host's.

use std::fmt;

use colibri_syntax::ast::{BindKind, ItemKind, PatKind, StmtKind, TopLevel};
use colibri_syntax::{FileId, parse_file};

use crate::repl_input::is_complete;
use crate::{Diagnostic, Error, Report, SessionCheck, SessionError, Vm};

/// The name of the module-level value that holds the result of an expression entry.
const LAST: &str = "__last";

/// Where warnings go as they are found.
type Sink = Box<dyn FnMut(&str)>;

/// An embeddable REPL session over a [`Vm`]: entries keep their declarations, bindings and
/// locals between calls, as in `colibri repl`. Like the `Vm`, it is not `Send`: keep it on the
/// thread that made it.
///
/// ```
/// use colibri_runtime::{Repl, Vm};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let mut repl = Repl::new(Vm::builder().build())?;
/// assert_eq!(repl.eval("let x = 20")?, None);
/// assert_eq!(repl.eval("x + 1")?.as_deref(), Some("= 21 : int"));
/// # Ok(())
/// # }
/// ```
pub struct Repl {
    vm: Vm,
    items: Vec<Item>,
    /// Numbers the `__entry_N` functions that keep an entry's closures alive.
    entries: u32,
    color: bool,
    last_tick: f64,
    /// Text for the host's stderr: warnings, notes and errors of the entry being run.
    notes: String,
    /// Where warnings go the moment they are found, if the host set one.
    sink: Option<Sink>,
    /// The value of the entry being run, when it is an expression.
    value: Option<ReplValue>,
    /// The first failure of the entry being run, in parts.
    failure: Option<Failure>,
    /// The text of the entry being run, and the piece of it that is being checked.
    entry: String,
    piece: std::ops::Range<usize>,
}

/// A failure in parts, before it gets its rendered text.
struct Failure {
    kind: ReplErrorKind,
    message: String,
    span: Option<(u32, u32)>,
}

/// `(offset in the block of text, offset in the piece of the entry, length)`: where a block of
/// the program text that the checker sees came from, to point an error back at what was typed.
type Origin = (usize, usize, usize);

/// The value of an expression entry: [`fmt::Display`] is `= value : type`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReplValue {
    /// The value as Colibri prints it (a string is quoted).
    pub value: String,
    /// Its type as written in source.
    pub ty: String,
}

impl fmt::Display for ReplValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "= {} : {}", self.value, self.ty)
    }
}

/// What a successful entry produced.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReplOutput {
    /// The value, when the entry was one expression that has one.
    pub value: Option<ReplValue>,
    /// Rendered warnings and notes about the entry (empty when there are none, or when a
    /// [`Repl::set_warning_sink`] took them).
    pub notes: String,
}

/// What kind of failure a [`ReplError`] is: where in the life of an entry it went wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ReplErrorKind {
    /// The text is not a whole entry yet (an open bracket, a trailing operator, attributes with
    /// no item): a console reads another line ([`Repl::is_complete`] says the same before the
    /// entry is run). Nothing ran.
    Incomplete,
    /// The text does not parse (or has a lexical error, such as an unterminated string). Nothing
    /// ran.
    Syntax,
    /// The text parses, but the checker refused it (a type error, an unknown name, a name that
    /// cannot be redefined) or the session could not take it. Nothing ran.
    Check,
    /// The entry ran and failed: a panic, an exhausted instruction budget or memory limit, a
    /// `defer` that failed, or a coroutine ([`Repl::run_due`]) that failed.
    Runtime,
    /// The host cancelled the run through a [`CancelHandle`](crate::CancelHandle)
    /// ([`Error::Cancelled`]).
    Cancelled,
}

/// Why an entry (or a piece of one) was not taken: the rendered diagnostics, ending in a line
/// break ([`ReplError::rendered`]), and the same in parts for a host that points at the entry in
/// its own UI: the [`kind`](ReplError::kind), the [`message`](ReplError::message) of the first
/// error and its [`span`](ReplError::span). (Errors have no code in Colibri, so there is none to
/// give.) An entry runs top to bottom in pieces (a `let` that follows a statement starts a new
/// one), so the pieces before the failing one stay: what they defined is still there and what
/// they printed or did to existing values stays done. Only the failing piece, and the ones
/// after it, are dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplError {
    kind: ReplErrorKind,
    message: String,
    span: Option<(u32, u32)>,
    rendered: String,
}

impl ReplError {
    /// The rendered text, with its final line break, in the coordinates of the text that was
    /// passed in: `<repl>:L:C` is the place that [`ReplError::span`] gives, and the snippet shows
    /// that text, with the hints of the diagnostic. A panic shows the places of the entry, and
    /// calls the code of the entry `<repl>`; a place in code of an earlier entry (which is not in
    /// the entry) is `<session>:L:C`, in the program the session keeps.
    pub fn rendered(&self) -> &str {
        &self.rendered
    }

    /// What kind of failure it is.
    pub fn kind(&self) -> ReplErrorKind {
        self.kind
    }

    /// The message of the first error alone: one line, without the place, the source snippet,
    /// the `error:` or `panic:` prefix, the stack or the notes. For a failure of the checker it
    /// is the diagnostic's message; for a panic, the panic's message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Where the first error is in the text passed to [`Repl::eval`], [`Repl::eval_full`],
    /// [`Repl::load`] or [`Repl::type_of`]: 1-based `(line, column)`, the column counted in
    /// characters. `None` when the error is not at a place of that text: a failure of a
    /// coroutine ([`Repl::run_due`]), a panic in code of an earlier entry, or a refusal of the
    /// whole entry (a type that is defined again).
    pub fn span(&self) -> Option<(u32, u32)> {
        self.span
    }
}

impl fmt::Display for ReplError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.rendered.trim_end())
    }
}

impl std::error::Error for ReplError {}

/// One declaration or module-level binding of the session.
/// A `@when` condition: the attribute as written (to ask whether it holds) and the condition
/// printed in a canonical form (spacing and redundant parentheses do not matter).
#[derive(Clone)]
struct Cond {
    attr: String,
    canon: String,
}

#[derive(Clone)]
struct Item {
    /// What it defines (`fn:name`, `type:name`, `val:name`, `import:text`), if it can be
    /// defined again.
    key: Option<String>,
    /// The `@when` condition of the declaration, if it has one.
    cond: Option<Cond>,
    text: String,
    /// Typed in the entry being checked, not in an earlier one: only its warnings are shown.
    new: bool,
    /// Where `text` came from in the piece being checked (empty for what is not typed, and for
    /// what an earlier entry typed).
    map: Vec<Origin>,
}

/// An entry split into declarations and top-level statements.
struct Parts {
    items: Vec<Item>,
    script: String,
    /// The one statement of the entry when it is an expression.
    expr: Option<String>,
    statements: usize,
    /// Where each chunk of `script` came from in the piece.
    script_map: Vec<Origin>,
    /// Where `expr` starts in the piece.
    expr_off: usize,
}

/// The source of a check, and how to show its diagnostics.
struct Built {
    source: String,
    /// The ranges of `source` that this entry typed.
    new_ranges: Vec<(usize, usize)>,
    /// `(start in source, length, offset in the piece)` of the typed text.
    origins: Vec<(usize, usize, usize)>,
}

impl Built {
    /// The range of the piece of the entry that `s..e` of `source` is, when `s` is in text the
    /// user typed (`e` is cut at the end of that text).
    fn piece_range(&self, s: usize, e: usize) -> Option<(usize, usize)> {
        self.origins
            .iter()
            .find(|&&(from, len, _)| s >= from && s <= from + len)
            .map(|&(from, len, piece)| {
                (
                    piece + (s - from),
                    piece + (e.min(from + len).max(s) - from),
                )
            })
    }

    /// The offset in the piece of the entry that `at`, an offset in `source`, is at.
    fn piece_offset(&self, at: usize) -> Option<usize> {
        self.origins
            .iter()
            .find(|&&(from, len, _)| at >= from && at <= from + len)
            .map(|&(from, _, piece)| piece + (at - from))
    }
}

impl Repl {
    /// Starts a session on `vm`: an empty program is loaded (`Vm::session_start`), and every
    /// module the VM was built with can be imported by later entries.
    pub fn new(mut vm: Vm) -> Result<Repl, Error> {
        vm.session_start()?;
        let last_tick = vm.clock_now();
        Ok(Repl {
            vm,
            items: Vec::new(),
            entries: 0,
            color: false,
            last_tick,
            sink: None,
            notes: String::new(),
            value: None,
            failure: None,
            entry: String::new(),
            piece: 0..0,
        })
    }

    /// Whether the rendered diagnostics use ANSI colours (off by default).
    pub fn set_color(&mut self, color: bool) {
        self.color = color;
    }

    /// Where warnings (and the note that `load` ignores statements) go the moment they are
    /// found, before the entry's code runs, so that they come before what the entry prints, as
    /// in `colibri repl`. Without it they are in [`ReplOutput::notes`] (and `eval` puts them
    /// before the value).
    pub fn set_warning_sink(&mut self, sink: impl FnMut(&str) + 'static) {
        self.sink = Some(Box::new(sink));
    }

    fn emit(&mut self, text: &str) {
        match &mut self.sink {
            Some(sink) => sink(text),
            None => self.notes.push_str(text),
        }
    }

    /// The `Vm` the session runs in. Do not call its `session_*` functions: the session would
    /// no longer match what `Repl` holds (use [`Repl::reset`]).
    pub fn vm(&self) -> &Vm {
        &self.vm
    }

    /// The `Vm` the session runs in, for the host to register to or call into.
    pub fn vm_mut(&mut self) -> &mut Vm {
        &mut self.vm
    }

    /// Ends the session and gives the `Vm` back.
    pub fn into_vm(self) -> Vm {
        self.vm
    }

    /// Whether `input` is a whole entry, or the statement goes on (an open bracket, string or
    /// block comment, a trailing operator, attributes with no item yet). A console asks this
    /// after each line, and keeps reading while it is false.
    pub fn is_complete(input: &str) -> bool {
        is_complete(input)
    }

    /// Forgets everything and starts a new, empty session in the same `Vm`.
    pub fn reset(&mut self) -> Result<(), Error> {
        self.vm.session_start()?;
        self.items.clear();
        self.entries = 0;
        Ok(())
    }

    /// Runs the event loop until every coroutine has finished.
    pub fn run_event_loop(&mut self) -> Result<(), Error> {
        let result = self.vm.run_event_loop();
        self.last_tick = self.vm.clock_now();
        result
    }

    /// Evaluates one entry. The value of an entry that is one expression comes back as
    /// `= value : type`, the way `colibri repl` prints it; any other entry gives `None`. The
    /// entry's warnings (when no [`Repl::set_warning_sink`] took them) come first in the text,
    /// so an entry with only warnings gives `Some(warnings)`. Coroutines that are due do not run
    /// here: call [`Repl::run_due`] afterwards.
    ///
    /// An entry runs top to bottom in pieces, and a failure stops it where it is: the pieces
    /// before the failing one stay (see [`ReplError`]); the failing piece changes nothing.
    pub fn eval(&mut self, input: &str) -> Result<Option<String>, ReplError> {
        let out = self.eval_full(input)?;
        let mut text = out.notes;
        if let Some(v) = out.value {
            text.push_str(&v.to_string());
        }
        Ok((!text.is_empty()).then_some(text))
    }

    /// [`Repl::eval`] with the value split in its parts and the warnings kept.
    pub fn eval_full(&mut self, input: &str) -> Result<ReplOutput, ReplError> {
        self.begin(input, 0..input.len());
        let mut ok = true;
        if !input.trim().is_empty() {
            let pieces = pieces(input);
            let last = pieces.len() - 1;
            for (i, piece) in pieces.into_iter().enumerate() {
                let start = (piece.as_ptr() as usize)
                    .checked_sub(input.as_ptr() as usize)
                    .filter(|s| s + piece.len() <= input.len())
                    .unwrap_or(0);
                self.piece = start..start + piece.len();
                if !self.eval_piece(piece, false, i == last) {
                    ok = false;
                    break;
                }
            }
        }
        self.finish(ok)
    }

    /// Loads the declarations of source text, as `:load` does: top-level statements are
    /// ignored (the notes say how many).
    pub fn load(&mut self, source: &str) -> Result<ReplOutput, ReplError> {
        self.begin(source, 0..source.len());
        let ok = self.eval_piece(source, true, false);
        self.finish(ok)
    }

    /// The type of an expression, without running it.
    pub fn type_of(&mut self, expr: &str) -> Result<String, ReplError> {
        self.begin(expr, 0..expr.len());
        // In the program the expression is in parentheses, where an unfinished one would meet
        // the closing one; on its own it runs out where the user stopped typing.
        if !is_complete(expr) && self.refuse_unparsed(expr) {
            return Err(self.error());
        }
        let mut items = self.items.clone();
        let lead = expr.len() - expr.trim_start().len();
        upsert(&mut items, last_item(expr, "__type", Some(lead)));
        let built = build(&items, "", &[]);
        let mut ty = None;
        match self.vm.session_check(&built.source) {
            Ok(check) => match check.global_type("__type") {
                Some(t) => ty = Some(t),
                None => {
                    self.notes.push_str("error: no type\n");
                    self.set_failure(ReplErrorKind::Check, "no type", None);
                }
            },
            Err(e) => self.report_check(&e, &built),
        }
        match ty {
            Some(t) => Ok(t),
            None => Err(self.error()),
        }
    }

    /// The module-level bindings currently in the session, in definition order, as
    /// `(name, type)` pairs (excluding the internal last-expression binding).
    pub fn vars(&self) -> Result<Vec<(String, String)>, ReplError> {
        let mut names = Vec::new();
        for item in &self.items {
            if let Some(name) = item.key.as_deref().and_then(|k| k.strip_prefix("val:"))
                && name != LAST
                && !names.contains(&name)
            {
                names.push(name);
            }
        }
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let built = build(&self.items, "", &[]);
        let check = self.vm.session_check(&built.source).map_err(|e| {
            let message = match &e {
                Error::Compile(report) => report
                    .diagnostics
                    .iter()
                    .find(|d| d.is_error())
                    .map_or_else(|| e.to_string(), |d| d.message.clone()),
                other => other.to_string(),
            };
            ReplError {
                kind: ReplErrorKind::Check,
                message: first_line(&message),
                span: None,
                rendered: self.render_error(&e, &built),
            }
        })?;
        let mut vars = Vec::new();
        for name in names {
            if let Some(ty) = check.global_type(name) {
                vars.push((name.to_string(), ty));
            }
        }
        Ok(vars)
    }

    fn begin(&mut self, entry: &str, piece: std::ops::Range<usize>) {
        self.notes.clear();
        self.value = None;
        self.failure = None;
        self.entry = entry.to_string();
        self.piece = piece;
    }

    /// Records the first failure of the entry. `at` is where it is in the piece being checked.
    fn set_failure(&mut self, kind: ReplErrorKind, message: &str, at: Option<usize>) {
        if self.failure.is_some() {
            return;
        }
        let span = at.map(|at| self.line_col(self.piece.start + at));
        self.failure = Some(Failure {
            kind,
            message: first_line(message),
            span,
        });
    }

    /// 1-based `(line, column in characters)` of a byte offset of the entry.
    fn line_col(&self, at: usize) -> (u32, u32) {
        let mut at = at.min(self.entry.len());
        while !self.entry.is_char_boundary(at) {
            at -= 1;
        }
        let before = &self.entry[..at];
        let line = before.matches('\n').count() + 1;
        let col = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
        (line as u32, col as u32)
    }

    /// [`ReplErrorKind::Incomplete`] when the piece being checked is not a whole entry yet,
    /// else [`ReplErrorKind::Syntax`].
    fn text_kind(&self) -> ReplErrorKind {
        match self.entry.get(self.piece.clone()) {
            Some(piece) if !is_complete(piece) => ReplErrorKind::Incomplete,
            _ => ReplErrorKind::Syntax,
        }
    }

    /// The failure of the entry, with the text collected for it.
    fn error(&mut self) -> ReplError {
        let rendered = std::mem::take(&mut self.notes);
        let failure = self.failure.take().unwrap_or_else(|| Failure {
            kind: ReplErrorKind::Check,
            message: first_line(rendered.trim_start_matches("error: ")),
            span: None,
        });
        ReplError {
            kind: failure.kind,
            message: failure.message,
            span: failure.span,
            rendered,
        }
    }

    /// Refuses `text`, the piece being checked, when it does not parse on its own; whether it
    /// did. The parser's errors are reported in the coordinates of the entry. In the session
    /// program the text is followed by the declarations of earlier entries, and an unfinished
    /// statement (`1 +`, `if c { } else`) would run on into them: the error would be about
    /// the next declaration (`found keyword `let``) and at a place in it, not in the entry.
    fn refuse_unparsed(&mut self, text: &str) -> bool {
        let mut sources = colibri_syntax::SourceMap::new();
        let entry = sources.add_file("<repl>", self.entry.as_str());
        // Without the blank end (a console sends the line break of the last line): an error at
        // the end is then on the last line typed, where the snippet shows it, not on a line
        // after it.
        let (_, diagnostics) = parse_file(entry, text.trim_end());
        let errors: Vec<Diagnostic> = diagnostics.into_iter().filter(|d| d.is_error()).collect();
        let Some(first) = errors.first() else {
            return false;
        };
        let (message, at) = (first.message.clone(), first.span.start as usize);
        let base = self.piece.start as u32;
        let shift = |s: colibri_syntax::Span| {
            colibri_syntax::Span::new(entry, base + s.start, base + s.end)
        };
        let diagnostics = errors
            .into_iter()
            .map(|mut d| {
                d.span = shift(d.span);
                for label in &mut d.labels {
                    label.0 = shift(label.0);
                }
                d
            })
            .collect();
        let text = Report {
            sources,
            diagnostics,
            realtime: None,
        }
        .render(self.color);
        self.notes.push_str(&text);
        let kind = self.text_kind();
        self.set_failure(kind, &message, Some(at));
        true
    }

    /// A failed check: the rendered diagnostics go to the notes, the first error to the failure.
    fn report_check(&mut self, error: &Error, built: &Built) {
        let text = self.render_error(error, built);
        self.notes.push_str(&text);
        let Error::Compile(report) = error else {
            self.set_failure(ReplErrorKind::Check, &error.to_string(), None);
            return;
        };
        let Some(first) = report.diagnostics.iter().find(|d| d.is_error()) else {
            self.set_failure(ReplErrorKind::Check, &error.to_string(), None);
            return;
        };
        // The checker does not run on text that does not parse, so a parse error means the
        // whole report is about the text.
        let (_, parsed) = parse_file(FileId(0), &built.source);
        let kind = if parsed.iter().any(|d| d.is_error()) {
            self.text_kind()
        } else {
            ReplErrorKind::Check
        };
        let at = (report.sources.name(first.span.file) == "<repl>")
            .then(|| built.piece_offset(first.span.start as usize))
            .flatten();
        self.set_failure(kind, &first.message, at);
    }

    /// A run that failed: the error as the failure of the entry.
    fn report_run(&mut self, error: &Error, built: &Built) {
        let kind = if matches!(error, Error::Cancelled { .. }) {
            ReplErrorKind::Cancelled
        } else {
            ReplErrorKind::Runtime
        };
        let at = location_of(error)
            .filter(|l| l.file == "<repl>")
            .and_then(|l| offset_of(&built.source, l.line, l.column))
            .and_then(|at| built.piece_offset(at));
        self.set_failure(kind, &error_message(error), at);
    }

    fn finish(&mut self, ok: bool) -> Result<ReplOutput, ReplError> {
        let notes = std::mem::take(&mut self.notes);
        if ok {
            Ok(ReplOutput {
                value: self.value.take(),
                notes,
            })
        } else {
            self.notes = notes;
            Err(self.error())
        }
    }

    /// Runs the coroutines that are due now (on the time that passed on the `Vm`'s clock since
    /// the last call) without sleeping, until none is. A coroutine that keeps asking to run on
    /// the next tick (`wait(0.0)` in a loop) is left for the next call. A console calls this
    /// after each entry (`colibri repl` does, once it has shown the value), or on a timer. A
    /// coroutine that fails comes back as the error, rendered; the rest still run.
    pub fn run_due(&mut self) -> Result<(), ReplError> {
        let now = self.vm.clock_now();
        let mut dt = (now - self.last_tick).max(0.0);
        self.last_tick = now;
        let mut failed = String::new();
        let mut first: Option<ReplError> = None;
        for _ in 0..100 {
            let before = self.vm.coroutine_resumptions();
            if let Err(e) = self.vm.tick(dt) {
                // A coroutine runs code of some earlier entry: its places are in the session.
                let rendered = remap_run_error(&e, &session_place)
                    .as_ref()
                    .unwrap_or(&e)
                    .render(self.color);
                failed.push_str(&rendered);
                first.get_or_insert_with(|| ReplError {
                    kind: if matches!(e, Error::Cancelled { .. }) {
                        ReplErrorKind::Cancelled
                    } else {
                        ReplErrorKind::Runtime
                    },
                    message: first_line(&error_message(&e)),
                    span: None,
                    rendered,
                });
            }
            dt = 0.0;
            if self.vm.coroutine_resumptions() == before {
                break;
            }
        }
        match first {
            None => Ok(()),
            Some(first) => Err(ReplError {
                rendered: failed,
                ..first
            }),
        }
    }

    /// Checks and runs `text`; whether it was taken. With `echo`, an entry that is one
    /// expression keeps its value in `self.value`.
    fn eval_piece(&mut self, text: &str, load: bool, echo: bool) -> bool {
        if let Some((why, at)) = dangling_attributes(text) {
            self.notes.push_str(&format!("error: {why}\n"));
            let kind = self.text_kind();
            self.set_failure(kind, &why, Some(at));
            return false;
        }
        if self.refuse_unparsed(text) {
            return false;
        }
        let mut parts = split(text);
        if !echo {
            parts.expr = None;
        }
        if load {
            if parts.statements > 0 {
                let note = format!(
                    "note: ignored {} top-level statement(s) of the file\n",
                    parts.statements
                );
                self.emit(&note);
            }
            parts.script.clear();
            parts.script_map.clear();
            parts.expr = None;
        }
        let mut items: Vec<Item> = self.items.clone();
        let mut replaced: Vec<String> = Vec::new();
        let mut reinit: Vec<String> = Vec::new();
        for item in parts.items {
            // A new definition replaces every stored definition of the name with the same
            // condition, and every one when either side has no `@when` at all.
            let same: Vec<usize> = match &item.key {
                Some(key) => (0..items.len())
                    .filter(|&p| {
                        items[p].key.as_ref() == Some(key)
                            && match (&item.cond, &items[p].cond) {
                                (Some(a), Some(b)) => a.canon == b.canon,
                                _ => true,
                            }
                    })
                    .collect(),
                None => Vec::new(),
            };
            let Some(&first) = same.first() else {
                items.push(item);
                continue;
            };
            let key = item.key.clone().unwrap_or_default();
            if let Some(name) = key.strip_prefix("type:") {
                let why = format!(
                    "`{name}` is already defined; types cannot be redefined (`:reset` starts over)"
                );
                self.notes.push_str(&format!("error: {why}\n"));
                self.set_failure(ReplErrorKind::Check, &why, None);
                return false;
            }
            if key.starts_with("import:") {
                continue;
            }
            // The definition that is part of the program now (its condition holds): the new one
            // takes its place, so the order of the program stays what it was; when none holds,
            // the first.
            let holding: Vec<usize> = same
                .iter()
                .copied()
                .filter(|&p| self.holds(&items[p].cond))
                .collect();
            let at = holding.first().copied().unwrap_or(first);
            // A new definition that is left out here replaces the one that is in the program:
            // the name would vanish. Refuse it, and keep the old one.
            if !holding.is_empty() && !self.holds(&item.cond) {
                let name = key
                    .strip_prefix("fn:")
                    .or_else(|| key.strip_prefix("val:"))
                    .unwrap_or(&key);
                let cond = item.cond.as_ref().map_or(String::new(), |c| c.attr.clone());
                let why = format!(
                    "`{name}` would no longer exist: the new definition is left out here by `{cond}` (its condition is false here), and a definition replaces every stored one of its name unless both have a `@when`; the old definition is kept"
                );
                self.notes.push_str(&format!("error: {why}\n"));
                self.set_failure(ReplErrorKind::Check, &why, None);
                return false;
            }
            // Only a definition whose condition holds is part of the program, so only it
            // replaces a function or starts a module-level value over.
            if self.holds(&item.cond) {
                if let Some(name) = key.strip_prefix("fn:") {
                    replaced.push(name.to_string());
                } else if let Some(name) = key.strip_prefix("val:") {
                    reinit.push(name.to_string());
                }
            }
            items[at] = item;
            for &p in same.iter().rev() {
                if p != at {
                    items.remove(p);
                }
            }
        }
        // An expression entry: `let __last = (expr)` gives its type and value in one go.
        if let Some(expr) = &parts.expr {
            let mut with = items.clone();
            upsert(&mut with, last_item(expr, LAST, Some(parts.expr_off)));
            let built = build(&with, "", &[]);
            if let Ok(check) = self.vm.session_check(&built.source)
                && !matches!(check.global_type(LAST).as_deref(), Some("()" | "!") | None)
            {
                let mut reinit2 = reinit.clone();
                reinit2.push(LAST.to_string());
                self.show_warnings(&check, &built);
                if !self.commit(check, &reinit2, &replaced, &built) {
                    return false;
                }
                self.items = with;
                for item in &mut self.items {
                    item.new = false;
                    item.map.clear();
                }
                if let Some((value, ty)) = self.vm.session_display(LAST) {
                    self.value = Some(ReplValue { value, ty });
                }
                return true;
            }
        }
        // Declarations and statements.
        let mut script = parts.script;
        let mut built = build(&items, &script, &parts.script_map);
        let mut check = match self.vm.session_check(&built.source) {
            Ok(c) => c,
            Err(e) => {
                self.report_check(&e, &built);
                return false;
            }
        };
        let mut entry_fn = false;
        if check.script_has_closures() {
            // The closures of the statements outlive the entry, so their code stays in the
            // program as a function that is never called again.
            let n = self.entries + 1;
            let (body, consts) = locals_only(&script);
            let head = format!("fn __entry_{n}() {{\n");
            // A `const` is rewritten as a `let`, which is two characters shorter and moves what
            // follows it.
            let mut map: Vec<Origin> = Vec::new();
            for &(typed, piece, len) in &parts.script_map {
                let moved = 2 * consts.iter().filter(|&&c| c < typed).count();
                let at = head.len() + typed - moved;
                if consts.contains(&typed) {
                    map.push((at, piece, "let".len()));
                    map.push((at + "let".len(), piece + "const".len(), len - "const".len()));
                } else {
                    map.push((at, piece, len));
                }
            }
            items.push(Item {
                key: None,
                cond: None,
                text: format!("{head}{body}\n}}"),
                new: true,
                map,
            });
            script = format!("__entry_{n}()");
            built = build(&items, &script, &[]);
            check = match self.vm.session_check(&built.source) {
                Ok(c) => c,
                Err(e) => {
                    self.report_check(&e, &built);
                    return false;
                }
            };
            entry_fn = true;
        }
        self.show_warnings(&check, &built);
        if !self.commit(check, &reinit, &replaced, &built) {
            return false;
        }
        self.items = items;
        for item in &mut self.items {
            item.new = false;
            item.map.clear();
        }
        if entry_fn {
            self.entries += 1;
        }
        true
    }

    /// Whether a declaration with this `@when` condition is part of the program (it is when it
    /// has none). Asked of the checker with a probe function carrying the same attribute.
    fn holds(&self, cond: &Option<Cond>) -> bool {
        let Some(cond) = cond else {
            return true;
        };
        let probe = format!("{}\nfn __when_probe() {{}}\n", cond.attr);
        self.vm
            .session_check(&probe)
            .map(|c| c.has_fn("__when_probe"))
            .unwrap_or(true)
    }

    /// Puts a checked entry to work; whether it was taken.
    fn commit(
        &mut self,
        check: SessionCheck,
        reinit: &[String],
        replaced: &[String],
        built: &Built,
    ) -> bool {
        let reinit: Vec<&str> = reinit.iter().map(String::as_str).collect();
        let replaced: Vec<&str> = replaced.iter().map(String::as_str).collect();
        match self.vm.session_commit(check, &reinit, &replaced) {
            Ok(()) => true,
            Err(SessionError::Conflict(why)) => {
                self.notes.push_str(&format!("error: {why}\n"));
                self.set_failure(ReplErrorKind::Check, &why, None);
                false
            }
            Err(SessionError::Failed(e)) => {
                let text = self.render_run(&e, built);
                self.notes.push_str(&text);
                self.report_run(&e, built);
                false
            }
        }
    }

    /// The diagnostics of a failed check, pointing into what the user typed.
    fn render_error(&self, error: &Error, built: &Built) -> String {
        let Error::Compile(report) = error else {
            return error.render(self.color);
        };
        let errors = report
            .diagnostics
            .iter()
            .filter(|d| d.is_error())
            .cloned()
            .collect();
        self.remapped(&report.sources, errors, built, false)
            .render(self.color)
    }

    /// The warnings of an entry that was taken, for the text of this entry only: the session
    /// program is checked again as a whole with every entry, and what an earlier entry
    /// warned about was shown then. Lints are on in the REPL (a deprecated function used in
    /// an entry warns as it would in a file). The "unused" lints are left out on purpose: an
    /// entry is only part of a program, so an `import` or a binding that nothing uses yet is
    /// waiting for the next entry, not unused.
    fn show_warnings(&mut self, check: &SessionCheck, built: &Built) {
        let warnings: Vec<Diagnostic> = check
            .warnings()
            .iter()
            .filter(|d| !d.is_error() && !d.message.starts_with("unused "))
            .cloned()
            .collect();
        let report = self.remapped(check.sources(), warnings, built, true);
        if !report.diagnostics.is_empty() {
            {
                let text = report.render(self.color);
                self.emit(&text);
            }
        }
    }

    /// `diagnostics` with their places moved into the text the user typed: a place in typed
    /// text becomes a place in the entry (`<repl>`, whose text is the entry). With `fresh_only`
    /// a diagnostic that is not in what was typed in this entry is dropped; otherwise it
    /// points into the whole session program (`<session>`).
    fn remapped(
        &self,
        sources: &colibri_syntax::SourceMap,
        diagnostics: Vec<Diagnostic>,
        built: &Built,
        fresh_only: bool,
    ) -> Report {
        let mut sources = sources.clone();
        // The checker names the session program `<repl>`: find it before the entry is added.
        let session_file = (0..)
            .map(FileId)
            .take_while(|f| sources.contains(*f))
            .find(|f| sources.name(*f) == "<repl>");
        let entry = sources.add_file("<repl>", self.entry.as_str());
        let all = sources.add_file(SESSION_FILE, built.source.as_str());
        let remap = |span: colibri_syntax::Span| -> Option<colibri_syntax::Span> {
            if Some(span.file) != session_file {
                return (!fresh_only).then_some(span);
            }
            let (s, e) = (span.start as usize, span.end as usize);
            if fresh_only
                && !built
                    .new_ranges
                    .iter()
                    .any(|&(from, to)| s >= from && s <= to)
            {
                return None;
            }
            if let Some((start, end)) = built.piece_range(s, e) {
                let at = self.piece.start;
                return Some(colibri_syntax::Span::new(
                    entry,
                    (at + start) as u32,
                    (at + end) as u32,
                ));
            }
            (!fresh_only).then(|| colibri_syntax::Span::new(all, span.start, span.end))
        };
        let diagnostics = diagnostics
            .into_iter()
            .filter_map(|mut d| {
                d.span = remap(d.span)?;
                d.labels = d
                    .labels
                    .into_iter()
                    .map(|(span, text)| (remap(span).unwrap_or(span), text))
                    .collect();
                Some(d)
            })
            .collect();
        Report {
            sources,
            diagnostics,
            realtime: None,
        }
    }

    /// The text of a failed run, with its places in the entry. A place in code the entry typed
    /// is `<repl>` at the line and column of the entry; one in code of an earlier entry has no
    /// place in this one, so it is `<session>` (the program the session has grown into). The
    /// names the session makes up for the code of an entry (`<init x>`, `__entry_N`) are
    /// `<repl>`.
    fn render_run(&self, error: &Error, built: &Built) -> String {
        let place = |at: &crate::Location| {
            if at.file != "<repl>" {
                return at.clone();
            }
            let in_entry = offset_of(&built.source, at.line, at.column)
                .and_then(|o| built.piece_offset(o))
                .map(|o| self.line_col(self.piece.start + o));
            match in_entry {
                Some((line, column)) => crate::Location {
                    file: at.file.clone(),
                    line,
                    column,
                },
                None => session_place(at),
            }
        };
        remap_run_error(error, &place)
            .as_ref()
            .unwrap_or(error)
            .render(self.color)
    }
}

/// What the program of the session as a whole is called in a place.
const SESSION_FILE: &str = "<session>";

/// A place of the session program that is not in the entry being run.
fn session_place(at: &crate::Location) -> crate::Location {
    crate::Location {
        file: if at.file == "<repl>" {
            SESSION_FILE.to_string()
        } else {
            at.file.clone()
        },
        ..at.clone()
    }
}

/// `error` with every place (the location and the frames of the stack) moved by `place` and the
/// session's names for code of an entry made plain; `None` for an error that has no places.
fn remap_run_error(
    error: &Error,
    place: &dyn Fn(&crate::Location) -> crate::Location,
) -> Option<Error> {
    let at = |l: &Option<crate::Location>| l.as_ref().map(place);
    let frames = |stack: &[crate::StackFrame]| -> Vec<crate::StackFrame> {
        stack
            .iter()
            .map(|f| crate::StackFrame {
                function: entry_function_name(&f.function),
                location: place(&f.location),
            })
            // The statements of an entry that the session made into a function, and the call
            // of it, are one frame: the call is in no text the user typed.
            .filter(|f| f.function != "<repl>" || f.location.file != SESSION_FILE)
            .collect()
    };
    Some(match error {
        Error::Panic {
            message,
            location,
            stack,
            notes,
        } => Error::Panic {
            message: message.clone(),
            location: at(location),
            stack: frames(stack),
            notes: notes.clone(),
        },
        Error::BudgetExhausted {
            location,
            stack,
            notes,
        } => Error::BudgetExhausted {
            location: at(location),
            stack: frames(stack),
            notes: notes.clone(),
        },
        Error::Cancelled {
            location,
            stack,
            notes,
        } => Error::Cancelled {
            location: at(location),
            stack: frames(stack),
            notes: notes.clone(),
        },
        Error::MemoryLimit {
            limit,
            location,
            stack,
        } => Error::MemoryLimit {
            limit: *limit,
            location: at(location),
            stack: frames(stack),
        },
        _ => return None,
    })
}

/// The name of a function in a stack as the user sees it: the module-level code of an entry
/// (`<script>`, `<init x>`, the `__last` of an expression, the `__entry_N` that keeps closures
/// alive) is the REPL itself. A user's name that only contains `__entry_` (`log__entry_1`)
/// stays as it is.
fn entry_function_name(name: &str) -> String {
    if name == "<script>" {
        return "<repl>".to_string();
    }
    let mut out = String::new();
    let mut rest = name;
    while let Some((at, len)) = next_session_name(rest) {
        out.push_str(&rest[..at]);
        out.push_str("<repl>");
        rest = &rest[at + len..];
    }
    out.push_str(rest);
    out
}

/// Where the next name that the session made up for the code of an entry (`<init x>`, a whole
/// `__entry_N`) starts in `text`, and its length.
fn next_session_name(text: &str) -> Option<(usize, usize)> {
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let init = text
        .find("<init ")
        .map(|at| (at, text[at..].find('>').map_or(text.len() - at, |i| i + 1)));
    let entry = text.match_indices("__entry_").find_map(|(at, p)| {
        let tail = &text[at + p.len()..];
        let digits = tail.len() - tail.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        (digits > 0 && !text[..at].ends_with(ident) && !tail[digits..].starts_with(ident))
            .then_some((at, p.len() + digits))
    });
    [init, entry]
        .into_iter()
        .flatten()
        .min_by_key(|&(at, _)| at)
}

/// `let name = (expr)` as the item that holds an expression entry. `at` is where `expr.trim()`
/// starts in the piece of the entry.
fn last_item(expr: &str, name: &str, at: Option<usize>) -> Item {
    let head = format!("let {name} = (\n");
    let expr = expr.trim();
    Item {
        key: Some(format!("val:{name}")),
        cond: None,
        map: at
            .map(|at| (head.len(), at, expr.len()))
            .into_iter()
            .collect(),
        text: format!("{head}{expr}\n)"),
        new: true,
    }
}

/// Replaces the item with the same key, or adds it.
fn upsert(items: &mut Vec<Item>, item: Item) {
    match items.iter().position(|i| i.key == item.key) {
        Some(pos) => items[pos] = item,
        None => items.push(item),
    }
}

/// The statements of an entry for the body of a function, where a `const` is not allowed: a
/// top-level `const _ = expr` (a statement of the script) is written `let _ = expr`. Also the
/// offsets in `script` of the ones that were rewritten.
fn locals_only(script: &str) -> (String, Vec<usize>) {
    let (file, _) = parse_file(FileId(0), script);
    let mut out = script.to_string();
    let mut starts: Vec<usize> = file
        .items
        .iter()
        .filter_map(|top| match top {
            TopLevel::Stmt(s) => match &s.kind {
                StmtKind::Let(l) if l.kind == BindKind::Const => Some(s.span.start as usize),
                _ => None,
            },
            _ => None,
        })
        .collect();
    starts.sort_unstable_by(|a, b| b.cmp(a));
    let mut rewritten = Vec::new();
    for start in starts {
        if out[start..].starts_with("const") {
            out.replace_range(start..start + "const".len(), "let");
            rewritten.push(start);
        }
    }
    rewritten.sort_unstable();
    (out, rewritten)
}

/// The program text: the entry's statements first (so that their positions are the ones the
/// user typed), then the declarations.
fn build(items: &[Item], script: &str, script_map: &[Origin]) -> Built {
    let mut source = String::new();
    let mut new_ranges = Vec::new();
    let mut origins: Vec<(usize, usize, usize)> = script_map
        .iter()
        .map(|&(at, piece, len)| (at, len, piece))
        .collect();
    if !script.is_empty() {
        new_ranges.push((0, script.len()));
        source.push_str(script);
    }
    for item in items {
        source.push('\n');
        origins.extend(
            item.map
                .iter()
                .map(|&(at, piece, len)| (source.len() + at, len, piece)),
        );
        if item.new {
            new_ranges.push((source.len(), source.len() + item.text.len()));
        }
        source.push_str(&item.text);
    }
    Built {
        source,
        new_ranges,
        origins,
    }
}

/// An entry cut before every `let` or `let mut` that follows a statement, so that each binding
/// runs after the statements above it. Other declarations (`fn`, types, `const`, ..) stay
/// where they are and are visible to the whole of their piece. Text that does not parse is
/// one piece (the checker reports it).
fn pieces(text: &str) -> Vec<&str> {
    let (file, diagnostics) = parse_file(FileId(0), text);
    if diagnostics.iter().any(|d| d.is_error()) {
        return vec![text];
    }
    let mut out = Vec::new();
    let (mut start, mut prev_end, mut after_stmt) = (0usize, 0usize, false);
    for top in &file.items {
        let (end, binding, stmt) = match top {
            TopLevel::Item(i) => {
                let binding = matches!(&i.kind, ItemKind::Binding(b) if b.kind != BindKind::Const);
                (i.span.end as usize, binding, false)
            }
            TopLevel::Stmt(s) => (s.span.end as usize, false, true),
        };
        if binding && after_stmt {
            out.push(&text[start..prev_end]);
            // The next piece starts after the separator (a newline or `;`).
            start = prev_end + text[prev_end..].len()
                - text[prev_end..]
                    .trim_start_matches(|c: char| c == ';' || c.is_whitespace())
                    .len();
        }
        after_stmt = (after_stmt && !binding) || stmt;
        prev_end = end.min(text.len());
    }
    out.push(&text[start..]);
    out
}

/// The parser's complaint when `text` ends in attributes with no item after them. Such an entry
/// is refused: built into the session program, the attributes would attach to the first
/// declaration that follows.
fn dangling_attributes(text: &str) -> Option<(String, usize)> {
    let (_, diagnostics) = parse_file(FileId(0), text);
    diagnostics
        .into_iter()
        .find(|d| {
            d.message
                .starts_with("expected an item after the attributes")
        })
        .map(|d| (d.message, d.span.start as usize))
}

/// The first line of a message.
fn first_line(message: &str) -> String {
    message.lines().next().unwrap_or_default().to_string()
}

/// The place an error of a run points at, if it has one.
fn location_of(error: &Error) -> Option<&crate::Location> {
    match error {
        Error::Panic { location, .. }
        | Error::BudgetExhausted { location, .. }
        | Error::Cancelled { location, .. }
        | Error::MemoryLimit { location, .. } => location.as_ref(),
        _ => None,
    }
}

/// What an error of a run says, without the place, the stack and the prefix.
fn error_message(error: &Error) -> String {
    match error {
        Error::Panic { message, .. }
        | Error::MainReturnedErr { message }
        | Error::TestReturnedErr { message } => message.clone(),
        Error::Cancelled { .. } => "the run was cancelled".to_string(),
        Error::BudgetExhausted { .. } => "the instruction budget is exhausted".to_string(),
        Error::MemoryLimit { limit, .. } => colibri_core::mem::limit_message(*limit),
        other => other.to_string(),
    }
}

/// The byte offset of a 1-based line and column (in characters) of `text`.
fn offset_of(text: &str, line: u32, column: u32) -> Option<usize> {
    let mut start = 0usize;
    for _ in 1..line {
        start += text[start..].find('\n')? + 1;
    }
    let rest = &text[start..];
    let col = column.checked_sub(1)? as usize;
    match rest.char_indices().nth(col) {
        Some((i, _)) => Some(start + i),
        None => (rest.chars().count() == col).then_some(text.len()),
    }
}

/// The `@when(..)` condition of an item, if it has one.
fn when_condition(item: &colibri_syntax::ast::Item, text: &str) -> Option<Cond> {
    let attr = item.attrs.iter().find(|a| a.name.name == "when")?;
    let written = text.get(attr.span.start as usize..attr.span.end as usize)?;
    let canon = match attr.args.first() {
        Some(e) => canonical(e, text),
        None => String::new(),
    };
    Some(Cond {
        attr: written.to_string(),
        canon,
    })
}

/// A condition printed so that spacing and redundant parentheses do not matter.
fn canonical(e: &colibri_syntax::ast::Expr, text: &str) -> String {
    use colibri_syntax::ast::{BinOp, ExprKind, UnOp};
    match &e.kind {
        ExprKind::Paren(inner) => canonical(inner, text),
        ExprKind::Ident(id) => id.name.clone(),
        ExprKind::Bool(b) => b.to_string(),
        ExprKind::Unary {
            op: UnOp::Not,
            expr,
        } => format!("!{}", canonical(expr, text)),
        ExprKind::Binary { op, lhs, rhs }
            if matches!(op, BinOp::And | BinOp::Or | BinOp::Eq | BinOp::Ne) =>
        {
            let op = match op {
                BinOp::And => "&&",
                BinOp::Or => "||",
                BinOp::Eq => "==",
                _ => "!=",
            };
            format!("({} {op} {})", canonical(lhs, text), canonical(rhs, text))
        }
        _ => text
            .get(e.span.start as usize..e.span.end as usize)
            .unwrap_or_default()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// Splits an entry into declarations, statements and the expression it may be.
fn split(text: &str) -> Parts {
    let (file, diagnostics) = parse_file(FileId(0), text);
    let whole = |text: &str| Parts {
        items: Vec::new(),
        script: text.trim().to_string(),
        expr: None,
        statements: 1,
        script_map: vec![(0, text.len() - text.trim_start().len(), text.trim().len())],
        expr_off: 0,
    };
    if diagnostics.iter().any(|d| d.is_error()) {
        return whole(text);
    }
    let mut parts = Parts {
        items: Vec::new(),
        script: String::new(),
        expr: None,
        statements: 0,
        script_map: Vec::new(),
        expr_off: 0,
    };
    let mut prev = 0usize;
    let mut last_expr = None;
    let mut last_off = 0usize;
    for top in &file.items {
        let end = match top {
            TopLevel::Item(i) => i.span.end as usize,
            TopLevel::Stmt(s) => s.span.end as usize,
        };
        let end = end.min(text.len());
        // A chunk starts after the separator of the one before (a newline or `;`).
        let raw = &text[prev.min(end)..end];
        let trimmed = raw.trim_start_matches(|c: char| c == ';' || c.is_whitespace());
        let chunk_at = prev.min(end) + (raw.len() - trimmed.len());
        let chunk = trimmed.trim_end().to_string();
        prev = end;
        match top {
            TopLevel::Item(item) => {
                let condition = when_condition(item, text);
                let key = match &item.kind {
                    ItemKind::Fn(f) if f.receiver.is_none() => Some(format!("fn:{}", f.name.name)),
                    ItemKind::Struct(s) => Some(format!("type:{}", s.name.name)),
                    ItemKind::Enum(e) => Some(format!("type:{}", e.name.name)),
                    ItemKind::Interface(i) => Some(format!("type:{}", i.name.name)),
                    ItemKind::TypeAlias(t) => Some(format!("type:{}", t.name.name)),
                    ItemKind::Binding(b) => match &b.pat.kind {
                        PatKind::Ident(id) => Some(format!("val:{}", id.name)),
                        _ => None,
                    },
                    ItemKind::Import(_) => Some(format!(
                        "import:{}",
                        chunk.split_whitespace().collect::<Vec<_>>().join(" ")
                    )),
                    _ => None,
                };
                // Two declarations of one name under different `@when` conditions are both
                // part of the session; only the one whose condition holds is in the program.
                parts.items.push(Item {
                    key,
                    cond: condition,
                    map: vec![(0, chunk_at, chunk.len())],
                    text: chunk,
                    new: true,
                });
            }
            TopLevel::Stmt(stmt) => {
                parts.statements += 1;
                if !parts.script.is_empty() {
                    parts.script.push('\n');
                }
                parts
                    .script_map
                    .push((parts.script.len(), chunk_at, chunk.len()));
                parts.script.push_str(&chunk);
                last_expr = matches!(stmt.kind, StmtKind::Expr(_)).then(|| chunk.clone());
                last_off = chunk_at;
            }
        }
    }
    if parts.statements == 1 {
        parts.expr = last_expr;
        parts.expr_off = last_off;
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_declarations_from_statements() {
        let p = split("fn f() => 1\nlet x = 2\nprint(x)\n");
        assert_eq!(p.items.len(), 2);
        assert_eq!(p.items[0].key.as_deref(), Some("fn:f"));
        assert_eq!(p.items[1].key.as_deref(), Some("val:x"));
        assert_eq!(p.script, "print(x)");
        assert_eq!(p.expr.as_deref(), Some("print(x)"));
    }

    #[test]
    fn an_entry_is_cut_where_a_declaration_follows_a_statement() {
        let p = pieces("let mut a: List[int] = []\na.push(1)\nlet n = a.len()\nprint(n)\n");
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].trim(), "let mut a: List[int] = []\na.push(1)");
        assert_eq!(p[1].trim(), "let n = a.len()\nprint(n)");
        assert_eq!(pieces("let x = 1\nlet y = 2\nprint(x + y)\n").len(), 1);
        // Functions and types are not cut off from the statements that use them.
        assert_eq!(pieces("print(f())\nfn f() -> int => 1\n").len(), 1);
        let p = pieces("print(1); fn f() -> int => 2; let w = f(); print(w)");
        assert_eq!(p, ["print(1); fn f() -> int => 2", "let w = f(); print(w)"]);
    }

    #[test]
    fn assignments_are_statements_not_expressions() {
        let p = split("x = 1");
        assert!(p.items.is_empty());
        assert_eq!(p.script, "x = 1");
        assert!(p.expr.is_none());
    }

    #[test]
    fn a_syntax_error_is_left_to_the_checker() {
        let p = split("fn (");
        assert!(p.items.is_empty());
        assert_eq!(p.script, "fn (");
    }
}
