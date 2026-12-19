//! `Bytes` and `BytesBuilder` (DESIGN §5.1, §12): an immutable byte string that is one byte per
//! byte in memory, and a builder that appends to a growable buffer.
//!
//! A `Bytes` is a value like `str`: copying it bumps a reference count, `==`, ordering and
//! hashing are by content. A `BytesBuilder` is a class object whose only field is the buffer
//! (a [`Value::ByteBuf`], never visible to Colibri code).

use std::rc::Rc;

use colibri_check::hir::Builtin;
use colibri_syntax::Span;

use crate::ctl::Eval;
use crate::engine::Engine;
use crate::host::{err_variant, error_value, ok_variant};
use crate::prelude::*;
use crate::value::Value;

/// The error text for bytes that are not UTF-8: where the first bad byte is.
pub(crate) fn utf8_message(e: &std::str::Utf8Error) -> String {
    let at = e.valid_up_to();
    match e.error_len() {
        Some(_) => format!(
            "the bytes are not valid UTF-8: byte {at} is not part of a valid character (`to_str_lossy()` replaces such bytes)"
        ),
        None => format!(
            "the bytes are not valid UTF-8: they end in the middle of a character that starts at byte {at} (`to_str_lossy()` replaces such bytes)"
        ),
    }
}

#[doc(hidden)]
pub trait BytesOps: Engine {
    /// A `Bytes` method or constructor; `args[0]` is the receiver (the string or list for the
    /// constructors).
    fn bytes_op(
        &mut self,
        fiber: &mut Self::Fiber,
        op: Builtin,
        args: &[Value],
        span: Span,
    ) -> Eval {
        match op {
            Builtin::BytesEmpty => return Ok(Value::Bytes(Rc::from(Vec::new()))),
            Builtin::StrToBytes => {
                let Some(Value::Str(s)) = args.first() else {
                    return Err(self.internal(fiber, span, "`to_bytes` on a non-string"));
                };
                return Ok(Value::bytes(s.as_bytes()));
            }
            Builtin::BytesFromList => {
                let Some(Value::List(list)) = args.first() else {
                    return Err(self.internal(fiber, span, "`Bytes` of a non-list"));
                };
                let mut bytes = Vec::with_capacity(list.len());
                for item in list.snapshot() {
                    match item {
                        Value::Int(n) if (0..=255).contains(&n) => bytes.push(n as u8),
                        _ => return Err(self.internal(fiber, span, "a `u8` out of range")),
                    }
                }
                return Ok(Value::Bytes(Rc::from(bytes)));
            }
            _ => {}
        }
        let Some(Value::Bytes(b)) = args.first() else {
            return Err(self.internal(fiber, span, "a `Bytes` method on a non-`Bytes`"));
        };
        let int_arg = |i: usize| match args.get(i) {
            Some(Value::Int(n)) => Some(*n),
            _ => None,
        };
        let other = match args.get(1) {
            Some(Value::Bytes(o)) => Some(Rc::clone(o)),
            _ => None,
        };
        Ok(match op {
            Builtin::BytesLen => Value::Int(b.len() as i64),
            Builtin::BytesIsEmpty => Value::Bool(b.is_empty()),
            Builtin::BytesAt => {
                let Some(i) = int_arg(1) else {
                    return Err(self.internal(fiber, span, "ill-typed `Bytes` index"));
                };
                match usize::try_from(i).ok().and_then(|i| b.get(i)) {
                    Some(&byte) => Value::Int(i64::from(byte)),
                    None => {
                        return Err(self.panic(
                            fiber,
                            span,
                            format!("index {i} out of bounds for Bytes of length {}", b.len()),
                        ));
                    }
                }
            }
            Builtin::BytesU16Le
            | Builtin::BytesU32Le
            | Builtin::BytesU64Le
            | Builtin::BytesI32Le
            | Builtin::BytesI64Le
            | Builtin::BytesF32Le
            | Builtin::BytesF64Le => {
                let Some(at) = int_arg(1) else {
                    return Err(self.internal(fiber, span, "ill-typed `Bytes` read"));
                };
                let width = le_width(op);
                match usize::try_from(at)
                    .ok()
                    .and_then(|i| Some(i..i.checked_add(width)?))
                    .and_then(|r| b.get(r))
                {
                    Some(src) => read_le(op, src),
                    None => {
                        return Err(self.panic(
                            fiber,
                            span,
                            format!(
                                "bytes {at}..{} out of bounds for Bytes of length {}",
                                i128::from(at) + width as i128,
                                b.len()
                            ),
                        ));
                    }
                }
            }
            Builtin::BytesGet => {
                let Some(i) = int_arg(1) else {
                    return Err(self.internal(fiber, span, "ill-typed `get`"));
                };
                self.core().option(
                    usize::try_from(i)
                        .ok()
                        .and_then(|i| b.get(i))
                        .map(|&byte| Value::Int(i64::from(byte))),
                )
            }
            Builtin::BytesSlice => {
                let (lo, hi) = self.slice_bounds(fiber, args, b.len(), "Bytes", span)?;
                let n = crate::builtin::bytes_steps(hi - lo);
                self.charge_bulk(fiber, span, n, Builtin::BytesSlice, hi - lo)?;
                Value::bytes(&b[lo..hi])
            }
            Builtin::BytesSliceOf => {
                let (Some(lo), Some(hi)) = (int_arg(1), int_arg(2)) else {
                    return Err(self.internal(fiber, span, "ill-typed `slice`"));
                };
                let (lo, hi) = self.slice_positions(
                    fiber,
                    (Some(lo), Some(hi)),
                    false,
                    b.len(),
                    "Bytes",
                    span,
                )?;
                let n = crate::builtin::bytes_steps(hi - lo);
                self.charge_bulk(fiber, span, n, Builtin::BytesSliceOf, hi - lo)?;
                Value::bytes(&b[lo..hi])
            }
            Builtin::BytesToList => {
                self.mem_reserve(
                    fiber,
                    span,
                    b.len().saturating_mul(std::mem::size_of::<Value>()),
                )?;
                Value::list(b.iter().map(|&x| Value::Int(i64::from(x))).collect())
            }
            Builtin::BytesToStr => match std::str::from_utf8(b) {
                Ok(s) => ok_variant(Value::str(s)),
                Err(e) => err_variant(error_value(&utf8_message(&e))),
            },
            Builtin::BytesToStrLossy => Value::str(&String::from_utf8_lossy(b)),
            Builtin::BytesStartsWith
            | Builtin::BytesEndsWith
            | Builtin::BytesFind
            | Builtin::BytesRFind
            | Builtin::BytesFindFrom
            | Builtin::BytesContains => {
                let Some(o) = other else {
                    return Err(self.internal(fiber, span, "ill-typed `Bytes` method"));
                };
                match op {
                    Builtin::BytesStartsWith => Value::Bool(b.starts_with(&o)),
                    Builtin::BytesEndsWith => Value::Bool(b.ends_with(&o)),
                    Builtin::BytesRFind => self
                        .core()
                        .option(rfind(b, &o).map(|i| Value::Int(i as i64))),
                    Builtin::BytesFindFrom => {
                        let Some(start) = int_arg(2) else {
                            return Err(self.internal(fiber, span, "ill-typed `find_from`"));
                        };
                        self.core()
                            .option(find_from(b, &o, start).map(|i| Value::Int(i as i64)))
                    }
                    _ => {
                        let at = find(b, &o);
                        if op == Builtin::BytesContains {
                            Value::Bool(at.is_some())
                        } else {
                            self.core().option(at.map(|i| Value::Int(i as i64)))
                        }
                    }
                }
            }
            _ => return Err(self.internal(fiber, span, "ill-typed built-in call")),
        })
    }

