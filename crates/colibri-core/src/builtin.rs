//! The methods and constructors of `str`, `List`, `Map` and `Set`, and `clone`.
//!
//! The checker has already typed every call, so an operand of the wrong shape is an internal
//! error, not a user error. Values removed from a collection are released here, after the
//! collection's own borrow has ended (ARCHITECTURE §3).

use std::rc::Rc;

use colibri_check::hir::Builtin;
use colibri_check::types::{BYTES_BUILDER_TYPE, STR_BUILDER_TYPE};
use colibri_syntax::Span;

use crate::ctl::{Ctl, Eval};
use crate::engine::Engine;
use crate::heap::{ClassObj, ListError, ListObj, MapObj, OutOfBounds, SetObj, Violation};
use crate::ordered::OrderedMap;
use crate::prelude::*;
use crate::show::show;
use crate::value::Value;

/// The receiver of a list method.
fn list_of(v: &Value) -> Option<Rc<ListObj>> {
    match v {
        Value::List(l) => Some(Rc::clone(l)),
        _ => None,
    }
}

fn map_of(v: &Value) -> Option<Rc<MapObj>> {
    match v {
        Value::Map(m) => Some(Rc::clone(m)),
        _ => None,
    }
}

fn set_of(v: &Value) -> Option<Rc<SetObj>> {
    match v {
        Value::Set(s) => Some(Rc::clone(s)),
        _ => None,
    }
}

fn int_of(v: &Value) -> Option<i64> {
    match v {
        Value::Int(i) => Some(*i),
        _ => None,
    }
}

/// Bytes of a `str` or `Bytes` that one step of the budget pays for: a copy or a search over
/// bytes costs far less than a VM step.
pub const BYTES_PER_STEP: usize = 64;

/// The most elements `List[T](capacity: n)` reserves: the block of that many values is at most
/// 1 GiB, as for a `Buffer` (`colibri_core::buf::MAX_BYTES`).
pub const MAX_LIST_CAPACITY: usize = crate::buf::MAX_BYTES / std::mem::size_of::<Value>();

/// The steps a bulk pass over `bytes` bytes costs.
#[doc(hidden)]
#[inline]
pub fn bytes_steps(bytes: usize) -> usize {
    bytes / BYTES_PER_STEP
}

/// A built-in's method name for a message: `slice` for `BytesSlice` and `BytesSliceOf`,
/// `to_str_lossy` for `BytesToStrLossy`.
#[doc(hidden)]
pub fn op_label(op: Builtin) -> String {
    let text = format!("{op:?}");
    // The first word is the receiver's type.
    let start = text[1..].find(char::is_uppercase).map_or(0, |i| i + 1);
    let mut method = String::new();
    for (i, c) in text[start..].chars().enumerate() {
        if c.is_uppercase() && i > 0 {
            method.push('_');
        }
        method.push(c.to_ascii_lowercase());
    }
    method.strip_suffix("_of").unwrap_or(&method).to_string()
}

