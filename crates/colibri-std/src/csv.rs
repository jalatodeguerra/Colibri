//! `csv`: RFC 4180 text to records and back.
//!
//! - `parse(text) -> Result[List[List[str]]]`: every record as a list of fields.
//! - `parse_rows(text) -> Result[List[Map[str, str]]]`: the first record is the header; each
//!   other record becomes a map from column name to field, in column order. A record with a
//!   different number of fields than the header, or a repeated column name, is an error.
//! - `write(records) -> str` and `write_rows(header, rows) -> str` write records back, each
//!   ended by CRLF. A field is quoted only when it has to be (it holds the separator, a quote,
//!   CR or LF, or it is the first field of the text and starts with U+FEFF, which a reader
//!   would take for a byte order mark), and a record of one empty field or of no field is
//!   written `""` so it is not a blank line. So `parse_with(write_with(x, s), s) == x` for
//!   every `x` whose records have at least one field; a record with none reads back as
//!   `[""]`, because CSV cannot tell them apart.
//!   In `write_rows` a key that a row lacks is written as an empty field and a key that is
//!   not in the header is ignored.
//! - `parse_with`, `parse_rows_with`, `write_with` and `write_rows_with` take the separator (one
//!   character, such as `";"` or `"\t"`) as their second argument.
//!
//! Line numbers in errors count CRLF, LF and a lone CR as one line end each, also inside a
//! quoted field.
//!
//! Reading accepts CRLF, LF and a lone CR as line ends, a final line end or none, a leading
//! byte order mark, and quoted fields that hold separators, doubled quotes (`""`) and line
//! breaks. A blank line (nothing between two line ends) is skipped; to say a record of one
//! empty field, quote it. A quote in the middle of an unquoted field, text after the closing
//! quote of a field and an unclosed quote are syntax errors with a line and column.

use std::collections::HashMap;

use colibri_runtime::{Ctx, Error, TypedError, Vm};

use crate::errors::error_kind;
use crate::plain;
use crate::values::StrMap as Row;

error_kind!(
    "csv",
    /// Why a csv call failed (`csv.Error.Syntax`).
    Kind {
        /// The text is not valid CSV (an unclosed or misplaced quote).
        Syntax,
        /// The CSV is fine but does not fit what was asked: a record with another number of
        /// fields than the header, or a column name that appears twice.
        Shape,
        /// The separator is not one character, or is a quote or a line break.
        Separator,
    }
);

/// The separator as a character: one character that is not a quote or a line break.
fn separator(sep: &str) -> Result<char, TypedError> {
    let mut chars = sep.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if !matches!(c, '"' | '\r' | '\n') => Ok(c),
        _ => Err(Kind::Separator.error(format!(
            "csv: the separator must be one character that is not a quote or a line break, found {sep:?}"
        ))),
    }
}