    /// A `BytesBuilder` method; `args[0]` is the builder.
    fn bytes_builder_op(
        &mut self,
        fiber: &mut Self::Fiber,
        op: Builtin,
        args: &[Value],
        span: Span,
    ) -> Eval {
        let Some(Value::Obj(obj)) = args.first() else {
            return Err(self.internal(fiber, span, "a byte builder method on a non-builder"));
        };
        let Some(Value::ByteBuf(buf)) = obj.field(0) else {
            return Err(self.internal(fiber, span, "a malformed byte builder"));
        };
        // A builder in a `Shared`'s copy is frozen: it can be read, not added to or cleared.
        if obj.is_frozen()
            && (is_push_le(op)
                || matches!(
                    op,
                    Builtin::BytesBuilderPush
                        | Builtin::BytesBuilderPushBytes
                        | Builtin::BytesBuilderPushStr
                        | Builtin::BytesBuilderClear
                ))
        {
            return Err(self.panic(fiber, span, crate::heap::FROZEN_MESSAGE));
        }
        // What the builder grows by, or what `to_bytes` copies: asked for before it is made.
        let growth = match (op, args.get(1)) {
            (Builtin::BytesBuilderPushBytes, Some(Value::Bytes(b))) => b.len(),
            (Builtin::BytesBuilderPushStr, Some(Value::Str(s))) => s.len(),
            (Builtin::BytesBuilderToBytes, _) => buf.borrow().len(),
            _ if is_push_le(op) => le_width(op),
            _ => 0,
        };
        self.mem_reserve(fiber, span, growth)?;
        let mut buf = buf.borrow_mut();
        Ok(match (op, args.get(1)) {
            (Builtin::BytesBuilderPush, Some(Value::Int(n))) => {
                buf.push(*n as u8);
                Value::Unit
            }
            (Builtin::BytesBuilderPushBytes, Some(Value::Bytes(b))) => {
                buf.extend_from_slice(b);
                Value::Unit
            }
            (Builtin::BytesBuilderPushStr, Some(Value::Str(s))) => {
                buf.extend_from_slice(s.as_bytes());
                Value::Unit
            }
            (_, Some(v)) if is_push_le(op) => {
                let Some(bytes) = le_bytes(v) else {
                    drop(buf);
                    return Err(self.internal(fiber, span, "ill-typed `push_*_le`"));
                };
                buf.extend_from_slice(&bytes[..le_width(op)]);
                Value::Unit
            }
            (Builtin::BytesBuilderLen, _) => Value::Int(buf.len() as i64),
            (Builtin::BytesBuilderIsEmpty, _) => Value::Bool(buf.is_empty()),
            (Builtin::BytesBuilderClear, _) => {
                buf.clear();
                Value::Unit
            }
            (Builtin::BytesBuilderToBytes, _) => Value::bytes(&buf),
            _ => {
                drop(buf);
                return Err(self.internal(fiber, span, "ill-typed built-in call"));
            }
        })
    }
}

