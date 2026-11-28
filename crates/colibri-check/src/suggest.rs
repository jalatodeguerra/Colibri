//! "Did you mean" suggestions for unknown names.

/// The edit distance between two strings, counting characters: insertions, deletions,
/// substitutions and swaps of two neighbours (so `Quti` is one edit from `Quit`).
pub fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut older: Vec<usize> = Vec::new();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, &ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            let mut best = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
            if i > 0 && j > 0 && ca == b[j - 1] && a[i - 1] == cb {
                best = best.min(older[j - 1] + 1);
            }
            cur.push(best);
        }
        older = std::mem::replace(&mut prev, cur);
    }
    prev[b.len()]
}

/// The candidate closest to `name`, if one is close enough to be a plausible typo.
pub fn closest<'a>(name: &str, candidates: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let limit = (name.chars().count() / 3).max(1);
    candidates
        .into_iter()
        .filter(|c| *c != name)
        .map(|c| (edit_distance(name, c), c))
        .filter(|&(d, _)| d <= limit)
        .min_by_key(|&(d, c)| (d, c))
        .map(|(_, c)| c)
}

/// A hint for a name that other languages have but Colibri does not: `null`, `True`, `elif`.
pub fn foreign_name_hint(name: &str) -> Option<String> {
    Some(match name {
        "null" | "nil" | "None" | "undefined" => {
            "there is no null: a value that may be missing has an optional type `T?`, and `none` is the empty case".to_string()
        }
        "True" | "False" => format!("booleans are written in lower case: `{}`", name.to_lowercase()),
        "self" => "`self` exists only inside a method whose first parameter is `self`".to_string(),
        "len" | "push" | "sort" | "reverse" | "contains" | "keys" | "values" | "trim" | "split" => {
            format!("`{name}` is a method, not a function: write it after the value, like `x.{name}()`")
        }
        "string" | "String" | "to_string" | "toString" => {
            "to make text of a value, interpolate it: `\"{x}\"`".to_string()
        }
        _ => return None,
    })
}

/// "a `str`" or "an `int`": the indefinite article for a type shown in a message.
pub fn a_type(shown: &str) -> String {
    let mut chars = shown.chars();
    let an = match chars.next() {
        Some('a' | 'e' | 'i' | 'o') => true,
        Some('u') => !chars.next().is_some_and(|c| c.is_ascii_digit()),
        _ => false,
    };
    format!("{} `{shown}`", if an { "an" } else { "a" })
}

/// A hint for a method that other languages have under another name: `length`, `unwrap`,
/// `to_string`. `shown` is the receiver's type as the message shows it.
pub fn foreign_method_hint(name: &str, shown: &str) -> Option<String> {
    let is_text = shown == "str";
    Some(match name {
        "length" | "size" | "count" if !shown.ends_with('?') => {
            "the number of items is `len()`".to_string()
        }
        "unwrap" | "unwrap_or" | "get_or_default" => {
            "there is no `unwrap`: use `x or default` for a fallback, `if let some(v) = x` to open it, or `x.expect(\"message\")` to stop the program when it is `none`".to_string()
        }
        "to_string" | "toString" | "str" => {
            "to make text of a value, interpolate it: `\"{x}\"`".to_string()
        }
        "to_uppercase" | "upper" | "toUpperCase" if is_text => "use `to_upper()`".to_string(),
        "to_lowercase" | "lower" | "toLowerCase" if is_text => "use `to_lower()`".to_string(),
        "strip" | "trim_whitespace" if is_text => "use `trim()`".to_string(),
        "substring" | "substr" | "slice" if is_text => {
            "slice a string by byte range: `s[a..b]`".to_string()
        }
        "includes" | "has" | "includes_key" => "use `contains(..)`".to_string(),
        "push_back" | "append" | "add" if shown.starts_with("List[") => {
            "use `push` to add to the end of a list".to_string()
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distances() {
        assert_eq!(edit_distance("", "abc"), 3);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        assert_eq!(edit_distance("same", "same"), 0);
        assert_eq!(edit_distance("Quti", "Quit"), 1);
        assert_eq!(edit_distance("ab", "ba"), 1);
    }

    #[test]
    fn suggests_only_near_misses() {
        let names = ["score", "scale", "hello"];
        assert_eq!(closest("scor", names), Some("score"));
        assert_eq!(closest("zzzzz", names), None);
        assert_eq!(closest("scare", names), Some("scale"));
    }

    #[test]
    fn articles_and_foreign_hints() {
        assert_eq!(a_type("int"), "an `int`");
        assert_eq!(a_type("str"), "a `str`");
        assert_eq!(a_type("u8"), "a `u8`");
        assert_eq!(a_type("i32"), "an `i32`");
        assert!(foreign_method_hint("length", "str").is_some_and(|h| h.contains("len()")));
        assert!(foreign_method_hint("to_uppercase", "int").is_none());
        assert!(foreign_name_hint("null").is_some_and(|h| h.contains("`T?`")));
        assert!(foreign_name_hint("count").is_none());
    }
}
