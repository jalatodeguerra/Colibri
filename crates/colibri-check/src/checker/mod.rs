//! The checker's module-level state and its phases: collect every declaration (so order does
//! not matter), check each body, order the module-level initialisers, assemble the program.

mod assemble;
mod items;
mod order;
mod types;

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use colibri_syntax::ast::{self, BindKind};
use colibri_syntax::{Diagnostic, Span};

use crate::ModuleInput;
use crate::decls::{AliasInfo, TypeExtra};
use crate::hir::{
    Body, FieldDef, FnId, GlobalId, HostFnId, ImplId, Program, TypeDef, TypeDefKind, TypeKey,
    VariantDef,
};
use crate::host::{HOST_FILE, HostEnv};
use crate::ifaces::IfaceInfo;
use crate::modules::{AliasId, BASE, Exports, ModId, ModInfo, ModKind, Scope};
use crate::obligations::Obligation;
use crate::package::{ModuleMeta, PackageNode};
use crate::prelude;
use crate::traits::{BoundRef, GenericParamInfo, ImplInfo};
use crate::types::{ParamId, Ty, TypeId};

/// What a module-level name refers to.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ValueRef {
    Fn(FnId),
    Global(GlobalId),
}

/// What the checker knows about a function the host provides.
#[derive(Clone, Debug)]
pub(crate) struct HostFnInfo {
    pub id: HostFnId,
    /// The capability the function needs.
    pub requires: Option<String>,
    /// Its parameter names are placeholders (`a`, `b`, ..): named arguments are rejected.
    pub positional: bool,
    /// `@op(name)`: calls compile to this VM operation instead of a host call.
    pub op: Option<crate::hir::MathFn>,
    /// `@io(accessor)`: the field of the `IoBlock` that compiled code reads (an io class's method).
    pub io: Option<crate::hir::IoAccessor>,
}

/// One piece of the entry file's top-level code, in source order.
#[derive(Clone, Copy)]
pub(crate) enum ScriptStep<'a> {
    Stmt(&'a ast::Stmt),
    /// A module-level `let` or `let mut` of the entry file: in a script it is initialised when
    /// execution reaches it (DESIGN §4.2).
    Global(GlobalId),
}

/// A `task.run(f)` call: what `f` refers to, which the worker thread runs.
pub(crate) struct TaskSite {
    /// The module-level items the argument refers to: the function it names, or what its closure
    /// body uses.
    pub deps: Vec<(Dep, Span)>,
    /// The argument is a closure written in place, which starts the chain of names.
    pub closure: bool,
    pub span: Span,
}

/// A reference from one body to a module-level item, used to order initialisers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Dep {
    Fn(FnId),
    Global(GlobalId),
}

#[derive(Clone)]
pub(crate) struct ParamInfo<'a> {
    pub name: String,
    pub ty: Ty,
    pub span: Span,
    pub default: Option<&'a ast::Expr>,
    /// A `mut self` receiver: the local is assignable.
    pub mutable: bool,
    /// The module whose names the default is written in.
    pub module: ModId,
}

/// A `test` block: its function, declaration and module.
pub(crate) struct TestInfo<'a> {
    pub f: FnId,
    pub decl: &'a ast::TestDecl,
    pub span: Span,
    pub module: ModId,
}

#[derive(Clone)]
pub(crate) struct FnInfo<'a> {
    /// The source name; `Type.method` for a method.
    pub name: String,
    pub name_span: Span,
    pub span: Span,
    /// All parameters; a method's first one is `self`.
    pub params: Vec<ParamInfo<'a>>,
    /// `Some(mutable)` for a method with a `self` receiver (`mut self` is `Some(true)`).
    pub receiver: Option<bool>,
    pub ret: Ty,
    pub ret_span: Option<Span>,
    /// `None` when the declaration uses something unsupported: calls are then checked loosely.
    pub decl: Option<&'a ast::FnDecl>,
    pub body: Option<Rc<Body>>,
    pub deps: Vec<(Dep, Span)>,
    /// Every type parameter in scope: those of the enclosing `impl` or interface first, then
    /// the function's own. A call instantiates all of them.
    pub generics: Vec<GenericParamInfo>,
    /// What `Self` means in the body (the implementing type, or the interface's `Self`).
    pub self_ty: Option<Ty>,
    /// Set for a function the host provides; it has no body.
    pub host: Option<HostFnInfo>,
    /// The module whose names the signature and body use.
    pub module: ModId,
    /// Marked `pub` (exported from its package). Host functions are.
    pub public: bool,
    /// Written `@realtime` (real-time design §6.1). For a host function, the interface says so.
    pub realtime: bool,
}

