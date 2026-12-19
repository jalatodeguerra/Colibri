//! Methods of the built-in types: `str`, `List`, `Map`, `Set`, and `clone` on everything.
//!
//! Each method is described by a signature built from the receiver's type arguments, so the
//! ordinary argument checking and inference apply: `let v = []; v.push(1)` binds the element
//! type of `v` through the parameter of `push`. User generics will reuse the same path.

use colibri_syntax::ast;
use colibri_syntax::{Diagnostic, Span};

use crate::body::FnCtx;
use crate::call::Receiver;
use crate::checker::ParamInfo;
use crate::hir::{self, Builtin, Callee, Expr};
use crate::modules::BASE;
use crate::optres::{
    CHANNEL_METHODS, COGROUP_METHODS, COROUTINE_METHODS, ERROR_METHODS, MUTEX_METHODS,
    OPTION_METHODS, RESULT_METHODS, SHARED_METHODS, SIGNAL_METHODS, TASK_METHODS, channel_sig,
    cogroup_sig, coroutine_sig, error_sig, mutex_sig, option_sig, result_sig, shared_sig,
    signal_sig, task_sig,
};
use crate::suggest;
use crate::types::{
    ATOMIC_TYPE, BUFFER_SLOT_TYPE, BUFFER_TYPE, BYTES_BUILDER_TYPE, CHANNEL_TYPE, COGROUP_TYPE,
    COROUTINE_TYPE, ERROR_TYPE, ITER, IntTy, MUTEX_TYPE, PARAM_VALUES_TYPE, RESULT_TYPE, RING_TYPE,
    SHARED_TYPE, SIGNAL_TYPE, SLICE_MUT_TYPE, SLICE_TYPE, STR_BUILDER_TYPE, TASK_TYPE, Ty,
};

/// What a method needs of the element type beyond its signature.
#[derive(Clone)]
pub(crate) enum Need {
    Nothing,
    /// `==` on the element (`contains`, `index_of`).
    Eq(Ty),
    /// `<` on the element (`sort`, `min`, `max`, and the key of `sort_by_key`).
    Ord(Ty),
    /// A number (`sum`).
    Number(Ty),
    /// Strings (`join`).
    Text(Ty),
    /// `Option.flatten` when the inner type is an inference variable.
    OptionFlatten {
        inner: Ty,
        out: Ty,
    },
    /// `Result.flatten`: `ok_ty` must be `Result[T, E]` with matching error type `E`.
    ResultFlatten {
        ok_ty: Ty,
        inner_e: Option<Ty>,
        outer_e: Ty,
        out_t: Ty,
    },
}

/// A method of a built-in type with its types filled in for one receiver.
pub(crate) struct Sig {
    pub op: Builtin,
    pub params: Vec<(&'static str, Ty)>,
    pub ret: Ty,
    pub(crate) need: Need,
}

pub(crate) fn sig(op: Builtin, params: Vec<(&'static str, Ty)>, ret: Ty) -> Sig {
    Sig {
        op,
        params,
        ret,
        need: Need::Nothing,
    }
}

/// The value of a parameter of a built-in method that may be left out: written as the source of
/// the default (a literal), as for a parameter of a function that has one.
fn builtin_default(op: Builtin, param: &str) -> Option<&'static ast::Expr> {
    match (op, param) {
        // `s.truncate_width(width)` ends a cut text in "…" (U+2026), one column wide.
        (Builtin::StrTruncateWidth, "ellipsis") => Some(ellipsis()),
        _ => None,
    }
}

static ELLIPSIS: std::sync::OnceLock<ast::Expr> = std::sync::OnceLock::new();

fn ellipsis() -> &'static ast::Expr {
    ELLIPSIS.get_or_init(|| ast::Expr {
        id: ast::NodeId(u32::MAX),
        span: colibri_syntax::Span::new(colibri_syntax::FileId(0), 0, 0),
        kind: ast::ExprKind::Str(vec![ast::StrSeg::Lit("\u{2026}".to_string())]),
    })
}

/// Builds the default values of built-in parameters now (see `prelude::prime_globals`).
pub(crate) fn prime_defaults() {
    let _ = ellipsis();
}

/// Whether [`prime_defaults`] (or a use) built them.
pub(crate) fn defaults_are_primed() -> bool {
    ELLIPSIS.get().is_some()
}

pub(crate) fn optional(t: Ty) -> Ty {
    Ty::Option(Box::new(t))
}

pub(crate) fn func(params: Vec<Ty>, ret: Ty) -> Ty {
    Ty::Fn(params, Box::new(ret))
}

/// `Iter[t]`: what `iter()`, `chars()` and friends give.
pub(crate) fn iter_of(t: Ty) -> Ty {
    Ty::Dyn(ITER, vec![t])
}

/// Makes a fresh type for a method's own type parameter (`map[U]`).
pub(crate) type Fresh<'a> = &'a mut dyn FnMut() -> Ty;

const STR_METHODS: &[&str] = &[
    "trim_start",
    "trim_end",
    "trim_matches",
    "trim_start_matches",
    "trim_end_matches",
    "strip_prefix",
    "strip_suffix",
    "repeat",
    "lines",
    "len",
    "is_empty",
    "chars",
    "bytes",
    "contains",
    "starts_with",
    "ends_with",
    "split",
    "trim",
    "to_upper",
    "to_lower",
    "replace",
    "find",
    "rfind",
    "find_from",
    "is_char_boundary",
    "get",
    "is_ascii",
    "char_count",
    "split_once",
    "rsplit_once",
    "pad_left",
    "pad_right",
    "pad_left_with",
    "pad_right_with",
    "display_width",
    "graphemes",
    "strip_ansi",
    "truncate_width",
    "to_bytes",
    "clone",
];
const BYTES_METHODS: &[&str] = &[
    "len",
    "is_empty",
    "get",
    "slice",
    "iter",
    "enumerate",
    "to_list",
    "to_str",
    "to_str_lossy",
    "starts_with",
    "ends_with",
    "find",
    "rfind",
    "find_from",
    "contains",
    "u16_le",
    "u32_le",
    "u64_le",
    "i32_le",
    "i64_le",
    "f32_le",
    "f64_le",
    "clone",
];
const BYTES_BUILDER_METHODS: &[&str] = &[
    "push",
    "push_bytes",
    "push_str",
    "len",
    "is_empty",
    "clear",
    "to_bytes",
    "push_u16_le",
    "push_u32_le",
    "push_u64_le",
    "push_i32_le",
    "push_i64_le",
    "push_f32_le",
    "push_f64_le",
    "clone",
];
const LIST_METHODS: &[&str] = &[
    "len",
    "is_empty",
    "push",
    "pop",
    "insert",
    "remove",
    "clear",
    "contains",
    "index_of",
    "first",
    "last",
    "reverse",
    "extend",
    "get",
    "iter",
    "enumerate",
    "map",
    "filter",
    "retain",
    "any",
    "all",
    "find",
    "find_index",
    "fold",
    "for_each",
    "sort",
    "sort_by",
    "sort_by_key",
    "min",
    "max",
    "sum",
    "join",
    "zip",
    "flat_map",
    "filter_map",
    "try_map",
    "sorted",
    "sorted_by",
    "sorted_by_key",
    "dedup",
    "chunks",
    "windows",
    "clone",
];
const MAP_METHODS: &[&str] = &[
    "len",
    "is_empty",
    "get",
    "get_or",
    "contains_key",
    "insert",
    "remove",
    "keys",
    "values",
    "entries",
    "clear",
    "extend",
    "update",
    "iter",
    "enumerate",
    "clone",
];
const SET_METHODS: &[&str] = &[
    "len",
    "is_empty",
    "add",
    "remove",
    "contains",
    "clear",
    "union",
    "intersection",
    "difference",
    "symmetric_difference",
    "is_subset",
    "is_superset",
    "is_disjoint",
    "iter",
    "enumerate",
    "clone",
];
const STR_BUILDER_METHODS: &[&str] = &[
    "push",
    "push_char",
    "write",
    "len",
    "is_empty",
    "clear",
    "to_str",
    "clone",
];
const RANGE_METHODS: &[&str] = &[
    "contains",
    "len",
    "is_empty",
    "iter",
    "rev",
    "to_list",
    "enumerate",
    "clone",
    // The methods of `Iter[int]`, which a range calls on `r.iter()`.
    "count",
    "any",
    "all",
    "find",
    "fold",
    "map",
    "filter",
    "take",
    "zip",
    "skip",
    "chain",
    "flat_map",
    "take_while",
    "skip_while",
    "for_each",
    "last",
    "sum",
    "min",
    "max",
];

/// Whether a range has the method itself, not through `r.iter()`.
pub(crate) fn range_has_own_method(name: &str) -> bool {
    range_sig(name).is_some()
}

/// A method of a range: its own, or one of `Iter[int]` (a call on the range acts on `r.iter()`).
fn range_or_iter_sig(name: &str, fresh: Fresh<'_>) -> Option<Sig> {
    range_sig(name).or_else(|| iter_sig(&Ty::INT, name, fresh).filter(|_| name != "join"))
}

