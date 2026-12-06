//! `os`: the environment, the program's arguments, the temporary folder and `exit`.

use std::collections::BTreeMap;

use colibri_runtime::{Cap, Ctx, Error, StrChannel, Vm};

use crate::config::{EnvSource, SignalMode, State};
use crate::errors::error_kind;
use crate::{needs, plain};

error_kind!(
    "os",
    /// Why a question to the operating system failed (`os.Error.NotFound`).
    Kind {
        NotFound,
        PermissionDenied,
        Other,
    }
);

pub(crate) fn lookup(state: &State, name: &str) -> Option<String> {
    if let Some(v) = state.env_overrides.get(name) {
        return v.clone();
    }
    match &state.env {
        EnvSource::Process => std::env::var(name).ok(),
        EnvSource::Fixed(vars) => vars.get(name).cloned(),
    }
}

/// The folder for temporary files: the configured one, or the system's.
pub(crate) fn temp_dir_of(cx: &mut Ctx) -> std::path::PathBuf {
    cx.state_mut::<State>()
        .and_then(|s| s.temp_dir.clone())
        .unwrap_or_else(std::env::temp_dir)
}

fn kind_of(e: &std::io::Error) -> Kind {
    match e.kind() {
        std::io::ErrorKind::NotFound => Kind::NotFound,
        std::io::ErrorKind::PermissionDenied => Kind::PermissionDenied,
        _ => Kind::Other,
    }
}

fn exit(cx: &mut Ctx, code: i64) -> colibri_runtime::Never {
    let Ok(code) = i32::try_from(code) else {
        cx.raise(format!("os.exit: {code} is not an exit code"));
    };
    if let Some(state) = cx.state_mut::<State>() {
        state.exit = Some(code);
    }
    cx.raise(format!("the program exited with code {code}"));
}

pub(crate) fn register(vm: &mut Vm) -> Result<(), Error> {
    Kind::declare(vm)?;
    let mut m = vm.std_module("os");
    needs(
        Cap::Os,
        m.register_fn_named("env", ["name"], |cx: &mut Ctx, name: String| {
            cx.state_mut::<State>().and_then(|s| lookup(s, &name))
        }),
    )?;
    // Every variable, sorted by name so that iteration order is the same on every run.
    needs(
        Cap::Os,
        m.register_fn_named("vars", [], |cx: &mut Ctx| {
            let mut all: BTreeMap<String, String> = BTreeMap::new();
            if let Some(state) = cx.state_mut::<State>() {
                match &state.env {
                    EnvSource::Process => {
                        all.extend(std::env::vars_os().filter_map(|(k, v)| {
                            Some((k.into_string().ok()?, v.into_string().ok()?))
                        }))
                    }
                    EnvSource::Fixed(vars) => all.extend(vars.clone()),
                }
                for (name, value) in &state.env_overrides {
                    match value {
                        Some(v) => all.insert(name.clone(), v.clone()),
                        None => all.remove(name),
                    };
                }
            }
            all
        }),
    )?;
    // Changes what this program sees, never the process's own environment.
    needs(
        Cap::Os,
        m.register_fn_named(
            "set_env",
            ["name", "value"],
            |cx: &mut Ctx, name: String, value: String| {
                if let Some(state) = cx.state_mut::<State>() {
                    state.env_overrides.insert(name, Some(value));
                }
            },
        ),
    )?;
    // Hides a variable from this program and the programs it starts, as `set_env` shows one.
    needs(
        Cap::Os,
        m.register_fn_named("unset_env", ["name"], |cx: &mut Ctx, name: String| {
            if let Some(state) = cx.state_mut::<State>() {
                state.env_overrides.insert(name, None);
            }
        }),
    )?;
    // The script's own arguments: the host hands them over, so they need no capability.
    plain(m.register_fn_named("args", [], |cx: &mut Ctx| {
        cx.state_mut::<State>()
            .map(|s| s.args.clone())
            .unwrap_or_default()
    }))?;
    needs(
        Cap::Os,
        m.register_fn_named("temp_dir", [], |cx: &mut Ctx| {
            crate::fs::script_path(&temp_dir_of(cx))
        }),
    )?;
    // The running executable: the process's own, whatever program it runs (for `colibri run`,
    // that is `colibri`).
    needs(
        Cap::Os,
        m.register_fn_named("exe_path", [], || {
            std::env::current_exe()
                .map(|p| crate::fs::script_path(&p))
                .map_err(|e| {
                    kind_of(&e).error(format!(
                        "cannot find the running executable: {}",
                        crate::fs::reason(&e)
                    ))
                })
        }),
    )?;
    // The folder the host says the program lives in; an error when it does not say.
    needs(
        Cap::Os,
        m.register_fn_named("program_dir", [], |cx: &mut Ctx| {
            match cx.state_mut::<State>().and_then(|s| s.program_dir.clone()) {
                Some(dir) => Ok(crate::fs::script_path(&dir)),
                None => Err(Kind::NotFound.error(
                    "this program has no folder of its own (it was not started from a script, a package or an executable)"
                        .to_string(),
                )),
            }
        }),
    )?;
    needs(
        Cap::Os,
        m.register_fn_named("cwd", [], || {
            std::env::current_dir()
                .map(|p| crate::fs::script_path(&p))
                .map_err(|e| {
                    kind_of(&e).error(format!(
                        "cannot find the current folder: {}",
                        crate::fs::reason(&e)
                    ))
                })
        }),
    )?;
    // What the system lets this process use, at least 1 (the task pool starts from the same number unless the host sets it).
    plain(m.register_fn_named("cpu_count", [], || {
        std::thread::available_parallelism().map_or(1, |n| i64::try_from(n.get()).unwrap_or(1))
    }))?;
    // The id of this process. Like `platform` and `args` it tells the program nothing about the
    // machine that it could not find out otherwise, so it needs no capability.
    plain(m.register_fn_named("pid", [], || i64::from(std::process::id())))?;
    // "linux", "macos", "windows", ...
    plain(m.register_fn_named("platform", [], || std::env::consts::OS.to_string()))?;
    // (Before `exit`, whose `!` result must come last in the interface text.)
    // A channel of the process's termination signals (see `crate::signals`).
    needs(Cap::Os, m.register_fn_named("interrupted", [], interrupted))?;
    // Ends the program as a panic does (`defer`s and `Drop` hooks run), without the panic's
    // report: the host reads the code with `colibri_std::exit_code`.
    needs(Cap::Os, m.register_fn_named("exit", ["code"], exit))?;
    Ok(())
}

fn interrupted(cx: &mut Ctx) -> StrChannel {
    let mode = cx.state_mut::<State>().map(|s| s.signals);
    match mode.unwrap_or_default() {
        SignalMode::Process => match crate::signals::subscribe() {
            Ok(channel) => channel,
            Err(why) => cx.raise(format!("os.interrupted: {why}")),
        },
        // The host keeps the signals: nothing is ever sent.
        SignalMode::Host => StrChannel::new(1),
        SignalMode::Worker => cx.raise(
            "os.interrupted: only the main program can ask for signals, not a thread task (call it in `main` and pass the channel to the task)",
        ),
    }
}
