//! `str`: what the string methods (`len`, `trim`, `split`, `replace`, ...) do not cover:
//! parsing numbers, lines, repeating, trimming prefixes, and `ord` and `chr` for the code of a
//! `char`. (Padding is a method of `str`:
//! `s.pad_left(width)`, `s.pad_right_with(width, fill)`.)

use colibri_runtime::{Ctx, Error, TypedError, Vm};

use crate::errors::error_kind;
use crate::plain;

error_kind!(
    "str",
    /// Why a text could not be read as a number or a bool (`str.Error.OutOfRange`).
    Kind {
        /// The text is empty.
        Empty,
        /// The text is not written like the thing asked for.
        Invalid,
        /// A whole number too big or too small for an `int`.
        OutOfRange,
    }
);

fn parse_int(text: &str) -> Result<i64, TypedError> {
    parse_radix(text, 10)
}

/// `text` as an `int` in `radix` (2 to 36): an optional sign and then digits, no prefix.
fn parse_radix(text: &str, radix: u32) -> Result<i64, TypedError> {
    i64::from_str_radix(text, radix).map_err(|e| {
        use std::num::IntErrorKind::{Empty, InvalidDigit, NegOverflow, PosOverflow};
        let (kind, why) = match e.kind() {
            Empty => (Kind::Empty, "the text is empty"),
            InvalidDigit => (Kind::Invalid, "it has a character that is not a digit"),
            PosOverflow | NegOverflow => (Kind::OutOfRange, "the number does not fit in an int"),
            _ => (Kind::Invalid, "it is not a number"),
        };
        kind.error(format!("cannot read `{text}` as an int: {why}"))
    })
}

fn parse_float(text: &str) -> Result<f64, TypedError> {
    text.parse::<f64>().map_err(|_| {
        let kind = if text.is_empty() {
            Kind::Empty
        } else {
            Kind::Invalid
        };
        kind.error(format!("cannot read `{text}` as a float"))
    })
}

pub(crate) fn register(vm: &mut Vm) -> Result<(), Error> {
    Kind::declare(vm)?;
    let mut m = vm.std_module("str");
    plain(m.register_fn_named("parse_int", ["text"], |text: String| parse_int(&text)))?;
    plain(
        m.register_fn_named(
            "parse_int_radix",
            ["text", "radix"],
            |cx: &mut Ctx, text: String, radix: i64| {
                let Some(radix) = u32::try_from(radix).ok().filter(|r| (2..=36).contains(r)) else {
                    cx.raise(format!("`parse_int_radix` needs a radix from 2 to 36, found {radix}"));
                };
                parse_radix(&text, radix)
            },
        ),
    )?;
    plain(m.register_fn_named("parse_float", ["text"], |text: String| parse_float(&text)))?;
    plain(
        m.register_fn_named("parse_bool", ["text"], |text: String| match text.as_str() {
            "true" => Ok(true),
            "false" => Ok(false),
            _ => {
                // Like `parse_int("")` and `parse_float("")`: nothing at all is `Empty`.
                let kind = if text.is_empty() {
                    Kind::Empty
                } else {
                    Kind::Invalid
                };
                Err(kind.error(format!(
                    "cannot read `{text}` as a bool (`true` or `false`)"
                )))
            }
        }),
    )?;
    // A `char` is a Unicode scalar value: `ord` is its number, `chr` the `char` of a number (none
    // for a surrogate or a number past `0x10FFFF`).
    plain(m.register_fn_named("ord", ["c"], |c: char| i64::from(u32::from(c))))?;
    plain(m.register_fn_named("chr", ["code"], |code: i64| {
        u32::try_from(code).ok().and_then(char::from_u32)
    }))?;
    // Split at `\n`, dropping a `\r` before it and the empty piece after a final newline.
    plain(
        m.register_fn_named("lines", ["text"], |cx: &mut Ctx, text: String| {
            // A line is a `String` made here and a Colibri string made from it, and each is a
            // value in the list: count them (an upper bound) before making any.
            let lines = text.bytes().filter(|b| *b == b'\n').count() + 1;
            cx.reserve_memory(lines.saturating_mul(2 * 56).saturating_add(text.len()));
            text.lines().map(str::to_string).collect::<Vec<_>>()
        }),
    )?;
    plain(m.register_fn_named(
        "repeat",
        ["text", "times"],
        |cx: &mut Ctx, text: String, times: i64| {
            let Ok(times) = usize::try_from(times) else {
                cx.raise(format!(
                    "`repeat` needs a count that is not negative, found {times}"
                ));
            };
            if text.len().saturating_mul(times) > (1 << 30) {
                cx.raise("`repeat`: the result would be more than a gigabyte");
            }
            // The result is made, then copied into a Colibri string.
            cx.reserve_memory(text.len().saturating_mul(times).saturating_mul(2));
            text.repeat(times)
        },
    ))?;
    plain(m.register_fn_named("trim_start", ["text"], |text: String| {
        text.trim_start().to_string()
    }))?;
    plain(m.register_fn_named("trim_end", ["text"], |text: String| {
        text.trim_end().to_string()
    }))?;
    plain(m.register_fn_named(
        "strip_prefix",
        ["text", "prefix"],
        |text: String, prefix: String| text.strip_prefix(&prefix).map(str::to_string),
    ))?;
    plain(m.register_fn_named(
        "strip_suffix",
        ["text", "suffix"],
        |text: String, suffix: String| text.strip_suffix(&suffix).map(str::to_string),
    ))?;
    Ok(())
}