fn str_sig(name: &str) -> Option<Sig> {
    let text = Ty::Str;
    Some(match name {
        "len" => sig(Builtin::StrLen, vec![], Ty::INT),
        "is_empty" => sig(Builtin::StrIsEmpty, vec![], Ty::Bool),
        "chars" => sig(Builtin::StrChars, vec![], iter_of(Ty::Char)),
        "bytes" => sig(Builtin::StrBytes, vec![], iter_of(Ty::INT)),
        "contains" => sig(Builtin::StrContains, vec![("sub", text)], Ty::Bool),
        "starts_with" => sig(Builtin::StrStartsWith, vec![("prefix", text)], Ty::Bool),
        "ends_with" => sig(Builtin::StrEndsWith, vec![("suffix", text)], Ty::Bool),
        "split" => sig(
            Builtin::StrSplit,
            vec![("sep", text)],
            Ty::List(Box::new(Ty::Str)),
        ),
        "trim" => sig(Builtin::StrTrim, vec![], Ty::Str),
        "trim_start" => sig(Builtin::StrTrimStart, vec![], Ty::Str),
        "trim_end" => sig(Builtin::StrTrimEnd, vec![], Ty::Str),
        "trim_matches" => sig(Builtin::StrTrimMatches, vec![("chars", text)], Ty::Str),
        "trim_start_matches" => sig(Builtin::StrTrimStartMatches, vec![("chars", text)], Ty::Str),
        "trim_end_matches" => sig(Builtin::StrTrimEndMatches, vec![("chars", text)], Ty::Str),
        "strip_prefix" => sig(
            Builtin::StrStripPrefix,
            vec![("prefix", text)],
            optional(Ty::Str),
        ),
        "strip_suffix" => sig(
            Builtin::StrStripSuffix,
            vec![("suffix", text)],
            optional(Ty::Str),
        ),
        "repeat" => sig(Builtin::StrRepeat, vec![("times", Ty::INT)], Ty::Str),
        "lines" => sig(Builtin::StrLines, vec![], Ty::List(Box::new(Ty::Str))),
        "to_upper" => sig(Builtin::StrToUpper, vec![], Ty::Str),
        "to_lower" => sig(Builtin::StrToLower, vec![], Ty::Str),
        "replace" => sig(
            Builtin::StrReplace,
            vec![("from", Ty::Str), ("to", Ty::Str)],
            Ty::Str,
        ),
        "find" => sig(Builtin::StrFind, vec![("sub", text)], optional(Ty::INT)),
        "rfind" => sig(Builtin::StrRFind, vec![("sub", text)], optional(Ty::INT)),
        "find_from" => sig(
            Builtin::StrFindFrom,
            vec![("sub", text), ("start", Ty::INT)],
            optional(Ty::INT),
        ),
        "is_char_boundary" => sig(
            Builtin::StrIsCharBoundary,
            vec![("index", Ty::INT)],
            Ty::Bool,
        ),
        "get" => sig(
            Builtin::StrGet,
            vec![("range", Ty::Range(Box::new(Ty::INT)))],
            optional(Ty::Str),
        ),
        "is_ascii" => sig(Builtin::StrIsAscii, vec![], Ty::Bool),
        "char_count" => sig(Builtin::StrCharCount, vec![], Ty::INT),
        "split_once" => sig(
            Builtin::StrSplitOnce,
            vec![("sep", text)],
            optional(Ty::Tuple(vec![Ty::Str, Ty::Str])),
        ),
        "rsplit_once" => sig(
            Builtin::StrRSplitOnce,
            vec![("sep", text)],
            optional(Ty::Tuple(vec![Ty::Str, Ty::Str])),
        ),
        "pad_left" => sig(Builtin::StrPadLeft, vec![("width", Ty::INT)], Ty::Str),
        "pad_right" => sig(Builtin::StrPadRight, vec![("width", Ty::INT)], Ty::Str),
        "pad_left_with" => sig(
            Builtin::StrPadLeft,
            vec![("width", Ty::INT), ("fill", Ty::Char)],
            Ty::Str,
        ),
        "pad_right_with" => sig(
            Builtin::StrPadRight,
            vec![("width", Ty::INT), ("fill", Ty::Char)],
            Ty::Str,
        ),
        "display_width" => sig(Builtin::StrDisplayWidth, vec![], Ty::INT),
        "graphemes" => sig(Builtin::StrGraphemes, vec![], Ty::List(Box::new(Ty::Str))),
        "strip_ansi" => sig(Builtin::StrStripAnsi, vec![], Ty::Str),
        "truncate_width" => sig(
            Builtin::StrTruncateWidth,
            vec![("width", Ty::INT), ("ellipsis", Ty::Str)],
            Ty::Str,
        ),
        "to_bytes" => sig(Builtin::StrToBytes, vec![], Ty::Bytes),
        _ => return None,
    })
}

pub(crate) const CHAR_METHODS: &[&str] = &[
    "is_digit",
    "is_numeric",
    "is_alphabetic",
    "is_alphanumeric",
    "is_whitespace",
    "is_uppercase",
    "is_lowercase",
    "is_ascii",
    "to_upper",
    "to_lower",
];

/// What a mistyped method of a `char` is matched against: its methods and `to_str`, which the
/// checker handles itself (like `show`) for the scalars.
const CHAR_HINT_METHODS: &[&str] = &[
    "is_digit",
    "is_numeric",
    "is_alphabetic",
    "is_alphanumeric",
    "is_whitespace",
    "is_uppercase",
    "is_lowercase",
    "is_ascii",
    "to_upper",
    "to_lower",
    "to_str",
];

fn char_sig(name: &str) -> Option<Sig> {
    let (op, ret) = match name {
        "is_digit" => (Builtin::CharIsDigit, Ty::Bool),
        "is_numeric" => (Builtin::CharIsNumeric, Ty::Bool),
        "is_alphabetic" => (Builtin::CharIsAlphabetic, Ty::Bool),
        "is_alphanumeric" => (Builtin::CharIsAlphanumeric, Ty::Bool),
        "is_whitespace" => (Builtin::CharIsWhitespace, Ty::Bool),
        "is_uppercase" => (Builtin::CharIsUppercase, Ty::Bool),
        "is_lowercase" => (Builtin::CharIsLowercase, Ty::Bool),
        "is_ascii" => (Builtin::CharIsAscii, Ty::Bool),
        "to_upper" => (Builtin::CharToUpper, Ty::Str),
        "to_lower" => (Builtin::CharToLower, Ty::Str),
        _ => return None,
    };
    Some(sig(op, vec![], ret))
}

/// The methods of an `Iter[T]` beyond `next` and `enumerate`. `to_list`, `count`, `any`, `all`,
/// `find` and `fold` consume the iterator; `map`, `filter` and `take` are lazy and make a new
/// iterator over it.
pub(crate) const ITER_METHODS: &[&str] = &[
    "to_list",
    "count",
    "any",
    "all",
    "find",
    "fold",
    "map",
    "filter",
    "take",
    "enumerate",
    "zip",
    "skip",
    "chain",
    "flat_map",
    "take_while",
    "skip_while",
    "for_each",
    "last",
    "sum",
    "min",
    "max",
    "join",
];

fn iter_sig(elem: &Ty, name: &str, fresh: Fresh<'_>) -> Option<Sig> {
    let t = elem.clone();
    let pred = || func(vec![t.clone()], Ty::Bool);
    Some(match name {
        "to_list" => sig(Builtin::IterToList, vec![], Ty::List(Box::new(t.clone()))),
        "count" => sig(Builtin::IterCount, vec![], Ty::INT),
        "any" => sig(Builtin::IterAny, vec![("f", pred())], Ty::Bool),
        "all" => sig(Builtin::IterAll, vec![("f", pred())], Ty::Bool),
        "find" => sig(Builtin::IterFind, vec![("f", pred())], optional(t.clone())),
        "filter" => sig(Builtin::IterFilter, vec![("f", pred())], iter_of(t.clone())),
        "take" => sig(Builtin::IterTake, vec![("n", Ty::INT)], iter_of(t.clone())),
        "skip" => sig(Builtin::IterSkip, vec![("n", Ty::INT)], iter_of(t.clone())),
        "take_while" => sig(
            Builtin::IterTakeWhile,
            vec![("f", pred())],
            iter_of(t.clone()),
        ),
        "skip_while" => sig(
            Builtin::IterSkipWhile,
            vec![("f", pred())],
            iter_of(t.clone()),
        ),
        "chain" => sig(
            Builtin::IterChain,
            vec![("other", iter_of(t.clone()))],
            iter_of(t.clone()),
        ),
        "zip" => {
            let u = fresh();
            sig(
                Builtin::IterZip,
                vec![("other", iter_of(u.clone()))],
                iter_of(Ty::Tuple(vec![t.clone(), u])),
            )
        }
        "flat_map" => {
            let u = fresh();
            sig(
                Builtin::IterFlatMap,
                vec![("f", func(vec![t.clone()], iter_of(u.clone())))],
                iter_of(u),
            )
        }
        "for_each" => sig(
            Builtin::IterForEach,
            vec![("f", func(vec![t.clone()], Ty::Unit))],
            Ty::Unit,
        ),
        "last" => sig(Builtin::IterLast, vec![], optional(t.clone())),
        "min" => Sig {
            need: Need::Ord(t.clone()),
            ..sig(Builtin::IterMin, vec![], optional(t.clone()))
        },
        "max" => Sig {
            need: Need::Ord(t.clone()),
            ..sig(Builtin::IterMax, vec![], optional(t.clone()))
        },
        "sum" => Sig {
            need: Need::Number(t.clone()),
            ..sig(Builtin::IterSum, vec![], t.clone())
        },
        "join" => Sig {
            need: Need::Text(t.clone()),
            ..sig(Builtin::IterJoin, vec![("sep", Ty::Str)], Ty::Str)
        },
        "map" => {
            let u = fresh();
            sig(
                Builtin::IterMap,
                vec![("f", func(vec![t.clone()], u.clone()))],
                iter_of(u),
            )
        }
        "fold" => {
            let u = fresh();
            sig(
                Builtin::IterFold,
                vec![
                    ("init", u.clone()),
                    ("f", func(vec![u.clone(), t.clone()], u.clone())),
                ],
                u,
            )
        }
        _ => return None,
    })
}