/// Reads records. `Err` is a complete message.
fn parse(
    text: &str,
    sep: char,
    reserve: &mut dyn FnMut(usize),
) -> Result<Vec<Vec<String>>, String> {
    reserve(text.len().saturating_mul(4));
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut records: Vec<Vec<String>> = Vec::new();
    let mut total_fields = 0usize;
    let mut chars = text.chars().peekable();
    let (mut line, mut column) = (1usize, 1usize);
    let fail = |line: usize, column: usize, what: &str| {
        Err(format!(
            "csv: invalid syntax at line {line}, column {column}: {what}"
        ))
    };
    loop {
        // One record.
        let mut record: Vec<String> = Vec::new();
        let mut quoted_any = false;
        loop {
            let mut field = String::new();
            if chars.peek() == Some(&'"') {
                quoted_any = true;
                let (open_line, open_column) = (line, column);
                chars.next();
                column += 1;
                loop {
                    match chars.next() {
                        None => {
                            return fail(open_line, open_column, "this quote is never closed");
                        }
                        Some('"') => {
                            column += 1;
                            if chars.peek() == Some(&'"') {
                                chars.next();
                                column += 1;
                                field.push('"');
                            } else {
                                break;
                            }
                        }
                        Some('\n') => {
                            line += 1;
                            column = 1;
                            field.push('\n');
                        }
                        // CRLF is one line end, a lone CR is one too (both stay in the field).
                        Some('\r') => {
                            field.push('\r');
                            if chars.peek() == Some(&'\n') {
                                chars.next();
                                field.push('\n');
                            }
                            line += 1;
                            column = 1;
                        }
                        Some(c) => {
                            column += 1;
                            field.push(c);
                        }
                    }
                }
                match chars.peek() {
                    None | Some('\r' | '\n') => {}
                    Some(&c) if c == sep => {}
                    Some(_) => {
                        return fail(
                            line,
                            column,
                            "after the closing quote only a separator or the end of the line may follow",
                        );
                    }
                }
            } else {
                while let Some(&c) = chars.peek() {
                    if c == sep || c == '\r' || c == '\n' {
                        break;
                    }
                    if c == '"' {
                        return fail(
                            line,
                            column,
                            "a quote may only start a field (quote the whole field to put a quote in it)",
                        );
                    }
                    field.push(c);
                    chars.next();
                    column += 1;
                }
            }
            record.push(field);
            total_fields += 1;
            if total_fields & 1023 == 0 {
                reserve(1024 * 64);
            }
            match chars.peek().copied() {
                Some(c) if c == sep => {
                    chars.next();
                    column += 1;
                }
                _ => break,
            }
        }
        // The line end (CRLF, LF or a lone CR) or the end of the text.
        let at_end = match chars.next() {
            None => true,
            Some('\r') => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                false
            }
            Some(_) => false,
        };
        line += 1;
        column = 1;
        let blank = record.len() == 1 && record[0].is_empty() && !quoted_any;
        if !blank {
            records.push(record);
        }
        if at_end || chars.peek().is_none() {
            reserve(
                total_fields
                    .saturating_mul(64)
                    .saturating_add(records.len().saturating_mul(64)),
            );
            return Ok(records);
        }
    }
}

/// Writes a field, quoting it only when it has to be: it holds the separator, a quote, CR or
/// LF, or it is the first field of the text and starts with U+FEFF (a reader would take that for
/// a byte order mark and drop it).
fn write_field(out: &mut String, field: &str, sep: char, first: bool) {
    if field.contains([sep, '"', '\r', '\n']) || (first && field.starts_with('\u{feff}')) {
        out.push('"');
        let mut rest = field;
        while let Some(idx) = rest.find('"') {
            out.push_str(&rest[..idx]);
            out.push_str("\"\"");
            rest = &rest[idx + 1..];
        }
        out.push_str(rest);
        out.push('"');
    } else {
        out.push_str(field);
    }
}

fn write<'a>(
    records: impl IntoIterator<Item = Vec<&'a str>>,
    sep: char,
    reserve: &mut dyn FnMut(usize),
) -> String {
    let mut out = String::new();
    let mut first_record = true;
    let mut next_check = 64 * 1024usize;
    for record in records {
        match record.as_slice() {
            // A record of one empty field, or of none, is `""`, so it is not a blank line
            // (which a reader skips). `[]` reads back as `[""]`: CSV cannot tell them apart.
            [] | [""] => out.push_str("\"\""),
            fields => {
                for (i, f) in fields.iter().enumerate() {
                    if i > 0 {
                        out.push(sep);
                    }
                    if out.len().saturating_add(f.len().saturating_mul(2)) >= next_check {
                        reserve(out.len().saturating_add(f.len().saturating_mul(2)));
                        next_check = out
                            .len()
                            .saturating_add(f.len().saturating_mul(2))
                            .saturating_add(64 * 1024);
                    }
                    write_field(&mut out, f, sep, first_record && i == 0);
                }
            }
        }
        first_record = false;
        out.push_str("\r\n");
    }
    reserve(out.len());
    out
}

