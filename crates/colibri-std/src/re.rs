//! `regex`: regular expressions, on the `regex` crate (linear time: no backtracking blow-ups,
//! no look-around, no back-references).
//!
//! `regex.compile(pattern) -> Result[Regex]`; a `Regex` is a host object (a reference value:
//! copies of the variable share it) with `is_match`, `find`, `find_all`, `captures`, `replace`,
//! `replace_all` and `split`. The pattern syntax is the one documented by the Rust `regex`
//! crate. No capability is needed: nothing here reaches outside the program.
//!
//! Offsets are **byte offsets** into the UTF-8 text, the same unit as a string slice
//! (`s[m.start..m.end] == m.text`), never character counts.

use colibri_runtime::{
    Ctx, Cx, Error, HostType, IntoColibri, TypeBuilder, TypeDesc, TypeRegistry, Value, Vm,
};

use crate::errors::error_kind;
use crate::plain;

error_kind!(
    "regex",
    /// Why a pattern could not be compiled (`regex.Error.Syntax`).
    Kind {
        /// The pattern is not valid.
        Syntax,
        /// The compiled pattern would be over the size limit.
        TooBig,
    }
);

/// A match: `text` is `s[start..end]`.
struct Match {
    text: String,
    start: i64,
    end: i64,
}

impl Match {
    fn of(m: regex::Match<'_>) -> Match {
        Match {
            text: m.as_str().to_string(),
            start: m.start() as i64,
            end: m.end() as i64,
        }
    }
}

impl IntoColibri for Match {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        let int = <i64 as IntoColibri>::ty(reg);
        let text = <String as IntoColibri>::ty(reg);
        reg.define_struct(
            "Match",
            vec![("text", text), ("start", int.clone()), ("end", int)],
        )
    }

    fn into_colibri(self, cx: &mut Cx<'_>) -> Value {
        let fields = vec![
            self.text.into_colibri(cx),
            self.start.into_colibri(cx),
            self.end.into_colibri(cx),
        ];
        cx.new_struct("Match", fields)
    }
}

/// A compiled pattern (`regex.Regex` in scripts).
#[derive(Clone)]
struct Regex(std::sync::Arc<regex::Regex>);

/// The groups of one match (`regex.Captures`): group 0 is the whole match.
struct Captures {
    groups: Vec<Option<Match>>,
    names: Vec<Option<String>>,
}

impl Captures {
    fn named(&self, name: &str) -> Option<&Match> {
        let i = self.names.iter().position(|n| n.as_deref() == Some(name))?;
        self.groups[i].as_ref()
    }
}

impl HostType for Captures {
    const NAME: &'static str = "Captures";

    fn describe(d: &mut TypeBuilder<'_, Self>) {
        // The number of groups, group 0 (the whole match) included.
        d.method("len", [], |this: &Captures| this.groups.len() as i64);
        // The text of group `index`; `none` when the index is out of range or the group did
        // not take part in the match.
        d.method("get", ["index"], |this: &Captures, index: i64| {
            usize::try_from(index)
                .ok()
                .and_then(|i| this.groups.get(i))
                .and_then(|g| g.as_ref())
                .map(|m| m.text.clone())
        });
        d.method("named", ["name"], |this: &Captures, name: String| {
            this.named(&name).map(|m| m.text.clone())
        });
        // Like `get`/`named`, with the offsets of the group.
        d.method("span", ["index"], |this: &Captures, index: i64| {
            usize::try_from(index)
                .ok()
                .and_then(|i| this.groups.get(i))
                .and_then(|g| g.as_ref())
                .map(|m| Match {
                    text: m.text.clone(),
                    start: m.start,
                    end: m.end,
                })
        });
        d.method("named_span", ["name"], |this: &Captures, name: String| {
            this.named(&name).map(|m| Match {
                text: m.text.clone(),
                start: m.start,
                end: m.end,
            })
        });
    }
}