/// How many steps a built-in costs for the instruction budget: one for each element of a
/// collection receiver, and one for each [`BYTES_PER_STEP`] bytes of a `str` or `Bytes`, except
/// where each byte becomes an element of a new list. Slices charge only the range they copy
/// (where they run). Constant-time operations cost nothing extra.
#[inline]
#[doc(hidden)]
pub fn work_of(op: Builtin, recv: Option<&Value>) -> Option<usize> {
    use Builtin as B;
    let walks = matches!(
        op,
        B::Clone
            | B::ListContains
            | B::ListIndexOf
            | B::ListReverse
            | B::ListMap
            | B::ListFilter
            | B::ListRetain
            | B::ListAny
            | B::ListAll
            | B::ListFind
            | B::ListFindIndex
            | B::ListFold
            | B::ListForEach
            | B::ListSort
            | B::ListSortBy
            | B::ListSortByKey
            | B::ListFilterMap
            | B::ListTryMap
            | B::ListMin
            | B::ListMax
            | B::ListSum
            | B::ListJoin
            | B::ListZip
            | B::ListSorted
            | B::ListSortedBy
            | B::ListSortedByKey
            | B::ListDedup
            | B::ListChunks
            | B::ListWindows
            | B::SetFromList
            | B::RangeToList
            | B::SetUnion
            | B::SetIntersection
            | B::SetDifference
            | B::SetSymmetricDifference
            | B::SetIsSubset
            | B::SetIsSuperset
            | B::SetIsDisjoint
            | B::MapKeys
            | B::MapEntries
            | B::MapValues
            | B::Iter
            | B::StrChars
            | B::StrBytes
            | B::StrContains
            | B::StrSplit
            | B::StrTrim
            | B::StrTrimStart
            | B::StrTrimEnd
            | B::StrTrimMatches
            | B::StrTrimStartMatches
            | B::StrTrimEndMatches
            | B::StrStripPrefix
            | B::StrStripSuffix
            | B::StrLines
            | B::StrToUpper
            | B::StrToLower
            | B::StrFind
            | B::StrRFind
            | B::StrFindFrom
            | B::StrIsAscii
            | B::StrCharCount
            | B::StrSplitOnce
            | B::StrRSplitOnce
            | B::StrPadLeft
            | B::StrPadRight
            | B::StrBuilderToStr
            | B::BytesToList
            | B::BytesToStr
            | B::BytesToStrLossy
            | B::BytesFind
            | B::BytesRFind
            | B::BytesFindFrom
            | B::BytesContains
            | B::StrToBytes
            | B::StrDisplayWidth
            | B::StrGraphemes
            | B::StrStripAnsi
            | B::StrTruncateWidth
            | B::BufFill
            | B::BufCopyFrom
            | B::BufScale
            | B::BufAddFrom
            | B::BufScaleFrom
    );
    if !walks {
        return None;
    }
    // These make a list entry for each byte, so each byte is a step.
    let per_element = matches!(op, B::StrChars | B::StrBytes | B::BytesToList | B::StrSplit);
    Some(match recv? {
        Value::List(l) => l.len(),
        Value::Str(s) if per_element => s.len(),
        Value::Bytes(b) if per_element => b.len(),
        Value::Str(s) => bytes_steps(s.len()),
        Value::Bytes(b) => bytes_steps(b.len()),
        Value::Map(m) => m.len(),
        Value::Set(s) => s.len(),
        // A clone charges the bytes it copies as it goes (`Cloner`); the bulk operations charge
        // them here, as for a string.
        Value::Buf(_) if op == B::Clone => return None,
        Value::Buf(b) => bytes_steps(b.byte_len()),
        // A range too long for `to_list` panics there, so the charge stops at the limit
        // (a saturated length would otherwise exhaust the budget first).
        // Making an iterator over a range is O(1): what it yields is charged as it is
        // consumed, not here.
        Value::Range(_) if op == B::Iter => return None,
        Value::Range(r) => {
            let cap = if op == B::RangeToList {
                crate::strfn::MAX_RANGE_LIST + 1
            } else {
                u64::MAX
            };
            usize::try_from(r.len().min(cap)).unwrap_or(usize::MAX)
        }
        Value::Obj(o) => match o.field(1) {
            Some(Value::Int(n)) if op == B::StrBuilderToStr => {
                bytes_steps(usize::try_from(n).unwrap_or(0))
            }
            Some(Value::Int(n)) => usize::try_from(n).unwrap_or(0),
            _ => return None,
        },
        _ => return None,
    })
}

/// Moves argument `i` out, leaving `()` behind.
#[inline]
fn take(args: &mut [Value], i: usize) -> Value {
    args.get_mut(i)
        .map_or(Value::Unit, |a| std::mem::replace(a, Value::Unit))
}

#[doc(hidden)]
pub trait Builtins: Engine {
    /// Runs one built-in operation. `args[0]` is the receiver, if the operation has one. The
    /// arguments are references to values the caller still owns on its temporaries, so
    /// releasing what is left of them here only drops a reference.
    fn builtin(
        &mut self,
        fiber: &mut Self::Fiber,
        op: Builtin,
        mut args: Vec<Value>,
        span: Span,
    ) -> Eval {
        let result = self.builtin_args(fiber, op, &mut args, span);
        self.release_all(args);
        result
    }

    /// [`Self::builtin`] on arguments the caller keeps: it charges the built-in's work and runs
    /// it, and the caller releases `args` afterwards (an engine that keeps them on its stack
    /// does not allocate a `Vec` for each call).
    fn builtin_args(
        &mut self,
        fiber: &mut Self::Fiber,
        op: Builtin,
        args: &mut [Value],
        span: Span,
    ) -> Eval {
        // Built-ins that look at every element cost a step for each.
        if let Some(n) = work_of(op, args.first()) {
            let bytes = match args.first() {
                Some(Value::Str(s)) => s.len(),
                Some(Value::Bytes(b)) => b.len(),
                _ => 0,
            };
            self.charge_bulk(fiber, span, n, op, bytes)?;
        }
        self.builtin_inner(fiber, op, args, span)
    }

