//! `url`: RFC 3986 URLs, percent-encoding and query strings.
//!
//! - `parse(text) -> Result[Url]` reads an absolute URL (it has a scheme). The parts of a `Url`
//!   are kept as written, still percent-encoded (`url.decode` reads them), except that the
//!   scheme and the host are lowercased. `host` has no brackets for an IPv6 address
//!   (`::1`); `format` puts them back. `host` is `some("")` for `file:///x` and `none` for
//!   `mailto:a@b`. The parser follows the grammar of RFC 3986 strictly: a space, a non-ASCII
//!   character or a `%` that is not followed by two hex digits is a `url.Error.Syntax`, and
//!   so is a `[` or `]` outside an IPv6 host. An IPv6 zone identifier (`[fe80::1%25eth0]`, RFC 6874)
//!   and an IPvFuture host (`[v1.x]`) are refused.
//! - `format(u) -> Result[str]` writes a `Url` back and checks the result by reading it again,
//!   field by field, so a `Url` built by hand with a part that would not survive (a path without
//!   a leading `/` beside a host, a space, a `?` or `#` in the path, a `:` in the user) is a
//!   `Syntax` error. It does not encode: `encode` the parts first.
//! - `join(base, reference) -> Result[str]` resolves a reference against an absolute base
//!   (RFC 3986 section 5, with the dot segments removed): `join("http://a/b/c/d", "../g")` is
//!   `http://a/b/g`.
//! - `encode(text)` writes the UTF-8 bytes of `text` as `%XX`, except letters, digits and
//!   `-._~`. `encode_path` also keeps `/` and the characters a path segment may hold
//!   (`!$&'()*+,;=:@`). `encode_form` is `encode` with a space as `+`. `decode(text)` reads `%XX`
//!   (a `+` stays a `+`), `decode_form` also reads `+` as a space, and `decode_bytes` does not
//!   need the result to be UTF-8. A bad escape or a result that is not text is
//!   `url.Error.Escape`.
//! - `parse_query(text) -> Result[List[(str, str)]]` splits `a=1&b=2` into pairs in order, with
//!   `+` and `%XX` decoded in both halves (`HTML` form rules): a pair with no `=` has the value
//!   `""`, and empty pairs (`a=1&&b=2`) are skipped. Pass the query without its `?`.
//!   `parse_query_map` gives a `Map` of the same, and the first value of a repeated key
//!   stays. `format_query(pairs)` and `format_query_map(map)` write them back with `encode_form`.

use colibri_runtime::{Bytes, Error, TypedError, Vm};

use crate::errors::error_kind;
use crate::plain;
use crate::values::{StrMap, value_struct};

error_kind!(
    "url",
    /// Why a url call failed (`url.Error.Syntax`).
    Kind {
        /// The text is not a URL, or a `Url` cannot be written as one.
        Syntax,
        /// A bad `%` escape, or escaped bytes that are not UTF-8 text.
        Escape,
        /// The base of a `join` is not an absolute URL.
        NotAbsolute,
    }
);

/// A URL taken apart. Every part is as written (percent-encoded); see the module's page.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Url {
    pub scheme: String,
    pub user: Option<String>,
    pub password: Option<String>,
    pub host: Option<String>,
    pub port: Option<i64>,
    pub path: String,
    pub query: Option<String>,
    pub fragment: Option<String>,
}

value_struct!(Url {
    scheme: String,
    user: Option<String>,
    password: Option<String>,
    host: Option<String>,
    port: Option<i64>,
    path: String,
    query: Option<String>,
    fragment: Option<String>,
});

