//! `colibri clean [--dry-run] [path]`: removes cached runner build artifacts for a Colibri project.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Removes cached runner build artifacts for the project containing `path` (or the current directory).
pub fn run(path: Option<&Path>, dry_run: bool) -> ExitCode {
    let root = match project_root(path) {
        Ok(root) => root,
        Err(message) => {
            eprintln!("error: {message}");
            return ExitCode::from(1);
        }
    };
    let cache_root = match colibri_runtime::cache_root() {
        Ok(cache) => cache,
        Err(message) => {
            eprintln!("error: {message}");
            return ExitCode::from(1);
        }
    };
    let cache_dir =
        match colibri_lang::bindings::build::project_runner_dir(&cache_root.join("runners"), &root)
        {
            Ok(dir) => dir,
            Err(message) => {
                eprintln!("error: {message}");
                return ExitCode::from(1);
            }
        };
    let meta = match std::fs::symlink_metadata(&cache_dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            println!("nothing to clean for `{}`", root.display());
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("error: cannot inspect `{}`: {e}", cache_dir.display());
            return ExitCode::from(1);
        }
    };
    if meta.file_type().is_symlink() {
        eprintln!(
            "error: refusing to remove `{}`: it is a symbolic link",
            cache_dir.display()
        );
        return ExitCode::from(1);
    }
    if !meta.is_dir() {
        eprintln!(
            "error: refusing to remove `{}`: it is not a directory",
            cache_dir.display()
        );
        return ExitCode::from(1);
    }
    let bytes = match dir_size(&cache_dir) {
        Ok(bytes) => bytes,
        Err(e) => {
            eprintln!("error: cannot read `{}`: {e}", cache_dir.display());
            return ExitCode::from(1);
        }
    };
    if dry_run {
        println!(
            "would remove `{}` ({})",
            cache_dir.display(),
            format_bytes(bytes)
        );
        return ExitCode::SUCCESS;
    }
    if let Err(e) = std::fs::remove_dir_all(&cache_dir) {
        eprintln!("error: cannot remove `{}`: {e}", cache_dir.display());
        return ExitCode::from(1);
    }
    println!(
        "removed `{}` ({} freed)",
        cache_dir.display(),
        format_bytes(bytes)
    );
    ExitCode::SUCCESS
}

/// Finds the nearest ancestor containing `colibri.toml`, or returns an error if none exists.
fn project_root(path: Option<&Path>) -> Result<PathBuf, String> {
    let start_dir = match path {
        Some(p) => {
            let meta = std::fs::symlink_metadata(p)
                .map_err(|e| format!("cannot access `{}`: {e}", p.display()))?;
            if meta.is_dir() || (meta.file_type().is_symlink() && p.is_dir()) {
                p.to_path_buf()
            } else {
                p.parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
            }
        }
        None => PathBuf::from("."),
    };
    let abs = std::path::absolute(&start_dir).unwrap_or_else(|_| start_dir.clone());
    for dir in abs.ancestors() {
        if dir.join(colibri_runtime::MANIFEST_FILE).is_file() {
            return Ok(dir.to_path_buf());
        }
    }
    Err(format!(
        "`{}` is not inside a Colibri project (no `{}` found in it or any parent folder)",
        abs.display(),
        colibri_runtime::MANIFEST_FILE
    ))
}

/// Sums file sizes inside `root` iteratively without following symbolic links.
fn dir_size(root: &Path) -> Result<u64, std::io::Error> {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    Ok(total)
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} byte{}", if bytes == 1 { "" } else { "s" })
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB ({bytes} bytes)", bytes as f64 / 1024.0)
    } else {
        format!(
            "{:.1} MiB ({bytes} bytes)",
            bytes as f64 / (1024.0 * 1024.0)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_bytes_formats_small_and_large_counts() {
        assert_eq!(format_bytes(0), "0 bytes");
        assert_eq!(format_bytes(1), "1 byte");
        assert_eq!(format_bytes(512), "512 bytes");
        assert_eq!(format_bytes(1536), "1.5 KiB (1536 bytes)");
    }

    #[test]
    fn project_root_walks_up_to_manifest_from_nested_dir() {
        let base = std::env::temp_dir().join(format!("colibri-clean-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let nested = base.join("src/nested");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(base.join("colibri.toml"), "[package]\nname = \"demo\"\n").unwrap();
        let file = nested.join("mod.colibri");
        std::fs::write(&file, "fn f() {}\n").unwrap();

        assert_eq!(
            project_root(Some(&nested)).unwrap(),
            std::path::absolute(&base).unwrap()
        );
        assert_eq!(
            project_root(Some(&file)).unwrap(),
            std::path::absolute(&base).unwrap()
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn project_root_errors_outside_a_project() {
        let base =
            std::env::temp_dir().join(format!("colibri-clean-no-manifest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join(".colibri")).unwrap();
        let err = project_root(Some(&base)).unwrap_err();
        assert!(err.contains("colibri.toml"), "{err}");
        assert!(base.join(".colibri").is_dir());
        let _ = std::fs::remove_dir_all(&base);
    }
}