    fn builtin_inner(
        &mut self,
        fiber: &mut Self::Fiber,
        op: Builtin,
        args: &mut [Value],
        span: Span,
    ) -> Eval {
        let bad = |this: &Self, fiber: &mut Self::Fiber| {
            this.internal(fiber, span, "ill-typed built-in call")
        };
        let recv = args.first().cloned().unwrap_or(Value::Unit);
        Ok(match op {
            Builtin::Clone => return self.clone_deep(fiber, &recv, span),
            Builtin::StrLen => match &recv {
                Value::Str(s) => Value::Int(s.len() as i64),
                _ => return Err(bad(self, fiber)),
            },
            Builtin::StrIsEmpty => match &recv {
                Value::Str(s) => Value::Bool(s.is_empty()),
                _ => return Err(bad(self, fiber)),
            },
            Builtin::OptionIsSome
            | Builtin::OptionIsNone
            | Builtin::OptionExpect
            | Builtin::ResultIsOk
            | Builtin::ResultIsErr
            | Builtin::ResultExpect
            | Builtin::ResultOk
            | Builtin::ResultErr
            | Builtin::ResultContext
            | Builtin::ErrorMessage
            | Builtin::ErrorContext
            | Builtin::ErrorCause => return self.optres_op(fiber, op, args, span),
            Builtin::CoroutineCancel | Builtin::CoroutineDone => {
                return self.coroutine_builtin(fiber, op, &recv, span);
            }
            Builtin::CoGroupCancel | Builtin::CoGroupCount => {
                return self.cogroup_builtin(fiber, op, &recv, span);
            }
            Builtin::SignalEmit => return self.signal_builtin(fiber, &recv, span),
            // `t.done()` and `t.try_join()` of a thread task: the engine's (they rebuild the
            // result on a walk stack). `join` pauses and is the engine's too.
            Builtin::TaskDone | Builtin::TaskTryJoin => {
                return self.task_builtin(fiber, op, &recv, span);
            }
            // The methods of a channel are the engine's: a value is copied on a walk stack, and
            // `send` and `recv` wait. (The VM compiles those two to an instruction that can pause;
            // here they block.)
            Builtin::ChannelSend
            | Builtin::ChannelRecv
            | Builtin::ChannelTrySend
            | Builtin::ChannelTryRecv
            | Builtin::ChannelSelect
            | Builtin::ChannelClose
            | Builtin::ChannelIter => return self.channel_builtin(fiber, op, args, span),
            // `get` gives the isolate its own frozen copy, rebuilt on a walk stack, which only an
            // engine can map.
            Builtin::SharedGet => return self.shared_get(fiber, &recv, span),
            // The operations of a `Mutex` copy a value in or out on a walk stack, and `with` calls
            // the program's code under the lock: the engine's.
            Builtin::MutexGet | Builtin::MutexSet | Builtin::MutexWith => {
                return self.mutex_builtin(fiber, op, args, span);
            }
            // These pause the running coroutine: the VM compiles them to `Join`.
            Builtin::CoroutineJoin
            | Builtin::CoroutineJoinResult
            | Builtin::CoGroupJoinAll
            | Builtin::TaskJoin => {
                return Err(self.internal(
                    fiber,
                    span,
                    &format!("`{op:?}` reached the native path: the VM compiles it to `Join`"),
                ));
            }
            // The built-ins that take a closure are Colibri code of the prelude
            // (`colibri_check::prelude::BUILTIN_FNS`), so the closure may pause.
            Builtin::ListMap
            | Builtin::ListFilter
            | Builtin::ListRetain
            | Builtin::ListAny
            | Builtin::ListAll
            | Builtin::ListFind
            | Builtin::ListFindIndex
            | Builtin::ListFold
            | Builtin::ListForEach
            | Builtin::ListFlatMap
            | Builtin::ListFilterMap
            | Builtin::ListTryMap
            | Builtin::ListSortBy
            | Builtin::ListSortByKey
            | Builtin::ListSortedBy
            | Builtin::ListSortedByKey
            | Builtin::MapExtend
            | Builtin::MapUpdate
            | Builtin::IterToList
            | Builtin::IterCount
            | Builtin::IterAny
            | Builtin::IterAll
            | Builtin::IterFind
            | Builtin::IterFold
            | Builtin::IterMap
            | Builtin::IterFilter
            | Builtin::IterTake
            | Builtin::IterZip
            | Builtin::IterSkip
            | Builtin::IterChain
            | Builtin::IterFlatMap
            | Builtin::IterFlatMapList
            | Builtin::IterTakeWhile
            | Builtin::IterSkipWhile
            | Builtin::IterForEach
            | Builtin::IterLast
            | Builtin::IterSum
            | Builtin::IterMin
            | Builtin::IterMax
            | Builtin::IterJoin
            | Builtin::OptionMap
            | Builtin::OptionAndThen
            | Builtin::OptionFlatten
            | Builtin::ResultMap
            | Builtin::ResultMapErr
            | Builtin::ResultAndThen
            | Builtin::ResultFlatten => {
                return Err(self.internal(
                    fiber,
                    span,
                    &format!("`{op:?}` reached the native path: it is a function of the prelude"),
                ));
            }
            Builtin::StrBuilderNew => Value::Obj(ClassObj::new(
                STR_BUILDER_TYPE,
                vec![Value::list(Vec::new()), Value::Int(0)],
            )),
            Builtin::StrBuilderPush
            | Builtin::StrBuilderPushChar
            | Builtin::StrBuilderLen
            | Builtin::StrBuilderIsEmpty
            | Builtin::StrBuilderClear
            | Builtin::StrBuilderToStr => return self.str_builder_op(fiber, op, args, span),
            Builtin::BytesBuilderNew => Value::Obj(ClassObj::new(
                BYTES_BUILDER_TYPE,
                vec![Value::ByteBuf(Default::default())],
            )),
            Builtin::StrToBytes
            | Builtin::BytesFromList
            | Builtin::BytesEmpty
            | Builtin::BytesLen
            | Builtin::BytesIsEmpty
            | Builtin::BytesAt
            | Builtin::BytesGet
            | Builtin::BytesSlice
            | Builtin::BytesSliceOf
            | Builtin::BytesToList
            | Builtin::BytesToStr
            | Builtin::BytesToStrLossy
            | Builtin::BytesStartsWith
            | Builtin::BytesEndsWith
            | Builtin::BytesFind
            | Builtin::BytesRFind
            | Builtin::BytesFindFrom
            | Builtin::BytesContains
            | Builtin::BytesU16Le
            | Builtin::BytesU32Le
            | Builtin::BytesU64Le
            | Builtin::BytesI32Le
            | Builtin::BytesI64Le
            | Builtin::BytesF32Le
            | Builtin::BytesF64Le => return self.bytes_op(fiber, op, args, span),
            Builtin::BytesBuilderPush
            | Builtin::BytesBuilderPushBytes
            | Builtin::BytesBuilderPushStr
            | Builtin::BytesBuilderLen
            | Builtin::BytesBuilderIsEmpty
            | Builtin::BytesBuilderClear
            | Builtin::BytesBuilderToBytes
            | Builtin::BytesBuilderPushU16Le
            | Builtin::BytesBuilderPushU32Le
            | Builtin::BytesBuilderPushU64Le
            | Builtin::BytesBuilderPushI32Le
            | Builtin::BytesBuilderPushI64Le
            | Builtin::BytesBuilderPushF32Le
            | Builtin::BytesBuilderPushF64Le => {
                return self.bytes_builder_op(fiber, op, args, span);
            }
            Builtin::BufNew
            | Builtin::BufShow
            | Builtin::BufLen
            | Builtin::BufFill
            | Builtin::BufCopyFrom
            | Builtin::BufScale
            | Builtin::BufAddFrom
            | Builtin::BufScaleFrom => return self.buf_op(fiber, op, args, span),
            Builtin::AtomicNew
            | Builtin::AtomicLoad
            | Builtin::AtomicStore
            | Builtin::AtomicSwap
            | Builtin::AtomicFetchAdd
            | Builtin::AtomicCompareExchange
            | Builtin::ParamsNew
            | Builtin::ParamsGet
            | Builtin::ParamsSet
            | Builtin::ParamsLen
            | Builtin::RingNew
            | Builtin::RingPushFrom
            | Builtin::RingPopInto
            | Builtin::RingPopOr
            | Builtin::SlotNew
            | Builtin::SlotPublish
            | Builtin::SlotCollect
            | Builtin::SlotLatch
            | Builtin::SlotCurrent
            | Builtin::SlotSwapped => return self.sync_op(fiber, op, args, span),
            Builtin::SetNew => Value::Set(SetObj::new(OrderedMap::new())),
            Builtin::ListWithCapacity => {
                let Some(Value::Int(n)) = args.first() else {
                    return Err(bad(self, fiber));
                };
                return self.list_with_capacity(fiber, *n, span);
            }
            Builtin::SetFromList => {
                let Some(list) = list_of(&recv) else {
                    return Err(bad(self, fiber));
                };
                let set = SetObj::new(OrderedMap::new());
                for item in list.snapshot() {
                    let item = self.canonical_key(fiber, || set.snapshot(), item, span)?;
                    if let Ok((_, Some(spare))) = set.add(item) {
                        self.release(spare);
                    }
                }
                Value::Set(set)
            }
            Builtin::ListLen
            | Builtin::ListIsEmpty
            | Builtin::ListPush
            | Builtin::ListPop
            | Builtin::ListInsert
            | Builtin::ListRemove
            | Builtin::ListClear
            | Builtin::ListContains
            | Builtin::ListIndexOf
            | Builtin::ListFirst
            | Builtin::ListLast
            | Builtin::ListReverse
            | Builtin::ListExtend
            | Builtin::ListGet => {
                let Some(list) = list_of(&recv) else {
                    return Err(bad(self, fiber));
                };
                return self.list_op(fiber, op, &list, args, span);
            }
            Builtin::ListSort
            | Builtin::ListMin
            | Builtin::ListMax
            | Builtin::ListSum
            | Builtin::ListJoin
            | Builtin::ListZip
            | Builtin::ListSorted
            | Builtin::ListDedup
            | Builtin::ListChunks
            | Builtin::ListWindows
            | Builtin::ListGuardCheck
            | Builtin::ListKeepMask
            | Builtin::ListSetOrder
            | Builtin::ListPickOrder
            | Builtin::ListSlice => {
                let Some(list) = list_of(&recv) else {
                    return Err(bad(self, fiber));
                };
                return self.list_fn_op(fiber, op, &list, args, span);
            }
            Builtin::StrChars
            | Builtin::StrBytes
            | Builtin::StrContains
            | Builtin::StrStartsWith
            | Builtin::StrEndsWith
            | Builtin::StrSplit
            | Builtin::StrTrim
            | Builtin::StrTrimStart
            | Builtin::StrTrimEnd
            | Builtin::StrTrimMatches
            | Builtin::StrTrimStartMatches
            | Builtin::StrTrimEndMatches
            | Builtin::StrStripPrefix
            | Builtin::StrStripSuffix
            | Builtin::StrRepeat
            | Builtin::StrLines
            | Builtin::StrToUpper
            | Builtin::StrToLower
            | Builtin::StrReplace
            | Builtin::StrFind
            | Builtin::StrRFind
            | Builtin::StrFindFrom
            | Builtin::StrIsCharBoundary
            | Builtin::StrGet
            | Builtin::StrIsAscii
            | Builtin::StrCharCount
            | Builtin::StrSplitOnce
            | Builtin::StrRSplitOnce
            | Builtin::StrPadLeft
            | Builtin::StrPadRight
            | Builtin::StrDisplayWidth
            | Builtin::StrGraphemes
            | Builtin::StrStripAnsi
            | Builtin::StrTruncateWidth
            | Builtin::StrSlice => return self.str_op(fiber, op, args, span),
            Builtin::CharIsDigit
            | Builtin::CharIsNumeric
            | Builtin::CharIsAlphabetic
            | Builtin::CharIsAlphanumeric
            | Builtin::CharIsWhitespace
            | Builtin::CharIsUppercase
            | Builtin::CharIsLowercase
            | Builtin::CharIsAscii
            | Builtin::CharToUpper
            | Builtin::CharToLower => return self.char_op(fiber, op, args, span),
            Builtin::RangeContains
            | Builtin::RangeLen
            | Builtin::RangeIsEmpty
            | Builtin::RangeRev
            | Builtin::RangeToList
            | Builtin::Iter
            | Builtin::IterEnumerate => return self.range_op(fiber, op, args, span),
            Builtin::MapLen
            | Builtin::MapIsEmpty
            | Builtin::MapGet
            | Builtin::MapGetOr
            | Builtin::MapEntries
            | Builtin::MapContainsKey
            | Builtin::MapInsert
            | Builtin::MapRemove
            | Builtin::MapKeys
            | Builtin::MapValues
            | Builtin::MapClear => {
                let Some(map) = map_of(&recv) else {
                    return Err(bad(self, fiber));
                };
                return self.map_op(fiber, op, &map, args, span);
            }
            Builtin::SetLen
            | Builtin::SetIsEmpty
            | Builtin::SetAdd
            | Builtin::SetRemove
            | Builtin::SetContains
            | Builtin::SetClear
            | Builtin::SetUnion
            | Builtin::SetIntersection
            | Builtin::SetDifference
            | Builtin::SetSymmetricDifference
            | Builtin::SetIsSubset
            | Builtin::SetIsSuperset
            | Builtin::SetIsDisjoint => {
                let Some(set) = set_of(&recv) else {
                    return Err(bad(self, fiber));
                };
                return self.set_op(fiber, op, &set, args, span);
            }
        })
    }

