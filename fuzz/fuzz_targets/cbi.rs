#![no_main]
//! Interface (`.cbi`) files: the text a host writes to describe what it registered and that
//! `colibri check --interface` reads (`Interface::from_text`, the parser behind `Interface::read`
//! and the `<key>.cbi` of a binding). No panic on any text, an error is a value, and:
//!
//! - what parses prints back (`canonical_text`) as text that parses again and prints the same
//!   (the doc of `canonical_text` says that for a file the host generated it is the file's text);
//! - a program that imports the module the interface declares is checked against it, with no
//!   panic and no "internal error" diagnostic: the interface text is untrusted input, and the
//!   checker is what reads the types in it.

use colibri_fuzz::{is_internal, may_say_internal, program};
use colibri_runtime as colibri;
use libfuzzer_sys::fuzz_target;

/// The names of the modules a header declares: `module = "name"`, as `canonical_text` prints it.
fn modules(text: &str) -> Vec<&str> {
    text.match_indices("module = \"")
        .filter_map(|(at, key)| {
            let rest = &text[at + key.len()..];
            rest.find('"').map(|end| &rest[..end])
        })
        .filter(|name| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        })
        .take(4)
        .collect()
}

fuzz_target!(|data: &[u8]| {
    let Some(text) = program(data) else { return };
    let Ok(interface) = colibri::Interface::from_text("fuzz.cbi", text) else {
        return;
    };
    let canonical = interface.canonical_text();
    match colibri::Interface::from_text("canonical.cbi", &canonical) {
        Ok(again) => assert_eq!(
            again.canonical_text(),
            canonical,
            "the canonical text of an interface changes when it is read and printed again"
        ),
        Err(e) => panic!("the canonical text of an interface does not parse: {e}\n{canonical}"),
    }
    for module in modules(&canonical) {
        let source = format!("import {module}\n\nfn main() {{}}\n");
        let config = colibri::CheckConfig {
            interfaces: vec![interface.clone()],
            caps: colibri::CapSet::all(),
            ..colibri::CheckConfig::default()
        };
        let report = colibri::check_source_with("fuzz.colibri", &source, &config);
        for d in &report.diagnostics {
            assert!(
                !is_internal(&d.message) || may_say_internal(text),
                "internal diagnostic: {}",
                d.message
            );
        }
        let _ = report.render(false);
    }
});