/// The type of one byte.
pub(crate) const BYTE: Ty = Ty::Int(IntTy::U8);

fn bytes_sig(name: &str) -> Option<Sig> {
    let bytes = Ty::Bytes;
    Some(match name {
        "len" => sig(Builtin::BytesLen, vec![], Ty::INT),
        "is_empty" => sig(Builtin::BytesIsEmpty, vec![], Ty::Bool),
        "get" => sig(Builtin::BytesGet, vec![("index", Ty::INT)], optional(BYTE)),
        "slice" => sig(
            Builtin::BytesSliceOf,
            vec![("start", Ty::INT), ("end", Ty::INT)],
            Ty::Bytes,
        ),
        "iter" => sig(Builtin::Iter, vec![], iter_of(BYTE)),
        "to_list" => sig(Builtin::BytesToList, vec![], Ty::List(Box::new(BYTE))),
        "to_str" => sig(
            Builtin::BytesToStr,
            vec![],
            crate::optres::result_ty(Ty::Str, crate::optres::error_ty()),
        ),
        "to_str_lossy" => sig(Builtin::BytesToStrLossy, vec![], Ty::Str),
        "starts_with" => sig(Builtin::BytesStartsWith, vec![("prefix", bytes)], Ty::Bool),
        "ends_with" => sig(Builtin::BytesEndsWith, vec![("suffix", bytes)], Ty::Bool),
        "find" => sig(Builtin::BytesFind, vec![("sub", bytes)], optional(Ty::INT)),
        "rfind" => sig(Builtin::BytesRFind, vec![("sub", bytes)], optional(Ty::INT)),
        "find_from" => sig(
            Builtin::BytesFindFrom,
            vec![("sub", bytes), ("start", Ty::INT)],
            optional(Ty::INT),
        ),
        "contains" => sig(Builtin::BytesContains, vec![("sub", bytes)], Ty::Bool),
        "u16_le" => sig(
            Builtin::BytesU16Le,
            vec![("at", Ty::INT)],
            Ty::Int(IntTy::U16),
        ),
        "u32_le" => sig(
            Builtin::BytesU32Le,
            vec![("at", Ty::INT)],
            Ty::Int(IntTy::U32),
        ),
        "u64_le" => sig(
            Builtin::BytesU64Le,
            vec![("at", Ty::INT)],
            Ty::Int(IntTy::U64),
        ),
        "i32_le" => sig(
            Builtin::BytesI32Le,
            vec![("at", Ty::INT)],
            Ty::Int(IntTy::I32),
        ),
        "i64_le" => sig(
            Builtin::BytesI64Le,
            vec![("at", Ty::INT)],
            Ty::Int(IntTy::I64),
        ),
        "f32_le" => sig(Builtin::BytesF32Le, vec![("at", Ty::INT)], Ty::F32),
        "f64_le" => sig(Builtin::BytesF64Le, vec![("at", Ty::INT)], Ty::Float),
        _ => return None,
    })
}

fn bytes_builder_sig(name: &str) -> Option<Sig> {
    Some(match name {
        "push" => sig(Builtin::BytesBuilderPush, vec![("byte", BYTE)], Ty::Unit),
        "push_bytes" => sig(
            Builtin::BytesBuilderPushBytes,
            vec![("bytes", Ty::Bytes)],
            Ty::Unit,
        ),
        "push_str" => sig(Builtin::BytesBuilderPushStr, vec![("s", Ty::Str)], Ty::Unit),
        "len" => sig(Builtin::BytesBuilderLen, vec![], Ty::INT),
        "is_empty" => sig(Builtin::BytesBuilderIsEmpty, vec![], Ty::Bool),
        "clear" => sig(Builtin::BytesBuilderClear, vec![], Ty::Unit),
        "to_bytes" => sig(Builtin::BytesBuilderToBytes, vec![], Ty::Bytes),
        "push_u16_le" => sig(
            Builtin::BytesBuilderPushU16Le,
            vec![("v", Ty::Int(IntTy::U16))],
            Ty::Unit,
        ),
        "push_u32_le" => sig(
            Builtin::BytesBuilderPushU32Le,
            vec![("v", Ty::Int(IntTy::U32))],
            Ty::Unit,
        ),
        "push_u64_le" => sig(
            Builtin::BytesBuilderPushU64Le,
            vec![("v", Ty::Int(IntTy::U64))],
            Ty::Unit,
        ),
        "push_i32_le" => sig(
            Builtin::BytesBuilderPushI32Le,
            vec![("v", Ty::Int(IntTy::I32))],
            Ty::Unit,
        ),
        "push_i64_le" => sig(
            Builtin::BytesBuilderPushI64Le,
            vec![("v", Ty::Int(IntTy::I64))],
            Ty::Unit,
        ),
        "push_f32_le" => sig(
            Builtin::BytesBuilderPushF32Le,
            vec![("v", Ty::F32)],
            Ty::Unit,
        ),
        "push_f64_le" => sig(
            Builtin::BytesBuilderPushF64Le,
            vec![("v", Ty::Float)],
            Ty::Unit,
        ),
        _ => return None,
    })
}

/// The methods of a `Slice[T]`: it only reads.
const SLICE_METHODS: &[&str] = &["len"];

/// The methods of a `Buffer[T]` and a `SliceMut[T]`.
const BUFFER_METHODS: &[&str] = &[
    "len",
    "fill",
    "copy_from",
    "scale",
    "add_from",
    "scale_from",
];

/// The signature of a method of `Buffer[T]` (real-time design §3.1). `scale`, `add_from` and
/// `scale_from` take a `float` factor, and only buffers of `f32` and `float` have them (the call
/// checker says so).
fn buffer_sig(t: &Ty, name: &str) -> Option<Sig> {
    // The source of a copy may be any of the three (`Buffer` and `SliceMut` convert to `Slice`).
    let this = Ty::Adt(crate::types::SLICE_TYPE, vec![t.clone()]);
    Some(match name {
        "len" => sig(Builtin::BufLen, vec![], Ty::INT),
        "fill" => sig(Builtin::BufFill, vec![("value", t.clone())], Ty::Unit),
        "copy_from" => sig(Builtin::BufCopyFrom, vec![("src", this)], Ty::Unit),
        "scale" => sig(Builtin::BufScale, vec![("k", Ty::Float)], Ty::Unit),
        "add_from" => sig(
            Builtin::BufAddFrom,
            vec![("src", this), ("k", Ty::Float)],
            Ty::Unit,
        ),
        "scale_from" => sig(
            Builtin::BufScaleFrom,
            vec![("src", this), ("k", Ty::Float)],
            Ty::Unit,
        ),
        _ => return None,
    })
}

/// The methods of an `Atomic[bool]`, `Atomic[int]` and `Atomic[float]`: `fetch_add` is the integer's,
/// `compare_exchange` the integer's and the bool's.
const ATOMIC_METHODS_BOOL: &[&str] = &["load", "store", "swap", "compare_exchange"];
const ATOMIC_METHODS_INT: &[&str] = &["load", "store", "swap", "fetch_add", "compare_exchange"];
const ATOMIC_METHODS_FLOAT: &[&str] = &["load", "store", "swap"];

fn atomic_methods(t: &Ty) -> &'static [&'static str] {
    match t {
        Ty::Bool => ATOMIC_METHODS_BOOL,
        Ty::Int(IntTy::I64) => ATOMIC_METHODS_INT,
        _ => ATOMIC_METHODS_FLOAT,
    }
}

/// The signature of a method of `Atomic[T]` (real-time design 8.4). The orderings are fixed (load
/// acquire, store release, the rest acquire-release) and not a parameter.
fn atomic_sig(t: &Ty, name: &str) -> Option<Sig> {
    if !atomic_methods(t).contains(&name) {
        return None;
    }
    Some(match name {
        "load" => sig(Builtin::AtomicLoad, vec![], t.clone()),
        "store" => sig(Builtin::AtomicStore, vec![("value", t.clone())], Ty::Unit),
        "swap" => sig(Builtin::AtomicSwap, vec![("value", t.clone())], t.clone()),
        "fetch_add" => sig(Builtin::AtomicFetchAdd, vec![("delta", Ty::INT)], Ty::INT),
        "compare_exchange" => sig(
            Builtin::AtomicCompareExchange,
            vec![("expected", t.clone()), ("new", t.clone())],
            Ty::Bool,
        ),
        _ => return None,
    })
}

/// The methods of a `ParamValues`.
const PARAM_VALUES_METHODS: &[&str] = &["get", "set", "len"];

/// The signature of a method of `ParamValues` (real-time design 8.4): parameters are numbered
/// from 0, and an id outside the table panics.
fn param_values_sig(name: &str) -> Option<Sig> {
    Some(match name {
        "get" => sig(Builtin::ParamsGet, vec![("id", Ty::INT)], Ty::Float),
        "set" => sig(
            Builtin::ParamsSet,
            vec![("id", Ty::INT), ("value", Ty::Float)],
            Ty::Unit,
        ),
        "len" => sig(Builtin::ParamsLen, vec![], Ty::INT),
        _ => return None,
    })
}

