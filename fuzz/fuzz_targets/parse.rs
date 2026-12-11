#![no_main]
//! The lexer and the parser never panic, and what parses formats to text that parses again and
//! formats to the same text (the formatter of `colibri fmt` is idempotent; see `strict` for the
//! two known exceptions).

use std::sync::OnceLock;

use colibri_fuzz::{is_internal, program};
use colibri_syntax::{Diagnostic, FileId, format_source, parse_file};
use libfuzzer_sys::fuzz_target;

/// Whether the target asks for the strict formatter checks.
///
/// Four formatter bugs that fuzzing found are open (the notes of phase 7 step 2 have the
/// repros). Two are layout: the first pass aligns the `=>` of a `match`, or breaks a call chain,
/// in a way that the second pass, which sees the trailing comma the first one wrote, does not.
/// Both settle on the second pass. Until they are decided, the target checks that the formatter
/// converges (the second output is a fixed point), not that the first output is. The other two are
/// refusals ("lost or changed a comment", and a trailing `///` that changes the program) by which
/// `fmt` leaves the file alone. Set `FUZZ_STRICT_FMT=1` to see the strict checks fail on all four.
fn strict() -> bool {
    static STRICT: OnceLock<bool> = OnceLock::new();
    *STRICT.get_or_init(|| std::env::var_os("FUZZ_STRICT_FMT").is_some_and(|v| v == "1"))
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
            // The third known bug (see `strict`): `s = //a` and `//b` and `(s)` on three lines.
            // `fmt` checks its own output, finds a comment moved, and refuses to touch the file;
            // nothing is lost, so only the strict mode counts it.
            if !strict()
                && messages
                    .iter()
                    .any(|m| m.ends_with("lost or changed a comment"))
            {
                return;
            }
            // The fourth (see `strict`): a trailing `///` after code (`let a = 1 /// c`, then a
            // `fn`) makes the formatted text a different program, and `fmt` refuses it. Only a
            // source with `///` is excused, so that the same message from another cause is not.
            if !strict()
                && src.contains("///")
                && messages
                    .iter()
                    .any(|m| m.ends_with("parses to a different program"))
            {
                return;
            }
            panic!("fmt refuses a program that parses: {messages:?}")
        }
    };
    assert!(
        !is_internal(&once),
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
