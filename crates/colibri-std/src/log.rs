//! `log`: leveled messages to standard error.
//!
//! - `debug`, `info`, `warn` and `error` take a message and optional `fields` (`none` by
//!   default); `debug_with` and the others take a `Map[str, str]` of fields.
//!   `log(level, message, fields = none)` and `log_with` take the level by name.
//! - A line is `[INFO] message key=value ...`, with the time before it (`2026-01-02T03:04:05.678Z
//!   [INFO] ...`, UTC) when timestamps are on. A field value is quoted when it is empty or has
//!   a space, quote, `=` or control character; a key has its spaces and `=` replaced by `_`.
//! - Only messages at or above the minimum level are written. The levels, lowest first, are
//!   `debug`, `info`, `warn` and `error`; the minimum can also be `off`. It is `info` until
//!   `set_level` says otherwise or the environment variable `COLIBRI_LOG` does: a comma
//!   separated list of a level and the word `time` (`COLIBRI_LOG=debug,time`). A call of
//!   `set_level` wins over the variable. A word the variable does not know is reported once,
//!   as a `[WARN]` line, and the rest is used.
//! - `level()` is the minimum, and `enabled(level)` says whether a message of that level
//!   would be written (it panics for a name that is not a level).
//! - Nothing here needs a capability: the line goes where `io.eprint` goes, and the variable
//!   is read for the module itself (never handed to the script).
//!
//! The settings belong to one program thread: a thread task has its own, which starts from
//! `COLIBRI_LOG`.

use colibri_runtime::{Ctx, DefaultValue, Error, TypedError, Vm};

use crate::config::State;
use crate::errors::error_kind;
use crate::plain;
use crate::values::StrMap;

error_kind!(
    "log",
    /// Why a log call failed (`log.Error.InvalidLevel`).
    Kind {
        /// The level is not one of `debug`, `info`, `warn`, `error` (or `off`, for the minimum).
        InvalidLevel,
    }
);

/// What a message is, and what the minimum can be (`Off` is above every message).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Level {
    Debug,
    Info,
    Warn,
    Error,
    Off,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Level::Debug => "debug",
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Error => "error",
            Level::Off => "off",
        }
    }

    fn upper_name(self) -> &'static str {
        match self {
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warn => "WARN",
            Level::Error => "ERROR",
            Level::Off => "OFF",
        }
    }

    fn parse(text: &str) -> Option<Level> {
        match text.trim().to_ascii_lowercase().as_str() {
            "debug" => Some(Level::Debug),
            "info" => Some(Level::Info),
            "warn" | "warning" => Some(Level::Warn),
            "error" => Some(Level::Error),
            "off" => Some(Level::Off),
            _ => None,
        }
    }
}

/// The settings of `log` in one `Vm`.
pub(crate) struct LogState {
    level: Level,
    timestamps: bool,
    /// Whether `COLIBRI_LOG` has been read (it is read at the first call of the module).
    env_read: bool,
}

impl Default for LogState {
    fn default() -> Self {
        LogState {
            level: Level::Info,
            timestamps: false,
            env_read: false,
        }
    }
}

/// What `COLIBRI_LOG` says: the level and the timestamps if it names them, and the words it
/// does not understand.
fn parse_env(text: &str) -> (Option<Level>, bool, Vec<String>, usize) {
    let (mut level, mut time, mut unknown, mut levels) = (None, false, Vec::new(), 0);
    for word in text.split(',').map(str::trim).filter(|w| !w.is_empty()) {
        match word.to_ascii_lowercase().as_str() {
            "time" | "timestamps" => time = true,
            _ => match Level::parse(word) {
                Some(l) => {
                    levels += 1;
                    level = Some(l);
                }
                None => unknown.push(word.to_string()),
            },
        }
    }
    (level, time, unknown, levels)
}

/// The days since 1970 and the time of day of `unix` seconds, as `2026-01-02T03:04:05.678Z`.
fn write_timestamp(out: &mut String, unix: f64) {
    use std::fmt::Write;
    let ms = if unix.is_finite() {
        (unix * 1000.0).floor() as i64
    } else {
        0
    };
    let days = ms.div_euclid(86_400_000);
    let in_day = ms.rem_euclid(86_400_000);
    let (y, m, d) = crate::datetime::civil_from_days(days);
    let _ = write!(
        out,
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        in_day / 3_600_000,
        in_day / 60_000 % 60,
        in_day / 1000 % 60,
        in_day % 1000
    );
}