/// A URL or a relative reference: the scheme may be missing.
#[derive(Clone, Debug, Default, PartialEq)]
struct Reference {
    scheme: Option<String>,
    /// `Some` when the text has `//`: the authority, which may be empty.
    authority: Option<Authority>,
    path: String,
    query: Option<String>,
    fragment: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Authority {
    user: Option<String>,
    password: Option<String>,
    host: String,
    port: Option<i64>,
}

fn syntax(text: &str, what: impl std::fmt::Display) -> TypedError {
    Kind::Syntax.error(format!("url: `{}`: {what}", shorten(text)))
}

/// At most 80 characters of a text, for a message.
fn shorten(text: &str) -> String {
    if text.chars().count() <= 80 {
        return text.to_string();
    }
    let head: String = text.chars().take(77).collect();
    format!("{head}...")
}

fn is_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

fn is_sub_delim(b: u8) -> bool {
    matches!(
        b,
        b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'='
    )
}

/// Checks that `text` holds only characters of the class `allowed` (besides well-formed
/// escapes). `what` names the part for the message.
fn check_chars(
    whole: &str,
    text: &str,
    what: &str,
    allowed: impl Fn(u8) -> bool,
) -> Result<(), TypedError> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            let ok = bytes
                .get(i + 1..i + 3)
                .is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit));
            if !ok {
                return Err(syntax(
                    whole,
                    format!("in the {what}, `%` must be followed by two hex digits"),
                ));
            }
            i += 3;
            continue;
        }
        if !allowed(b) {
            let shown = text[i..].chars().next().unwrap_or('?');
            let hint = if b >= 0x80 {
                " (non-ASCII text must be percent-encoded: see `url.encode`)"
            } else {
                ""
            };
            return Err(syntax(
                whole,
                format!("the {what} may not hold `{}`{hint}", shown.escape_debug()),
            ));
        }
        i += 1;
    }
    Ok(())
}

fn is_pchar(b: u8) -> bool {
    is_unreserved(b) || is_sub_delim(b) || b == b':' || b == b'@'
}

fn parse_scheme(text: &str) -> Option<(&str, &str)> {
    let colon = text.find(':')?;
    let scheme = &text[..colon];
    let mut chars = scheme.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic()
        || !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    Some((scheme, &text[colon + 1..]))
}

fn parse_authority(whole: &str, text: &str) -> Result<Authority, TypedError> {
    let (userinfo, hostport) = match text.rfind('@') {
        Some(at) => (Some(&text[..at]), &text[at + 1..]),
        None => (None, text),
    };
    let (mut user, mut password) = (None, None);
    if let Some(info) = userinfo {
        check_chars(whole, info, "user information", |b| {
            is_unreserved(b) || is_sub_delim(b) || b == b':'
        })?;
        match info.split_once(':') {
            Some((u, p)) => {
                user = Some(u.to_string());
                password = Some(p.to_string());
            }
            None => user = Some(info.to_string()),
        }
    }
    let (host, port_text) = if let Some(rest) = hostport.strip_prefix('[') {
        let Some(close) = rest.find(']') else {
            return Err(syntax(whole, "the `[` of the host is never closed"));
        };
        let inside = &rest[..close];
        let after = &rest[close + 1..];
        if inside.starts_with(['v', 'V']) {
            return Err(syntax(
                whole,
                "an IPvFuture host (`[v...]`) is not supported",
            ));
        }
        if inside.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(syntax(
                whole,
                format!("`[{inside}]` is not a valid IPv6 address"),
            ));
        }
        let port = match after {
            "" => None,
            _ => Some(after.strip_prefix(':').ok_or_else(|| {
                syntax(whole, "after the `]` of the host only a port may follow")
            })?),
        };
        (inside.to_ascii_lowercase(), port)
    } else {
        let (host, port) = match hostport.rfind(':') {
            Some(colon) => (&hostport[..colon], Some(&hostport[colon + 1..])),
            None => (hostport, None),
        };
        check_chars(whole, host, "host", |b| is_unreserved(b) || is_sub_delim(b))?;
        (host.to_ascii_lowercase(), port)
    };
    let port = match port_text {
        None | Some("") => None,
        Some(digits) => {
            if !digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err(syntax(
                    whole,
                    format!("the port `{digits}` is not a number"),
                ));
            }
            match digits.parse::<u32>() {
                Ok(n) if n <= 65535 => Some(i64::from(n)),
                _ => return Err(syntax(whole, format!("the port {digits} is above 65535"))),
            }
        }
    };
    Ok(Authority {
        user,
        password,
        host,
        port,
    })
}

