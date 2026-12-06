use colibri_syntax::{Diagnostic, Span};

use super::UrlKind;

/// The names a feature may not take: they mean something in a `@when` condition already.
/// Why `name` cannot be a feature name (a message and a hint), or `None` when it can: letters,
/// digits and `_`, not starting with a digit, no keyword, and none of the names `@when` gives a
/// meaning of its own. The rule for `[features]` keys, `--feature` and `VmBuilder::feature`.
pub fn feature_name_problem(name: &str) -> Option<(String, String)> {
    if name.is_empty() {
        return Some((
            "a feature name cannot be empty".to_string(),
            "use letters, digits and `_`, as in `--feature fast`".to_string(),
        ));
    }
    if RESERVED_FEATURES.contains(&name) {
        return Some((
            format!("`{name}` is not a valid feature name: it has a meaning of its own in `@when`"),
            "`os`, `arch` and `debug` are decided by the build, `default` is the list of features that are on by default, and `true` and `false` are conditions; choose another name".to_string(),
        ));
    }
    if !is_name(name) {
        let why = if colibri_syntax::TokenKind::keyword(name).is_some() {
            "it is a keyword"
        } else {
            "use letters, digits and `_`, and do not start with a digit"
        };
        return Some((
            format!("`{name}` is not a valid feature name"),
            why.to_string(),
        ));
    }
    None
}

pub const RESERVED_FEATURES: &[&str] = &["os", "arch", "debug", "default", "true", "false"];

/// A crate name as cargo takes it: letters, digits, `-` and `_`, starting with a letter.
pub(super) fn is_crate_name(s: &str) -> bool {
    s.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// What kind of url `url` is, or why it is not one the tool takes: a url with an allowed
/// scheme (`https`, `ssh`, `file`), an scp-like `user@host:path`, or an absolute path.
/// Anything else (`r4`, `sub/repo`, `.git`) would be read relative to the folder the tool
/// happens to run in.
pub fn classify_url(url: &str) -> Result<UrlKind, String> {
    classify(url).map_err(|(message, _)| message)
}

/// [`classify_url`] with the hint that fits the error, if one does.
fn classify(url: &str) -> Result<UrlKind, (String, Option<&'static str>)> {
    if let Some(problem) = super::super::git::transport_problem(url) {
        return Err((problem, None));
    }
    if let Some(problem) = option_like(url) {
        return Err((
            format!(
                "`{}` is not a git url: {problem}",
                super::super::git::redact_url(url)
            ),
            None,
        ));
    }
    if let Some((scheme, rest)) = url.split_once("://") {
        if rest.is_empty() {
            return Err((
                format!(
                    "`{}` is not a git url: it names no repository",
                    super::super::git::redact_url(url)
                ),
                None,
            ));
        }
        return Ok(if scheme.eq_ignore_ascii_case("file") {
            UrlKind::Local
        } else {
            UrlKind::Remote
        });
    }
    if is_absolute_path(url) {
        return Ok(UrlKind::Local);
    }
    if let Some((user_host, path)) = split_scp(url)
        && let Some((user, host)) = user_host.split_once('@')
        && !user.is_empty()
        && !host.is_empty()
        && !host.starts_with('-')
        && !user_host.contains('/')
        && !path.is_empty()
    {
        return Ok(UrlKind::Remote);
    }
    Err((
        format!(
            "`{}` is not a git url: write an `https://`, `ssh://` or `file://` url, `user@host:path`, or an absolute path",
            super::super::git::redact_url(url)
        ),
        Some(
            "a relative path would mean a different place from each folder the tool is started in; for a folder inside this repository use `path`",
        ),
    ))
}

/// Splits an scp-like `user@host:path` address without splitting inside a bracketed IPv6 host
/// such as `git@[::1]:me/repo.git`.
fn split_scp(url: &str) -> Option<(&str, &str)> {
    let at = url.find('@')?;
    let after_at = &url[at + 1..];
    if after_at.starts_with('[') {
        let close = after_at.find(']')?;
        let rest = &after_at[close + 1..];
        if !rest.starts_with(':') {
            return None;
        }
        let colon = at + 1 + close + 1;
        Some((&url[..colon], &url[colon + 1..]))
    } else {
        url.split_once(':')
    }
}

/// Whether an `ssh` url or an scp-like `user@host:path` has a part that `ssh` (or the remote
/// side) would read as an option: a user, host or path that starts with `-`
/// (`ssh://-oProxyCommand=x/r`, `u@h:-oProxyCommand=x`).
pub(super) fn option_like(url: &str) -> Option<&'static str> {
    const HOST: &str = "the host starts with `-`, which `ssh` would read as an option";
    const PATH: &str = "the path starts with `-`, which would be read as an option";
    const PORT: &str = "the port is not a number";
    // What `ssh` would read as the host: percent-escapes undone, a bracket pair (an address
    // in brackets) taken off.
    let dashed = |host: &str| {
        let host = percent_decode(host);
        host.trim_start_matches('[').starts_with('-')
    };
    if let Some((scheme, rest)) = url.split_once("://") {
        if !scheme.eq_ignore_ascii_case("ssh") {
            return None;
        }
        let authority = rest.split('/').next().unwrap_or("");
        let decoded_authority = percent_decode(authority);
        let host_port = decoded_authority.rsplit('@').next().unwrap_or("");
        if dashed(authority) || dashed(&decoded_authority) || dashed(host_port) {
            return Some(HOST);
        }
        // `host:port`, the port after the last `:` outside brackets.
        let after_bracket = host_port.rsplit(']').next().unwrap_or(host_port);
        if let Some((_, port)) = after_bracket.split_once(':')
            && !port.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(PORT);
        }
        if let Some((_, path)) = rest.split_once('/')
            && percent_decode(path).starts_with('-')
        {
            return Some(PATH);
        }
        return None;
    }
    if is_absolute_path(url) {
        return None;
    }
    let (user_host, path) = split_scp(url)?;
    let (_, host) = user_host.split_once('@')?;
    if dashed(user_host) || dashed(host) {
        return Some(HOST);
    }
    percent_decode(path).starts_with('-').then_some(PATH)
}