impl<E: Engine> BytesOps for E {}

/// Whether `op` is a `push_*_le` of a builder (the readers are not).
fn is_push_le(op: Builtin) -> bool {
    use Builtin::*;
    matches!(
        op,
        BytesBuilderPushU16Le
            | BytesBuilderPushU32Le
            | BytesBuilderPushU64Le
            | BytesBuilderPushI32Le
            | BytesBuilderPushI64Le
            | BytesBuilderPushF32Le
            | BytesBuilderPushF64Le
    )
}

/// How many bytes a little-endian reader or writer moves, or 0 for another built-in.
fn le_width(op: Builtin) -> usize {
    use Builtin::*;
    match op {
        BytesU16Le | BytesBuilderPushU16Le => 2,
        BytesU32Le
        | BytesI32Le
        | BytesF32Le
        | BytesBuilderPushU32Le
        | BytesBuilderPushI32Le
        | BytesBuilderPushF32Le => 4,
        BytesU64Le
        | BytesI64Le
        | BytesF64Le
        | BytesBuilderPushU64Le
        | BytesBuilderPushI64Le
        | BytesBuilderPushF64Le => 8,
        _ => 0,
    }
}

/// The little-endian bytes of a number: the first `le_width` of them are the ones to write (the
/// low bytes of an `Int`, of which the checker has made the value fit its type), or `None` for
/// a value that is no number.
fn le_bytes(v: &Value) -> Option<[u8; 8]> {
    let mut out = [0; 8];
    match v {
        Value::F32(x) => out[..4].copy_from_slice(&x.to_le_bytes()),
        Value::Float(x) => out = x.to_le_bytes(),
        Value::U64(x) => out = x.to_le_bytes(),
        Value::Int(x) => out = x.to_le_bytes(),
        _ => return None,
    }
    Some(out)
}

/// The number of a reader's type in `src` (exactly its width, little-endian).
fn read_le(op: Builtin, src: &[u8]) -> Value {
    use Builtin::*;
    let mut w = [0; 8];
    w[..src.len()].copy_from_slice(src);
    match op {
        BytesU16Le | BytesU32Le => Value::Int(i64::from_le_bytes(w)),
        BytesI32Le => Value::Int(i64::from(i32::from_le_bytes([w[0], w[1], w[2], w[3]]))),
        BytesI64Le => Value::Int(i64::from_le_bytes(w)),
        BytesU64Le => Value::U64(u64::from_le_bytes(w)),
        BytesF32Le => Value::F32(f32::from_le_bytes([w[0], w[1], w[2], w[3]])),
        _ => Value::Float(f64::from_le_bytes(w)),
    }
}

