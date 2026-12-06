/// Validates that `commit` is a full hexadecimal commit hash (40 or 64 ASCII hex digits),
/// strictly rejecting `..`, `/`, `\`, leading `-`, whitespace, NUL, and short hashes.
pub(in crate::package) fn validate_commit(commit: &str) -> Result<(), String> {
    if matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(format!(
            "`{}` is not a valid commit hash",
            commit.escape_debug()
        ))
    }
}

/// The protocols a repository url may use (`GIT_ALLOW_PROTOCOL`, and the manifest reader):
/// `ext::` and `fd::` run programs, and other remote helpers are whatever the user has
/// installed. A plain path is the `file` protocol.
pub(in crate::package) const ALLOWED_SCHEMES: [&str; 3] = ["https", "ssh", "file"];

/// Why `url` names a transport that is not allowed, if it does.
pub(in crate::package) fn transport_problem(url: &str) -> Option<String> {
    let allowed = || ALLOWED_SCHEMES.map(|s| format!("`{s}`")).join(", ");
    if let Some((scheme, _)) = url.split_once("://") {
        let lower = scheme.to_ascii_lowercase();
        if lower == "git" {
            return Some(format!(
                "the transport `{scheme}` is not allowed in a git url: `git://` is unencrypted and unauthenticated; use `https://` or `ssh://` (allowed: {})",
                allowed()
            ));
        }
        if !ALLOWED_SCHEMES.contains(&lower.as_str()) {
            return Some(format!(
                "the transport `{scheme}` is not allowed in a git url (allowed: {})",
                allowed()
            ));
        }
        return None;
    }
    // `transport::address` hands the address to a remote helper program (`ext::` runs any
    // command, `fd::` reads a file descriptor of the tool).
    if let Some((helper, _)) = url.split_once("::")
        && !helper.is_empty()
        && helper
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    {
        return Some(format!(
            "the remote helper `{helper}::` is not allowed in a git url (allowed transports: {})",
            allowed()
        ));
    }
    None
}

/// The scheme written right before the `://` that ends `head`, lower-cased.
fn scheme_before(head: &str) -> String {
    scheme_before_raw(head).to_ascii_lowercase()
}

/// A plain user name, the only thing allowed before the `@` of an `ssh` url or an scp-like
/// `user@host:path`.
fn is_plain_user(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn is_text_break(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\'' | '"' | '`')
}

/// Rewrites what comes before the last `@` of every url in `text`: `shown` gets that text and
/// whether a plain user name may stay (`ssh` urls and the scp form), and returns what to write
/// in its place. A url runs to the next space or quote, so a password with a `/`, `?` or `#` in
/// it is inside the part that is rewritten.
fn rewrite_userinfo(text: &str, shown: &dyn Fn(&str, bool) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let skip = rest.find(|c: char| !is_text_break(c)).unwrap_or(rest.len());
        out.push_str(&rest[..skip]);
        rest = &rest[skip..];
        let end = rest.find(is_text_break).unwrap_or(rest.len());
        rewrite_token(&rest[..end], shown, &mut out);
        rest = &rest[end..];
    }
    out
}

fn rewrite_token(token: &str, shown: &dyn Fn(&str, bool) -> String, out: &mut String) {
    let Some(first) = token.find("://") else {
        // The scp form `user@host:path`, from the start of the word.
        if !token.starts_with('/')
            && let Some(at) = token.rfind('@')
            && token[at..].contains(':')
        {
            out.push_str(&shown(&token[..at], true));
            out.push_str(&token[at..]);
        } else {
            out.push_str(token);
        }
        return;
    };
    let mut rest = token;
    let mut scheme_at = first;
    loop {
        let (head, tail) = rest.split_at(scheme_at + 3);
        out.push_str(head);
        let scheme = scheme_before(&head[..scheme_at]);
        // The next url in the same word starts at its scheme.
        let seg_end = match tail.find("://") {
            Some(j) => scheme_start(&tail[..j]),
            None => tail.len(),
        };
        let seg = &tail[..seg_end];
        match seg.rfind('@') {
            Some(at) => {
                out.push_str(&shown(&seg[..at], scheme == "ssh"));
                out.push_str(&seg[at..]);
            }
            None => out.push_str(seg),
        }
        rest = &tail[seg_end..];
        match rest.find("://") {
            Some(i) => scheme_at = i,
            None => {
                out.push_str(rest);
                return;
            }
        }
    }
}

