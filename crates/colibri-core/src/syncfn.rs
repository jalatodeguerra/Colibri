//! `Atomic[T]` and `ParamValues` (real-time design 8.4): the constructors and the built-in
//! methods, for the paths that go through [`Builtin`]. The Vm's `Op::Sync` calls the same
//! [`SyncHandle`] methods and reports a failure through [`SyncOps::sync_panic`], so every path
//! says the same thing.

use colibri_check::hir::Builtin;
use colibri_syntax::Span;

use crate::buf::ElemKind;
use crate::builtin::bytes_steps;
use crate::ctl::{Ctl, Eval};
use crate::engine::Engine;
use crate::prelude::*;
use crate::sync::{AtomicArray, RingBuf, RingShape, SlotBuf, SyncError, SyncHandle};
use crate::value::Value;

/// The most parameters a `ParamValues(n)` made by a script has.
pub const MAX_PARAMS: usize = 1 << 20;

fn message(e: SyncError) -> String {
    match e {
        SyncError::Bounds(b) => format!(
            "parameter {} out of bounds for ParamValues of length {}",
            b.index, b.len
        ),
        SyncError::IllTyped => {
            "an ill-typed operation on an `Atomic`, a `ParamValues`, a `Ring` or a `BufferSlot`"
                .to_string()
        }
        SyncError::RingBusy(producer) => format!(
            "the {} end of this `Ring` is in use by another thread at this moment (a `Ring` has one producer and one consumer)",
            if producer { "producer" } else { "consumer" }
        ),
        SyncError::Frozen => crate::heap::FROZEN_MESSAGE.to_string(),
        SyncError::Slot(e) => e.to_string(),
        SyncError::Buffer(crate::buf::BufError::Published) => "buffer was published".to_string(),
        SyncError::Buffer(crate::buf::BufError::Frozen) => crate::heap::FROZEN_MESSAGE.to_string(),
        SyncError::Buffer(_) => "a buffer that cannot be published".to_string(),
    }
}

#[doc(hidden)]
pub trait SyncOps: Engine {
    /// The panic (or internal error, for a program the checker should have refused) for `e`.
    fn sync_panic(&self, fiber: &mut Self::Fiber, span: Span, e: SyncError) -> Ctl {
        let text = message(e);
        match e {
            SyncError::IllTyped => self.internal(fiber, span, &text),
            SyncError::Bounds(_)
            | SyncError::RingBusy(_)
            | SyncError::Frozen
            | SyncError::Slot(_)
            | SyncError::Buffer(_) => self.panic(fiber, span, text),
        }
    }