    fn violation(&self, fiber: &mut Self::Fiber, span: Span, v: Violation) -> Ctl {
        self.panic(fiber, span, v.0)
    }

    fn bounds_panic(&self, fiber: &mut Self::Fiber, span: Span, what: &str, e: OutOfBounds) -> Ctl {
        self.panic(
            fiber,
            span,
            format!(
                "{what} {} out of bounds for list of length {}",
                e.index, e.len
            ),
        )
    }

    /// `List[T](capacity: n)`: an empty list whose block already has room for `n` values, so
    /// `push` allocates nothing while the list holds at most `n`. A negative or a huge `n` is a
    /// panic (see [`MAX_LIST_CAPACITY`]); the block is charged to the memory limit before it is
    /// asked for, and a refusal of the allocator is a panic, not an abort.
    fn list_with_capacity(&mut self, fiber: &mut Self::Fiber, n: i64, span: Span) -> Eval {
        if n < 0 {
            return Err(self.panic(
                fiber,
                span,
                format!("a list needs a capacity that is not negative, found {n}"),
            ));
        }
        let fits = usize::try_from(n)
            .ok()
            .filter(|&len| len <= MAX_LIST_CAPACITY);
        let Some(len) = fits else {
            return Err(self.panic(
                fiber,
                span,
                format!("a list capacity of {n} is too large (the most is {MAX_LIST_CAPACITY})"),
            ));
        };
        self.mem_reserve(fiber, span, len * std::mem::size_of::<Value>())?;
        let mut items = Vec::new();
        if items.try_reserve_exact(len).is_err() {
            return Err(self.panic(
                fiber,
                span,
                format!("not enough memory for a list with a capacity of {n}"),
            ));
        }
        Ok(Value::list(items))
    }