/// Where the scheme written at the end of `head` starts.
fn scheme_start(head: &str) -> usize {
    head.len() - scheme_before_raw(head).len()
}

fn scheme_before_raw(head: &str) -> &str {
    let n = head
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
        .map(char::len_utf8)
        .sum::<usize>();
    &head[head.len() - n..]
}

/// `text` with the credentials of every url in it hidden: everything between the scheme (or
/// the start of an scp-like `user@host:path`) and the last `@` is replaced by `***` unless it
/// is a plain user name in an `ssh` url or the scp form (`ssh://git@host`, `git@host:path`).
/// Every message that shows a url, or what `git` said about one, goes through this, so a
/// secret that reaches it some other way (an old `colibri.lock`, the output of `git`) is not
/// printed; a password written with a `/`, `?` or `#` in it is hidden too.
pub fn redact(text: &str) -> String {
    rewrite_userinfo(text, &|userinfo, may_stay| {
        if may_stay && is_plain_user(userinfo) {
            userinfo.to_string()
        } else {
            "***".to_string()
        }
    })
}

/// `text` with each character replaced by a mask character of the same length in UTF-8 and in
/// UTF-16 (`*`, or a stand-in of two, three or four bytes), so that the spans into the text, and
/// the columns an editor computes from them, stay right whatever the credential held.
pub(in crate::package) fn mask_str(text: &str) -> String {
    text.chars()
        .map(|c| match c.len_utf8() {
            1 => '*',
            2 => '\u{a4}',
            3 => '\u{2022}',
            _ => '\u{1f512}',
        })
        .collect()
}

/// Where an `@` is written in `line`, as the byte range of the last one: a plain `@`, or a TOML
/// escape for it (`\u0040`, `\U00000040`, `\x40`), which a parser may reject and a reader
/// would still see as the end of the user information.
pub(in crate::package) fn last_at_like(line: &str) -> Option<(usize, usize)> {
    let b = line.as_bytes();
    let mut last = None;
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'@' {
            last = Some((i, i + 1));
        } else if b[i] == b'\\' {
            // Compared in place: a copy of the rest of the line per backslash would make a
            // long line cost the square of its length.
            let at = |s: &[u8]| {
                b.get(i + 1..i + 1 + s.len())
                    .is_some_and(|x| x.eq_ignore_ascii_case(s))
            };
            let len = if at(b"u0040") {
                Some(6)
            } else if at(b"u00000040") {
                Some(10)
            } else if at(b"x40") {
                Some(4)
            } else {
                None
            };
            if let Some(len) = len {
                last = Some((i, i + len));
            }
        }
        i += 1;
    }
    last
}

/// The bytes of `line` that hold what stands before its last `@`: from the start of the first
/// url scheme (`xxx://`) before it, or from the opening quote of the value when there is no
/// scheme. Quotes, spaces and tabs in between are ignored, so no password can end it early.
fn credential_range(line: &str, bare_url: bool) -> Option<(usize, usize)> {
    let (at, _) = last_at_like(line)?;
    let start = match line[..at].find("://") {
        Some(i) => scheme_start(&line[..i]),
        None if bare_url => 0,
        None => {
            let from = line.find('=').map_or(0, |e| e + 1);
            line[from..]
                .find(['"', '\''])
                .map_or_else(|| from, |q| from + q)
        }
    };
    (start < at).then_some((start, at))
}