/// The methods of a `Ring[T]` of scalars (`try_pop_or`) and of a class (`try_pop_into`).
const RING_METHODS_SCALAR: &[&str] = &["try_push_from", "try_pop_or"];
const RING_METHODS_CLASS: &[&str] = &["try_push_from", "try_pop_into"];

fn ring_methods(t: &Ty) -> &'static [&'static str] {
    if matches!(t, Ty::Adt(..)) {
        RING_METHODS_CLASS
    } else {
        RING_METHODS_SCALAR
    }
}

/// The signature of a method of `Ring[T]` (real-time design 8.4): `try_push_from(x)` copies a
/// scalar or the fields of a class instance in, and says whether there was room; a class is
/// popped in place with `try_pop_into(x)`, a scalar comes back from `try_pop_or(default)`
/// (a scalar cannot be written through a parameter).
fn ring_sig(t: &Ty, name: &str) -> Option<Sig> {
    if !ring_methods(t).contains(&name) {
        return None;
    }
    Some(match name {
        "try_push_from" => sig(Builtin::RingPushFrom, vec![("x", t.clone())], Ty::Bool),
        "try_pop_into" => sig(Builtin::RingPopInto, vec![("x", t.clone())], Ty::Bool),
        "try_pop_or" => sig(Builtin::RingPopOr, vec![("default", t.clone())], t.clone()),
        _ => return None,
    })
}

/// The methods of a `BufferSlot[T]`: `publish` and `collect` are the main thread's, `latch`,
/// `current` and `swapped` the audio side's.
const BUFFER_SLOT_METHODS: &[&str] = &["publish", "collect", "latch", "current", "swapped"];

/// The signature of a method of `BufferSlot[T]` (real-time design 8.4).
fn buffer_slot_sig(t: &Ty, name: &str) -> Option<Sig> {
    Some(match name {
        "publish" => sig(
            Builtin::SlotPublish,
            vec![("buffer", Ty::Adt(BUFFER_TYPE, vec![t.clone()]))],
            Ty::Unit,
        ),
        "collect" => sig(Builtin::SlotCollect, vec![], Ty::INT),
        "latch" => sig(Builtin::SlotLatch, vec![], Ty::Bool),
        "current" => sig(
            Builtin::SlotCurrent,
            vec![],
            Ty::Adt(SLICE_TYPE, vec![t.clone()]),
        ),
        "swapped" => sig(Builtin::SlotSwapped, vec![], Ty::Bool),
        _ => return None,
    })
}

fn str_builder_sig(name: &str) -> Option<Sig> {
    Some(match name {
        "push" => sig(Builtin::StrBuilderPush, vec![("s", Ty::Str)], Ty::Unit),
        "push_char" => sig(Builtin::StrBuilderPushChar, vec![("c", Ty::Char)], Ty::Unit),
        "len" => sig(Builtin::StrBuilderLen, vec![], Ty::INT),
        "is_empty" => sig(Builtin::StrBuilderIsEmpty, vec![], Ty::Bool),
        "clear" => sig(Builtin::StrBuilderClear, vec![], Ty::Unit),
        "to_str" => sig(Builtin::StrBuilderToStr, vec![], Ty::Str),
        _ => return None,
    })
}

fn range_sig(name: &str) -> Option<Sig> {
    Some(match name {
        "contains" => sig(Builtin::RangeContains, vec![("value", Ty::INT)], Ty::Bool),
        "len" => sig(Builtin::RangeLen, vec![], Ty::INT),
        "is_empty" => sig(Builtin::RangeIsEmpty, vec![], Ty::Bool),
        "iter" => sig(Builtin::Iter, vec![], iter_of(Ty::INT)),
        "rev" => sig(Builtin::RangeRev, vec![], iter_of(Ty::INT)),
        "to_list" => sig(Builtin::RangeToList, vec![], Ty::List(Box::new(Ty::INT))),
        _ => return None,
    })
}

fn list_sig(elem: &Ty, name: &str, fresh: Fresh<'_>) -> Option<Sig> {
    let t = elem.clone();
    let list = Ty::List(Box::new(t.clone()));
    let ordered = |op, params, ret| Sig {
        need: Need::Ord(t.clone()),
        ..sig(op, params, ret)
    };
    Some(match name {
        "iter" => sig(Builtin::Iter, vec![], iter_of(t)),
        "map" => {
            let u = fresh();
            sig(
                Builtin::ListMap,
                vec![("f", func(vec![t], u.clone()))],
                Ty::List(Box::new(u)),
            )
        }
        "filter" => sig(
            Builtin::ListFilter,
            vec![("f", func(vec![t], Ty::Bool))],
            list,
        ),
        "retain" => sig(
            Builtin::ListRetain,
            vec![("f", func(vec![t], Ty::Bool))],
            Ty::Unit,
        ),
        "any" => sig(
            Builtin::ListAny,
            vec![("f", func(vec![t], Ty::Bool))],
            Ty::Bool,
        ),
        "all" => sig(
            Builtin::ListAll,
            vec![("f", func(vec![t], Ty::Bool))],
            Ty::Bool,
        ),
        "find" => sig(
            Builtin::ListFind,
            vec![("f", func(vec![t.clone()], Ty::Bool))],
            optional(t),
        ),
        "find_index" => sig(
            Builtin::ListFindIndex,
            vec![("f", func(vec![t], Ty::Bool))],
            optional(Ty::INT),
        ),
        "fold" => {
            let u = fresh();
            sig(
                Builtin::ListFold,
                vec![
                    ("init", u.clone()),
                    ("f", func(vec![u.clone(), t], u.clone())),
                ],
                u,
            )
        }
        "for_each" => sig(
            Builtin::ListForEach,
            vec![("f", func(vec![t], Ty::Unit))],
            Ty::Unit,
        ),
        "sort" => ordered(Builtin::ListSort, vec![], Ty::Unit),
        "sort_by" => sig(
            Builtin::ListSortBy,
            vec![("f", func(vec![t.clone(), t], Ty::INT))],
            Ty::Unit,
        ),
        "sort_by_key" => {
            let k = fresh();
            Sig {
                need: Need::Ord(k.clone()),
                ..sig(
                    Builtin::ListSortByKey,
                    vec![("f", func(vec![t], k))],
                    Ty::Unit,
                )
            }
        }
        "sorted" => ordered(Builtin::ListSorted, vec![], list),
        "sorted_by" => sig(
            Builtin::ListSortedBy,
            vec![("f", func(vec![t.clone(), t], Ty::INT))],
            list,
        ),
        "sorted_by_key" => {
            let k = fresh();
            Sig {
                need: Need::Ord(k.clone()),
                ..sig(
                    Builtin::ListSortedByKey,
                    vec![("f", func(vec![t], k))],
                    list,
                )
            }
        }
        "zip" => {
            let u = fresh();
            sig(
                Builtin::ListZip,
                vec![("other", Ty::List(Box::new(u.clone())))],
                Ty::List(Box::new(Ty::Tuple(vec![t, u]))),
            )
        }
        "flat_map" => {
            let u = fresh();
            sig(
                Builtin::ListFlatMap,
                vec![("f", func(vec![t], Ty::List(Box::new(u.clone()))))],
                Ty::List(Box::new(u)),
            )
        }
        "filter_map" => {
            let u = fresh();
            sig(
                Builtin::ListFilterMap,
                vec![("f", func(vec![t], optional(u.clone())))],
                Ty::List(Box::new(u)),
            )
        }
        "try_map" => {
            let u = fresh();
            let e = fresh();
            sig(
                Builtin::ListTryMap,
                vec![(
                    "f",
                    func(vec![t], crate::optres::result_ty(u.clone(), e.clone())),
                )],
                crate::optres::result_ty(Ty::List(Box::new(u)), e),
            )
        }
        // Only the prelude may call these (see `check_builtin_method`).
        "__guard" => sig(Builtin::ListGuardCheck, vec![], Ty::Unit),
        "__keep" => sig(
            Builtin::ListKeepMask,
            vec![("mask", Ty::List(Box::new(Ty::Bool)))],
            Ty::Unit,
        ),
        "__reorder" => sig(
            Builtin::ListSetOrder,
            vec![("order", Ty::List(Box::new(Ty::INT)))],
            Ty::Unit,
        ),
        "__pick" => sig(
            Builtin::ListPickOrder,
            vec![("order", Ty::List(Box::new(Ty::INT)))],
            list,
        ),
        "dedup" => Sig {
            need: Need::Eq(t.clone()),
            ..sig(Builtin::ListDedup, vec![], Ty::Unit)
        },
        "chunks" => sig(
            Builtin::ListChunks,
            vec![("size", Ty::INT)],
            Ty::List(Box::new(list)),
        ),
        "windows" => sig(
            Builtin::ListWindows,
            vec![("size", Ty::INT)],
            Ty::List(Box::new(list)),
        ),
        "min" => ordered(Builtin::ListMin, vec![], optional(t.clone())),
        "max" => ordered(Builtin::ListMax, vec![], optional(t.clone())),
        "sum" => Sig {
            need: Need::Number(t.clone()),
            ..sig(Builtin::ListSum, vec![], t)
        },
        "join" => Sig {
            need: Need::Text(t),
            ..sig(Builtin::ListJoin, vec![("sep", Ty::Str)], Ty::Str)
        },
        _ => return list_basic_sig(elem, name),
    })
}