/// `text` with its `%XX` escapes undone (an escape that is not valid stays as written).
pub(in crate::package) fn percent_decode(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(in crate::package) fn is_absolute_path(url: &str) -> bool {
    let b = url.as_bytes();
    url.starts_with('/')
        || url.starts_with("\\\\")
        || (b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'/' | b'\\'))
        || std::path::Path::new(url).is_absolute()
}

/// What is wrong with a git url, if anything. It goes to `git` as an argument, so it must not
/// look like an option, and a relative path would mean a different place for each folder the
/// tool is started from.
pub(super) fn bad_url(url: &str, span: Span) -> Option<Diagnostic> {
    if url.trim().is_empty() {
        return Some(Diagnostic::error("`git` is empty", span));
    }
    if let Some(problem) = super::super::git::transport_problem(url) {
        return Some(
            Diagnostic::error(problem, span)
                .with_hint("use an `https://`, `ssh://` or `file://` url, or a path"),
        );
    }
    if url.starts_with('-') || url.chars().any(|c| c.is_control() || c == ' ') {
        return Some(Diagnostic::error(
            format!("`{}` is not a git url", super::super::git::redact_url(url)),
            span,
        ));
    }
    if url == "." || url == ".." || url.starts_with("./") || url.starts_with("../") {
        return Some(
            Diagnostic::error(
                format!(
                    "the git url `{}` is a relative path",
                    super::super::git::redact_url(url)
                ),
                span,
            )
                .with_hint("write an absolute path or a `file://` url; for a folder inside this repository use `path`"),
        );
    }
    classify(url).err().map(|(message, hint)| {
        let d = Diagnostic::error(message, span);
        match hint {
            Some(hint) => d.with_hint(hint),
            None => d,
        }
    })
}