impl FnInfo<'_> {
    pub fn is_poisoned(&self) -> bool {
        self.decl.is_none()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GlobalState {
    Unchecked,
    InProgress,
    Done,
}

pub(crate) struct GlobalInfo<'a> {
    pub name: String,
    pub name_span: Span,
    pub span: Span,
    pub mutable: bool,
    pub kind: BindKind,
    pub decl: &'a ast::LetStmt,
    /// The declared type, or the inferred one once the initialiser has been checked.
    pub ty: Option<Ty>,
    pub annotation_span: Option<Span>,
    state: GlobalState,
    pub body: Option<Rc<Body>>,
    pub deps: Vec<(Dep, Span)>,
    pub module: ModId,
}

/// The result of checking a file.
#[derive(Debug)]
pub struct Checked {
    /// The program, present only when there are no errors.
    pub program: Option<Program>,
    /// Errors and warnings, ordered by position.
    pub diagnostics: Vec<Diagnostic>,
    /// What the `@realtime` pass found, for a program that has a `@realtime` function or
    /// interface method and no other error; `None` for every other program.
    pub realtime: Option<crate::realtime::Report>,
}

/// The names of the types of the standard `vec` module, for the hints that lead a program that
/// used them as built-ins to `import vec`.
pub(crate) fn is_vec_name(name: &str) -> bool {
    matches!(name, "vec2" | "vec3" | "vec4" | "ivec2" | "ivec3" | "ivec4")
}

/// The implementations of the operator interfaces: for a type and an interface, one per
/// right-hand type (`None` when it is a type parameter).
pub(crate) type OpImpls = HashMap<(TypeKey, TypeId), Vec<(Option<TypeKey>, ImplId)>>;