fn list_basic_sig(elem: &Ty, name: &str) -> Option<Sig> {
    let t = elem.clone();
    let list = Ty::List(Box::new(t.clone()));
    Some(match name {
        "len" => sig(Builtin::ListLen, vec![], Ty::INT),
        "is_empty" => sig(Builtin::ListIsEmpty, vec![], Ty::Bool),
        "push" => sig(Builtin::ListPush, vec![("item", t)], Ty::Unit),
        "pop" => sig(Builtin::ListPop, vec![], optional(t)),
        "insert" => sig(
            Builtin::ListInsert,
            vec![("index", Ty::INT), ("item", t)],
            Ty::Unit,
        ),
        "remove" => sig(Builtin::ListRemove, vec![("index", Ty::INT)], t),
        "clear" => sig(Builtin::ListClear, vec![], Ty::Unit),
        "contains" => Sig {
            need: Need::Eq(t.clone()),
            ..sig(Builtin::ListContains, vec![("item", t)], Ty::Bool)
        },
        "index_of" => Sig {
            need: Need::Eq(t.clone()),
            ..sig(Builtin::ListIndexOf, vec![("item", t)], optional(Ty::INT))
        },
        "first" => sig(Builtin::ListFirst, vec![], optional(t)),
        "last" => sig(Builtin::ListLast, vec![], optional(t)),
        "reverse" => sig(Builtin::ListReverse, vec![], Ty::Unit),
        "extend" => sig(Builtin::ListExtend, vec![("other", list)], Ty::Unit),
        "get" => sig(Builtin::ListGet, vec![("index", Ty::INT)], optional(t)),
        _ => return None,
    })
}

fn map_sig(key: &Ty, value: &Ty, name: &str) -> Option<Sig> {
    let (k, v) = (key.clone(), value.clone());
    Some(match name {
        "len" => sig(Builtin::MapLen, vec![], Ty::INT),
        "is_empty" => sig(Builtin::MapIsEmpty, vec![], Ty::Bool),
        "get" => sig(Builtin::MapGet, vec![("key", k)], optional(v)),
        "get_or" => sig(
            Builtin::MapGetOr,
            vec![("key", k), ("default", v.clone())],
            v,
        ),
        "entries" => sig(
            Builtin::MapEntries,
            vec![],
            Ty::List(Box::new(Ty::Tuple(vec![k, v]))),
        ),
        "contains_key" => sig(Builtin::MapContainsKey, vec![("key", k)], Ty::Bool),
        "insert" => sig(Builtin::MapInsert, vec![("key", k), ("value", v)], Ty::Unit),
        "remove" => sig(Builtin::MapRemove, vec![("key", k)], optional(v)),
        "keys" => sig(Builtin::MapKeys, vec![], Ty::List(Box::new(k))),
        "values" => sig(Builtin::MapValues, vec![], Ty::List(Box::new(v))),
        "clear" => sig(Builtin::MapClear, vec![], Ty::Unit),
        "extend" => sig(
            Builtin::MapExtend,
            vec![("other", Ty::Map(Box::new(k.clone()), Box::new(v.clone())))],
            Ty::Unit,
        ),
        "update" => sig(
            Builtin::MapUpdate,
            vec![
                ("key", k),
                ("default", v.clone()),
                ("f", func(vec![v.clone()], v)),
            ],
            Ty::Unit,
        ),
        "iter" => sig(
            Builtin::Iter,
            vec![],
            iter_of(Ty::Tuple(vec![key.clone(), value.clone()])),
        ),
        _ => return None,
    })
}

fn set_sig(elem: &Ty, name: &str) -> Option<Sig> {
    let t = elem.clone();
    let set_ty = || Ty::Set(Box::new(elem.clone()));
    let set = set_ty();
    Some(match name {
        "len" => sig(Builtin::SetLen, vec![], Ty::INT),
        "is_empty" => sig(Builtin::SetIsEmpty, vec![], Ty::Bool),
        "add" => sig(Builtin::SetAdd, vec![("item", t)], Ty::Unit),
        "remove" => sig(Builtin::SetRemove, vec![("item", t)], Ty::Bool),
        "contains" => sig(Builtin::SetContains, vec![("item", t)], Ty::Bool),
        "clear" => sig(Builtin::SetClear, vec![], Ty::Unit),
        "union" => sig(Builtin::SetUnion, vec![("other", set)], set_ty()),
        "intersection" => sig(Builtin::SetIntersection, vec![("other", set)], set_ty()),
        "difference" => sig(Builtin::SetDifference, vec![("other", set)], set_ty()),
        "symmetric_difference" => sig(
            Builtin::SetSymmetricDifference,
            vec![("other", set)],
            set_ty(),
        ),
        "is_subset" => sig(Builtin::SetIsSubset, vec![("other", set)], Ty::Bool),
        "is_superset" => sig(Builtin::SetIsSuperset, vec![("other", set)], Ty::Bool),
        "is_disjoint" => sig(Builtin::SetIsDisjoint, vec![("other", set)], Ty::Bool),
        "iter" => sig(Builtin::Iter, vec![], iter_of(t)),
        _ => return None,
    })
}

/// Whether a built-in type has the method `name` (other than `clone`, which every type has).
pub(crate) fn builtin_method_exists(ty: &Ty, name: &str) -> bool {
    let mut fresh = || Ty::Error;
    match ty {
        Ty::Str => str_sig(name).is_some(),
        Ty::Char => char_sig(name).is_some(),
        Ty::Dyn(ITER, a) if a.len() == 1 => iter_sig(&a[0], name, &mut fresh).is_some(),
        Ty::Bytes => bytes_sig(name).is_some(),
        Ty::List(t) => list_sig(t, name, &mut fresh).is_some(),
        Ty::Map(k, v) => map_sig(k, v, name).is_some(),
        Ty::Set(t) => set_sig(t, name).is_some(),
        Ty::Range(_) => range_or_iter_sig(name, &mut fresh).is_some(),
        Ty::Option(t) => option_sig(t, name, &mut fresh).is_some(),
        Ty::Adt(RESULT_TYPE, a) if a.len() == 2 => {
            result_sig(&a[0], &a[1], name, &mut fresh).is_some()
        }
        Ty::Adt(ERROR_TYPE, _) => error_sig(name).is_some(),
        Ty::Adt(COROUTINE_TYPE, a) if a.len() == 1 => coroutine_sig(&a[0], name).is_some(),
        Ty::Adt(COGROUP_TYPE, _) => name == "go" || cogroup_sig(name).is_some(),
        Ty::Adt(SIGNAL_TYPE, _) => signal_sig(name).is_some(),
        Ty::Adt(TASK_TYPE, a) if a.len() == 1 => task_sig(&a[0], name).is_some(),
        Ty::Adt(CHANNEL_TYPE, a) if a.len() == 1 => channel_sig(&a[0], name).is_some(),
        Ty::Adt(SHARED_TYPE, a) if a.len() == 1 => shared_sig(&a[0], name).is_some(),
        Ty::Adt(MUTEX_TYPE, a) if a.len() == 1 => mutex_sig(&a[0], name, &mut fresh).is_some(),
        Ty::Adt(STR_BUILDER_TYPE, _) => name == "write" || str_builder_sig(name).is_some(),
        Ty::Adt(BYTES_BUILDER_TYPE, _) => bytes_builder_sig(name).is_some(),
        Ty::Adt(SLICE_TYPE, a) if a.len() == 1 => {
            SLICE_METHODS.contains(&name) && buffer_sig(&a[0], name).is_some()
        }
        Ty::Adt(BUFFER_TYPE | SLICE_MUT_TYPE, a) if a.len() == 1 => {
            buffer_sig(&a[0], name).is_some()
        }
        Ty::Adt(ATOMIC_TYPE, a) if a.len() == 1 => atomic_sig(&a[0], name).is_some(),
        Ty::Adt(PARAM_VALUES_TYPE, _) => param_values_sig(name).is_some(),
        Ty::Adt(RING_TYPE, a) if a.len() == 1 => ring_sig(&a[0], name).is_some(),
        Ty::Adt(BUFFER_SLOT_TYPE, a) if a.len() == 1 => buffer_slot_sig(&a[0], name).is_some(),
        _ => false,
    }
}