/// Reads a URL or a relative reference.
fn parse_reference(text: &str) -> Result<Reference, TypedError> {
    let (rest, fragment) = match text.split_once('#') {
        Some((rest, fragment)) => (rest, Some(fragment.to_string())),
        None => (text, None),
    };
    let (rest, query) = match rest.split_once('?') {
        Some((rest, query)) => (rest, Some(query.to_string())),
        None => (rest, None),
    };
    if let Some(fragment) = &fragment {
        check_chars(text, fragment, "fragment", |b| {
            is_pchar(b) || b == b'/' || b == b'?'
        })?;
    }
    if let Some(query) = &query {
        check_chars(text, query, "query", |b| {
            is_pchar(b) || b == b'/' || b == b'?'
        })?;
    }
    let (scheme, rest) = match parse_scheme(rest) {
        Some((scheme, rest)) => (Some(scheme.to_ascii_lowercase()), rest),
        None => (None, rest),
    };
    let (authority, path) = match rest.strip_prefix("//") {
        Some(after) => {
            let end = after.find('/').unwrap_or(after.len());
            (
                Some(parse_authority(text, &after[..end])?),
                after[end..].to_string(),
            )
        }
        None => (None, rest.to_string()),
    };
    check_chars(text, &path, "path", |b| is_pchar(b) || b == b'/')?;
    // A relative path whose first segment has a `:` would read as a scheme (RFC 3986 4.2).
    if scheme.is_none() && authority.is_none() {
        let first = path.split('/').next().unwrap_or("");
        if first.contains(':') {
            return Err(syntax(
                text,
                "a relative reference cannot have a `:` in its first segment (write `./` before it)",
            ));
        }
    }
    Ok(Reference {
        scheme,
        authority,
        path,
        query,
        fragment,
    })
}

fn parse(text: &str) -> Result<Url, TypedError> {
    let r = parse_reference(text)?;
    let Some(scheme) = r.scheme else {
        return Err(syntax(
            text,
            "it has no scheme (an absolute URL starts with one, as in `https://`)",
        ));
    };
    let has_host = r.authority.is_some();
    let a = r.authority.unwrap_or_default();
    Ok(Url {
        scheme,
        user: a.user,
        password: a.password,
        host: has_host.then_some(a.host),
        port: a.port,
        path: r.path,
        query: r.query,
        fragment: r.fragment,
    })
}

fn write_authority(out: &mut String, a: &Authority) {
    if let Some(user) = &a.user {
        out.push_str(user);
        if let Some(password) = &a.password {
            out.push(':');
            out.push_str(password);
        }
        out.push('@');
    }
    if a.host.contains(':') {
        out.push('[');
        out.push_str(&a.host);
        out.push(']');
    } else {
        out.push_str(&a.host);
    }
    if let Some(port) = a.port {
        out.push(':');
        out.push_str(&port.to_string());
    }
}

fn write_reference(r: &Reference) -> String {
    let mut out = String::new();
    if let Some(scheme) = &r.scheme {
        out.push_str(scheme);
        out.push(':');
    }
    if let Some(a) = &r.authority {
        out.push_str("//");
        write_authority(&mut out, a);
    } else if r.path.starts_with("//") {
        // Without an authority a path may not start with `//`: `/.` keeps it a path.
        out.push_str("/.");
    }
    out.push_str(&r.path);
    if let Some(query) = &r.query {
        out.push('?');
        out.push_str(query);
    }
    if let Some(fragment) = &r.fragment {
        out.push('#');
        out.push_str(fragment);
    }
    out
}

