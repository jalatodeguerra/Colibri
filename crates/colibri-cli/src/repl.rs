//! `colibri repl`: an interactive session (ARCHITECTURE §21).
//!
//! The session itself (entries, locals, definitions, values) is `colibri::Repl`; this module
//! is the terminal around it: line editing, history, `:commands` and printing.

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;

use colibri_runtime as colibri;
use colibri_runtime::Repl;

const HELP: &str = "\
Type a statement, an expression (its value is printed with its type) or a declaration
(fn, struct, class, enum, interface, impl, import, let, let mut, const). Everything persists.
A line that leaves a bracket or an expression open continues on the next line; an empty
line submits what is there.

  :help           this text
  :type <expr>    the type of an expression, without running it
  :vars           list the variables in this session and their types
  :load <file>    load the declarations of a file (top-level statements are ignored)
  :run            run the event loop until every coroutine has finished
  :reset          forget everything and start a new session
  :quit           leave (Ctrl-D does too)
";

/// Runs the REPL on stdin and stdout.
pub fn run() -> ExitCode {
    let interactive = io::stdin().is_terminal();
    let mut session = match Session::new(io::stderr().is_terminal()) {
        Ok(s) => s,
        Err(e) => {
            eprint!("{}", e.render(false));
            return ExitCode::from(1);
        }
    };
    if interactive {
        println!("colibri repl (:help for help, :quit or Ctrl-D to leave)");
        interactive_loop(&mut session);
    } else {
        piped_loop(&mut session);
    }
    ExitCode::SUCCESS
}

fn piped_loop(session: &mut Session) {
    let stdin = io::stdin();
    let mut pending = String::new();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if pending.is_empty() && line.trim_start().starts_with(':') {
            if !session.command(line.trim()) {
                return;
            }
            continue;
        }
        pending.push_str(&line);
        pending.push('\n');
        if Repl::is_complete(&pending) || line.trim().is_empty() {
            session.entry(&pending);
            pending.clear();
        }
    }
    if !pending.trim().is_empty() {
        session.entry(&pending);
    }
}

fn history_path() -> Option<std::path::PathBuf> {
    if !io::stdin().is_terminal() {
        return None;
    }
    if let Some(home) = std::env::var_os("COLIBRI_HOME").filter(|v| !v.is_empty()) {
        return Some(std::path::PathBuf::from(home).join("repl_history"));
    }
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME");
    home.filter(|v| !v.is_empty()).map(|d| {
        std::path::PathBuf::from(d)
            .join(".colibri")
            .join("repl_history")
    })
}

fn interactive_loop(session: &mut Session) {
    let Ok(mut editor) = rustyline::DefaultEditor::new() else {
        piped_loop(session);
        return;
    };
    let history = history_path();
    if let Some(path) = &history {
        let _ = editor.load_history(path);
    }
    let mut pending = String::new();
    loop {
        let prompt = if pending.is_empty() {
            "colibri> "
        } else {
            "     ... "
        };
        match editor.readline(prompt) {
            Ok(line) => {
                if pending.is_empty() && line.trim_start().starts_with(':') {
                    let _ = editor.add_history_entry(line.as_str());
                    if !session.command(line.trim()) {
                        break;
                    }
                    continue;
                }
                pending.push_str(&line);
                pending.push('\n');
                if Repl::is_complete(&pending) || line.trim().is_empty() {
                    let _ = editor.add_history_entry(pending.trim_end());
                    session.entry(&pending);
                    pending.clear();
                }
            }
            // Ctrl-C drops what was being typed.
            Err(rustyline::error::ReadlineError::Interrupted) => pending.clear(),
            Err(_) => break,
        }
    }
    if let Some(path) = &history {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = editor.save_history(path);
    }
}

struct Session {
    repl: Repl,
    color: bool,
}

impl Session {
    fn new(color: bool) -> Result<Session, colibri::Error> {
        let vm = crate::build_vm(crate::vm_builder().allow_all(), Vec::new());
        let mut repl = Repl::new(vm)?;
        repl.set_color(color);
        repl.set_warning_sink(|text| eprint!("{text}"));
        Ok(Session { repl, color })
    }

    /// Runs a `:command`; false means leave.
    fn command(&mut self, line: &str) -> bool {
        let (name, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let rest = rest.trim();
        match name {
            ":quit" | ":q" | ":exit" => return false,
            ":help" | ":h" | ":?" => print!("{HELP}"),
            ":reset" => match self.repl.reset() {
                Ok(()) => println!("session reset"),
                Err(e) => eprint!("{}", e.render(self.color)),
            },
            ":type" | ":t" => self.type_of(rest),
            ":vars" => self.list_vars(),
            ":load" | ":l" => self.load(rest),
            ":run" => {
                if let Err(e) = self.repl.run_event_loop() {
                    eprint!("{}", e.render(self.color));
                }
            }
            other => eprintln!("unknown command `{other}` (:help lists them)"),
        }
        let _ = io::stdout().flush();
        true
    }

    fn type_of(&mut self, expr: &str) {
        if expr.is_empty() {
            eprintln!("usage: :type <expression>");
            return;
        }
        match self.repl.type_of(expr) {
            Ok(ty) => println!("{ty}"),
            Err(e) => eprint!("{}", e.rendered()),
        }
    }

    fn list_vars(&mut self) {
        match self.repl.vars() {
            Ok(vars) if vars.is_empty() => println!("(no variables)"),
            Ok(vars) => {
                for (name, ty) in vars {
                    println!("{name}: {ty}");
                }
            }
            Err(e) => eprint!("{}", e.rendered()),
        }
    }

    fn load(&mut self, path: &str) {
        if path.is_empty() {
            eprintln!("usage: :load <file>");
            return;
        }
        if let Some(message) = colibri::not_a_script_plainly(Path::new(path)) {
            eprintln!("error: {path}: {message}");
            return;
        }
        match std::fs::read_to_string(Path::new(path)) {
            Ok(text) => {
                let result = self.repl.load(&text);
                show(result);
                let _ = io::stdout().flush();
            }
            Err(e) => eprintln!("error: cannot read {path}: {e}"),
        }
    }

    /// One entry: its value, its warnings or its error.
    fn entry(&mut self, text: &str) {
        let result = self.repl.eval_full(text);
        show(result);
        // Then the coroutines that are due: what they print comes after the value.
        let _ = io::stdout().flush();
        if let Err(e) = self.repl.run_due() {
            eprint!("{}", e.rendered());
        }
        let _ = io::stdout().flush();
    }
}

fn show(result: Result<colibri::ReplOutput, colibri::ReplError>) {
    match result {
        Ok(out) => {
            eprint!("{}", out.notes);
            if let Some(value) = out.value {
                println!("{value}");
            }
        }
        Err(e) => eprint!("{}", e.rendered()),
    }
}