/// The methods of a built-in type with their signatures for this receiver, for editors. A
/// method's own type parameter is shown as `U`. `clone`, which every type has, is not listed.
pub(crate) fn builtin_methods(ty: &Ty) -> Vec<crate::members::MethodSig> {
    let mut count = 0u32;
    let mut fresh = || {
        count += 1;
        Ty::Param(crate::types::ParamId(u32::MAX - count), "U".into())
    };
    let rows: Vec<(&str, Option<Sig>)> = match ty {
        Ty::Str => STR_METHODS.iter().map(|n| (*n, str_sig(n))).collect(),
        Ty::Char => CHAR_METHODS.iter().map(|n| (*n, char_sig(n))).collect(),
        Ty::Dyn(ITER, a) if a.len() == 1 => ITER_METHODS
            .iter()
            .map(|n| (*n, iter_sig(&a[0], n, &mut fresh)))
            .collect(),
        Ty::Bytes => BYTES_METHODS.iter().map(|n| (*n, bytes_sig(n))).collect(),
        Ty::List(t) => LIST_METHODS
            .iter()
            .map(|n| (*n, list_sig(t, n, &mut fresh)))
            .collect(),
        Ty::Map(k, v) => MAP_METHODS.iter().map(|n| (*n, map_sig(k, v, n))).collect(),
        Ty::Set(t) => SET_METHODS.iter().map(|n| (*n, set_sig(t, n))).collect(),
        Ty::Range(_) => RANGE_METHODS
            .iter()
            .map(|n| (*n, range_or_iter_sig(n, &mut fresh)))
            .collect(),
        Ty::Option(t) => OPTION_METHODS
            .iter()
            .map(|n| (*n, option_sig(t, n, &mut fresh)))
            .collect(),
        Ty::Adt(RESULT_TYPE, a) if a.len() == 2 => RESULT_METHODS
            .iter()
            .map(|n| (*n, result_sig(&a[0], &a[1], n, &mut fresh)))
            .collect(),
        Ty::Adt(ERROR_TYPE, _) => ERROR_METHODS.iter().map(|n| (*n, error_sig(n))).collect(),
        Ty::Adt(COROUTINE_TYPE, a) if a.len() == 1 => COROUTINE_METHODS
            .iter()
            .map(|n| (*n, coroutine_sig(&a[0], n)))
            .collect(),
        Ty::Adt(COGROUP_TYPE, _) => COGROUP_METHODS
            .iter()
            .map(|n| (*n, cogroup_sig(n)))
            .collect(),
        Ty::Adt(SIGNAL_TYPE, _) => SIGNAL_METHODS.iter().map(|n| (*n, signal_sig(n))).collect(),
        Ty::Adt(TASK_TYPE, a) if a.len() == 1 => TASK_METHODS
            .iter()
            .map(|n| (*n, task_sig(&a[0], n)))
            .collect(),
        Ty::Adt(CHANNEL_TYPE, a) if a.len() == 1 => CHANNEL_METHODS
            .iter()
            .map(|n| (*n, channel_sig(&a[0], n)))
            .collect(),
        Ty::Adt(SHARED_TYPE, a) if a.len() == 1 => SHARED_METHODS
            .iter()
            .map(|n| (*n, shared_sig(&a[0], n)))
            .collect(),
        Ty::Adt(MUTEX_TYPE, a) if a.len() == 1 => MUTEX_METHODS
            .iter()
            .map(|n| (*n, mutex_sig(&a[0], n, &mut fresh)))
            .collect(),
        Ty::Adt(STR_BUILDER_TYPE, _) => STR_BUILDER_METHODS
            .iter()
            .map(|n| (*n, str_builder_sig(n)))
            .collect(),
        Ty::Adt(BYTES_BUILDER_TYPE, _) => BYTES_BUILDER_METHODS
            .iter()
            .map(|n| (*n, bytes_builder_sig(n)))
            .collect(),
        Ty::Adt(SLICE_TYPE, a) if a.len() == 1 => SLICE_METHODS
            .iter()
            .map(|n| (*n, buffer_sig(&a[0], n)))
            .collect(),
        Ty::Adt(BUFFER_TYPE | SLICE_MUT_TYPE, a) if a.len() == 1 => BUFFER_METHODS
            .iter()
            .map(|n| (*n, buffer_sig(&a[0], n)))
            .collect(),
        Ty::Adt(ATOMIC_TYPE, a) if a.len() == 1 => atomic_methods(&a[0])
            .iter()
            .map(|n| (*n, atomic_sig(&a[0], n)))
            .collect(),
        Ty::Adt(PARAM_VALUES_TYPE, _) => PARAM_VALUES_METHODS
            .iter()
            .map(|n| (*n, param_values_sig(n)))
            .collect(),
        Ty::Adt(RING_TYPE, a) if a.len() == 1 => ring_methods(&a[0])
            .iter()
            .map(|n| (*n, ring_sig(&a[0], n)))
            .collect(),
        Ty::Adt(BUFFER_SLOT_TYPE, a) if a.len() == 1 => BUFFER_SLOT_METHODS
            .iter()
            .map(|n| (*n, buffer_slot_sig(&a[0], n)))
            .collect(),
        _ => Vec::new(),
    };
    rows.into_iter()
        .filter_map(|(name, sig)| {
            let sig = sig?;
            Some(crate::members::MethodSig {
                name: name.to_string(),
                params: sig
                    .params
                    .iter()
                    .map(|(n, t)| (n.to_string(), t.clone()))
                    .collect(),
                ret: sig.ret,
            })
        })
        .collect()
}

impl FnCtx<'_, '_> {
    /// `recv.name(args)` where `recv` is not a user-defined type. `Err` gives the receiver back
    /// when its type has no built-in methods at all (the caller reports that).
    pub fn check_builtin_method(
        &mut self,
        recv: Expr,
        name: &ast::Ident,
        args: &[ast::Arg],
        span: Span,
    ) -> Result<Expr, Expr> {
        self.check_builtin_method_as(recv, name, args, span, None)
    }