    fn list_error(&self, fiber: &mut Self::Fiber, span: Span, what: &str, e: ListError) -> Ctl {
        match e {
            ListError::Guard(v) => self.violation(fiber, span, v),
            ListError::Bounds(b) => self.bounds_panic(fiber, span, what, b),
        }
    }

    fn list_op(
        &mut self,
        fiber: &mut Self::Fiber,
        op: Builtin,
        list: &Rc<ListObj>,
        args: &mut [Value],
        span: Span,
    ) -> Eval {
        let index = |args: &[Value]| args.get(1).and_then(int_of).unwrap_or(0);
        Ok(match op {
            Builtin::ListLen => Value::Int(list.len() as i64),
            Builtin::ListIsEmpty => Value::Bool(list.is_empty()),
            Builtin::ListPush => match list.push(take(args, 1)) {
                Ok(()) => Value::Unit,
                Err(rejected) => {
                    self.release(rejected.args);
                    return Err(self.violation(fiber, span, rejected.violation));
                }
            },
            Builtin::ListPop => match list.pop() {
                Ok(v) => self.core().option(v),
                Err(v) => return Err(self.violation(fiber, span, v)),
            },
            Builtin::ListInsert => match list.insert(index(args), take(args, 2)) {
                Ok(()) => Value::Unit,
                Err((e, item)) => {
                    self.release(item);
                    return Err(self.list_error(fiber, span, "insert index", e));
                }
            },
            Builtin::ListRemove => match list.remove(index(args)) {
                Ok(v) => v,
                Err(e) => return Err(self.list_error(fiber, span, "index", e)),
            },
            Builtin::ListClear => match list.clear() {
                Ok(items) => {
                    self.release_all(items);
                    Value::Unit
                }
                Err(v) => return Err(self.violation(fiber, span, v)),
            },
            Builtin::ListContains => {
                let item = take(args, 1);
                let mut found = false;
                for x in list.snapshot() {
                    if self.eq_deep(fiber, &x, &item, span)? {
                        found = true;
                        break;
                    }
                }
                self.release(item);
                Value::Bool(found)
            }
            Builtin::ListIndexOf => {
                let item = take(args, 1);
                let mut at = None;
                for (i, x) in list.snapshot().iter().enumerate() {
                    if self.eq_deep(fiber, x, &item, span)? {
                        at = Some(i);
                        break;
                    }
                }
                self.release(item);
                self.core().option(at.map(|i| Value::Int(i as i64)))
            }
            Builtin::ListFirst => self.core().option(list.first()),
            Builtin::ListLast => self.core().option(list.last()),
            Builtin::ListReverse => match list.reverse() {
                Ok(()) => Value::Unit,
                Err(v) => return Err(self.violation(fiber, span, v)),
            },
            Builtin::ListExtend => {
                let Some(other) = args.get(1).and_then(list_of) else {
                    return Err(self.internal(fiber, span, "ill-typed built-in call"));
                };
                // What is added is what is charged (not the receiver, which is not touched).
                self.charge_bulk(fiber, span, other.len(), Builtin::ListExtend, 0)?;
                // `xs.extend(xs)` doubles the list in one statement.
                self.mem_reserve(
                    fiber,
                    span,
                    other.len().saturating_mul(std::mem::size_of::<Value>()),
                )?;
                let more = other.snapshot();
                match list.extend(more) {
                    Ok(()) => Value::Unit,
                    Err(rejected) => {
                        self.release_all(rejected.args);
                        return Err(self.violation(fiber, span, rejected.violation));
                    }
                }
            }
            Builtin::ListGet => self.core().option(list.get(index(args)).ok()),
            _ => return Err(self.internal(fiber, span, "ill-typed built-in call")),
        })
    }