fn expanded_len(cap: &regex::Captures<'_>, replacement: &str) -> usize {
    let bytes = replacement.as_bytes();
    let mut len = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(rel) = bytes[i..].iter().position(|&b| b == b'$') else {
            len = len.saturating_add(bytes.len() - i);
            break;
        };
        len = len.saturating_add(rel);
        i += rel;
        if bytes.get(i + 1) == Some(&b'$') {
            len = len.saturating_add(1);
            i += 2;
            continue;
        }
        if bytes.get(i + 1) == Some(&b'{') {
            let start = i + 2;
            if let Some(close_rel) = bytes[start..].iter().position(|&b| b == b'}')
                && let Ok(name) = std::str::from_utf8(&bytes[start..start + close_rel])
            {
                let m = match name.parse::<usize>() {
                    Ok(idx) => cap.get(idx),
                    Err(_) => cap.name(name),
                };
                if let Some(m) = m {
                    len = len.saturating_add(m.len());
                }
                i = start + close_rel + 1;
                continue;
            }
            len = len.saturating_add(1);
            i += 1;
            continue;
        }
        let mut end = i + 1;
        while bytes
            .get(end)
            .is_some_and(|b| matches!(b, b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'_'))
        {
            end += 1;
        }
        if end == i + 1 {
            len = len.saturating_add(1);
            i += 1;
            continue;
        }
        let name = std::str::from_utf8(&bytes[i + 1..end]).unwrap_or_default();
        let m = match name.parse::<usize>() {
            Ok(idx) => cap.get(idx),
            Err(_) => cap.name(name),
        };
        if let Some(m) = m {
            len = len.saturating_add(m.len());
        }
        i = end;
    }
    len
}

fn replace_bounded(
    cx: &mut Ctx,
    re: &regex::Regex,
    s: String,
    replacement: &str,
    limit: usize,
) -> String {
    use regex::Replacer;
    let mut rep = replacement;
    if let Some(literal) = rep.no_expansion() {
        let mut it = re.find_iter(&s).enumerate().peekable();
        if it.peek().is_none() {
            return s;
        }
        cx.reserve_memory(s.len());
        let mut new = String::with_capacity(s.len());
        let mut last_match = 0;
        let mut next_check = s.len().saturating_add(64 * 1024);
        for (i, m) in it {
            let gap = m.start() - last_match;
            let needed = gap.saturating_add(literal.len());
            if new.len().saturating_add(needed) >= next_check {
                cx.reserve_memory(new.len().saturating_add(needed));
                next_check = new.len().saturating_add(needed).saturating_add(64 * 1024);
            }
            new.push_str(&s[last_match..m.start()]);
            new.push_str(&literal);
            last_match = m.end();
            if limit > 0 && i >= limit - 1 {
                break;
            }
        }
        new.push_str(&s[last_match..]);
        cx.reserve_memory(new.len());
        return new;
    }

    let mut it = re.captures_iter(&s).enumerate().peekable();
    if it.peek().is_none() {
        return s;
    }
    cx.reserve_memory(s.len());
    let mut new = String::with_capacity(s.len());
    let mut last_match = 0;
    let mut next_check = s.len().saturating_add(64 * 1024);
    for (i, cap) in it {
        let m = cap.get(0).expect("capture 0 always exists");
        let gap = m.start() - last_match;
        let needed = gap.saturating_add(expanded_len(&cap, replacement));
        if new.len().saturating_add(needed) >= next_check {
            cx.reserve_memory(new.len().saturating_add(needed));
            next_check = new.len().saturating_add(needed).saturating_add(64 * 1024);
        }
        new.push_str(&s[last_match..m.start()]);
        cap.expand(replacement, &mut new);
        last_match = m.end();
        if limit > 0 && i >= limit - 1 {
            break;
        }
    }
    new.push_str(&s[last_match..]);
    cx.reserve_memory(new.len());
    new
}

impl HostType for Regex {
    const NAME: &'static str = "Regex";

