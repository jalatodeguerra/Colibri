//! The `@realtime` pass (real-time design §6): a strict allow-list over the typed HIR.
//!
//! A function written `@realtime` promises that it can run on an audio thread: bounded work, no
//! allocation, no blocking, no call to anything that does not promise the same. The pass walks
//! the body of every such function and sorts each node into one of two piles:
//!
//! * a **form** of the allow-list ([`Form`], the 6.2 table of the design), which is recorded for
//!   the report together with the milestone whose compiler lowers it ([`Since`]), or
//! * a **refusal** ([`Kind`]), an error that names the construct and the line and gives the
//!   allocation-free alternative.
//!
//! Anything the walk does not know is refused: there is no "probably fine" and no fallback. The
//! allow-list is the specification of the ahead-of-time compiler (design 7.3), so a form is
//! admitted only when the compiler lowers it: a form whose `since` is later than the milestone the
//! pass is run for is refused as "not yet supported by the compiler".
//!
//! `tests/realtime/alloc_rows.toml` holds one row for every form of the table, with the verdict the
//! design gives it (`since`, or the kind of refusal). The `realtime_rows` test runs this pass on
//! every row and compares: a row the pass admits that allocates, or one the pass refuses that the
//! table allows, fails there.

use std::collections::{HashMap, HashSet};

use colibri_syntax::{Diagnostic, Span};

use crate::hir::*;
use crate::types::{
    BUFFER_TYPE, FIRST_USER_TYPE, IntTy, OPTION_TYPE, SLICE_MUT_TYPE, SLICE_TYPE, Ty, TypeId,
};

/// A milestone of the design (section 11): the compiler that lowers a form exists from that
/// milestone on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Since {
    M1,
    M2,
    M3,
}

impl Since {
    /// The name in `alloc_rows.toml` and in messages.
    pub fn name(self) -> &'static str {
        match self {
            Since::M1 => "M1",
            Since::M2 => "M2",
            Since::M3 => "M3",
        }
    }

    /// The milestone called `name`.
    pub fn from_name(name: &str) -> Option<Since> {
        [Since::M1, Since::M2, Since::M3]
            .into_iter()
            .find(|s| s.name() == name)
    }
}

/// The milestone the pass admits by default: the one the compiler core (core plan row 7) builds
/// first. A later row that lowers the forms of M2 moves this with its lowering, so that the
/// checker accepts exactly what compiles (design 7.3).
pub const COMPILED_SINCE: Since = Since::M1;

/// A form of the allow-list: one row of the "Allowed" table of design 6.2. Each has at least one
/// row in `alloc_rows.toml` that exercises it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Form {
    /// `int`, `float` and `bool` locals, literals, arithmetic, comparisons, `if`, `while`,
    /// `match` on ints and bools, `break`, `continue`, `return`, `&&`, `||`, `!`, blocks as values.
    Scalars,
    /// `for i in a..b`.
    ForRange,
    /// `for x in list` over a list of scalars.
    ForList,
    /// `list[i]`, `list[i] = scalar` and `list.len()`.
    ListAccess,
    /// `Buffer`, `Slice` and `SliceMut`: index, `len` and the bulk operations.
    Buffers,
    /// `let` bindings and reassignment of locals of a reference type.
    RefLocals,
    /// `f32` and the narrow integer types as values, locals and arithmetic.
    NarrowNum,
    /// `Coerce` of an `f32` to a `float`, and of a buffer to a view.
    Coercions,
    /// A class field read, and the write of a scalar field.
    ClassFields,
    /// A module-level `const`, and an immutable module-level `let` of a scalar type.
    ConstRead,
    /// A call of a `@realtime` function or method.
    CallFn,
    /// A call of an interface method that is `@realtime`, and values of interface types.
    Dyn,
    /// A call of a host function marked realtime.
    CallHost,
    /// `Convert`, `NumMethod` (but `checked_*`) and `Math`.
    NumOps,
    /// `panic("literal")`.
    Panic,
    /// `assert(cond, "literal")`.
    Assert,
    /// `defer`.
    Defer,
    /// `none`, `some(object)` and `match` on them.
    OptionObject,
    /// String literals and `const` strings passed along or compared.
    Strings,
}

impl Form {
    /// Every form, in the order of the enum.
    pub const ALL: [Form; 19] = [
        Form::Scalars,
        Form::ForRange,
        Form::ForList,
        Form::ListAccess,
        Form::Buffers,
        Form::RefLocals,
        Form::NarrowNum,
        Form::Coercions,
        Form::ClassFields,
        Form::ConstRead,
        Form::CallFn,
        Form::Dyn,
        Form::CallHost,
        Form::NumOps,
        Form::Panic,
        Form::Assert,
        Form::Defer,
        Form::OptionObject,
        Form::Strings,
    ];

    /// The milestone whose compiler lowers the form (design 6.2, the **Since** column).
    pub fn since(self) -> Since {
        match self {
            Form::Scalars
            | Form::ForRange
            | Form::ListAccess
            | Form::Buffers
            | Form::RefLocals
            | Form::Coercions
            | Form::ClassFields
            | Form::ConstRead
            | Form::CallFn
            | Form::CallHost
            | Form::NumOps
            | Form::Panic
            | Form::Assert => Since::M1,
            Form::ForList | Form::NarrowNum | Form::Dyn | Form::Defer | Form::OptionObject => {
                Since::M2
            }
            Form::Strings => Since::M3,
        }
    }

    /// A short name for the report.
    pub fn name(self) -> &'static str {
        match self {
            Form::Scalars => "scalars and control flow",
            Form::ForRange => "for over a range",
            Form::ForList => "for over a list of scalars",
            Form::ListAccess => "list element, len",
            Form::Buffers => "Buffer, Slice, SliceMut",
            Form::RefLocals => "locals of a reference type",
            Form::NarrowNum => "f32 and narrow integers",
            Form::Coercions => "f32 to float, buffer to view",
            Form::ClassFields => "class fields",
            Form::ConstRead => "module const",
            Form::CallFn => "calls of @realtime functions",
            Form::Dyn => "interface values and calls",
            Form::CallHost => "realtime host functions",
            Form::NumOps => "conversions, number methods, math",
            Form::Panic => "panic with a literal",
            Form::Assert => "assert with a literal",
            Form::Defer => "defer",
            Form::OptionObject => "none and some(object)",
            Form::Strings => "string literals and constants",
        }
    }
}

/// Why a construct is refused: one kind for each row of the "Refused" table of design 6.2 (and
/// the rules that are not about allocation). The name is what `alloc_rows.toml` writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// The form exists in the allow-list, but the compiler of the milestone asked for does not
    /// lower it yet.
    NotYet,
    /// String building: concatenation, interpolation, `print`, `show`, `str` methods.
    StringBuilding,
    /// `Class { .. }`.
    ObjectNew,
    /// `[a, b]`.
    ListLiteral,
    /// `{k: v}`.
    MapLiteral,
    /// A tuple value, a tuple pattern, or a field of a tuple.
    Tuple,
    /// A closure.
    Closure,
    /// A function used as a value, or a call through one.
    FnValue,
    /// `a..b` as a value.
    RangeValue,
    /// A struct: a literal, a read of a field, a local, a parameter, a field of a graph object.
    StructValue,
    /// A write to a struct-typed place, or a `mut self` call on a struct.
    StructWrite,
    /// An enum value other than `none` and `some(object)`, or an enum-typed place.
    EnumValue,
    /// `Coerce` to an interface value.
    CoerceDyn,
    /// `Coerce` to an `Error`.
    CoerceError,
    /// `weak` fields: `ToWeak`, `FromWeak`.
    Weak,
    /// `for mut`: a place hold.
    ForMut,
    /// List, map and set methods, `for` over a map, set, string or iterator, and map and set
    /// values.
    Collection,
    /// `clone()`.
    Clone,
    /// `Buffer[T](n)`.
    BufferNew,
    /// `Channel`, `Mutex`, `Shared`, `task.run`, `go`, `wait*`, `join`, `recv`, `send`.
    Blocking,
    /// A write of a reference to a class field or a container element.
    RefWrite,
    /// A destructuring pattern, a `const` pattern.
    Pattern,
    /// A call of a function that is not `@realtime`, or of an interface method that is not.
    CallUnmarked,
    /// A call of a host function that is not marked realtime, or of a foreign function.
    CallHost,
    /// A call that finds its callee at run time through a type parameter, a generic function or
    /// class.
    Generic,
    /// A function that calls itself, directly or through other `@realtime` functions.
    Recursion,
    /// A module-level `let mut`, a module-level `let` of an aggregate type, or an aggregate
    /// `const` that holds a refused kind.
    ModuleState,
    /// `checked_*`.
    Checked,
    /// A form the design does not list: `assert_eq`, `compare`, `char`, `Bytes`, `ptr`, `is`,
    /// type tests, operator impls.
    Unlisted,
    /// A `panic` or `assert` whose message is not a literal.
    Message,
    /// A class that is part of a `@realtime` processor's object graph has a field of a refused
    /// type.
    GraphField,
    /// A `@realtime` interface method implemented on something that is not a class, or by a
    /// method that is not `@realtime`.
    ImplSite,
}