    fn map_op(
        &mut self,
        fiber: &mut Self::Fiber,
        op: Builtin,
        map: &Rc<MapObj>,
        args: &mut [Value],
        span: Span,
    ) -> Eval {
        if !matches!(
            op,
            Builtin::MapLen
                | Builtin::MapIsEmpty
                | Builtin::MapKeys
                | Builtin::MapValues
                | Builtin::MapEntries
                | Builtin::MapClear
        ) {
            let keys = if args.get(1).is_some_and(|k| self.key_needs_scan(k)) {
                map.keys()
            } else {
                Vec::new()
            };
            self.canonicalise_key(fiber, &keys, args, span)?;
        }
        Ok(match op {
            Builtin::MapLen => Value::Int(map.len() as i64),
            Builtin::MapIsEmpty => Value::Bool(map.is_empty()),
            Builtin::MapGet => self.core().option(args.get(1).and_then(|k| map.get(k))),
            Builtin::MapGetOr => match args.get(1).and_then(|k| map.get(k)) {
                Some(v) => v,
                None => args.get(2).cloned().unwrap_or(Value::Unit),
            },
            Builtin::MapEntries => Value::list(
                map.snapshot()
                    .into_iter()
                    .map(|(k, v)| Value::tuple(vec![k, v]))
                    .collect(),
            ),
            Builtin::MapContainsKey => {
                Value::Bool(args.get(1).is_some_and(|k| map.contains_key(k)))
            }
            Builtin::MapInsert => match map.insert(take(args, 1), take(args, 2)) {
                Ok(replaced) => {
                    if let Some(old) = replaced.old {
                        self.release(old);
                    }
                    if let Some(spare) = replaced.spare_key {
                        self.release(spare);
                    }
                    Value::Unit
                }
                Err(rejected) => {
                    let (k, v) = rejected.args;
                    self.release(k);
                    self.release(v);
                    return Err(self.violation(fiber, span, rejected.violation));
                }
            },
            Builtin::MapRemove => {
                let Some(key) = args.get(1) else {
                    return Err(self.internal(fiber, span, "ill-typed built-in call"));
                };
                match map.remove(key) {
                    Ok(Some((k, v))) => {
                        self.release(k);
                        self.core().option(Some(v))
                    }
                    Ok(None) => self.core().option(None),
                    Err(v) => return Err(self.violation(fiber, span, v)),
                }
            }
            Builtin::MapKeys => Value::list(map.keys()),
            Builtin::MapValues => Value::list(map.values()),
            Builtin::MapClear => match map.clear() {
                Ok(entries) => {
                    for (k, v) in entries {
                        self.release(k);
                        self.release(v);
                    }
                    Value::Unit
                }
                Err(v) => return Err(self.violation(fiber, span, v)),
            },
            _ => return Err(self.internal(fiber, span, "ill-typed built-in call")),
        })
    }

