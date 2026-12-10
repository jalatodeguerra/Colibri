//! The default of the native tier: `auto` in the `colibri` command whenever the tier is built, `off`
//! for a library user's `Vm`; `--native=off` and `COLIBRI_NATIVE=off` turn it off, and a bad value of
//! `COLIBRI_NATIVE` is an error.
//!
//! The command's mode comes from a process-wide flag and the environment, so each case runs in a
//! child process (this test binary again, told which case to run) with the environment it names.

use std::process::{Command, Output};

use colibri_lang::NATIVE_DEFAULT_AUTO;
use colibri_lang::{NativeError, resolve_native};
use colibri_runtime::{NATIVE_AVAILABLE, NativeMode, Vm};

/// A function that gets hot: a thousand calls and long loops.
const HOT: &str = "fn work(n: int) -> int {
    let mut s = 0
    let mut i = 0
    while i < n {
        s = s + i
        i = i + 1
    }
    return s
}

fn main() {
    let mut total = 0
    let mut k = 0
    while k < 3000 {
        total = total + work(50)
        k = k + 1
    }
    print(total)
}
";

fn run_hot(mut vm: Vm) -> colibri_runtime::NativeStats {
    vm.load_source("hot.colibri", HOT).expect("loads");
    vm.run_main().expect("runs");
    vm.native_stats()
}

fn compiled_something(stats: colibri_runtime::NativeStats) -> bool {
    stats.compiled > 0 && stats.entries > 0
}

// The pure order of choice.

#[test]
fn with_nothing_asked_the_mode_is_auto_when_the_tier_is_built_and_off_when_it_is_not() {
    let built = resolve_native(None, None, true, true).unwrap();
    assert_eq!(built.mode, NativeMode::Auto);
    assert!(!built.env_unavailable);
    let not_built = resolve_native(None, None, false, true).unwrap();
    assert_eq!(not_built.mode, NativeMode::Off);
    assert!(!not_built.env_unavailable);
}

#[test]
fn where_the_tier_is_not_on_by_default_only_the_flag_or_the_variable_turns_it_on() {
    let quiet = resolve_native(None, None, true, false).unwrap();
    assert_eq!(
        (quiet.mode, quiet.env_unavailable),
        (NativeMode::Off, false)
    );
    let mode = |flag, env| resolve_native(flag, env, true, false).unwrap().mode;
    assert_eq!(mode(None, Some("auto")), NativeMode::Auto);
    assert_eq!(mode(None, Some("always")), NativeMode::Always);
    assert_eq!(mode(Some(NativeMode::Auto), None), NativeMode::Auto);
}

#[test]
fn the_tier_is_on_by_default_on_every_system_macos_included() {
    // macOS keeps its code in `MAP_JIT` memory, so the hardened runtime is no reason to be off.
    assert!(NATIVE_DEFAULT_AUTO);
    let auto = resolve_native(None, None, true, NATIVE_DEFAULT_AUTO).unwrap();
    assert_eq!(auto.mode, NativeMode::Auto);
}

#[test]
fn the_flag_and_the_variable_turn_the_tier_off_and_the_flag_wins() {
    let mode = |flag, env, available| resolve_native(flag, env, available, true).unwrap().mode;
    assert_eq!(mode(Some(NativeMode::Off), None, true), NativeMode::Off);
    assert_eq!(mode(None, Some("off"), true), NativeMode::Off);
    assert_eq!(mode(None, Some("always"), true), NativeMode::Always);
    assert_eq!(mode(None, Some("auto"), true), NativeMode::Auto);
    assert_eq!(
        mode(Some(NativeMode::Off), Some("always"), true),
        NativeMode::Off
    );
    assert_eq!(
        mode(Some(NativeMode::Always), Some("off"), true),
        NativeMode::Always
    );
    // A flag that is not valid in this build is an error even when the variable says `off`.
    assert_eq!(
        resolve_native(Some(NativeMode::Auto), Some("off"), false, true),
        Err(NativeError::Unavailable)
    );
    assert_eq!(
        resolve_native(Some(NativeMode::Off), None, false, true)
            .unwrap()
            .mode,
        NativeMode::Off
    );
}

#[test]
fn a_bad_variable_is_an_error_and_a_variable_without_the_tier_only_warns() {
    assert_eq!(
        resolve_native(None, Some("fast"), true, true),
        Err(NativeError::BadEnv("fast".to_string()))
    );
    assert_eq!(
        resolve_native(None, Some("fast"), false, true),
        Err(NativeError::BadEnv("fast".to_string()))
    );
    let warn = resolve_native(None, Some("always"), false, true).unwrap();
    assert_eq!((warn.mode, warn.env_unavailable), (NativeMode::Off, true));
    let quiet = resolve_native(None, Some("off"), false, true).unwrap();
    assert_eq!(
        (quiet.mode, quiet.env_unavailable),
        (NativeMode::Off, false)
    );
}

