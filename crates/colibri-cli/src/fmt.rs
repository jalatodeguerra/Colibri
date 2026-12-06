//! `colibri fmt`: the canonical formatter on the command line.

use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use colibri_runtime::{Diagnostic, SourceMap, render_diagnostics};

/// Directories `colibri fmt` never looks into when it walks a tree.
fn skipped_dir(name: &str) -> bool {
    name == "target" || name.starts_with('.')
}

/// The `.colibri` files under `dir`, sorted, skipping `target/` and hidden directories.
fn find_files(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    let mut entries = std::fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if path.is_dir() {
            if !skipped_dir(&name) {
                find_files(&path, out)?;
            }
        } else if path.extension().is_some_and(|e| e == "colibri") {
            out.push(path);
        }
    }
    Ok(())
}

fn report(name: &str, source: &str, diagnostics: &[Diagnostic]) {
    let color = io::stderr().is_terminal();
    let mut map = SourceMap::new();
    map.add_file(name, source);
    eprint!("{}", render_diagnostics(diagnostics, &map, color));
}

/// Formats `source`, reporting syntax errors on stderr.
fn format(name: &str, source: &str) -> Option<String> {
    match colibri_syntax::format_source(name, source) {
        Ok(out) => Some(out),
        Err(diagnostics) => {
            report(name, source, &diagnostics);
            None
        }
    }
}

/// Lines of context shown before and after each changed hunk in `--diff`.
const DIFF_CONTEXT: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiffOp {
    Equal(usize, usize),
    Delete(usize),
    Insert(usize),
}

fn diff_ops<'a>(a: &[&'a str], b: &[&'a str]) -> Vec<DiffOp> {
    let m = a.len();
    let n = b.len();
    let mut prefix = 0usize;
    while prefix < m && prefix < n && a[prefix] == b[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix + prefix < m && suffix + prefix < n && a[m - 1 - suffix] == b[n - 1 - suffix] {
        suffix += 1;
    }

    let mut ops = Vec::with_capacity(m + n);
    for idx in 0..prefix {
        ops.push(DiffOp::Equal(idx, idx));
    }

    let a_mid = &a[prefix..m - suffix];
    let b_mid = &b[prefix..n - suffix];
    let mm = a_mid.len();
    let nn = b_mid.len();

    if mm == 0 {
        for j in 0..nn {
            ops.push(DiffOp::Insert(prefix + j));
        }
    } else if nn == 0 {
        for i in 0..mm {
            ops.push(DiffOp::Delete(prefix + i));
        }
    } else if mm.saturating_mul(nn) > 4_000_000 {
        for i in 0..mm {
            ops.push(DiffOp::Delete(prefix + i));
        }
        for j in 0..nn {
            ops.push(DiffOp::Insert(prefix + j));
        }
    } else {
        let cols = nn + 1;
        let mut dp = vec![0u32; (mm + 1) * cols];
        for i in (0..mm).rev() {
            for j in (0..nn).rev() {
                dp[i * cols + j] = if a_mid[i] == b_mid[j] {
                    dp[(i + 1) * cols + (j + 1)] + 1
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
                };
            }
        }
        let (mut i, mut j) = (0usize, 0usize);
        while i < mm && j < nn {
            if a_mid[i] == b_mid[j] {
                ops.push(DiffOp::Equal(prefix + i, prefix + j));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
                ops.push(DiffOp::Delete(prefix + i));
                i += 1;
            } else {
                ops.push(DiffOp::Insert(prefix + j));
                j += 1;
            }
        }
        while i < mm {
            ops.push(DiffOp::Delete(prefix + i));
            i += 1;
        }
        while j < nn {
            ops.push(DiffOp::Insert(prefix + j));
            j += 1;
        }
    }

    for k in 0..suffix {
        ops.push(DiffOp::Equal(m - suffix + k, n - suffix + k));
    }
    ops
}

/// Formats a unified diff between `old` and `new` for `path`. Returns an empty string when
/// `old == new`.
pub fn unified_diff(path: &str, old: &str, new: &str) -> String {
    use std::fmt::Write as _;

    if old == new {
        return String::new();
    }
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let ops = diff_ops(&old_lines, &new_lines);

    let mut change_indices = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| (!matches!(op, DiffOp::Equal(_, _))).then_some(idx));
    let Some(first) = change_indices.next() else {
        let mut out = format!("--- {path}\n+++ {path}\n");
        let n = old_lines.len().max(1);
        let _ = writeln!(out, "@@ -{n},1 +{n},1 @@");
        if let Some(last) = old_lines.last() {
            let _ = writeln!(out, "-{last}");
            if !old.ends_with('\n') {
                out.push_str("\\ No newline at end of file\n");
            }
        }
        if let Some(last) = new_lines.last() {
            let _ = writeln!(out, "+{last}");
            if !new.ends_with('\n') {
                out.push_str("\\ No newline at end of file\n");
            }
        }
        return out;
    };

    let mut hunks: Vec<(usize, usize)> = Vec::new();
    let mut start = first.saturating_sub(DIFF_CONTEXT);
    let mut end = (first + 1 + DIFF_CONTEXT).min(ops.len());
    for idx in change_indices {
        let next_start = idx.saturating_sub(DIFF_CONTEXT);
        if next_start <= end {
            end = (idx + 1 + DIFF_CONTEXT).min(ops.len());
        } else {
            hunks.push((start, end));
            start = next_start;
            end = (idx + 1 + DIFF_CONTEXT).min(ops.len());
        }
    }
    hunks.push((start, end));

    let mut out = format!("--- {path}\n+++ {path}\n");
    for (h_start, h_end) in hunks {
        let mut old_before = 0usize;
        let mut new_before = 0usize;
        for op in &ops[..h_start] {
            match op {
                DiffOp::Equal(_, _) => {
                    old_before += 1;
                    new_before += 1;
                }
                DiffOp::Delete(_) => old_before += 1,
                DiffOp::Insert(_) => new_before += 1,
            }
        }
        let mut old_count = 0usize;
        let mut new_count = 0usize;
        for op in &ops[h_start..h_end] {
            match op {
                DiffOp::Equal(_, _) => {
                    old_count += 1;
                    new_count += 1;
                }
                DiffOp::Delete(_) => old_count += 1,
                DiffOp::Insert(_) => new_count += 1,
            }
        }
        let old_start = if old_count == 0 {
            old_before
        } else {
            old_before + 1
        };
        let new_start = if new_count == 0 {
            new_before
        } else {
            new_before + 1
        };
        let _ = writeln!(
            out,
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@"
        );
        for op in &ops[h_start..h_end] {
            match *op {
                DiffOp::Equal(i, _) => {
                    let _ = writeln!(out, " {}", old_lines[i]);
                }
                DiffOp::Delete(i) => {
                    let _ = writeln!(out, "-{}", old_lines[i]);
                }
                DiffOp::Insert(j) => {
                    let _ = writeln!(out, "+{}", new_lines[j]);
                }
            }
        }
    }
    out
}