    fn set_op(
        &mut self,
        fiber: &mut Self::Fiber,
        op: Builtin,
        set: &Rc<SetObj>,
        args: &mut [Value],
        span: Span,
    ) -> Eval {
        if matches!(
            op,
            Builtin::SetUnion
                | Builtin::SetIntersection
                | Builtin::SetDifference
                | Builtin::SetSymmetricDifference
                | Builtin::SetIsSubset
                | Builtin::SetIsSuperset
                | Builtin::SetIsDisjoint
        ) {
            return self.set_algebra(fiber, op, set, args, span);
        }
        if !matches!(
            op,
            Builtin::SetLen | Builtin::SetIsEmpty | Builtin::SetClear
        ) {
            let keys = if args.get(1).is_some_and(|k| self.key_needs_scan(k)) {
                set.snapshot()
            } else {
                Vec::new()
            };
            self.canonicalise_key(fiber, &keys, args, span)?;
        }
        Ok(match op {
            Builtin::SetLen => Value::Int(set.len() as i64),
            Builtin::SetIsEmpty => Value::Bool(set.is_empty()),
            Builtin::SetContains => Value::Bool(args.get(1).is_some_and(|x| set.contains(x))),
            Builtin::SetAdd => match set.add(take(args, 1)) {
                Ok((_, spare)) => {
                    if let Some(spare) = spare {
                        self.release(spare);
                    }
                    Value::Unit
                }
                Err(rejected) => {
                    self.release(rejected.args);
                    return Err(self.violation(fiber, span, rejected.violation));
                }
            },
            Builtin::SetRemove => {
                let Some(item) = args.get(1) else {
                    return Err(self.internal(fiber, span, "ill-typed built-in call"));
                };
                match set.remove(item) {
                    Ok(Some(old)) => {
                        self.release(old);
                        Value::Bool(true)
                    }
                    Ok(None) => Value::Bool(false),
                    Err(v) => return Err(self.violation(fiber, span, v)),
                }
            }
            Builtin::SetClear => match set.clear() {
                Ok(items) => {
                    self.release_all(items);
                    Value::Unit
                }
                Err(v) => return Err(self.violation(fiber, span, v)),
            },
            _ => return Err(self.internal(fiber, span, "ill-typed built-in call")),
        })
    }