fn format(u: &Url) -> Result<String, TypedError> {
    let authority = u.host.as_ref().map(|host| Authority {
        user: u.user.clone(),
        password: u.password.clone(),
        host: host.clone(),
        port: u.port,
    });
    if authority.is_none() && (u.user.is_some() || u.password.is_some() || u.port.is_some()) {
        return Err(Kind::Syntax.error("url: a URL with a user, a password or a port needs a host"));
    }
    if u.user.is_none() && u.password.is_some() {
        return Err(Kind::Syntax.error("url: a password needs a user"));
    }
    if let Some(port) = u.port
        && !(0..=65535).contains(&port)
    {
        return Err(Kind::Syntax.error(format!("url: the port {port} is not 0 to 65535")));
    }
    if authority.is_some() && !u.path.is_empty() && !u.path.starts_with('/') {
        return Err(Kind::Syntax.error(format!(
            "url: the path `{}` must start with `/` when there is a host",
            shorten(&u.path)
        )));
    }
    let text = write_reference(&Reference {
        scheme: Some(u.scheme.clone()),
        authority,
        path: u.path.clone(),
        query: u.query.clone(),
        fragment: u.fragment.clone(),
    });
    // What was written must read back as the same URL, field by field: a path with a `?` in
    // it would come back as a path and a query, a user with a `:` as a user and a password.
    let back = parse(&text)?;
    let want_path = if u.host.is_none() && u.path.starts_with("//") {
        format!("/.{}", u.path)
    } else {
        u.path.clone()
    };
    let fields: [(&str, bool); 8] = [
        ("scheme", back.scheme == u.scheme.to_ascii_lowercase()),
        ("user", back.user == u.user),
        ("password", back.password == u.password),
        (
            "host",
            back.host == u.host.as_ref().map(|h| h.to_ascii_lowercase()),
        ),
        ("port", back.port == u.port),
        ("path", back.path == want_path),
        ("query", back.query == u.query),
        ("fragment", back.fragment == u.fragment),
    ];
    if let Some((field, _)) = fields.iter().find(|(_, same)| !same) {
        return Err(Kind::Syntax.error(format!(
            "url: the {field} would not read back the same from `{}` (a `?`, `#`, `/` or `:` that belongs to a part has to be percent-encoded: see `url.encode`)",
            shorten(&text)
        )));
    }
    Ok(text)
}

/// RFC 3986 5.2.4.
fn remove_dot_segments(path: &str) -> String {
    fn pop(out: &mut String) {
        match out.rfind('/') {
            Some(i) => out.truncate(i),
            None => out.clear(),
        }
    }
    let mut input = path;
    let mut out = String::new();
    while !input.is_empty() {
        if let Some(rest) = input.strip_prefix("../") {
            input = rest;
        } else if let Some(rest) = input.strip_prefix("./") {
            input = rest;
        } else if input.starts_with("/./") {
            input = &input[2..];
        } else if input == "/." {
            input = "/";
        } else if input.starts_with("/../") {
            input = &input[3..];
            pop(&mut out);
        } else if input == "/.." {
            input = "/";
            pop(&mut out);
        } else if input == "." || input == ".." {
            input = "";
        } else {
            let start = usize::from(input.starts_with('/'));
            let end = input[start..].find('/').map_or(input.len(), |i| i + start);
            out.push_str(&input[..end]);
            input = &input[end..];
        }
    }
    out
}

/// RFC 3986 5.2.3.
fn merge(base: &Reference, path: &str) -> String {
    if base.authority.is_some() && base.path.is_empty() {
        return format!("/{path}");
    }
    match base.path.rfind('/') {
        Some(i) => format!("{}{path}", &base.path[..=i]),
        None => path.to_string(),
    }
}

/// RFC 3986 5.2.2, strict.
fn join(base: &str, reference: &str) -> Result<String, TypedError> {
    let b = parse_reference(base)?;
    if b.scheme.is_none() {
        return Err(Kind::NotAbsolute.error(format!(
            "url: the base `{}` is not an absolute URL (it has no scheme)",
            shorten(base)
        )));
    }
    let r = parse_reference(reference)?;
    let target = if r.scheme.is_some() {
        Reference {
            path: remove_dot_segments(&r.path),
            ..r
        }
    } else if r.authority.is_some() {
        Reference {
            scheme: b.scheme.clone(),
            path: remove_dot_segments(&r.path),
            ..r
        }
    } else if r.path.is_empty() {
        Reference {
            scheme: b.scheme.clone(),
            authority: b.authority.clone(),
            path: b.path.clone(),
            query: r.query.or(b.query.clone()),
            fragment: r.fragment,
        }
    } else {
        let path = if r.path.starts_with('/') {
            remove_dot_segments(&r.path)
        } else {
            remove_dot_segments(&merge(&b, &r.path))
        };
        Reference {
            scheme: b.scheme.clone(),
            authority: b.authority.clone(),
            path,
            query: r.query,
            fragment: r.fragment,
        }
    };
    Ok(write_reference(&target))
}