fn parse_rows(
    text: &str,
    sep: char,
    reserve: &mut dyn FnMut(usize),
) -> Result<Vec<Row>, TypedError> {
    let parsed = parse(text, sep, reserve).map_err(|m| Kind::Syntax.error(m))?;
    let mut records = parsed.into_iter();
    let Some(header) = records.next() else {
        return Ok(Vec::new());
    };
    let mut seen = std::collections::HashSet::with_capacity(header.len());
    let mut header_bytes = 0usize;
    for name in &header {
        header_bytes = header_bytes.saturating_add(name.len());
        if !seen.insert(name.as_str()) {
            return Err(Kind::Shape.error(format!(
                "csv: the column `{name}` appears twice in the header"
            )));
        }
    }
    reserve(
        records
            .len()
            .saturating_mul(header_bytes.saturating_add(header.len().saturating_mul(64))),
    );
    records
        .enumerate()
        .map(|(n, record)| {
            if record.len() != header.len() {
                return Err(Kind::Shape.error(format!(
                    "csv: record {} has {} fields, but the header has {}",
                    n + 2,
                    record.len(),
                    header.len()
                )));
            }
            Ok(Row(header.iter().cloned().zip(record).collect()))
        })
        .collect()
}

fn write_rows(
    header: &[String],
    rows: &[Row],
    sep: char,
    reserve: &mut dyn FnMut(usize),
) -> String {
    let total_rows = rows.len().saturating_add(1);
    let cells = total_rows.saturating_mul(header.len());
    let ptr_bytes = cells
        .saturating_mul(std::mem::size_of::<&str>())
        .saturating_add(total_rows.saturating_mul(std::mem::size_of::<Vec<&str>>()));
    let min_out = total_rows.saturating_mul(header.len().saturating_add(1));
    reserve(ptr_bytes.saturating_add(min_out));
    let mut records: Vec<Vec<&str>> = vec![header.iter().map(String::as_str).collect()];
    for row in rows {
        // One hash lookup per header cell instead of a scan of the row.
        let by_name: HashMap<&str, &str> = row
            .0
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        records.push(
            header
                .iter()
                .map(|name| by_name.get(name.as_str()).copied().unwrap_or(""))
                .collect(),
        );
    }
    write(records, sep, reserve)
}

fn write_lists(records: &[Vec<String>], sep: char, reserve: &mut dyn FnMut(usize)) -> String {
    let cells: usize = records.iter().map(Vec::len).sum();
    reserve(
        cells
            .saturating_mul(std::mem::size_of::<&str>())
            .saturating_add(
                records
                    .len()
                    .saturating_mul(std::mem::size_of::<Vec<&str>>()),
            ),
    );
    write(
        records
            .iter()
            .map(|r| r.iter().map(String::as_str).collect()),
        sep,
        reserve,
    )
}