impl Kind {
    /// The name in `alloc_rows.toml`.
    pub fn name(self) -> &'static str {
        match self {
            Kind::NotYet => "not_yet",
            Kind::StringBuilding => "string_building",
            Kind::ObjectNew => "object_new",
            Kind::ListLiteral => "list_literal",
            Kind::MapLiteral => "map_literal",
            Kind::Tuple => "tuple",
            Kind::Closure => "closure",
            Kind::FnValue => "fn_value",
            Kind::RangeValue => "range_value",
            Kind::StructValue => "struct_value",
            Kind::StructWrite => "struct_write",
            Kind::EnumValue => "enum_value",
            Kind::CoerceDyn => "coerce_dyn",
            Kind::CoerceError => "coerce_error",
            Kind::Weak => "weak",
            Kind::ForMut => "for_mut",
            Kind::Collection => "collection",
            Kind::Clone => "clone",
            Kind::BufferNew => "buffer_new",
            Kind::Blocking => "blocking",
            Kind::RefWrite => "ref_write",
            Kind::Pattern => "pattern",
            Kind::CallUnmarked => "call_unmarked",
            Kind::CallHost => "call_host",
            Kind::Generic => "generic",
            Kind::Recursion => "recursion",
            Kind::ModuleState => "module_state",
            Kind::Checked => "checked",
            Kind::Unlisted => "unlisted",
            Kind::Message => "message",
            Kind::GraphField => "graph_field",
            Kind::ImplSite => "impl_site",
        }
    }

    /// The kind called `name`.
    pub fn from_name(name: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.name() == name)
    }

    /// Every kind, in the order of the enum.
    pub const ALL: [Kind; 32] = [
        Kind::NotYet,
        Kind::StringBuilding,
        Kind::ObjectNew,
        Kind::ListLiteral,
        Kind::MapLiteral,
        Kind::Tuple,
        Kind::Closure,
        Kind::FnValue,
        Kind::RangeValue,
        Kind::StructValue,
        Kind::StructWrite,
        Kind::EnumValue,
        Kind::CoerceDyn,
        Kind::CoerceError,
        Kind::Weak,
        Kind::ForMut,
        Kind::Collection,
        Kind::Clone,
        Kind::BufferNew,
        Kind::Blocking,
        Kind::RefWrite,
        Kind::Pattern,
        Kind::CallUnmarked,
        Kind::CallHost,
        Kind::Generic,
        Kind::Recursion,
        Kind::ModuleState,
        Kind::Checked,
        Kind::Unlisted,
        Kind::Message,
        Kind::GraphField,
        Kind::ImplSite,
    ];

    /// The alternative the hint of a refusal of this kind names.
    fn hint(self) -> &'static str {
        match self {
            Kind::NotYet => {
                "the compiler lowers this form in a later milestone; until then use what the earlier milestones cover"
            }
            Kind::StringBuilding => {
                "build or format text on the main thread and pass it in; log through the main thread"
            }
            Kind::ObjectNew => "build objects at `activate` (in `make`), not in the audio path",
            Kind::ListLiteral => {
                "build lists at `activate`; in the audio path read and write the elements of a list that already exists"
            }
            Kind::MapLiteral => {
                "maps are not available in `@realtime` code; keep the data in lists or buffers built at `activate`"
            }
            Kind::Tuple => "use separate scalar values, or class fields",
            Kind::Closure => {
                "closures are not available in `@realtime` code; call a `@realtime` function or method directly"
            }
            Kind::FnValue => {
                "call the function directly, or call an interface method that is marked `@realtime`"
            }
            Kind::RangeValue => "write `for i in a..b`, which does not build a range",
            Kind::StructValue => {
                "DSP state lives in classes and buffers; copy read-only configuration into scalar class fields in `make`"
            }
            Kind::StructWrite => {
                "structs are copied when they are written; keep mutable state in a class"
            }
            Kind::EnumValue => {
                "return `int` constants; only `none` and `some(object)` of a class are allowed"
            }
            Kind::CoerceDyn => {
                "make the interface value at `activate`, or call the method on the class itself"
            }
            Kind::CoerceError => {
                "errors are values that allocate; use a fault (`panic(\"literal\")`) or an `int` status"
            }
            Kind::Weak => "weak references are not available in `@realtime` code",
            Kind::ForMut => {
                "a `for mut` holds the list place; write an index loop (`for i in 0..xs.len()`)"
            }
            Kind::Collection => {
                "use `for i in a..b` and `list[i]`; lists, maps and sets cannot grow or be iterated by value in `@realtime` code"
            }
            Kind::Clone => "a clone allocates; copy into a buffer that exists (`copy_from`)",
            Kind::BufferNew => "allocate buffers at `activate` and pass them in",
            Kind::Blocking => {
                "use `Atomic`, `Ring` and the buffer swap to talk to the main thread; never wait"
            }
            Kind::RefWrite => {
                "writing a reference may drop the last reference to an object, which frees it; only scalars can be written"
            }
            Kind::Pattern => "use a plain `let` and read the parts one by one",
            Kind::CallUnmarked => "mark the callee `@realtime` if it follows these rules",
            Kind::CallHost => {
                "only host functions marked realtime (`@realtime` in the interface file, `.realtime()` on the registration) can be called"
            }
            Kind::Generic => {
                "use concrete types: generic functions, classes and calls through a type parameter are not available in `@realtime` code"
            }
            Kind::Recursion => "recursion has no bound on the stack; write a loop",
            Kind::ModuleState => {
                "pass the processor as an argument (`self`) and keep state in its fields; use `const` for constants"
            }
            Kind::Checked => {
                "`checked_*` returns an `Option` that allocates when it succeeds; use `wrapping_*` or `saturating_*`, or test the range yourself"
            }
            Kind::Unlisted => "this form is not in the allow-list of `@realtime` code",
            Kind::Message => "write the message as a string literal",
            Kind::GraphField => {
                "keep configuration in scalar fields and objects in classes; copy a struct's fields into the class in `make`"
            }
            Kind::ImplSite => {
                "a method that implements a `@realtime` interface method must itself be written `@realtime` on a class"
            }
        }
    }
}

/// A construct the pass refuses.
#[derive(Clone, Debug)]
pub struct Refusal {
    pub kind: Kind,
    pub span: Span,
    /// What was refused, and where: names the construct and the function.
    pub message: String,
    pub hint: String,
}

impl Refusal {
    /// The error the build reports.
    pub fn diagnostic(&self) -> Diagnostic {
        Diagnostic::error(self.message.clone(), self.span).with_hint(self.hint.clone())
    }
}

/// A use of a form, in the report: the first place and how often.
#[derive(Clone, Copy, Debug)]
pub struct FormUse {
    pub form: Form,
    pub span: Span,
    pub count: usize,
}

/// What the pass found in one `@realtime` function.
#[derive(Clone, Debug)]
pub struct FnReport {
    pub name: String,
    pub span: Span,
    pub forms: Vec<FormUse>,
    /// The `@realtime` functions, interface methods and host functions it calls, once each, in
    /// the order of the first call.
    pub calls: Vec<String>,
    pub refusals: Vec<Refusal>,
}

impl FnReport {
    /// The latest milestone among the forms used.
    pub fn required_since(&self) -> Since {
        self.forms
            .iter()
            .map(|u| u.form.since())
            .max()
            .unwrap_or(Since::M1)
    }
}

/// The result of the pass over a program.
#[derive(Clone, Debug)]
pub struct Report {
    /// The milestone the pass admitted forms of.
    pub since: Since,
    pub fns: Vec<FnReport>,
    /// Refusals that belong to no function body: the impl-site rule and the object graph.
    pub others: Vec<Refusal>,
}

impl Report {
    /// Every refusal, in source order.
    pub fn refusals(&self) -> impl Iterator<Item = &Refusal> {
        self.fns
            .iter()
            .flat_map(|f| f.refusals.iter())
            .chain(self.others.iter())
    }