/// Runs `colibri fmt`: `-` formats stdin to stdout; otherwise each file (or each `.colibri`
/// file under each directory, or under the current directory with no path) is rewritten in
/// place when it changes. With `check` or `diff`, nothing is written and the exit code is 1 if a
/// file would change (`diff` prints a unified diff for each changed file).
pub fn run(paths: &[PathBuf], check: bool, diff: bool) -> ExitCode {
    let dry_run = check || diff;
    if paths.len() == 1 && paths[0].as_os_str() == "-" {
        let mut source = String::new();
        if let Err(e) = io::stdin().read_to_string(&mut source) {
            eprintln!("error: cannot read stdin: {e}");
            return ExitCode::from(1);
        }
        return match format("<stdin>", &source) {
            Some(out) if dry_run => {
                if out == source {
                    ExitCode::SUCCESS
                } else {
                    if diff {
                        print!("{}", unified_diff("<stdin>", &source, &out));
                    }
                    if check {
                        eprintln!("<stdin>");
                    }
                    ExitCode::from(1)
                }
            }
            Some(out) => match io::stdout().write_all(out.as_bytes()) {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::from(1),
            },
            None => ExitCode::from(1),
        };
    }
    let roots: Vec<PathBuf> = if paths.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        paths.to_vec()
    };
    let mut files = Vec::new();
    let mut failed = false;
    for root in &roots {
        if root.is_dir() {
            if let Err(e) = find_files(root, &mut files) {
                eprintln!("error: cannot read {}: {e}", root.display());
                failed = true;
            }
        } else {
            files.push(root.clone());
        }
    }
    let mut changed = Vec::new();
    for path in &files {
        let name = path.display().to_string();
        // A manifest is no source: it is neither read nor rewritten.
        if crate::depscmd::refuse_package_file(path).is_err() {
            failed = true;
            continue;
        }
        let source = match std::fs::read_to_string(path) {
            Ok(source) => source,
            Err(e) => {
                eprintln!("error: cannot read {name}: {e}");
                failed = true;
                continue;
            }
        };
        let Some(out) = format(&name, &source) else {
            failed = true;
            continue;
        };
        if out == source {
            continue;
        }
        changed.push(name.clone());
        if diff {
            print!("{}", unified_diff(&name, &source, &out));
        }
        if !dry_run && let Err(e) = std::fs::write(path, out) {
            eprintln!("error: cannot write {name}: {e}");
            failed = true;
        }
    }
    if check && !changed.is_empty() {
        eprintln!("these files would be reformatted:");
        for name in &changed {
            eprintln!("  {name}");
        }
        failed = true;
    } else if diff && !changed.is_empty() {
        failed = true;
    }
    if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_diff_is_empty_for_identical_text() {
        assert_eq!(
            unified_diff("a.colibri", "fn main() {}\n", "fn main() {}\n"),
            ""
        );
    }

    #[test]
    fn unified_diff_formats_single_hunk_with_context() {
        let old = "fn main() {\n  print(1);  print(2)\n}\n";
        let new = "fn main() {\n    print(1)\n    print(2)\n}\n";
        let diff = unified_diff("a.colibri", old, new);
        assert_eq!(
            diff,
            "\
--- a.colibri
+++ a.colibri
@@ -1,3 +1,4 @@
 fn main() {
-  print(1);  print(2)
+    print(1)
+    print(2)
 }
"
        );
    }

    #[test]
    fn unified_diff_splits_distant_hunks() {
        let mut old_lines: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
        let mut new_lines = old_lines.clone();
        old_lines[1] = "old 2".to_string();
        new_lines[1] = "new 2".to_string();
        old_lines[18] = "old 19".to_string();
        new_lines[18] = "new 19".to_string();
        let old = format!("{}\n", old_lines.join("\n"));
        let new = format!("{}\n", new_lines.join("\n"));
        let diff = unified_diff("m.colibri", &old, &new);
        assert_eq!(diff.matches("@@ ").count(), 2, "{diff}");
        assert!(diff.contains("-old 2\n+new 2\n"), "{diff}");
        assert!(diff.contains("-old 19\n+new 19\n"), "{diff}");
    }
}
