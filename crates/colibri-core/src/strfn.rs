//! The methods of `str` beyond `len` and `is_empty`, and string slicing (DESIGN §5.1).
//!
//! A `str` is UTF-8 and positions are byte offsets, so `s[0..4]` is a byte range: it panics
//! when an end is out of range or falls inside a multi-byte character.

use std::rc::Rc;

use colibri_check::hir::Builtin;
use colibri_syntax::Span;

use crate::ctl::Eval;
use crate::engine::Engine;
use crate::heap::ClassObj;
use crate::iter::IterObj;
use crate::prelude::*;
use crate::value::Value;

pub(crate) use crate::builders::builder_text;

/// What one piece of a split text costs at most: its `Value` and the `Rc<str>` allocation with
/// its counts and the allocator's prefix.
pub const PIECE_BYTES: usize = 24 + 32;

/// The most integers `range.to_list()` builds.
pub(crate) const MAX_RANGE_LIST: u64 = 1 << 27;

#[doc(hidden)]
pub trait StrOps: Engine {
    /// A `StrBuilder` method; `args[0]` is the builder.
    fn str_builder_op(
        &mut self,
        fiber: &mut Self::Fiber,
        op: Builtin,
        args: &[Value],
        span: Span,
    ) -> Eval {
        let Some(Value::Obj(obj)) = args.first() else {
            return Err(self.internal(fiber, span, "a string builder method on a non-builder"));
        };
        let Some(Value::List(chunks)) = obj.field(0) else {
            return Err(self.internal(fiber, span, "a malformed string builder"));
        };
        let total = |obj: &ClassObj| match obj.field(1) {
            Some(Value::Int(n)) => n,
            _ => 0,
        };
        // A builder in a `Shared`'s copy is frozen: it can be read, not added to or cleared.
        if obj.is_frozen()
            && matches!(
                op,
                Builtin::StrBuilderPush | Builtin::StrBuilderPushChar | Builtin::StrBuilderClear
            )
        {
            return Err(self.panic(fiber, span, crate::heap::FROZEN_MESSAGE));
        }
        let text = match (op, args.get(1)) {
            (Builtin::StrBuilderPush, Some(Value::Str(s))) => Some(Rc::clone(s)),
            (Builtin::StrBuilderPushChar, Some(Value::Char(c))) => {
                Some(Rc::from(c.encode_utf8(&mut [0; 4]) as &str))
            }
            _ => None,
        };
        if let Some(piece) = text {
            if !piece.is_empty() {
                let n = total(obj) + piece.len() as i64;
                if chunks.push(Value::Str(piece)).is_err() {
                    return Err(self.internal(fiber, span, "a string builder was held"));
                }
                let _ = obj.set_field(1, Value::Int(n));
            }
            return Ok(Value::Unit);
        }
        Ok(match op {
            Builtin::StrBuilderLen => Value::Int(total(obj)),
            Builtin::StrBuilderIsEmpty => Value::Bool(total(obj) == 0),
            Builtin::StrBuilderClear => {
                let old = chunks.replace_all(Vec::new());
                self.release_all(old);
                let _ = obj.set_field(1, Value::Int(0));
                Value::Unit
            }
            Builtin::StrBuilderToStr => {
                if chunks.len() == 1
                    && let Some(only @ Value::Str(_)) = chunks.at(0)
                {
                    return Ok(only);
                }
                self.mem_reserve(fiber, span, usize::try_from(total(obj)).unwrap_or(0))?;
                // Join once and keep the joined text as the only chunk, so asking again (or
                // appending a little more) does not walk the pieces a second time.
                let joined: Rc<str> = Rc::from(builder_text(obj));
                if !joined.is_empty() && !obj.is_frozen() {
                    let old = chunks.replace_all(vec![Value::Str(Rc::clone(&joined))]);
                    self.release_all(old);
                }
                Value::Str(joined)
            }
            _ => return Err(self.internal(fiber, span, "ill-typed built-in call")),
        })
    }