    /// The errors of the build, in source order.
    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        let mut all: Vec<&Refusal> = self.refusals().collect();
        all.sort_by_key(|r| (r.span.file.0, r.span.start));
        all.into_iter().map(Refusal::diagnostic).collect()
    }

    /// The latest milestone among the forms of all functions.
    pub fn required_since(&self) -> Since {
        self.fns
            .iter()
            .map(FnReport::required_since)
            .max()
            .unwrap_or(Since::M1)
    }

    /// Every form used anywhere.
    pub fn forms(&self) -> HashSet<Form> {
        self.fns
            .iter()
            .flat_map(|f| f.forms.iter().map(|u| u.form))
            .collect()
    }
}

/// Runs the pass over `program`, admitting the forms of milestones up to `since`.
pub fn run(program: &Program, since: Since) -> Report {
    let mut report = Report {
        since,
        fns: Vec::new(),
        others: Vec::new(),
    };
    let marked: Vec<FnId> = program
        .fns
        .iter()
        .enumerate()
        .filter(|(_, f)| f.realtime)
        .map(|(i, _)| FnId(i as u32))
        .collect();
    let mut edges: HashMap<FnId, Vec<(FnId, Span)>> = HashMap::new();
    for &f in &marked {
        let mut w = Walker::new(program, since, f);
        w.function();
        edges.insert(f, std::mem::take(&mut w.edges));
        report.fns.push(w.out);
    }
    recursion(program, &marked, &edges, &mut report);
    impl_sites(program, &mut report);
    report
}

/// Reports every call that closes a cycle of `@realtime` functions.
fn recursion(
    program: &Program,
    marked: &[FnId],
    edges: &HashMap<FnId, Vec<(FnId, Span)>>,
    report: &mut Report,
) {
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        Open,
        Done,
    }
    fn visit(
        f: FnId,
        edges: &HashMap<FnId, Vec<(FnId, Span)>>,
        marks: &mut HashMap<FnId, Mark>,
        found: &mut Vec<(FnId, FnId, Span)>,
    ) {
        marks.insert(f, Mark::Open);
        for &(g, span) in edges.get(&f).map(Vec::as_slice).unwrap_or_default() {
            match marks.get(&g) {
                Some(Mark::Open) => found.push((f, g, span)),
                Some(Mark::Done) => {}
                None => visit(g, edges, marks, found),
            }
        }
        marks.insert(f, Mark::Done);
    }
    let mut marks = HashMap::new();
    let mut found = Vec::new();
    for &f in marked {
        if !marks.contains_key(&f) {
            visit(f, edges, &mut marks, &mut found);
        }
    }
    for (from, to, span) in found {
        let message = if from == to {
            format!(
                "`{}` calls itself, which is refused in `@realtime` code",
                program.fns[from.0 as usize].name
            )
        } else {
            format!(
                "`{}` calls `{}`, which calls it back: recursion is refused in `@realtime` code",
                program.fns[from.0 as usize].name, program.fns[to.0 as usize].name
            )
        };
        let r = Refusal {
            kind: Kind::Recursion,
            span,
            message,
            hint: Kind::Recursion.hint().to_string(),
        };
        if let Some(fr) = report.fns.iter_mut().find(|r| {
            r.name == program.fns[from.0 as usize].name
                && r.span == program.fns[from.0 as usize].span
        }) {
            fr.refusals.push(r);
        }
    }
}

/// The impl-site rule (design 6.5) and the object-graph rule (6.2, struct and enum fields).
fn impl_sites(program: &Program, report: &mut Report) {
    let mut graph_roots: Vec<TypeId> = Vec::new();
    for imp in &program.impls {
        let Some(iface) = program.types.get(imp.iface.0 as usize) else {
            continue;
        };
        let methods = iface.iface_methods();
        let required: Vec<usize> = methods
            .iter()
            .enumerate()
            .filter(|(_, m)| m.realtime)
            .map(|(i, _)| i)
            .collect();
        if required.is_empty() || imp.derived {
            continue;
        }
        let shown = imp.target.render(&program.types);
        // (1) the implementing type is a class.
        let class = match &imp.target {
            Ty::Adt(id, args) => {
                let t = &program.types[id.0 as usize];
                (t.is_class() && !t.is_host_class() && args.is_empty() && t.params.is_empty())
                    .then_some(*id)
            }
            _ => None,
        };
        let first = &methods[required[0]];
        let Some(class) = class else {
            let generic = matches!(&imp.target, Ty::Adt(id, _) if {
                let t = &program.types[id.0 as usize];
                t.is_class() && !t.params.is_empty()
            });
            let (kind, why) = if generic {
                (
                    Kind::Generic,
                    format!(
                        "`{shown}` is a generic class, and generic classes are refused in `@realtime` code"
                    ),
                )
            } else {
                (
                    Kind::ImplSite,
                    format!(
                        "`{}.{}` is `@realtime`, so it must be implemented on a class, and `{shown}` is not one: a struct receiver is copied on every call",
                        iface.name, first.name
                    ),
                )
            };
            report.others.push(Refusal {
                kind,
                span: imp.span,
                message: why,
                hint: kind.hint().to_string(),
            });
            continue;
        };
        graph_roots.push(class);
        // (2) the method is itself marked.
        for &m in &required {
            let Some(Some(f)) = imp.methods.get(m) else {
                continue;
            };
            let def = &program.fns[f.0 as usize];
            let inherited = methods[m].default == Some(*f);
            if def.realtime {
                continue;
            }
            let message = if inherited {
                format!(
                    "the default body of `{}.{}` is inherited by `{shown}`, but it is not written `@realtime`",
                    iface.name, methods[m].name
                )
            } else {
                format!(
                    "`{}` implements `{}.{}`, which is `@realtime`, but is not written `@realtime`",
                    def.name, iface.name, methods[m].name
                )
            };
            report.others.push(Refusal {
                kind: Kind::ImplSite,
                span: def.span,
                message,
                hint: format!(
                    "add `@realtime` above it; this method implements `{}.{}`",
                    iface.name, methods[m].name
                ),
            });
        }
    }
    graph_fields(program, &graph_roots, report);
}

/// The fields of the classes of a processor's object graph: a struct, an enum other than
/// `Option` of an object, a tuple, a map, a set or a function is refused at the class, so the
/// author sees it in `colibri check` and not in the user's DAW (design 6.2).
fn graph_fields(program: &Program, roots: &[TypeId], report: &mut Report) {
    let mut seen: HashSet<TypeId> = HashSet::new();
    let mut work: Vec<TypeId> = roots.to_vec();
    while let Some(t) = work.pop() {
        if !seen.insert(t) {
            continue;
        }
        let def = &program.types[t.0 as usize];
        for field in def.fields() {
            match graph_field(program, &field.ty) {
                Ok(inner) => work.extend(inner),
                Err((kind, what)) => report.others.push(Refusal {
                    kind: Kind::GraphField,
                    span: field.span,
                    message: format!(
                        "the field `{}` of the class `{}` is {what}, which a `@realtime` processor's objects cannot hold",
                        field.name, def.name
                    ),
                    hint: kind.hint().to_string(),
                }),
            }
        }
    }
}

/// The classes `ty` reaches, or why it is refused as a field of the graph.
fn graph_field(program: &Program, ty: &Ty) -> Result<Vec<TypeId>, (Kind, String)> {
    let shown = || ty.render(&program.types);
    match ty {
        Ty::Int(_) | Ty::Float | Ty::F32 | Ty::Bool | Ty::Unit | Ty::Str | Ty::Never => Ok(vec![]),
        Ty::List(t) => graph_field(program, t),
        Ty::Option(t) => match &**t {
            Ty::Adt(id, _) if program.types[id.0 as usize].is_class() => Ok(vec![*id]),
            _ => Err((Kind::EnumValue, format!("`{}`", shown()))),
        },
        Ty::Dyn(..) => Ok(vec![]),
        Ty::Adt(id, args) => {
            let def = &program.types[id.0 as usize];
            match def.kind {
                TypeDefKind::Class { .. } if args.is_empty() && is_user_type(program, *id) => {
                    Ok(vec![*id])
                }
                TypeDefKind::Class { .. } | TypeDefKind::HostClass => Ok(vec![]),
                TypeDefKind::Struct { .. } => {
                    Err((Kind::StructValue, format!("the struct `{}`", def.name)))
                }
                TypeDefKind::Enum { .. } => {
                    Err((Kind::EnumValue, format!("the enum `{}`", def.name)))
                }
                TypeDefKind::Interface { .. } => Ok(vec![]),
            }
        }
        Ty::Tuple(_) => Err((Kind::Tuple, format!("the tuple `{}`", shown()))),
        Ty::Map(..) | Ty::Set(_) => Err((Kind::Collection, format!("`{}`", shown()))),
        Ty::Fn(..) => Err((Kind::Closure, format!("the function value `{}`", shown()))),
        _ => Ok(vec![]),
    }
}