/// What is wrong with the `dir` of a git dependency: it names a folder below the repository's
/// root, written with `/`, so it has no `..`, no root and no drive.
pub(super) fn bad_dir(dir: &str, span: Span) -> Option<Diagnostic> {
    let hint = "write a folder of the repository relative to its root, such as `packages/name`";
    let wrong = |message: String| Some(Diagnostic::error(message, span).with_hint(hint));
    if dir.contains('\\') {
        return wrong(format!(
            "`dir` is written with `/`, not `\\`: `{}`",
            dir.replace('\\', "/")
        ));
    }
    let b = dir.as_bytes();
    if dir.starts_with('/') || (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':') {
        return wrong(format!("`dir` is `{dir}`, an absolute path"));
    }
    let mut named = 0;
    for piece in dir.split('/') {
        match piece {
            ".." => {
                return wrong(format!(
                    "`dir` is `{dir}`: it goes up out of the repository with `..`"
                ));
            }
            "" | "." => {}
            _ => named += 1,
        }
    }
    if named == 0 {
        return wrong(
            "`dir` is empty: leave `dir` out for a package at the repository root".to_string(),
        );
    }
    if dir.chars().any(char::is_control) {
        return wrong("`dir` has a control character in it".to_string());
    }
    // Names that are not the same folder on every system: `a:b` is a stream on Windows, and it
    // drops a `.` or a space at the end of a name (`x.` is `x`).
    if dir.contains(':') {
        return wrong(format!("`dir` is `{dir}`: a folder name cannot have a `:`"));
    }
    if let Some(piece) = dir
        .split('/')
        .find(|p| !matches!(*p, "" | "." | "..") && p.ends_with(['.', ' ']))
    {
        return wrong(format!(
            "`dir` is `{dir}`: the folder name `{piece}` ends in a `.` or a space, which Windows drops"
        ));
    }
    None
}

/// `dir` of a valid `bad_dir` without `.` pieces, empty pieces and a trailing `/`.
pub(super) fn normalize_dir(dir: &str) -> String {
    dir.split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect::<Vec<_>>()
        .join("/")
}

pub(super) fn bad_spec(key: &str, value: &str, span: Span) -> Option<Diagnostic> {
    if value.is_empty() {
        return Some(Diagnostic::error(format!("`{key}` is empty"), span));
    }
    if key == "rev" {
        let hex = value.chars().all(|c| c.is_ascii_hexdigit());
        if !hex || !(7..=40).contains(&value.len()) {
            return Some(
                Diagnostic::error(format!("`{value}` is not a commit hash"), span).with_hint(
                    "`rev` is 7 to 40 hexadecimal digits; for a name use `tag` or `branch`",
                ),
            );
        }
    } else if !valid_ref_name(value) {
        return Some(
            Diagnostic::error(format!("`{value}` is not a valid {key} name"), span)
                .with_hint("it must be a name `git check-ref-format` accepts"),
        );
    }
    None
}

/// Whether `name` is a branch or tag name by the rules of `git check-ref-format` (and does not
/// start with `-`, which `git` would read as an option).
pub fn valid_ref_name(name: &str) -> bool {
    if name.is_empty()
        || name == "@"
        || name.starts_with('-')
        || name.starts_with('/')
        || name.ends_with('/')
        || name.ends_with('.')
        || name.contains("..")
        || name.contains("//")
        || name.contains("@{")
    {
        return false;
    }
    if name
        .chars()
        .any(|c| c.is_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\'))
    {
        return false;
    }
    name.split('/')
        .all(|part| !part.starts_with('.') && !part.ends_with(".lock"))
}

/// Whether `s` can be a package or dependency name: what an `import` can say (so not a
/// keyword either: `import fn` does not parse).
pub fn is_name(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_alphabetic() || c == '_')
        && chars.all(|c| c.is_alphanumeric() || c == '_')
        && colibri_syntax::TokenKind::keyword(s).is_none()
}