    /// A `str` method; `args[0]` is the receiver.
    fn str_op(&mut self, fiber: &mut Self::Fiber, op: Builtin, args: &[Value], span: Span) -> Eval {
        let Some(Value::Str(s)) = args.first() else {
            return Err(self.internal(fiber, span, "a string method on a non-string"));
        };
        let text: &str = s;
        let other: Option<&str> = match args.get(1) {
            Some(Value::Str(o)) => Some(o),
            _ => None,
        };
        let need = |this: &Self, fiber: &mut Self::Fiber| match other {
            Some(o) => Ok(o),
            None => Err(this.internal(fiber, span, "ill-typed string method")),
        };
        Ok(match op {
            Builtin::StrChars => Value::Iter(IterObj::chars(Rc::clone(s))),
            Builtin::StrBytes => Value::Iter(IterObj::bytes(Rc::clone(s))),
            Builtin::StrContains => Value::Bool(text.contains(need(self, fiber)?)),
            Builtin::StrStartsWith => Value::Bool(text.starts_with(need(self, fiber)?)),
            Builtin::StrEndsWith => Value::Bool(text.ends_with(need(self, fiber)?)),
            Builtin::StrFind => self
                .core()
                .option(text.find(need(self, fiber)?).map(|i| Value::Int(i as i64))),
            Builtin::StrRFind => self
                .core()
                .option(text.rfind(need(self, fiber)?).map(|i| Value::Int(i as i64))),
            Builtin::StrFindFrom => {
                let (Some(Value::Int(start)), sub) = (args.get(2), need(self, fiber)?) else {
                    return Err(self.internal(fiber, span, "ill-typed `find_from`"));
                };
                // A `start` that is no position of the string finds nothing, as `get` does.
                let found = usize::try_from(*start)
                    .ok()
                    .filter(|&i| text.is_char_boundary(i))
                    .and_then(|i| text[i..].find(sub).map(|at| Value::Int((i + at) as i64)));
                self.core().option(found)
            }
            Builtin::StrIsCharBoundary => {
                let Some(Value::Int(i)) = args.get(1) else {
                    return Err(self.internal(fiber, span, "ill-typed `is_char_boundary`"));
                };
                Value::Bool(usize::try_from(*i).is_ok_and(|i| text.is_char_boundary(i)))
            }
            Builtin::StrGet => {
                let Some(Value::Range(r)) = args.get(1) else {
                    return Err(self.internal(fiber, span, "ill-typed `get`"));
                };
                let end = if r.inclusive {
                    r.end.saturating_add(1)
                } else {
                    r.end
                };
                let bounds = usize::try_from(r.start)
                    .ok()
                    .zip(usize::try_from(end).ok())
                    .filter(|&(lo, hi)| {
                        lo <= hi
                            && hi <= text.len()
                            && text.is_char_boundary(lo)
                            && text.is_char_boundary(hi)
                    });
                match bounds {
                    Some((lo, hi)) => {
                        let n = crate::builtin::bytes_steps(hi - lo);
                        self.charge_bulk(fiber, span, n, Builtin::StrGet, hi - lo)?;
                        self.core().option(Some(Value::str(&text[lo..hi])))
                    }
                    None => self.core().option(None),
                }
            }
            Builtin::StrIsAscii => Value::Bool(text.is_ascii()),
            Builtin::StrDisplayWidth => {
                Value::Int(i64::try_from(crate::termtext::display_width(text)).unwrap_or(i64::MAX))
            }
            Builtin::StrStripAnsi => match crate::termtext::strip_ansi(text) {
                std::borrow::Cow::Borrowed(_) => Value::Str(Rc::clone(s)),
                std::borrow::Cow::Owned(stripped) => {
                    self.mem_reserve(fiber, span, stripped.len().saturating_mul(2))?;
                    Value::str(&stripped)
                }
            },
            Builtin::StrGraphemes => {
                // Every cluster is a `Value` and an `Rc<str>` with its prefix, as for `split`;
                // there are at most as many as characters, and a cluster has a byte at least.
                if self.core().memory_limit().is_some() {
                    self.mem_reserve(
                        fiber,
                        span,
                        text.len()
                            .saturating_mul(PIECE_BYTES)
                            .saturating_add(text.len()),
                    )?;
                }
                Value::list(crate::termtext::graphemes(text).map(Value::str).collect())
            }
            Builtin::StrTruncateWidth => {
                let (Some(Value::Int(width)), Some(Value::Str(ellipsis))) =
                    (args.get(1), args.get(2))
                else {
                    return Err(self.internal(fiber, span, "ill-typed `truncate_width`"));
                };
                let Ok(width) = usize::try_from(*width) else {
                    return Err(self.panic(
                        fiber,
                        span,
                        format!(
                            "`truncate_width` needs a width that is not negative, found {width}"
                        ),
                    ));
                };
                // The text made, and the `Rc<str>` made from it.
                self.mem_reserve(
                    fiber,
                    span,
                    text.len().saturating_add(ellipsis.len()).saturating_mul(2),
                )?;
                Value::str(&crate::termtext::truncate_width(text, width, ellipsis))
            }
            Builtin::StrCharCount => Value::Int(text.chars().count() as i64),
            Builtin::StrSplitOnce | Builtin::StrRSplitOnce => {
                let sep = need(self, fiber)?;
                if sep.is_empty() {
                    return Err(self.panic(
                        fiber,
                        span,
                        "`split_once` needs a separator that is not empty",
                    ));
                }
                let found = if op == Builtin::StrSplitOnce {
                    text.split_once(sep)
                } else {
                    text.rsplit_once(sep)
                };
                self.core()
                    .option(found.map(|(a, b)| Value::tuple(vec![Value::str(a), Value::str(b)])))
            }
            Builtin::StrPadLeft | Builtin::StrPadRight => {
                let Some(Value::Int(width)) = args.get(1) else {
                    return Err(self.internal(fiber, span, "ill-typed `pad_left`"));
                };
                let fill = match args.get(2) {
                    Some(Value::Char(c)) => *c,
                    _ => ' ',
                };
                let Ok(width) = usize::try_from(*width) else {
                    return Err(self.panic(
                        fiber,
                        span,
                        format!("the width {width} is not allowed"),
                    ));
                };
                let len = text.chars().count();
                if width > (1 << 30) {
                    return Err(self.panic(fiber, span, "the width is more than a gigabyte"));
                }
                let fill_len = width.saturating_sub(len).saturating_mul(fill.len_utf8());
                let steps = crate::builtin::bytes_steps(fill_len);
                self.charge_bulk(fiber, span, steps, op, fill_len)?;
                // The padding, and the text made of it.
                self.mem_reserve(
                    fiber,
                    span,
                    fill_len.saturating_mul(2).saturating_add(text.len()),
                )?;
                let pad: String = std::iter::repeat_n(fill, width.saturating_sub(len)).collect();
                Value::str(&if op == Builtin::StrPadLeft {
                    format!("{pad}{text}")
                } else {
                    format!("{text}{pad}")
                })
            }
            Builtin::StrSplit => {
                let sep = need(self, fiber)?;
                if sep.is_empty() {
                    return Err(self.panic(
                        fiber,
                        span,
                        "`split` needs a separator that is not empty",
                    ));
                }
                // Every piece is a `Value` and an `Rc<str>` with its prefix, even an empty one: a
                // separator byte can make about 56 bytes. Count the pieces first, when there is a
                // limit to ask.
                if self.core().memory_limit().is_some() {
                    let pieces = text.matches(sep).count() + 1;
                    self.mem_reserve(
                        fiber,
                        span,
                        pieces
                            .saturating_mul(PIECE_BYTES)
                            .saturating_add(text.len()),
                    )?;
                }
                // A one-byte ASCII separator splits on a `char`, which searches by byte
                // instead of running the general substring searcher.
                let mut one = sep.chars();
                match (one.next(), one.next()) {
                    (Some(c), None) if c.is_ascii() => {
                        Value::list(text.split(c).map(Value::str).collect())
                    }
                    _ => Value::list(text.split(sep).map(Value::str).collect()),
                }
            }
            Builtin::StrTrim => Value::str(text.trim()),
            Builtin::StrTrimStart => Value::str(text.trim_start()),
            Builtin::StrTrimEnd => Value::str(text.trim_end()),
            Builtin::StrTrimMatches => Value::str(trim_matches(text, need(self, fiber)?)),
            Builtin::StrTrimStartMatches => {
                Value::str(trim_start_matches(text, need(self, fiber)?))
            }
            Builtin::StrTrimEndMatches => Value::str(trim_end_matches(text, need(self, fiber)?)),
            Builtin::StrStripPrefix => self
                .core()
                .option(text.strip_prefix(need(self, fiber)?).map(Value::str)),
            Builtin::StrStripSuffix => self
                .core()
                .option(text.strip_suffix(need(self, fiber)?).map(Value::str)),
            Builtin::StrLines => {
                // Every line is a `Value` and an `Rc<str>` with its prefix, as for `split`.
                if self.core().memory_limit().is_some() {
                    let lines = text.bytes().filter(|b| *b == b'\n').count() + 1;
                    self.mem_reserve(
                        fiber,
                        span,
                        lines.saturating_mul(PIECE_BYTES).saturating_add(text.len()),
                    )?;
                }
                Value::list(text.lines().map(Value::str).collect())
            }
            Builtin::StrRepeat => {
                let Some(Value::Int(times)) = args.get(1) else {
                    return Err(self.internal(fiber, span, "ill-typed `repeat`"));
                };
                let Ok(times) = usize::try_from(*times) else {
                    return Err(self.panic(
                        fiber,
                        span,
                        format!("`repeat` needs a count that is not negative, found {times}"),
                    ));
                };
                let len = text.len().saturating_mul(times);
                if len > (1 << 30) {
                    return Err(self.panic(
                        fiber,
                        span,
                        "`repeat`: the result would be more than a gigabyte",
                    ));
                }
                // The result is what is charged, so `\"\".repeat(1000000)` stays cheap.
                let steps = crate::builtin::bytes_steps(len);
                self.charge_bulk(fiber, span, steps, op, len)?;
                // The text made, and the `Rc<str>` made from it.
                self.mem_reserve(fiber, span, len.saturating_mul(2))?;
                Value::str(&text.repeat(times))
            }
            Builtin::StrToUpper => Value::str(&text.to_uppercase()),
            Builtin::StrToLower => Value::str(&text.to_lowercase()),
            Builtin::StrReplace => {
                let (Some(from), Some(Value::Str(to))) = (other, args.get(2)) else {
                    return Err(self.internal(fiber, span, "ill-typed `replace`"));
                };
                if from.is_empty() {
                    return Err(self.panic(
                        fiber,
                        span,
                        "`replace` needs a pattern that is not empty",
                    ));
                }
                if to.len() > from.len() {
                    // At most one match per `from.len()` bytes, each now `to.len()` long.
                    let size = (text.len() / from.len()).saturating_mul(to.len());
                    // The result, and the `Rc<str>` made from it.
                    self.mem_reserve(fiber, span, size.saturating_mul(2))?;
                }
                let replaced = text.replace(from, to);
                // What was built is what is charged, so a call with no match stays cheap.
                // The bigger of what was scanned and what was built.
                let bytes = replaced.len().max(text.len());
                let steps = crate::builtin::bytes_steps(bytes);
                self.charge_bulk(fiber, span, steps, Builtin::StrReplace, bytes)?;
                Value::str(&replaced)
            }
            Builtin::StrSlice => {
                let (lo, hi) = self.slice_bounds(fiber, args, text.len(), "string", span)?;
                if !text.is_char_boundary(lo) || !text.is_char_boundary(hi) {
                    let bad = if text.is_char_boundary(lo) { hi } else { lo };
                    return Err(self.panic(
                        fiber,
                        span,
                        format!("byte {bad} is not on a character boundary of the string"),
                    ));
                }
                let n = crate::builtin::bytes_steps(hi - lo);
                self.charge_bulk(fiber, span, n, Builtin::StrSlice, hi - lo)?;
                Value::str(&text[lo..hi])
            }
            _ => return Err(self.internal(fiber, span, "ill-typed built-in call")),
        })
    }

