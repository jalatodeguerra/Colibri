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

use colibri_syntax::{Diagnostic, SourceMap, Span};

use crate::hir::*;
use crate::types::{
    ATOMIC_TYPE, BUFFER_SLOT_TYPE, BUFFER_TYPE, FIRST_USER_TYPE, IntTy, OPTION_TYPE,
    PARAM_VALUES_TYPE, RING_TYPE, SLICE_MUT_TYPE, SLICE_TYPE, Ty, TypeId, is_buffer_family,
    is_slice_type,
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
/// first. A form that the compiler lowers before the rest of its milestone is moved to the
/// earlier one in [`Form::since`] (`Ring`, `BufferSlot`, `Dyn`, `Defer`, `NarrowNum`), so that the
/// checker accepts exactly what compiles (design 7.3); this constant moves when every form of M2
/// compiles. It was M2 once `none`, `some(object)` and `match` on an `Option` of a class compiled
/// (plan 3.1 a), and is M3 since string literals and `const` strings compile as values that are
/// passed along or compared (plan 3.1 b): every row of the allow-list is lowered.
pub const COMPILED_SINCE: Since = Since::M3;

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
    /// `Atomic[T]` (`load`, `store`, `swap`, `fetch_add`, `compare_exchange`) and `ParamValues`
    /// (`get`, `set`, `len`): the handles of design 8.4, never their construction.
    Sync,
    /// `Ring[T]` (`try_push_from`, `try_pop_into`, `try_pop_or`): the queue of design 8.4, never
    /// its construction.
    Ring,
    /// `BufferSlot[T]` (`current`, `swapped`): the audio side's reads of the buffer swap of
    /// design 8.4, never its construction, `publish`, `collect` or `latch`.
    BufferSlot,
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
    pub const ALL: [Form; 22] = [
        Form::Scalars,
        Form::ForRange,
        Form::ForList,
        Form::ListAccess,
        Form::Buffers,
        Form::Sync,
        Form::Ring,
        Form::BufferSlot,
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
            | Form::Sync
            | Form::Ring
            | Form::BufferSlot
            | Form::RefLocals
            | Form::Coercions
            | Form::ClassFields
            | Form::ConstRead
            | Form::CallFn
            | Form::Dyn
            | Form::Defer
            | Form::ForList
            | Form::CallHost
            | Form::NumOps
            | Form::Panic
            | Form::Assert
            | Form::NarrowNum => Since::M1,
            Form::OptionObject => Since::M2,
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
            Form::Sync => "Atomic, ParamValues",
            Form::Ring => "Ring",
            Form::BufferSlot => "BufferSlot",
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
    /// `Atomic[T](v)`, `ParamValues(n)` and `Ring[T](capacity: n)`: they allocate the shared state.
    SyncNew,
    /// `BufferSlot.publish`, `collect` and `latch`: what moves a buffer from one side to the
    /// other. The main thread publishes and collects (a buffer moves into a shared block, the
    /// ones given back are freed), and the host latches every slot before each block: a latch
    /// inside the block would give back the buffer that a slice from `current()` still reads.
    SlotSwap,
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
            Kind::SyncNew => "sync_new",
            Kind::SlotSwap => "slot_swap",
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
    pub const ALL: [Kind; 34] = [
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
        Kind::SyncNew,
        Kind::SlotSwap,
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
            Kind::SyncNew => {
                "make the `Atomic`, the `ParamValues` or the `Ring` at `activate` (the host's `Link` hands them out) and keep it in a field"
            }
            Kind::SlotSwap => {
                "`publish` and `collect` run on the main thread (in `on_main` or at `activate`) and the host latches every `BufferSlot` before each block; `@realtime` code reads the latched buffer with `current()` and `swapped()`"
            }
            Kind::Blocking => {
                "use `Atomic`, `Ring` and the buffer swap to talk to the main thread; never wait"
            }
            Kind::RefWrite => {
                "writing a reference may drop the last reference to an object, which frees it; only scalars can be written"
            }
            Kind::Pattern => "use a plain `let` and read the parts one by one",
            Kind::CallUnmarked => "mark the callee `@realtime` if it follows these rules",
            Kind::CallHost => {
                "only host functions marked realtime can be called: `#[colibri::export(realtime)]` on a Rust function (`#[colibri(realtime)]` on a method), `.realtime()` on a registration, or `@realtime` in the interface file"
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
    /// The `@realtime` functions and interface methods it calls, once each, in the order of the
    /// first call.
    pub calls: Vec<String>,
    /// The host functions and methods it calls (all marked realtime), once each, in the order of
    /// the first call.
    pub host_calls: Vec<String>,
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

impl Report {
    /// The text of `colibri check --realtime-report`: for each `@realtime` function or method,
    /// where it is, the forms of the allow-list it uses with the milestone whose compiler lowers
    /// each (design 6.2, the **Since** column), what it calls, and every refusal with its kind,
    /// line and hint. Plain text, one fact to a line, in the order of the declarations.
    pub fn render(&self, sources: &SourceMap) -> String {
        use std::fmt::Write as _;
        let place = |span: Span| -> (String, u32, u32) {
            if sources.contains(span.file) {
                let (line, col) = sources.line_col(span.file, span.start);
                (sources.name(span.file).to_string(), line, col)
            } else {
                ("<host>".to_string(), 0, 0)
            }
        };
        let refusals = self.refusals().count();
        let mut out = String::new();
        let _ = writeln!(
            out,
            "@realtime report: {} {}, {} {} (forms admitted: milestone {} and earlier)",
            self.fns.len(),
            if self.fns.len() == 1 {
                "function"
            } else {
                "functions"
            },
            refusals,
            if refusals == 1 { "refusal" } else { "refusals" },
            self.since.name(),
        );
        for f in &self.fns {
            let (file, line, _) = place(f.span);
            let _ = writeln!(out, "\n{}  ({file}:{line})", f.name);
            let mut forms: Vec<&FormUse> = f.forms.iter().collect();
            forms.sort_by_key(|u| (u.form.since(), u.form));
            if forms.is_empty() {
                let _ = writeln!(out, "  forms: none");
            } else {
                let _ = writeln!(out, "  forms:");
                for u in forms {
                    let (_, line, _) = place(u.span);
                    let _ = writeln!(
                        out,
                        "    {} [since {}]: {} {} (first at line {line})",
                        u.form.name(),
                        u.form.since().name(),
                        u.count,
                        if u.count == 1 { "use" } else { "uses" },
                    );
                }
            }
            let list = |names: &[String]| {
                if names.is_empty() {
                    "none".to_string()
                } else {
                    names.join(", ")
                }
            };
            let _ = writeln!(out, "  calls: {}", list(&f.calls));
            let _ = writeln!(out, "  host functions: {}", list(&f.host_calls));
            if f.refusals.is_empty() {
                let _ = writeln!(out, "  refusals: none");
            } else {
                let mut sorted: Vec<&Refusal> = f.refusals.iter().collect();
                sorted.sort_by_key(|r| (r.span.file.0, r.span.start));
                let _ = writeln!(out, "  refusals ({}):", sorted.len());
                for r in sorted {
                    let (_, line, col) = place(r.span);
                    let _ = writeln!(
                        out,
                        "    line {line}:{col} [{}] {}\n      hint: {}",
                        r.kind.name(),
                        r.message,
                        r.hint
                    );
                }
            }
        }
        if !self.others.is_empty() {
            let _ = writeln!(
                out,
                "\nrefusals that belong to no function body ({}):",
                self.others.len()
            );
            let mut sorted: Vec<&Refusal> = self.others.iter().collect();
            sorted.sort_by_key(|r| (r.span.file.0, r.span.start));
            for r in sorted {
                let (file, line, col) = place(r.span);
                let _ = writeln!(
                    out,
                    "  {file}:{line}:{col} [{}] {}\n    hint: {}",
                    r.kind.name(),
                    r.message,
                    r.hint
                );
            }
        }
        out
    }
}

/// Runs the pass over `program`, admitting the forms of milestones up to `since`.
pub fn run(program: &Program, since: Since) -> Report {
    let mut report = Report {
        since,
        fns: Vec::new(),
        others: Vec::new(),
    };
    // The interface whose default body each function is: such a body is compiled once for each
    // implementing class (design 6.5), so its `Self` is not generic.
    let mut defaults: HashMap<FnId, TypeId> = HashMap::new();
    for (i, t) in program.types.iter().enumerate() {
        for m in t.iface_methods() {
            if let Some(f) = m.default {
                defaults.insert(f, TypeId(i as u32));
            }
        }
    }
    let marked: Vec<FnId> = program
        .fns
        .iter()
        .enumerate()
        .filter(|(_, f)| f.realtime)
        .map(|(i, _)| FnId(i as u32))
        .collect();
    let mut edges: HashMap<FnId, Vec<Edge>> = HashMap::new();
    for &f in &marked {
        let mut w = Walker::new(program, since, f, &defaults);
        w.function();
        edges.insert(f, std::mem::take(&mut w.edges));
        report.fns.push(w.out);
    }
    recursion(program, &marked, &edges, &mut report);
    impl_sites(program, &mut report);
    report
}

/// A call in the call graph of `@realtime` functions: the function it can run, where, and for a
/// call that is dispatched on its receiver, the interface method it names (it can run every
/// implementation of that method).
#[derive(Clone, Debug)]
struct Edge {
    to: FnId,
    span: Span,
    via: Option<String>,
}

/// Reports every call that closes a cycle of `@realtime` functions, interface dispatch included
/// (a call of an interface method can run each of its implementations).
fn recursion(
    program: &Program,
    marked: &[FnId],
    edges: &HashMap<FnId, Vec<Edge>>,
    report: &mut Report,
) {
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        Open,
        Done,
    }
    fn visit(
        f: FnId,
        edges: &HashMap<FnId, Vec<Edge>>,
        marks: &mut HashMap<FnId, Mark>,
        found: &mut Vec<(FnId, Edge)>,
    ) {
        marks.insert(f, Mark::Open);
        for e in edges.get(&f).map(Vec::as_slice).unwrap_or_default() {
            match marks.get(&e.to) {
                Some(Mark::Open) => found.push((f, e.clone())),
                Some(Mark::Done) => {}
                None => visit(e.to, edges, marks, found),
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
    let name = |f: FnId| &program.fns[f.0 as usize].name;
    for (from, e) in found {
        let message = match (&e.via, from == e.to) {
            (None, true) => format!(
                "`{}` calls itself, which is refused in `@realtime` code",
                name(from)
            ),
            (None, false) => format!(
                "`{}` calls `{}`, which calls it back: recursion is refused in `@realtime` code",
                name(from),
                name(e.to)
            ),
            (Some(via), true) => format!(
                "`{}` calls `{via}`, which can run `{}` again: recursion is refused in `@realtime` code",
                name(from),
                name(from)
            ),
            (Some(via), false) => format!(
                "`{}` calls `{via}`, which can run `{}`, which calls it back: recursion is refused in `@realtime` code",
                name(from),
                name(e.to)
            ),
        };
        let r = Refusal {
            kind: Kind::Recursion,
            span: e.span,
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
                (is_object_class(program, *id) && args.is_empty() && t.params.is_empty())
                    .then_some(*id)
            }
            _ => None,
        };
        let first = &methods[required[0]];
        let Some(class) = class else {
            let generic = matches!(&imp.target, Ty::Adt(id, _) if {
                is_object_class(program, *id) && !program.types[id.0 as usize].params.is_empty()
            });
            let structure = matches!(&imp.target, Ty::Adt(id, _)
                if matches!(program.types[id.0 as usize].kind, TypeDefKind::Struct { .. }));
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
                        "`{}.{}` is `@realtime`, so it must be implemented on a class of the program, and `{shown}` is not one{}",
                        iface.name,
                        first.name,
                        if structure {
                            ": a struct receiver is copied on every call"
                        } else {
                            ""
                        }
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

/// The fields of the classes of a processor's object graph: whatever the activate-time walk
/// refuses (design 8.3: a struct, an enum other than `Option` of an object, a tuple, a map, a
/// set, a function, a `weak` reference, a host object, a generic class) is refused at the field,
/// so the author sees it in `colibri check` and not in the user's DAW (design 6.2).
fn graph_fields(program: &Program, roots: &[TypeId], report: &mut Report) {
    let mut seen: HashSet<TypeId> = HashSet::new();
    reach(
        program,
        roots.to_vec(),
        Held::Graph,
        &mut seen,
        &mut |def, field, refused| {
            report.others.push(Refusal {
                kind: Kind::GraphField,
                span: field.span,
                message: format!(
                    "the field `{}` of the class `{}` is {}, which a `@realtime` processor's objects cannot hold",
                    field.name, def.name, refused.what
                ),
                hint: refused.hint,
            });
        },
    );
}

/// Where a value is held that `@realtime` code reaches without making it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Held {
    /// A field of an object of a processor's graph (design 8.3: the node kinds of the walk).
    Graph,
    /// A `const` that `@realtime` code reads (design 7.3: a private frozen copy that the same
    /// structural routine makes; a `Buffer` is refused there too).
    Const,
}

/// Why a type cannot be held: what it is, and the alternative.
struct NotHeld {
    what: String,
    hint: String,
}

impl NotHeld {
    fn new(kind: Kind, what: String) -> Self {
        NotHeld {
            what,
            hint: kind.hint().to_string(),
        }
    }
}

/// The classes of the program whose objects `ty` can hold, or why a value of `ty` cannot be held
/// at `at`. Every type is listed: a new kind of type is refused until it is added here.
fn held(program: &Program, ty: &Ty, at: Held) -> Result<Vec<TypeId>, NotHeld> {
    let shown = || format!("`{}`", ty.render(&program.types));
    match ty {
        Ty::Int(_)
        | Ty::Float
        | Ty::F32
        | Ty::Bool
        | Ty::Unit
        | Ty::Never
        | Ty::Str
        | Ty::Bytes
        | Ty::Infer(_)
        | Ty::Error => Ok(vec![]),
        Ty::Char => Err(NotHeld::new(Kind::Unlisted, "a `char`".into())),
        Ty::List(t) => held(program, t, at),
        Ty::Option(t) => match &**t {
            Ty::Adt(id, args) if args.is_empty() && is_object_class(program, *id) => Ok(vec![*id]),
            _ => Err(NotHeld::new(
                Kind::EnumValue,
                format!("{}, an `Option` of something other than a class", shown()),
            )),
        },
        Ty::Dyn(id, args) => {
            if !args.is_empty() {
                return Err(NotHeld::new(
                    Kind::Generic,
                    format!("the generic interface type {}", shown()),
                ));
            }
            iface_classes(program, *id)
        }
        Ty::Adt(id, args) => {
            let def = &program.types[id.0 as usize];
            match &def.kind {
                TypeDefKind::Class { .. } if is_buffer_family(*id) => match at {
                    Held::Graph => Ok(vec![]),
                    Held::Const => Err(NotHeld::new(Kind::BufferNew, format!("the buffer {}", shown()))),
                },
                // A handle on shared state: a leaf of the graph (design 8.3, leaf rule (c)).
                TypeDefKind::Class { .. } if is_sync_type(*id) => match at {
                    Held::Graph => Ok(vec![]),
                    Held::Const => Err(NotHeld::new(Kind::SyncNew, format!("the handle {}", shown()))),
                },
                TypeDefKind::Class { .. } if !is_object_class(program, *id) => Err(NotHeld::new(
                    Kind::Unlisted,
                    format!("the built-in type {}", shown()),
                )),
                TypeDefKind::Class { .. } if !args.is_empty() || !def.params.is_empty() => Err(
                    NotHeld::new(Kind::Generic, format!("the generic class {}", shown())),
                ),
                TypeDefKind::Class { .. } => Ok(vec![*id]),
                TypeDefKind::HostClass if def.io_class => Err(NotHeld {
                    what: format!("the `@io` type {}", shown()),
                    hint: "a value of an `@io` class is the call's `IoBlock`, valid for that call only: take it as a parameter of the function that needs it".into(),
                }),
                TypeDefKind::HostClass => Err(NotHeld {
                    what: format!("the host object type {}", shown()),
                    hint: "a host object lives in the main thread's heap; keep what the audio code needs in fields of its own".into(),
                }),
                TypeDefKind::Struct { .. } => Err(NotHeld::new(
                    Kind::StructValue,
                    format!("the struct `{}`", def.name),
                )),
                TypeDefKind::Enum { .. } => Err(NotHeld::new(
                    Kind::EnumValue,
                    format!("the enum `{}`", def.name),
                )),
                TypeDefKind::Interface { .. } => iface_classes(program, *id),
            }
        }
        Ty::Tuple(_) => Err(NotHeld::new(Kind::Tuple, format!("the tuple {}", shown()))),
        Ty::Map(..) | Ty::Set(_) => Err(NotHeld::new(Kind::Collection, shown())),
        Ty::Fn(..) => Err(NotHeld::new(
            Kind::Closure,
            format!("the function value {}", shown()),
        )),
        Ty::Ptr(_) => Err(NotHeld::new(
            Kind::Unlisted,
            format!("the pointer {}", shown()),
        )),
        Ty::Range(_) => Err(NotHeld::new(
            Kind::RangeValue,
            format!("the range {}", shown()),
        )),
        Ty::Param(..) => Err(NotHeld::new(
            Kind::Generic,
            format!("the type parameter {}", shown()),
        )),
    }
}

/// The classes an interface value of `iface` can hold: every implementation, each of which must
/// be a class (a struct or an enum behind an interface value is a struct or an enum value).
fn iface_classes(program: &Program, iface: TypeId) -> Result<Vec<TypeId>, NotHeld> {
    let name = &program.types[iface.0 as usize].name;
    if !is_user_type(program, iface) {
        return Err(NotHeld::new(
            Kind::Unlisted,
            format!("the built-in interface `{name}`"),
        ));
    }
    let mut out = Vec::new();
    for imp in program.impls.iter().filter(|i| i.iface == iface) {
        match &imp.target {
            Ty::Adt(id, args)
                if args.is_empty()
                    && program.types[id.0 as usize].params.is_empty()
                    && is_object_class(program, *id) =>
            {
                out.push(*id)
            }
            other => {
                return Err(NotHeld::new(
                    Kind::StructValue,
                    format!(
                        "the interface `{name}`, which `{}` implements: a value of that interface can hold one",
                        other.render(&program.types)
                    ),
                ));
            }
        }
    }
    Ok(out)
}

/// Walks the classes reachable from `work` through their fields and calls `bad` for each field
/// that cannot be held at `at` (a `weak` field included: the walk refuses weak references).
fn reach(
    program: &Program,
    mut work: Vec<TypeId>,
    at: Held,
    seen: &mut HashSet<TypeId>,
    bad: &mut dyn FnMut(&TypeDef, &FieldDef, NotHeld),
) {
    while let Some(t) = work.pop() {
        if !seen.insert(t) {
            continue;
        }
        let def = &program.types[t.0 as usize];
        for field in def.fields() {
            if field.weak {
                bad(
                    def,
                    field,
                    NotHeld::new(Kind::Weak, "a `weak` reference".into()),
                );
                continue;
            }
            match held(program, &field.ty, at) {
                Ok(inner) => work.extend(inner),
                Err(why) => bad(def, field, why),
            }
        }
    }
}

/// Whether `id` is a type of the program (not of the prelude).
fn is_user_type(program: &Program, id: TypeId) -> bool {
    id.0 >= FIRST_USER_TYPE + program.host_types
        || matches!(id, BUFFER_TYPE | SLICE_TYPE | SLICE_MUT_TYPE)
        || is_sync_type(id)
}

/// Whether `id` is `Atomic`, `ParamValues`, `Ring` or `BufferSlot`: the core `Value::Sync`
/// handles.
fn is_sync_type(id: TypeId) -> bool {
    matches!(
        id,
        ATOMIC_TYPE | PARAM_VALUES_TYPE | RING_TYPE | BUFFER_SLOT_TYPE
    )
}

/// Whether a value of `id` is a class object of Colibri code (`Value::Obj`): the only payload
/// that `some(...)` holds without a box (`SomeObj`), and the only node of a graph that compiled
/// code reads fields of. Buffers, views and host objects are not.
fn is_object_class(program: &Program, id: TypeId) -> bool {
    id.0 >= FIRST_USER_TYPE + program.host_types
        && matches!(program.types[id.0 as usize].kind, TypeDefKind::Class { .. })
}

/// The walk of one function.
struct Walker<'a> {
    prog: &'a Program,
    since: Since,
    fid: FnId,
    out: FnReport,
    seen: HashSet<(Kind, Span)>,
    edges: Vec<Edge>,
    /// The default bodies of interface methods, with their interface.
    defaults: &'a HashMap<FnId, TypeId>,
    /// The function is the default body of a method of this interface: its `Self` is the
    /// implementing class, because the body is compiled once for each class (design 6.5).
    own_iface: Option<TypeId>,
}

/// What a type is, to the allow-list.
enum TyVerdict {
    Fine,
    Needs(Form),
    Refused(Kind, String),
}

impl<'a> Walker<'a> {
    fn new(
        prog: &'a Program,
        since: Since,
        fid: FnId,
        defaults: &'a HashMap<FnId, TypeId>,
    ) -> Self {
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
                host_calls: Vec::new(),
                refusals: Vec::new(),
            },
            seen: HashSet::new(),
            edges: Vec::new(),
            defaults,
            own_iface: defaults.get(&fid).copied(),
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
        self.refuse_hint(kind, span, what, kind.hint().to_string());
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

    /// Whether `ty` is an io class (`@io @host class`): its value is the call's `IoBlock`.
    fn is_io_value(&self, ty: &Ty) -> bool {
        matches!(ty, Ty::Adt(id, _) if self.prog.types[id.0 as usize].io_class)
    }

    /// An io value that is stored or returned: it is the call's `IoBlock` (design 3.6), valid for
    /// the call only.
    fn refuse_io_store(&mut self, span: Span, how: &str) {
        self.refuse_hint(
            Kind::RefWrite,
            span,
            format!("an `@io` value cannot be {how}"),
            "a value of an `@io` class is the call's `IoBlock`: it exists for the call that was handed it, so pass it down as an argument instead".into(),
        );
    }

    // ---- the function itself ----

    fn function(&mut self) {
        let def = self.def();
        let span = def.span;
        // An interface's default body has the interface's `Self` as a type parameter, and it is
        // compiled for each implementing class: that one is not generic code.
        let own = u32::from(self.own_iface.is_some());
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
        if self.is_io_value(&def.sig.ret) {
            self.refuse_io_store(span, "returned");
        }
        self.value_type(&def.sig.ret.clone(), span, "the result");
        if matches!(def.sig.ret, Ty::Str) {
            self.refuse_hint(
                Kind::Unlisted,
                span,
                "a result of type `str` is refused".to_string(),
                "a string is two machine values (address and length), which a result cannot be: pass it down as an argument, or return an `int` or a `bool`".to_string(),
            );
        }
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
            Ty::Param(_, name) if self.own_iface.is_some() && &**name == "Self" => Fine,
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
                Ty::Adt(id, _) if is_object_class(self.prog, *id) => match self.type_verdict(t) {
                    Refused(k, why) => Refused(k, why),
                    _ => Needs(Form::OptionObject),
                },
                _ => Refused(
                    Kind::EnumValue,
                    format!(
                        "the type `{}`: only an `Option` of a class is allowed (any other `some` is boxed)",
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
                        if matches!(*id, BUFFER_TYPE | SLICE_TYPE | SLICE_MUT_TYPE)
                            || is_sync_type(*id)
                        {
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
                if self.is_io_value(&rhs.ty) && !matches!(place.anchor, Anchor::Local(_)) {
                    self.refuse_io_store(
                        rhs.span,
                        "stored in a field, an element or a module value",
                    );
                }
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
                    if self.is_io_value(&e.ty) {
                        self.refuse_io_store(e.span, "returned");
                    }
                    self.expr(e);
                }
            }
            StmtKind::Break(_) | StmtKind::Continue(_) => self.allow(Form::Scalars, s.span),
            // Only in a script's top level, never in a function body; refused like any other
            // write of module state should it ever reach one.
            StmtKind::InitGlobal { global, .. } => {
                let name = &self.prog.globals[global.0 as usize].name;
                self.refuse(
                    Kind::ModuleState,
                    s.span,
                    format!("the initialisation of the module-level value `{name}` is refused"),
                );
            }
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
            // Reassigning a reference local drops no last reference: whatever it held, another
            // owner holds too (design 6.2, the `let` row).
            Anchor::Local(_) if is_scalar(&place.ty) => self.allow(Form::Scalars, span),
            Anchor::Local(_) => self.allow(Form::RefLocals, span),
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
        if place.path.is_empty()
            && !matches!(place.anchor, Anchor::Local(_))
            && self.is_io_value(&e.ty)
        {
            self.refuse_io_store(
                span,
                "read from a field, an element or a module value (it cannot be stored there)",
            );
        }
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
        if def.constant
            && let Some(what) = self.const_problem(&ty)
        {
            self.refuse_hint(
                Kind::ModuleState,
                span,
                format!(
                    "a read of the `const` `{name}` is refused: it holds {what}, which `@realtime` code cannot read through the const table"
                ),
                "a `const` that `@realtime` code reads is copied when the processor starts: it may hold numbers, bools, strings, classes and lists of those (a class may have an `Option` field), but not an `Option` itself, a list of `Option`s, or a `Buffer`; keep anything else in a field of the processor".to_string(),
            );
            return;
        }
        if self.value_type(&ty, span, &format!("the constant `{name}`")) {
            self.allow(Form::ConstRead, span);
        }
    }

    /// Why a `const` of type `ty` cannot be read by `@realtime` code, if it cannot: a `const`
    /// aggregate is read as a private frozen copy made at `activate` by the structural routine of
    /// the processor's graph, which copies only what the graph may hold, and never a `Buffer`
    /// (design 7.3, 7.6).
    fn const_problem(&self, ty: &Ty) -> Option<String> {
        // The compiler reads a module value as a number, a `bool`, a class object, or a list of
        // those; an `Option` (or a list of them) has no compiled form there, though a field of a
        // const's class may be one.
        let mut elem = ty;
        while let Ty::List(t) = elem {
            elem = t;
        }
        if matches!(elem, Ty::Option(_)) {
            return Some(format!(
                "the `Option` type `{}`, which the const table cannot hold as a whole",
                ty.render(&self.prog.types)
            ));
        }
        let roots = match held(self.prog, ty, Held::Const) {
            Ok(roots) => roots,
            Err(why) => return Some(why.what),
        };
        let mut first = None;
        reach(
            self.prog,
            roots,
            Held::Const,
            &mut HashSet::new(),
            &mut |def, field, why| {
                if first.is_none() {
                    first = Some(format!(
                        "the field `{}` of `{}`, {}",
                        field.name, def.name, why.what
                    ));
                }
            },
        );
        first
    }

    // ---- expressions ----

    fn expr(&mut self, e: &Expr) {
        let span = e.span;
        match &e.kind {
            ExprKind::Lit(l) => match l {
                Lit::Unit | Lit::Bool(_) | Lit::Float(_) => self.allow(Form::Scalars, span),
                // A literal is a constant of the operation it is an operand of. For `f32` and the
                // narrow integers that is the fused store of a buffer element or a bulk operation
                // (design 3.4), which are M1 (`Buffers`); a narrow local, parameter, field or
                // arithmetic is `NarrowNum` where it is declared or computed, so a literal
                // needs nothing more than the context it is used in.
                Lit::Int(_) | Lit::U64(_) | Lit::F32(_) => self.allow(Form::Scalars, span),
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
                    BinOp::Cmp(c, operand) => self.compare(*c, *operand, span),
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
                let object =
                    |t: &Ty| matches!(t, Ty::Adt(id, _) if is_object_class(self.prog, *id));
                let option_of_object = *ty == OPTION_TYPE
                    && match args.as_slice() {
                        [] => true,
                        [x] => object(&x.ty),
                        _ => false,
                    }
                    && matches!(&e.ty, Ty::Option(t) if object(t));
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

    /// The form of arithmetic on `n`: `int` and `float` are `Scalars`, `f32` and the other integer
    /// types `NarrowNum` (both M1 now).
    fn num_form(&mut self, n: Num, span: Span) {
        match n {
            Num::Int(IntTy::I64) | Num::Float => self.allow(Form::Scalars, span),
            Num::Int(_) | Num::F32 => self.allow(Form::NarrowNum, span),
        }
    }

    fn compare(&mut self, op: CmpOp, operand: Operand, span: Span) {
        match operand {
            Operand::Int(t) => self.num_form(Num::Int(t), span),
            Operand::Float | Operand::Bool | Operand::Unit => self.allow(Form::Scalars, span),
            Operand::F32 => self.allow(Form::NarrowNum, span),
            // `==` and `!=` compare the bytes (the `str_eq` slot of design 7.4.6); an order of
            // strings is not one of the forms of the allow-list, and the compiler has none.
            Operand::Str if matches!(op, CmpOp::Eq | CmpOp::Ne) => {
                self.allow(Form::Strings, span);
            }
            Operand::Str => self.refuse_hint(
                Kind::Unlisted,
                span,
                "an order of strings (`<`, `<=`, `>`, `>=`) is refused".to_string(),
                "compare strings with `==` and `!=` only; keep the order as numbers (an `int` code per string)".to_string(),
            ),
            Operand::Char => self.refuse(
                Kind::Unlisted,
                span,
                "a comparison of `char`s is refused".to_string(),
            ),
            Operand::Structural => self.refuse(
                Kind::Unlisted,
                span,
                "a structural comparison (of structs, enums, tuples, collections or objects) is refused"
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
                let of_object = matches!(&p.ty, Ty::Option(t) if matches!(&**t, Ty::Adt(id, _) if is_object_class(self.prog, *id)));
                if *ty == OPTION_TYPE && of_object {
                    self.allow(Form::OptionObject, span);
                } else if *ty == OPTION_TYPE {
                    self.refuse(
                        Kind::EnumValue,
                        span,
                        format!(
                            "matching `{}` is refused: only an `Option` of a class is allowed (any other `some` is boxed)",
                            self.render(&p.ty)
                        ),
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
                // The elements are scalars or strings (a `str` is two machine values, read from
                // the list's own element; the compiler builds `for w in List[str]`).
                let scalar = matches!(&list.ty, Ty::List(t) if is_scalar(t));
                let strings = matches!(&list.ty, Ty::List(t) if matches!(**t, Ty::Str));
                if !scalar && !strings && !f.places {
                    self.refuse(
                        Kind::Collection,
                        span,
                        "a `for` over a list whose elements are not scalars or strings is refused"
                            .to_string(),
                    );
                } else if !f.places {
                    self.allow(Form::ForList, span);
                    if strings {
                        self.allow(Form::Strings, span);
                    }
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
                let default_of = self.defaults.get(f).copied();
                if let Some(iface) = default_of
                    && callee.type_params == 1
                    && self.per_class(iface, &c.type_args)
                {
                    // A default body called on a class: the body compiled for that class.
                    let via = self.iface_method_of(iface, *f);
                    if callee.realtime {
                        self.allow(Form::Dyn, span);
                        self.edges.push(Edge {
                            to: *f,
                            span,
                            via: None,
                        });
                        self.note_call(&via);
                    } else {
                        self.refuse_hint(
                            Kind::CallUnmarked,
                            span,
                            format!("a call of the default body of `{via}`, which is not `@realtime`, is refused"),
                            format!("mark the default body of `{via}` `@realtime` if it follows these rules, or call something that is"),
                        );
                    }
                } else if !c.type_args.is_empty() || callee.type_params > 0 {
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
                    self.edges.push(Edge {
                        to: *f,
                        span,
                        via: None,
                    });
                    self.note_call(&callee.name);
                }
            }
            // In a default body, a call through `Self` is a call of the implementing class's own
            // method: the body is compiled for each class (design 6.5).
            Callee::Bound { iface, method } if self.own_iface == Some(*iface) => {
                self.iface_call(*iface, *method, span)
            }
            Callee::Bound { iface, method } => {
                let name = self.iface_method_name(*iface, *method);
                self.refuse(
                    Kind::Generic,
                    span,
                    format!("a call of `{name}` through a type parameter is refused"),
                );
            }
            Callee::Dyn { iface, method } => self.iface_call(*iface, *method, span),
            Callee::Host(h) => {
                let def = &self.prog.host_fns[h.0 as usize];
                let name = if def.module == "host" {
                    def.name.clone()
                } else {
                    format!(
                        "{}.{}",
                        def.module.rsplit('.').next().unwrap_or(&def.module),
                        def.name
                    )
                };
                if def.ext.is_some() {
                    self.refuse(
                        Kind::CallHost,
                        span,
                        format!("a call of the foreign function `{name}` is refused"),
                    );
                } else if !def.type_params.is_empty() {
                    self.refuse(
                        Kind::Generic,
                        span,
                        format!("a call of the generic host function `{name}` is refused"),
                    );
                } else if !def.realtime {
                    self.refuse(
                        Kind::CallHost,
                        span,
                        format!("a call of the host function `{name}`, which is not marked realtime, is refused"),
                    );
                } else if let Some(bad) = self.host_signature(&self.prog.fns[def.f.0 as usize].sig)
                {
                    // Design 6.2: a realtime host function takes scalars, views and handles and
                    // returns a scalar, a view or a handle that exists; anything else is made
                    // (and freed) by the call, whatever the host promised.
                    self.refuse_hint(
                        Kind::CallHost,
                        span,
                        format!("a call of the host function `{name}`, which {bad}, is refused"),
                        "a realtime host function takes numbers, bools, buffers, views and host objects, and returns a number, a bool, a view or a host object that already exists".to_string(),
                    );
                } else {
                    self.value_type(&e.ty, span, &format!("the result of `{name}`"));
                    self.allow(Form::CallHost, span);
                    if !self.out.host_calls.contains(&name) {
                        self.out.host_calls.push(name);
                    }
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

    /// A call of an interface method on its receiver: allowed when the method is `@realtime`,
    /// and in the call graph it can run every implementation of the method.
    fn iface_call(&mut self, iface: TypeId, method: u32, span: Span) {
        let name = self.iface_method_name(iface, method);
        let marked = self.prog.types[iface.0 as usize]
            .iface_methods()
            .get(method as usize)
            .is_some_and(|m| m.realtime);
        if !marked {
            self.refuse_hint(
                Kind::CallUnmarked,
                span,
                format!(
                    "a call of the interface method `{name}`, which is not `@realtime`, is refused"
                ),
                format!("mark `{name}` `@realtime` in the interface"),
            );
            return;
        }
        self.allow(Form::Dyn, span);
        self.note_call(&name);
        for imp in self.prog.impls.iter().filter(|i| i.iface == iface) {
            if let Some(Some(f)) = imp.methods.get(method as usize) {
                self.edges.push(Edge {
                    to: *f,
                    span,
                    via: Some(name.clone()),
                });
            }
        }
    }

    /// Whether the type arguments of a call of a default body of `iface` name one class, for
    /// which the body is compiled (or this body's own `Self`).
    fn per_class(&self, iface: TypeId, type_args: &[Ty]) -> bool {
        match type_args {
            [Ty::Adt(id, args)] => {
                args.is_empty()
                    && self.prog.types[id.0 as usize].params.is_empty()
                    && is_object_class(self.prog, *id)
            }
            [Ty::Param(_, name)] => self.own_iface == Some(iface) && &**name == "Self",
            _ => false,
        }
    }

    /// The name of the interface method whose default body is `f`.
    fn iface_method_of(&self, iface: TypeId, f: FnId) -> String {
        let t = &self.prog.types[iface.0 as usize];
        match t.iface_methods().iter().find(|m| m.default == Some(f)) {
            Some(m) => format!("{}.{}", t.name, m.name),
            None => t.name.clone(),
        }
    }

    /// What a realtime host function's signature has that `@realtime` code cannot pass or take
    /// back (design 6.2: scalars, views and handles in; a scalar, a view or a handle that
    /// already exists out).
    fn host_signature(&self, sig: &crate::types::FnSig) -> Option<String> {
        let scalar = |t: &Ty| is_scalar(t);
        let handle =
            |t: &Ty| matches!(t, Ty::Adt(id, _) if self.prog.types[id.0 as usize].is_host_class());
        for p in &sig.params {
            let ok = scalar(p)
                || handle(p)
                || matches!(p, Ty::Adt(id, _) if is_buffer_family(*id) || is_sync_type(*id));
            if !ok {
                return Some(format!("takes a `{}`", self.render(p)));
            }
        }
        let r = &sig.ret;
        let ok = scalar(r)
            || handle(r)
            || matches!(r, Ty::Adt(id, _) if is_slice_type(*id) || is_sync_type(*id));
        (!ok).then(|| format!("returns a `{}`", self.render(r)))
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
                        "an `assert` without a string literal as its message is refused"
                            .to_string(),
                    );
                }
            }
            // Design 6.2 brings back `assert` with a literal message, and only it: a failing
            // `assert_eq` shows both values, which a fault record cannot carry.
            Intrinsic::AssertEq => self.refuse_hint(
                Kind::Unlisted,
                span,
                "`assert_eq` (it shows both values when it fails) is refused".to_string(),
                "write `assert(a == b, \"message\")`".to_string(),
            ),
            Intrinsic::Compare => self.refuse_hint(
                Kind::Unlisted,
                span,
                "`compare` is refused (the allow-list has the operators, not `compare`)"
                    .to_string(),
                "compare with `<`, `==` and `>`".to_string(),
            ),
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
            AtomicLoad | AtomicStore | AtomicSwap | AtomicFetchAdd | AtomicCompareExchange
            | ParamsGet | ParamsSet | ParamsLen => self.allow(Form::Sync, span),
            RingPushFrom | RingPopInto | RingPopOr => self.allow(Form::Ring, span),
            RingNew => self.refuse(
                Kind::SyncNew,
                span,
                "creating a `Ring` allocates its slots and is refused".to_string(),
            ),
            SlotCurrent | SlotSwapped => self.allow(Form::BufferSlot, span),
            SlotPublish | SlotCollect => self.refuse(
                Kind::SlotSwap,
                span,
                "`publish` and `collect` of a `BufferSlot` are the main thread's".to_string(),
            ),
            SlotLatch => self.refuse(
                Kind::SlotSwap,
                span,
                "`latch` of a `BufferSlot` is the host's, before the block: inside it, it would give back the buffer that a slice from `current()` still reads".to_string(),
            ),
            SlotNew => self.refuse(
                Kind::SyncNew,
                span,
                "creating a `BufferSlot` allocates and is refused".to_string(),
            ),
            AtomicNew | ParamsNew => self.refuse(
                Kind::SyncNew,
                span,
                "creating an `Atomic` or a `ParamValues` allocates and is refused".to_string(),
            ),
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
        | BytesBuilderToBytes
        | BytesBuilderPushU16Le
        | BytesU16Le
        | BytesBuilderPushU32Le
        | BytesU32Le
        | BytesBuilderPushU64Le
        | BytesU64Le
        | BytesBuilderPushI32Le
        | BytesI32Le
        | BytesBuilderPushI64Le
        | BytesI64Le
        | BytesBuilderPushF32Le
        | BytesF32Le
        | BytesBuilderPushF64Le
        | BytesF64Le => Kind::StringBuilding,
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
