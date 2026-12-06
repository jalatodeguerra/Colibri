//! `colibri new <name>`: creates a package folder that checks, runs and passes its test.

use std::fs;
use std::path::Path;
use std::process::ExitCode;

/// What `main.colibri` of a new package says: a function with a test, and `main` using it.
const MAIN: &str = "\
fn greeting(who: str) -> str => \"Hello, {who}!\"

fn main() {
    print(greeting(\"world\"))
}

test \"greeting names who it greets\" {
    assert_eq(greeting(\"Colibri\"), \"Hello, Colibri!\")
}
";

/// What `lib.colibri` of a new library package says: a public function with a test.
const LIB: &str = "\
pub fn greeting(who: str) -> str => \"Hello, {who}!\"

test \"greeting names who it greets\" {
    assert_eq(greeting(\"Colibri\"), \"Hello, Colibri!\")
}
";

/// Resolves the package name from `dir`, using the current directory when `dir` is `.` or has no
/// trailing component.
fn package_name(dir: &Path) -> Result<String, String> {
    let resolved;
    let source = if dir.file_name().is_some() {
        dir
    } else if dir == Path::new(".") || dir == Path::new("") {
        resolved =
            std::env::current_dir().map_err(|e| format!("cannot read the current folder: {e}"))?;
        resolved.as_path()
    } else {
        resolved = fs::canonicalize(dir).map_err(|_| {
            format!(
                "`{}` has no folder name to use as the package name",
                dir.display()
            )
        })?;
        resolved.as_path()
    };
    source
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .ok_or_else(|| {
            format!(
                "`{}` has no folder name to use as the package name",
                dir.display()
            )
        })
}

/// Creates the package in `dir`; its name is the last part of the path (or the current folder
/// name for `.`). `Err` is a message for the user.
pub fn create(dir: &Path) -> Result<(), String> {
    create_with(dir, false)
}

/// Creates a binary (`lib = false`) or library (`lib = true`) package in `dir`.
pub fn create_with(dir: &Path, lib: bool) -> Result<(), String> {
    let name = package_name(dir)?;
    if !colibri_runtime::is_package_name(&name) {
        return Err(format!(
            "`{name}` is not a valid package name: use letters, digits and `_`, not starting with a digit and not a keyword (it is what `import` says)"
        ));
    }
    if dir.exists() {
        let has_conflict = !dir.is_dir()
            || ["colibri.toml", "main.colibri", "lib.colibri"]
                .iter()
                .any(|f| dir.join(f).exists());
        if has_conflict {
            return Err(format!(
                "`{}` already exists and is not an empty folder; nothing was changed",
                dir.display()
            ));
        }
    }
    let write = |path: std::path::PathBuf, text: &str| {
        fs::write(&path, text).map_err(|e| format!("cannot write `{}`: {e}", path.display()))
    };
    fs::create_dir_all(dir).map_err(|e| format!("cannot create `{}`: {e}", dir.display()))?;
    write(
        dir.join("colibri.toml"),
        &format!("[package]\nname = \"{name}\"\n"),
    )?;
    let gitattributes = dir.join(".gitattributes");
    if !gitattributes.exists() {
        write(gitattributes, GITATTRIBUTES)?;
    }
    let gitignore = dir.join(".gitignore");
    if !gitignore.exists() {
        write(gitignore, GITIGNORE)?;
    }
    if lib {
        write(dir.join("lib.colibri"), LIB)
    } else {
        write(dir.join("main.colibri"), MAIN)
    }
}

/// What git must not turn into CRLF on Windows (`core.autocrlf`): the sources and the files
/// `colibri` writes and compares as text (a `.cbi` that differs only by line ends is not stale,
/// but the checkout should not show as modified either).
const GITATTRIBUTES: &str = "\
*.colibri text eol=lf
*.cbi text eol=lf
colibri.toml text eol=lf
colibri.lock text eol=lf
colibri.rust.lock text eol=lf
";

/// Local build artifacts that should not be tracked by git.
const GITIGNORE: &str = "\
target/
.cargo/config.toml
";

/// Runs the command; the exit code is 1 when the package could not be created.
pub fn run(dir: &Path, lib: bool) -> ExitCode {
    match create_with(dir, lib) {
        Ok(()) => {
            println!("Created the package in `{}`.", dir.display());
            let next = if lib { "check" } else { "run" };
            if dir == Path::new(".") {
                println!("Try:  colibri {next} && colibri test");
            } else {
                println!(
                    "Try:  cd {} && colibri {next} && colibri test",
                    dir.display()
                );
            }
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::from(1)
        }
    }
}