    /// A `char` method; `args[0]` is the receiver. All are Unicode-aware except `is_digit`, which
    /// is `0` to `9`, and `is_ascii`.
    fn char_op(
        &mut self,
        fiber: &mut Self::Fiber,
        op: Builtin,
        args: &[Value],
        span: Span,
    ) -> Eval {
        let Some(Value::Char(c)) = args.first() else {
            return Err(self.internal(fiber, span, "a char method on a non-char"));
        };
        let c = *c;
        Ok(match op {
            Builtin::CharIsDigit => Value::Bool(c.is_ascii_digit()),
            Builtin::CharIsNumeric => Value::Bool(c.is_numeric()),
            Builtin::CharIsAlphabetic => Value::Bool(c.is_alphabetic()),
            Builtin::CharIsAlphanumeric => Value::Bool(c.is_alphanumeric()),
            Builtin::CharIsWhitespace => Value::Bool(c.is_whitespace()),
            Builtin::CharIsUppercase => Value::Bool(c.is_uppercase()),
            Builtin::CharIsLowercase => Value::Bool(c.is_lowercase()),
            Builtin::CharIsAscii => Value::Bool(c.is_ascii()),
            Builtin::CharToUpper => Value::str(&c.to_uppercase().collect::<String>()),
            Builtin::CharToLower => Value::str(&c.to_lowercase().collect::<String>()),
            _ => return Err(self.internal(fiber, span, "ill-typed built-in call")),
        })
    }

