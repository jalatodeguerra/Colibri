//! List and map literals, and the constructors `List[T]()`, `Map[K, V]()`, `Set[T]()` and
//! `Set(list)` (DESIGN §5.2).

use colibri_syntax::ast::{self, ExprKind};
use colibri_syntax::{Diagnostic, Span};

use crate::body::FnCtx;
use crate::hir::{self, Builtin, Callee, Expr, TypeDefKind};
use crate::infer::VarKind;
use crate::sendable::SendOrigin;
use crate::types::Ty;

/// Reads an expression such as `Map[str, List[int]]` back as a type (the parser cannot tell
/// `List[int]()` from an index until it sees what follows).
pub(crate) fn expr_as_type(e: &ast::Expr) -> Option<ast::TypeExpr> {
    colibri_syntax::expr_to_type(e)
}

impl FnCtx<'_, '_> {
    /// `[a, b]`; the expected list type, if there is one, types the elements.
    pub fn check_list_lit(
        &mut self,
        items: &[ast::Expr],
        expected: Option<&Ty>,
        span: Span,
    ) -> Expr {
        let elem = match expected.map(|t| self.infer.shallow(t)) {
            Some(Ty::List(t)) => *t,
            // The annotation was already reported; do not report the literal too.
            Some(Ty::Error) => Ty::Error,
            _ => self.fresh_var(VarKind::General),
        };
        if items.len() > crate::types::MAX_REGISTERS {
            self.ck.report(
                Diagnostic::error(
                    format!(
                        "this list has too many elements ({}; at most {})",
                        items.len(),
                        crate::types::MAX_REGISTERS
                    ),
                    span,
                )
                .with_hint("build it in pieces, or read the data from a file"),
            );
            return self.error_expr(span);
        }
        let mut values = Vec::new();
        let mut first: Option<Span> = None;
        let annotated = matches!(expected.map(|t| self.infer.shallow(t)), Some(Ty::List(_)));
        for item in items {
            let value = self.check_expr(item, Some(&elem));
            // With a known list type no element "sets" it; the elements are checked against it.
            let reason = first
                .filter(|_| !annotated)
                .map(|s| (s, "the first element sets the list's type".to_string()));
            self.expect(&value, &elem, reason);
            first.get_or_insert(item.span);
            values.push(value);
        }
        self.mk(
            hir::ExprKind::ListLit(values),
            Ty::List(Box::new(elem)),
            span,
        )
    }

    /// `{k: v}` and `{:}`.
    pub fn check_map_lit(
        &mut self,
        entries: &[(ast::Expr, ast::Expr)],
        expected: Option<&Ty>,
        span: Span,
    ) -> Expr {
        let (key, value) = match expected.map(|t| self.infer.shallow(t)) {
            Some(Ty::Map(k, v)) => (*k, *v),
            Some(Ty::Error) => (Ty::Error, Ty::Error),
            _ => (
                self.fresh_var(VarKind::General),
                self.fresh_var(VarKind::General),
            ),
        };
        let mut out = Vec::new();
        let mut first: Option<(Span, Span)> = None;
        for (k, v) in entries {
            let kv = self.check_expr(k, Some(&key));
            let vv = self.check_expr(v, Some(&value));
            let key_reason =
                first.map(|(s, _)| (s, "the first key sets the map's key type".to_string()));
            let value_reason =
                first.map(|(_, s)| (s, "the first value sets the map's value type".to_string()));
            self.expect(&kv, &key, key_reason);
            self.expect(&vv, &value, value_reason);
            first.get_or_insert((k.span, v.span));
            out.push((kv, vv));
        }
        // `{:}` has no key to point at, so the whole literal stands for it. Its key type is
        // still open here (`m[1.5] = 1` fixes it later), and `require_hash` then defers the
        // `Hash + Eq` check until it is known, like it does for the first key of `{k: v}`.
        //
        // A key type the context already wrote (`let m: Map[float, int] = {:}`) was checked
        // where it was written, so the literal does not say it a second time.
        let written = entries.is_empty() && !crate::derive::has_infer(&self.infer.resolve(&key));
        let key_span = entries.first().map_or(span, |(k, _)| k.span);
        if !written && !self.require_hash(&key, "Map", key_span) {
            return self.error_expr(span);
        }
        self.mk(
            hir::ExprKind::MapLit(out),
            Ty::Map(Box::new(key), Box::new(value)),
            span,
        )
    }

