//! Collecting user-defined types (structs, enums, aliases) and `impl` blocks.
//!
//! Types are collected in two passes so they may refer to each other in any order: first every
//! name is declared, then fields, payloads and aliases are resolved.

use colibri_syntax::ast::{self, ItemKind, StructKind, VariantPayload};
use colibri_syntax::{Diagnostic, Span};

use crate::attrs::AttrSite;
use crate::checker::Checker;
use crate::deprecated::DeprKey;
use crate::generics::SigCtx;
use crate::hir::{FieldDef, TypeDef, TypeDefKind, VariantDef};
use crate::host::HOST_FILE;
use crate::modules::{AliasId, BASE, ModId, ModKind, TypeEntity};
use crate::suggest;
use crate::traits::{BoundRef, GenericParamInfo};
use crate::types::{MAX_TYPE_PARTS, ParamId, Ty, TypeId};

/// Names that cannot be redefined as types.
pub(crate) const BUILTIN_TYPES: &[&str] = &[
    "int", "float", "bool", "str", "char", "i8", "i16", "i32", "i64", "u8", "u16", "u32", "u64",
    "f32", "f64", "List", "Map", "Set", "Option", "Result", "ptr", "cstr", "Bytes",
];

/// The classes the prelude declares: a program cannot declare its own.
const PRELUDE_CLASSES: &[&str] = &[
    "Error",
    "Coroutine",
    "CoGroup",
    "Signal",
    "StrBuilder",
    "BytesBuilder",
    "Task",
    "Channel",
    "Shared",
    "Mutex",
    "Buffer",
    "Slice",
    "SliceMut",
    "Atomic",
    "ParamValues",
    "Ring",
    "BufferSlot",
];

/// The prelude classes of thread tasks.
pub(crate) fn is_thread_type_name(name: &str) -> bool {
    matches!(name, "Task" | "Channel" | "Shared" | "Mutex")
}

/// What HIR does not keep about a user type.
#[derive(Clone, Default)]
pub(crate) struct TypeExtra<'a> {
    /// The default of each struct field, parallel to its fields.
    pub defaults: Vec<Option<&'a ast::Expr>>,
    /// The type parameters, in order, with the bounds written on them.
    pub generics: Vec<GenericParamInfo>,
    /// The module that declares the type: where its field types and defaults are resolved.
    pub module: Option<ModId>,
    /// Whether each field is `pub` (exported from the package), parallel to the fields.
    pub field_public: Vec<bool>,
}

pub(crate) enum AliasState<'a> {
    Pending(&'a ast::TypeExpr),
    Resolving,
    /// The target type, written with the alias's own type parameters.
    Done(Ty),
}

pub(crate) struct AliasInfo<'a> {
    pub name: String,
    pub module: ModId,
    pub name_span: Span,
    pub generics: Vec<GenericParamInfo>,
    pub state: AliasState<'a>,
}