    /// An `Atomic` or `ParamValues` built-in: `args[0]` is the receiver (the initial value or
    /// the length, for the constructors).
    fn sync_op(
        &mut self,
        fiber: &mut Self::Fiber,
        op: Builtin,
        args: &[Value],
        span: Span,
    ) -> Eval {
        match op {
            Builtin::AtomicNew => {
                let (Some(init), Some(Value::Int(kind))) = (args.first(), args.get(1)) else {
                    return Err(self.internal(fiber, span, "ill-typed `Atomic` constructor"));
                };
                let made = u32::try_from(*kind)
                    .ok()
                    .and_then(|k| SyncHandle::atomic_with(k, init));
                return match made {
                    Some(h) => Ok(Value::Sync(h)),
                    None => Err(self.internal(fiber, span, "ill-typed `Atomic` constructor")),
                };
            }
            Builtin::ParamsNew => {
                let Some(Value::Int(n)) = args.first() else {
                    return Err(self.internal(fiber, span, "ill-typed `ParamValues` constructor"));
                };
                if *n < 0 {
                    return Err(self.panic(
                        fiber,
                        span,
                        format!("`ParamValues` needs a length that is not negative, found {n}"),
                    ));
                }
                let Some(len) = usize::try_from(*n).ok().filter(|&n| n <= MAX_PARAMS) else {
                    return Err(self.panic(
                        fiber,
                        span,
                        format!("a `ParamValues` of {n} parameters is too many (the most is {MAX_PARAMS})"),
                    ));
                };
                let bytes = len * 8;
                self.charge_bulk(fiber, span, bytes_steps(bytes), op, bytes)?;
                self.mem_reserve(fiber, span, bytes)?;
                return Ok(Value::Sync(SyncHandle::params(AtomicArray::new(len))));
            }
            Builtin::RingNew => {
                let (Some(Value::Int(cap)), Some(Value::Int(count)), Some(Value::Int(codes))) =
                    (args.first(), args.get(1), args.get(2))
                else {
                    return Err(self.internal(fiber, span, "ill-typed `Ring` constructor"));
                };
                let Some(shape) = RingShape::decode(*count, *codes) else {
                    return Err(self.internal(fiber, span, "ill-typed `Ring` constructor"));
                };
                // The size is checked and charged before the slots are allocated (up to 512 MiB).
                let Ok(capacity) = usize::try_from(*cap) else {
                    return Err(self.panic(
                        fiber,
                        span,
                        format!("a `Ring` capacity must be a power of two, found {cap}"),
                    ));
                };
                let words = match RingBuf::words_for(capacity, &shape) {
                    Ok(w) => w,
                    Err(e) => return Err(self.panic(fiber, span, e.to_string())),
                };
                let bytes = words * 8;
                self.charge_bulk(fiber, span, bytes_steps(bytes), op, bytes)?;
                self.mem_reserve(fiber, span, bytes)?;
                return match RingBuf::new(capacity, shape) {
                    Ok(ring) => Ok(Value::Sync(SyncHandle::ring(ring))),
                    Err(e) => Err(self.panic(fiber, span, e.to_string())),
                };
            }
            Builtin::SlotNew => {
                let Some(elem) = args
                    .first()
                    .and_then(|v| match v {
                        Value::Int(n) => u8::try_from(*n).ok(),
                        _ => None,
                    })
                    .and_then(ElemKind::from_u8)
                else {
                    return Err(self.internal(fiber, span, "ill-typed `BufferSlot` constructor"));
                };
                return Ok(Value::Sync(SyncHandle::slot(SlotBuf::new(elem))));
            }
            _ => {}
        }
        let Some(Value::Sync(h)) = args.first() else {
            return Err(self.internal(fiber, span, "an `Atomic` method on a non-handle"));
        };
        let done = match (op, args.get(1), args.get(2)) {
            (Builtin::AtomicLoad, _, _) => h.load(),
            (Builtin::AtomicStore, Some(v), _) => h.store(v).map(|()| Value::Unit),
            (Builtin::AtomicSwap, Some(v), _) => h.swap(v),
            (Builtin::AtomicFetchAdd, Some(Value::Int(d)), _) => h.fetch_add(*d).map(Value::Int),
            (Builtin::AtomicCompareExchange, Some(e), Some(n)) => {
                h.compare_exchange(e, n).map(Value::Bool)
            }
            (Builtin::ParamsGet, Some(Value::Int(i)), _) => h.param_get(*i).map(Value::Float),
            (Builtin::ParamsSet, Some(Value::Int(i)), Some(Value::Float(v))) => {
                h.param_set(*i, *v).map(|()| Value::Unit)
            }
            (Builtin::RingPushFrom, Some(v), _) => h.ring_push(v).map(Value::Bool),
            (Builtin::RingPopInto, Some(Value::Obj(o)), _) => h.ring_pop_into(o).map(Value::Bool),
            (Builtin::RingPopOr, Some(default), _) => {
                h.ring_pop().map(|v| v.unwrap_or_else(|| default.clone()))
            }
            (Builtin::ParamsLen, _, _) => h.param_len().map(|n| Value::Int(n as i64)),
            (Builtin::SlotPublish, Some(Value::Buf(b)), _) => {
                h.slot_publish(b).map(|()| Value::Unit)
            }
            (Builtin::SlotCollect, _, _) => h.slot_collect().map(|n| Value::Int(n as i64)),
            (Builtin::SlotLatch, _, _) => h.slot_latch().map(Value::Bool),
            (Builtin::SlotSwapped, _, _) => h.slot_swapped().map(Value::Bool),
            (Builtin::SlotCurrent, _, _) => h.slot_current().map(Value::Buf),
            _ => Err(SyncError::IllTyped),
        };
        done.map_err(|e| self.sync_panic(fiber, span, e))
    }
}

impl<E: Engine> SyncOps for E {}