fn percent_encode(text: &str, keep: impl Fn(u8) -> bool, space_plus: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(text.len());
    for &b in text.as_bytes() {
        if keep(b) {
            out.push(b as char);
        } else if space_plus && b == b' ' {
            out.push('+');
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 15) as usize] as char);
        }
    }
    out
}

fn percent_decode(text: &str, plus_is_space: bool) -> Result<Vec<u8>, TypedError> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let digits = bytes.get(i + 1..i + 3).and_then(|h| {
                    let hi = (h[0] as char).to_digit(16)?;
                    let lo = (h[1] as char).to_digit(16)?;
                    Some((hi * 16 + lo) as u8)
                });
                let Some(byte) = digits else {
                    return Err(Kind::Escape.error(format!(
                        "url: the `%` at position {i} of `{}` is not followed by two hex digits",
                        shorten(text)
                    )));
                };
                out.push(byte);
                i += 3;
            }
            b'+' if plus_is_space => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    Ok(out)
}

fn decode_text(text: &str, plus_is_space: bool) -> Result<String, TypedError> {
    String::from_utf8(percent_decode(text, plus_is_space)?).map_err(|_| {
        Kind::Escape.error(format!(
            "url: `{}` does not decode to UTF-8 text (use `url.decode_bytes` for other data)",
            shorten(text)
        ))
    })
}

fn parse_query(text: &str) -> Result<Vec<(String, String)>, TypedError> {
    text.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            Ok((decode_text(key, true)?, decode_text(value, true)?))
        })
        .collect()
}