/// Whether `text` (not a url with a scheme) is shaped like `user:password@host` or
/// `user@host:path` whose user information is more than a plain user name: what the scp form
/// of a git url looks like, and what no other value of a manifest has.
fn scp_credential_like(text: &str) -> bool {
    if text.contains("://") || super::super::manifest::is_absolute_path(text) {
        return false;
    }
    let Some(at) = text.rfind('@') else {
        return false;
    };
    (text[..at].contains(':') || text[at..].contains(':')) && userinfo_problem(text).is_some()
}

/// Whether the string `value`, found in a manifest or a lock file, has a credential in it. A
/// `git` or `url` value (`url`) is judged as a url is (`userinfo_problem`); another value only
/// if it is shaped like one (`scheme://user:password@host`, or the scp form), so a path such
/// as `../@scope/lib` or a name with an `@` in it is no credential.
pub(in crate::package) fn credential_like(value: &str, url: bool) -> bool {
    if credential_like_as_is(value, url) {
        return true;
    }
    // An escape for an `@` that the string did not decode (a literal string keeps it as
    // text) is read as an `@` by whoever reads the value: it is judged as one too.
    value.contains('\\') && {
        let replaced = at_escapes_to_at(value);
        replaced != value && credential_like_as_is(&replaced, url)
    }
}

