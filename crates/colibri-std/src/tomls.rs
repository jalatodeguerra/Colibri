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
//! - `toml.encode(value: json.Value) -> Result[str]`: serializes a `json.Value` map as TOML
//!   text, refusing non-map roots, `null`, and non-finite floats with `toml.Error.Unsupported`.
//!
//! The `toml` crate (`parse` feature only, so no serde) reads the text.

use colibri_runtime::{Ctx, Error, Vm};
use toml::de::{DeTable, DeValue};

use crate::errors::error_kind;
use crate::json::{Jv, decode_tree};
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

const MAX_DEPTH: usize = 128;
const MAX_NODES: usize = 1_000_000;

fn is_bare_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn write_basic_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{0c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_key(out: &mut String, key: &str) {
    if is_bare_key(key) {
        out.push_str(key);
    } else {
        write_basic_string(out, key);
    }
}

fn is_table_array(v: &Jv) -> bool {
    matches!(v, Jv::List(items) if !items.is_empty() && items.iter().all(|item| matches!(item, Jv::Map(_))))
}

struct TomlEncoder<'a, 'b> {
    cx: Option<&'a mut Ctx<'b>>,
    out: String,
    nodes: usize,
    next_reserve: usize,
}

impl TomlEncoder<'_, '_> {
    fn visit(&mut self) -> Result<(), String> {
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err("toml: the value has too many elements to encode".into());
        }
        if self.out.len() >= self.next_reserve {
            if let Some(cx) = self.cx.as_deref_mut() {
                cx.reserve_memory(self.out.len());
            }
            self.next_reserve = self.out.len().saturating_add(64 * 1024);
        }
        Ok(())
    }

    fn write_header(&mut self, prefix: &[String], array: bool) {
        if !self.out.is_empty() {
            self.out.push('\n');
        }
        self.out.push_str(if array { "[[" } else { "[" });
        for (i, seg) in prefix.iter().enumerate() {
            if i > 0 {
                self.out.push('.');
            }
            write_key(&mut self.out, seg);
        }
        self.out.push_str(if array { "]]\n" } else { "]\n" });
    }

    fn write_inline_value(&mut self, v: &Jv, depth: usize) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err("toml: the value is nested too deeply".into());
        }
        self.visit()?;
        match v {
            Jv::Null => return Err("toml: cannot encode null (TOML has no null value)".into()),
            Jv::Bool(b) => self.out.push_str(if *b { "true" } else { "false" }),
            Jv::Int(i) => self.out.push_str(&i.to_string()),
            Jv::Big(digits) => match digits.parse::<i64>() {
                Ok(i) => self.out.push_str(&i.to_string()),
                Err(_) => {
                    return Err(format!(
                        "toml: the integer {digits} does not fit in 64 bits"
                    ));
                }
            },
            Jv::Float(f) => {
                if !f.is_finite() {
                    return Err(format!("toml: cannot encode {f}"));
                }
                self.out.push_str(&format!("{f:?}"));
            }
            Jv::Str(s) => write_basic_string(&mut self.out, s),
            Jv::List(items) => {
                self.out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.write_inline_value(item, depth + 1)?;
                }
                self.out.push(']');
            }
            Jv::Map(entries) => {
                let mut seen = std::collections::HashSet::with_capacity(entries.len());
                self.out.push('{');
                if !entries.is_empty() {
                    self.out.push(' ');
                    for (i, (k, item)) in entries.iter().enumerate() {
                        if !seen.insert(k.as_str()) {
                            return Err(format!("toml: duplicate key `{k}`"));
                        }
                        if i > 0 {
                            self.out.push_str(", ");
                        }
                        write_key(&mut self.out, k);
                        self.out.push_str(" = ");
                        self.write_inline_value(item, depth + 1)?;
                    }
                    self.out.push(' ');
                }
                self.out.push('}');
            }
        }
        Ok(())
    }

    fn write_table(
        &mut self,
        entries: &[(String, Jv)],
        prefix: &[String],
        depth: usize,
    ) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err("toml: the value is nested too deeply".into());
        }
        self.visit()?;
        let mut seen = std::collections::HashSet::with_capacity(entries.len());
        for (k, _) in entries {
            if !seen.insert(k.as_str()) {
                return Err(format!("toml: duplicate key `{k}`"));
            }
        }

        let mut subtables: Vec<(&str, &Jv)> = Vec::new();
        for (k, v) in entries {
            match v {
                Jv::Map(_) => subtables.push((k, v)),
                _ if is_table_array(v) => subtables.push((k, v)),
                _ => {
                    write_key(&mut self.out, k);
                    self.out.push_str(" = ");
                    self.write_inline_value(v, depth + 1)?;
                    self.out.push('\n');
                }
            }
        }

        for (k, v) in subtables {
            let mut next_prefix = prefix.to_vec();
            next_prefix.push(k.to_string());
            match v {
                Jv::Map(sub) => {
                    let has_direct = sub
                        .iter()
                        .any(|(_, sv)| !matches!(sv, Jv::Map(_)) && !is_table_array(sv));
                    if sub.is_empty() || has_direct {
                        self.write_header(&next_prefix, false);
                    }
                    self.write_table(sub, &next_prefix, depth + 1)?;
                }
                Jv::List(items) => {
                    for item in items.iter() {
                        let Jv::Map(sub) = item else {
                            unreachable!("is_table_array checked all items are Map");
                        };
                        self.write_header(&next_prefix, true);
                        self.write_table(sub, &next_prefix, depth + 1)?;
                    }
                }
                _ => unreachable!(),
            }
        }
        Ok(())
    }
}

