//! Type resolution, generic type instantiation, and rendering.

use colibri_syntax::ast::{self, TypeKind};
use colibri_syntax::{Diagnostic, Span};

use crate::deprecated::DeprKey;
use crate::suggest;
use crate::types::{ERROR_TYPE, ParamId, RESULT_TYPE, Ty, TypeId};

use super::{Checker, is_vec_name};

impl<'a> Checker<'a> {
    // ---- types ----

    /// Resolves a type written in source.
    pub fn resolve_type(&mut self, t: &ast::TypeExpr) -> Ty {
        match &t.kind {
            TypeKind::Named { path, args } => {
                // `player.Player` is the name `player.Player` in the scope (ARCHITECTURE §11.3).
                if path.len() == 1 {
                    return self.resolve_named(path[0].name.as_str(), args, t.span);
                }
                let name = path
                    .iter()
                    .map(|i| i.name.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                self.resolve_named(&name, args, t.span)
            }
            TypeKind::Tuple(items) if items.is_empty() => Ty::Unit,
            TypeKind::Tuple(items) => {
                Ty::Tuple(items.iter().map(|item| self.resolve_type(item)).collect())
            }
            TypeKind::Optional(inner) => match self.resolve_type(inner) {
                Ty::Error => Ty::Error,
                inner => Ty::Option(Box::new(inner)),
            },
            TypeKind::Weak(inner) => {
                self.resolve_type(inner);
                self.report(
                    Diagnostic::error("`weak` is only allowed on the fields of a class", t.span)
                        .with_hint("a weak reference is a field that does not keep its target alive: `parent: weak Node`"),
                );
                Ty::Error
            }
            TypeKind::Array { .. } => {
                self.unsupported("fixed-size array type", t.span);
                Ty::Error
            }
            TypeKind::Never => {
                self.report(
                    Diagnostic::error("`!` is only allowed as a return type", t.span).with_hint(
                        "write it after `->`: `fn die(msg: str) -> !` is a function that never returns",
                    ),
                );
                Ty::Error
            }
            TypeKind::Fn { params, ret } => {
                let params: Vec<Ty> = params.iter().map(|p| self.resolve_type(p)).collect();
                let ret = match ret {
                    Some(r) => self.resolve_ret_type(r),
                    None => Ty::Unit,
                };
                if params.iter().any(Ty::is_error) || ret.is_error() {
                    return Ty::Error;
                }
                Ty::Fn(params, Box::new(ret))
            }
            TypeKind::Error => Ty::Error,
        }
    }

    /// A type written after `->`: like [`Self::resolve_type`], but `!` is allowed.
    pub fn resolve_ret_type(&mut self, t: &ast::TypeExpr) -> Ty {
        match t.kind {
            TypeKind::Never => Ty::Never,
            _ => self.resolve_type(t),
        }
    }

    /// A type written as a name with optional type arguments.
    fn resolve_named(&mut self, name: &str, args: &[ast::TypeExpr], span: Span) -> Ty {
        if let Some(param) = self.scoped_param(name) {
            if !args.is_empty() {
                self.report(Diagnostic::error(
                    format!("the type parameter `{name}` takes no type arguments"),
                    span,
                ));
                return Ty::Error;
            }
            return param;
        }
        match name {
            "Self" => {
                return match self.self_ty.clone() {
                    Some(t) => t,
                    None => {
                        self.report(
                            Diagnostic::error(
                                "`Self` is only available inside an `impl` or an `interface`",
                                span,
                            )
                            .with_hint("write the type's name instead"),
                        );
                        Ty::Error
                    }
                };
            }
            "List" | "Set" | "Option" | "Map" => {
                return self.resolve_builtin_generic(name, args, span);
            }
            // `Range` is not reserved: a program's own `Range` type wins.
            "Range" if !self.type_ids.contains_key(name) => {
                return self.resolve_builtin_generic(name, args, span);
            }
            "Result" => return self.resolve_result(args, span),
            "ptr" if !self.type_ids.contains_key(name) && !self.aliases.contains_key(name) => {
                return self.resolve_ptr(args, span);
            }
            "cstr" if !self.type_ids.contains_key(name) && !self.aliases.contains_key(name) => {
                return self.resolve_cstr(args, span);
            }
            _ => {}
        }
        // A declaration of one of the prelude's thread types was refused (and said so): its uses
        // do not mean the prelude's type, and are not reported again.
        if crate::decls::is_thread_type_name(name) && self.poisoned_types.contains(name) {
            for a in args {
                self.resolve_type(a);
            }
            return Ty::Error;
        }
        // The prelude's own helper types (`__IterMap`, ..) can be named only inside the prelude.
        let hidden = name.starts_with("__") && !crate::prelude::in_prelude(span);
        if let Some(&id) = self
            .type_ids
            .get(name)
            .filter(|id| !(hidden && id.0 < crate::types::FIRST_USER_TYPE))
        {
            self.note_deprecated_use(DeprKey::Type(id), span);
            return self.instantiate_type(id, args, span);
        }
        if let Some(&alias) = self.aliases.get(name) {
            self.note_deprecated_use(DeprKey::Alias(alias), span);
            return self.alias_instance(alias, args, span);
        }
        if !args.is_empty() && !self.poisoned_types.contains(name) {
            let known = Ty::numeric_by_name(name).is_some()
                || matches!(name, "int" | "bool" | "str" | "char" | "Bytes");
            if known {
                self.report(Diagnostic::error(
                    format!("`{name}` takes no type arguments"),
                    span,
                ));
                return Ty::Error;
            }
        }
        match name {
            "bool" => Ty::Bool,
            "str" => Ty::Str,
            "Bytes" => Ty::Bytes,
            "char" => Ty::Char,
            _ if Ty::numeric_by_name(name).is_some() => {
                Ty::numeric_by_name(name).unwrap_or(Ty::Error)
            }
            _ if self.poisoned_types.contains(name) => Ty::Error,
            _ => {
                self.report_unknown_type(name, span);
                Ty::Error
            }
        }
    }

    /// `Result[T]` (shorthand for `Result[T, Error]`) and `Result[T, E]` (DESIGN §10.1).
    fn resolve_result(&mut self, args: &[ast::TypeExpr], span: Span) -> Ty {
        if !(1..=2).contains(&args.len()) {
            self.report(
                Diagnostic::error(
                    format!("`Result` takes 1 or 2 type arguments, found {}", args.len()),
                    span,
                )
                .with_hint("write `Result[T]` (the error is `Error`) or `Result[T, E]`"),
            );
            for a in args {
                self.resolve_type(a);
            }
            return Ty::Error;
        }
        let mut tys: Vec<Ty> = args.iter().map(|a| self.resolve_type(a)).collect();
        if tys.iter().any(Ty::is_error) {
            return Ty::Error;
        }
        if tys.len() == 1 {
            tys.push(Ty::Adt(ERROR_TYPE, Vec::new()));
        }
        Ty::Adt(RESULT_TYPE, tys)
    }

    /// `Name[args]` for a user-defined struct, enum, class or interface.
    fn instantiate_type(&mut self, id: TypeId, args: &[ast::TypeExpr], span: Span) -> Ty {
        let default_self = self.default_self.take();
        let def = &self.types[id.0 as usize];
        let (name, wanted, is_iface) = (
            def.display_name().into_owned(),
            def.params.len(),
            def.is_interface(),
        );
        // The least a use must write: the trailing parameters of an interface may have defaults.
        let required = if is_iface {
            self.type_extra[id.0 as usize]
                .generics
                .iter()
                .rposition(|g| g.default.is_none())
                .map_or(0, |last| last + 1)
        } else {
            wanted
        };
        if args.len() > wanted || args.len() < required {
            if required < wanted {
                self.report(
                    Diagnostic::error(
                        format!(
                            "`{name}` takes {required} to {wanted} type arguments, found {}",
                            args.len()
                        ),
                        span,
                    )
                    .with_hint(format!(
                        "the last {} can be left out, and then take their defaults",
                        wanted - required
                    )),
                );
            } else {
                self.report_type_arity(&name, wanted, args.len(), span);
            }
            for a in args {
                self.resolve_type(a);
            }
            return Ty::Error;
        }
        let mut tys: Vec<Ty> = args.iter().map(|a| self.resolve_type(a)).collect();
        if tys.iter().any(Ty::is_error) {
            return Ty::Error;
        }
        if tys.len() < wanted {
            match self.fill_defaults(id, &tys, default_self) {
                Some(full) => tys = full,
                None => {
                    self.report(
                        Diagnostic::error(
                            format!("`{name}` cannot be used as a type without its type arguments"),
                            span,
                        )
                        .with_hint(format!(
                            "its defaults mention `Self`, which only a bound (`T: {name}`) or an `impl {name} for Type` header can fill in; elsewhere write every argument"
                        )),
                    );
                    return Ty::Error;
                }
            }
        }
        if crate::types::is_buffer_family(id)
            && let Some((elem, at)) = tys.first().zip(args.first())
            && crate::types::buffer_elem_code(elem).is_none()
        {
            let shown = self.show_ty(elem);
            self.report(
                Diagnostic::error(
                    format!("a `{name}` cannot hold `{shown}`: its elements are numbers"),
                    at.span,
                )
                .with_hint(
                    "the element type is one of `f32`, `float`, `i32`, `int` and `u8`; use a `List` for anything else",
                ),
            );
            return Ty::Error;
        }
        if id == crate::types::ATOMIC_TYPE
            && let Some((elem, at)) = tys.first().zip(args.first())
            && crate::types::atomic_kind_code(elem).is_none()
        {
            let shown = self.show_ty(elem);
            self.report(
                Diagnostic::error(
                    format!("an `Atomic` cannot hold `{shown}`: it holds a `bool`, an `int` or a `float`"),
                    at.span,
                )
                .with_hint("a value of another type cannot change in one atomic step; share it through a `Mutex`"),
            );
            return Ty::Error;
        }
        if id == crate::types::RING_TYPE
            && let Some((elem, at)) = tys.first().zip(args.first())
            && crate::types::atomic_kind_code(elem).is_none()
            && !matches!(elem, Ty::Adt(..) | Ty::Error | Ty::Infer(_))
        {
            let shown = self.show_ty(elem);
            self.report(
                Diagnostic::error(
                    format!(
                        "a `Ring` cannot hold `{shown}`: it holds a `bool`, an `int`, a `float` or an instance of a class of those"
                    ),
                    at.span,
                )
                .with_hint("a queue of anything else allocates per element; use a `Channel`"),
            );
            return Ty::Error;
        }
        if id == crate::types::BUFFER_SLOT_TYPE {
            if let Some((elem, at)) = tys.first().zip(args.first())
                && crate::types::buffer_elem_code(elem).is_none()
            {
                let shown = self.show_ty(elem);
                self.report(
                    Diagnostic::error(
                        format!("a `BufferSlot` cannot hold `{shown}`: it hands over a `Buffer`, whose elements are numbers"),
                        at.span,
                    )
                    .with_hint(
                        "the element type is one of `f32`, `float`, `i32`, `int` and `u8`",
                    ),
                );
                return Ty::Error;
            }
            // `current()` gives a `Slice[T]`: the lent-type rules must run.
            self.slices_named = true;
        }
        if crate::types::is_slice_type(id) {
            self.slices_named = true;
        }
        let spans: Vec<Span> = args.iter().map(|a| a.span).collect();
        self.require_type_bounds(id, &tys, &spans, span);
        if is_iface {
            Ty::Dyn(id, tys)
        } else {
            Ty::Adt(id, tys)
        }
    }

    /// The type arguments of interface `id` once the trailing ones that `given` leaves out take
    /// their defaults, or `None` when a default needs a `Self` that nothing here gives.
    fn fill_defaults(&self, id: TypeId, given: &[Ty], default_self: Option<Ty>) -> Option<Vec<Ty>> {
        let generics = &self.type_extra[id.0 as usize].generics;
        let self_id = self.ifaces.get(&id)?.self_param.id;
        let mut map: Vec<(ParamId, Ty)> = generics
            .iter()
            .zip(given)
            .map(|(g, a)| (g.id, a.clone()))
            .collect();
        if let Some(s) = default_self {
            map.push((self_id, s));
        }
        let mut full = given.to_vec();
        for g in &generics[given.len()..] {
            let default = g.default.as_ref()?;
            let ty = default.subst(&map);
            if crate::ifaces::mentions(&ty, self_id) {
                return None;
            }
            map.push((g.id, ty.clone()));
            full.push(ty);
        }
        Some(full)
    }

    pub(crate) fn report_type_arity(
        &mut self,
        name: &str,
        wanted: usize,
        found: usize,
        span: Span,
    ) {
        let plural = if wanted == 1 { "" } else { "s" };
        let mut diag = Diagnostic::error(
            format!("`{name}` takes {wanted} type argument{plural}, found {found}"),
            span,
        );
        if wanted > 0 {
            let example: Vec<&str> = ["int", "str", "float", "bool"]
                .into_iter()
                .cycle()
                .take(wanted)
                .collect();
            diag = diag.with_hint(format!("write it like `{name}[{}]`", example.join(", ")));
        } else {
            diag = diag.with_hint(format!("`{name}` is not generic"));
        }
        self.report(diag);
    }

    /// `List[T]`, `Set[T]`, `Option[T]` and `Map[K, V]`.
    fn resolve_builtin_generic(&mut self, name: &str, args: &[ast::TypeExpr], span: Span) -> Ty {
        let wanted = if name == "Map" { 2 } else { 1 };
        if args.len() != wanted {
            let example = match name {
                "Map" => "Map[str, int]",
                "List" => "List[int]",
                "Range" => "Range[int]",
                "Set" => "Set[int]",
                _ => "Option[int]",
            };
            let plural = if wanted == 1 { "" } else { "s" };
            self.report(
                Diagnostic::error(
                    format!(
                        "`{name}` takes {wanted} type argument{plural}, found {}",
                        args.len()
                    ),
                    span,
                )
                .with_hint(format!("write it like `{example}`")),
            );
            for a in args {
                self.resolve_type(a);
            }
            return Ty::Error;
        }
        let tys: Vec<Ty> = args.iter().map(|a| self.resolve_type(a)).collect();
        if tys.iter().any(Ty::is_error) {
            return Ty::Error;
        }
        let mut tys = tys.into_iter();
        let mut next = || Box::new(tys.next().unwrap_or(Ty::Error));
        match name {
            "List" => Ty::List(next()),
            "Option" => Ty::Option(next()),
            "Range" => {
                let elem = next();
                if *elem != Ty::INT && !elem.is_error() {
                    self.report(
                        Diagnostic::error(
                            format!("`Range[{elem}]` is not supported: ranges are of `int`"),
                            args[0].span,
                        )
                        .with_hint("write `Range[int]`"),
                    );
                    return Ty::Error;
                }
                Ty::Range(elem)
            }
            "Set" => {
                let elem = next();
                self.require_hashable(&elem, "Set", args[0].span);
                Ty::Set(elem)
            }
            _ => {
                let (k, v) = (next(), next());
                self.require_hashable(&k, "Map", args[0].span);
                Ty::Map(k, v)
            }
        }
    }

    fn report_unknown_type(&mut self, name: &str, span: Span) {
        if let Some((alias, member)) = self.split_qualified(name)
            && let Some(diag) = self.unknown_member(alias, member, span)
        {
            self.report(diag);
            return;
        }
        let mut diag = Diagnostic::error(format!("unknown type `{name}`"), span);
        if let Some(hint) = self.names_only_hint(name.split('.').next().unwrap_or(name)) {
            self.report(diag.with_hint(hint));
            return;
        }
        if let Some(hint) = self.excluded_hint(self.cur_mod, name) {
            self.report(diag.with_hint(hint));
            return;
        }
        if is_vec_name(name) {
            self.report(diag.with_hint(format!(
                "the vector types are in the `vec` module: write `import vec` and then `vec.{name}`, or `import vec.{{{name}}}`"
            )));
            return;
        }
        let alias = match name {
            "String" | "string" | "Str" => Some("str"),
            "Int" | "Integer" | "integer" | "long" | "Long" => Some("int"),
            "Float" | "double" | "Double" | "f64" | "number" => Some("float"),
            "Bool" | "boolean" | "Boolean" => Some("bool"),
            "Char" | "character" => Some("char"),
            "Vec" | "Array" | "array" | "list" | "ArrayList" => Some("List[T]"),
            "HashMap" | "Dict" | "dict" | "map" | "Dictionary" => Some("Map[K, V]"),
            "HashSet" | "set" => Some("Set[T]"),
            "Option" | "Optional" | "Maybe" => Some("T?"),
            "void" | "Void" | "unit" | "Unit" => Some("()"),
            _ => None,
        };
        if let Some(alias) = alias {
            self.report(diag.with_hint(format!("in Colibri this type is written `{alias}`")));
            return;
        }
        let known = ["int", "float", "bool", "str", "char", "i64", "f64"];
        let declared = self
            .type_ids
            .keys()
            .chain(self.aliases.keys())
            .chain(self.poisoned_types.iter())
            .map(String::as_str)
            .filter(|n| {
                !n.starts_with("__")
                    || self
                        .type_ids
                        .get(*n)
                        .is_none_or(|id| id.0 >= crate::types::FIRST_USER_TYPE)
            });
        if let Some(s) = suggest::closest(name, known.into_iter().chain(declared)) {
            diag = diag.with_hint(format!("did you mean `{s}`?"));
        }
        self.report(diag);
    }

    /// [`Self::type_by_name`] for a name written at `span`: the prelude's own helper types
    /// (`__IterMap`, ..) can be named only inside the prelude.
    pub fn type_by_name_at(&mut self, name: &str, span: Span) -> Option<Ty> {
        if name.starts_with("__")
            && !crate::prelude::in_prelude(span)
            && self
                .type_ids
                .get(name)
                .is_some_and(|id| id.0 < crate::types::FIRST_USER_TYPE)
        {
            return None;
        }
        self.type_by_name(name)
    }

    /// The user-defined type or alias called `name` (without type arguments: a generic type
    /// is returned with none), if there is one.
    pub fn type_by_name(&mut self, name: &str) -> Option<Ty> {
        if let Some(&id) = self.type_ids.get(name) {
            return Some(if self.types[id.0 as usize].is_interface() {
                Ty::Dyn(id, Vec::new())
            } else {
                Ty::Adt(id, Vec::new())
            });
        }
        if let Some(&id) = self.aliases.get(name) {
            let alias = &self.alias_infos[id.0 as usize];
            // A generic alias cannot stand alone; it is usable only with its arguments.
            if !alias.generics.is_empty() {
                return Some(Ty::Error);
            }
            let span = alias.name_span;
            return Some(self.alias_instance(id, &[], span));
        }
        None
    }

    /// `ty` as shown in a message, with user-defined types by name.
    pub fn render(&self, ty: &Ty) -> String {
        ty.render(&self.types)
    }
}