impl<'a> Checker<'a> {
    /// Pass one: registers the name of every struct, enum, interface and alias.
    pub(crate) fn declare_types(&mut self, items: &[&'a ast::Item]) {
        for item in items {
            match &item.kind {
                ItemKind::Struct(s) => {
                    let what = match s.kind {
                        StructKind::Struct => "struct",
                        StructKind::Class => "class",
                    };
                    if let Some(id) = self.declare_type(&s.name, what, &s.generics, item.public) {
                        let fields = Vec::new();
                        let host = item.span.file == HOST_FILE;
                        self.types[id.0 as usize].kind = match s.kind {
                            StructKind::Struct => TypeDefKind::Struct { fields },
                            StructKind::Class if host => TypeDefKind::HostClass,
                            StructKind::Class => TypeDefKind::Class { fields },
                        };
                        self.types[id.0 as usize].shared_host = host
                            && s.kind == StructKind::Class
                            && crate::host::is_shared_host(item);
                        self.types[id.0 as usize].io_class = host
                            && s.kind == StructKind::Class
                            && crate::host::is_io_class(item);
                        self.note_repr_attrs(id, item, s.kind == StructKind::Class);
                        self.declare_deprecation(DeprKey::Type(id), &s.name.name, &item.attrs);
                    }
                }
                ItemKind::Enum(e) => {
                    // `@module enum Error { .. }` in a host module's interface: the module's own
                    // enum (`fs.Error`), see `HostModule::register_module_enum`.
                    let own = item.attrs.iter().any(|a| a.name.name == "module")
                        && self.cur_mod != BASE
                        && self.mods[self.cur_mod.0 as usize].kind == ModKind::Host;
                    self.declaring_module_enum = own;
                    let declared = self.declare_type(&e.name, "enum", &e.generics, item.public);
                    self.declaring_module_enum = false;
                    if let Some(id) = declared {
                        self.declare_deprecation(DeprKey::Type(id), &e.name.name, &item.attrs);
                        self.types[id.0 as usize].kind = TypeDefKind::Enum {
                            variants: Vec::new(),
                        };
                        self.types[id.0 as usize].open = own;
                    }
                }
                ItemKind::Interface(i) => {
                    if let Some(id) =
                        self.declare_type(&i.name, "interface", &i.generics, item.public)
                    {
                        self.declare_deprecation(DeprKey::Type(id), &i.name.name, &item.attrs);
                        self.types[id.0 as usize].kind = TypeDefKind::Interface {
                            methods: Vec::new(),
                        };
                        self.declare_interface(id, i);
                    }
                }
                ItemKind::TypeAlias(t) if self.name_is_free(&t.name, "type alias") => {
                    let generics = self.type_params(&t.generics, false, false);
                    let id = AliasId(self.alias_infos.len() as u32);
                    self.alias_infos.push(AliasInfo {
                        name: t.name.name.clone(),
                        module: self.cur_mod,
                        name_span: t.name.span,
                        generics,
                        state: AliasState::Pending(&t.ty),
                    });
                    self.aliases.insert(t.name.name.clone(), id);
                    self.declare_deprecation(DeprKey::Alias(id), &t.name.name, &item.attrs);
                    self.export_type(&t.name.name, TypeEntity::Alias(id), item.public);
                }
                _ => {}
            }
        }
    }

    /// Allocates the type parameters of a type or alias. The bounds of a struct, enum or
    /// interface are resolved later (`define_type_bounds`, once every type has a name); an
    /// alias takes none.
    pub(crate) fn type_params(
        &mut self,
        decls: &[ast::GenericParam],
        bounds_allowed: bool,
        defaults_allowed: bool,
    ) -> Vec<GenericParamInfo> {
        let mut out: Vec<GenericParamInfo> = Vec::new();
        let mut defaulted: Option<&ast::GenericParam> = None;
        for d in decls {
            if d.default.is_some() && !defaults_allowed {
                self.refuse_default(d);
            }
            if defaults_allowed {
                match (&d.default, defaulted) {
                    (Some(_), None) => defaulted = Some(d),
                    (None, Some(first)) => {
                        let first_span = first.name.span;
                        self.report(
                            Diagnostic::error(
                                format!(
                                    "the type parameter `{}` needs a default, because an earlier parameter has one",
                                    d.name.name
                                ),
                                d.name.span,
                            )
                            .with_label(first_span, "the first parameter with a default")
                            .with_hint("parameters with a default come last, so a use can leave them out"),
                        );
                    }
                    _ => {}
                }
            }
            if out.iter().any(|g| g.name == d.name.name) {
                self.report(Diagnostic::error(
                    format!(
                        "the type parameter `{}` is declared more than once",
                        d.name.name
                    ),
                    d.name.span,
                ));
                continue;
            }
            if let Some(b) = d.bounds.first()
                && !bounds_allowed
            {
                self.report(
                    Diagnostic::error(
                        "a type alias takes no bounds on its type parameters",
                        b.span,
                    )
                    .with_hint(
                        "an alias takes the bounds of the type it names: `type S[T] = Sorted[T]` is enough when `Sorted` needs `T: Ord`",
                    ),
                );
            }
            out.push(GenericParamInfo {
                id: self.new_param(),
                name: d.name.name.clone(),
                span: d.name.span,
                bounds: Vec::new(),
                default: None,
            });
        }
        out
    }

    /// Reports a default type argument where the language does not take one.
    pub(crate) fn refuse_default(&mut self, d: &ast::GenericParam) {
        let Some(default) = &d.default else {
            return;
        };
        self.report(
            Diagnostic::error(
                format!(
                    "the type parameter `{}` cannot have a default",
                    d.name.name
                ),
                default.span,
            )
            .with_hint("only the type parameters of an interface take a default: `interface Add[R = Self] { .. }`"),
        );
    }

    /// The name of the named host module being declared, if the current module is one.
    fn declaring_host_module(&self) -> Option<String> {
        let info = &self.mods[self.cur_mod.0 as usize];
        (self.cur_mod != BASE && info.kind == ModKind::Host).then(|| info.name.clone())
    }

    /// Whether `name` can be declared as a type; reports a clash otherwise.
    fn name_is_free(&mut self, name: &ast::Ident, what: &str) -> bool {
        // A host module may declare its own `enum Error` (`fs.Error`, DESIGN §10.2): inside the
        // module it shadows the prelude's `Error`, which `Result[T]` still means. Nobody else
        // may reuse the name.
        let module_error = name.name == "Error" && what == "enum" && self.declaring_module_enum;
        if BUILTIN_TYPES.contains(&name.name.as_str())
            || (!module_error
                && !crate::prelude::in_prelude(name.span)
                && PRELUDE_CLASSES.contains(&name.name.as_str()))
        {
            let mut diag = Diagnostic::error(
                format!("`{}` is a built-in type and cannot be redefined", name.name),
                name.span,
            );
            if is_thread_type_name(&name.name) {
                diag = diag.with_hint(
                    "`Task`, `Channel`, `Shared` and `Mutex` are the names of the types of thread tasks; pick another name, such as `Job` or `Queue`",
                );
            }
            self.report(diag);
            // Uses of the name later in this scope are not a second mistake.
            self.poisoned_types.insert(name.name.clone());
            return false;
        }
        let previous = self
            .type_ids
            .get(&name.name)
            .filter(|&&id| {
                // A module's own enum shares its name with the prelude's `Error`.
                if self.declaring_module_enum && id == crate::types::ERROR_TYPE {
                    return false;
                }
                // A named host module's type is its own: it hides a type of the same name
                // that the default host module declares (the embedder's `Child` and
                // `process.Child`), inside that module. Everywhere else the two are told
                // apart by the module name.
                !(self.declaring_host_module().is_some()
                    && id.0 >= crate::types::FIRST_USER_TYPE
                    && self.type_extra[id.0 as usize].module == Some(BASE))
            })
            .map(|id| self.types[id.0 as usize].span)
            .or_else(|| {
                self.aliases
                    .get(&name.name)
                    .map(|a| self.alias_infos[a.0 as usize].name_span)
            });
        if previous.is_some() || self.poisoned_types.contains(&name.name) {
            let mut diag = Diagnostic::error(
                format!("the type `{}` is defined more than once", name.name),
                name.span,
            );
            if let Some(prev) = previous {
                diag = diag.with_label(prev, "first defined here");
            }
            self.report(diag.with_hint(format!("a {what} and a type share one namespace")));
            return false;
        }
        true
    }

    fn declare_type(
        &mut self,
        name: &ast::Ident,
        what: &str,
        generics: &[ast::GenericParam],
        public: bool,
    ) -> Option<TypeId> {
        if !self.name_is_free(name, what) {
            return None;
        }
        let generics = self.type_params(generics, true, what == "interface");
        let id = TypeId(self.types.len() as u32);
        self.types.push(TypeDef {
            name: name.name.clone(),
            span: name.span,
            params: generics.iter().map(|g| g.id).collect(),
            // What a named host module declares is that module's own.
            module: self.declaring_host_module(),
            open: false,
            shared_host: false,
            io_class: false,
            kind: TypeDefKind::Struct { fields: Vec::new() },
        });
        self.type_extra.push(TypeExtra {
            defaults: Vec::new(),
            generics,
            module: Some(self.cur_mod),
            field_public: Vec::new(),
        });
        self.type_ids.insert(name.name.clone(), id);
        self.export_type(&name.name, TypeEntity::Adt(id), public);
        Some(id)
    }

    /// Pass two: resolves fields, payloads, interface signatures and aliases of one group of
    /// items that share a scope (the base, or one module).
    pub(crate) fn define_types(&mut self, items: &[&'a ast::Item]) {
        self.define_adts(items);
        self.define_interfaces(items);
        self.define_aliases();
        let mut from = self.infinite_checked;
        self.check_infinite_sizes(&mut from);
    }

    /// Structs and enums: fields and payloads.
    pub(crate) fn define_adts(&mut self, items: &[&'a ast::Item]) {
        for item in items {
            match &item.kind {
                ItemKind::Struct(s) => {
                    if let Some(id) = self.own_type(&s.name) {
                        let mark = self.enter_type_params(id);
                        self.define_struct(id, s);
                        self.leave_generics(mark);
                    }
                }
                ItemKind::Enum(e) => {
                    if let Some(id) = self.own_type(&e.name) {
                        let mark = self.enter_type_params(id);
                        self.define_enum(id, e);
                        self.leave_generics(mark);
                    }
                }
                _ => {}
            }
        }
    }

    /// Resolves the default type arguments of interfaces (`interface Add[R = Self]`). A default
    /// may mention `Self` and the parameters before it. It runs once every type has a name and
    /// every import is bound, before any bound is resolved, so a bound `T: Add` finds the defaults.
    pub(crate) fn define_type_defaults(&mut self, items: &[&'a ast::Item]) {
        for item in items {
            let ItemKind::Interface(i) = &item.kind else {
                continue;
            };
            if i.generics.iter().all(|g| g.default.is_none()) {
                continue;
            }
            let Some(id) = self.own_type(&i.name) else {
                continue;
            };
            let Some(self_ty) = self.ifaces.get(&id).map(|f| f.self_param.ty()) else {
                continue;
            };
            let mut generics = self.type_extra[id.0 as usize].generics.clone();
            let saved = self.self_ty.replace(self_ty);
            for decl in &i.generics {
                let Some(written) = &decl.default else {
                    continue;
                };
                let Some(at) = generics
                    .iter()
                    .position(|g| g.name == decl.name.name && g.span == decl.name.span)
                else {
                    continue;
                };
                let mark = self.enter_generics(&generics[..at]);
                let ty = self.resolve_type(written);
                self.leave_generics(mark);
                if !ty.is_error() {
                    generics[at].default = Some(ty);
                }
            }
            self.self_ty = saved;
            if let Some(iface) = self.ifaces.get_mut(&id) {
                iface.generics = generics.clone();
            }
            self.type_extra[id.0 as usize].generics = generics;
        }
    }

    /// Resolves the bounds written on the type parameters of structs, enums and interfaces
    /// (`struct Sorted[T: Ord]`). It runs once every type has a name and every import is bound,
    /// and before any field or signature is resolved, so each use of a type finds its bounds.
    pub(crate) fn define_type_bounds(&mut self, items: &[&'a ast::Item]) {
        for item in items {
            let (name, decls) = match &item.kind {
                ItemKind::Struct(s) => (&s.name, &s.generics),
                ItemKind::Enum(e) => (&e.name, &e.generics),
                ItemKind::Interface(i) => (&i.name, &i.generics),
                _ => continue,
            };
            if decls.iter().all(|g| g.bounds.is_empty()) {
                continue;
            }
            let Some(id) = self.own_type(name) else {
                continue;
            };
            let mark = self.enter_type_params(id);
            let mut generics = self.type_extra[id.0 as usize].generics.clone();
            for (info, decl) in generics.iter_mut().zip(decls.iter()) {
                let bounded = info.ty();
                let bounds: Vec<_> = decl
                    .bounds
                    .iter()
                    .filter_map(|b| self.resolve_bound(b, bounded.clone()))
                    .collect();
                self.param_bounds.insert(info.id, bounds.clone());
                info.bounds = bounds;
            }
            self.leave_generics(mark);
            if let Some(iface) = self.ifaces.get_mut(&id) {
                iface.generics = generics.clone();
            }
            self.type_extra[id.0 as usize].generics = generics;
        }
    }

    /// A type parameter of an `impl` header that is a type argument of `t` takes the bounds the
    /// type declares for that parameter: `impl[T] Sorted[T]` is `impl[T: Ord] Sorted[T]` when
    /// `struct Sorted[T: Ord]`. (A function must still write the bound: `fn f[T](s: Sorted[T])`
    /// is an error, as a bound on a function's own parameter always is.)
    fn imply_bounds(&mut self, t: &ast::TypeExpr, generics: &mut [GenericParamInfo]) {
        let ast::TypeKind::Named { path, args } = &t.kind else {
            return;
        };
        let name = path
            .iter()
            .map(|i| i.name.as_str())
            .collect::<Vec<_>>()
            .join(".");
        let Some(&id) = self.type_ids.get(&name) else {
            return;
        };
        let declared = self.type_extra[id.0 as usize].generics.clone();
        if declared.iter().all(|g| g.bounds.is_empty()) {
            return;
        }
        // Which impl parameter each type parameter was given, when it is given one by name.
        let mut map: Vec<(crate::types::ParamId, Ty)> = Vec::new();
        for (g, a) in declared.iter().zip(args) {
            if let ast::TypeKind::Named { path, args } = &a.kind
                && let [one] = path.as_slice()
                && args.is_empty()
                && let Some(ty @ Ty::Param(..)) = self.scoped_param(&one.name)
            {
                map.push((g.id, ty));
            }
        }
        for g in &declared {
            let Some((_, Ty::Param(pid, _))) = map.iter().find(|(id, _)| *id == g.id).cloned()
            else {
                continue;
            };
            for b in &g.bounds {
                let bound = BoundRef {
                    iface: b.iface,
                    args: b.args.iter().map(|a| a.subst(&map)).collect(),
                    span: b.span,
                    implied: true,
                };
                if let Some(info) = generics.iter_mut().find(|x| x.id == pid)
                    && !info
                        .bounds
                        .iter()
                        .any(|x| x.iface == bound.iface && x.args == bound.args)
                {
                    info.bounds.push(bound.clone());
                    self.param_bounds.entry(pid).or_default().push(bound);
                }
            }
        }
    }

    /// Requires what the type `id` declares of its type parameters (`struct Sorted[T: Ord]`)
    /// of the arguments `args` it is given; `spans` say where each was written. Decided at
    /// once, or when every declaration is collected.
    pub(crate) fn require_type_bounds(
        &mut self,
        id: TypeId,
        args: &[Ty],
        spans: &[Span],
        at: Span,
    ) {
        let Some(obligations) =
            self.type_bound_obligations(id, args, |i| spans.get(i).copied().unwrap_or(at))
        else {
            return;
        };
        for ob in obligations {
            self.require(ob);
        }
    }

    /// The requirements the bounds of type `id` make of `args`, if it has any.
    pub(crate) fn type_bound_obligations(
        &self,
        id: TypeId,
        args: &[Ty],
        span_of: impl Fn(usize) -> Span,
    ) -> Option<Vec<crate::obligations::Obligation>> {
        let generics = &self.type_extra.get(id.0 as usize)?.generics;
        if generics.iter().all(|g| g.bounds.is_empty()) {
            return None;
        }
        let map = Self::param_map(generics, args);
        let name = self.types[id.0 as usize].name.clone();
        let mut out = Vec::new();
        for (i, g) in generics.iter().enumerate() {
            let Some(ty) = args.get(i) else { continue };
            for b in &g.bounds {
                out.push(crate::obligations::Obligation {
                    ty: ty.clone(),
                    iface: b.iface,
                    args: b.args.iter().map(|a| a.subst(&map)).collect(),
                    span: span_of(i),
                    origin: crate::obligations::Origin::TypeBound {
                        ty: name.clone(),
                        param: g.name.clone(),
                        bound_span: b.span,
                    },
                });
            }
        }
        Some(out)
    }

    /// Interfaces last: their signatures may name any type.
    pub(crate) fn define_interfaces(&mut self, items: &[&'a ast::Item]) {
        for item in items {
            if let ItemKind::Interface(i) = &item.kind
                && let Some(id) = self.own_type(&i.name)
            {
                self.define_interface(id, i);
            }
        }
    }

    /// Reports errors in aliases nobody uses, too.
    pub(crate) fn define_aliases(&mut self) {
        let mut ids: Vec<AliasId> = self.aliases.values().copied().collect();
        ids.sort_by_key(|a| a.0);
        for id in ids {
            self.alias_body(id);
        }
    }

    /// Checks the types declared since the last call (`from` is where to start; it moves).
    pub(crate) fn check_infinite_sizes(&mut self, from: &mut usize) {
        for t in *from..self.types.len() {
            self.check_infinite_size(TypeId(t as u32));
        }
        *from = self.types.len();
        self.infinite_checked = *from;
    }

    /// The type declared by exactly this name (not an earlier one it clashed with).
    fn own_type(&self, name: &ast::Ident) -> Option<TypeId> {
        let &id = self.type_ids.get(&name.name)?;
        (self.types[id.0 as usize].span == name.span).then_some(id)
    }

    /// Puts the type parameters of type `id` in scope.
    pub(crate) fn enter_type_params(&mut self, id: TypeId) -> usize {
        let generics = self.type_extra[id.0 as usize].generics.clone();
        self.enter_generics(&generics)
    }

    fn define_struct(&mut self, id: TypeId, s: &'a ast::StructDecl) {
        let is_class = s.kind == StructKind::Class;
        if self.types[id.0 as usize].is_host_class() {
            // Declared in the host interface, which has no fields to resolve.
            return;
        }
        let mut fields: Vec<FieldDef> = Vec::new();
        let mut defaults = Vec::new();
        let mut field_public = Vec::new();
        // Fields of a host struct belong to the host: all of them are visible.
        let host = self.types[id.0 as usize].span.file == HOST_FILE;
        for f in &s.fields {
            if let Some(prev) = fields.iter().find(|d| d.name == f.name.name) {
                let prev_span = prev.span;
                self.report(
                    Diagnostic::error(
                        format!("the field `{}` is declared more than once", f.name.name),
                        f.name.span,
                    )
                    .with_label(prev_span, "first declared here"),
                );
                continue;
            }
            let key = DeprKey::Field(id, fields.len() as u32);
            let (ty, weak) = self.with_depr_ctx(&[DeprKey::Type(id), key], |ck| {
                ck.resolve_field_type(&f.ty, is_class)
            });
            let owner = self.types[id.0 as usize].display_name().into_owned();
            self.check_field_lent(&ty, &owner, &f.name.name, f.name.span);
            let (rename, skip, skip_none, describe) = self.field_attrs(f, &ty, key);
            fields.push(FieldDef {
                name: f.name.name.clone(),
                ty,
                span: f.name.span,
                weak,
                default: None,
                rename,
                skip,
                skip_none,
                describe,
            });
            defaults.push(f.default.as_ref());
            field_public.push(f.public || host);
        }
        self.check_field_keys(&fields);
        if !self.has_cast_field && fields.iter().any(|f| f.name == "cast") {
            self.has_cast_field = true;
        }
        self.types[id.0 as usize].kind = if is_class {
            TypeDefKind::Class { fields }
        } else {
            TypeDefKind::Struct { fields }
        };
        self.type_extra[id.0 as usize].defaults = defaults;
        self.type_extra[id.0 as usize].field_public = field_public;
    }

    /// Reads `@rename("key")`, `@skip`, `@skip_none` and `@describe("text")` on a field (DESIGN §7.5); anything else is not
    /// supported on a field. A skipped field must be buildable without the JSON: it needs a
    /// default value or an optional type (it is `none`).
    fn field_attrs(
        &mut self,
        f: &'a ast::Field,
        ty: &Ty,
        key: DeprKey,
    ) -> (Option<String>, bool, bool, Option<String>) {
        let mut rename: Option<String> = None;
        let mut skip = false;
        let mut skip_none = false;
        let mut describe: Option<String> = None;
        for attr in &f.attrs {
            match attr.name.name.as_str() {
                "rename" => match attr.args.as_slice() {
                    [e] if crate::ffi::plain_string(e).is_some() => {
                        let key = crate::ffi::plain_string(e).unwrap_or_default();
                        if rename.is_some() {
                            self.report(Diagnostic::error("a field has one `@rename`", attr.span));
                        } else if key.is_empty() {
                            self.report(Diagnostic::error(
                                "`@rename` needs a name that is not empty",
                                attr.span,
                            ));
                        } else {
                            rename = Some(key);
                        }
                    }
                    _ => self.report(
                        Diagnostic::error("`@rename` takes the new name as a string", attr.span)
                            .with_hint("write `@rename(\"user_id\") id: int`"),
                    ),
                },
                "skip" => {
                    if !attr.args.is_empty() {
                        self.report(Diagnostic::error("`@skip` takes no arguments", attr.span));
                    }
                    skip = true;
                }
                "skip_none" => {
                    if !attr.args.is_empty() {
                        self.report(Diagnostic::error(
                            "`@skip_none` takes no arguments",
                            attr.span,
                        ));
                    }
                    skip_none = true;
                }
                "describe" => match attr.args.as_slice() {
                    [e] if crate::ffi::plain_string(e).is_some() => {
                        if describe.is_some() {
                            self.report(Diagnostic::error(
                                "a field has one `@describe`",
                                attr.span,
                            ));
                        } else {
                            describe = crate::ffi::plain_string(e);
                        }
                    }
                    _ => self.report(
                        Diagnostic::error(
                            "`@describe` takes the description as a string",
                            attr.span,
                        )
                        .with_hint("write `@describe(\"what the field holds\") name: str`"),
                    ),
                },
                "deprecated" => {}
                _ => self.unknown_attribute(attr, AttrSite::Field),
            }
        }
        self.declare_deprecation(key, &f.name.name, &f.attrs);
        if skip && f.default.is_none() && !matches!(ty, Ty::Option(_)) {
            self.report(
                Diagnostic::error(
                    format!(
                        "the `@skip` field `{}` needs a default value, because `json.decode` cannot read it",
                        f.name.name
                    ),
                    f.name.span,
                )
                .with_hint(format!(
                    "write `@skip {}: ... = <default>`, or make the type optional",
                    f.name.name
                )),
            );
        }
        if skip && rename.is_some() {
            self.report(Diagnostic::error(
                "a `@skip` field has no key, so `@rename` does nothing on it",
                f.name.span,
            ));
        }
        if skip_none && !skip && !matches!(ty, Ty::Option(_)) {
            self.report(
                Diagnostic::error(
                    format!(
                        "the `@skip_none` field `{}` is not optional, so it is never `none`",
                        f.name.name
                    ),
                    f.name.span,
                )
                .with_hint(format!("make the type optional: `{}: T?`", f.name.name)),
            );
        }
        if skip_none && skip {
            self.report(Diagnostic::error(
                "a `@skip` field is never written, so `@skip_none` does nothing on it",
                f.name.span,
            ));
        }
        (rename, skip, skip_none, describe)
    }

    /// Two fields that serialize under the same key would overwrite each other.
    fn check_field_keys(&mut self, fields: &[FieldDef]) {
        for (i, f) in fields.iter().enumerate().filter(|(_, f)| !f.skip) {
            if let Some(prev) = fields[..i].iter().find(|p| !p.skip && p.key() == f.key()) {
                let prev_span = prev.span;
                self.report(
                    Diagnostic::error(
                        format!(
                            "the fields `{}` and `{}` both serialize as `{}`",
                            prev.name,
                            f.name,
                            f.key()
                        ),
                        f.span,
                    )
                    .with_label(prev_span, "the same key here"),
                );
            }
        }
    }

    fn define_enum(&mut self, id: TypeId, e: &'a ast::EnumDecl) {
        let mut variants: Vec<VariantDef> = Vec::new();
        for v in &e.variants {
            if let Some(prev) = variants.iter().find(|d| d.name == v.name.name) {
                let prev_span = prev.span;
                self.report(
                    Diagnostic::error(
                        format!("the variant `{}` is declared more than once", v.name.name),
                        v.name.span,
                    )
                    .with_label(prev_span, "first declared here"),
                );
                continue;
            }
            let (fields, named) = match &v.payload {
                VariantPayload::Unit => (Vec::new(), false),
                VariantPayload::Positional(tys) => {
                    let owner = format!(
                        "{}.{}",
                        self.types[id.0 as usize].display_name(),
                        v.name.name
                    );
                    let fields = tys
                        .iter()
                        .enumerate()
                        .map(|(i, t)| {
                            let ty = self.resolve_type(t);
                            self.check_field_lent(&ty, &owner, &i.to_string(), t.span);
                            (i, t, ty)
                        })
                        .collect::<Vec<_>>()
                        .into_iter()
                        .map(|(i, t, ty)| FieldDef {
                            name: i.to_string(),
                            ty,
                            span: t.span,
                            weak: false,
                            default: None,
                            rename: None,
                            skip: false,
                            skip_none: false,
                            describe: None,
                        })
                        .collect();
                    (fields, false)
                }
                VariantPayload::Named(named) => {
                    let mut fields: Vec<FieldDef> = Vec::new();
                    for f in named {
                        if fields.iter().any(|d| d.name == f.name.name) {
                            self.report(Diagnostic::error(
                                format!("the field `{}` is declared more than once", f.name.name),
                                f.name.span,
                            ));
                            continue;
                        }
                        let ty = self.resolve_type(&f.ty);
                        let owner = format!(
                            "{}.{}",
                            self.types[id.0 as usize].display_name(),
                            v.name.name
                        );
                        self.check_field_lent(&ty, &owner, &f.name.name, f.name.span);
                        fields.push(FieldDef {
                            name: f.name.name.clone(),
                            ty,
                            span: f.name.span,
                            weak: false,
                            default: None,
                            rename: None,
                            skip: false,
                            skip_none: false,
                            describe: None,
                        });
                    }
                    (fields, true)
                }
            };
            variants.push(VariantDef {
                name: v.name.name.clone(),
                span: v.name.span,
                fields,
                named,
            });
        }
        self.types[id.0 as usize].kind = TypeDefKind::Enum { variants };
    }

    /// The type of a declared field and whether it is `weak`. A `weak T` field (DESIGN §11.5)
    /// is only allowed in a class and only for a class `T`; its type is `T`.
    fn resolve_field_type(&mut self, t: &ast::TypeExpr, is_class: bool) -> (Ty, bool) {
        let ast::TypeKind::Weak(inner) = &t.kind else {
            return (self.resolve_type(t), false);
        };
        let ty = self.resolve_type(inner);
        if ty.is_error() {
            return (Ty::Error, false);
        }
        if !is_class {
            self.report(
                Diagnostic::error("only a class can have a `weak` field", t.span)
                    .with_hint("a struct is copied, so a weak reference in it would be too; hold the weak reference in a class"),
            );
            return (Ty::Error, false);
        }
        if let Ty::Adt(id, _) = &ty
            && self.types[id.0 as usize].is_host_class()
        {
            let shown = self.render(&ty);
            self.report(
                Diagnostic::error(
                    format!("`weak` cannot refer to the host class `{shown}`"),
                    t.span,
                )
                .with_hint(
                    "the host decides how long its objects live; ask it with `alive()` instead",
                ),
            );
            return (Ty::Error, false);
        }
        let target_is_class = matches!(&ty, Ty::Adt(id, _) if self.types[id.0 as usize].is_class());
        if !target_is_class {
            let shown = self.render(&ty);
            self.report(
                Diagnostic::error(format!("`weak` needs a class, but `{shown}` is not one"), t.span)
                    .with_hint("only class objects have an identity to refer to weakly; other values are plain values"),
            );
            return (Ty::Error, false);
        }
        (ty, true)
    }

    /// The type an alias stands for, written with the alias's own type parameters, resolving
    /// it on first use (in the module that declares it).
    pub(crate) fn alias_body(&mut self, id: AliasId) -> Ty {
        let info = &mut self.alias_infos[id.0 as usize];
        match std::mem::replace(&mut info.state, AliasState::Resolving) {
            AliasState::Done(ty) => {
                info.state = AliasState::Done(ty.clone());
                ty
            }
            AliasState::Resolving => {
                let span = info.name_span;
                let name = info.name.clone();
                info.state = AliasState::Done(Ty::Error);
                self.report(
                    Diagnostic::error(format!("the type alias `{name}` refers to itself"), span)
                        .with_hint(
                            "an alias is another name for a type, so it cannot contain itself",
                        ),
                );
                Ty::Error
            }
            AliasState::Pending(target) => {
                let generics = info.generics.clone();
                let module = info.module;
                let back = self.enter_module(module);
                let mark = self.enter_generics(&generics);
                let saved = self.self_ty.take();
                let outer = self.implying.replace(id);
                let mut ty = self.resolve_type(target);
                if ty.parts_up_to(&[], MAX_TYPE_PARTS + 1) > MAX_TYPE_PARTS {
                    let span = self.alias_infos[id.0 as usize].name_span;
                    let name = self.alias_infos[id.0 as usize].name.clone();
                    self.report_type_too_large(&name, span);
                    ty = Ty::Error;
                }
                self.implying = outer;
                self.self_ty = saved;
                self.leave_generics(mark);
                self.enter_module(back);
                self.alias_infos[id.0 as usize].state = AliasState::Done(ty.clone());
                ty
            }
        }
    }

    /// `Alias[args]`: the aliased type with the arguments substituted.
    pub(crate) fn alias_instance(&mut self, id: AliasId, args: &[ast::TypeExpr], span: Span) -> Ty {
        let generics = self.alias_infos[id.0 as usize].generics.clone();
        if args.len() != generics.len() {
            let name = self.alias_infos[id.0 as usize].name.clone();
            self.report_type_arity(&name, generics.len(), args.len(), span);
            for a in args {
                self.resolve_type(a);
            }
            return Ty::Error;
        }
        let tys: Vec<Ty> = args.iter().map(|a| self.resolve_type(a)).collect();
        let body = self.alias_body(id);
        if tys.iter().any(Ty::is_error) {
            return Ty::Error;
        }
        // The bounds the alias took from the type it names (its parameters were given before the
        // body was resolved, so read them again now).
        let generics = self.alias_infos[id.0 as usize].generics.clone();
        let map = Self::param_map(&generics, &tys);
        let (alias, underlying) = (
            self.alias_infos[id.0 as usize].name.clone(),
            self.underlying_name(&body),
        );
        for (i, g) in generics.iter().enumerate() {
            for b in &g.bounds {
                let ob = crate::obligations::Obligation {
                    ty: tys[i].clone(),
                    iface: b.iface,
                    args: b.args.iter().map(|a| a.subst(&map)).collect(),
                    span: args[i].span,
                    origin: crate::obligations::Origin::AliasBound {
                        alias: alias.clone(),
                        underlying: underlying.clone(),
                        param: g.name.clone(),
                        bound_span: b.span,
                    },
                };
                self.require(ob);
            }
        }
        // The arguments may stand for several parts each, and the body may use each more than
        // once: the size is known before the type is built.
        let sizes: Vec<(ParamId, usize)> = map
            .iter()
            .map(|(p, t)| (*p, t.parts_up_to(&[], MAX_TYPE_PARTS + 1)))
            .collect();
        if body.parts_up_to(&sizes, MAX_TYPE_PARTS + 1) > MAX_TYPE_PARTS {
            self.report_type_too_large(&alias, span);
            return Ty::Error;
        }
        body.subst(&map)
    }

    /// An alias, or a use of one, that stands for a type of more parts than checking allows
    /// ([`MAX_TYPE_PARTS`]).
    fn report_type_too_large(&mut self, alias: &str, span: Span) {
        self.report(
            Diagnostic::error(
                format!(
                    "the type alias `{alias}` stands for a type that is too large here (more than {MAX_TYPE_PARTS} parts)"
                ),
                span,
            )
            .with_hint("give the pieces a name with a `struct`"),
        );
    }

    /// The name of the type an alias stands for, without arguments, for messages.
    fn underlying_name(&self, ty: &Ty) -> String {
        match ty {
            Ty::Adt(id, _) | Ty::Dyn(id, _) => {
                self.types[id.0 as usize].display_name().into_owned()
            }
            Ty::Map(..) => "Map".to_string(),
            Ty::Set(_) => "Set".to_string(),
            other => self.render(other),
        }
    }

    /// A struct that contains itself by value could never be built.
    fn check_infinite_size(&mut self, id: TypeId) {
        let def = &self.types[id.0 as usize];
        if !matches!(def.kind, TypeDefKind::Struct { .. }) {
            return;
        }
        let mut seen = std::collections::HashSet::new();
        let mut active = Vec::new();
        let mut outcome = SizeCheck::Ok;
        for f in def.fields() {
            match self.contains_by_value(&f.ty, id, &mut active, &mut seen) {
                SizeCheck::Ok => {}
                SizeCheck::Cycle => {
                    outcome = SizeCheck::Cycle;
                    break;
                }
                SizeCheck::BudgetExceeded => {
                    outcome = SizeCheck::BudgetExceeded;
                }
            }
        }
        let (name, span) = (def.name.clone(), def.span);
        match outcome {
            SizeCheck::Ok => {}
            SizeCheck::Cycle => {
                self.report(
                    Diagnostic::error(format!("the struct `{name}` contains itself"), span)
                        .with_hint(
                            "a struct is stored by value, so it would have infinite size; enums may be recursive",
                        ),
                );
            }
            SizeCheck::BudgetExceeded => {
                self.report(
                    Diagnostic::error(
                        format!("the struct `{name}` expands too deeply to check for cycles"),
                        span,
                    )
                    .with_hint("simplify the nested generic struct or tuple types in its fields"),
                );
            }
        }
    }

    /// Whether a value of `ty` holds a struct of `target` inside itself, by value: directly, in
    /// a tuple, or in the fields of a struct. A generic struct is looked at with its arguments
    /// filled in (`Wrap[Bad]` has the field `x: Bad`), so `struct Bad { w: Wrap[Bad] }` counts.
    fn contains_by_value(
        &self,
        ty: &Ty,
        target: TypeId,
        active: &mut Vec<TypeId>,
        seen: &mut std::collections::HashSet<Ty>,
    ) -> SizeCheck {
        // Instantiating a generic struct can keep producing new types (`P[T]` holding `Q[P[T]]`
        // holding `P[Q[P[T]]]` ...); cap how many times the same generic struct may repeat with
        // distinct arguments along one active path, above the parser's nesting limit, and also cap
        // total visited instantiations and type size to prevent exponential tuple-doubling blowups.
        const POLY_DEPTH: usize = 128;
        const MAX_TYPE_SIZE: usize = 256;
        const MAX_TYPES_VISITED: usize = 1024;
        match ty {
            Ty::Tuple(items) => {
                if type_size(ty, MAX_TYPE_SIZE) > MAX_TYPE_SIZE {
                    return SizeCheck::BudgetExceeded;
                }
                let mut res = SizeCheck::Ok;
                for t in items {
                    match self.contains_by_value(t, target, active, seen) {
                        SizeCheck::Ok => {}
                        SizeCheck::Cycle => return SizeCheck::Cycle,
                        SizeCheck::BudgetExceeded => res = SizeCheck::BudgetExceeded,
                    }
                }
                res
            }
            Ty::Adt(id, _) if *id == target => SizeCheck::Cycle,
            // A class is held by reference, so it never makes a struct infinite.
            Ty::Adt(id, _) if self.types[id.0 as usize].is_class() => SizeCheck::Ok,
            Ty::Adt(id, args) => {
                // The same instantiation twice is either a cycle that does not pass through
                // `target` or work already done.
                if seen.contains(ty) {
                    return SizeCheck::Ok;
                }
                if seen.len() >= MAX_TYPES_VISITED || type_size(ty, MAX_TYPE_SIZE) > MAX_TYPE_SIZE {
                    return SizeCheck::BudgetExceeded;
                }
                if active.iter().filter(|&&i| i == *id).count() >= POLY_DEPTH {
                    return SizeCheck::Cycle;
                }
                seen.insert(ty.clone());
                active.push(*id);
                let def = &self.types[id.0 as usize];
                let map = Self::param_map_of(def, args);
                // Kept in `seen` afterwards: a type that was looked at and did not lead to
                // `target` will not do so the second time either, and looking again would
                // make a wide generic declaration cost exponentially.
                let mut res = SizeCheck::Ok;
                for f in def.fields() {
                    match self.contains_by_value(&f.ty.subst(&map), target, active, seen) {
                        SizeCheck::Ok => {}
                        SizeCheck::Cycle => {
                            res = SizeCheck::Cycle;
                            break;
                        }
                        SizeCheck::BudgetExceeded => res = SizeCheck::BudgetExceeded,
                    }
                }
                active.pop();
                res
            }
            _ => SizeCheck::Ok,
        }
    }

    // ---- impl blocks ----

    pub(crate) fn collect_impl(&mut self, decl: &'a ast::ImplDecl, item: &'a ast::Item) {
        let (mut generics, mark) = self.declare_generics(&decl.generics);
        // The header of an `impl` for `struct Sorted[T: Ord]` has the bound without writing it.
        self.imply_bounds(&decl.target, &mut generics);
        if let Some(iface) = &decl.interface {
            self.imply_bounds(iface, &mut generics);
        }
        // `Self` is not available in the header: it is what the header says.
        let saved = self.self_ty.take();
        // Writing the name of a deprecated type in the header of its own `impl` is no use.
        self.depr_mute += 1;
        let target = self.resolve_type(&decl.target);
        self.depr_mute -= 1;
        match &decl.interface {
            Some(iface) => self.collect_iface_impl(decl, item, iface, target, &generics),
            None => self.collect_inherent_impl(decl, target, &generics),
        }
        self.self_ty = saved;
        self.leave_generics(mark);
    }

    fn collect_inherent_impl(
        &mut self,
        decl: &'a ast::ImplDecl,
        target: Ty,
        generics: &[GenericParamInfo],
    ) {
        let owner = match &target {
            Ty::Adt(id, _) => *id,
            Ty::Error => return,
            other => {
                let shown = self.render(other);
                self.report(
                    Diagnostic::error(
                        format!("cannot add methods to the built-in type `{shown}`"),
                        decl.target.span,
                    )
                    .with_hint("methods can only be added to your own structs, enums and classes; to add behaviour to another type, declare an interface and implement it"),
                );
                return;
            }
        };
        let class = self.types[owner.0 as usize].is_class();
        let ctx = SigCtx {
            self_ty: Some(target.clone()),
            outer: generics.to_vec(),
            owner: Some(self.types[owner.0 as usize].name.clone()),
            class,
        };
        for member in &decl.items {
            if let ItemKind::Fn(f) = &member.kind {
                self.collect_method(owner, member, f, &ctx);
            }
        }
    }

    fn collect_method(
        &mut self,
        owner: TypeId,
        item: &'a ast::Item,
        decl: &'a ast::FnDecl,
        ctx: &SigCtx,
    ) {
        let id = self.add_fn(item, decl, ctx);
        let name = &decl.name;
        let def = &self.types[owner.0 as usize];
        let type_name = def.display_name().into_owned();
        if let Some(v) = def.variants().iter().find(|v| v.name == name.name) {
            let vspan = v.span;
            self.report(
                Diagnostic::error(
                    format!("`{}` is already a variant of `{type_name}`", name.name),
                    name.span,
                )
                .with_label(vspan, "the variant is declared here"),
            );
            return;
        }
        match self.methods.get(&(owner, name.name.clone())) {
            Some(&prev) => {
                let prev_span = self.fns[prev.0 as usize].name_span;
                self.report(
                    Diagnostic::error(
                        format!(
                            "`{}` is defined more than once for `{type_name}`",
                            name.name
                        ),
                        name.span,
                    )
                    .with_label(prev_span, "first defined here"),
                );
            }
            None => {
                if !self.fns[id.0 as usize].generics.is_empty() {
                    self.generic_method_names.insert(name.name.clone());
                }
                self.methods.insert((owner, name.name.clone()), id);
            }
        }
    }

    /// The names of the methods, static functions and variants of a type, for "did you mean".
    pub(crate) fn member_names(&self, ty: TypeId) -> Vec<String> {
        let mut names: Vec<String> = self
            .methods
            .keys()
            .filter(|(t, _)| *t == ty)
            .map(|(_, n)| n.clone())
            .collect();
        names.extend(
            self.types[ty.0 as usize]
                .variants()
                .iter()
                .map(|v| v.name.clone()),
        );
        names.sort();
        names
    }

    /// The closest of `candidates` to `name`, as a hint text.
    pub(crate) fn did_you_mean(name: &str, candidates: &[String]) -> Option<String> {
        suggest::closest(name, candidates.iter().map(String::as_str))
            .map(|s| format!("did you mean `{s}`?"))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SizeCheck {
    Ok,
    Cycle,
    BudgetExceeded,
}

fn type_size(ty: &Ty, limit: usize) -> usize {
    let mut n = 1;
    let add = |t: &Ty, n: &mut usize| {
        if *n <= limit {
            *n += type_size(t, limit - *n + 1);
        }
    };
    match ty {
        Ty::Tuple(ts) | Ty::Adt(_, ts) | Ty::Dyn(_, ts) => ts.iter().for_each(|t| add(t, &mut n)),
        Ty::List(t) | Ty::Set(t) | Ty::Option(t) | Ty::Ptr(t) | Ty::Range(t) => add(t, &mut n),
        Ty::Map(a, b) => {
            add(a, &mut n);
            add(b, &mut n);
        }
        Ty::Fn(ps, r) => {
            ps.iter().for_each(|t| add(t, &mut n));
            add(r, &mut n);
        }
        _ => {}
    }
    n
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use colibri_syntax::{FileId, Severity, parse_file};

    #[test]
    fn tuple_doubling_generic_struct_chain_finishes_fast_without_oom() {
        let mut src = String::from("struct S0[T] { a: T }\n");
        for k in 1..=30 {
            let prev = k - 1;
            src.push_str(&format!("struct S{k}[T] {{ a: S{prev}[(T, T)] }}\n"));
        }
        src.push_str("fn main() {}\n");

        let (ast, parse_diags) = parse_file(FileId(0), &src);
        assert!(parse_diags.is_empty(), "{parse_diags:?}");

        let start = Instant::now();
        let checked = crate::check(&ast);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "check took {:?}",
            start.elapsed()
        );
        let errors: Vec<_> = checked
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .map(|d| d.message.as_str())
            .collect();
        assert!(
            errors.iter().any(|m| m.contains("expands too deeply")),
            "{errors:?}"
        );
    }
}