    /// `List[T]()`, `Map[K, V]()`, `Set[T]()` and `Set(list)`. `None` when `callee` is not one
    /// of them.
    pub fn check_constructor(
        &mut self,
        callee: &ast::Expr,
        args: &[ast::Arg],
        expected: Option<&Ty>,
        span: Span,
    ) -> Option<Expr> {
        match &callee.kind {
            ExprKind::Index { base, .. } => {
                let ExprKind::Ident(id) = &base.kind else {
                    return None;
                };
                if !matches!(
                    id.name.as_str(),
                    "List"
                        | "Map"
                        | "Set"
                        | "Channel"
                        | "Buffer"
                        | "Atomic"
                        | "Ring"
                        | "BufferSlot"
                ) || self.lookup_local(&id.name).is_some()
                    || self.ck.values.contains_key(&id.name)
                {
                    return None;
                }
                if id.name == "Channel" {
                    return Some(self.check_channel_new(Some(callee), args, expected, span));
                }
                if id.name == "Buffer" {
                    return Some(self.check_buffer_new(callee, args, span));
                }
                if id.name == "Atomic" {
                    return Some(self.check_atomic_new(callee, args, span));
                }
                if id.name == "Ring" {
                    return Some(self.check_ring_new(callee, args, span));
                }
                if id.name == "BufferSlot" {
                    return Some(self.check_buffer_slot_new(callee, args, span));
                }
                Some(self.check_empty_constructor(callee, &id.name, args, span))
            }
            ExprKind::Ident(id) if self.lookup_local(&id.name).is_none() => {
                if self.ck.values.contains_key(&id.name) {
                    return None;
                }
                match id.name.as_str() {
                    name if Ty::numeric_by_name(name).is_some() => {
                        let target = Ty::numeric_by_name(name)?;
                        Some(self.check_conversion(target, args, span))
                    }
                    "Set" => Some(self.check_set_from(args, expected, span)),
                    "StrBuilder" => Some(self.check_str_builder_new(args, span)),
                    "Bytes" => Some(self.check_bytes_new(args, span)),
                    "BytesBuilder" => Some(self.check_bytes_builder_new(args, span)),
                    "Channel" => Some(self.check_channel_new(None, args, expected, span)),
                    "Buffer" => {
                        self.check_args_loosely(args);
                        self.ck.report(
                            Diagnostic::error(
                                "`Buffer` needs its element type to be made",
                                callee.span,
                            )
                            .with_hint("write the type: `Buffer[float](256)`"),
                        );
                        Some(self.error_expr(span))
                    }
                    "Atomic" => {
                        self.check_args_loosely(args);
                        self.ck.report(
                            Diagnostic::error("`Atomic` needs its type to be made", callee.span)
                                .with_hint("write the type: `Atomic[float](0.5)`"),
                        );
                        Some(self.error_expr(span))
                    }
                    "ParamValues" => Some(self.check_param_values_new(args, span)),
                    "Ring" => {
                        self.check_args_loosely(args);
                        self.ck.report(
                            Diagnostic::error("`Ring` needs its type to be made", callee.span)
                                .with_hint("write the type: `Ring[float](capacity: 256)`"),
                        );
                        Some(self.error_expr(span))
                    }
                    "BufferSlot" => {
                        self.check_args_loosely(args);
                        self.ck.report(
                            Diagnostic::error(
                                "`BufferSlot` needs its element type to be made",
                                callee.span,
                            )
                            .with_hint("write the type: `BufferSlot[float]()`"),
                        );
                        Some(self.error_expr(span))
                    }
                    "Shared" => Some(self.check_shared_new(args, expected, span)),
                    "Mutex" => Some(self.check_mutex_new(args, expected, span)),
                    "CoGroup" | "Signal" => {
                        Some(self.check_group_or_signal_new(&id.name, args, span))
                    }
                    "List" | "Map" => {
                        self.check_args_loosely(args);
                        let example = if id.name == "List" {
                            "List[int]()"
                        } else {
                            "Map[str, int]()"
                        };
                        self.ck.report(
                            Diagnostic::error(
                                format!(
                                    "`{}` needs its type arguments to build an empty one",
                                    id.name
                                ),
                                callee.span,
                            )
                            .with_hint(format!(
                                "write `{example}`, or use a literal with a type annotation"
                            )),
                        );
                        Some(self.error_expr(span))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// `StrBuilder()` (DESIGN §12): an empty string builder.
    fn check_str_builder_new(&mut self, args: &[ast::Arg], span: Span) -> Expr {
        if !args.is_empty() {
            self.check_args_loosely(args);
            self.ck
                .report(Diagnostic::error("`StrBuilder()` takes no arguments", span));
            return self.error_expr(span);
        }
        self.builtin_call(
            Builtin::StrBuilderNew,
            Vec::new(),
            Ty::Adt(crate::types::STR_BUILDER_TYPE, Vec::new()),
            span,
        )
    }

    /// `BytesBuilder()` (DESIGN §12): an empty byte builder.
    fn check_bytes_builder_new(&mut self, args: &[ast::Arg], span: Span) -> Expr {
        if !args.is_empty() {
            self.check_args_loosely(args);
            self.ck.report(Diagnostic::error(
                "`BytesBuilder()` takes no arguments",
                span,
            ));
            return self.error_expr(span);
        }
        self.builtin_call(
            Builtin::BytesBuilderNew,
            Vec::new(),
            Ty::Adt(crate::types::BYTES_BUILDER_TYPE, Vec::new()),
            span,
        )
    }

    /// `Bytes()` (no bytes) and `Bytes(list)` (a `List[u8]`), DESIGN §5.1.
    fn check_bytes_new(&mut self, args: &[ast::Arg], span: Span) -> Expr {
        let [arg] = args else {
            if args.is_empty() {
                return self.builtin_call(Builtin::BytesEmpty, Vec::new(), Ty::Bytes, span);
            }
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error(
                    format!("`Bytes` takes one list, found {} arguments", args.len()),
                    span,
                )
                .with_hint("write `Bytes([1, 2, 255])`, or `Bytes()` for no bytes"),
            );
            return self.error_expr(span);
        };
        let want = Ty::List(Box::new(crate::builtins::BYTE));
        let value = self.check_expr(&arg.value, Some(&want));
        let reason = Some((
            arg.value.span,
            "`Bytes` is built from a list of `u8`".to_string(),
        ));
        if !self.expect(&value, &want, reason) {
            return self.error_expr(span);
        }
        self.builtin_call(Builtin::BytesFromList, vec![value], Ty::Bytes, span)
    }

    /// `Channel[T]()` and `Channel[T](capacity: n)` (DESIGN §14.1): a queue between threads. A
    /// channel without a capacity is unbounded. `callee` is the `Channel[T]` that was written;
    /// without it (`Channel()`) the element type comes from the context.
    fn check_channel_new(
        &mut self,
        callee: Option<&ast::Expr>,
        args: &[ast::Arg],
        expected: Option<&Ty>,
        span: Span,
    ) -> Expr {
        let elem = match callee {
            Some(callee) => {
                let Some(texpr) = expr_as_type(callee) else {
                    self.check_args_loosely(args);
                    self.ck
                        .report(Diagnostic::error("expected a type here", callee.span));
                    return self.error_expr(span);
                };
                match self.ck.resolve_type(&texpr) {
                    Ty::Adt(crate::types::CHANNEL_TYPE, a) if a.len() == 1 => a[0].clone(),
                    Ty::Error => {
                        self.check_args_loosely(args);
                        return self.error_expr(span);
                    }
                    _ => {
                        self.check_args_loosely(args);
                        self.ck.report(Diagnostic::error(
                            "`Channel` takes one type: the type of what it carries",
                            callee.span,
                        ));
                        return self.error_expr(span);
                    }
                }
            }
            None => match expected.map(|t| self.infer.shallow(t)) {
                Some(Ty::Adt(crate::types::CHANNEL_TYPE, a)) if a.len() == 1 => a[0].clone(),
                _ => {
                    self.check_args_loosely(args);
                    self.ck.report(
                        Diagnostic::error("cannot tell what this channel carries", span)
                            .with_hint("write the type: `Channel[int]()`"),
                    );
                    return self.error_expr(span);
                }
            },
        };
        let mut call_args = Vec::new();
        match args {
            [] => {}
            [a] if a.name.as_ref().is_none_or(|n| n.name == "capacity") => {
                let cap = self.check_expr(&a.value, Some(&Ty::INT));
                let reason = Some((
                    a.value.span,
                    "the capacity is a number of values".to_string(),
                ));
                if !self.expect(&cap, &Ty::INT, reason) {
                    return self.error_expr(span);
                }
                call_args.push(hir::Arg::Value(cap));
            }
            _ => {
                self.check_args_loosely(args);
                self.ck.report(
                    Diagnostic::error("`Channel` takes no arguments, or one: `capacity`", span)
                        .with_hint("write `Channel[int]()` or `Channel[int](capacity: 8)`"),
                );
                return self.error_expr(span);
            }
        }
        self.require_sendable(&elem, SendOrigin::ChannelElem, span);
        self.mk(
            hir::ExprKind::Call(Box::new(hir::Call {
                callee: hir::Callee::Intrinsic(hir::Intrinsic::NewChannel),
                type_args: Vec::new(),
                args: call_args,
            })),
            Ty::Adt(crate::types::CHANNEL_TYPE, vec![elem]),
            span,
        )
    }

    /// `Buffer[T](n)` (real-time design §3.1): `n` elements of `T`, all zero. `T` is one of `f32`,
    /// `float`, `i32`, `int` and `u8` (the type resolver says so for any other). A negative `n`,
    /// or one over a gigabyte of elements, is a panic.
    fn check_buffer_new(&mut self, callee: &ast::Expr, args: &[ast::Arg], span: Span) -> Expr {
        let Some(texpr) = expr_as_type(callee) else {
            self.check_args_loosely(args);
            self.ck
                .report(Diagnostic::error("expected a type here", callee.span));
            return self.error_expr(span);
        };
        let ty = self.ck.resolve_type(&texpr);
        let Ty::Adt(crate::types::BUFFER_TYPE, a) = &ty else {
            self.check_args_loosely(args);
            if !ty.is_error() {
                self.ck.report(Diagnostic::error(
                    "`Buffer` takes one type: the type of its elements",
                    callee.span,
                ));
            }
            return self.error_expr(span);
        };
        let Some(code) = a.first().and_then(crate::types::buffer_elem_code) else {
            self.check_args_loosely(args);
            return self.error_expr(span);
        };
        let [arg] = args else {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error(
                    format!(
                        "`Buffer` takes one argument, its length, found {}",
                        args.len()
                    ),
                    span,
                )
                .with_hint("write `Buffer[float](256)`"),
            );
            return self.error_expr(span);
        };
        if arg.name.as_ref().is_some_and(|n| n.name != "len") {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error("`Buffer` takes its length, `len`", span)
                    .with_hint("write `Buffer[float](256)` or `Buffer[float](len: 256)`"),
            );
            return self.error_expr(span);
        }
        let len = self.check_expr(&arg.value, Some(&Ty::INT));
        let reason = Some((
            arg.value.span,
            "the length is a number of elements".to_string(),
        ));
        if !self.expect(&len, &Ty::INT, reason) {
            return self.error_expr(span);
        }
        let kind = self.mk(
            hir::ExprKind::Lit(hir::Lit::Int(i64::from(code))),
            Ty::INT,
            span,
        );
        self.builtin_call(Builtin::BufNew, vec![len, kind], ty, span)
    }

    /// `Atomic[T](v)` (real-time design 8.4): a new atomic cell holding `v`. `T` is `bool`, `int`
    /// or `float` (the type resolver says so for any other). The constructor follows `Buffer[T](n)`:
    /// the type is written in the brackets and the initial value is the one argument (its name,
    /// if given, is `value`).
    fn check_atomic_new(&mut self, callee: &ast::Expr, args: &[ast::Arg], span: Span) -> Expr {
        let Some(texpr) = expr_as_type(callee) else {
            self.check_args_loosely(args);
            self.ck
                .report(Diagnostic::error("expected a type here", callee.span));
            return self.error_expr(span);
        };
        let ty = self.ck.resolve_type(&texpr);
        let Ty::Adt(crate::types::ATOMIC_TYPE, a) = &ty else {
            self.check_args_loosely(args);
            if !ty.is_error() {
                self.ck.report(Diagnostic::error(
                    "`Atomic` takes one type: the type of its value",
                    callee.span,
                ));
            }
            return self.error_expr(span);
        };
        let Some((elem, code)) = a
            .first()
            .and_then(|e| Some((e.clone(), crate::types::atomic_kind_code(e)?)))
        else {
            self.check_args_loosely(args);
            return self.error_expr(span);
        };
        let [arg] = args else {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error(
                    format!(
                        "`Atomic` takes one argument, its first value, found {}",
                        args.len()
                    ),
                    span,
                )
                .with_hint("write `Atomic[float](0.5)`"),
            );
            return self.error_expr(span);
        };
        if arg.name.as_ref().is_some_and(|n| n.name != "value") {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error("`Atomic` takes its first value, `value`", span)
                    .with_hint("write `Atomic[float](0.5)` or `Atomic[float](value: 0.5)`"),
            );
            return self.error_expr(span);
        }
        let init = self.check_expr(&arg.value, Some(&elem));
        let reason = Some((
            arg.value.span,
            format!("the atomic holds a `{}`", self.show(&elem)),
        ));
        if !self.expect(&init, &elem, reason) {
            return self.error_expr(span);
        }
        let kind = self.mk(
            hir::ExprKind::Lit(hir::Lit::Int(i64::from(code))),
            Ty::INT,
            span,
        );
        self.builtin_call(Builtin::AtomicNew, vec![init, kind], ty, span)
    }