// The same through the real functions, in child processes.

const CASE_VAR: &str = "COLIBRI_NATIVE_DEFAULT_CASE";

/// Runs the case named `case` of this binary in a child with `COLIBRI_NATIVE` set to `env` (or
/// removed) and without the test suites' hook.
fn child(case: &str, env: Option<&str>) -> Output {
    let mut cmd = Command::new(std::env::current_exe().expect("the test binary"));
    cmd.args(["--exact", "child_case", "--nocapture", "--test-threads=1"])
        .env(CASE_VAR, case)
        .env_remove("COLIBRI_NATIVE")
        .env_remove("COLIBRI_TEST_NATIVE")
        .env_remove("COLIBRI_TEST_NATIVE_STRESS");
    if let Some(env) = env {
        cmd.env("COLIBRI_NATIVE", env);
    }
    cmd.output().expect("the child runs")
}

fn assert_child_ok(case: &str, env: Option<&str>) {
    let out = child(case, env);
    assert!(
        out.status.success(),
        "case {case} with COLIBRI_NATIVE={env:?}:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// What a child does; run on its own it does nothing.
#[test]
fn child_case() {
    let Ok(case) = std::env::var(CASE_VAR) else {
        return;
    };
    let hot = |expect_native: bool| {
        let vm = colibri_lang::vm_builder()
            .allow_all()
            .stdout(Box::new(std::io::sink()))
            .build();
        let stats = run_hot(vm);
        assert_eq!(
            compiled_something(stats),
            expect_native,
            "the command's Vm, {stats:?}"
        );
    };
    match case.as_str() {
        "unset" => {
            let on = NATIVE_AVAILABLE && NATIVE_DEFAULT_AUTO;
            let want = if on {
                NativeMode::Auto
            } else {
                NativeMode::Off
            };
            assert_eq!(colibri_lang::native_mode(), Some(want));
            hot(on);
        }
        "env" => {
            // `COLIBRI_NATIVE` was given by the parent.
            let env = std::env::var("COLIBRI_NATIVE").unwrap();
            let want = match env.as_str() {
                "off" => NativeMode::Off,
                "auto" => NativeMode::Auto,
                _ => NativeMode::Always,
            };
            let want = if NATIVE_AVAILABLE {
                want
            } else {
                NativeMode::Off
            };
            assert_eq!(colibri_lang::native_mode(), Some(want));
            hot(want != NativeMode::Off);
        }
        "flag_off" => {
            // `--native=off` wins over a variable that asks for more.
            colibri_lang::set_native(Some(NativeMode::Off));
            assert_eq!(colibri_lang::native_mode(), Some(NativeMode::Off));
            hot(false);
        }
        other => panic!("no case {other}"),
    }
}

#[test]
fn the_command_runs_hot_code_natively_with_no_flag_and_no_variable_where_that_is_the_default() {
    assert_child_ok("unset", None);
}

#[test]
fn colibri_native_off_and_the_flag_keep_the_command_in_the_interpreter() {
    assert_child_ok("env", Some("off"));
    assert_child_ok("flag_off", None);
    assert_child_ok("flag_off", Some("always"));
}

#[test]
fn colibri_native_auto_and_always_still_work() {
    assert_child_ok("env", Some("auto"));
    assert_child_ok("env", Some("always"));
}

#[test]
fn an_invalid_colibri_native_ends_the_command_with_status_2() {
    let out = child("unset", Some("fast"));
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("COLIBRI_NATIVE must be `off`, `auto` or `always`, not `fast`"),
        "{err}"
    );
}

// The embedding API: a `Vm` built without asking never uses the tier, even when it is compiled in.

#[test]
fn a_vm_built_through_colibri_runtime_without_asking_stays_in_the_interpreter() {
    // Not the command's builder: the library's own.
    let vm = Vm::builder().stdout(Box::new(std::io::sink())).build();
    let stats = run_hot(vm);
    assert_eq!(
        stats,
        colibri_runtime::NativeStats::default(),
        "a plain Vm compiled something"
    );
}

#[test]
fn the_same_vm_asked_for_auto_compiles_the_hot_code_when_the_tier_is_built() {
    // Proves that the program above is hot enough, so that the test before it can fail.
    let vm = Vm::builder()
        .stdout(Box::new(std::io::sink()))
        .native(NativeMode::Auto)
        .build();
    let stats = run_hot(vm);
    assert_eq!(compiled_something(stats), NATIVE_AVAILABLE, "{stats:?}");
}