/// The offset of the first occurrence of `needle` in `hay`. The time is linear in the two
/// lengths together, whatever they hold: a scan that tries the needle at every offset takes
/// the product of them on a text of one repeated byte.
fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    memchr::memmem::find(hay, needle)
}

fn rfind(hay: &[u8], needle: &[u8]) -> Option<usize> {
    memchr::memmem::rfind(hay, needle)
}

fn find_from(hay: &[u8], needle: &[u8], start: i64) -> Option<usize> {
    usize::try_from(start)
        .ok()
        .filter(|&i| i <= hay.len())
        .and_then(|i| find(&hay[i..], needle).map(|at| i + at))
}

#[cfg(test)]
mod tests {
    use super::{find, find_from, rfind};

    #[test]
    fn find_gives_the_first_offset_or_nothing() {
        assert_eq!(find(b"abcabc", b"c"), Some(2));
        assert_eq!(find(b"abcabc", b"cab"), Some(2));
        assert_eq!(find(b"abcabc", b"abcabc"), Some(0));
        assert_eq!(find(b"abcabc", b"abcabcd"), None);
        assert_eq!(find(b"abcabc", b"x"), None);
        assert_eq!(find(b"abc", b""), Some(0));
        assert_eq!(find(b"", b""), Some(0));
        assert_eq!(find(b"", b"a"), None);
        assert_eq!(find(&[0, 255, 0, 255, 7], &[255, 7]), Some(3));
    }

    #[test]
    fn rfind_and_find_from_handle_offsets_and_edge_cases() {
        assert_eq!(rfind(b"abcabc", b"c"), Some(5));
        assert_eq!(rfind(b"abcabc", b"abc"), Some(3));
        assert_eq!(rfind(b"abcabc", b"x"), None);
        assert_eq!(rfind(b"abc", b""), Some(3));
        assert_eq!(rfind(b"", b""), Some(0));
        assert_eq!(rfind(b"", b"a"), None);
        assert_eq!(rfind(&[1, 2, 1, 2, 3], &[1, 2]), Some(2));

        assert_eq!(find_from(b"abcabc", b"abc", 0), Some(0));
        assert_eq!(find_from(b"abcabc", b"abc", 1), Some(3));
        assert_eq!(find_from(b"abcabc", b"abc", 3), Some(3));
        assert_eq!(find_from(b"abcabc", b"abc", 4), None);
        assert_eq!(find_from(b"abcabc", b"abc", -1), None);
        assert_eq!(find_from(b"abcabc", b"abc", 100), None);
        assert_eq!(find_from(b"abc", b"", 3), Some(3));
        assert_eq!(find_from(b"abc", b"", 4), None);
        assert_eq!(find_from(b"abc", b"c", 3), None);
        assert_eq!(find_from(b"", b"", 0), Some(0));
        assert_eq!(find_from(b"", b"", -1), None);
        assert_eq!(find_from(b"", b"", 1), None);
    }

    #[test]
    fn finding_takes_time_in_proportion_to_the_size() {
        // The worst shape for a scan that tries every offset: a text of one repeated byte and
        // a needle that is the same byte up to its last one, which differs.
        let shape = |n: usize| {
            let hay = vec![b'a'; n * 10];
            let mut needle = vec![b'a'; n - 1];
            needle.push(b'b');
            (hay, needle)
        };
        // A 2 MB text with a 200 KB needle. There is no comparison with a smaller size: on a
        // busy machine the times of two runs vary by more than a ratio can allow for. The
        // bound is absolute and far above the time taken (a few milliseconds, tens in a debug
        // build), while the scan that tries every offset needs about 4e11 comparisons here,
        // which is minutes.
        let (hay, needle) = shape(200_000);
        let t = std::time::Instant::now();
        assert_eq!(find(&hay, &needle), None);
        let took = t.elapsed().as_secs_f64();
        assert!(took < 10.0, "{took}");
        // A needle that is there is found at its offset.
        let (mut hay, needle) = shape(200_000);
        let at = hay.len() - needle.len();
        hay[at..].copy_from_slice(&needle);
        assert_eq!(find(&hay, &needle), Some(at));
    }
}