/// A message on one line: a line break or another control character is written as an escape,
/// so that a message cannot make a line of its own (forge a `[ERROR]` line).
fn write_escaped(out: &mut String, message: &str) {
    use std::fmt::Write;
    if message.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        out.push_str(message);
        return;
    }
    for c in message.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{{{:x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
}

fn write_field_key(out: &mut String, key: &str) {
    if key.is_empty() {
        out.push('_');
        return;
    }
    for c in key.chars() {
        if c == '=' || c.is_whitespace() || c.is_control() {
            out.push('_');
        } else {
            out.push(c);
        }
    }
}

fn write_field_value(out: &mut String, value: &str) {
    use std::fmt::Write;
    let plain = !value.is_empty()
        && value
            .chars()
            .all(|c| !(c == '"' || c == '=' || c == '\\' || c.is_whitespace() || c.is_control()));
    if plain {
        out.push_str(value);
        return;
    }
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{{{:x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn format_line(
    time: Option<f64>,
    level: Level,
    message: &str,
    fields: &[(String, String)],
) -> String {
    let fields_len: usize = fields.iter().map(|(k, v)| k.len() + v.len() + 2).sum();
    let cap = (if time.is_some() { 25 } else { 0 }) + 8 + message.len() + fields_len + 1;
    let mut line = String::with_capacity(cap);
    if let Some(unix) = time {
        write_timestamp(&mut line, unix);
        line.push(' ');
    }
    line.push('[');
    line.push_str(level.upper_name());
    line.push_str("] ");
    write_escaped(&mut line, message);
    for (k, v) in fields {
        line.push(' ');
        write_field_key(&mut line, k);
        line.push('=');
        write_field_value(&mut line, v);
    }
    line.push('\n');
    line
}

/// Reads `COLIBRI_LOG` once; returns the line that reports a word it does not know.
fn read_env(state: &mut State) -> Option<String> {
    if state.log.env_read {
        return None;
    }
    state.log.env_read = true;
    let text = crate::os::lookup(state, "COLIBRI_LOG")?;
    let (level, time, unknown, levels) = parse_env(&text);
    if let Some(level) = level {
        state.log.level = level;
    }
    state.log.timestamps |= time;
    let mut notes = Vec::new();
    if !unknown.is_empty() {
        notes.push(format!(
            "log: ignoring {} in COLIBRI_LOG (it takes debug, info, warn, error, off and time)",
            unknown
                .iter()
                .map(|w| format!("`{w}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if levels > 1 {
        notes.push(format!(
            "log: COLIBRI_LOG names {levels} levels, the last one (`{}`) is used",
            state.log.level.name()
        ));
    }
    if notes.is_empty() {
        return None;
    }
    let time = state.log.timestamps.then(|| state.clock.unix_seconds());
    Some(
        notes
            .iter()
            .map(|n| format_line(time, Level::Warn, n, &[]))
            .collect(),
    )
}

/// Reads the environment (writing its complaint, if any) and gives the settings.
fn settings(cx: &mut Ctx) -> (Level, bool) {
    let (settings, note) = match cx.state_mut::<State>() {
        Some(state) => {
            let note = read_env(state);
            ((state.log.level, state.log.timestamps), note)
        }
        None => ((Level::Info, false), None),
    };
    if let Some(note) = note {
        crate::io::write_stderr(cx, &note);
    }
    settings
}

fn emit(cx: &mut Ctx, level: Level, message: &str, fields: &[(String, String)]) {
    let (minimum, timestamps) = settings(cx);
    if level < minimum {
        return;
    }
    let time = if timestamps {
        cx.state_mut::<State>().map(|s| s.clock.unix_seconds())
    } else {
        None
    };
    crate::io::write_stderr(cx, &format_line(time, level, message, fields));
}

fn message_level(name: &str) -> Result<Level, TypedError> {
    match Level::parse(name) {
        Some(level) if level != Level::Off => Ok(level),
        _ => Err(invalid(name, false)),
    }
}

fn invalid(name: &str, off_ok: bool) -> TypedError {
    let levels = if off_ok {
        "debug, info, warn, error or off"
    } else {
        "debug, info, warn or error"
    };
    Kind::InvalidLevel.error(format!("log: `{name}` is not a level (use {levels})"))
}

pub(crate) fn register(vm: &mut Vm) -> Result<(), Error> {
    Kind::declare(vm)?;
    let mut m = vm.std_module("log");
    macro_rules! level_fns {
        ($($name:literal, $with:literal => $level:expr);+ $(;)?) => {$(
            plain(
                m.register_fn_named(
                    $name,
                    ["message", "fields"],
                    |cx: &mut Ctx, message: String, fields: Option<StrMap>| {
                        let fields = fields.as_ref().map_or(&[][..], |f| f.0.as_slice());
                        emit(cx, $level, &message, fields);
                    },
                )?
                .default("fields", DefaultValue::None),
            )?;
            plain(m.register_fn_named(
                $with,
                ["message", "fields"],
                |cx: &mut Ctx, message: String, fields: StrMap| {
                    emit(cx, $level, &message, &fields.0);
                },
            ))?;
        )+};
    }
    level_fns! {
        "debug", "debug_with" => Level::Debug;
        "info", "info_with" => Level::Info;
        "warn", "warn_with" => Level::Warn;
        "error", "error_with" => Level::Error;
    }
    plain(
        m.register_fn_named(
            "log",
            ["level", "message", "fields"],
            |cx: &mut Ctx, level: String, message: String, fields: Option<StrMap>| {
                let level = message_level(&level)?;
                let fields = fields.as_ref().map_or(&[][..], |f| f.0.as_slice());
                emit(cx, level, &message, fields);
                Ok::<_, TypedError>(())
            },
        )?
        .default("fields", DefaultValue::None),
    )?;
    plain(m.register_fn_named(
        "log_with",
        ["level", "message", "fields"],
        |cx: &mut Ctx, level: String, message: String, fields: StrMap| {
            let level = message_level(&level)?;
            emit(cx, level, &message, &fields.0);
            Ok::<_, TypedError>(())
        },
    ))?;
    plain(
        m.register_fn_named("set_level", ["level"], |cx: &mut Ctx, level: String| {
            let level = Level::parse(&level).ok_or_else(|| invalid(&level, true))?;
            settings(cx);
            if let Some(state) = cx.state_mut::<State>() {
                state.log.level = level;
            }
            Ok::<_, TypedError>(())
        }),
    )?;
    plain(m.register_fn_named("level", [], |cx: &mut Ctx| {
        settings(cx).0.name().to_string()
    }))?;
    // Whether a message of this level would be written: for skipping work that only builds
    // the message. A name that is not a level is a mistake in the program, and a panic.
    plain(m.register_fn_named(
        "enabled",
        ["level"],
        |cx: &mut Ctx, level: String| -> bool {
            match message_level(&level) {
                Ok(level) => level >= settings(cx).0,
                Err(e) => cx.raise(e.message().to_string()),
            }
        },
    ))?;
    plain(
        m.register_fn_named("set_timestamps", ["on"], |cx: &mut Ctx, on: bool| {
            settings(cx);
            if let Some(state) = cx.state_mut::<State>() {
                state.log.timestamps = on;
            }
        }),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timestamp(unix: f64) -> String {
        let mut out = String::new();
        write_timestamp(&mut out, unix);
        out
    }

    fn field_key(key: &str) -> String {
        let mut out = String::new();
        write_field_key(&mut out, key);
        out
    }

    fn field_value(value: &str) -> String {
        let mut out = String::new();
        write_field_value(&mut out, value);
        out
    }

    #[test]
    fn the_time_is_utc_with_milliseconds() {
        assert_eq!(timestamp(0.0), "1970-01-01T00:00:00.000Z");
        assert_eq!(timestamp(1_700_000_000.25), "2023-11-14T22:13:20.250Z");
        assert_eq!(timestamp(-0.001), "1969-12-31T23:59:59.999Z");
        assert_eq!(timestamp(f64::NAN), "1970-01-01T00:00:00.000Z");
    }

    #[test]
    fn fields_are_quoted_only_when_they_have_to_be() {
        assert_eq!(field_value("abc"), "abc");
        assert_eq!(field_value(""), "\"\"");
        assert_eq!(field_value("a b"), "\"a b\"");
        assert_eq!(field_value("a=b"), "\"a=b\"");
        assert_eq!(field_value("say \"hi\"\n"), "\"say \\\"hi\\\"\\n\"");
        assert_eq!(field_value("back\\slash"), "\"back\\\\slash\"");
        assert_eq!(field_key("a b=c"), "a_b_c");
    }

    #[test]
    fn format_line_writes_timestamp_level_escaped_message_and_fields() {
        let fields = vec![
            ("req id".to_string(), "42".to_string()),
            ("msg".to_string(), "a b\n".to_string()),
        ];
        assert_eq!(
            format_line(Some(0.0), Level::Warn, "hello\nworld\x07", &fields),
            "1970-01-01T00:00:00.000Z [WARN] hello\\nworld\\u{7} req_id=42 msg=\"a b\\n\"\n"
        );
        assert_eq!(
            format_line(None, Level::Info, "plain ascii", &[]),
            "[INFO] plain ascii\n"
        );
    }

    #[test]
    fn the_environment_names_a_level_and_time() {
        assert_eq!(parse_env("debug"), (Some(Level::Debug), false, vec![], 1));
        assert_eq!(
            parse_env(" WARN , time"),
            (Some(Level::Warn), true, vec![], 1)
        );
        assert_eq!(parse_env(""), (None, false, vec![], 0));
        assert_eq!(
            parse_env("loud,error"),
            (Some(Level::Error), false, vec!["loud".to_string()], 1)
        );
    }
}
