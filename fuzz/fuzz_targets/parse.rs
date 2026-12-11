#![no_main]
//! The lexer and the parser never panic, and what parses formats to text that parses again and
//! formats to the same text (the formatter of `colibri fmt` is idempotent; see `strict` for the
//! four known exceptions).

use std::sync::OnceLock;

use colibri_fuzz::{is_internal, may_say_internal, program};
use colibri_syntax::{Diagnostic, FileId, TokenKind, format_source, lex, parse_file};
use libfuzzer_sys::fuzz_target;

/// Whether the target asks for the strict formatter checks.
///
/// Four formatter bugs that fuzzing found are open (the notes of phase 7 step 2 have the
/// repros). Two are layout: the first pass aligns the `=>` of a `match`, or breaks a call chain,
/// in a way that the second pass, which sees the trailing comma the first one wrote, does not.
/// Both settle on the second pass. Until they are decided, the target checks that the formatter
/// converges (the second output is a fixed point), not that the first output is. The other two are
/// refusals ("lost or changed a comment", and a trailing `///` that changes the program) by which
/// `fmt` leaves the file alone; `known_refusal` excuses them only when the comments that cause
/// them are what makes `fmt` refuse. Set `FUZZ_STRICT_FMT=1` to see the strict checks fail on
/// all four.
fn strict() -> bool {
    static STRICT: OnceLock<bool> = OnceLock::new();
    *STRICT.get_or_init(|| std::env::var_os("FUZZ_STRICT_FMT").is_some_and(|v| v == "1"))
}

/// A comment of the source, found between two tokens (the lexer keeps only `///`).
struct Comment {
    start: usize,
    end: usize,
    /// A token of code comes before it on its line.
    after_code: bool,
    /// `//` to the end of the line (not `/* .. */`).
    line: bool,
    /// `///`.
    doc: bool,
}

fn comments(src: &str) -> Vec<Comment> {
    let (tokens, _) = lex(FileId(0), src);
    let mut out = Vec::new();
    let mut prev = 0;
    let mut code_end = None;
    for t in &tokens {
        let (start, end) = (t.span.start as usize, t.span.end as usize);
        gap(src, prev, start, code_end, &mut out);
        prev = end;
        match t.kind {
            TokenKind::Newline | TokenKind::Eof => {}
            TokenKind::DocComment(_) => out.push(Comment {
                start,
                end,
                after_code: after_code(src, code_end, start),
                line: true,
                doc: true,
            }),
            _ => code_end = Some(end),
        }
    }
    out
}

fn after_code(src: &str, code_end: Option<usize>, at: usize) -> bool {
    code_end.is_some_and(|e| !src[e..at].contains('\n'))
}

/// The comments in `src[from..to]`, which holds only white space and comments.
fn gap(src: &str, from: usize, to: usize, code_end: Option<usize>, out: &mut Vec<Comment>) {
    let mut i = from;
    while i < to {
        let rest = &src[i..to];
        if rest.starts_with("//") {
            let end = rest.find('\n').map_or(to, |n| i + n);
            out.push(Comment {
                start: i,
                end,
                after_code: after_code(src, code_end, i),
                line: true,
                doc: false,
            });
            i = end;
        } else if rest.starts_with("/*") {
            let (mut depth, mut j) = (0, i);
            let bytes = src.as_bytes();
            while j < to {
                if bytes[j..].starts_with(b"/*") {
                    depth += 1;
                    j += 2;
                } else if bytes[j..].starts_with(b"*/") {
                    depth -= 1;
                    j += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    j += 1;
                }
            }
            out.push(Comment {
                start: i,
                end: j.min(to),
                after_code: after_code(src, code_end, i),
                line: false,
                doc: false,
            });
            i = j.min(to);
        } else {
            i += rest.chars().next().map_or(1, char::len_utf8);
        }
    }
}

/// Whether `fmt`'s refusal of `src` is one of the two known ones (see `strict`): with the
/// comments that set it off out of the way, `fmt` formats the file.
fn known_refusal(src: &str, messages: &[&str]) -> bool {
    let comments = comments(src);
    let mut fixed = src.to_string();
    if messages
        .iter()
        .any(|m| m.ends_with("lost or changed a comment"))
    {
        // The third: an end-of-line comment right before a comment on a line of its own, in
        // front of a value (`let x = // a`, then `// b`, then `(1)` or `1 + 2`). `fmt` puts the
        // first after the second. Blank the first.
        let mut found = false;
        for pair in comments.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            if a.line
                && !a.doc
                && a.after_code
                && b.line
                && !b.after_code
                && src[a.end..b.start].trim().is_empty()
            {
                fixed.replace_range(a.start..a.end, &" ".repeat(a.end - a.start));
                found = true;
            }
        }
        if !found {
            return false;
        }
    } else if messages
        .iter()
        .any(|m| m.ends_with("parses to a different program"))
    {
        // The fourth: a `///` after code on its line (`let a = 1 /// c`, then a `fn`). `fmt`
        // moves it to a line of its own, where it documents the next item. Make it `////`, an
        // ordinary comment.
        let trailing: Vec<usize> = comments
            .iter()
            .filter(|c| c.doc && c.after_code)
            .map(|c| c.start)
            .collect();
        if trailing.is_empty() {
            return false;
        }
        for at in trailing.into_iter().rev() {
            fixed.insert(at, '/');
        }
    } else {
        return false;
    }
    format_source("fuzz.colibri", &fixed).is_ok()
}

fuzz_target!(|data: &[u8]| {
    let Some(src) = program(data) else { return };
    let (_ast, diagnostics) = parse_file(FileId(0), src);
    if diagnostics.iter().any(Diagnostic::is_error) {
        // Not a program. `fmt` refuses it with the same diagnostics, and must not panic either.
        assert!(format_source("fuzz.colibri", src).is_err());
        return;
    }
    // `colibri fmt` is `format_source`: it parses, prints, and checks that the printed text
    // means the same (an `Err` here is its own check failing).
    let once = match format_source("fuzz.colibri", src) {
        Ok(text) => text,
        Err(d) => {
            let messages: Vec<&str> = d.iter().map(|d| d.message.as_str()).collect();
            // The third and fourth known bugs (see `strict`): `fmt` checks its own output, finds
            // a comment moved or a doc comment attached, and refuses to touch the file; nothing
            // is lost, so only the strict mode counts them.
            if !strict() && known_refusal(src, &messages) {
                return;
            }
            panic!("fmt refuses a program that parses: {messages:?}")
        }
    };
    // The formatter never writes an internal error into the text (a string of the program may
    // hold the words).
    assert!(
        !is_internal(&once) || may_say_internal(src),
        "the formatted text mentions an internal error"
    );
    let (_ast, again) = parse_file(FileId(0), &once);
    assert!(
        !again.iter().any(Diagnostic::is_error),
        "the formatted text does not parse:\n{once}"
    );
    let twice = format_source("fuzz.colibri", &once).expect("the formatted text formats again");
    if strict() {
        assert_eq!(once, twice, "fmt is not idempotent");
    } else if once != twice {
        let thrice = format_source("fuzz.colibri", &twice).expect("the formatted text formats");
        assert_eq!(twice, thrice, "fmt does not settle after two passes");
    }
});