fn format_query<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    pairs
        .into_iter()
        .map(|(k, v)| {
            format!(
                "{}={}",
                percent_encode(k, is_unreserved, true),
                percent_encode(v, is_unreserved, true)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn parse_query_map(text: &str) -> Result<StrMap, TypedError> {
    let pairs = parse_query(text)?;
    let mut seen: std::collections::HashSet<&str> =
        std::collections::HashSet::with_capacity(pairs.len());
    let mut out: Vec<(String, String)> = Vec::with_capacity(pairs.len());
    for (k, v) in &pairs {
        if seen.insert(k.as_str()) {
            out.push((k.clone(), v.clone()));
        }
    }
    Ok(StrMap(out))
}

pub(crate) fn register(vm: &mut Vm) -> Result<(), Error> {
    Kind::declare(vm)?;
    let mut m = vm.std_module("url");
    m.register_value_methods_with::<Url>(|d| {
        d.method("format", [], |u: &Url| format(u));
        d.method("query_params", [], |u: &Url| match &u.query {
            Some(q) => parse_query(q),
            None => Ok(Vec::new()),
        });
        d.method("query_map", [], |u: &Url| match &u.query {
            Some(q) => parse_query_map(q),
            None => Ok(StrMap(Vec::new())),
        });
        d.method(
            "query_param",
            ["name"],
            |u: &Url, name: String| -> Option<String> {
                let q = u.query.as_deref()?;
                for pair in q.split('&').filter(|pair| !pair.is_empty()) {
                    let (raw_key, raw_val) = pair.split_once('=').unwrap_or((pair, ""));
                    if let Ok(key) = decode_text(raw_key, true)
                        && key == name
                    {
                        return decode_text(raw_val, true).ok();
                    }
                }
                None
            },
        );
        d.method_owned("with_path", ["path"], |u: Url, path: String| Url {
            path,
            ..u
        });
        d.method_owned("with_query", ["query"], |u: Url, query: Option<String>| {
            Url { query, ..u }
        });
        d.method_owned(
            "with_fragment",
            ["fragment"],
            |u: Url, fragment: Option<String>| Url { fragment, ..u },
        );
    })?;
    plain(m.register_fn_named("parse", ["text"], |text: String| parse(&text)))?;
    plain(m.register_fn_named("format", ["url"], |u: Url| format(&u)))?;
    plain(m.register_fn_named(
        "join",
        ["base", "reference"],
        |base: String, reference: String| join(&base, &reference),
    ))?;
    plain(m.register_fn_named("encode", ["text"], |text: String| {
        percent_encode(&text, is_unreserved, false)
    }))?;
    plain(
        m.register_fn_named("encode_path", ["text"], |text: String| {
            percent_encode(&text, |b| is_pchar(b) || b == b'/', false)
        }),
    )?;
    plain(
        m.register_fn_named("encode_form", ["text"], |text: String| {
            percent_encode(&text, is_unreserved, true)
        }),
    )?;
    plain(m.register_fn_named("decode", ["text"], |text: String| decode_text(&text, false)))?;
    plain(
        m.register_fn_named("decode_form", ["text"], |text: String| {
            decode_text(&text, true)
        }),
    )?;
    plain(
        m.register_fn_named("decode_bytes", ["text"], |text: String| {
            percent_decode(&text, false).map(Bytes)
        }),
    )?;
    plain(m.register_fn_named("parse_query", ["text"], |text: String| parse_query(&text)))?;
    plain(
        m.register_fn_named("parse_query_map", ["text"], |text: String| {
            parse_query_map(&text)
        }),
    )?;
    plain(
        m.register_fn_named("format_query", ["pairs"], |pairs: Vec<(String, String)>| {
            format_query(pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        }),
    )?;
    plain(
        m.register_fn_named("format_query_map", ["map"], |map: StrMap| {
            format_query(map.0.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        }),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(text: &str) -> Url {
        parse(text).unwrap_or_else(|e| panic!("{text}: {e:?}"))
    }

    fn bad(text: &str) -> String {
        match parse(text) {
            Ok(u) => panic!("{text} parsed as {u:?}"),
            Err(e) => format!("{e:?}"),
        }
    }

    #[test]
    fn the_rfc_example_is_taken_apart() {
        let u = ok("foo://user:pw@Example.COM:8042/over/there?name=ferret#nose");
        assert_eq!(u.scheme, "foo");
        assert_eq!(u.user.as_deref(), Some("user"));
        assert_eq!(u.password.as_deref(), Some("pw"));
        assert_eq!(u.host.as_deref(), Some("example.com"));
        assert_eq!(u.port, Some(8042));
        assert_eq!(u.path, "/over/there");
        assert_eq!(u.query.as_deref(), Some("name=ferret"));
        assert_eq!(u.fragment.as_deref(), Some("nose"));
    }

    #[test]
    fn hosts_ipv6_empty_and_missing() {
        let u = ok("http://[2001:DB8::1]:80/x");
        assert_eq!(u.host.as_deref(), Some("2001:db8::1"));
        assert_eq!(u.port, Some(80));
        assert_eq!(format(&u).unwrap(), "http://[2001:db8::1]:80/x");
        assert_eq!(ok("http://[::1]").host.as_deref(), Some("::1"));
        assert_eq!(ok("file:///etc/hosts").host.as_deref(), Some(""));
        assert_eq!(ok("mailto:a@b.c").host, None);
        assert_eq!(ok("mailto:a@b.c").path, "a@b.c");
        assert_eq!(ok("http://host").path, "");
        assert_eq!(ok("http://host:").port, None);
        assert_eq!(ok("http://h?q").query.as_deref(), Some("q"));
        assert_eq!(ok("http://h?").query.as_deref(), Some(""));
        assert_eq!(ok("http://h#").fragment.as_deref(), Some(""));
        assert_eq!(ok("http://h/a?b?c#d?e").fragment.as_deref(), Some("d?e"));
        assert_eq!(ok("http://h/a?b?c#d?e").query.as_deref(), Some("b?c"));
        assert!(bad("http://[v7.x]/").contains("IPvFuture"));
        assert!(bad("http://[fe80::1%25eth0]/").contains("IPv6"));
    }

    #[test]
    fn what_is_not_a_url() {
        assert!(bad("/just/a/path").contains("no scheme"));
        assert!(bad("").contains("no scheme"));
        assert!(bad("1http://x").contains("first segment"));
        assert!(bad("http://h/a#b#c").contains("fragment"));
        assert!(bad("http://h/a b").contains("may not hold"));
        assert!(bad("http://h/é").contains("percent-encoded"));
        assert!(bad("http://h/%zz").contains("two hex digits"));
        assert!(bad("http://h/%4").contains("two hex digits"));
        assert!(bad("http://h:99999/").contains("65535"));
        assert!(bad("http://h:8a/").contains("not a number"));
        assert!(bad("http://[::1/").contains("never closed"));
        assert!(bad("http://[zz]/").contains("IPv6"));
        assert!(bad("http://[::1]x/").contains("only a port"));
        assert!(bad("http://h/a[1]").contains("may not hold"));
        assert!(bad("http://a b/").contains("host"));
    }

    #[test]
    fn user_information_is_split_at_the_first_colon() {
        let u = ok("http://a:b:c@d/");
        assert_eq!(u.user.as_deref(), Some("a"));
        assert_eq!(u.password.as_deref(), Some("b:c"));
        assert_eq!(ok("http://a%40b@d/").user.as_deref(), Some("a%40b"));
        // An `@` that is not escaped is not user information.
        assert!(bad("http://a@b@d/").contains("user information"));
    }

    #[test]
    fn format_checks_what_it_writes() {
        let u = ok("http://u@h:1/p?q#f");
        assert_eq!(format(&u).unwrap(), "http://u@h:1/p?q#f");
        let mut v = u.clone();
        v.path = "p".into();
        assert!(format(&v).is_err());
        let mut v = u.clone();
        v.path = "/a b".into();
        assert!(format(&v).is_err());
        let mut v = u.clone();
        v.host = None;
        assert!(format(&v).is_err());
        let mut v = u.clone();
        v.port = Some(70000);
        assert!(format(&v).is_err());
        let mut v = u.clone();
        v.user = None;
        v.password = Some("x".into());
        assert!(format(&v).is_err());
        // A `?`, `#` or `:` that is part of a field would read back as something else.
        for (field, change) in [
            (
                "path",
                Url {
                    path: "/a?b".into(),
                    ..u.clone()
                },
            ),
            (
                "path",
                Url {
                    path: "/a#b".into(),
                    query: None,
                    fragment: None,
                    ..u.clone()
                },
            ),
            (
                "user",
                Url {
                    user: Some("a:b".into()),
                    ..u.clone()
                },
            ),
            (
                "query",
                Url {
                    query: Some("a#b".into()),
                    fragment: None,
                    ..u.clone()
                },
            ),
            (
                "host",
                Url {
                    host: Some("a/b".into()),
                    ..u.clone()
                },
            ),
        ] {
            let message = format!("{:?}", format(&change).unwrap_err());
            assert!(
                message.contains(&format!("the {field} would not read back")),
                "{message}"
            );
        }
        // A path that starts with `//` and no host would read as a host.
        let v = Url {
            host: None,
            user: None,
            password: None,
            port: None,
            path: "//x".into(),
            ..u
        };
        assert_eq!(format(&v).unwrap(), "http:/.//x?q#f");
    }

    #[test]
    fn rfc_3986_section_5_4_examples() {
        let base = "http://a/b/c/d;p?q";
        let cases = [
            ("g:h", "g:h"),
            ("g", "http://a/b/c/g"),
            ("./g", "http://a/b/c/g"),
            ("g/", "http://a/b/c/g/"),
            ("/g", "http://a/g"),
            ("//g", "http://g"),
            ("?y", "http://a/b/c/d;p?y"),
            ("g?y", "http://a/b/c/g?y"),
            ("#s", "http://a/b/c/d;p?q#s"),
            ("g#s", "http://a/b/c/g#s"),
            ("g?y#s", "http://a/b/c/g?y#s"),
            (";x", "http://a/b/c/;x"),
            ("g;x", "http://a/b/c/g;x"),
            ("g;x?y#s", "http://a/b/c/g;x?y#s"),
            ("", "http://a/b/c/d;p?q"),
            (".", "http://a/b/c/"),
            ("./", "http://a/b/c/"),
            ("..", "http://a/b/"),
            ("../", "http://a/b/"),
            ("../g", "http://a/b/g"),
            ("../..", "http://a/"),
            ("../../", "http://a/"),
            ("../../g", "http://a/g"),
            ("../../../g", "http://a/g"),
            ("../../../../g", "http://a/g"),
            ("/./g", "http://a/g"),
            ("/../g", "http://a/g"),
            ("g.", "http://a/b/c/g."),
            (".g", "http://a/b/c/.g"),
            ("g..", "http://a/b/c/g.."),
            ("..g", "http://a/b/c/..g"),
            ("./../g", "http://a/b/g"),
            ("./g/.", "http://a/b/c/g/"),
            ("g/./h", "http://a/b/c/g/h"),
            ("g/../h", "http://a/b/c/h"),
            ("g;x=1/./y", "http://a/b/c/g;x=1/y"),
            ("g;x=1/../y", "http://a/b/c/y"),
            ("g?y/./x", "http://a/b/c/g?y/./x"),
            ("g?y/../x", "http://a/b/c/g?y/../x"),
            ("g#s/./x", "http://a/b/c/g#s/./x"),
            ("g#s/../x", "http://a/b/c/g#s/../x"),
            ("http:g", "http:g"),
        ];
        for (reference, expected) in cases {
            assert_eq!(join(base, reference).unwrap(), expected, "{reference:?}");
        }
        assert_eq!(join("http://a", "g").unwrap(), "http://a/g");
        assert_eq!(join("http://a?x", "?y").unwrap(), "http://a?y");
        assert!(join("a/b", "c").is_err());
    }

    #[test]
    fn percent_encoding() {
        assert_eq!(
            percent_encode("a b/é~", is_unreserved, false),
            "a%20b%2F%C3%A9~"
        );
        assert_eq!(percent_encode("a b", is_unreserved, true), "a+b");
        assert_eq!(
            percent_encode("/a b:@!", |b| is_pchar(b) || b == b'/', false),
            "/a%20b:@!"
        );
        assert_eq!(decode_text("a%20b+c", false).unwrap(), "a b+c");
        assert_eq!(decode_text("a%20b+c", true).unwrap(), "a b c");
        assert_eq!(decode_text("%C3%A9", false).unwrap(), "é");
        assert!(decode_text("%C3", false).is_err());
        assert!(decode_text("%", false).is_err());
        assert!(decode_text("%g1", false).is_err());
        assert_eq!(percent_decode("%C3", false).unwrap(), [0xC3]);
    }

    #[test]
    fn queries() {
        let p = |t: &str| parse_query(t).unwrap();
        assert_eq!(
            p("a=1&b=2"),
            [("a".into(), "1".into()), ("b".into(), "2".into())]
        );
        assert_eq!(
            p("a=b+c&d=%26"),
            [("a".into(), "b c".into()), ("d".into(), "&".into())]
        );
        assert_eq!(
            p("flag&x="),
            [("flag".into(), "".into()), ("x".into(), "".into())]
        );
        assert_eq!(
            p("a=1&&b"),
            [("a".into(), "1".into()), ("b".into(), "".into())]
        );
        assert_eq!(p("a=b=c"), [("a".into(), "b=c".into())]);
        assert!(p("").is_empty());
        assert!(parse_query("a=%zz").is_err());
        assert_eq!(
            format_query([("a b", "c&d"), ("é", "")]),
            "a+b=c%26d&%C3%A9="
        );
    }

    #[test]
    fn parse_query_map_handles_many_keys_in_linear_time() {
        let n = 10_000;
        let query: String = (0..n)
            .map(|i| format!("k{i}={i}"))
            .chain(std::iter::once("k0=duplicate".to_string()))
            .collect::<Vec<_>>()
            .join("&");
        let started = std::time::Instant::now();
        let map = parse_query_map(&query).unwrap();
        assert_eq!(map.0.len(), n);
        // The first value of a repeated key stays.
        assert_eq!(map.0[0], ("k0".to_string(), "0".to_string()));
        assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
    }
}