    /// [`Self::check_builtin_method`], where `shown` is how a message names the receiver when
    /// it is not the type of `recv` (a range calling a method of its iterator).
    fn check_builtin_method_as(
        &mut self,
        recv: Expr,
        name: &ast::Ident,
        args: &[ast::Arg],
        span: Span,
        shown: Option<&str>,
    ) -> Result<Expr, Expr> {
        let (recv, recv_ty) = self.prepare_receiver(recv, &name.name);
        if name.name == "clone" {
            return Ok(self.check_clone(recv, args, span));
        }
        // `it.zip(other)` and `it.chain(other)` take anything iterable.
        if let Ty::Dyn(ITER, a) = &recv_ty
            && a.len() == 1
            && matches!(name.name.as_str(), "zip" | "chain")
        {
            let item = a[0].clone();
            return Ok(self.check_iter_pair(recv, item, name, args, span));
        }
        // `it.flat_map(f)` accepts `f` returning either `List[U]` or `Iter[U]`.
        if let Ty::Dyn(ITER, a) = &recv_ty
            && a.len() == 1
            && name.name == "flat_map"
        {
            let item = a[0].clone();
            return Ok(self.check_iter_flat_map(recv, item, args, span));
        }
        // A method of `Iter[int]` that a range does not have itself acts on `r.iter()`.
        if matches!(recv_ty, Ty::Range(_))
            && !name.name.starts_with("__")
            && range_sig(&name.name).is_none()
            && iter_sig(&Ty::INT, &name.name, &mut || Ty::Error).is_some()
            && name.name != "join"
        {
            let iter = self.builtin_call(Builtin::Iter, vec![recv], iter_of(Ty::INT), span);
            return self.check_builtin_method_as(iter, name, args, span, Some("Range[int]"));
        }
        let mut fresh = || self.infer.fresh(crate::infer::VarKind::General);
        let (sig, candidates) = match &recv_ty {
            Ty::Str => (str_sig(&name.name), STR_METHODS),
            Ty::Char => (char_sig(&name.name), CHAR_HINT_METHODS),
            Ty::Dyn(ITER, a) if a.len() == 1 => {
                (iter_sig(&a[0], &name.name, &mut fresh), ITER_METHODS)
            }
            Ty::Bytes => (bytes_sig(&name.name), BYTES_METHODS),
            Ty::List(t) => (list_sig(t, &name.name, &mut fresh), LIST_METHODS),
            Ty::Map(k, v) => (map_sig(k, v, &name.name), MAP_METHODS),
            Ty::Set(t) => (set_sig(t, &name.name), SET_METHODS),
            Ty::Range(_) => (range_or_iter_sig(&name.name, &mut fresh), RANGE_METHODS),
            Ty::Option(t) => (option_sig(t, &name.name, &mut fresh), OPTION_METHODS),
            Ty::Adt(RESULT_TYPE, a) if a.len() == 2 => (
                result_sig(&a[0], &a[1], &name.name, &mut fresh),
                RESULT_METHODS,
            ),
            Ty::Adt(ERROR_TYPE, _) => (error_sig(&name.name), ERROR_METHODS),
            Ty::Adt(COROUTINE_TYPE, a) if a.len() == 1 => {
                (coroutine_sig(&a[0], &name.name), COROUTINE_METHODS)
            }
            Ty::Adt(COGROUP_TYPE, _) => (cogroup_sig(&name.name), COGROUP_METHODS),
            Ty::Adt(SIGNAL_TYPE, _) => (signal_sig(&name.name), SIGNAL_METHODS),
            Ty::Adt(TASK_TYPE, a) if a.len() == 1 => (task_sig(&a[0], &name.name), TASK_METHODS),
            Ty::Adt(CHANNEL_TYPE, a) if a.len() == 1 => {
                (channel_sig(&a[0], &name.name), CHANNEL_METHODS)
            }
            Ty::Adt(SHARED_TYPE, a) if a.len() == 1 => {
                (shared_sig(&a[0], &name.name), SHARED_METHODS)
            }
            Ty::Adt(MUTEX_TYPE, a) if a.len() == 1 => {
                (mutex_sig(&a[0], &name.name, &mut fresh), MUTEX_METHODS)
            }
            Ty::Adt(STR_BUILDER_TYPE, _) => {
                if name.name == "write" {
                    return Ok(self.check_str_builder_write(recv, args, span));
                }
                (str_builder_sig(&name.name), STR_BUILDER_METHODS)
            }
            Ty::Adt(BYTES_BUILDER_TYPE, _) => {
                (bytes_builder_sig(&name.name), BYTES_BUILDER_METHODS)
            }
            Ty::Adt(SLICE_TYPE, a) if a.len() == 1 => {
                if BUFFER_METHODS.contains(&name.name.as_str())
                    && !SLICE_METHODS.contains(&name.name.as_str())
                {
                    self.check_args_loosely(args);
                    let shown = self.show(&recv_ty);
                    self.ck.report(
                        Diagnostic::error(
                            format!("`{}` writes, and a `{shown}` is read-only", name.name),
                            name.span,
                        )
                        .with_hint(
                            "a `Slice` only reads (the host may reuse an input buffer); take a `SliceMut[T]` to write, or write into a `Buffer[T]`",
                        ),
                    );
                    return Ok(self.error_expr(span));
                }
                (
                    buffer_sig(&a[0], &name.name)
                        .filter(|_| SLICE_METHODS.contains(&name.name.as_str())),
                    SLICE_METHODS,
                )
            }
            Ty::Adt(BUFFER_TYPE | SLICE_MUT_TYPE, a) if a.len() == 1 => {
                // The source of `copy_from`, `add_from` and `scale_from` is a `Slice[T]`.
                self.ck.slices_named = true;
                (buffer_sig(&a[0], &name.name), BUFFER_METHODS)
            }
            Ty::Adt(ATOMIC_TYPE, a) if a.len() == 1 => {
                (atomic_sig(&a[0], &name.name), atomic_methods(&a[0]))
            }
            Ty::Adt(PARAM_VALUES_TYPE, _) => (param_values_sig(&name.name), PARAM_VALUES_METHODS),
            Ty::Adt(RING_TYPE, a) if a.len() == 1 => {
                (ring_sig(&a[0], &name.name), ring_methods(&a[0]))
            }
            Ty::Adt(BUFFER_SLOT_TYPE, a) if a.len() == 1 => {
                // `current` gives a `Slice[T]`.
                self.ck.slices_named = true;
                (buffer_slot_sig(&a[0], &name.name), BUFFER_SLOT_METHODS)
            }
            _ => return Err(recv),
        };
        // The hidden helpers of the prelude are no methods of a program's lists.
        let sig =
            sig.filter(|_| !name.name.starts_with("__") || crate::prelude::in_prelude(name.span));
        let Some(sig) = sig else {
            if name.name == "enumerate" {
                return Ok(self.check_enumerate(recv, args, span));
            }
            self.check_args_loosely(args);
            let shown = self.show_defaulted(&recv_ty);
            let diag = Diagnostic::error(
                format!("`{shown}` has no method `{}`", name.name),
                name.span,
            );
            let hint = suggest::foreign_method_hint(&name.name, &shown)
                .or_else(|| {
                    suggest::closest(&name.name, candidates.iter().copied())
                        .map(|s| format!("did you mean `{s}`?"))
                })
                .or_else(|| {
                    shown.ends_with('?').then(|| {
                        format!(
                            "the value may be `none`: unwrap it first (`if let some(v) = x`, `x or default`, `x.expect(\"message\")`) to call `{}`; an optional itself has: {}",
                            name.name,
                            candidates.join(", ")
                        )
                    })
                });
            let hint =
                hint.unwrap_or_else(|| format!("its methods are: {}", candidates.join(", ")));
            self.ck.report(diag.with_hint(hint));
            return Ok(self.error_expr(span));
        };
        if matches!(
            sig.op,
            Builtin::BufScale | Builtin::BufAddFrom | Builtin::BufScaleFrom
        ) && let Ty::Adt(BUFFER_TYPE | SLICE_MUT_TYPE, a) = &recv_ty
            && let Some(elem) = a.first()
            && !matches!(elem, Ty::F32 | Ty::Float)
        {
            self.check_args_loosely(args);
            let shown = self.show(&recv_ty);
            self.ck.report(
                Diagnostic::error(
                    format!(
                        "`{}` works on buffers of `f32` or `float`, not `{shown}`",
                        name.name
                    ),
                    name.span,
                )
                .with_hint("it multiplies by a `float`: write a loop for an integer buffer"),
            );
            return Ok(self.error_expr_typed(span, sig.ret));
        }
        if let Need::Eq(elem) = &sig.need
            && !self.supports_eq(elem)
        {
            self.check_args_loosely(args);
            let shown = self.show(elem);
            self.ck.report(
                Diagnostic::error(
                    format!(
                        "`{}` needs elements that can be compared with `==`, but `{shown}` cannot",
                        name.name
                    ),
                    name.span,
                )
                .with_hint("compare the parts you care about instead"),
            );
            return Ok(self.error_expr(span));
        }
        if let Need::Ord(elem) = &sig.need
            && matches!(recv_ty, Ty::List(_))
            && !matches!(name.name.as_str(), "sort_by_key" | "sorted_by_key")
            && !self.supports_ord(elem)
        {
            self.check_args_loosely(args);
            self.report_not_ordered(&name.name, elem, name.span);
            return Ok(self.error_expr(span));
        }
        let params: Vec<ParamInfo<'static>> = sig
            .params
            .iter()
            .map(|(pname, ty)| ParamInfo {
                name: (*pname).to_string(),
                ty: ty.clone(),
                span: name.span,
                default: builtin_default(sig.op, pname),
                mutable: false,
                module: BASE,
            })
            .collect();
        let full = format!(
            "{}.{}",
            shown.map_or_else(|| self.show(&recv_ty), str::to_string),
            name.name
        );
        let Some(bound) = self.bind_args(&full, &params, args, span, 1) else {
            return Ok(self.error_expr_typed(span, sig.ret));
        };
        let what = if matches!(recv_ty, Ty::List(_)) {
            "list"
        } else {
            "iterator"
        };
        if !self.check_need(&sig.need, &name.name, what, name.span, span) {
            return Ok(self.error_expr_typed(span, sig.ret));
        }
        if matches!(sig.op, Builtin::ChannelSend | Builtin::ChannelTrySend)
            && let Some(sent) = bound.first()
        {
            self.note_channel_send(&sent.expr);
            self.note_thread_boundary(&sent.expr);
        }
        if sig.op == Builtin::MutexSet
            && let Some(set) = bound.first()
        {
            self.note_thread_boundary(&set.expr);
        }
        if changes_receiver(sig.op)
            && let Some(root) = self.const_root_of(&recv)
        {
            let shown = match &recv.kind {
                hir::ExprKind::Read(place) => place.display.clone(),
                _ => root.0.clone(),
            };
            let what = format!("call `{}` on `{shown}`", name.name);
            self.report_const_change(&what, root, span);
            return Ok(self.error_expr_typed(span, sig.ret));
        }
        Ok(self.finish_call(
            Callee::builtin(sig.op),
            Some(Receiver::Value(recv)),
            bound,
            sig.ret,
            Vec::new(),
            span,
        ))
    }

    /// The requirements a method makes of its element (or key) type that can only be decided
    /// once the arguments are checked. `false` after reporting.
    fn check_need(&mut self, need: &Need, method: &str, what: &str, at: Span, whole: Span) -> bool {
        match need {
            Need::Nothing | Need::Eq(_) => true,
            Need::Ord(ty) => {
                let key = self.infer.shallow(ty);
                if matches!(key, Ty::Infer(_)) && self.unbound_is_open(&key) {
                    // Decided at the end of the body, when the key type is known.
                    self.obligations.push(crate::obligations::Obligation {
                        ty: ty.clone(),
                        iface: crate::types::ORD,
                        args: Vec::new(),
                        span: whole,
                        origin: crate::obligations::Origin::SortKey,
                    });
                    return true;
                }
                if self.supports_ord(ty) {
                    true
                } else {
                    self.report_not_ordered(method, ty, at);
                    false
                }
            }
            Need::Number(ty) => {
                let t = self.default_ty(ty);
                // The prelude's `__iter_sum` is generic over what the call site has checked.
                if crate::prelude::in_prelude(at)
                    || matches!(t, Ty::Int(crate::types::IntTy::I64) | Ty::Float | Ty::Error)
                {
                    return true;
                }
                let shown = self.show(&t);
                self.ck.report(
                    Diagnostic::error(
                        format!("`sum` needs {} of `int` or `float`, but this is {} of `{shown}`", a(what), a(what)),
                        at,
                    )
                    .with_hint("add the elements yourself with `fold`, or map them to `int` or `float` first"),
                );
                false
            }
            Need::Text(ty) => {
                let t = self.infer.shallow(ty);
                if crate::prelude::in_prelude(at)
                    || matches!(t, Ty::Str | Ty::Char | Ty::Error)
                    || self.infer.unify(&t, &Ty::Str).is_ok()
                {
                    return true;
                }
                let shown = self.show(&t);
                self.ck.report(
                    Diagnostic::error(
                        format!("`join` needs {} of `str`, but this is {} of `{shown}`", a(what), a(what)),
                        at,
                    )
                    .with_hint("turn the elements into strings first: `xs.map(fn(x) => \"{x}\").join(\", \")` (or use `List[char]` / `Iter[char]`)"),
                );
                false
            }
            Need::OptionFlatten { inner, out } => {
                let t = self.infer.shallow(inner);
                match t {
                    Ty::Option(elem) => {
                        let _ = self.infer.unify(&elem, out);
                        true
                    }
                    Ty::Infer(_) | Ty::Error => {
                        let expected = optional(out.clone());
                        if self.infer.unify(inner, &expected).is_ok() {
                            true
                        } else {
                            let shown = self.show(&optional(t));
                            self.ck.report(
                                Diagnostic::error(format!("`{shown}` has no method `flatten`"), at)
                                    .with_hint(
                                        "`flatten` can only be called on nested optionals `T??`",
                                    ),
                            );
                            false
                        }
                    }
                    other => {
                        let shown = self.show(&optional(other));
                        self.ck.report(
                            Diagnostic::error(format!("`{shown}` has no method `flatten`"), at)
                                .with_hint(
                                    "`flatten` can only be called on nested optionals `T??`",
                                ),
                        );
                        false
                    }
                }
            }
            Need::ResultFlatten {
                ok_ty,
                inner_e,
                outer_e,
                out_t,
            } => {
                let resolved_inner_e = if let Some(ie) = inner_e {
                    ie.clone()
                } else {
                    let t = self.infer.shallow(ok_ty);
                    match t {
                        Ty::Adt(RESULT_TYPE, args) if args.len() == 2 => {
                            let _ = self.infer.unify(&args[0], out_t);
                            args[1].clone()
                        }
                        Ty::Infer(_) | Ty::Error => {
                            let expected = crate::optres::result_ty(out_t.clone(), outer_e.clone());
                            if self.infer.unify(ok_ty, &expected).is_ok() {
                                return true;
                            }
                            let shown = self
                                .show(&crate::optres::result_ty(ok_ty.clone(), outer_e.clone()));
                            self.ck.report(
                                Diagnostic::error(
                                    format!("`{shown}` has no method `flatten`"),
                                    at,
                                )
                                .with_hint(
                                    "`flatten` can only be called on nested results `Result[Result[T, E], E]`",
                                ),
                            );
                            return false;
                        }
                        other => {
                            let shown =
                                self.show(&crate::optres::result_ty(other, outer_e.clone()));
                            self.ck.report(
                                Diagnostic::error(
                                    format!("`{shown}` has no method `flatten`"),
                                    at,
                                )
                                .with_hint(
                                    "`flatten` can only be called on nested results `Result[Result[T, E], E]`",
                                ),
                            );
                            return false;
                        }
                    }
                };
                if self.infer.unify(&resolved_inner_e, outer_e).is_ok() {
                    true
                } else {
                    let inner_shown = self.show(&resolved_inner_e);
                    let outer_shown = self.show(outer_e);
                    self.ck.report(
                        Diagnostic::error(
                            format!(
                                "`flatten` needs matching error types: inner has `{inner_shown}`, outer has `{outer_shown}`"
                            ),
                            at,
                        )
                        .with_hint("convert one of the error types with `map_err` first"),
                    );
                    false
                }
            }
        }
    }