fn encode(value: &Jv, cx: Option<&mut Ctx>) -> Result<String, colibri_runtime::TypedError> {
    let Jv::Map(entries) = value else {
        return Err(Kind::Unsupported.error(format!(
            "toml: cannot encode a {} as a TOML document (the root must be a map)",
            value.kind()
        )));
    };
    let mut enc = TomlEncoder {
        cx,
        out: String::new(),
        nodes: 0,
        next_reserve: 64 * 1024,
    };
    enc.write_table(entries, &[], 0)
        .map_err(|m| Kind::Unsupported.error(m))?;
    let out = enc.out;
    if let Some(cx) = enc.cx {
        cx.reserve_memory(out.len());
    }
    Ok(out)
}

pub(crate) fn register(vm: &mut Vm) -> Result<(), Error> {
    Kind::declare(vm)?;
    let mut m = vm.std_module("toml");
    // `parse` returns the `json.Value` of the json module: one tree type for every format.
    m.uses("std.json")?;
    plain(m.register_fn_named("parse", ["text"], |text: String| read(&text)))?;
    m.register_fn_named("decode", ["text"], |cx: &mut Ctx, text: String| {
        let tree = read(&text)?;
        decode_tree(cx, &tree).map_err(|(unsupported, m)| {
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
    plain(m.register_fn_named(
        "encode",
        ["value"],
        |cx: &mut Ctx, value: Jv| encode(&value, Some(cx)),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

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
        let encoded = encode(&parsed, None).unwrap();
        let reparsed = read(&encoded).unwrap();
        assert_eq!(parsed, reparsed, "encoded:\n{encoded}");
    }

    #[test]
    fn rejects_non_map_root_null_and_non_finite_floats() {
        for bad_root in [
            Jv::Null,
            Jv::Bool(true),
            Jv::Int(1),
            Jv::Float(1.5),
            Jv::Str("hi".into()),
            Jv::List(Arc::new(vec![])),
        ] {
            assert!(encode(&bad_root, None).is_err(), "{bad_root:?}");
        }

        let with_null = Jv::Map(Arc::new(vec![("a".into(), Jv::Null)]));
        assert!(encode(&with_null, None).is_err());

        let nested_null = Jv::Map(Arc::new(vec![(
            "arr".into(),
            Jv::List(Arc::new(vec![Jv::Int(1), Jv::Null])),
        )]));
        assert!(encode(&nested_null, None).is_err());

        for non_finite in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let v = Jv::Map(Arc::new(vec![("f".into(), Jv::Float(non_finite))]));
            assert!(encode(&v, None).is_err(), "{non_finite}");
        }
    }

    #[test]
    fn encodes_empty_map_and_subtable_before_scalar_keys() {
        let empty = Jv::Map(Arc::new(vec![]));
        let text = encode(&empty, None).unwrap();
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
        let encoded = encode(&ordered, None).unwrap();
        assert_eq!(read(&encoded).unwrap(), ordered);
    }
}