    /// Whether `item` is in the set whose elements are `items`: by the user-written `Eq` of
    /// the element type when `scan` (some element may have one), else by structure.
    fn set_has(
        &mut self,
        fiber: &mut Self::Fiber,
        set: &SetObj,
        items: &[Value],
        item: &Value,
        scan: bool,
        span: Span,
    ) -> Eval<bool> {
        if !scan {
            return Ok(set.contains(item));
        }
        self.core_mut().key_scans += 1;
        for x in items {
            // One step per comparison actually made: a user `Eq` may do anything.
            self.charge(fiber, span, 1)?;
            if self.eq_deep(fiber, x, item, span)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `union`, `intersection`, `difference`, `symmetric_difference` (new sets: the elements of
    /// the receiver in its order, then those of `other`) and `is_subset`, `is_superset`,
    /// `is_disjoint`. Both sets are held while a user `Eq` may run.
    fn set_algebra(
        &mut self,
        fiber: &mut Self::Fiber,
        op: Builtin,
        set: &Rc<SetObj>,
        args: &mut [Value],
        span: Span,
    ) -> Eval {
        let Some(other) = args.get(1).and_then(set_of) else {
            return Err(self.internal(fiber, span, "ill-typed built-in call"));
        };
        self.charge(fiber, span, other.len())?;
        let (left, right) = (set.snapshot(), other.snapshot());
        let result = {
            let _hold_left = set.iter_hold();
            let _hold_right = other.iter_hold();
            self.set_algebra_inner(fiber, op, (set, &left), (&other, &right), span)
        };
        self.release_all(left);
        self.release_all(right);
        result
    }

    fn set_algebra_inner(
        &mut self,
        fiber: &mut Self::Fiber,
        op: Builtin,
        (lset, left): (&SetObj, &[Value]),
        (rset, right): (&SetObj, &[Value]),
        span: Span,
    ) -> Eval {
        // Only elements that may have a user `Eq` need the scan.
        let scan = left.iter().chain(right).any(|x| self.key_needs_scan(x));
        // Which elements of `side` are (not) in `other`.
        let pick = |this: &mut Self,
                    fiber: &mut Self::Fiber,
                    side: &[Value],
                    other: (&SetObj, &[Value]),
                    wanted: bool|
         -> Eval<Vec<Value>> {
            let mut out = Vec::new();
            for x in side {
                if this.set_has(fiber, other.0, other.1, x, scan, span)? == wanted {
                    out.push(x.clone());
                }
            }
            Ok(out)
        };
        let (l, r) = ((lset, left), (rset, right));
        let items = match op {
            Builtin::SetUnion => {
                let mut items = left.to_vec();
                items.extend(pick(self, fiber, right, l, false)?);
                items
            }
            Builtin::SetIntersection => pick(self, fiber, left, r, true)?,
            Builtin::SetDifference => pick(self, fiber, left, r, false)?,
            Builtin::SetSymmetricDifference => {
                let mut items = pick(self, fiber, left, r, false)?;
                items.extend(pick(self, fiber, right, l, false)?);
                items
            }
            Builtin::SetIsSubset => {
                return Ok(Value::Bool(pick(self, fiber, left, r, false)?.is_empty()));
            }
            Builtin::SetIsSuperset => {
                return Ok(Value::Bool(pick(self, fiber, right, l, false)?.is_empty()));
            }
            Builtin::SetIsDisjoint => {
                return Ok(Value::Bool(pick(self, fiber, left, r, true)?.is_empty()));
            }
            _ => return Err(self.internal(fiber, span, "ill-typed built-in call")),
        };
        let out = SetObj::new(OrderedMap::new());
        for item in items {
            let item = self.canonical_key(fiber, || out.snapshot(), item, span)?;
            if let Ok((_, Some(spare))) = out.add(item) {
                self.release(spare);
            }
        }
        Ok(Value::Set(out))
    }

    /// The `Show` text of a value, for panic messages.
    fn shown(&self, v: &Value) -> String {
        show(&self.core().types, v).into_owned()
    }
}

impl<E: Engine> Builtins for E {}