/// Whether `id` is a type of the program (not of the prelude).
fn is_user_type(program: &Program, id: TypeId) -> bool {
    id.0 >= FIRST_USER_TYPE + program.host_types
        || matches!(id, BUFFER_TYPE | SLICE_TYPE | SLICE_MUT_TYPE)
}

/// The walk of one function.
struct Walker<'a> {
    prog: &'a Program,
    since: Since,
    fid: FnId,
    out: FnReport,
    seen: HashSet<(Kind, Span)>,
    edges: Vec<(FnId, Span)>,
    /// The function is the default body of an interface method: its `Self` is the implementing
    /// class, because the body is compiled once for each class (design 6.5).
    default_body: bool,
}

/// What a type is, to the allow-list.
enum TyVerdict {
    Fine,
    Needs(Form),
    Refused(Kind, String),
}

impl<'a> Walker<'a> {
    fn new(prog: &'a Program, since: Since, fid: FnId) -> Self {
        let def = &prog.fns[fid.0 as usize];
        Walker {
            prog,
            since,
            fid,
            out: FnReport {
                name: def.name.clone(),
                span: def.span,
                forms: Vec::new(),
                calls: Vec::new(),
                refusals: Vec::new(),
            },
            seen: HashSet::new(),
            edges: Vec::new(),
            default_body: prog
                .types
                .iter()
                .any(|t| t.iface_methods().iter().any(|m| m.default == Some(fid))),
        }
    }