    /// `Ring[T](capacity: n)` (real-time design 8.4): a bounded single-producer single-consumer
    /// queue with room for `n` elements, a power of two. `T` is a `bool`, an `int`, a `float` or a
    /// class whose fields are those (the resolver says so for another type of scalar; the
    /// fields of a class are checked here, where they are known). A plug-in's rings come from
    /// the host (`Link`); this makes one for tests and plain programs.
    fn check_ring_new(&mut self, callee: &ast::Expr, args: &[ast::Arg], span: Span) -> Expr {
        let Some(texpr) = expr_as_type(callee) else {
            self.check_args_loosely(args);
            self.ck
                .report(Diagnostic::error("expected a type here", callee.span));
            return self.error_expr(span);
        };
        let ty = self.ck.resolve_type(&texpr);
        let Ty::Adt(crate::types::RING_TYPE, a) = &ty else {
            self.check_args_loosely(args);
            if !ty.is_error() {
                self.ck.report(Diagnostic::error(
                    "`Ring` takes one type: the type of its elements",
                    callee.span,
                ));
            }
            return self.error_expr(span);
        };
        let Some(elem) = a.first().cloned() else {
            self.check_args_loosely(args);
            return self.error_expr(span);
        };
        let shape = match self.ring_shape(&elem) {
            Ok(s) => s,
            Err(why) => {
                self.check_args_loosely(args);
                self.ck.report(
                    Diagnostic::error(why, callee.span).with_hint(
                        "a `Ring` holds a `bool`, an `int`, a `float`, or an instance of a class whose fields are those",
                    ),
                );
                return self.error_expr(span);
            }
        };
        let [arg] = args else {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error(
                    format!(
                        "`Ring` takes one argument, its capacity, found {}",
                        args.len()
                    ),
                    span,
                )
                .with_hint("write `Ring[float](capacity: 256)`"),
            );
            return self.error_expr(span);
        };
        if arg.name.as_ref().is_none_or(|n| n.name != "capacity") {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error("`Ring` takes its capacity by name, `capacity`", span)
                    .with_hint("write `Ring[float](capacity: 256)`"),
            );
            return self.error_expr(span);
        }
        let cap = self.check_expr(&arg.value, Some(&Ty::INT));
        let reason = Some((
            arg.value.span,
            "the capacity is a number of elements".to_string(),
        ));
        if !self.expect(&cap, &Ty::INT, reason) {
            return self.error_expr(span);
        }
        let lit =
            |this: &mut Self, v: i64| this.mk(hir::ExprKind::Lit(hir::Lit::Int(v)), Ty::INT, span);
        let (count, codes) = (lit(self, shape.0), lit(self, shape.1));
        self.builtin_call(Builtin::RingNew, vec![cap, count, codes], ty, span)
    }

    /// `BufferSlot[T]()` (real-time design 8.4): a buffer swap with nothing published. `T` is a
    /// buffer element type. A plug-in's slots come from the host (`Link`); this makes one for
    /// tests and plain programs.
    fn check_buffer_slot_new(&mut self, callee: &ast::Expr, args: &[ast::Arg], span: Span) -> Expr {
        let Some(texpr) = expr_as_type(callee) else {
            self.check_args_loosely(args);
            self.ck
                .report(Diagnostic::error("expected a type here", callee.span));
            return self.error_expr(span);
        };
        let ty = self.ck.resolve_type(&texpr);
        let Ty::Adt(crate::types::BUFFER_SLOT_TYPE, a) = &ty else {
            self.check_args_loosely(args);
            if !ty.is_error() {
                self.ck.report(Diagnostic::error(
                    "`BufferSlot` takes one type: the type of the elements of its buffers",
                    callee.span,
                ));
            }
            return self.error_expr(span);
        };
        let Some(code) = a.first().and_then(crate::types::buffer_elem_code) else {
            self.check_args_loosely(args);
            return self.error_expr(span);
        };
        if !args.is_empty() {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error(
                    format!("`BufferSlot` takes no arguments, found {}", args.len()),
                    span,
                )
                .with_hint("write `BufferSlot[float]()`"),
            );
            return self.error_expr(span);
        }
        let elem = self.mk(
            hir::ExprKind::Lit(hir::Lit::Int(i64::from(code))),
            Ty::INT,
            span,
        );
        self.builtin_call(Builtin::SlotNew, vec![elem], ty, span)
    }

    /// The shape of the elements of a `Ring[elem]` as the two numbers `RingNew` takes: the count
    /// of words (plus 256 for a class) and the kind of each word, two bits each (1 `bool`,
    /// 2 `int`, 3 `float`); or why `elem` is not allowed.
    fn ring_shape(&self, elem: &Ty) -> Result<(i64, i64), String> {
        let code = |t: &Ty| crate::types::atomic_kind_code(t).map(i64::from);
        if let Some(c) = code(elem) {
            return Ok((1, c));
        }
        let shown = self.show(elem);
        let Ty::Adt(id, targs) = elem else {
            return Err(format!("a `Ring` cannot hold `{shown}`"));
        };
        let def = &self.ck.types[id.0 as usize];
        let is_user_class = id.0 >= crate::types::FIRST_USER_TYPE
            && matches!(def.kind, TypeDefKind::Class { .. })
            && targs.is_empty()
            && def.params.is_empty();
        if !is_user_class {
            return Err(format!("a `Ring` cannot hold `{shown}`"));
        }
        let fields = def.fields();
        if fields.is_empty() || fields.len() > crate::types::RING_MAX_FIELDS {
            return Err(format!(
                "a `Ring` of `{shown}` needs a class of 1 to {} fields, `{shown}` has {}",
                crate::types::RING_MAX_FIELDS,
                fields.len()
            ));
        }
        let mut codes = 0i64;
        for (i, f) in fields.iter().enumerate() {
            match code(&f.ty).filter(|_| !f.weak) {
                Some(c) => codes |= c << (2 * i),
                None => {
                    return Err(format!(
                        "a `Ring` of `{shown}` needs fields that are numbers or `bool`s, but `{}` is a `{}`",
                        f.name,
                        self.show(&f.ty)
                    ));
                }
            }
        }
        Ok((fields.len() as i64 | 256, codes))
    }

    /// `ParamValues(n)` (real-time design 8.4): a table of `n` parameters, all `0.0`. A plug-in
    /// gets its table from the host; this makes one for tests and plain programs.
    fn check_param_values_new(&mut self, args: &[ast::Arg], span: Span) -> Expr {
        let [arg] = args else {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error(
                    format!(
                        "`ParamValues` takes one argument, its length, found {}",
                        args.len()
                    ),
                    span,
                )
                .with_hint("write `ParamValues(8)`"),
            );
            return self.error_expr(span);
        };
        if arg.name.as_ref().is_some_and(|n| n.name != "len") {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error("`ParamValues` takes its length, `len`", span)
                    .with_hint("write `ParamValues(8)` or `ParamValues(len: 8)`"),
            );
            return self.error_expr(span);
        }
        let len = self.check_expr(&arg.value, Some(&Ty::INT));
        let reason = Some((
            arg.value.span,
            "the length is a number of parameters".to_string(),
        ));
        if !self.expect(&len, &Ty::INT, reason) {
            return self.error_expr(span);
        }
        self.builtin_call(
            Builtin::ParamsNew,
            vec![len],
            Ty::Adt(crate::types::PARAM_VALUES_TYPE, Vec::new()),
            span,
        )
    }

    /// `Shared(x)` (DESIGN §14.1): a frozen copy of `x` that every thread can read with `get()`.
    fn check_shared_new(&mut self, args: &[ast::Arg], expected: Option<&Ty>, span: Span) -> Expr {
        let [arg] = args else {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error("`Shared` takes exactly one value", span)
                    .with_hint("write `Shared(table)`"),
            );
            return self.error_expr(span);
        };
        if arg.name.is_some() {
            self.check_args_loosely(args);
            self.ck.report(Diagnostic::error(
                "`Shared` takes its value without a name",
                span,
            ));
            return self.error_expr(span);
        }
        let want = match expected.map(|t| self.infer.shallow(t)) {
            Some(Ty::Adt(crate::types::SHARED_TYPE, a)) if a.len() == 1 => Some(a[0].clone()),
            _ => None,
        };
        let value = self.check_expr(&arg.value, want.as_ref());
        self.note_thread_boundary(&value);
        let ty = value.ty.clone();
        self.require_sendable(&ty, SendOrigin::SharedValue, arg.value.span);
        self.mk(
            hir::ExprKind::Call(Box::new(hir::Call {
                callee: hir::Callee::Intrinsic(hir::Intrinsic::NewShared),
                type_args: Vec::new(),
                args: vec![hir::Arg::Value(value)],
            })),
            Ty::Adt(crate::types::SHARED_TYPE, vec![ty]),
            span,
        )
    }

    /// `Mutex(x)` (DESIGN §14.1): a value that threads change one at a time, with `get`, `set` and
    /// `with`. `x` is copied in, as `Shared(x)` copies.
    fn check_mutex_new(&mut self, args: &[ast::Arg], expected: Option<&Ty>, span: Span) -> Expr {
        let [arg] = args else {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error("`Mutex` takes exactly one value", span)
                    .with_hint("write `Mutex(0)` or `Mutex(Counts { hits: 0 })`"),
            );
            return self.error_expr(span);
        };
        if arg.name.is_some() {
            self.check_args_loosely(args);
            self.ck.report(Diagnostic::error(
                "`Mutex` takes its value without a name",
                span,
            ));
            return self.error_expr(span);
        }
        let want = match expected.map(|t| self.infer.shallow(t)) {
            Some(Ty::Adt(crate::types::MUTEX_TYPE, a)) if a.len() == 1 => Some(a[0].clone()),
            _ => None,
        };
        let value = self.check_expr(&arg.value, want.as_ref());
        self.note_thread_boundary(&value);
        let ty = value.ty.clone();
        self.require_sendable(&ty, SendOrigin::MutexValue, arg.value.span);
        self.mk(
            hir::ExprKind::Call(Box::new(hir::Call {
                callee: hir::Callee::Intrinsic(hir::Intrinsic::NewMutex),
                type_args: Vec::new(),
                args: vec![hir::Arg::Value(value)],
            })),
            Ty::Adt(crate::types::MUTEX_TYPE, vec![ty]),
            span,
        )
    }

    /// `CoGroup()` and `Signal()` (DESIGN §14.2).
    fn check_group_or_signal_new(&mut self, name: &str, args: &[ast::Arg], span: Span) -> Expr {
        if !args.is_empty() {
            self.check_args_loosely(args);
            self.ck.report(Diagnostic::error(
                format!("`{name}()` takes no arguments"),
                span,
            ));
            return self.error_expr(span);
        }
        let (ty_id, intrinsic) = if name == "CoGroup" {
            (crate::types::COGROUP_TYPE, hir::Intrinsic::NewCoGroup)
        } else {
            (crate::types::SIGNAL_TYPE, hir::Intrinsic::NewSignal)
        };
        self.mk(
            hir::ExprKind::Call(Box::new(hir::Call {
                callee: hir::Callee::Intrinsic(intrinsic),
                type_args: Vec::new(),
                args: Vec::new(),
            })),
            Ty::Adt(ty_id, Vec::new()),
            span,
        )
    }

    /// `List[int]()`, `Map[str, int]()`, `Set[int]()`: an empty collection.
    fn check_empty_constructor(
        &mut self,
        callee: &ast::Expr,
        name: &str,
        args: &[ast::Arg],
        span: Span,
    ) -> Expr {
        let Some(texpr) = expr_as_type(callee) else {
            self.check_args_loosely(args);
            self.ck
                .report(Diagnostic::error("expected a type here", callee.span));
            return self.error_expr(span);
        };
        let ty = self.ck.resolve_type(&texpr);
        if name == "List"
            && let [a] = args
            && a.name.as_ref().is_some_and(|n| n.name == "capacity")
            && matches!(ty, Ty::List(_))
        {
            let cap = self.check_expr(&a.value, Some(&Ty::INT));
            let reason = Some((
                a.value.span,
                "the capacity is a number of elements".to_string(),
            ));
            if !self.expect(&cap, &Ty::INT, reason) {
                return self.error_expr(span);
            }
            return self.builtin_call(Builtin::ListWithCapacity, vec![cap], ty, span);
        }
        if !args.is_empty() {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error(
                    if name == "List" {
                        "`List[..]()` builds an empty list and takes no arguments, or `capacity`"
                            .to_string()
                    } else {
                        format!("`{name}[..]()` builds an empty collection and takes no arguments")
                    },
                    span,
                )
                .with_hint(if name == "List" {
                    "to start from values, write a list literal: `[1, 2, 3]`; to reserve room, write `List[int](capacity: 8)`"
                } else if name == "Set" {
                    "to start from values, write `Set([1, 2, 3])`"
                } else {
                    "to start from entries, write a map literal: `{\"a\": 1}`"
                }),
            );
            return self.error_expr(span);
        }
        match &ty {
            Ty::List(_) => self.mk(hir::ExprKind::ListLit(Vec::new()), ty, span),
            Ty::Map(..) => self.mk(hir::ExprKind::MapLit(Vec::new()), ty, span),
            Ty::Set(_) => self.builtin_call(Builtin::SetNew, Vec::new(), ty, span),
            _ => self.error_expr(span),
        }
    }

    /// `Set([1, 2, 3])`: the elements of a list, without duplicates.
    fn check_set_from(&mut self, args: &[ast::Arg], expected: Option<&Ty>, span: Span) -> Expr {
        let [arg] = args else {
            self.check_args_loosely(args);
            self.ck.report(
                Diagnostic::error(
                    format!("`Set` takes one list, found {} arguments", args.len()),
                    span,
                )
                .with_hint("write `Set([1, 2, 3])`, or `Set[int]()` for an empty set"),
            );
            return self.error_expr(span);
        };
        let hint = match expected.map(|t| self.infer.shallow(t)) {
            Some(Ty::Set(t)) => Some(Ty::List(t)),
            _ => None,
        };
        let value = self.check_expr(&arg.value, hint.as_ref());
        match self.infer.shallow(&value.ty) {
            Ty::Error => self.error_expr(span),
            Ty::List(elem) => {
                if !self.require_hash(&elem, "Set", arg.value.span) {
                    return self.error_expr(span);
                }
                self.builtin_call(Builtin::SetFromList, vec![value], Ty::Set(elem), span)
            }
            other => {
                let shown = self.show(&other);
                self.ck.report(
                    Diagnostic::error(
                        format!("`Set` is built from a list, but this is a `{shown}`"),
                        arg.value.span,
                    )
                    .with_hint("write `Set([1, 2, 3])`"),
                );
                self.error_expr(span)
            }
        }
    }

    /// The text of a `Slice` or `SliceMut` value (`Slice[f32](len 4)`): the run-time object is a
    /// buffer's, so the checker says which name it shows under.
    pub(crate) fn show_slice(&self, value: Expr) -> Expr {
        let span = value.span;
        let which = i64::from(
            matches!(self.infer.shallow(&value.ty), Ty::Adt(id, _) if id == crate::types::SLICE_MUT_TYPE),
        );
        let kind = self.mk(hir::ExprKind::Lit(hir::Lit::Int(which)), Ty::INT, span);
        self.builtin_call(Builtin::BufShow, vec![value, kind], Ty::Str, span)
    }

    /// A call of a built-in operation with every argument given.
    pub fn builtin_call(&self, op: Builtin, args: Vec<Expr>, ty: Ty, span: Span) -> Expr {
        let call = hir::ExprKind::Call(Box::new(hir::Call {
            callee: Callee::builtin(op),
            type_args: Vec::new(),
            args: args.into_iter().map(hir::Arg::Value).collect(),
        }));
        self.mk(call, ty, span)
    }
}
