//! Collecting declarations, checking module-level values, functions, defaults, tests, and scripts.

use std::rc::Rc;

use colibri_syntax::ast::{self, BindKind, ItemKind, PatKind, TopLevel};
use colibri_syntax::{Diagnostic, Span};

use crate::body::FnCtx;
use crate::deprecated::DeprKey;
use crate::generics::SigCtx;
use crate::hir::{FnId, GlobalId, HostFnId, TypeDefKind};
use crate::host;
use crate::modules::{BASE, ModId, ModKind};
use crate::prelude;
use crate::types::{RESULT_TYPE, Ty, TypeId};

use super::{
    BUILTIN_FNS, Checker, FnInfo, GlobalInfo, GlobalState, HostFnInfo, ScriptStep, TestInfo,
    ValueRef,
};

impl<'a> Checker<'a> {
    // ---- collecting declarations ----

    pub(super) fn collect(&mut self) {
        let prelude_file: &'static ast::File = prelude::prelude();
        let prelude_items: Vec<&'a ast::Item> = prelude_file
            .items
            .iter()
            .filter_map(|top| match top {
                TopLevel::Item(item) => Some(item),
                TopLevel::Stmt(_) => None,
            })
            .collect();
        let host: &'a crate::host::HostEnv = self.host;
        // The base: the prelude and the default host module, whose names every module sees.
        // Host types come right after the prelude's, so their ids are the same in every
        // program that uses the same interface.
        let host_items: Vec<&'a ast::Item> = host.default_items().collect();
        let base_items: Vec<&'a ast::Item> =
            prelude_items.iter().chain(&host_items).copied().collect();
        self.declare_types(&base_items);
        self.define_type_defaults(&base_items);
        self.define_types(&base_items);
        for item in &prelude_items {
            self.collect_item(item);
        }
        self.collecting_host = true;
        for item in &host_items {
            self.collect_host_item(item);
        }
        self.collecting_host = false;
        // Every other module starts from a copy of the base.
        if self.mods.len() > 1 {
            let base_scope = self.snapshot_scope();
            let last = self.mods.len() - 1;
            for module in &mut self.mods[1..last] {
                module.scope = base_scope.clone();
            }
            self.mods[last].scope = base_scope;
        }
        let others: Vec<ModId> = (1..self.mods.len() as u32).map(ModId).collect();
        // Types first, so every signature can name them whatever the order of the files.
        let mut module_items: Vec<Vec<&'a ast::Item>> = Vec::new();
        let mut host_end = self.types.len();
        for &m in &others {
            let items = self.mods[m.0 as usize].items();
            self.enter_module(m);
            // Before anything of the items is checked: the field types of a struct are
            // resolved here, and an `@allow(deprecated)` on the struct must already hold.
            self.record_allows(&items);
            self.declare_types(&items);
            if self.mods[m.0 as usize].kind == ModKind::Host {
                host_end = self.types.len();
            }
            module_items.push(items);
        }
        self.host_type_count = host_end as u32 - crate::types::FIRST_USER_TYPE;
        for &m in &others {
            self.bind_host_uses(m);
            self.bind_imports_types(m);
        }
        for (k, &m) in others.iter().enumerate() {
            self.enter_module(m);
            self.define_type_defaults(&module_items[k]);
        }
        for (k, &m) in others.iter().enumerate() {
            self.enter_module(m);
            self.define_type_bounds(&module_items[k]);
        }
        for (k, &m) in others.iter().enumerate() {
            self.enter_module(m);
            self.define_adts(&module_items[k]);
        }
        for (k, &m) in others.iter().enumerate() {
            self.enter_module(m);
            self.define_interfaces(&module_items[k]);
        }
        for &m in &others {
            self.enter_module(m);
            self.define_aliases();
        }
        let mut from = self.infinite_checked;
        self.check_infinite_sizes(&mut from);
        self.layout_repr_c();
        for (k, &m) in others.iter().enumerate() {
            self.enter_module(m);
            match self.mods[m.0 as usize].kind {
                ModKind::Host => {
                    self.collecting_host = true;
                    for item in &module_items[k] {
                        self.collect_host_item(item);
                    }
                    self.collecting_host = false;
                }
                _ => {
                    let entry = self.mods[m.0 as usize].entry;
                    let tops: Vec<&'a ast::File> = self.mods[m.0 as usize].files.clone();
                    for file in tops {
                        let mut reported = false;
                        for top in &file.items {
                            match top {
                                TopLevel::Item(item) => {
                                    let before = self.globals.len();
                                    self.collect_item(item);
                                    let script_value = matches!(
                                        &item.kind,
                                        ItemKind::Binding(b) if b.kind != BindKind::Const
                                    );
                                    if entry && script_value {
                                        let added = before as u32..self.globals.len() as u32;
                                        self.script
                                            .extend(added.map(|g| ScriptStep::Global(GlobalId(g))));
                                    }
                                }
                                TopLevel::Stmt(stmt) if entry => {
                                    self.script.push(ScriptStep::Stmt(stmt));
                                }
                                TopLevel::Stmt(stmt) if self.mods[m.0 as usize].script => {
                                    self.inert_mods.insert(m);
                                    match self.module_scripts.last_mut() {
                                        Some((last, stmts)) if *last == m => stmts.push(stmt),
                                        _ => self.module_scripts.push((m, vec![stmt])),
                                    }
                                }
                                TopLevel::Stmt(stmt) => {
                                    if !reported {
                                        reported = true;
                                        self.report_top_level_statement(m, stmt.span);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        for &m in &others {
            self.bind_imports_values(m);
        }
        self.enter_module(BASE);
        self.collected = true;
        self.flush_pending();
    }

    fn report_top_level_statement(&mut self, m: ModId, span: Span) {
        let name = self.mods[m.0 as usize].name.clone();
        self.report(
            Diagnostic::error(
                format!("top-level statements are only allowed in the entry file, not in `{name}`"),
                span,
            )
            .with_hint("an imported module holds declarations only (`fn`, `struct`, `let`, ...); move the statement into a function and call it from the entry file"),
        );
    }

    /// A declaration of the host interface. Types were declared with everything else; a
    /// function or method becomes a [`FnInfo`] without a body (`add_fn` remembers its id and
    /// capability), and the methods of a host class are inherent methods like any other.
    fn collect_host_item(&mut self, item: &'a ast::Item) {
        match &item.kind {
            ItemKind::Fn(decl) => {
                let id = self.add_fn(item, decl, &SigCtx::default());
                self.declare_value(&decl.name.name, decl.name.span, ValueRef::Fn(id), true);
            }
            ItemKind::Impl(decl) => self.collect_impl(decl, item),
            // A constant of a host module (`math.PI`): an ordinary module-level constant.
            ItemKind::Binding(binding) => self.collect_global(item, binding),
            _ => {}
        }
    }

    fn collect_item(&mut self, item: &'a ast::Item) {
        for attr in &item.attrs {
            let known = match (&item.kind, attr.name.name.as_str()) {
                // Read when the struct is declared, and by `collect_extern`.
                (ItemKind::Struct(_), "repr") | (ItemKind::Extern(_), "link") => true,
                (_, "repr") => {
                    self.report(Diagnostic::error(
                        "`@repr(C)` applies to a `struct`",
                        attr.span,
                    ));
                    true
                }
                (_, "link") => {
                    self.report(Diagnostic::error(
                        "`@link` applies to an `extern \"C\"` block",
                        attr.span,
                    ));
                    true
                }
                // Read when the item is declared (`declare_deprecation`).
                (
                    ItemKind::Fn(_)
                    | ItemKind::Struct(_)
                    | ItemKind::Enum(_)
                    | ItemKind::Interface(_)
                    | ItemKind::TypeAlias(_)
                    | ItemKind::Binding(_),
                    "deprecated",
                ) => true,
                (kind, "deprecated") => {
                    let (what, hint) = match kind {
                        ItemKind::Impl(_) => (
                            "an `impl` block",
                            "put it on the method that is deprecated, or on the type",
                        ),
                        ItemKind::Import(_) => (
                            "an `import`",
                            "an import cannot be deprecated: deprecate the function, type or constant it brings in",
                        ),
                        ItemKind::Extern(_) => (
                            "an `extern` block",
                            "put it on the function in the block that is deprecated",
                        ),
                        ItemKind::Test(_) => (
                            "a `test`",
                            "a test is not used by other code: delete it or leave it as it is",
                        ),
                        _ => (
                            "this",
                            "it goes on a function, type, constant or module-level value",
                        ),
                    };
                    self.report(
                        Diagnostic::error(
                            format!("`@deprecated` does not apply to {what}"),
                            attr.span,
                        )
                        .with_hint(hint),
                    );
                    true
                }
                // Read when the function is declared (`realtime_attr`).
                (ItemKind::Fn(_), "realtime") => true,
                (kind, "realtime") => {
                    let what = match kind {
                        ItemKind::Impl(_) => "an `impl` block",
                        ItemKind::Interface(_) => "an interface",
                        ItemKind::Struct(_) | ItemKind::Enum(_) => "a type",
                        ItemKind::Binding(_) => "a module-level value",
                        ItemKind::Test(_) => "a test",
                        ItemKind::TypeAlias(_) => "a type alias",
                        ItemKind::Import(_) => "an import",
                        ItemKind::Extern(_) => "an `extern` block",
                        ItemKind::Fn(_) | ItemKind::Error => "this",
                    };
                    self.report(
                        Diagnostic::error(
                            format!("`@realtime` does not apply to {what}"),
                            attr.span,
                        )
                        .with_hint(
                            "it goes on a function or a method (on a method of an interface, it asks the same of every implementation)",
                        ),
                    );
                    true
                }
                // Read before the types are declared (`record_allows`).
                (_, "allow") => true,
                // Evaluated by the loader (`package::cfg`) before the checker sees the items.
                (_, "when") => {
                    self.unsupported(&format!("the attribute `@{}`", attr.name.name), attr.span);
                    true
                }
                _ => false,
            };
            if !known {
                self.unknown_attribute(attr, crate::attrs::AttrSite::Item);
            }
        }
        match &item.kind {
            ItemKind::Fn(decl) => self.collect_fn(item, decl),
            ItemKind::Binding(binding) => self.collect_global(item, binding),
            // Declared and defined before the other items.
            ItemKind::Struct(_)
            | ItemKind::Enum(_)
            | ItemKind::TypeAlias(_)
            | ItemKind::Interface(_) => {}
            ItemKind::Impl(decl) => self.collect_impl(decl, item),
            // Bound after every declaration is known (`bind_imports_types` / `_values`).
            ItemKind::Import(_) => {
                // An import is private to its file: `a.math` is not a name of module `a`, so a
                // `pub` on it would promise a re-export that does not happen.
                if item.public {
                    self.report(
                        Diagnostic::error("re-exports are not supported", item.span).with_hint(
                            "remove `pub`: an import is private to its file; other files import the module themselves",
                        ),
                    );
                }
            }
            ItemKind::Extern(block) => self.collect_extern(item, block),
            ItemKind::Test(decl) => self.collect_test(item, decl),
            ItemKind::Error => {}
        }
    }

    /// Declares a module-level name, reporting a clash.
    pub(crate) fn declare_value(
        &mut self,
        name: &str,
        span: Span,
        value: ValueRef,
        public: bool,
    ) -> bool {
        if BUILTIN_FNS.contains(&name) {
            self.report(Diagnostic::error(
                format!("`{name}` is a built-in function and cannot be redefined"),
                span,
            ));
            return false;
        }
        if let Some(ValueRef::Fn(f)) = self.values.get(name).copied()
            && let Some(host) = &self.fns[f.0 as usize].host
            && !self.host_ext.contains_key(&host.id.0)
        {
            self.report(
                Diagnostic::error(
                    format!("`{name}` is a host function and cannot be redefined"),
                    span,
                )
                .with_hint("the host program already provides this name; pick another one"),
            );
            return false;
        }
        // A program's own function shadows one of the prelude's public functions (`assert_ne`,
        // `assert_ok`, `assert_err`, `assert_panics`, `assert_near`), as it can shadow `compare`
        // and `error`. (The compiler's `print`, `assert`, `assert_eq`, .. in `BUILTIN_FNS` cannot
        // be redefined.)
        // The prelude's own helpers (`__..`) live under a key no program can write.
        if !prelude::in_prelude(span)
            && let Some(ValueRef::Fn(f)) = self.values.get(name).copied()
            && prelude::in_prelude(self.fns[f.0 as usize].name_span)
        {
            self.values.remove(name);
        }
        if let Some(prev) = self.values.get(name).copied() {
            let prev_span = match prev {
                ValueRef::Fn(f) => self.fns[f.0 as usize].name_span,
                ValueRef::Global(g) => self.globals[g.0 as usize].name_span,
            };
            self.report(
                Diagnostic::error(format!("`{name}` is defined more than once"), span)
                    .with_label(prev_span, "first defined here"),
            );
            return false;
        }
        self.values.insert(name.to_string(), value);
        self.export_value(name, value, public);
        true
    }

    fn collect_fn(&mut self, item: &'a ast::Item, decl: &'a ast::FnDecl) {
        let id = self.add_fn(item, decl, &SigCtx::default());
        // A clash keeps the later declaration out of the name table but still checks its body.
        self.declare_value(
            &prelude::value_key(&decl.name.name, decl.name.span),
            decl.name.span,
            ValueRef::Fn(id),
            item.public,
        );
    }

    /// Resolves a function's signature and records it; the body is checked later.
    pub(crate) fn add_fn(
        &mut self,
        item: &'a ast::Item,
        decl: &'a ast::FnDecl,
        ctx: &SigCtx,
    ) -> FnId {
        let id = FnId(self.fns.len() as u32);
        let mut keys = vec![DeprKey::Fn(id)];
        if let Some(Ty::Adt(t, _) | Ty::Dyn(t, _)) = &ctx.self_ty {
            keys.push(DeprKey::Type(*t));
        }
        let shown = match &ctx.owner {
            Some(owner) => format!("{owner}.{}", decl.name.name),
            None => decl.name.name.clone(),
        };
        self.declare_deprecation(DeprKey::Fn(id), &shown, &item.attrs);
        // An `@io(accessor)` method (an interface file only: `validate` refuses it elsewhere, and
        // the attribute is unknown in a program) is a load from the block, so it is realtime.
        let realtime = self.realtime_attr(&item.attrs)
            || (self.collecting_host && host::io_of(item).is_some());
        if (ctx.owner.is_some() || ctx.self_ty.is_some())
            && !self.collecting_host
            && self.extern_lib.is_none()
        {
            self.check_member_attrs(item);
        }
        let saved = std::mem::replace(&mut self.self_ty, ctx.self_ty.clone());
        let sig = self.with_depr_ctx(&keys, |ck| ck.resolve_sig(decl, ctx));
        self.self_ty = saved;
        debug_assert_eq!(id.0 as usize, self.fns.len());
        let is_extern = self.extern_lib.is_some();
        let host = (self.collecting_host || is_extern).then(|| {
            let id = HostFnId(self.host_fn_count);
            self.host_fn_count += 1;
            let typed = !is_extern && item.attrs.iter().any(|a| a.name.name == "typed");
            self.host_typed.push(typed);
            HostFnInfo {
                id,
                requires: if is_extern {
                    Some("ffi".to_string())
                } else {
                    host::requires_of(item)
                },
                positional: !is_extern && item.attrs.iter().any(|a| a.name.name == "positional"),
                op: if is_extern { None } else { host::op_of(item) },
                io: if is_extern { None } else { host::io_of(item) },
            }
        });
        let poisoned = sig.poisoned
            || (decl.body.is_none() && host.is_none())
            || (is_extern && self.extern_denied);
        // A function of a module other than the entry is named after its module.
        let prefix = match &self.mods[self.cur_mod.0 as usize] {
            m if m.kind == ModKind::Source && !m.entry => format!("{}.", m.name),
            _ => String::new(),
        };
        let name = match &ctx.owner {
            Some(owner) => format!("{prefix}{owner}.{}", decl.name.name),
            None => format!("{prefix}{}", decl.name.name),
        };
        self.fns.push(Rc::new(FnInfo {
            name,
            name_span: decl.name.span,
            span: item.span,
            params: sig.params,
            receiver: sig.receiver,
            ret: sig.ret,
            ret_span: sig.ret_span,
            decl: if poisoned { None } else { Some(decl) },
            body: None,
            deps: Vec::new(),
            generics: sig.generics,
            self_ty: ctx.self_ty.clone(),
            public: item.public || self.collecting_host,
            host,
            module: self.cur_mod,
            realtime,
        }));
        id
    }

    fn collect_global(&mut self, item: &'a ast::Item, binding: &'a ast::LetStmt) {
        let PatKind::Ident(name) = &binding.pat.kind else {
            self.unsupported("a pattern in a module-level binding", binding.pat.span);
            return;
        };
        let id = GlobalId(self.globals.len() as u32);
        self.declare_deprecation(DeprKey::Global(id), &name.name, &item.attrs);
        let (ty, annotation_span) = match &binding.ty {
            Some(t) => (
                Some(self.with_depr_ctx(&[DeprKey::Global(id)], |ck| ck.resolve_type(t))),
                Some(t.span),
            ),
            None => (None, None),
        };
        self.globals.push(GlobalInfo {
            name: name.name.clone(),
            name_span: name.span,
            span: item.span,
            mutable: binding.kind == BindKind::Var,
            kind: binding.kind,
            decl: binding,
            ty,
            annotation_span,
            state: GlobalState::Unchecked,
            body: None,
            deps: Vec::new(),
            module: self.cur_mod,
        });
        self.declare_value(
            &name.name,
            name.span,
            ValueRef::Global(id),
            item.public || self.collecting_host,
        );
    }

    // ---- module-level values ----

    /// The type of a module-level value, checking its initialiser first if the type is not
    /// declared. A value that (indirectly) needs itself gets [`Ty::Error`]; the initialisation
    /// cycle is reported by [`Checker::init_order`].
    pub fn global_ty(&mut self, g: GlobalId) -> Ty {
        if let Some(ty) = &self.globals[g.0 as usize].ty {
            return ty.clone();
        }
        self.ensure_global(g);
        self.globals[g.0 as usize].ty.clone().unwrap_or(Ty::Error)
    }

    pub(super) fn ensure_global(&mut self, g: GlobalId) {
        let info = &mut self.globals[g.0 as usize];
        if info.state != GlobalState::Unchecked {
            return;
        }
        info.state = GlobalState::InProgress;
        let name = info.name.clone();
        let decl = info.decl;
        let declared = info.ty.clone();
        let annotation_span = info.annotation_span;
        let span = info.span;
        let module = info.module;
        let back = self.enter_module(module);
        let (body, ty, deps) = self.with_depr_ctx(&[DeprKey::Global(g)], |ck| {
            FnCtx::new(ck, format!("<init {name}>"), None).check_initialiser(
                &decl.init,
                declared.as_ref(),
                annotation_span,
                span,
            )
        });
        self.enter_module(back);
        if let Some(hit) = self.is_lent_ty(&ty) {
            let at = self.globals[g.0 as usize].name_span;
            self.report_lent(&crate::lent::LentSite::Global(name.clone()), &hit, at);
        }
        let info = &mut self.globals[g.0 as usize];
        info.ty = Some(ty);
        info.body = Some(Rc::new(body));
        info.deps = deps;
        info.state = GlobalState::Done;
    }

    // ---- bodies ----

    /// Checks each default argument and field default once so its errors are reported once,
    /// not per use.
    pub(super) fn check_defaults(&mut self) {
        for t in 0..self.types.len() {
            let defaults = self.type_extra[t].defaults.clone();
            for (i, default) in defaults.into_iter().enumerate() {
                if let Some(default) = default {
                    let field = &self.types[t].fields()[i];
                    let name = format!("<default {}>", field.name);
                    // A weak field's default is an optional: `none` or `some(object)`.
                    let ty = if field.weak {
                        Ty::Option(Box::new(field.ty.clone()))
                    } else {
                        field.ty.clone()
                    };
                    let generics = self.type_extra[t].generics.clone();
                    let back = self.enter_module(self.type_extra[t].module.unwrap_or(BASE));
                    let mark = self.enter_generics(&generics);
                    let keys = [
                        DeprKey::Type(TypeId(t as u32)),
                        DeprKey::Field(TypeId(t as u32), i as u32),
                    ];
                    let body = self.with_depr_ctx(&keys, |ck| {
                        FnCtx::new(ck, name.clone(), None).check_default(default, &ty)
                    });
                    self.leave_generics(mark);
                    self.enter_module(back);
                    let module = self.type_extra[t].module.unwrap_or(BASE);
                    // A plain struct's default also gets a function of its own, for code
                    // that builds the struct without a literal (`json.decode`).
                    let plain = generics.is_empty()
                        && !self.types[t].fields()[i].weak
                        && matches!(self.types[t].kind, TypeDefKind::Struct { .. });
                    if plain {
                        let (tname, tspan) = (self.types[t].name.clone(), self.types[t].span);
                        let f = FnId(self.fns.len() as u32);
                        self.fns.push(Rc::new(FnInfo {
                            name: format!("{tname}.{name}"),
                            name_span: tspan,
                            span: body.span,
                            params: Vec::new(),
                            receiver: None,
                            ret: ty.clone(),
                            ret_span: None,
                            decl: None,
                            body: Some(Rc::new(body)),
                            deps: Vec::new(),
                            generics: Vec::new(),
                            self_ty: None,
                            host: None,
                            module,
                            public: false,
                            realtime: false,
                        }));
                        if let TypeDefKind::Struct { fields } = &mut self.types[t].kind {
                            fields[i].default = Some(f);
                        }
                    }
                }
            }
        }
        for f in 0..self.fns.len() {
            let info = Rc::clone(&self.fns[f]);
            let back = self.enter_module(info.module);
            let mark = self.enter_generics(&info.generics);
            let saved = std::mem::replace(&mut self.self_ty, info.self_ty.clone());
            for p in &info.params {
                if let Some(default) = p.default {
                    let name = format!("<default {}>", p.name);
                    self.with_depr_ctx(&[DeprKey::Fn(FnId(f as u32))], |ck| {
                        FnCtx::new(ck, name, None).check_default(default, &p.ty);
                    });
                }
            }
            self.self_ty = saved;
            self.leave_generics(mark);
            self.enter_module(back);
        }
    }

    pub(super) fn check_fn(&mut self, f: FnId) {
        let info = Rc::clone(&self.fns[f.0 as usize]);
        let Some(decl) = info.decl else {
            return;
        };
        if info.host.is_some() {
            return;
        }
        let mutates_self = info.receiver == Some(true);
        let back = self.enter_module(info.module);
        let mark = self.enter_generics(&info.generics);
        let saved = std::mem::replace(&mut self.self_ty, info.self_ty.clone());
        let mut keys = vec![DeprKey::Fn(f)];
        if let Some(Ty::Adt(t, _) | Ty::Dyn(t, _)) = &self.self_ty {
            keys.push(DeprKey::Type(*t));
        }
        let (body, deps) = self.with_depr_ctx(&keys, |ck| {
            FnCtx::new(
                ck,
                info.name.clone(),
                Some((info.ret.clone(), info.ret_span)),
            )
            .mutating_self(mutates_self)
            .check_fn_body(decl, &info.params, &info.ret, info.ret_span, info.span)
        });
        self.self_ty = saved;
        self.leave_generics(mark);
        self.enter_module(back);
        drop(info);
        let info = Rc::make_mut(&mut self.fns[f.0 as usize]);
        info.body = Some(Rc::new(body));
        info.deps = deps;
    }

    /// A `test "name" { .. }` block is a function `() -> Result[()]` that nothing calls: it is
    /// checked like any other body, so `?` works and an `err` fails the test (ARCHITECTURE §15).
    fn collect_test(&mut self, item: &'a ast::Item, decl: &'a ast::TestDecl) {
        // Attributes were checked with the other items (`collect_item`).
        let module = self.cur_mod;
        if let Some(prev) = self
            .tests
            .iter()
            .find(|t| t.module == module && t.decl.name == decl.name)
        {
            let prev_span = prev.span;
            self.report(
                Diagnostic::error(
                    format!(
                        "the test \"{}\" is defined more than once in this module",
                        decl.name
                    ),
                    item.span,
                )
                .with_label(prev_span, "first defined here")
                .with_hint("test names are unique per module; they are what `colibri test --filter` and the report show"),
            );
        }
        let prefix = match &self.mods[module.0 as usize] {
            m if m.kind == ModKind::Source && !m.entry => format!("{}.", m.name),
            _ => String::new(),
        };
        let f = FnId(self.fns.len() as u32);
        self.fns.push(Rc::new(FnInfo {
            name: format!("{prefix}test \"{}\"", decl.name),
            name_span: item.span,
            span: item.span,
            params: Vec::new(),
            receiver: None,
            ret: crate::optres::result_ty(Ty::Unit, crate::optres::error_ty()),
            ret_span: None,
            decl: None,
            body: None,
            deps: Vec::new(),
            generics: Vec::new(),
            self_ty: None,
            host: None,
            module,
            public: false,
            realtime: false,
        }));
        self.tests.push(TestInfo {
            f,
            decl,
            span: item.span,
            module,
        });
    }

    pub(super) fn check_test(&mut self, t: usize) {
        let (f, decl, span, module) = {
            let t = &self.tests[t];
            (t.f, t.decl, t.span, t.module)
        };
        let info = &self.fns[f.0 as usize];
        let (name, ret) = (info.name.clone(), info.ret.clone());
        let back = self.enter_module(module);
        let (body, deps) = FnCtx::new(self, name, Some((ret.clone(), None)))
            .check_test_body(&decl.body, &ret, span);
        self.enter_module(back);
        let info = Rc::make_mut(&mut self.fns[f.0 as usize]);
        info.body = Some(Rc::new(body));
        info.deps = deps;
    }

    pub(super) fn check_script(&mut self) {
        let steps = self.script.clone();
        let span = self.file.span;
        let back = self.enter_module(self.entry_mod());
        let (body, deps) =
            FnCtx::new(self, "<script>".to_string(), None).check_script(&steps, span);
        self.enter_module(back);
        self.script_body = Some(Rc::new(body));
        self.script_deps = deps;
    }

    /// The statements of unimported modules are checked as a body of their module whose result
    /// is dropped: they are never part of the program that runs.
    pub(super) fn check_module_scripts(&mut self) {
        for (m, stmts) in std::mem::take(&mut self.module_scripts) {
            let steps: Vec<ScriptStep<'a>> = stmts.into_iter().map(ScriptStep::Stmt).collect();
            let span = self.file.span;
            let back = self.enter_module(m);
            let _ = FnCtx::new(self, "<script>".to_string(), None).check_script(&steps, span);
            self.enter_module(back);
        }
    }

    /// The entry file's `fn main`, if it has one.
    pub(super) fn entry_main(&self) -> Option<FnId> {
        let entry = self.entry_mod();
        match self.mods[entry.0 as usize]
            .exports
            .values
            .get("main")?
            .target
        {
            ValueRef::Fn(id) => Some(id),
            ValueRef::Global(_) => None,
        }
    }

    /// `fn main` must be callable with no arguments and return nothing.
    pub(super) fn check_main(&mut self) -> Option<FnId> {
        let id = self.entry_main()?;
        let info = &self.fns[id.0 as usize];
        // `main` may return `Result[()]`: an `err` is reported and the program exits with 1.
        let unit_result = matches!(
            &info.ret,
            Ty::Adt(RESULT_TYPE, args) if args.first() == Some(&Ty::Unit)
        );
        // Nothing could pick a type argument for the call that starts the program.
        if !info.generics.is_empty() {
            let diag = Diagnostic::error("`main` cannot have type parameters", info.name_span)
                .with_hint("write `fn main() { ... }`");
            self.report(diag);
        }
        let info = &self.fns[id.0 as usize];
        if !info.params.is_empty() || info.ret != Ty::Unit && !info.ret.is_error() && !unit_result {
            let diag = Diagnostic::error(
                "`main` must take no arguments and return nothing or `Result[()]`",
                info.name_span,
            )
            .with_hint("write `fn main() { ... }` or `fn main() -> Result[()] { ... }`");
            self.report(diag);
        }
        Some(id)
    }
}