    /// `Range` methods and the iterator constructors; `args[0]` is the receiver.
    fn range_op(
        &mut self,
        fiber: &mut Self::Fiber,
        op: Builtin,
        args: &[Value],
        span: Span,
    ) -> Eval {
        match (op, args.first(), args.get(1)) {
            (Builtin::RangeContains, Some(Value::Range(r)), Some(Value::Int(x))) => {
                Ok(Value::Bool(r.contains(*x)))
            }
            (Builtin::RangeLen, Some(Value::Range(r)), _) => {
                Ok(Value::Int(i64::try_from(r.len()).unwrap_or(i64::MAX)))
            }
            (Builtin::RangeIsEmpty, Some(Value::Range(r)), _) => Ok(Value::Bool(r.is_empty())),
            (Builtin::RangeToList, Some(Value::Range(r)), _) => {
                if r.len() > MAX_RANGE_LIST {
                    // `len` saturates at `u64::MAX`: only the full inclusive range gets there.
                    let n = u128::from(r.len()) + u128::from(r.len() == u64::MAX);
                    return Err(self.panic(
                        fiber,
                        span,
                        format!("a range of {n} integers is too long to turn into a list"),
                    ));
                }
                self.mem_reserve(
                    fiber,
                    span,
                    usize::try_from(r.len())
                        .unwrap_or(usize::MAX)
                        .saturating_mul(std::mem::size_of::<Value>()),
                )?;
                let items = if r.inclusive {
                    (r.start..=r.end).map(Value::Int).collect()
                } else {
                    (r.start..r.end).map(Value::Int).collect()
                };
                Ok(Value::list(items))
            }
            (Builtin::RangeRev, Some(Value::Range(r)), _) => {
                Ok(Value::Iter(IterObj::over_range(**r, true)))
            }
            (Builtin::Iter, Some(v), _) => match self.iterator_of(v) {
                Some(it) => Ok(it),
                None => Err(self.internal(fiber, span, "`iter` of something not iterable")),
            },
            (Builtin::IterEnumerate, Some(v @ (Value::Iter(_) | Value::Dyn(_))), _) => {
                Ok(Value::Iter(IterObj::enumerate(v.clone())))
            }
            _ => Err(self.internal(fiber, span, "ill-typed built-in call")),
        }
    }
}

