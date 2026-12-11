#![no_main]
//! Parse and type check never panic, and say "internal error" in no diagnostic. (A rejected
//! program has an error diagnostic by construction: `Report::has_errors` is what "rejected" means.)
//! The checker is given every capability and the interfaces of the standard library, so that
//! `import fs` and the rest are checked too (the `run` target is the one with no capability).

use std::sync::OnceLock;

use colibri_fuzz::{is_internal, may_say_internal, program};
use colibri_runtime as colibri;
use libfuzzer_sys::fuzz_target;

/// The interfaces of the standard modules the program mentions, as `colibri check` loads them
/// (only the imported ones: registering all of them for every input costs more than the check).
fn config_for(src: &str) -> colibri::CheckConfig {
    static ALL: OnceLock<Vec<(&'static str, colibri::Interface)>> = OnceLock::new();
    let all = ALL.get_or_init(|| {
        colibri_std::MODULES
            .iter()
            .map(|m| {
                (
                    *m,
                    colibri_std::interface(m).expect("a standard module has an interface"),
                )
            })
            .collect()
    });
    colibri::CheckConfig {
        interfaces: all
            .iter()
            .filter(|(name, _)| src.contains(name))
            .map(|(_, i)| i.clone())
            .collect(),
        caps: colibri::CapSet::all(),
        // `vec` and `httpd` are Colibri source, checked along with the program that imports them.
        sources: colibri_std::sources()
            .into_iter()
            .filter(|m| src.contains(m.name))
            .collect(),
        ..colibri::CheckConfig::default()
    }
}

fuzz_target!(|data: &[u8]| {
    let Some(src) = program(data) else { return };
    let report = colibri::check_source_with("fuzz.colibri", src, &config_for(src));
    // A program that writes the words itself (`@deprecated("internal error")`) is not judged by
    // them; see `may_say_internal`.
    if !may_say_internal(src) {
        for d in &report.diagnostics {
            assert!(
                !is_internal(&d.message),
                "internal diagnostic: {}",
                d.message
            );
        }
    }
    // Rendering is part of the tool: it must not panic on any span the checker made.
    let _ = report.render(false);
});