pub(crate) fn register(vm: &mut Vm) -> Result<(), Error> {
    Kind::declare(vm)?;
    let mut m = vm.std_module("csv");
    let syntax = |m: String| Kind::Syntax.error(m);
    plain(
        m.register_fn_named(
            "parse",
            ["text", "separator"],
            move |cx: &mut Ctx, text: String, sep: String| {
                parse(&text, separator(&sep)?, &mut |n| cx.reserve_memory(n)).map_err(syntax)
            },
        )?
        .default("separator", ","),
    )?;
    plain(m.register_fn_named(
        "parse_with",
        ["text", "separator"],
        move |cx: &mut Ctx, text: String, sep: String| {
            parse(&text, separator(&sep)?, &mut |n| cx.reserve_memory(n)).map_err(syntax)
        },
    ))?;
    plain(
        m.register_fn_named(
            "parse_rows",
            ["text", "separator"],
            |cx: &mut Ctx, text: String, sep: String| {
                parse_rows(&text, separator(&sep)?, &mut |n| cx.reserve_memory(n))
            },
        )?
        .default("separator", ","),
    )?;
    plain(m.register_fn_named(
        "parse_rows_with",
        ["text", "separator"],
        |cx: &mut Ctx, text: String, sep: String| {
            parse_rows(&text, separator(&sep)?, &mut |n| cx.reserve_memory(n))
        },
    ))?;
    plain(m.register_fn_named(
        "write",
        ["records"],
        |cx: &mut Ctx, records: Vec<Vec<String>>| {
            write_lists(&records, ',', &mut |n| cx.reserve_memory(n))
        },
    ))?;
    plain(m.register_fn_named(
        "write_with",
        ["records", "separator"],
        |cx: &mut Ctx, records: Vec<Vec<String>>, sep: String| {
            Ok::<_, TypedError>(write_lists(&records, separator(&sep)?, &mut |n| {
                cx.reserve_memory(n)
            }))
        },
    ))?;
    plain(m.register_fn_named(
        "write_rows",
        ["header", "rows"],
        |cx: &mut Ctx, header: Vec<String>, rows: Vec<Row>| {
            write_rows(&header, &rows, ',', &mut |n| cx.reserve_memory(n))
        },
    ))?;
    plain(m.register_fn_named(
        "write_rows_with",
        ["header", "rows", "separator"],
        |cx: &mut Ctx, header: Vec<String>, rows: Vec<Row>, sep: String| {
            Ok::<_, TypedError>(write_rows(&header, &rows, separator(&sep)?, &mut |n| {
                cx.reserve_memory(n)
            }))
        },
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(text: &str) -> Vec<Vec<String>> {
        parse(text, ',', &mut |_| {}).unwrap()
    }

    fn rows(r: &[&[&str]]) -> Vec<Vec<String>> {
        r.iter()
            .map(|r| r.iter().map(|s| s.to_string()).collect())
            .collect()
    }

    #[test]
    fn plain_records_and_line_ends() {
        let want = rows(&[&["a", "b"], &["1", "2"]]);
        for text in [
            "a,b\r\n1,2\r\n",
            "a,b\n1,2\n",
            "a,b\n1,2",
            "a,b\r1,2",
            "\u{feff}a,b\n1,2",
        ] {
            assert_eq!(p(text), want, "{text:?}");
        }
        assert_eq!(p(""), rows(&[]));
        assert_eq!(p("\n\n"), rows(&[]));
        assert_eq!(p("a,,\n,"), rows(&[&["a", "", ""], &["", ""]]));
        assert_eq!(p("a\n\nb"), rows(&[&["a"], &["b"]]));
    }

    #[test]
    fn quoted_fields() {
        assert_eq!(
            p("\"a,b\",\"say \"\"hi\"\"\",\"line1\r\nline2\"\n\"\",x"),
            rows(&[&["a,b", "say \"hi\"", "line1\r\nline2"], &["", "x"]])
        );
        // A quoted empty field is a record, not a blank line.
        assert_eq!(p("\"\"\n"), rows(&[&[""]]));
    }

    #[test]
    fn syntax_errors_say_where() {
        let e = parse("a,b\n1,\"x", ',', &mut |_| {}).unwrap_err();
        assert!(
            e.contains("line 2, column 3") && e.contains("never closed"),
            "{e}"
        );
        let e = parse("a,b\"c\n", ',', &mut |_| {}).unwrap_err();
        assert!(e.contains("line 1, column 4"), "{e}");
        let e = parse("\"a\"b\n", ',', &mut |_| {}).unwrap_err();
        assert!(e.contains("line 1, column 4"), "{e}");
    }

    #[test]
    fn other_separators() {
        assert_eq!(
            parse("a;b\n\"c;d\";e", ';', &mut |_| {}).unwrap(),
            rows(&[&["a", "b"], &["c;d", "e"]])
        );
        assert_eq!(
            parse("a\tb", '\t', &mut |_| {}).unwrap(),
            rows(&[&["a", "b"]])
        );
        assert!(separator("").is_err());
        assert!(separator("ab").is_err());
        assert!(separator("\"").is_err());
        assert!(separator("\n").is_err());
        assert_eq!(separator("é").unwrap(), 'é');
    }

    #[test]
    fn line_numbers_count_every_kind_of_line_end_in_quoted_fields() {
        for (text, line) in [
            ("\"a\nb\"x", 2),
            ("\"a\r\nb\"x", 2),
            ("\"a\rb\"x", 2),
            ("\"a\r\r\nb\nc\"x", 4),
            ("a\r\"b\r\nc\"x", 3),
        ] {
            let e = parse(text, ',', &mut |_| {}).unwrap_err();
            assert!(
                e.contains(&format!("line {line}, column 3")),
                "{text:?}: {e}"
            );
        }
        // The content keeps its line ends.
        assert_eq!(p("\"a\r\nb\rc\""), rows(&[&["a\r\nb\rc"]]));
    }

    #[test]
    fn many_columns_are_checked_and_written_in_linear_time() {
        let n = 50_000;
        let header: Vec<String> = (0..n).map(|i| format!("c{i}")).collect();
        let text = format!("{}\n{}\n", header.join(","), vec!["x"; n].join(","));
        let started = std::time::Instant::now();
        assert_eq!(parse_rows(&text, ',', &mut |_| {}).unwrap().len(), 1);
        let dup = format!("{},c0\n", header.join(","));
        assert!(parse_rows(&dup, ',', &mut |_| {}).is_err());
        let row = Row(header
            .iter()
            .map(|h| (h.clone(), "v".to_string()))
            .collect());
        let out = write_rows(&header, &[row], ',', &mut |_| {});
        assert!(out.ends_with(&format!("{}\r\n", vec!["v"; n].join(","))));
        assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
    }

    #[test]
    fn write_then_parse_gives_back_the_records() {
        let awkward = [
            "",
            " ",
            "a",
            "\u{feff}",
            "\u{feff}a",
            "a\u{feff}",
            ",",
            ";",
            "\"",
            "\"\"",
            "\r",
            "\n",
            "\r\n",
            "a\rb",
            "x\ny",
            "\t",
            "é\u{7f}\u{0}",
            "line\r\n",
            "\"q\",\r\n\"",
        ];
        for sep in [',', ';', '\t'] {
            // Every field first, alone, and in a pair, in the first and in a later record.
            let mut data: Vec<Vec<String>> = Vec::new();
            for a in awkward {
                data.push(vec![a.to_string()]);
                for b in awkward {
                    data.push(vec![a.to_string(), b.to_string()]);
                }
            }
            for later in [false, true] {
                let mut d = data.clone();
                if later {
                    d.insert(0, vec!["head".to_string()]);
                }
                let text = write_lists(&d, sep, &mut |_| {});
                assert_eq!(
                    parse(&text, sep, &mut |_| {}).unwrap(),
                    d,
                    "separator {sep:?}"
                );
            }
        }
        // A BOM at the start is quoted; one in a later record is not needed.
        assert_eq!(
            write_lists(&rows(&[&["\u{feff}a"]]), ',', &mut |_| {}),
            "\"\u{feff}a\"\r\n"
        );
        // No fields is written like one empty field.
        assert_eq!(write_lists(&[vec![]], ',', &mut |_| {}), "\"\"\r\n");
        assert_eq!(p(&write_lists(&[vec![]], ',', &mut |_| {})), rows(&[&[""]]));
    }

    #[test]
    fn writing_quotes_only_when_needed_and_round_trips() {
        let data = rows(&[
            &["plain", "a,b", "q\"q", "multi\nline", ""],
            &[""],
            &["x", ""],
        ]);
        let text = write_lists(&data, ',', &mut |_| {});
        assert_eq!(
            text,
            "plain,\"a,b\",\"q\"\"q\",\"multi\nline\",\r\n\"\"\r\nx,\r\n"
        );
        assert_eq!(p(&text), data);
    }

    #[test]
    fn direct_write_handles_bom_quotes_and_custom_separators() {
        let data = rows(&[
            &["\u{feff}first", "a\"\"b", "c;d"],
            &["\u{feff}second", "plain"],
            &[],
        ]);
        assert_eq!(
            write_lists(&data, ';', &mut |_| {}),
            "\"\u{feff}first\";\"a\"\"\"\"b\";\"c;d\"\r\n\u{feff}second;plain\r\n\"\"\r\n"
        );
    }
}
