//! A differential test on the golden programs, mutated as `mutated_programs.rs` does (a line
//! removed, two swapped, the end cut off): each variant that compiles runs in the interpreter and
//! as native code (`always`), and the two must agree on the output and on how the run ended,
//! panic message and stack included. A variant whose two interpreter runs already differ (time,
//! randomness, thread order) is not compared. Programs with channels, `while` or `loop` are
//! left out, as there: a mutation can make them wait or run for ever.
//!
//! `COLIBRI_NATIVE_DIFF_STRIDE=1` runs every variant (the default is every third).
#![cfg(feature = "native")]

use std::io::Write;

use colibri_runtime as colibri;

fn golden_sources() -> Vec<String> {
    fn walk(dir: &std::path::Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "colibri")
                && let Ok(text) = std::fs::read_to_string(&path)
            {
                out.push(text);
            }
        }
    }
    let mut out = Vec::new();
    walk(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/golden"),
        &mut out,
    );
    out
}

/// How a run ended and what it printed.
fn run(src: &str, mode: colibri::NativeMode) -> String {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(out.clone()))
        .trace_drops(true)
        .max_call_depth(200)
        // A variant that runs away stops at the same step in both tiers.
        .instruction_budget(3_000_000)
        .native(mode)
        .build();
    let result = vm
        .load_source("mutant.colibri", src)
        .and_then(|()| vm.run_main());
    let end = match result {
        Ok(()) => "ok".to_string(),
        Err(colibri::Error::Panic {
            message,
            stack,
            notes,
            ..
        }) => format!(
            "panic `{message}` stack {:?} notes {notes:?}",
            stack
                .iter()
                .map(|f| format!("{}:{}", f.function, f.location.line))
                .collect::<Vec<_>>()
        ),
        Err(other) => format!("{other:?}"),
    };
    vm.shutdown();
    format!("{}--\n{end}", out.contents())
}

#[test]
fn mutated_golden_programs_run_the_same_natively() {
    let stride: usize = std::env::var("COLIBRI_NATIVE_DIFF_STRIDE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3)
        .max(1);
    let (mut compared, mut skipped) = (0, 0);
    let mut seen = 0usize;
    let before = colibri::native_totals();
    for src in golden_sources() {
        if src.contains("while")
            || src.contains("loop")
            || src.contains("0..100000")
            || src.contains("impl Iter")
            || src.contains("Channel")
        {
            continue;
        }
        let lines: Vec<&str> = src.lines().collect();
        let mut variants = vec![src.clone()];
        for skip in 0..lines.len() {
            let kept: Vec<&str> = lines
                .iter()
                .enumerate()
                .filter(|&(i, _)| i != skip)
                .map(|(_, l)| *l)
                .collect();
            variants.push(kept.join("\n"));
        }
        for cut in (1..lines.len()).step_by(2) {
            variants.push(lines[..cut].join("\n"));
        }
        for swap in 0..lines.len().saturating_sub(1) {
            let mut l = lines.clone();
            l.swap(swap, swap + 1);
            variants.push(l.join("\n"));
        }
        for variant in variants {
            seen += 1;
            if !seen.is_multiple_of(stride) {
                continue;
            }
            let interpreted = run(&variant, colibri::NativeMode::Off);
            if interpreted != run(&variant, colibri::NativeMode::Off) {
                skipped += 1;
                continue;
            }
            let native = run(&variant, colibri::NativeMode::Always);
            if interpreted != native {
                let _ = writeln!(
                    std::io::stderr(),
                    "--- program\n{variant}\n--- interpreter\n{interpreted}\n--- native\n{native}"
                );
                panic!("native code and the interpreter differ");
            }
            compared += 1;
        }
    }
    let after = colibri::native_totals();
    let _ = writeln!(
        std::io::stderr(),
        "native_diff: {compared} variants compared, {skipped} not deterministic; native tier: compiled {}, entries {}",
        after.compiled - before.compiled,
        after.entries - before.entries
    );
    assert!(compared > 100, "only {compared} variants were compared");
    #[cfg(feature = "native-test-env")]
    assert!(after.entries > before.entries, "nothing ran natively");
}