pub(crate) struct Checker<'a> {
    /// The entry file: where problems with no better place are reported.
    pub file: &'a ast::File,
    /// Every module: the base (prelude, default host module), the named host modules, then the
    /// source modules in initialisation order.
    pub mods: Vec<ModInfo<'a>>,
    /// The module being checked; its scope is in the fields below.
    pub cur_mod: ModId,
    /// Where the source modules start in `mods`.
    pub source_base: u32,
    pub package_names: Vec<String>,
    /// Imported module names of the current scope.
    pub mod_aliases: HashMap<String, ModId>,
    /// Modules that a module imports only by name (`import model.{Page}`): the module name as
    /// the import's last segment, per importing module, and the import path as written.
    pub names_only_modules: HashMap<(ModId, String), String>,
    /// Where imported names came from (current scope), for clash messages.
    pub origins: HashMap<String, String>,
    /// What the host provides and which capabilities it granted.
    pub host: &'a HostEnv,
    /// Set while the items of the host interface are collected.
    /// The standard library's module names, as the loader found them.
    pub(crate) std_modules: Vec<String>,
    pub(crate) collecting_host: bool,
    /// How many host functions are declared so far.
    host_fn_count: u32,
    /// Whether each host function (by [`HostFnId`]) reads its call's type arguments.
    pub(crate) host_typed: Vec<bool>,
    /// The type ids of host declarations are `FIRST_USER_TYPE ..` this far.
    host_type_count: u32,
    /// The `@repr(C)` structs (DESIGN §15.2) and their layouts, once computed.
    pub(crate) repr_c: HashSet<TypeId>,
    pub(crate) c_layouts: std::collections::BTreeMap<TypeId, crate::hir::CLayout>,
    pub(crate) c_layout_visiting: HashSet<TypeId>,
    /// The C function behind each function of an `extern` block, by its [`HostFnId`].
    pub(crate) host_ext: HashMap<u32, crate::hir::ExternDef>,
    /// Set while the signature of an `extern` function is resolved: `cstr` is allowed.
    pub(crate) in_extern: bool,
    /// The `extern` block being collected was refused (no capability): its functions exist
    /// but are not callable, so the refusal is reported once.
    pub(crate) extern_denied: bool,
    /// Set while the functions of an `extern` block are collected: its `@link`.
    pub(crate) extern_lib: Option<Option<String>>,
    pub diags: Vec<Diagnostic>,
    /// Number of error diagnostics pushed to `diags`.
    error_count: usize,
    /// Deduplication set for `report_lint`.
    lints_seen: HashSet<(Span, String)>,
    /// The lent-type errors reported, so that a signature and its body say each once.
    pub(crate) lent_seen: HashSet<(Span, String)>,
    /// Whether a `Slice` or `SliceMut` type was made yet: named in a type the program, the
    /// standard library or the host interface wrote, or given by a buffer method's signature.
    /// No value can be lent before then, so the lent-type walks are skipped (`crate::lent`);
    /// most programs never name one.
    pub(crate) slices_named: bool,
    /// The warnings an `@allow` silences, and the span of the item it is on.
    pub(crate) allows: Vec<(Span, Vec<&'static str>)>,
    /// What the zonker records for [`crate::insight`], when asked to.
    pub facts: Option<Vec<crate::insight::RawFact>>,
    /// Which declaration each field, variant-in-pattern and `.Variant` name resolved to
    /// (use, declaration), when asked to (see [`crate::insight::Insight::references`]).
    pub refs: Option<Vec<(Span, Span)>>,
    /// While positive, diagnostics are dropped (re-checking a default argument at a call).
    muted: u32,
    /// Errors that were reported while muted (see [`Checker::muted_errors`]).
    muted_errors: usize,
    /// The calls whose default value failed when it was checked again there (see
    /// [`crate::body::FnCtx::check_default_at_call`]).
    pub(crate) default_failures: Vec<Span>,
    pub values: HashMap<String, ValueRef>,
    /// Type names that exist but cannot be used yet (they were declared with an unsupported
    /// construct), so uses of them do not cascade into "unknown type".
    pub poisoned_types: HashSet<String>,
    /// Set while a host module's `@module enum` is being declared (see `declare_types`).
    pub declaring_module_enum: bool,
    pub fns: Vec<Rc<FnInfo<'a>>>,
    pub globals: Vec<GlobalInfo<'a>>,
    /// Every user-defined struct, enum, class and interface, indexed by [`TypeId`].
    pub types: Vec<TypeDef>,
    /// What HIR does not keep about each type, parallel to `types`.
    pub type_extra: Vec<TypeExtra<'a>>,
    pub type_ids: HashMap<String, TypeId>,
    pub aliases: HashMap<String, AliasId>,
    /// Every type alias, indexed by [`AliasId`].
    pub alias_infos: Vec<AliasInfo<'a>>,
    /// How many types have been checked for infinite size.
    pub infinite_checked: usize,
    /// Methods and static functions by owner and name (inherent `impl` blocks).
    pub methods: HashMap<(TypeId, String), FnId>,
    /// Names of generic methods registered in `methods` for O(1) call-site disambiguation.
    pub generic_method_names: HashSet<String>,
    /// Whether any struct or class declares a field named `cast`.
    pub has_cast_field: bool,
    /// Whether every declaration is collected, so bounds can be decided at once instead of
    /// being postponed.
    pub collected: bool,
    /// Bounds written in declarations before the types and impls were all known, checked once
    /// they are (`Map` keys and `Set` elements in field types and signatures, for example).
    pub pending: Vec<Obligation>,
    /// The alias whose right-hand side is being resolved: a bound that its type arguments
    /// must meet because of a type it names becomes a bound of the alias's own parameter.
    pub implying: Option<crate::modules::AliasId>,
    /// The next unused [`ParamId`] (0 is the prelude `Option`'s `T`, 1 and 2 are `Result`'s `T` and `E`).
    pub next_param: u32,
    /// The bounds of every type parameter declared so far.
    pub param_bounds: HashMap<ParamId, Vec<BoundRef>>,
    /// The type parameters visible to the type being resolved, innermost last.
    pub type_scope: Vec<(String, Ty)>,
    /// What `Self` means where the type being resolved is written.
    pub self_ty: Option<Ty>,
    /// The type that stands for `Self` in the default type arguments of the interface being
    /// named: the bounded parameter in `T: Add`, the implementing type in `impl Add for V`.
    /// Taken by the next interface named, so it never reaches a nested one.
    pub default_self: Option<Ty>,
    /// The files of the standard modules written in Colibri: no warning points into them.
    pub std_files: HashSet<colibri_syntax::FileId>,
    /// The interfaces, by type id.
    pub ifaces: HashMap<TypeId, IfaceInfo<'a>>,
    /// Explicit `impl Interface for Type` blocks and the derived implementations that were
    /// used, indexed by [`ImplId`].
    pub impls: Vec<ImplInfo>,
    /// The explicit implementations, by implementing type head and interface.
    pub impl_by_key: HashMap<(TypeKey, TypeId), ImplId>,
    /// The explicit implementations of `Add`, `Sub`, `Mul` and `Div`, by implementing type head
    /// and interface: one per right-hand type head (`None` when the right-hand type is a type
    /// parameter, which then stands for any). `impl_by_key` holds the first of them, for the
    /// queries that do not choose by right-hand type.
    pub op_impls: OpImpls,
    /// The derived implementations made so far (built-in interfaces only).
    pub derived_impls: HashMap<(TypeKey, TypeId), ImplId>,
    /// The entry file's top-level statements and `let`/`let mut` bindings, in source order.
    script: Vec<ScriptStep<'a>>,
    /// The top-level statements of unimported modules (scripts of the package): checked in
    /// their own module, never run.
    module_scripts: Vec<(ModId, Vec<&'a ast::Stmt>)>,
    /// The modules in `module_scripts`: nothing of them runs, neither their initialisers nor
    /// their tests (they are checked completely all the same).
    inert_mods: HashSet<ModId>,
    script_body: Option<Rc<Body>>,
    /// For each step of the script, the module-level items it refers to (see
    /// [`crate::body::FnCtx::check_script`]).
    script_deps: Vec<Vec<(Dep, Span)>>,
    /// The `task.run` calls, for the module-state rule (see [`Checker::check_task_state`]).
    pub(crate) task_sites: Vec<TaskSite>,
    /// The places where a module-level value is named as the target of a change, not read.
    pub(crate) global_writes: HashSet<Span>,
    /// Initialise the entry file's values in dependency order even when it has no `fn main`
    /// (see [`crate::CheckOptions`]).
    dependency_order: bool,
    /// The `test` blocks of the source modules, in collection order.
    tests: Vec<TestInfo<'a>>,
    /// The native stack position where checking started, and how far below it checking may go.
    stack_base: usize,
    stack_budget: usize,
    /// The deprecated items (`@deprecated`), see [`crate::deprecated`].
    pub(crate) deprecated: HashMap<crate::deprecated::DeprKey, crate::deprecated::Deprecation>,
    /// The items whose code is being collected or checked, innermost last.
    pub(crate) depr_ctx: Vec<crate::deprecated::DeprKey>,
    /// Whether the program wrote `@realtime` anywhere (the pass runs only then).
    pub(crate) realtime_seen: bool,
    /// The milestone the `@realtime` pass admits.
    realtime_since: crate::realtime::Since,
    /// The report of the `@realtime` pass.
    realtime_report: Option<crate::realtime::Report>,
    /// While positive, uses of deprecated items are not reported.
    pub(crate) depr_mute: u32,
}

/// The prelude `Option` enum (index 0 of the type table): `none` and `some(T)`, where the
/// payload's `T` stands for the type argument of `Ty::Option`.
fn prelude_option(span: Span) -> TypeDef {
    TypeDef {
        name: "Option".to_string(),
        span,
        params: vec![ParamId(0)],
        module: None,
        open: false,
        shared_host: false,
        io_class: false,
        kind: TypeDefKind::Enum {
            variants: vec![
                VariantDef {
                    name: "none".to_string(),
                    span,
                    fields: Vec::new(),
                    named: false,
                },
                VariantDef {
                    name: "some".to_string(),
                    span,
                    fields: vec![FieldDef {
                        name: "0".to_string(),
                        ty: Ty::Param(ParamId(0), "T".into()),
                        span,
                        weak: false,
                        default: None,
                        rename: None,
                        skip: false,
                        skip_none: false,
                        describe: None,
                    }],
                    named: false,
                },
            ],
        },
    }
}

/// The prelude `Result` enum (index 1 of the type table): `ok(T)` and `err(E)`, whose payloads
/// are the type parameters `ParamId(1)` and `ParamId(2)`.
fn prelude_result(span: Span) -> TypeDef {
    let variant = |name: &str, param: u32, pname: &str| VariantDef {
        name: name.to_string(),
        span,
        fields: vec![FieldDef {
            name: "0".to_string(),
            ty: Ty::Param(ParamId(param), pname.into()),
            span,
            weak: false,
            default: None,
            rename: None,
            skip: false,
            skip_none: false,
            describe: None,
        }],
        named: false,
    };
    TypeDef {
        name: "Result".to_string(),
        span,
        params: vec![ParamId(1), ParamId(2)],
        module: None,
        open: false,
        shared_host: false,
        io_class: false,
        kind: TypeDefKind::Enum {
            variants: vec![variant("ok", 1, "T"), variant("err", 2, "E")],
        },
    }
}

/// A position on the native stack, comparable with another one.
pub(crate) fn stack_position() -> usize {
    let marker = 0u8;
    std::hint::black_box(&marker) as *const u8 as usize
}

/// Names that exist without a declaration.
pub(crate) const BUILTIN_FNS: &[&str] = &[
    "print",
    "panic",
    "assert",
    "assert_eq",
    "wait",
    "wait_until",
    "wait_real",
    "wait_for",
];

impl<'a> Checker<'a> {
    pub fn new(
        inputs: &[ModuleInput<'a>],
        packages: &[PackageNode],
        host: &'a HostEnv,
        stack_budget: usize,
    ) -> Self {
        let file = inputs.last().map_or(prelude::prelude(), |m| m.file);
        let mut mods = vec![ModInfo {
            name: "host".to_string(),
            kind: ModKind::Base,
            files: Vec::new(),
            package: None,
            entry: false,
            script: false,
            root: false,
            imports: None,
            excluded: &[],
            scope: Scope::default(),
            exports: Exports::default(),
            alias_spans: HashMap::new(),
            ffi: false,
        }];
        for name in host.named_modules() {
            let exports = Exports::default();
            mods.push(ModInfo {
                files: host.module_files(&name),
                name,
                kind: ModKind::Host,
                package: None,
                entry: false,
                script: false,
                root: false,
                imports: None,
                excluded: &[],
                scope: Scope::default(),
                exports,
                alias_spans: HashMap::new(),
                ffi: false,
            });
        }
        let source_base = mods.len() as u32;
        for input in inputs {
            let meta: &'a ModuleMeta = input.meta;
            mods.push(ModInfo {
                name: meta.name.clone(),
                kind: ModKind::Source,
                files: vec![input.file],
                package: Some(meta.package),
                entry: meta.entry,
                script: meta.script,
                root: !meta.dependency,
                imports: Some(&meta.imports),
                excluded: &meta.excluded,
                scope: Scope::default(),
                exports: Exports::default(),
                alias_spans: HashMap::new(),
                ffi: meta.ffi,
            });
        }
        Checker {
            file,
            mods,
            cur_mod: BASE,
            source_base,
            package_names: packages.iter().map(|p| p.name.clone()).collect(),
            mod_aliases: HashMap::new(),
            names_only_modules: HashMap::new(),
            origins: HashMap::new(),
            alias_infos: Vec::new(),
            infinite_checked: 0,
            host,
            std_modules: inputs
                .iter()
                .map(|m| &m.meta.std_modules)
                .find(|m| !m.is_empty())
                .cloned()
                .unwrap_or_default(),
            collecting_host: false,
            host_fn_count: 0,
            host_typed: Vec::new(),
            host_type_count: 0,
            repr_c: HashSet::new(),
            c_layouts: std::collections::BTreeMap::new(),
            c_layout_visiting: HashSet::new(),
            host_ext: HashMap::new(),
            in_extern: false,
            extern_denied: false,
            extern_lib: None,
            diags: Vec::new(),
            error_count: 0,
            lints_seen: HashSet::new(),
            lent_seen: HashSet::new(),
            slices_named: false,
            allows: Vec::new(),
            facts: None,
            refs: None,
            muted: 0,
            muted_errors: 0,
            default_failures: Vec::new(),
            values: HashMap::new(),
            poisoned_types: HashSet::new(),
            declaring_module_enum: false,
            fns: Vec::new(),
            globals: Vec::new(),
            types: vec![prelude_option(file.span), prelude_result(file.span)],
            type_extra: vec![TypeExtra::default(), TypeExtra::default()],
            type_ids: HashMap::new(),
            aliases: HashMap::new(),
            methods: HashMap::new(),
            generic_method_names: HashSet::new(),
            has_cast_field: false,
            collected: false,
            pending: Vec::new(),
            implying: None,
            next_param: 3,
            param_bounds: HashMap::new(),
            type_scope: Vec::new(),
            self_ty: None,
            default_self: None,
            std_files: inputs
                .iter()
                .filter(|i| i.meta.std)
                .map(|i| i.file.span.file)
                .collect(),
            ifaces: HashMap::new(),
            impls: Vec::new(),
            impl_by_key: HashMap::new(),
            op_impls: HashMap::new(),
            derived_impls: HashMap::new(),
            script: Vec::new(),
            module_scripts: Vec::new(),
            inert_mods: HashSet::new(),
            script_body: None,
            script_deps: Vec::new(),
            task_sites: Vec::new(),
            global_writes: HashSet::new(),
            dependency_order: false,
            tests: Vec::new(),
            stack_base: 0,
            stack_budget,
            deprecated: HashMap::new(),
            depr_ctx: Vec::new(),
            realtime_seen: false,
            realtime_since: crate::realtime::COMPILED_SINCE,
            realtime_report: None,
            depr_mute: 0,
        }
    }

    /// Whether checking has used up its share of the native stack.
    pub fn out_of_stack(&self) -> bool {
        stack_position().abs_diff(self.stack_base) > self.stack_budget
    }

    /// Initialises the entry file's values in dependency order even when it is a script.
    pub fn dependency_order(mut self, yes: bool) -> Self {
        self.dependency_order = yes;
        self
    }

    /// The milestone whose forms `@realtime` code may use (see [`crate::realtime`]).
    pub fn realtime_since(mut self, since: crate::realtime::Since) -> Self {
        self.realtime_since = since;
        self
    }

    /// Makes the checker record what every expression resolved to (see [`crate::insight`]).
    pub fn recording(mut self) -> Self {
        self.facts = Some(Vec::new());
        self.refs = Some(Vec::new());
        self
    }

    /// Notes that the name at `at` resolved to the declaration at `def`, when recording.
    pub(crate) fn note_ref(&mut self, at: Span, def: Span) {
        if let Some(refs) = &mut self.refs {
            refs.push((at, def));
        }
    }

    pub fn run(self) -> Checked {
        self.run_with_insight().0
    }

    pub fn run_with_insight(mut self) -> (Checked, Option<crate::insight::Insight>) {
        self.stack_base = stack_position();
        self.collect();
        for g in 0..self.globals.len() {
            self.ensure_global(GlobalId(g as u32));
        }
        self.check_defaults();
        for f in 0..self.fns.len() {
            self.check_fn(FnId(f as u32));
        }
        for t in 0..self.tests.len() {
            self.check_test(t);
        }
        // A script (an entry file without `fn main`) runs its `let`, `let mut` and statements top
        // to bottom (DESIGN §4.2); otherwise every value is initialised first.
        let script_mode = !self.dependency_order && self.entry_main().is_none();
        if !script_mode {
            self.script.retain(|s| matches!(s, ScriptStep::Stmt(_)));
        }
        self.check_script();
        self.check_module_scripts();
        self.lint_unused_imports();
        let script_globals: Vec<GlobalId> = self
            .script
            .iter()
            .filter_map(|s| match s {
                ScriptStep::Global(g) => Some(*g),
                ScriptStep::Stmt(_) => None,
            })
            .collect();
        let mut init_order = self.init_order(&script_globals);
        init_order.retain(|g| !self.inert_mods.contains(&self.globals[g.0 as usize].module));
        let mut reach_cache = HashMap::new();
        if script_mode {
            self.check_script_order(&mut reach_cache);
        }
        self.check_task_state(&mut reach_cache);
        let script_from = init_order.len();
        init_order.extend(script_globals);
        let main = self.check_main();
        self.report_default_failures();
        self.diags.sort_by_key(|d| (d.span.file.0, d.span.start));
        let has_errors = self.error_count > 0;
        let program = if has_errors {
            None
        } else {
            self.assemble(init_order, script_from, main)
        };
        let refs = self.refs.take().unwrap_or_default();
        let insight = self.facts.take().map(|raw| {
            let mut insight = self.build_insight(raw);
            insight.refs = refs;
            insight.deprecated = self.deprecated_spans();
            insight
        });
        let checked = Checked {
            program,
            diagnostics: std::mem::take(&mut self.diags),
            realtime: self.realtime_report.take(),
        };
        (checked, insight)
    }

    // ---- diagnostics ----

    pub fn report(&mut self, mut diag: Diagnostic) {
        // The prelude has no source to show, so a label inside it cannot be rendered.
        diag.labels.retain(|(span, _)| !prelude::in_prelude(*span));
        // Neither has a host interface (its text is not among the program's sources): a
        // problem found in one is shown at the start of the program.
        if diag.span.file == HOST_FILE {
            diag.span = Span::new(self.file.span.file, 0, 0);
            diag.message = format!("in the host interface: {}", diag.message);
        }
        // A standard module is the toolchain's own: its warnings are not the program's.
        if !diag.is_error() && self.std_files.contains(&diag.span.file) {
            return;
        }
        if let Some(lint) = diag.lint
            && self.allowed(lint, diag.span)
        {
            return;
        }
        if self.muted == 0 {
            if diag.is_error() {
                self.error_count += 1;
            }
            self.diags.push(diag);
        } else if diag.is_error() {
            self.muted_errors += 1;
        }
    }

    /// Reports a lint warning (unused code): not in the prelude or a host interface, and once
    /// per place even if a body is checked again.
    pub fn report_lint(&mut self, diag: Diagnostic) {
        if self.muted > 0 || prelude::in_prelude(diag.span) || diag.span.file == HOST_FILE {
            return;
        }
        if !self.lints_seen.insert((diag.span, diag.message.clone())) {
            return;
        }
        self.report(diag);
    }

    /// How many errors (not warnings) have been reported so far.
    pub fn error_count(&self) -> usize {
        self.error_count
    }

    /// A default value that failed when it was checked again at a call leaves an expression
    /// without a type there, which the program would stop at ("unchecked expression"). When the
    /// program has an error anyway it does not run, and the error is most likely the default's
    /// own, reported where it is written; otherwise the call is an error of its own.
    fn report_default_failures(&mut self) {
        let failures = std::mem::take(&mut self.default_failures);
        if self.error_count > 0 {
            return;
        }
        for call in failures {
            self.report(
                Diagnostic::error("the default value cannot be used in this call", call)
                    .with_hint("write the argument out at the call; this is a limit of the checker, not a mistake in the default"),
            );
        }
    }

    /// How many errors were swallowed while muted so far: code checked a second time under
    /// [`Checker::mute`] (a default value at its call) compares it before and after, because an
    /// error there would otherwise leave an expression that was never checked in the program.
    pub fn muted_errors(&self) -> usize {
        self.muted_errors
    }

    pub fn mute(&mut self) {
        self.muted += 1;
    }

    pub fn unmute(&mut self) {
        self.muted -= 1;
    }

    /// Reports a construct the checker does not support.
    pub fn unsupported(&mut self, what: &str, span: Span) {
        let diag = Diagnostic::error(format!("{what} is not supported yet"), span);
        self.report(diag);
    }

    /// The module the program starts from.
    pub fn entry_mod(&self) -> ModId {
        ModId(self.mods.len() as u32 - 1)
    }

    /// Names in scope at module level, for "did you mean".
    pub fn module_names(&self) -> impl Iterator<Item = &str> {
        self.values
            .keys()
            .map(String::as_str)
            .filter(|name| !name.starts_with("__") && !name.starts_with('\u{1}'))
            .chain(BUILTIN_FNS.iter().copied())
    }
}
