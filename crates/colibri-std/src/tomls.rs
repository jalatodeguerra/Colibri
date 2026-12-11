//! `toml`: TOML text to an untyped `json.Value` or a typed struct, and `toml.encode` back.
//!
//! - `toml.parse(text) -> Result[json.Value]`: the document as a tree of `json.Value` (the
//!   class of the `json` module, which `toml` declares it uses, so importing `toml` brings
//!   `json` in), with its accessors (`doc.get("server")?.get("port")?.as_int()`, `kind()`,
//!   `as_list()`, ...), `to_json()` and `equals`. Tables keep the order of the text. Integers
//!   are `int`, floats are `float` (`inf` and `nan` too), and a date or time is its text as a
//!   `string` (`1979-05-27T07:32:00Z`): `kind()` does not tell it from a string.
//! - `toml.decode[T](text) -> Result[T]`: like `json.decode[T]`, through the same decoder:
//!   field names, `@rename`, `@skip`, defaults, `Option`, enums (a variant with data is a table
//!   with one key) and `json.Value` fields work the same, and a date or time reads into a
//!   `str`. A key that is not a field of the struct is ignored.
//! - `toml.decode_strict[T](text) -> Result[T]`: the same, but such a key is a `Mismatch`.
//! - `toml.encode(value) -> Result[str]` and `toml.pretty(value)`: a struct, a `Map[str, V]` or a
//!   `json.Value` table as a TOML document. The value is first written the way `json.encode`
//!   writes it (the same `@rename`, `@skip`, `@skip_none`, enums and `json.Value`), then the
//!   tree becomes TOML. What TOML cannot hold is an error: a document that is not a table, a
//!   `none` (or a `null`) inside a list, a number JSON has no word for (`nan`, an infinity) or
//!   an integer that does not fit 64 bits. A `none` field of a table is left out, as TOML has
//!   no null (and `decode` reads an absent key as `none`). A date read by `parse` is a
//!   string and is written as one (quoted); a `datetime.DateTime` is a struct and becomes a table. `pretty` puts the items of a list on lines of their own.
//!
//! The `toml` crate reads the text and writes it (its `serde` feature is used only for its own
//! `Table` and `Value` types).

use colibri_runtime::{Ctx, Error, Vm};
use toml::de::{DeTable, DeValue};

use crate::errors::error_kind;
use crate::json::{Jv, decode_tree, encode_tree};
use crate::plain;

error_kind!(
    "toml",
    /// Why a toml call failed (`toml.Error.Syntax`).
    Kind {
        /// The text is not TOML.
        Syntax,
        /// The TOML is fine but is not a value of the type asked for.
        Mismatch,
        /// The type cannot be read from TOML (a class, a function).
        Unsupported,
    }
);

fn value(v: &DeValue<'_>) -> Result<Jv, String> {
    Ok(match v {
        DeValue::String(s) => Jv::Str(s.as_ref().into()),
        DeValue::Integer(i) => match i64::from_str_radix(i.as_str(), i.radix()) {
            Ok(n) => Jv::Int(n),
            Err(_) => {
                return Err(format!(
                    "toml: the integer {} does not fit in 64 bits",
                    i.as_str()
                ));
            }
        },
        DeValue::Float(f) => match f.as_str().parse::<f64>() {
            Ok(n) => Jv::Float(n),
            Err(_) => return Err(format!("toml: cannot read the float {}", f.as_str())),
        },
        DeValue::Boolean(b) => Jv::Bool(*b),
        DeValue::Datetime(d) => Jv::Str(d.to_string().into()),
        DeValue::Array(items) => Jv::List(std::sync::Arc::new(
            items
                .iter()
                .map(|item| value(item.get_ref()))
                .collect::<Result<Vec<_>, _>>()?,
        )),
        DeValue::Table(table) => table_value(table)?,
    })
}

fn table_value(table: &DeTable<'_>) -> Result<Jv, String> {
    let mut entries = Vec::with_capacity(table.len());
    for (key, item) in table {
        entries.push((key.get_ref().to_string(), value(item.get_ref())?));
    }
    Ok(Jv::Map(std::sync::Arc::new(entries)))
}

fn read(text: &str) -> Result<Jv, colibri_runtime::TypedError> {
    let table = DeTable::parse(text).map_err(|e| Kind::Syntax.error(format!("toml: {e}")))?;
    table_value(table.get_ref()).map_err(|m| Kind::Mismatch.error(m))
}

/// The tree as a TOML value. `path` is where we are, for the messages.
fn to_toml(v: &Jv, path: &mut Vec<String>) -> Result<toml::Value, String> {
    let at = |path: &[String]| {
        if path.is_empty() {
            "the document".to_string()
        } else {
            format!("`{}`", path.join("."))
        }
    };
    Ok(match v {
        Jv::Null => {
            return Err(format!(
                "toml: {} is `none`: TOML has no null, so a list cannot hold it",
                at(path)
            ));
        }
        Jv::Bool(b) => toml::Value::Boolean(*b),
        Jv::Int(i) => toml::Value::Integer(*i),
        Jv::Big(digits) => {
            return Err(format!(
                "toml: {} is {digits}, which does not fit the 64-bit integers of TOML",
                at(path)
            ));
        }
        Jv::Float(f) => toml::Value::Float(*f),
        Jv::Str(s) => toml::Value::String(s.to_string()),
        Jv::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                path.push(i.to_string());
                out.push(to_toml(item, path)?);
                path.pop();
            }
            toml::Value::Array(out)
        }
        Jv::Map(entries) => toml::Value::Table(to_table(entries, path)?),
    })
}