impl<E: Engine> StrOps for E {}

fn trim_matches<'a>(text: &'a str, chars: &str) -> &'a str {
    if chars.is_empty() {
        return text;
    }
    if chars.is_ascii() {
        let mask = ascii_mask(chars);
        text.trim_matches(|c: char| c.is_ascii() && (mask & (1u128 << (c as u32))) != 0)
    } else {
        text.trim_matches(|c| chars.contains(c))
    }
}

fn trim_start_matches<'a>(text: &'a str, chars: &str) -> &'a str {
    if chars.is_empty() {
        return text;
    }
    if chars.is_ascii() {
        let mask = ascii_mask(chars);
        text.trim_start_matches(|c: char| c.is_ascii() && (mask & (1u128 << (c as u32))) != 0)
    } else {
        text.trim_start_matches(|c| chars.contains(c))
    }
}

fn trim_end_matches<'a>(text: &'a str, chars: &str) -> &'a str {
    if chars.is_empty() {
        return text;
    }
    if chars.is_ascii() {
        let mask = ascii_mask(chars);
        text.trim_end_matches(|c: char| c.is_ascii() && (mask & (1u128 << (c as u32))) != 0)
    } else {
        text.trim_end_matches(|c| chars.contains(c))
    }
}

fn ascii_mask(chars: &str) -> u128 {
    let mut mask = 0u128;
    for b in chars.bytes() {
        mask |= 1u128 << b;
    }
    mask
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_matches_strips_any_char_in_set() {
        assert_eq!(trim_matches("--==hello==--", "-="), "hello");
        assert_eq!(trim_start_matches("--==hello==--", "-="), "hello==--");
        assert_eq!(trim_end_matches("--==hello==--", "-="), "--==hello");
        assert_eq!(trim_matches("xxxyyyxxx", "xy"), "");
        assert_eq!(trim_matches("hello", ""), "hello");
        assert_eq!(trim_start_matches("", "abc"), "");
        assert_eq!(trim_end_matches("abc", "xyz"), "abc");
    }

    #[test]
    fn trim_matches_handles_utf8_chars() {
        assert_eq!(trim_matches("αβhelloβα", "αβ"), "hello");
        assert_eq!(trim_start_matches("αβhelloβα", "αβ"), "helloβα");
        assert_eq!(trim_end_matches("αβhelloβα", "αβ"), "αβhello");
        assert_eq!(trim_matches("🦀✨rust✨🦀", "🦀✨"), "rust");
        // Does not confuse multi-byte UTF-8 with ASCII or partial bytes.
        assert_eq!(trim_matches("αhelloβ", "a"), "αhelloβ");
    }
}