    fn describe(d: &mut TypeBuilder<'_, Self>) {
        d.shared();
        d.method("is_match", ["s"], |this: &Regex, s: String| {
            this.0.is_match(&s)
        });
        d.method("find", ["s"], |this: &Regex, s: String| {
            this.0.find(&s).map(Match::of)
        });
        d.method(
            "find_all",
            ["s"],
            |cx: &mut Ctx, this: &Regex, s: String| {
                let mut out = Vec::new();
                for m in this.0.find_iter(&s) {
                    let item = Match::of(m);
                    if (out.len() + 1) & 1023 == 0 {
                        cx.reserve_memory((64 * 1024usize).saturating_add(item.text.len()));
                    } else if item.text.len() > 1024 {
                        cx.reserve_memory(item.text.len());
                    }
                    out.push(item);
                }
                cx.reserve_memory(out.len().saturating_mul(64));
                out
            },
        );
        d.method("captures", ["s"], |this: &Regex, s: String| {
            let caps = this.0.captures(&s)?;
            Some(Captures {
                groups: caps.iter().map(|g| g.map(Match::of)).collect(),
                names: this
                    .0
                    .capture_names()
                    .map(|n| n.map(str::to_string))
                    .collect(),
            })
        });
        // `$1`, `${1}`, `$name` and `${name}` in `replacement` are the groups; `$$` is a dollar
        // sign. (`$1a` reads as the group named `1a`: write `${1}a`.)
        d.method(
            "replace",
            ["s", "replacement"],
            |cx: &mut Ctx, this: &Regex, s: String, replacement: String| {
                replace_bounded(cx, &this.0, s, &replacement, 1)
            },
        );
        d.method(
            "replace_all",
            ["s", "replacement"],
            |cx: &mut Ctx, this: &Regex, s: String, replacement: String| {
                replace_bounded(cx, &this.0, s, &replacement, 0)
            },
        );
        d.method("split", ["s"], |cx: &mut Ctx, this: &Regex, s: String| {
            let mut out = Vec::new();
            for part in this.0.split(&s) {
                if (out.len() + 1) & 1023 == 0 {
                    cx.reserve_memory((64 * 1024usize).saturating_add(part.len()));
                } else if part.len() > 1024 {
                    cx.reserve_memory(part.len());
                }
                out.push(part.to_string());
            }
            cx.reserve_memory(out.len().saturating_mul(56).saturating_add(s.len()));
            out
        });
        d.method("pattern", [], |this: &Regex| this.0.as_str().to_string());
    }
}

/// What a character of a pattern is counted as holding while the pattern is compiled: the
/// syntax tree of an alternation, a repetition or a class is 20 to 60 bytes a character (the
/// biggest single allocation of `x|x|...`, `a*a*...` and `[a][a]...`).
const CHAR_BYTES: usize = 64;

/// What a `(` in a pattern is counted as holding while the pattern is compiled, besides.
const GROUP_BYTES: usize = 320;

pub(crate) fn register(vm: &mut Vm) -> Result<(), Error> {
    Kind::declare(vm)?;
    let mut m = vm.std_module("regex");
    m.register_type::<Captures>()?;
    m.register_type::<Regex>()?;
    plain(
        m.register_fn_named("compile", ["pattern"], |cx: &mut Ctx, pattern: String| {
            // The syntax tree is built whole before the nesting is checked, and a group costs
            // about 300 bytes of it (measured on a pattern of nothing but groups).
            let groups = pattern.bytes().filter(|&b| b == b'(').count();
            cx.reserve_memory(
                pattern
                    .len()
                    .saturating_mul(CHAR_BYTES)
                    .saturating_add(groups.saturating_mul(GROUP_BYTES)),
            );
            let compiled = regex::RegexBuilder::new(&pattern)
                .size_limit(10 << 20)
                .build()
                .map(|r| Regex(std::sync::Arc::new(r)))
                .map_err(|e| {
                    let kind = match e {
                        regex::Error::CompiledTooBig(_) => Kind::TooBig,
                        _ => Kind::Syntax,
                    };
                    kind.error(e.to_string())
                });
            cx.reserve_memory(0);
            compiled
        }),
    )?;
    plain(m.register_fn_named("escape", ["text"], |text: String| regex::escape(&text)))?;
    Ok(())
}