    fn unbound_is_open(&self, ty: &Ty) -> bool {
        matches!(
            self.infer.unbound_kind(ty),
            Some(crate::infer::VarKind::General)
        )
    }

    fn report_not_ordered(&mut self, method: &str, elem: &Ty, at: Span) {
        let shown = self.show(elem);
        let mut diag = Diagnostic::error(
            format!("`{method}` needs values that can be ordered with `<`, but `{shown}` cannot"),
            at,
        );
        if let Some(hint) = self.comparison_hint(elem, false) {
            diag = diag.with_hint(hint);
        }
        self.ck.report(diag);
    }

    /// `b.write(v)` on a `StrBuilder`: appends the `Show` text of any value, as the hole of a
    /// string interpolation would.
    fn check_str_builder_write(&mut self, recv: Expr, args: &[ast::Arg], span: Span) -> Expr {
        let [arg] = args else {
            self.check_args_loosely(args);
            self.ck.report(Diagnostic::error(
                format!("`write` takes one value, found {} arguments", args.len()),
                span,
            ));
            return self.error_expr(span);
        };
        let text = self.check_hole(&arg.value, None);
        if text.ty.is_error() {
            return self.error_expr(span);
        }
        self.builtin_call(Builtin::StrBuilderPush, vec![recv, text], Ty::Unit, span)
    }

    /// `x.clone()`: a deep copy of any value (DESIGN §5.3, §7.4).
    pub(crate) fn check_clone(&mut self, recv: Expr, args: &[ast::Arg], span: Span) -> Expr {
        if !args.is_empty() {
            self.check_args_loosely(args);
            self.ck.report(Diagnostic::error(
                format!("`clone` takes no arguments, found {}", args.len()),
                span,
            ));
            return self.error_expr(span);
        }
        let ty = recv.ty.clone();
        if let Ty::Adt(id, _) = self.infer.shallow(&ty)
            && crate::types::is_slice_type(id)
        {
            let shown = self.show(&ty);
            self.ck.report(
                Diagnostic::error(format!("a `{shown}` cannot be cloned"), span).with_hint(
                    "it is memory that something else owns; to keep a copy, make a `Buffer[T](n)` and `copy_from` it",
                ),
            );
            return self.error_expr(span);
        }
        let call = hir::ExprKind::Call(Box::new(hir::Call {
            callee: Callee::builtin(Builtin::Clone),
            type_args: Vec::new(),
            args: vec![hir::Arg::Value(recv)],
        }));
        self.mk(call, ty, span)
    }

    /// `it.flat_map(f)` on an `Iter[T]`: accepts a callback returning either `List[U]` or `Iter[U]`.
    fn check_iter_flat_map(&mut self, recv: Expr, item: Ty, args: &[ast::Arg], span: Span) -> Expr {
        let [arg] = args else {
            self.check_args_loosely(args);
            self.ck.report(Diagnostic::error(
                format!(
                    "`flat_map` takes one function, found {} arguments",
                    args.len()
                ),
                span,
            ));
            return self.error_expr_typed(span, iter_of(Ty::Error));
        };
        if let Some(n) = &arg.name
            && n.name != "f"
        {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error(
                    format!("`flat_map` has no parameter named `{}`", n.name),
                    n.span,
                )
                .with_hint("its parameters are: f"),
            );
            return self.error_expr_typed(span, iter_of(Ty::Error));
        }
        let ret_var = self.infer.fresh(crate::infer::VarKind::General);
        let want = func(vec![item.clone()], ret_var.clone());
        let f_expr = self.check_expr(&arg.value, Some(&want));
        let f_ty = self.infer.shallow(&f_expr.ty);
        if f_ty.is_error() {
            return self.error_expr_typed(span, iter_of(Ty::Error));
        }
        let Ty::Fn(_, actual_ret) = f_ty else {
            let shown = self.show_defaulted(&f_ty);
            let param_shown = self.show(&item);
            self.ck.report(Diagnostic::error(
                format!(
                    "`flat_map` needs a function `fn({param_shown}) -> List[U]` or `fn({param_shown}) -> Iter[U]`, found `{shown}`"
                ),
                arg.value.span,
            ));
            return self.error_expr_typed(span, iter_of(Ty::Error));
        };
        let want_with_ret = func(vec![item], (*actual_ret).clone());
        if !self.expect(&f_expr, &want_with_ret, None) {
            return self.error_expr_typed(span, iter_of(Ty::Error));
        }
        let _ = self.infer.unify(&ret_var, &actual_ret);
        let ret_ty = self.infer.shallow(&actual_ret);
        let (op, elem) = match ret_ty {
            Ty::Error => return self.error_expr_typed(span, iter_of(Ty::Error)),
            Ty::List(elem) => (Builtin::IterFlatMapList, *elem),
            Ty::Dyn(id, mut a) if id == ITER && a.len() == 1 => (Builtin::IterFlatMap, a.remove(0)),
            Ty::Infer(_)
                if self.infer.unbound_kind(&ret_ty) == Some(crate::infer::VarKind::General) =>
            {
                let u = self.infer.fresh(crate::infer::VarKind::General);
                let _ = self.infer.unify(&ret_ty, &iter_of(u.clone()));
                (Builtin::IterFlatMap, u)
            }
            other => {
                let shown = self.show_defaulted(&other);
                self.ck.report(
                    Diagnostic::error(
                        format!(
                            "`flat_map` needs a function returning `List[U]` or `Iter[U]`, found `{shown}`"
                        ),
                        arg.value.span,
                    )
                    .with_hint("return a list `[x]` or an iterator `x.iter()` from the callback"),
                );
                return self.error_expr_typed(span, iter_of(Ty::Error));
            }
        };
        self.builtin_call(op, vec![recv, f_expr], iter_of(elem), span)
    }
}

/// The built-ins that change their receiver in place.
fn changes_receiver(op: Builtin) -> bool {
    matches!(
        op,
        Builtin::ListPush
            | Builtin::ListPop
            | Builtin::ListInsert
            | Builtin::ListRemove
            | Builtin::ListClear
            | Builtin::ListReverse
            | Builtin::ListExtend
            | Builtin::ListRetain
            | Builtin::ListSort
            | Builtin::ListSortBy
            | Builtin::ListSortByKey
            | Builtin::ListDedup
            | Builtin::MapInsert
            | Builtin::MapRemove
            | Builtin::MapClear
            | Builtin::MapExtend
            | Builtin::MapUpdate
            | Builtin::SetAdd
            | Builtin::SetRemove
            | Builtin::SetClear
            | Builtin::StrBuilderPush
            | Builtin::StrBuilderPushChar
            | Builtin::StrBuilderClear
            | Builtin::BytesBuilderPush
            | Builtin::BytesBuilderPushBytes
            | Builtin::BytesBuilderPushStr
            | Builtin::BytesBuilderPushU16Le
            | Builtin::BytesBuilderPushU32Le
            | Builtin::BytesBuilderPushU64Le
            | Builtin::BytesBuilderPushI32Le
            | Builtin::BytesBuilderPushI64Le
            | Builtin::BytesBuilderPushF32Le
            | Builtin::BytesBuilderPushF64Le
            | Builtin::BytesBuilderClear
            | Builtin::BufFill
            | Builtin::BufCopyFrom
            | Builtin::BufScale
            | Builtin::BufAddFrom
            | Builtin::BufScaleFrom
    )
}

/// "a list" or "an iterator".
fn a(what: &str) -> String {
    if what == "iterator" {
        "an iterator".to_string()
    } else {
        format!("a {what}")
    }
}