/// A table; the entries that are `none` are left out.
fn to_table(entries: &[(String, Jv)], path: &mut Vec<String>) -> Result<toml::Table, String> {
    let mut table = toml::Table::new();
    for (key, item) in entries {
        if matches!(item, Jv::Null) {
            continue;
        }
        path.push(key.clone());
        let v = to_toml(item, path)?;
        path.pop();
        table.insert(key.clone(), v);
    }
    Ok(table)
}

fn write(
    cx: &mut Ctx,
    value: &colibri_runtime::Value,
    pretty: bool,
) -> Result<String, colibri_runtime::TypedError> {
    let tree = encode_tree(cx, value).map_err(|m| {
        Kind::Unsupported.error(
            m.replacen("json:", "toml:", 1)
                .replace("JSON has no such number", "`toml.encode` does not write it")
                .replace("a Map becomes an object", "a Map becomes a table"),
        )
    })?;
    let Jv::Map(entries) = &tree else {
        return Err(Kind::Unsupported.error(format!(
            "toml: a TOML document is a table, but this value is {}: wrap it in a struct or a `Map[str, V]`",
            match &tree {
                Jv::Null => "`none`",
                Jv::Bool(_) => "a bool",
                Jv::Int(_) | Jv::Big(_) | Jv::Float(_) => "a number",
                Jv::Str(_) => "a string",
                _ => "a list",
            }
        )));
    };
    let table = to_table(entries, &mut Vec::new()).map_err(|m| Kind::Unsupported.error(m))?;
    let text = if pretty {
        toml::to_string_pretty(&table)
    } else {
        toml::to_string(&table)
    };
    let text = text.map_err(|e| Kind::Unsupported.error(format!("toml: {e}")))?;
    cx.reserve_memory(text.len());
    Ok(text)
}

pub(crate) fn register(vm: &mut Vm) -> Result<(), Error> {
    Kind::declare(vm)?;
    let mut m = vm.std_module("toml");
    // `parse` returns the `json.Value` of the json module: one tree type for every format.
    m.uses("std.json")?;
    plain(
        m.register_fn_named("parse", ["text"], |cx: &mut Ctx, text: String| {
            cx.reserve_memory(text.len().saturating_mul(4));
            read(&text)
        }),
    )?;
    // fn encode[T](value: T) -> Result[str]
    plain(m.register_fn_named(
        "encode",
        ["value"],
        |cx: &mut Ctx, value: colibri_runtime::Value| write(cx, &value, false),
    ))?;
    plain(m.register_fn_named(
        "pretty",
        ["value"],
        |cx: &mut Ctx, value: colibri_runtime::Value| write(cx, &value, true),
    ))?;
    for (name, strict) in [("decode", false), ("decode_strict", true)] {
        m.register_fn_named(name, ["text"], move |cx: &mut Ctx, text: String| {
            cx.reserve_memory(text.len().saturating_mul(4));
            let tree = read(&text)?;
            decode_tree(cx, &tree, strict).map_err(|(unsupported, m)| {
                let m = m
                    .replacen("json:", "toml:", 1)
                    .replace("json works", "toml works");
                if unsupported {
                    Kind::Unsupported.error(m)
                } else {
                    Kind::Mismatch.error(m)
                }
            })
        })?
        .typed()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn encode_map(entries: &[(String, Jv)]) -> Result<String, colibri_runtime::TypedError> {
        let table = to_table(entries, &mut Vec::new()).map_err(|m| Kind::Unsupported.error(m))?;
        toml::to_string(&table).map_err(|e| Kind::Unsupported.error(format!("toml: {e}")))
    }

    #[test]
    fn round_trips_complex_documents() {
        let sample = r#"
title = "Colibri"
count = 42
ratio = 1.5
whole_float = 1.0
enabled = true
tags = ["a", "b\nc", ""]
empty = []
mixed = [1, { k = "v" }]
nested = [[{ a = 1 }]]

[empty_table]

["quoted.key"]
"with space" = "ok"

[server]
host = "127.0.0.1"
port = 8080

[server.tls]
required = false

[[items]]
name = "first"

[items.meta]
weight = 10

[[items]]
name = "second"

[items.meta]
weight = 20
"#;
        let parsed = read(sample).unwrap();
        let Jv::Map(entries) = &parsed else {
            panic!("expected map");
        };
        let encoded = encode_map(entries).unwrap();
        let reparsed = read(&encoded).unwrap();
        assert_eq!(parsed, reparsed, "encoded:\n{encoded}");
    }

    #[test]
    fn omits_null_table_entries_and_rejects_null_in_list_and_big_ints() {
        let with_null = vec![("a".into(), Jv::Null), ("b".into(), Jv::Int(1))];
        let text = encode_map(&with_null).unwrap();
        assert_eq!(text, "b = 1\n");

        let nested_null = vec![("arr".into(), Jv::List(Arc::new(vec![Jv::Int(1), Jv::Null])))];
        assert!(encode_map(&nested_null).is_err());

        let big_int = vec![("n".into(), Jv::Big("18446744073709551615".into()))];
        assert!(encode_map(&big_int).is_err());
    }

    #[test]
    fn encodes_empty_map_and_subtable_before_scalar_keys() {
        let empty = Jv::Map(Arc::new(vec![]));
        let text = encode_map(&[]).unwrap();
        assert_eq!(text, "");
        assert_eq!(read(&text).unwrap(), empty);

        // Subtable appears before scalar in insertion order; encoding must still stay valid TOML.
        let ordered = Jv::Map(Arc::new(vec![
            (
                "sub".into(),
                Jv::Map(Arc::new(vec![("x".into(), Jv::Int(1))])),
            ),
            ("top".into(), Jv::Int(2)),
        ]));
        let Jv::Map(entries) = &ordered else {
            panic!("expected map");
        };
        let encoded = encode_map(entries).unwrap();
        assert_eq!(read(&encoded).unwrap(), ordered);
    }
}
