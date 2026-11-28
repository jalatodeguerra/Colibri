//! `log`: what reaches standard error. The golden harness sees standard output only, so the
//! lines themselves are checked here, with a manual clock and a fixed environment.

use std::collections::BTreeMap;

use colibri_runtime as colibri;
use colibri_std::{EnvSource, ManualClock, StdConfig};

/// Runs `main` of `source` with these environment variables; gives what it printed and what it
/// wrote to standard error.
fn run(env: &[(&str, &str)], source: &str) -> (String, String) {
    let out = colibri::SharedBuffer::new();
    let err = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    let vars: BTreeMap<String, String> = env
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let config = StdConfig {
        env: EnvSource::Fixed(vars),
        // 2023-11-14T22:13:20.250Z
        clock: Box::new(ManualClock::new(1_700_000_000.25)),
        ..StdConfig::default()
    };
    colibri_std::install_with(&mut vm, config).expect("installs");
    colibri_std::set_stderr(&mut vm, Box::new(err.clone()));
    vm.load_source("app/main.colibri", source)
        .expect("compiles");
    vm.run_main().expect("runs");
    (out.contents(), err.contents())
}

#[test]
fn a_message_has_its_level_and_fields() {
    let (out, err) = run(
        &[],
        r#"import log

fn main() {
    log.debug("hidden")
    log.info("started")
    log.warn_with("slow", {"ms": "250", "path": "/a b", "empty": ""})
    log.error("failed")
    log.log("info", "by name")
}
"#,
    );
    assert_eq!(out, "");
    assert_eq!(
        err,
        "[INFO] started\n[WARN] slow ms=250 path=\"/a b\" empty=\"\"\n[ERROR] failed\n[INFO] by name\n"
    );
}

#[test]
fn the_minimum_level_filters_and_off_silences() {
    let (out, err) = run(
        &[],
        r#"import log

fn main() {
    print(log.level())
    print(log.enabled("debug"))
    log.set_level("DEBUG")
    print(log.level())
    print(log.enabled("debug"))
    log.debug("now shown")
    log.set_level("error")
    log.warn("hidden")
    log.error("shown")
    log.set_level("off")
    log.error("hidden too")
    print(log.level())
    print(log.enabled("error"))
}
"#,
    );
    assert_eq!(out, "info\nfalse\ndebug\ntrue\noff\nfalse\n");
    assert_eq!(err, "[DEBUG] now shown\n[ERROR] shown\n");
}

#[test]
fn timestamps_are_utc_from_the_programs_clock() {
    let (_, err) = run(
        &[],
        r#"import log

fn main() {
    log.set_timestamps(true)
    log.info("with")
    log.set_timestamps(false)
    log.info("without")
}
"#,
    );
    assert_eq!(
        err,
        "2023-11-14T22:13:20.250Z [INFO] with\n[INFO] without\n"
    );
}

#[test]
fn the_environment_sets_the_level_and_the_time() {
    let program = "import log\n\nfn main() {\n    print(log.level())\n    log.debug(\"d\")\n    log.info(\"i\")\n}\n";
    let (out, err) = run(&[("COLIBRI_LOG", "debug,time")], program);
    assert_eq!(out, "debug\n");
    assert_eq!(
        err,
        "2023-11-14T22:13:20.250Z [DEBUG] d\n2023-11-14T22:13:20.250Z [INFO] i\n"
    );
    let (out, err) = run(&[("COLIBRI_LOG", "Warn")], program);
    assert_eq!(out, "warn\n");
    assert_eq!(err, "");
    // A word it does not know is reported once; the rest is used.
    let (out, err) = run(&[("COLIBRI_LOG", "loud, error")], program);
    assert_eq!(out, "error\n");
    assert_eq!(
        err,
        "[WARN] log: ignoring `loud` in COLIBRI_LOG (it takes debug, info, warn, error, off and time)\n"
    );
    // A call in the program wins over the variable.
    let (_, err) = run(
        &[("COLIBRI_LOG", "error")],
        "import log\n\nfn main() {\n    log.set_level(\"info\")\n    log.info(\"shown\")\n}\n",
    );
    assert_eq!(err, "[INFO] shown\n");
}

#[test]
fn a_bad_level_is_a_typed_error() {
    let (out, _) = run(
        &[],
        r#"import log

fn main() {
    for name in ["trace", "off", ""] {
        match log.log(name, "x") {
            ok(_) => print("logged")
            err(e) => print("{e.as[log.Error]() == some(log.Error.InvalidLevel)} {e.message()}")
        }
    }
    match log.set_level("loud") {
        ok(_) => print("set")
        err(e) => print(e.message())
    }
    print(log.level())
}
"#,
    );
    assert_eq!(
        out,
        "true log: `trace` is not a level (use debug, info, warn or error)\n\
         true log: `off` is not a level (use debug, info, warn or error)\n\
         true log: `` is not a level (use debug, info, warn or error)\n\
         log: `loud` is not a level (use debug, info, warn, error or off)\n\
         info\n"
    );
}

#[test]
fn a_message_cannot_make_a_line_of_its_own() {
    let (_, err) = run(
        &[],
        "import log\n\nfn main() {\n    log.info(\"one\\n[ERROR] forged\\r\\u{1}\")\n    log.info_with(\"x\", {\"\": \"v\"})\n}\n",
    );
    assert_eq!(err, "[INFO] one\\n[ERROR] forged\\r\\u{1}\n[INFO] x _=v\n");
}

#[test]
fn two_levels_in_the_environment_are_reported() {
    let (out, err) = run(
        &[("COLIBRI_LOG", "debug,info")],
        "import log\n\nfn main() {\n    print(log.level())\n}\n",
    );
    assert_eq!(out, "info\n");
    assert_eq!(
        err,
        "[WARN] log: COLIBRI_LOG names 2 levels, the last one (`info`) is used\n"
    );
}