    fn def(&self) -> &'a FnDef {
        &self.prog.fns[self.fid.0 as usize]
    }

    /// Records that `form` is used at `span`; a form that the compiler does not lower yet is
    /// refused.
    fn allow(&mut self, form: Form, span: Span) {
        match self.out.forms.iter_mut().find(|u| u.form == form) {
            Some(u) => u.count += 1,
            None => {
                self.out.forms.push(FormUse {
                    form,
                    span,
                    count: 1,
                });
                if form.since() > self.since {
                    let what = form.name();
                    let since = form.since().name();
                    self.refuse(
                        Kind::NotYet,
                        span,
                        format!("{what} is not yet supported by the compiler (since {since})"),
                    );
                }
            }
        }
    }

    /// Refuses a construct. `what` says which one; the function is named after it.
    fn refuse(&mut self, kind: Kind, span: Span, what: String) {
        if !self.seen.insert((kind, span)) {
            return;
        }
        let message = format!("{what} in the `@realtime` function `{}`", self.out.name);
        self.out.refusals.push(Refusal {
            kind,
            span,
            message,
            hint: kind.hint().to_string(),
        });
    }

    /// A refusal with a hint of its own.
    fn refuse_hint(&mut self, kind: Kind, span: Span, what: String, hint: String) {
        if !self.seen.insert((kind, span)) {
            return;
        }
        let message = format!("{what} in the `@realtime` function `{}`", self.out.name);
        self.out.refusals.push(Refusal {
            kind,
            span,
            message,
            hint,
        });
    }

    fn render(&self, ty: &Ty) -> String {
        ty.render(&self.prog.types)
    }

    // ---- the function itself ----

    fn function(&mut self) {
        let def = self.def();
        let span = def.span;
        // An interface's default body has the interface's `Self` as a type parameter, and it is
        // compiled for each implementing class: that one is not generic code.
        let own = if self.default_body { 1 } else { 0 };
        if def.type_params > own {
            self.refuse(
                Kind::Generic,
                span,
                "a generic function is refused".to_string(),
            );
        }
        for (i, local) in def.body.locals.iter().enumerate() {
            let is_param = i < def.body.param_count as usize;
            self.local_type(&local.ty, local.span, &local.name, is_param);
        }
        self.value_type(&def.sig.ret.clone(), span, "the result");
        let body = def.body.clone();
        self.block(&body.block);
    }

    fn local_type(&mut self, ty: &Ty, span: Span, name: &str, param: bool) {
        let what = if param {
            format!("the parameter `{name}`")
        } else {
            format!("the local `{name}`")
        };
        if !self.value_type(ty, span, &what) {
            return;
        }
        if !param && !is_scalar(ty) {
            self.allow(Form::RefLocals, span);
        }
    }

    /// Checks that a value of type `ty` can exist in `@realtime` code. Returns whether it can.
    fn value_type(&mut self, ty: &Ty, span: Span, what: &str) -> bool {
        match self.type_verdict(ty) {
            TyVerdict::Fine => true,
            TyVerdict::Needs(f) => {
                self.allow(f, span);
                true
            }
            TyVerdict::Refused(kind, why) => {
                self.refuse(kind, span, format!("{what} has {why}"));
                false
            }
        }
    }

    fn type_verdict(&self, ty: &Ty) -> TyVerdict {
        use TyVerdict::{Fine, Needs, Refused};
        match ty {
            Ty::Int(IntTy::I64) | Ty::Float | Ty::Bool | Ty::Unit | Ty::Never => Fine,
            Ty::Int(_) | Ty::F32 => Needs(Form::NarrowNum),
            Ty::Str => Needs(Form::Strings),
            Ty::Char => Refused(
                Kind::Unlisted,
                "the type `char`, which is not in the allow-list".into(),
            ),
            Ty::Bytes => Refused(
                Kind::Unlisted,
                "the type `Bytes`, which is not in the allow-list".into(),
            ),
            Ty::Tuple(_) => Refused(Kind::Tuple, format!("the tuple type `{}`", self.render(ty))),
            Ty::Map(..) | Ty::Set(_) => {
                Refused(Kind::Collection, format!("the type `{}`", self.render(ty)))
            }
            Ty::Fn(..) => Refused(
                Kind::FnValue,
                format!("the function type `{}`", self.render(ty)),
            ),
            Ty::Ptr(_) => Refused(Kind::Unlisted, format!("the type `{}`", self.render(ty))),
            Ty::Range(_) => Refused(Kind::RangeValue, "a range type".into()),
            Ty::Param(_, name) if self.default_body && &**name == "Self" => Fine,
            Ty::Param(..) => Refused(
                Kind::Generic,
                format!("the type parameter `{}`", self.render(ty)),
            ),
            Ty::Infer(_) | Ty::Error => Fine,
            // A list of structs or tuples is a struct or tuple value in the list.
            Ty::List(t) => match self.type_verdict(t) {
                Refused(k, why) => Refused(k, format!("{why} as the element of a list")),
                other => other,
            },
            Ty::Option(t) => match &**t {
                Ty::Adt(id, _) if self.prog.types[id.0 as usize].is_class() => {
                    match self.type_verdict(t) {
                        Refused(k, why) => Refused(k, why),
                        _ => Needs(Form::OptionObject),
                    }
                }
                _ => Refused(
                    Kind::EnumValue,
                    format!(
                        "the type `{}`: only an `Option` of a class is allowed",
                        self.render(ty)
                    ),
                ),
            },
            Ty::Dyn(id, args) => {
                if !args.is_empty() {
                    Refused(
                        Kind::Generic,
                        format!("the generic interface type `{}`", self.render(ty)),
                    )
                } else if is_user_type(self.prog, *id) {
                    Needs(Form::Dyn)
                } else {
                    Refused(
                        Kind::Unlisted,
                        format!("the interface type `{}`", self.render(ty)),
                    )
                }
            }
            Ty::Adt(id, args) => {
                let def = &self.prog.types[id.0 as usize];
                match &def.kind {
                    TypeDefKind::Struct { .. } => Refused(
                        Kind::StructValue,
                        format!("the struct type `{}`", self.render(ty)),
                    ),
                    TypeDefKind::Enum { .. } => Refused(
                        Kind::EnumValue,
                        format!("the enum type `{}`", self.render(ty)),
                    ),
                    TypeDefKind::Interface { .. } => Fine,
                    TypeDefKind::HostClass => Fine,
                    TypeDefKind::Class { .. } => {
                        if matches!(*id, BUFFER_TYPE | SLICE_TYPE | SLICE_MUT_TYPE) {
                            Fine
                        } else if !args.is_empty() || !def.params.is_empty() {
                            Refused(
                                Kind::Generic,
                                format!("the generic class `{}`", self.render(ty)),
                            )
                        } else if is_user_type(self.prog, *id) {
                            Fine
                        } else {
                            Refused(
                                Kind::Unlisted,
                                format!(
                                    "the type `{}`, which is not available here",
                                    self.render(ty)
                                ),
                            )
                        }
                    }
                }
            }
        }
    }

    // ---- statements and blocks ----

    fn block(&mut self, b: &Block) {
        for s in &b.stmts {
            self.stmt(s);
        }
        if let Some(t) = &b.tail {
            self.expr(t);
        }
    }

    fn stmt(&mut self, s: &Stmt) {
        match &s.kind {
            StmtKind::Let { init, .. } => self.expr(init),
            StmtKind::Expr(e) => self.expr(e),
            StmtKind::Assign { place, rhs, .. } => {
                self.expr(rhs);
                self.write_place(place, s.span);
            }
            StmtKind::LetPat { init, .. } => {
                self.refuse(
                    Kind::Pattern,
                    s.span,
                    "`let` with a pattern (a destructuring) is refused".to_string(),
                );
                self.expr(init);
            }
            StmtKind::Return(e) => {
                self.allow(Form::Scalars, s.span);
                if let Some(e) = e {
                    self.expr(e);
                }
            }
            StmtKind::Break(_) | StmtKind::Continue(_) => self.allow(Form::Scalars, s.span),
            StmtKind::InitGlobal { .. } => {}
            StmtKind::Defer(inner) => {
                self.allow(Form::Defer, s.span);
                self.stmt(inner);
            }
        }
    }

    // ---- places ----

    /// A place that is written (assigned to, or the target of `op=`).
    fn write_place(&mut self, place: &Place, span: Span) {
        if !place.path.is_empty() {
            self.anchor_exprs(&place.anchor);
            self.refuse(
                Kind::StructWrite,
                span,
                format!(
                    "a write to a field of a struct or tuple (`{}`) is refused",
                    place.display
                ),
            );
            return;
        }
        match &place.anchor {
            Anchor::Local(_) => self.allow(Form::Scalars, span),
            Anchor::Global(g) => {
                let name = &self.prog.globals[g.0 as usize].name;
                self.refuse(
                    Kind::ModuleState,
                    span,
                    format!("a write to the module-level value `{name}` is refused"),
                );
            }
            Anchor::ClassField(obj, _) => {
                self.expr(obj);
                if is_scalar(&place.ty) {
                    self.value_type(
                        &place.ty.clone(),
                        span,
                        &format!("the field `{}`", place.display),
                    );
                    self.allow(Form::ClassFields, span);
                } else {
                    self.refuse(
                        Kind::RefWrite,
                        span,
                        format!(
                            "a write of a reference to the field `{}` is refused",
                            place.display
                        ),
                    );
                }
            }
            Anchor::ListElem(list, index, _) => {
                self.expr(list);
                self.expr(index);
                if is_scalar(&place.ty) {
                    self.value_type(
                        &place.ty.clone(),
                        span,
                        &format!("the element `{}`", place.display),
                    );
                    self.allow(Form::ListAccess, span);
                } else {
                    self.refuse(
                        Kind::RefWrite,
                        span,
                        format!(
                            "a write of a reference to the element `{}` is refused",
                            place.display
                        ),
                    );
                }
            }
            Anchor::MapEntry(map, key, _) => {
                self.expr(map);
                self.expr(key);
                self.refuse(
                    Kind::Collection,
                    span,
                    format!("a write to the map entry `{}` is refused", place.display),
                );
            }
            Anchor::BufElem(buf, index) => {
                self.expr(buf);
                self.expr(index);
                self.allow(Form::Buffers, span);
            }
        }
    }

    /// The expressions inside an anchor (the object, the list, the index).
    fn anchor_exprs(&mut self, anchor: &Anchor) {
        match anchor {
            Anchor::Local(_) | Anchor::Global(_) => {}
            Anchor::ClassField(e, _) => self.expr(e),
            Anchor::ListElem(a, b, _) | Anchor::MapEntry(a, b, _) | Anchor::BufElem(a, b) => {
                self.expr(a);
                self.expr(b);
            }
        }
    }

    /// A read of a place.
    fn read_place(&mut self, place: &Place, e: &Expr) {
        let span = e.span;
        if !place.path.is_empty() {
            self.anchor_exprs(&place.anchor);
            let tuple = matches!(place.path.last(), Some(ValueProj::TupleIdx(_)));
            if tuple {
                self.refuse(
                    Kind::Tuple,
                    span,
                    format!(
                        "a read of an element of a tuple (`{}`) is refused",
                        place.display
                    ),
                );
            } else {
                self.refuse(
                    Kind::StructValue,
                    span,
                    format!(
                        "a read of a field of a struct (`{}`) is refused",
                        place.display
                    ),
                );
            }
            return;
        }
        match &place.anchor {
            Anchor::Local(_) => self.allow(Form::Scalars, span),
            Anchor::Global(g) => self.global_read(*g, span),
            Anchor::ClassField(obj, idx) => {
                self.expr(obj);
                let weak = match &obj.ty {
                    Ty::Adt(id, _) => self.prog.types[id.0 as usize]
                        .fields()
                        .get(idx.0 as usize)
                        .is_some_and(|f| f.weak),
                    _ => false,
                };
                if weak {
                    self.refuse(
                        Kind::Weak,
                        span,
                        format!("a read of the `weak` field `{}` is refused", place.display),
                    );
                    return;
                }
                if self.value_type(&e.ty, span, &format!("the field `{}`", place.display)) {
                    self.allow(Form::ClassFields, span);
                }
            }
            Anchor::ListElem(list, index, _) => {
                self.expr(list);
                self.expr(index);
                if self.value_type(&e.ty, span, &format!("the element `{}`", place.display)) {
                    self.allow(Form::ListAccess, span);
                }
            }
            Anchor::MapEntry(map, key, _) => {
                self.expr(map);
                self.expr(key);
                self.refuse(
                    Kind::Collection,
                    span,
                    format!("a read of the map entry `{}` is refused", place.display),
                );
            }
            Anchor::BufElem(buf, index) => {
                self.expr(buf);
                self.expr(index);
                self.allow(Form::Buffers, span);
            }
        }
    }

    /// A read of a module-level value (design 6.2: `const` yes, `let mut` and `let` aggregates
    /// no).
    fn global_read(&mut self, g: GlobalId, span: Span) {
        let def = &self.prog.globals[g.0 as usize];
        let name = def.name.clone();
        if def.mutable {
            self.refuse(
                Kind::ModuleState,
                span,
                format!("a read of the module-level `let mut` `{name}` is refused"),
            );
            return;
        }
        if !def.constant && !matches!(def.ty, Ty::Int(_) | Ty::Float | Ty::F32 | Ty::Bool) {
            self.refuse(
                Kind::ModuleState,
                span,
                format!("a read of the module-level `let` `{name}`, which is not a scalar, is refused: an immutable `let` does not freeze its contents"),
            );
            return;
        }
        let ty = def.ty.clone();
        if !self.const_type_ok(&ty) {
            self.refuse(
                Kind::ModuleState,
                span,
                format!(
                    "a read of the `const` `{name}` of type `{}` is refused: only scalars, strings and lists and objects of those are read through the const table",
                    self.render(&ty)
                ),
            );
            return;
        }
        if self.value_type(&ty, span, &format!("the constant `{name}`")) {
            self.allow(Form::ConstRead, span);
        }
    }

    /// Whether a module-level value of this type can be read through the const table.
    fn const_type_ok(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Int(_) | Ty::Float | Ty::F32 | Ty::Bool | Ty::Str | Ty::Unit => true,
            Ty::List(t) => self.const_type_ok(t),
            Ty::Adt(id, args) => {
                args.is_empty()
                    && self.prog.types[id.0 as usize].is_class()
                    && is_user_type(self.prog, *id)
            }
            _ => false,
        }
    }

    // ---- expressions ----

    fn expr(&mut self, e: &Expr) {
        let span = e.span;
        match &e.kind {
            ExprKind::Lit(l) => match l {
                Lit::Unit | Lit::Bool(_) | Lit::Float(_) => self.allow(Form::Scalars, span),
                Lit::Int(_) | Lit::U64(_) => {
                    if matches!(e.ty, Ty::Int(IntTy::I64)) {
                        self.allow(Form::Scalars, span);
                    } else {
                        self.value_type(&e.ty, span, "the literal");
                    }
                }
                // A constant of an `f32` operation: the fused `BufSetN` of an `f32` buffer and the
                // bulk operations take one (design 3.4), so the literal alone needs no more than
                // an `f32` local or arithmetic does (those are `NarrowNum`).
                Lit::F32(_) => self.allow(Form::Scalars, span),
                Lit::Char(_) => self.refuse(
                    Kind::Unlisted,
                    span,
                    "a `char` literal is refused".to_string(),
                ),
                Lit::Str(_) => self.allow(Form::Strings, span),
            },
            ExprKind::Read(place) => self.read_place(place, e),
            ExprKind::Unary(op, x) => {
                match op {
                    UnOp::Neg(n) => self.num_form(*n, span),
                    UnOp::BitNot(t) => self.num_form(Num::Int(*t), span),
                    UnOp::Not => self.allow(Form::Scalars, span),
                    UnOp::User(_) => self.refuse(
                        Kind::Unlisted,
                        span,
                        "an operator that runs a user `impl` (`Neg`) is refused".to_string(),
                    ),
                }
                self.expr(x);
            }
            ExprKind::Binary(op, a, b) => {
                match op {
                    BinOp::Arith(_, n) => self.num_form(*n, span),
                    BinOp::Bit(_, t) => self.num_form(Num::Int(*t), span),
                    BinOp::Concat => self.refuse(
                        Kind::StringBuilding,
                        span,
                        "string concatenation (`+` on strings) is refused".to_string(),
                    ),
                    BinOp::Cmp(_, operand) => self.compare(*operand, span),
                    BinOp::User(_) => self.refuse(
                        Kind::Unlisted,
                        span,
                        "an operator that runs a user `impl` (`Add`, `Sub`, `Mul`, `Div`) is refused".to_string(),
                    ),
                    BinOp::Is => self.refuse(
                        Kind::Unlisted,
                        span,
                        "`is` (the identity of two references) is refused".to_string(),
                    ),
                }
                self.expr(a);
                self.expr(b);
            }
            ExprKind::And(a, b) | ExprKind::Or(a, b) => {
                self.allow(Form::Scalars, span);
                self.expr(a);
                self.expr(b);
            }
            ExprKind::Call(c) => self.call(c, e),
            ExprKind::Go(inner) => {
                self.refuse(Kind::Blocking, span, "`go` is refused".to_string());
                self.expr(inner);
            }
            ExprKind::GoIn(a, b) => {
                self.refuse(
                    Kind::Blocking,
                    span,
                    "`go` in a group is refused".to_string(),
                );
                self.expr(a);
                self.expr(b);
            }
            ExprKind::StrConcat(parts) => {
                self.refuse(
                    Kind::StringBuilding,
                    span,
                    "string interpolation is refused".to_string(),
                );
                for p in parts {
                    self.expr(p);
                }
            }
            ExprKind::If { cond, then, else_ } => {
                self.allow(Form::Scalars, span);
                self.expr(cond);
                self.block(then);
                if let Some(b) = else_ {
                    self.block(b);
                }
            }
            ExprKind::Block(b) => {
                self.allow(Form::Scalars, span);
                self.block(b);
            }
            ExprKind::Loop { body, .. } => {
                self.allow(Form::Scalars, span);
                self.block(body);
            }
            ExprKind::For(f) => self.for_loop(f, span),
            ExprKind::Struct { fields, .. } => {
                self.refuse(
                    Kind::StructValue,
                    span,
                    "a struct literal is refused".to_string(),
                );
                for f in fields {
                    self.expr(f);
                }
            }
            ExprKind::Object { fields, .. } => {
                self.refuse(
                    Kind::ObjectNew,
                    span,
                    "creating an object is refused".to_string(),
                );
                for f in fields {
                    self.expr(f);
                }
            }
            ExprKind::Variant { ty, args, .. } => {
                // `none` and `some(object)` are the only variants that do not allocate.
                let option_of_object = *ty == OPTION_TYPE
                    && match args.as_slice() {
                        [] => true,
                        [x] => {
                            matches!(&x.ty, Ty::Adt(id, _) if self.prog.types[id.0 as usize].is_class())
                        }
                        _ => false,
                    }
                    && !matches!(&e.ty, Ty::Option(t) if !matches!(&**t, Ty::Adt(..)));
                if option_of_object {
                    self.allow(Form::OptionObject, span);
                } else {
                    self.refuse(
                        Kind::EnumValue,
                        span,
                        "building an enum variant is refused (it allocates, except `none` and `some(object)`)".to_string(),
                    );
                }
                for a in args {
                    self.expr(a);
                }
            }
            ExprKind::Tuple(items) => {
                self.refuse(Kind::Tuple, span, "a tuple value is refused".to_string());
                for i in items {
                    self.expr(i);
                }
            }
            ExprKind::ListLit(items) => {
                self.refuse(
                    Kind::ListLiteral,
                    span,
                    "a list literal is refused".to_string(),
                );
                for i in items {
                    self.expr(i);
                }
            }
            ExprKind::MapLit(items) => {
                self.refuse(
                    Kind::MapLiteral,
                    span,
                    "a map literal is refused".to_string(),
                );
                for (k, v) in items {
                    self.expr(k);
                    self.expr(v);
                }
            }
            ExprKind::ToWeak(x) | ExprKind::FromWeak(x) => {
                self.refuse(
                    Kind::Weak,
                    span,
                    "a `weak` reference is refused".to_string(),
                );
                self.expr(x);
            }
            ExprKind::Project(x, proj) => {
                match proj {
                    ValueProj::TupleIdx(_) => self.refuse(
                        Kind::Tuple,
                        span,
                        "a read of an element of a tuple value is refused".to_string(),
                    ),
                    ValueProj::Field(_) => self.refuse(
                        Kind::StructValue,
                        span,
                        "a read of a field of a struct value is refused".to_string(),
                    ),
                }
                self.expr(x);
            }
            ExprKind::Match { scrutinee, arms } => {
                self.allow(Form::Scalars, span);
                self.expr(scrutinee);
                for arm in arms {
                    self.pat(&arm.pat);
                    if let Some(g) = &arm.guard {
                        self.expr(g);
                    }
                    self.block(&arm.body);
                }
            }
            ExprKind::Coerce(x, c) => {
                match c {
                    Coercion::F32ToFloat | Coercion::ToSlice => self.allow(Form::Coercions, span),
                    Coercion::ToDyn(_) | Coercion::ToDynBound(_) => self.refuse(
                        Kind::CoerceDyn,
                        span,
                        "making an interface value (a coercion to an interface type) is refused"
                            .to_string(),
                    ),
                    Coercion::IntoError(_) | Coercion::ResultIntoError(_) => self.refuse(
                        Kind::CoerceError,
                        span,
                        "converting a value into an `Error` is refused".to_string(),
                    ),
                }
                self.expr(x);
            }
            ExprKind::FnRef { .. } => self.refuse(
                Kind::FnValue,
                span,
                "a function used as a value is refused (a call through it has no known callee)"
                    .to_string(),
            ),
            ExprKind::Closure(_) => {
                self.refuse(Kind::Closure, span, "a closure is refused".to_string());
            }
            ExprKind::Range { start, end, .. } => {
                self.refuse(
                    Kind::RangeValue,
                    span,
                    "a range as a value is refused".to_string(),
                );
                self.expr(start);
                self.expr(end);
            }
            ExprKind::Error => {}
        }
    }

    /// The form of arithmetic on `n`: `int` and `float` are M1, `f32` and the narrow integers M2.
    fn num_form(&mut self, n: Num, span: Span) {
        match n {
            Num::Int(IntTy::I64) | Num::Float => self.allow(Form::Scalars, span),
            Num::Int(_) | Num::F32 => self.allow(Form::NarrowNum, span),
        }
    }

    fn compare(&mut self, operand: Operand, span: Span) {
        match operand {
            Operand::Int(t) => self.num_form(Num::Int(t), span),
            Operand::Float | Operand::Bool | Operand::Unit => self.allow(Form::Scalars, span),
            Operand::F32 => self.allow(Form::NarrowNum, span),
            Operand::Str => self.allow(Form::Strings, span),
            Operand::Char => self.refuse(
                Kind::Unlisted,
                span,
                "a comparison of `char`s is refused".to_string(),
            ),
            Operand::Structural => self.refuse(
                Kind::Unlisted,
                span,
                "a structural comparison (of structs, enums, tuples, collections) is refused"
                    .to_string(),
            ),
        }
    }

    // ---- patterns ----

    fn pat(&mut self, p: &Pat) {
        let span = p.span;
        match &p.kind {
            PatKind::Wild => {}
            PatKind::Bind(_, sub) => {
                if let Some(s) = sub {
                    self.pat(s);
                }
            }
            PatKind::Lit(l) => self.pat_lit(l, span),
            PatKind::Range { lo, hi, .. } => {
                for l in lo.iter().chain(hi.iter()) {
                    self.pat_lit(l, span);
                }
            }
            PatKind::Const(g) => {
                let name = &self.prog.globals[g.0 as usize].name;
                self.refuse(
                    Kind::Pattern,
                    span,
                    format!("a pattern that compares with the constant `{name}` is refused"),
                );
            }
            PatKind::Variant { ty, args, .. } => {
                let of_object = matches!(&p.ty, Ty::Option(t) if matches!(&**t, Ty::Adt(id, _) if self.prog.types[id.0 as usize].is_class()));
                if *ty == OPTION_TYPE && of_object {
                    self.allow(Form::OptionObject, span);
                } else if *ty == OPTION_TYPE {
                    self.refuse(
                        Kind::EnumValue,
                        span,
                        "matching `some` of a value that is not an object is refused (an `Option` of a scalar boxes its value)".to_string(),
                    );
                } else {
                    self.refuse(
                        Kind::EnumValue,
                        span,
                        "matching an enum variant is refused".to_string(),
                    );
                }
                for a in args {
                    self.pat(a);
                }
            }
            PatKind::Struct { fields, .. } => {
                self.refuse(
                    Kind::StructValue,
                    span,
                    "a struct pattern is refused".to_string(),
                );
                for f in fields {
                    self.pat(f);
                }
            }
            PatKind::Tuple(items) => {
                self.refuse(Kind::Tuple, span, "a tuple pattern is refused".to_string());
                for i in items {
                    self.pat(i);
                }
            }
            PatKind::Or(items) => {
                for i in items {
                    self.pat(i);
                }
            }
        }
    }

    fn pat_lit(&mut self, l: &Lit, span: Span) {
        match l {
            Lit::Int(_) | Lit::U64(_) | Lit::Bool(_) | Lit::Unit => self.allow(Form::Scalars, span),
            _ => self.refuse(
                Kind::Pattern,
                span,
                "a pattern on a literal that is not an integer or a bool is refused".to_string(),
            ),
        }
    }

    // ---- loops ----

    fn for_loop(&mut self, f: &ForLoop, span: Span) {
        if f.places {
            self.refuse(
                Kind::ForMut,
                span,
                "`for mut` (a hold on each element's place) is refused".to_string(),
            );
        }
        if matches!(f.binding, ForBinding::Pat(_)) {
            self.refuse(
                Kind::Pattern,
                span,
                "a `for` with a pattern is refused".to_string(),
            );
        }
        match &f.source {
            ForSource::Range { start, end, .. } => {
                self.allow(Form::ForRange, span);
                self.expr(start);
                self.expr(end);
            }
            ForSource::List { list, .. } => {
                let scalar = matches!(&list.ty, Ty::List(t) if is_scalar(t));
                if !scalar && !f.places {
                    self.refuse(
                        Kind::Collection,
                        span,
                        "a `for` over a list whose elements are not scalars is refused".to_string(),
                    );
                } else if !f.places {
                    self.allow(Form::ForList, span);
                }
                self.expr(list);
            }
            ForSource::Map(m) => {
                self.refuse(
                    Kind::Collection,
                    span,
                    "a `for` over a map is refused".to_string(),
                );
                self.expr(m);
            }
            ForSource::Set(s) => {
                self.refuse(
                    Kind::Collection,
                    span,
                    "a `for` over a set is refused".to_string(),
                );
                self.expr(s);
            }
            ForSource::Iter(i) => {
                let what = if matches!(i.ty, Ty::Str) {
                    "a `for` over a string (its characters) is refused"
                } else {
                    "a `for` over an iterator is refused"
                };
                self.refuse(Kind::Collection, span, what.to_string());
                self.expr(i);
            }
        }
        self.block(&f.body);
    }

    // ---- calls ----

    fn call(&mut self, c: &Call, e: &Expr) {
        let span = e.span;
        match &c.callee {
            Callee::Fn(f) => {
                let callee = &self.prog.fns[f.0 as usize];
                if !c.type_args.is_empty() || callee.type_params > 0 {
                    self.refuse(
                        Kind::Generic,
                        span,
                        format!(
                            "a call of the generic function `{}` is refused",
                            callee.name
                        ),
                    );
                } else if !callee.realtime {
                    self.refuse_hint(
                        Kind::CallUnmarked,
                        span,
                        format!("a call of `{}`, which is not `@realtime`, is refused", callee.name),
                        format!("mark `{}` `@realtime` if it follows these rules, or call something that is", callee.name),
                    );
                } else {
                    self.allow(Form::CallFn, span);
                    self.edges.push((*f, span));
                    self.note_call(&callee.name);
                }
            }
            Callee::Bound { iface, method } => {
                let name = self.iface_method_name(*iface, *method);
                self.refuse(
                    Kind::Generic,
                    span,
                    format!("a call of `{name}` through a type parameter is refused"),
                );
            }
            Callee::Dyn { iface, method } => {
                let name = self.iface_method_name(*iface, *method);
                let marked = self.prog.types[iface.0 as usize]
                    .iface_methods()
                    .get(*method as usize)
                    .is_some_and(|m| m.realtime);
                if marked {
                    self.allow(Form::Dyn, span);
                    self.note_call(&name);
                } else {
                    self.refuse_hint(
                        Kind::CallUnmarked,
                        span,
                        format!("a call of the interface method `{name}`, which is not `@realtime`, is refused"),
                        format!("mark `{name}` `@realtime` in the interface"),
                    );
                }
            }
            Callee::Host(h) => {
                let def = &self.prog.host_fns[h.0 as usize];
                if def.ext.is_some() {
                    self.refuse(
                        Kind::CallHost,
                        span,
                        format!("a call of the foreign function `{}` is refused", def.name),
                    );
                } else if !def.type_params.is_empty() {
                    self.refuse(
                        Kind::Generic,
                        span,
                        format!(
                            "a call of the generic host function `{}` is refused",
                            def.name
                        ),
                    );
                } else if !def.realtime {
                    self.refuse(
                        Kind::CallHost,
                        span,
                        format!("a call of the host function `{}`, which is not marked realtime, is refused", def.name),
                    );
                } else {
                    let name = if def.module == "host" {
                        def.name.clone()
                    } else {
                        format!(
                            "{}.{}",
                            def.module.rsplit('.').next().unwrap_or(&def.module),
                            def.name
                        )
                    };
                    self.value_type(&e.ty, span, &format!("the result of `{name}`"));
                    self.allow(Form::CallHost, span);
                    self.note_call(&name);
                }
            }
            Callee::Value => self.refuse(
                Kind::FnValue,
                span,
                "a call through a function value is refused (its callee is unknown)".to_string(),
            ),
            Callee::Intrinsic(i) => self.intrinsic(i, c, e),
        }
        // The message of `panic` and `assert` is part of the form, not a string value.
        let message = match &c.callee {
            Callee::Intrinsic(Intrinsic::Panic) => Some(0),
            Callee::Intrinsic(Intrinsic::Assert) => Some(1),
            _ => None,
        };
        for (i, a) in c.args.iter().enumerate() {
            match a {
                Arg::Value(Expr {
                    kind: ExprKind::Lit(Lit::Str(_)),
                    ..
                }) if message == Some(i) => {}
                Arg::Value(x) => self.expr(x),
                Arg::Place(p) => self.receiver_place(p, span),
            }
        }
    }

    fn note_call(&mut self, name: &str) {
        if !self.out.calls.iter().any(|n| n == name) {
            self.out.calls.push(name.to_string());
        }
    }

    fn iface_method_name(&self, iface: TypeId, method: u32) -> String {
        let t = &self.prog.types[iface.0 as usize];
        match t.iface_methods().get(method as usize) {
            Some(m) => format!("{}.{}", t.name, m.name),
            None => t.name.clone(),
        }
    }

    /// A `mut self` receiver passed as a place.
    fn receiver_place(&mut self, place: &Place, span: Span) {
        let is_struct = matches!(&place.ty, Ty::Adt(id, _) if matches!(self.prog.types[id.0 as usize].kind, TypeDefKind::Struct { .. }))
            || !place.path.is_empty();
        if is_struct {
            self.anchor_exprs(&place.anchor);
            self.refuse(
                Kind::StructWrite,
                span,
                format!("a `mut self` call on the struct `{}` is refused (the receiver is copied and written back)", place.display),
            );
        } else {
            let e = Expr {
                kind: ExprKind::Read(Box::new(place.clone())),
                ty: place.ty.clone(),
                span,
            };
            self.read_place(place, &e);
        }
    }

    fn intrinsic(&mut self, i: &Intrinsic, c: &Call, e: &Expr) {
        let span = e.span;
        match i {
            Intrinsic::Print | Intrinsic::Show | Intrinsic::Format(_) => self.refuse(
                Kind::StringBuilding,
                span,
                "`print`, `show` and formatting (they build a string) are refused".to_string(),
            ),
            Intrinsic::Builtin(b) => self.builtin(*b, span),
            Intrinsic::Panic => {
                if matches!(
                    c.args.first(),
                    Some(Arg::Value(Expr {
                        kind: ExprKind::Lit(Lit::Str(_)),
                        ..
                    }))
                ) {
                    self.allow(Form::Panic, span);
                } else {
                    self.refuse(
                        Kind::Message,
                        span,
                        "a `panic` whose message is not a string literal is refused".to_string(),
                    );
                }
            }
            Intrinsic::Assert => {
                if matches!(
                    c.args.get(1),
                    Some(Arg::Value(Expr {
                        kind: ExprKind::Lit(Lit::Str(_)),
                        ..
                    }))
                ) {
                    self.allow(Form::Assert, span);
                } else {
                    self.refuse(
                        Kind::Message,
                        span,
                        "an `assert` whose message is not a string literal is refused".to_string(),
                    );
                }
            }
            Intrinsic::AssertEq => self.refuse(
                Kind::Unlisted,
                span,
                "`assert_eq` (it shows both values when it fails) is refused".to_string(),
            ),
            Intrinsic::Compare => {
                self.refuse(Kind::Unlisted, span, "`compare` is refused".to_string())
            }
            Intrinsic::ErrorIs(_)
            | Intrinsic::ErrorAs(_)
            | Intrinsic::DynIs(_)
            | Intrinsic::DynAs(_) => {
                self.refuse(
                    Kind::Unlisted,
                    span,
                    "a test of the type of an `Error` or an interface value (`is`, `as`) is refused".to_string(),
                );
            }
            Intrinsic::Ptr(_) => self.refuse(
                Kind::Unlisted,
                span,
                "a method of `ptr` is refused".to_string(),
            ),
            Intrinsic::HostAlive => self.refuse(
                Kind::Unlisted,
                span,
                "`alive()` on a host object is refused".to_string(),
            ),
            Intrinsic::Convert { .. } | Intrinsic::Math(_) => self.allow(Form::NumOps, span),
            Intrinsic::NumMethod(m, n) => {
                if matches!(
                    m,
                    NumMethod::CheckedAdd
                        | NumMethod::CheckedSub
                        | NumMethod::CheckedMul
                        | NumMethod::CheckedDiv
                ) {
                    self.refuse(
                        Kind::Checked,
                        span,
                        "`checked_*` is refused (a success returns a boxed `Option`)".to_string(),
                    );
                } else {
                    self.allow(Form::NumOps, span);
                    if !matches!(n, Num::Int(IntTy::I64) | Num::Float) {
                        self.allow(Form::NarrowNum, span);
                    }
                }
            }
            Intrinsic::Wait
            | Intrinsic::WaitUntil
            | Intrinsic::WaitReal
            | Intrinsic::TaskTick
            | Intrinsic::WaitFor
            | Intrinsic::TaskRun
            | Intrinsic::NewChannel
            | Intrinsic::NewShared
            | Intrinsic::NewMutex
            | Intrinsic::NewCoGroup
            | Intrinsic::NewSignal => self.refuse(
                Kind::Blocking,
                span,
                "waiting, tasks, channels and shared values are refused".to_string(),
            ),
        }
    }

    fn builtin(&mut self, b: Builtin, span: Span) {
        use Builtin::*;
        match b {
            ListLen => self.allow(Form::ListAccess, span),
            BufLen | BufFill | BufCopyFrom | BufScale | BufAddFrom | BufScaleFrom => {
                self.allow(Form::Buffers, span)
            }
            BufNew => self.refuse(
                Kind::BufferNew,
                span,
                "creating a buffer (`Buffer[T](n)`) is refused".to_string(),
            ),
            Clone => self.refuse(Kind::Clone, span, "`clone()` is refused".to_string()),
            BufShow => self.refuse(
                Kind::StringBuilding,
                span,
                "showing a buffer or a view is refused".to_string(),
            ),
            _ => match builtin_kind(b) {
                Kind::StringBuilding => self.refuse(
                    Kind::StringBuilding,
                    span,
                    "a method of `str`, `char` or `Bytes` is refused (it builds a string)".to_string(),
                ),
                Kind::Blocking => self.refuse(
                    Kind::Blocking,
                    span,
                    "a coroutine, task, channel or mutex operation is refused".to_string(),
                ),
                Kind::Unlisted => self.refuse(
                    Kind::Unlisted,
                    span,
                    "an `Option`, `Result` or `Error` method is refused (its closure and its value allocate)".to_string(),
                ),
                _ => self.refuse(
                    Kind::Collection,
                    span,
                    "a method of a list, map, set, range or iterator is refused (it allocates, grows or builds an iterator)".to_string(),
                ),
            },
        }
    }
}

