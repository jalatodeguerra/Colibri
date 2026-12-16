//! `Buffer[T]` (real-time design §3): the constructor, `len` and the bulk operations. One element
//! at a time is the VM's instructions (`BufGet`, `BufSet`), which report a failure through
//! [`BufOps::buf_panic`] so that every path says the same thing.

use colibri_check::hir::Builtin;
use colibri_syntax::Span;

use crate::buf::{BufError, BufObj, ElemKind, MAX_BYTES};
use crate::builtin::bytes_steps;
use crate::ctl::{Ctl, Eval};
use crate::engine::Engine;
use crate::prelude::*;
use crate::value::Value;

/// The panic message for a failed operation of a buffer (`what` is `"read"` or `"write"` for an
/// index, and the method name otherwise).
fn message(e: BufError, elem: ElemKind, len: usize) -> String {
    let this = format!("Buffer[{}]", elem.name());
    match e {
        BufError::Bounds(b) => {
            format!(
                "index {} out of bounds for {this} of length {}",
                b.index, b.len
            )
        }
        BufError::Length { dst, src } => format!(
            "the buffers must have the same length: this one has {dst} elements and the other {src}"
        ),
        BufError::TooLarge(n) => too_large(elem, n),
        BufError::Frozen => crate::heap::FROZEN_MESSAGE.to_string(),
        BufError::Published => "buffer was published".to_string(),
        BufError::IllTyped => format!("an ill-typed operation on a {this} of length {len}"),
    }
}

/// The panic message for a buffer of `n` elements that would be over [`MAX_BYTES`].
fn too_large(elem: ElemKind, n: impl std::fmt::Display) -> String {
    format!(
        "a Buffer[{}] of {n} elements would be more than a gigabyte (the most is {MAX_BYTES} bytes)",
        elem.name()
    )
}

#[doc(hidden)]
pub trait BufOps: Engine {
    /// The panic (or internal error, for a program the checker should have refused) for `e`.
    fn buf_panic(&self, fiber: &mut Self::Fiber, span: Span, buf: &BufObj, e: BufError) -> Ctl {
        let text = message(e, buf.elem(), buf.len());
        match e {
            BufError::IllTyped => self.internal(fiber, span, &text),
            _ => self.panic(fiber, span, text),
        }
    }

    /// A `Buffer` built-in: `args[0]` is the receiver (the length, for `BufNew`).
    fn buf_op(&mut self, fiber: &mut Self::Fiber, op: Builtin, args: &[Value], span: Span) -> Eval {
        if op == Builtin::BufNew {
            let (Some(Value::Int(n)), Some(Value::Int(kind))) = (args.first(), args.get(1)) else {
                return Err(self.internal(fiber, span, "ill-typed `Buffer` constructor"));
            };
            let Some(elem) = u8::try_from(*kind).ok().and_then(ElemKind::from_u8) else {
                return Err(self.internal(fiber, span, "an unknown `Buffer` element type"));
            };
            if *n < 0 {
                return Err(self.panic(
                    fiber,
                    span,
                    format!("a `Buffer` needs a length that is not negative, found {n}"),
                ));
            }
            // A length that does not fit a `usize` (a 32-bit target) is too large as well.
            let fits = usize::try_from(*n)
                .ok()
                .filter(|&len| len.checked_mul(elem.size()).is_some_and(|b| b <= MAX_BYTES));
            let Some(len) = fits else {
                return Err(self.panic(fiber, span, too_large(elem, *n)));
            };
            let bytes = len * elem.size();
            // The zeroed block is what is charged, as for `repeat`.
            self.charge_bulk(fiber, span, bytes_steps(bytes), op, bytes)?;
            self.mem_reserve(fiber, span, bytes)?;
            return match BufObj::zeroed(elem, len) {
                Ok(buf) => Ok(Value::Buf(buf)),
                Err(e) => Err(self.panic(fiber, span, message(e, elem, 0))),
            };
        }
        let Some(Value::Buf(buf)) = args.first() else {
            return Err(self.internal(fiber, span, "a `Buffer` method on a non-buffer"));
        };
        let other = |i: usize| match args.get(i) {
            Some(Value::Buf(b)) => Some(b),
            _ => None,
        };
        let done = match op {
            Builtin::BufShow => {
                let name = match args.get(1) {
                    Some(Value::Int(0)) => "Slice",
                    Some(Value::Int(1)) => "SliceMut",
                    _ => return Err(self.internal(fiber, span, "ill-typed `show` of a slice")),
                };
                return Ok(Value::Str(std::rc::Rc::from(buf.describe_as(name))));
            }
            Builtin::BufLen => return Ok(Value::Int(buf.len() as i64)),
            Builtin::BufFill => match args.get(1) {
                Some(v) => buf.fill(v),
                None => Err(BufError::IllTyped),
            },
            Builtin::BufCopyFrom => match other(1) {
                Some(src) => buf.copy_from(src),
                None => Err(BufError::IllTyped),
            },
            Builtin::BufScale => match args.get(1) {
                Some(Value::Float(k)) => buf.scale(*k),
                _ => Err(BufError::IllTyped),
            },
            Builtin::BufAddFrom => match (other(1), args.get(2)) {
                (Some(src), Some(Value::Float(k))) => buf.add_from(src, *k),
                _ => Err(BufError::IllTyped),
            },
            Builtin::BufScaleFrom => match (other(1), args.get(2)) {
                (Some(src), Some(Value::Float(k))) => buf.scale_from(src, *k),
                _ => Err(BufError::IllTyped),
            },
            _ => return Err(self.internal(fiber, span, "not a `Buffer` built-in")),
        };
        match done {
            Ok(()) => Ok(Value::Unit),
            Err(e) => Err(self.buf_panic(fiber, span, buf, e)),
        }
    }
}

impl<E: Engine> BufOps for E {}