/// `value` with each escape for an `@` (`\u0040`, `\U00000040`, `\x40`) written as an `@`.
fn at_escapes_to_at(value: &str) -> String {
    // One pass: what is not an escape is copied, an escape is written as `@` (the same
    // case-insensitive comparison as `last_at_like`).
    let b = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let (mut i, mut copied) = (0, 0);
    while i < b.len() {
        if b[i] == b'\\' {
            let at = |s: &[u8]| {
                b.get(i + 1..i + 1 + s.len())
                    .is_some_and(|x| x.eq_ignore_ascii_case(s))
            };
            let len = if at(b"u0040") {
                6
            } else if at(b"u00000040") {
                10
            } else if at(b"x40") {
                4
            } else {
                0
            };
            if len > 0 {
                out.push_str(&value[copied..i]);
                out.push('@');
                i += len;
                copied = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&value[copied..]);
    out
}

fn credential_like_as_is(value: &str, url: bool) -> bool {
    if url || value.contains("://") {
        return userinfo_problem(value).is_some();
    }
    if !value.contains('@') {
        return false;
    }
    scp_credential_like(value)
}

/// `url` as it may be shown: when it has credentials in it (or anything else wrong before the
/// `@`), everything between the scheme and the last `@` becomes `***`, whatever characters
/// the password has. A url without a problem goes through [`redact`] as usual.
pub fn redact_url(url: &str) -> String {
    if userinfo_problem(url).is_none() {
        return redact(url);
    }
    match credential_range(url, true) {
        Some((start, end)) => {
            // Keep the scheme (`https://***@host`).
            let start = url[start..end].find("://").map_or(start, |i| start + i + 3);
            format!("{}***{}", &url[..start], &url[end..])
        }
        None => {
            if let Some((scheme, rest)) = url.split_once("://") {
                let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
                if let Some(at) = rest[..auth_end].to_ascii_lowercase().rfind("%40") {
                    return format!("{scheme}://***{}", &rest[at..]);
                }
            }
            redact(url)
        }
    }
}

/// The literals (values, keys and table names) of `tables` that have a credential in them,
/// as spans, at any depth. Under a `git` or `url` key every string is judged as a url.
pub(in crate::package) fn credential_spans(
    tables: &[super::super::toml::Table],
    out: &mut Vec<(usize, usize)>,
) {
    for t in tables {
        if t.path.iter().any(|segment| credential_like(segment, false)) {
            out.push((t.span.start as usize, t.span.end as usize));
        }
        entry_spans(&t.entries, false, out);
    }
}

fn entry_spans(entries: &[super::super::toml::Entry], url: bool, out: &mut Vec<(usize, usize)>) {
    for e in entries {
        let is_url = url || matches!(e.key.as_str(), "git" | "url");
        if credential_like(&e.key, false) {
            out.push((e.key_span.start as usize, e.key_span.end as usize));
        }
        value_spans(&e.value, is_url, out);
    }
}

fn value_spans(value: &super::super::toml::Value, url: bool, out: &mut Vec<(usize, usize)>) {
    use super::super::toml::ValueKind;
    match &value.kind {
        ValueKind::Str(s) if credential_like(s, url) => {
            out.push((value.span.start as usize, value.span.end as usize));
        }
        ValueKind::Array(items) => {
            for item in items {
                value_spans(item, url, out);
            }
        }
        ValueKind::Table(inner) => entry_spans(inner, url, out),
        _ => {}
    }
}

/// The errors for the credentials of the file `file` (called `name`), at most a few at once.
pub(in crate::package) fn credential_diagnostics(
    file: colibri_syntax::FileId,
    name: &str,
    ranges: &[(usize, usize)],
) -> Vec<colibri_syntax::Diagnostic> {
    const SHOWN: usize = 20;
    let mut out: Vec<colibri_syntax::Diagnostic> = ranges
        .iter()
        .take(SHOWN)
        .map(|&(s, e)| {
            colibri_syntax::Diagnostic::error(
                format!("`{name}` is refused: a url or address in it has something before an `@` that is read as a user name and password (hidden here)"),
                colibri_syntax::Span::new(file, s as u32, e as u32),
            )
            .with_hint(
                "a plain ssh user is fine (`git@host:path`, `ssh://git@host/path`); for a user name and password use a git credential helper or an ssh key",
            )
        })
        .collect();
    if ranges.len() > SHOWN
        && let Some(last) = out.last_mut()
    {
        last.message = format!(
            "{} (and {} more places in the file)",
            last.message,
            ranges.len() - SHOWN
        );
    }
    out
}

/// What is wrong with the user information of `url`, if anything, without repeating it. An
/// `http`, `https`, `git` or `file` url may have no `@` at all (what stands before it would be
/// written to `colibri.lock` and printed in messages; a git credential helper keeps it out of
/// both). An `ssh` url or the scp form `user@host:path` may have exactly one `@`, with a plain
/// user name (`[A-Za-z0-9._-]+`) before it.
pub(in crate::package) fn userinfo_problem(url: &str) -> Option<&'static str> {
    const NO_CREDENTIALS: &str =
        "credentials and `@` are not allowed in this url; use a git credential helper";
    const ONLY_USER: &str = "only a plain user name (letters, digits, `.`, `_`, `-`) and one `@` are allowed before the host; use a git credential helper or an ssh key for anything else";
    let ssh_form = |rest: &str| {
        let (user, _) = rest.split_once('@')?;
        let ok = is_plain_user(user) && rest.matches('@').count() == 1;
        (!ok).then_some(ONLY_USER)
    };
    if let Some((scheme, rest)) = url.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let decoded_auth = super::super::manifest::percent_decode(authority);
        if scheme.eq_ignore_ascii_case("ssh") {
            if decoded_auth.contains('@') {
                if let Some(problem) = ssh_form(&decoded_auth) {
                    return Some(problem);
                }
                if let Some((_, tail)) = rest.split_once(['/', '?', '#'])
                    && tail.contains('@')
                {
                    return Some(ONLY_USER);
                }
                return None;
            }
            if rest.contains('@') {
                return ssh_form(rest);
            }
            return None;
        }
        return (rest.contains('@') || decoded_auth.contains('@')).then_some(NO_CREDENTIALS);
    }
    if !url.contains('@') || super::super::manifest::is_absolute_path(url) {
        return None;
    }
    ssh_form(url)
}

/// `url` with the scheme written in lower case (`HTTPS://x` is `https://x`): git refuses an
/// upper-case transport.
pub(in crate::package) fn lower_scheme(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => format!("{}://{rest}", scheme.to_ascii_lowercase()),
        None => url.to_string(),
    }
}