/// The kind of refusal for a built-in that the allow-list does not name.
fn builtin_kind(b: Builtin) -> Kind {
    use Builtin::*;
    match b {
        StrLen
        | StrIsEmpty
        | StrChars
        | StrBytes
        | StrContains
        | StrStartsWith
        | StrEndsWith
        | StrSplit
        | StrTrim
        | StrToUpper
        | StrToLower
        | StrReplace
        | StrFind
        | StrRFind
        | StrFindFrom
        | StrIsCharBoundary
        | StrGet
        | StrIsAscii
        | StrCharCount
        | StrSplitOnce
        | StrRSplitOnce
        | StrDisplayWidth
        | StrGraphemes
        | StrStripAnsi
        | StrTruncateWidth
        | StrPadLeft
        | StrPadRight
        | StrSlice
        | StrToBytes
        | StrTrimStart
        | StrTrimEnd
        | StrTrimMatches
        | StrTrimStartMatches
        | StrTrimEndMatches
        | StrStripPrefix
        | StrStripSuffix
        | StrRepeat
        | StrLines
        | StrBuilderNew
        | StrBuilderPush
        | StrBuilderPushChar
        | StrBuilderLen
        | StrBuilderIsEmpty
        | StrBuilderClear
        | StrBuilderToStr
        | CharIsDigit
        | CharIsNumeric
        | CharIsAlphabetic
        | CharIsAlphanumeric
        | CharIsWhitespace
        | CharIsUppercase
        | CharIsLowercase
        | CharIsAscii
        | CharToUpper
        | CharToLower
        | BytesFromList
        | BytesEmpty
        | BytesLen
        | BytesIsEmpty
        | BytesAt
        | BytesGet
        | BytesSlice
        | BytesSliceOf
        | BytesToList
        | BytesToStr
        | BytesToStrLossy
        | BytesStartsWith
        | BytesEndsWith
        | BytesFind
        | BytesRFind
        | BytesFindFrom
        | BytesContains
        | BytesBuilderNew
        | BytesBuilderPush
        | BytesBuilderPushBytes
        | BytesBuilderPushStr
        | BytesBuilderLen
        | BytesBuilderIsEmpty
        | BytesBuilderClear
        | BytesBuilderToBytes => Kind::StringBuilding,
        OptionIsSome | OptionIsNone | OptionExpect | OptionMap | OptionAndThen | OptionFlatten
        | ResultIsOk | ResultIsErr | ResultExpect | ResultMap | ResultMapErr | ResultAndThen
        | ResultFlatten | ResultOk | ResultErr | ResultContext | ErrorMessage | ErrorContext
        | ErrorCause => Kind::Unlisted,
        CoroutineCancel | CoroutineDone | CoroutineJoin | CoroutineJoinResult | CoGroupCancel
        | CoGroupCount | CoGroupJoinAll | SignalEmit | TaskJoin | TaskDone | TaskTryJoin
        | ChannelSend | ChannelTrySend | ChannelRecv | ChannelSelect | ChannelTryRecv
        | ChannelClose | ChannelIter | SharedGet | MutexGet | MutexSet | MutexWith => {
            Kind::Blocking
        }
        _ => Kind::Collection,
    }
}

/// A value that is a number or a bool, and so can be written into a field or an element
/// without freeing anything.
fn is_scalar(ty: &Ty) -> bool {
    matches!(
        ty,
        Ty::Int(_) | Ty::Float | Ty::F32 | Ty::Bool | Ty::Unit | Ty::Never
    )
}
