//! The typed, name-resolved intermediate representation (ARCHITECTURE §1).
//!
//! HIR is the contract between the checker and every engine: names are resolved (locals are
//! frame slots, globals and functions are ids), every expression carries its type, and sugar
//! is gone. Bodies refer to each other only by id.

use std::rc::Rc;

use colibri_syntax::Span;

use crate::types::{FnSig, IntTy, ParamId, Ty, TypeId};

/// A function in [`Program::fns`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FnId(pub u32);

/// A host function: an index into [`Program::host_fns`], which is the order of the
/// declarations in the host interface (EMBEDDING §1, §4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HostFnId(pub u32);

/// A module-level value in [`Program::globals`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GlobalId(pub u32);

/// An interface implementation in [`Program::impls`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ImplId(pub u32);

/// A frame slot of one body: one per binding, never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LocalId(pub u32);

/// Identifies a loop within one body, so `break` and `continue` name their target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LoopId(pub u32);

/// A field's index in declaration order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FieldIdx(pub u32);

/// A checked program.
#[derive(Debug)]
pub struct Program {
    pub fns: Vec<FnDef>,
    pub globals: Vec<GlobalDef>,
    /// Every global, in the order its initialiser runs: the ones ordered by dependency first,
    /// then (from [`Program::script_from`] on) the script's `let`/`let mut` in source order.
    pub init_order: Vec<GlobalId>,
    /// Where the globals the script initialises start in `init_order` (DESIGN §4.2): the script
    /// runs `StmtKind::InitGlobal` for each when it reaches its line. It is
    /// `init_order.len()` for a program with `fn main` (every value is initialised first).
    pub script_from: usize,
    /// The top-level statements of the file, in order.
    pub script: Rc<Body>,
    /// `fn main()` if the file defines it.
    pub main: Option<FnId>,
    /// Every struct, enum and class, indexed by [`TypeId`]. Index 0 is the prelude `Option`
    /// enum ([`crate::types::OPTION_TYPE`]), index 1 the prelude `Result`, then the built-in
    /// interfaces and `Error`; user types follow.
    pub types: Vec<TypeDef>,
    /// Every interface implementation: explicit `impl I for T` blocks and the derived
    /// implementations that were used (DESIGN §7.4). The engine dispatches `Callee::Bound`
    /// and `Callee::Dyn` calls through them.
    pub impls: Vec<ImplDef>,
    /// The host functions the program may call, indexed by [`HostFnId`].
    pub host_fns: Vec<HostFnDef>,
    /// The built-ins that take a closure and the prelude function (in Colibri, an entry of
    /// [`Program::fns`]) that does the same. The bytecode VM calls these, so a closure runs as
    /// bytecode and may pause (vm-plan §2.9).
    pub builtin_fns: Vec<(Builtin, FnId)>,
    /// How many types after the prelude's come from the host interface: the user's own types
    /// start at `FIRST_USER_TYPE + host_types`.
    pub host_types: u32,
    /// The module each of those host types was declared in (`host` for the default module,
    /// `std.fs` for a module of the standard library), parallel to the host types: two
    /// modules may each declare an `Error`.
    pub host_type_modules: Vec<String>,
    /// For every type of [`Program::types`], the import name (`clap`, `dsp.filters`) of the source
    /// module that declares it; `None` for a type of the entry file, of the prelude or of a host
    /// module (those have [`TypeDef::module`] or no module at all). It is how a program spells the
    /// type at an import site: `clap.Processor` is the last name of the module and the type.
    /// It is the module's import path, not an alias (`import clap as c` still records `clap`).
    pub type_modules: Vec<Option<String>>,
    /// Every `test "name" { .. }` block of the program's own modules (not of the host or the
    /// standard library), in source order: the entry module first, then the other modules in
    /// load order (ARCHITECTURE §15). Their bodies are ordinary entries of [`Program::fns`].
    pub tests: Vec<TestDef>,
    /// The `test` blocks of script modules (modules of a package that nothing imports and
    /// that have top-level statements): checked, but never run, because running them would need
    /// the script's own initialisers.
    pub skipped_tests: Vec<TestDef>,
    /// The C layout of every `@repr(C)` struct (DESIGN §15.2), by type.
    pub c_layouts: std::collections::BTreeMap<TypeId, CLayout>,
}

/// A type at the C boundary (DESIGN §15.3): what an `extern` signature, a `@repr(C)` field or
/// the element of a `ptr[T]` may be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CTy {
    /// No value: a function that returns nothing, or `ptr[()]` (`void *`).
    Void,
    Bool,
    Int(IntTy),
    F32,
    F64,
    /// `ptr[T]`, or `ptr[T]?` when `nullable` (NULL is `none`).
    Ptr {
        nullable: bool,
    },
    /// `cstr`, or `cstr?` when `nullable`. Only in an `extern` signature.
    CStr {
        nullable: bool,
    },
    /// A `@repr(C)` struct, by value.
    Struct(TypeId),
}

/// The layout of a `@repr(C)` struct on the platform's C ABI: sequential fields, each at the
/// next multiple of its alignment, the whole padded to the largest alignment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CLayout {
    pub fields: Vec<CTy>,
    pub offsets: Vec<usize>,
    pub size: usize,
    pub align: usize,
}

/// What an `extern "C"` function is: which library, which symbol, and its C signature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternDef {
    /// The `@link("name")` of its block; `None` looks in the running program.
    pub lib: Option<String>,
    pub symbol: String,
    pub params: Vec<CTy>,
    pub ret: CTy,
}

/// A `test "name" { .. }` block, compiled as a function `() -> Result[()]`.
#[derive(Clone, Debug)]
pub struct TestDef {
    /// The name written in the source.
    pub name: String,
    /// The module it is in: the file name without `.colibri` for the entry file, the module's
    /// import name otherwise.
    pub module: String,
    /// Whether the module belongs to the program's own package (not a dependency).
    pub root: bool,
    /// The function that runs the test.
    pub f: FnId,
    pub span: Span,
}

/// A function provided by the host program.
#[derive(Clone, Debug)]
pub struct HostFnDef {
    pub name: String,
    /// The host module the function belongs to (`host` for the default one).
    pub module: String,
    /// The function's entry in [`Program::fns`], which has an empty body and carries the
    /// signature and the name shown in stack traces.
    pub f: FnId,
    /// The function's own type parameters, in the order of [`Call::type_args`].
    pub type_params: Vec<crate::types::ParamId>,
    /// Whether the function reads the type arguments of its calls (`@typed`).
    pub typed: bool,
    /// The capability the function needs (`fs`, `os`, `net`, `ffi`, `clock`), if any.
    pub requires: Option<String>,
    /// For a function declared in an `extern "C"` block: the C function it calls. The host
    /// does not provide it; the runtime binds it to the library at load time.
    pub ext: Option<ExternDef>,
    /// The interface marks the function `@realtime` (`Registration::realtime()` in Rust): the
    /// host promises that it neither allocates nor blocks, and `@realtime` code may call it.
    pub realtime: bool,
    /// `@io(accessor)` on a method of an io class: the field of the `IoBlock` it reads. Such a
    /// method is also `realtime`.
    pub io: Option<IoAccessor>,
    /// For a method with a `self` receiver: the type of the class (or struct) it belongs to. A
    /// static function (`Type.make(...)`) has none, however its first parameter is typed.
    pub receiver: Option<TypeId>,
}

/// What a runtime value's type looks like to interface dispatch: the head of a type, without
/// type arguments, since the engine runs generic code with one uniform representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TypeKey {
    Int(IntTy),
    Float,
    F32,
    Bool,
    Char,
    Str,
    Bytes,
    Unit,
    Tuple,
    List,
    Map,
    Set,
    Range,
    Ptr,
    /// A struct, enum or class (`Option` is the enum at [`crate::types::OPTION_TYPE`]).
    Adt(TypeId),
}

/// `impl I for T`, or the derived implementation of a built-in interface.
#[derive(Clone, Debug)]
pub struct ImplDef {
    pub iface: TypeId,
    pub iface_args: Vec<Ty>,
    /// The implementing type; it may mention the impl's own type parameters.
    pub target: Ty,
    /// The head of `target`, which the engine dispatches on.
    pub key: TypeKey,
    /// For `Add`, `Sub`, `Mul` and `Div`: the head of the right-hand type `R`, which an operator
    /// impl is chosen by together with `key` (`None` when `R` is a type parameter, and for every
    /// other interface).
    pub rhs: Option<TypeKey>,
    /// One entry per interface method, in the interface's declaration order: the function
    /// that runs (the impl's own, or the interface's default). `None` for the methods of a
    /// derived built-in implementation, which the engine provides itself.
    pub methods: Vec<Option<FnId>>,
    /// Whether this is a derived implementation of a built-in interface.
    pub derived: bool,
    pub span: Span,
}

impl Program {
    /// The function with this source name.
    pub fn fn_by_name(&self, name: &str) -> Option<FnId> {
        self.fns
            .iter()
            .position(|f| f.name == name && f.host.is_none())
            .map(|i| FnId(i as u32))
    }
}

/// A user-defined type (ARCHITECTURE §1: bodies refer to types only by id).
#[derive(Clone, Debug)]
pub struct TypeDef {
    pub name: String,
    pub span: Span,
    /// The type parameters, in order; `Ty::Adt(id, args)` gives one argument for each.
    pub params: Vec<ParamId>,
    pub kind: TypeDefKind,
    /// The named host module (`std.fs`, `jobs`) that declared this type; `None` for a type of
    /// the program's own modules, the prelude or the default `host` module. A type of a named
    /// module is that module's own: two modules may each declare a `Child` or an `Error`, and
    /// it is shown as `module.Name`, the name a script writes (`process.Child`, `fs.Error`).
    pub module: Option<String>,
    /// An enum a host module declared as its own with `register_module_enum`
    /// (`@module enum Error`): it is *open*, the module may add variants, so a `match` outside
    /// it needs a catch-all arm (DESIGN §10.2).
    pub open: bool,
    /// A host class marked `@host(shared)`: its values are immutable `Send + Sync` handles that
    /// may cross thread boundaries (`task.run`, `Channel`, `Shared`, `Mutex`).
    pub shared_host: bool,
    /// A host class marked `@io`: an io class (real-time design 3.6). In compiled real-time code
    /// a value of it is the hidden `io` pointer, and its `@io(accessor)` methods are loads.
    pub io_class: bool,
}

#[derive(Clone, Debug)]
pub enum TypeDefKind {
    /// Fields in declaration order; their defaults live at the literals that omit them.
    Struct {
        fields: Vec<FieldDef>,
    },
    /// A reference type with identity (DESIGN §7.2); same field layout as a struct.
    Class {
        fields: Vec<FieldDef>,
    },
    /// A class of the embedding program (EMBEDDING §2): an opaque object with identity, no
    /// fields and no literal; only the host creates one, and its methods are the host's.
    HostClass,
    Enum {
        variants: Vec<VariantDef>,
    },
    /// An interface (DESIGN §9.2); as a type it means a dynamically dispatched value.
    Interface {
        methods: Vec<IfaceMethod>,
    },
}

/// A method of an interface. `Callee::Bound` and `Callee::Dyn` name it by its index.
#[derive(Clone, Debug)]
pub struct IfaceMethod {
    pub name: String,
    pub span: Span,
    /// `Some(mutable)` (`mut self` is `Some(true)`); every interface method has a receiver.
    pub receiver: Option<bool>,
    /// The default implementation, if the interface provides one.
    pub default: Option<FnId>,
    /// `@realtime` on the method: every implementation must be a `@realtime` method of a class
    /// (real-time design §6.5).
    pub realtime: bool,
}

#[derive(Clone, Debug)]
pub struct FieldDef {
    /// For a positional enum payload, the position (`"0"`, `"1"`).
    pub name: String,
    /// The declared type; for a `weak T` field this is `T` (reads give `T?`).
    pub ty: Ty,
    pub span: Span,
    /// A `weak` class field (DESIGN §11.5): it stores a weak reference, and reading it gives
    /// `ty?`.
    pub weak: bool,
    /// For a field of a struct that has a default value, a zero-argument function that
    /// computes it. Literals inline the default expression; this is for code that builds a
    /// struct without a literal (`json.decode`), where an absent field takes its default.
    pub default: Option<FnId>,
    /// `@rename("x")`: the key serializers (`json`) use instead of `name`.
    pub rename: Option<String>,
    /// `@skip`: serializers neither write the field nor read it (it takes its default).
    pub skip: bool,
    /// `@skip_none`: serializers leave the field out when it is `none` (the key is absent), and
    /// read an absent key as `none`, as they always did for an optional field.
    pub skip_none: bool,
    /// `@describe("text")`: what `json.schema` puts in the field's `description`.
    pub describe: Option<String>,
}

impl FieldDef {
    /// The key a serializer uses for the field: the `@rename` or the field's name.
    pub fn key(&self) -> &str {
        self.rename.as_deref().unwrap_or(&self.name)
    }
}

#[derive(Clone, Debug)]
pub struct VariantDef {
    pub name: String,
    pub span: Span,
    /// The payload, empty for a unit variant.
    pub fields: Vec<FieldDef>,
    /// Whether the payload fields have names (`Circle(radius: float)`).
    pub named: bool,
}

impl TypeDef {
    /// The name as shown to the user: `fs.Error` for the `Error` of the module `std.fs` and
    /// `process.Child` for its `Child` (the module's last path segment, as a script writes it),
    /// the plain name for any other type.
    pub fn display_name(&self) -> std::borrow::Cow<'_, str> {
        match &self.module {
            Some(m) => format!("{}.{}", m.rsplit('.').next().unwrap_or(m), self.name).into(),
            None => std::borrow::Cow::Borrowed(&self.name),
        }
    }

    /// Whether this is an enum a host module declared as its own, which can grow.
    pub fn is_open_enum(&self) -> bool {
        self.open && matches!(self.kind, TypeDefKind::Enum { .. })
    }

    /// The variants of an enum (empty for a struct).
    pub fn variants(&self) -> &[VariantDef] {
        match &self.kind {
            TypeDefKind::Enum { variants } => variants,
            TypeDefKind::Struct { .. }
            | TypeDefKind::Class { .. }
            | TypeDefKind::HostClass
            | TypeDefKind::Interface { .. } => &[],
        }
    }

    /// The fields of a struct or class (empty for an enum).
    pub fn fields(&self) -> &[FieldDef] {
        match &self.kind {
            TypeDefKind::Struct { fields } | TypeDefKind::Class { fields } => fields,
            TypeDefKind::Enum { .. } | TypeDefKind::HostClass | TypeDefKind::Interface { .. } => {
                &[]
            }
        }
    }

    /// The methods of an interface (empty for anything else).
    pub fn iface_methods(&self) -> &[IfaceMethod] {
        match &self.kind {
            TypeDefKind::Interface { methods } => methods,
            _ => &[],
        }
    }

    pub fn is_interface(&self) -> bool {
        matches!(self.kind, TypeDefKind::Interface { .. })
    }

    pub fn is_enum(&self) -> bool {
        matches!(self.kind, TypeDefKind::Enum { .. })
    }

    /// A reference type with identity: a `class`, or a class of the host.
    pub fn is_class(&self) -> bool {
        matches!(
            self.kind,
            TypeDefKind::Class { .. } | TypeDefKind::HostClass
        )
    }

    /// A class of the embedding program.
    pub fn is_host_class(&self) -> bool {
        matches!(self.kind, TypeDefKind::HostClass)
    }

    /// A host class marked `@host(shared)` that can safely cross thread boundaries.
    pub fn is_shared_host_class(&self) -> bool {
        self.shared_host && matches!(self.kind, TypeDefKind::HostClass)
    }
}

/// A function declaration with its body.
#[derive(Debug)]
pub struct FnDef {
    pub name: String,
    pub sig: FnSig,
    pub span: Span,
    pub body: Rc<Body>,
    /// How many type parameters the function has in scope (its own plus those of its `impl`
    /// or interface). Calls record one type argument for each in [`Call::type_args`].
    pub type_params: u32,
    /// For a host function, its id; the body is empty and never runs.
    pub host: Option<HostFnId>,
    /// Written `@realtime` (never set on a host function: see [`HostFnDef::realtime`]).
    pub realtime: bool,
}

/// A module-level `const`, `let` or `let mut`.
#[derive(Debug)]
pub struct GlobalDef {
    pub name: String,
    pub ty: Ty,
    pub mutable: bool,
    /// Declared with `const`: a thread task's isolate has it too (DESIGN §4.2).
    pub constant: bool,
    pub span: Span,
    /// Computes the initial value; runs once, before the script's first statement.
    pub init: Rc<Body>,
}

/// Everything the engine needs to run one function, initialiser or script.
#[derive(Clone, Debug)]
pub struct Body {
    /// Shown in stack traces.
    pub name: String,
    pub span: Span,
    /// The first `param_count` locals are the parameters, in order.
    pub param_count: u32,
    pub locals: Vec<LocalInfo>,
    /// The function's top-level block. Its drop list starts with the parameters.
    pub block: Block,
    pub ret: Ty,
    /// A `mut self` method: its first parameter is an in/out receiver. When the call ends,
    /// the engine takes the final value of local 0 back out and the caller writes it to the
    /// receiver place (ARCHITECTURE §4).
    pub mutates_self: bool,
    /// For the lifted body of a closure: the locals that hold its captured variables, in
    /// capture order. The caller of a closure fills them; they die with the call's frame,
    /// after the body's own locals. Empty for every other body.
    pub captures: Vec<LocalId>,
}

/// How a local's slot is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Storage {
    /// The value lives in the frame slot.
    Slot,
    /// The value lives in a shared cell: the local is captured by a closure, is `let mut` and is
    /// assigned after its initialisation (ARCHITECTURE §1). A fresh cell is made each time the
    /// local is bound, so a loop iteration or a block entered twice gets its own.
    Cell,
}

#[derive(Clone, Debug)]
pub struct LocalInfo {
    pub name: String,
    pub ty: Ty,
    pub mutable: bool,
    pub storage: Storage,
    pub span: Span,
}

/// A braced scope. `locals` lists the bindings declared directly in it, in declaration order,
/// which is also the order they are dropped in reverse.
#[derive(Clone, Debug)]
pub struct Block {
    pub locals: Vec<LocalId>,
    pub stmts: Vec<Stmt>,
    /// The block's value; without it the block is `()` (or `!` if it cannot finish).
    pub tail: Option<Box<Expr>>,
    pub ty: Ty,
    pub span: Span,
}

/// A statement; every statement is a temporary scope.
#[derive(Clone, Debug)]
pub struct Stmt {
    pub span: Span,
    pub kind: StmtKind,
}

#[derive(Clone, Debug)]
pub enum StmtKind {
    /// Initialises a local declared by the enclosing block.
    Let {
        local: LocalId,
        init: Expr,
    },
    /// Evaluates for effect and drops the value.
    Expr(Expr),
    /// `place = rhs`, or `place op= rhs` when `op` is set (the place is read, combined and
    /// written once).
    Assign {
        place: Place,
        op: Option<BinOp>,
        rhs: Expr,
    },
    /// `let (a, b) = init`: destructures with an irrefutable pattern, binding locals declared
    /// by the enclosing block.
    LetPat {
        pat: Pat,
        init: Expr,
    },
    Return(Option<Expr>),
    Break(LoopId),
    Continue(LoopId),
    /// The line of a script's module-level `let`/`let mut`: runs its initialiser and stores the
    /// value in the global (DESIGN §4.2). Only in [`Program::script`].
    InitGlobal {
        global: GlobalId,
        init: Rc<Body>,
    },
    /// `defer stmt`: registers `stmt` on the enclosing block's cleanup list; it runs when the
    /// block exits, in last-in first-out order with the drops of the block's bindings
    /// (DESIGN §6.1, ARCHITECTURE §6).
    Defer(Rc<Stmt>),
}

/// An assignable location: an anchor plus a path of value projections.
#[derive(Clone, Debug)]
pub struct Place {
    pub anchor: Anchor,
    pub path: Vec<ValueProj>,
    pub ty: Ty,
    /// The source text of the place, for guard messages.
    pub display: String,
}

/// Where a place starts. Collections and classes are references, so only the innermost one is
/// the anchor and everything before it is an ordinary read (ARCHITECTURE §1).
#[derive(Clone, Debug)]
pub enum Anchor {
    Local(LocalId),
    Global(GlobalId),
    /// A field of a class object: the expression yields the object.
    ClassField(Box<Expr>, FieldIdx),
    /// A list element: list, index, and the source text of the list for guard messages.
    ListElem(Box<Expr>, Box<Expr>, String),
    /// A map entry: map, key, and the source text of the map for guard messages.
    MapEntry(Box<Expr>, Box<Expr>, String),
    /// An element of a `Buffer[T]`: buffer and index. The place's type is the element type, and its
    /// path is always empty (an element is a number).
    BufElem(Box<Expr>, Box<Expr>),
}

/// A step through a value type (struct field or tuple element).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueProj {
    Field(FieldIdx),
    TupleIdx(u32),
}

#[derive(Clone, Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub ty: Ty,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum ExprKind {
    Lit(Lit),
    /// Reads a place.
    Read(Box<Place>),
    Unary(UnOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    /// `a && b`; `b` runs only when `a` is true.
    And(Box<Expr>, Box<Expr>),
    /// `a || b`; `b` runs only when `a` is false.
    Or(Box<Expr>, Box<Expr>),
    Call(Box<Call>),
    /// `go call(..)` (DESIGN §14.2): the operand is an [`ExprKind::Call`] whose callee is
    /// a function, a function value, an interface method or a host function (never a `mut self`
    /// receiver or an intrinsic). The arguments are evaluated on the caller's fiber, the call
    /// itself runs on a new coroutine, and the value is its `Coroutine[T]` handle, where `T`
    /// is the call's type.
    Go(Box<Expr>),
    /// `group.go(call(..))` (DESIGN §14.2): like [`ExprKind::Go`], and the coroutine is owned
    /// by the `CoGroup` value of the first operand, which is evaluated first.
    GoIn(Box<Expr>, Box<Expr>),
    /// Concatenates its string parts (the desugaring of string interpolation).
    StrConcat(Vec<Expr>),
    If {
        cond: Box<Expr>,
        then: Box<Block>,
        else_: Option<Box<Block>>,
    },
    Block(Box<Block>),
    /// Runs `body` until a `break` to this loop (`while` is a `Loop` around an `If`).
    Loop {
        id: LoopId,
        body: Box<Block>,
    },
    /// `for i in a..b`, or over a list, map, set or string.
    For(Box<ForLoop>),
    /// `Player { .. }`: one value per field in declaration order (defaults already filled).
    Struct {
        ty: TypeId,
        fields: Vec<Expr>,
    },
    /// `Node { .. }` for a class: allocates an object with one value per field in declaration
    /// order (defaults filled; a `weak` field holds a [`ExprKind::ToWeak`]).
    Object {
        ty: TypeId,
        fields: Vec<Expr>,
    },
    /// `Shape.Circle(2.0)`: the payload values in declaration order.
    Variant {
        ty: TypeId,
        variant: u32,
        args: Vec<Expr>,
    },
    Tuple(Vec<Expr>),
    /// `[a, b]`; `[]` is the empty list.
    ListLit(Vec<Expr>),
    /// `{k: v}`; `{:}` is the empty map. Insertion-ordered; a repeated key keeps the last value.
    MapLit(Vec<(Expr, Expr)>),
    /// A strong reference (or an `Option` of one) stored as a weak one: `StrongToWeak` /
    /// `OptionToWeak` of ARCHITECTURE §1.
    ToWeak(Box<Expr>),
    /// The value of a weak field read as `T?`: `WeakToOption`.
    FromWeak(Box<Expr>),
    /// A field or tuple element of a value that is not a place (`make().x`).
    Project(Box<Expr>, ValueProj),
    /// The first arm whose pattern matches (and whose guard holds) runs. The scrutinee lives
    /// for the whole construct. Checked exhaustive, so some arm always runs.
    Match {
        scrutinee: Box<Expr>,
        arms: Vec<Arm>,
    },
    /// An implicit or explicit (`as`) conversion.
    Coerce(Box<Expr>, Coercion),
    /// A function used as a value (`let f = add`, `max[int]`, `Particle.new`). `type_args` are
    /// the function's type arguments, as in [`Call::type_args`].
    FnRef {
        f: FnId,
        type_args: Vec<Ty>,
    },
    /// A closure expression: builds a closure object that captures variables of the enclosing
    /// body (ARCHITECTURE §1, DESIGN §6.2).
    Closure(Box<ClosureExpr>),
    /// `a..b` / `a..=b` as a value of type `Range[int]`.
    Range {
        start: Box<Expr>,
        end: Box<Expr>,
        inclusive: bool,
    },
    /// Left behind after a diagnostic; never reaches an engine.
    Error,
}

/// A closure expression. The body is the lifted function `f`; each capture copies a local of
/// the enclosing body into a local of the closure's body when the closure is created.
#[derive(Clone, Debug)]
pub struct ClosureExpr {
    pub f: FnId,
    pub captures: Vec<Capture>,
}

/// One captured variable (ARCHITECTURE §1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capture {
    /// The local of the enclosing body.
    pub outer: LocalId,
    /// The local of the closure's body that holds it while the closure runs.
    pub inner: LocalId,
    pub mode: CaptureMode,
}

/// How a closure holds a captured variable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureMode {
    /// The value is copied into the closure (a reference is shared, a struct is copied).
    ByValue,
    /// The variable lives in a shared cell that the enclosing body and the closure both see.
    Cell,
    /// A weak reference to a class object: inside the closure the name is `T?`.
    Weak,
}

/// A conversion the checker made explicit (ARCHITECTURE §1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coercion {
    /// A value of a type with a known implementation becomes an interface value (DESIGN §9.2).
    ToDyn(ImplId),
    /// The same, for a value whose type is a type parameter with this interface as a bound:
    /// the implementation is found from the value at runtime.
    ToDynBound(TypeId),
    /// A value of a type that implements `IntoError` becomes an `Error` that keeps the value
    /// (DESIGN §10.1); an `Error` stays as it is.
    IntoError(ErrorConv),
    /// `Result[T, E]` becomes `Result[T, Error]`: the payload of `err` is converted as by
    /// [`Coercion::IntoError`].
    ResultIntoError(ErrorConv),
    /// An `f32` becomes a `float` (DESIGN §5.1); lossless.
    F32ToFloat,
    /// A `Buffer[T]` or `SliceMut[T]` is lent as a `Slice[T]` or `SliceMut[T]` (real-time design
    /// §3.1). The same object at run time: nothing runs.
    ToSlice,
}

/// How a value is turned into an `Error`: the engine records the implementation with the error
/// so that its message can be asked for later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorConv {
    /// The `IntoError` implementation of the value's type, known statically.
    Impl(ImplId),
    /// The type is a parameter bounded by `IntoError`: the implementation is found from the
    /// value at runtime.
    Bound,
    /// A variant of an enum a host module declared as its own (`fs.Error.NotFound`, see
    /// [`TypeDef::is_open_enum`]): it converts without an implementation, keeping the value,
    /// and its message is the `Show` of the value, the variant's name. A program cannot write
    /// `impl IntoError for fs.Error`, so the standard library may give it one later.
    OpenEnum,
}

/// A `for` loop. The binding is fresh per iteration: its locals are listed in `body.locals`,
/// so the body's scope exit releases them each time round.
#[derive(Clone, Debug)]
pub struct ForLoop {
    pub id: LoopId,
    pub binding: ForBinding,
    pub source: ForSource,
    /// `for mut x in list`: the element is a place; the final value of the binding is written
    /// back after each iteration (DESIGN §11.6). Only lists.
    pub places: bool,
    /// `for mut x in xs` where `xs` is a plain local that the body, its closures and its defers
    /// never name. The element's slot may then be lent to the binding for the trip (the VM
    /// decides, from the storage and the element type).
    pub lend: bool,
    pub body: Block,
}

/// What a `for` loop binds each iteration.
#[derive(Clone, Debug)]
pub enum ForBinding {
    /// `for _ in ..`
    None,
    Local(LocalId),
    /// `for (k, v) in map`: an irrefutable pattern whose bindings are locals of the body.
    Pat(Pat),
}

/// What a `for` loop iterates. Collection sources hold the mutation guard for the whole loop.
#[derive(Clone, Debug)]
pub enum ForSource {
    Range {
        start: Expr,
        end: Expr,
        inclusive: bool,
    },
    /// Elements of a list; `name` is its source text for guard messages.
    List {
        list: Expr,
        name: String,
    },
    /// `(key, value)` tuples in insertion order.
    Map(Expr),
    Set(Expr),
    /// Anything else iterable: the expression is an iterator (`Iter[T]`, a built-in iterator
    /// object or a boxed user implementation); each trip calls its `next`.
    Iter(Expr),
}

/// A `match` arm. `body.locals` starts with the pattern's bindings, which are bound before the
/// guard runs and dropped when the arm ends (or when the guard fails).
#[derive(Clone, Debug)]
pub struct Arm {
    pub pat: Pat,
    pub guard: Option<Expr>,
    pub body: Block,
}

/// A pattern, typed. Patterns stay patterns in HIR; engines match them directly.
#[derive(Clone, Debug)]
pub struct Pat {
    pub kind: PatKind,
    pub ty: Ty,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum PatKind {
    Wild,
    /// A binding, optionally with a sub-pattern: `x` or `pat as x`.
    Bind(LocalId, Option<Box<Pat>>),
    /// An integer, char, string or bool literal (a negative integer is already folded).
    Lit(Lit),
    /// An integer or char range; a missing bound is open.
    Range {
        lo: Option<Lit>,
        hi: Option<Lit>,
        inclusive: bool,
    },
    /// A module-level `const`, compared by equality when the pattern is tried.
    Const(GlobalId),
    /// An enum variant with one sub-pattern per payload field.
    Variant {
        ty: TypeId,
        variant: u32,
        args: Vec<Pat>,
    },
    /// A struct with one sub-pattern per field in declaration order (`_` for omitted ones).
    ///
    /// `weak` lists the indices of the `weak` fields of a class. Such a field holds a weak
    /// reference, and a pattern sees it the way a read does (`n.parent`): as an `Option` of its
    /// class, upgraded when the pattern runs. So the sub-pattern at one of these indices has the
    /// `Option` type, and the VM turns the stored weak value into that `Option` before matching.
    /// Empty for nearly every pattern.
    Struct {
        ty: TypeId,
        fields: Vec<Pat>,
        weak: Vec<usize>,
    },
    Tuple(Vec<Pat>),
    /// Alternatives that bind the same locals.
    Or(Vec<Pat>),
}

/// A resolved call. Named and default arguments are already positional.
#[derive(Clone, Debug)]
pub struct Call {
    pub callee: Callee,
    pub type_args: Vec<Ty>,
    pub args: Vec<Arg>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Lit {
    Unit,
    Bool(bool),
    Int(i64),
    /// An integer above `i64::MAX`: only a `u64` literal can be one (the checker turns every
    /// literal of type `u64` into this form).
    U64(u64),
    Float(f64),
    /// A literal of type `f32`, already rounded.
    F32(f32),
    Char(char),
    Str(Rc<str>),
}

/// Who is called.
#[derive(Clone, Debug, PartialEq)]
pub enum Callee {
    Fn(FnId),
    /// A method of an interface called on a value of a type parameter or a derived
    /// implementation: the engine finds the implementation from the runtime type of the
    /// receiver (`args[0]`), through `impls[(runtime type, iface)]`.
    Bound {
        iface: TypeId,
        method: u32,
    },
    /// A method called on an interface value: dispatched through the implementation stored
    /// in the value (DESIGN §9.2).
    Dyn {
        iface: TypeId,
        method: u32,
    },
    Intrinsic(Intrinsic),
    /// A function provided by the host program (EMBEDDING §1).
    Host(HostFnId),
    /// A call of a function value (`f(x)`, `self.on_hit(dmg)` on a field): `args[0]` is the
    /// function or closure, the rest are its arguments.
    Value,
}

impl Callee {
    /// The built-in operation of an intrinsic callee.
    pub fn builtin(op: Builtin) -> Callee {
        Callee::Intrinsic(Intrinsic::Builtin(op))
    }
}

/// A method of `ptr[T]`. Every one but `Addr` needs an `unsafe` block, which the checker has
/// already enforced.
#[derive(Clone, Debug, PartialEq)]
pub enum PtrOp {
    /// `p.read() -> T`
    Read(CTy),
    /// `p.write(v)`
    Write(CTy),
    /// `p.offset(n) -> ptr[T]`: `n` elements of `size` bytes further.
    Offset { size: usize },
    /// `p.cast[U]() -> ptr[U]`: the same address.
    Cast,
    /// `p.addr() -> u64`
    Addr,
    /// `p.read_str() -> str`: the NUL-terminated string at the address.
    ReadStr,
}

/// Operations built into the compiler.
#[derive(Clone, Debug, PartialEq)]
pub enum Intrinsic {
    /// `print(x)`: writes the `Show` form of the argument and a newline.
    Print,
    /// The `Show` form of the argument, as a `str`.
    Show,
    /// The argument formatted with a spec, as a `str`.
    Format(Box<FormatSpec>),
    /// A method or constructor of a built-in type; the receiver is the first argument.
    Builtin(Builtin),
    /// `panic(msg)`: stops the program with a message (it has type `!`).
    Panic,
    /// `assert(cond, msg)`: panics with `msg` when `cond` is false (arguments: the condition,
    /// the message as a `str`). Type `()`.
    Assert,
    /// `assert_eq(a, b)`: panics when `a == b` is false, showing both values (ARCHITECTURE §15).
    AssertEq,
    /// `compare(a, b) -> int`: `-1`, `0` or `1` by the `Ord` of the two values (same type); a
    /// `nan` anywhere in the comparison panics, as in `sort`.
    Compare,
    /// `e.is[T]()`: whether the value an `Error` keeps has this runtime type (DESIGN §10.2).
    ErrorIs(TypeKey),
    /// `e.as[T]() -> T?`: the value an `Error` keeps, if it has this runtime type.
    ErrorAs(TypeKey),
    /// `v.is[T]()` on an interface value: whether the value it keeps has this runtime type.
    DynIs(TypeKey),
    /// `v.as[T]() -> T?` on an interface value: the value it keeps, if it has this runtime type.
    DynAs(TypeKey),
    /// A method of `ptr[T]` (DESIGN §15.3); the receiver is the first argument.
    Ptr(PtrOp),
    /// `object.alive()` on a class of the host: whether the host still has the object. The
    /// receiver is the only argument.
    HostAlive,
    /// A conversion call `u8(x)`, `float(x)`, `f32(x)`: from the argument's type to the named
    /// one (DESIGN §5.1). Integer conversions that lose the value panic.
    Convert { from: Num, to: Num },
    /// A method of a number type (`x.wrapping_add(y)`, `x.sqrt()`); the receiver is the first
    /// argument and `Num` is its type.
    NumMethod(NumMethod, Num),
    /// A math function over `float` (`math.sin(x)`, `x.sin()`, `math.pow(x, y)`): the arguments
    /// are the operands, the receiver first. Pure and total: no panic, no allocation.
    Math(MathFn),
    /// `wait(seconds: float)`: pauses the running coroutine for scheduler time.
    Wait,
    /// `wait_until(cond: fn() -> bool)`: pauses until `cond()` is true, checked at every tick.
    WaitUntil,
    /// `wait_real(seconds: float)`: pauses for wall-clock time.
    WaitReal,
    /// `task.tick(dt: float)`: resumes the coroutines that are due.
    TaskTick,
    /// `wait_for(signal: Signal)`: pauses until the signal is next emitted.
    WaitFor,
    /// `task.run(f: fn() -> T) -> Task[T]`: starts a thread task (DESIGN §14.1).
    TaskRun,
    /// `Channel[T]()` and `Channel[T](capacity: n)`: the argument, when there is one, is the
    /// capacity.
    NewChannel,
    /// `Shared(x)`
    NewShared,
    /// `Mutex(x)`
    NewMutex,
    /// `CoGroup()`
    NewCoGroup,
    /// `Signal()`
    NewSignal,
}

/// The math functions of real-time design §4, over `float`. Each is the function of the pinned
/// `libm` crate of the same name, never the platform's, so every engine and OS gives the same
/// bits. Binary ones take `(x, y)` in the order of the source call (`atan2` is `atan2(y, x)`;
/// the method form is `y.atan2(x)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MathFn {
    Sin,
    Cos,
    Tan,
    Asin,
    Acos,
    Atan,
    Atan2,
    Sinh,
    Cosh,
    Tanh,
    Exp,
    Exp2,
    Ln,
    Log2,
    Log10,
    Pow,
    Hypot,
    Cbrt,
    Trunc,
}

impl MathFn {
    /// Every function, in the order of the enum.
    pub const ALL: [MathFn; 19] = [
        MathFn::Sin,
        MathFn::Cos,
        MathFn::Tan,
        MathFn::Asin,
        MathFn::Acos,
        MathFn::Atan,
        MathFn::Atan2,
        MathFn::Sinh,
        MathFn::Cosh,
        MathFn::Tanh,
        MathFn::Exp,
        MathFn::Exp2,
        MathFn::Ln,
        MathFn::Log2,
        MathFn::Log10,
        MathFn::Pow,
        MathFn::Hypot,
        MathFn::Cbrt,
        MathFn::Trunc,
    ];

    /// The name in `@op(name)` and of the method form (`x.ln()`).
    pub fn name(self) -> &'static str {
        match self {
            MathFn::Sin => "sin",
            MathFn::Cos => "cos",
            MathFn::Tan => "tan",
            MathFn::Asin => "asin",
            MathFn::Acos => "acos",
            MathFn::Atan => "atan",
            MathFn::Atan2 => "atan2",
            MathFn::Sinh => "sinh",
            MathFn::Cosh => "cosh",
            MathFn::Tanh => "tanh",
            MathFn::Exp => "exp",
            MathFn::Exp2 => "exp2",
            MathFn::Ln => "ln",
            MathFn::Log2 => "log2",
            MathFn::Log10 => "log10",
            MathFn::Pow => "pow",
            MathFn::Hypot => "hypot",
            MathFn::Cbrt => "cbrt",
            MathFn::Trunc => "trunc",
        }
    }

    /// The function called `name` in `@op(name)` (and as a method), if there is one.
    pub fn from_name(name: &str) -> Option<MathFn> {
        MathFn::ALL.into_iter().find(|f| f.name() == name)
    }

    /// How many arguments (the receiver counts) the function takes: 1 or 2.
    pub fn arity(self) -> usize {
        match self {
            MathFn::Atan2 | MathFn::Pow | MathFn::Hypot => 2,
            _ => 1,
        }
    }
}

/// What an `@io(accessor)` method of an `@io` host class reads from the `IoBlock` that compiled
/// real-time code is handed (real-time design 3.6): the fixed vocabulary of the block's fields.
/// The checker validates the method's signature against the accessor, and the compiler lowers a
/// call to a load. The interpreter knows nothing of it: an io class is an ordinary host class.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IoAccessor {
    Frames,
    InChannels,
    OutChannels,
    SideChannels,
    EventCount,
    Input,
    Sidechain,
    Output,
    IsConstant,
    EventKind,
    EventTime,
    EventId,
    EventChan,
    EventValue,
    TransportValid,
    SigNum,
    SigDen,
    Tempo,
    BeatPosition,
    BarStart,
}

/// The type an io accessor takes (after `self`) or gives, in the words of the interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoTy {
    Int,
    Float,
    Bool,
    /// `Slice[f32]`
    Slice,
    /// `SliceMut[f32]`
    SliceMut,
}

impl IoTy {
    /// The type as written in an interface.
    pub fn text(self) -> &'static str {
        match self {
            IoTy::Int => "int",
            IoTy::Float => "float",
            IoTy::Bool => "bool",
            IoTy::Slice => "Slice[f32]",
            IoTy::SliceMut => "SliceMut[f32]",
        }
    }
}

impl IoAccessor {
    /// Every accessor, in the order of the enum.
    pub const ALL: [IoAccessor; 20] = [
        IoAccessor::Frames,
        IoAccessor::InChannels,
        IoAccessor::OutChannels,
        IoAccessor::SideChannels,
        IoAccessor::EventCount,
        IoAccessor::Input,
        IoAccessor::Sidechain,
        IoAccessor::Output,
        IoAccessor::IsConstant,
        IoAccessor::EventKind,
        IoAccessor::EventTime,
        IoAccessor::EventId,
        IoAccessor::EventChan,
        IoAccessor::EventValue,
        IoAccessor::TransportValid,
        IoAccessor::SigNum,
        IoAccessor::SigDen,
        IoAccessor::Tempo,
        IoAccessor::BeatPosition,
        IoAccessor::BarStart,
    ];

    /// The name in `@io(name)`.
    pub fn name(self) -> &'static str {
        match self {
            IoAccessor::Frames => "frames",
            IoAccessor::InChannels => "in_channels",
            IoAccessor::OutChannels => "out_channels",
            IoAccessor::SideChannels => "side_channels",
            IoAccessor::EventCount => "event_count",
            IoAccessor::Input => "input",
            IoAccessor::Sidechain => "sidechain",
            IoAccessor::Output => "output",
            IoAccessor::IsConstant => "is_constant",
            IoAccessor::EventKind => "event_kind",
            IoAccessor::EventTime => "event_time",
            IoAccessor::EventId => "event_id",
            IoAccessor::EventChan => "event_chan",
            IoAccessor::EventValue => "event_value",
            IoAccessor::TransportValid => "transport_valid",
            IoAccessor::SigNum => "sig_num",
            IoAccessor::SigDen => "sig_den",
            IoAccessor::Tempo => "tempo",
            IoAccessor::BeatPosition => "beat_position",
            IoAccessor::BarStart => "bar_start",
        }
    }

    /// The accessor called `name`, if there is one.
    pub fn from_name(name: &str) -> Option<IoAccessor> {
        IoAccessor::ALL.into_iter().find(|a| a.name() == name)
    }

    /// The type of the one parameter after `self` (a channel or an event index: always `int`),
    /// or `None` for an accessor without one.
    pub fn index(self) -> Option<IoTy> {
        match self {
            IoAccessor::Input
            | IoAccessor::Sidechain
            | IoAccessor::Output
            | IoAccessor::IsConstant
            | IoAccessor::EventKind
            | IoAccessor::EventTime
            | IoAccessor::EventId
            | IoAccessor::EventChan
            | IoAccessor::EventValue => Some(IoTy::Int),
            _ => None,
        }
    }

    /// The result type.
    pub fn result(self) -> IoTy {
        match self {
            IoAccessor::Input | IoAccessor::Sidechain => IoTy::Slice,
            IoAccessor::Output => IoTy::SliceMut,
            IoAccessor::IsConstant => IoTy::Bool,
            IoAccessor::EventValue
            | IoAccessor::Tempo
            | IoAccessor::BeatPosition
            | IoAccessor::BarStart => IoTy::Float,
            _ => IoTy::Int,
        }
    }

    /// The signature as written, for messages: `fn(self, c: int) -> Slice[f32]`.
    pub fn signature_text(self) -> String {
        let idx = match self.index() {
            Some(t) => format!(", index: {}", t.text()),
            None => String::new(),
        };
        format!("fn(self{idx}) -> {}", self.result().text())
    }
}

/// The methods of the numeric types (DESIGN §5.1, Q6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NumMethod {
    WrappingAdd,
    WrappingSub,
    WrappingMul,
    CheckedAdd,
    CheckedSub,
    CheckedMul,
    CheckedDiv,
    SaturatingAdd,
    SaturatingSub,
    SaturatingMul,
    /// Integers and floats.
    Abs,
    Min,
    Max,
    /// Integers: `x.pow(n)` traps on overflow.
    Pow,
    Sqrt,
    Floor,
    Ceil,
    Round,
    IsNan,
    /// Integers and floats: `x.clamp(lo, hi)`.
    Clamp,
}

/// Methods and constructors of `str`, `List`, `Map` and `Set` (DESIGN §5.2, §5.3), plus the
/// deep `clone` every type has. The checker types each call through the receiver's type
/// arguments; the engine only sees these tags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Builtin {
    /// `x.clone()` on any type: a deep copy (DESIGN §5.3).
    Clone,
    StrLen,
    StrIsEmpty,
    ListLen,
    ListIsEmpty,
    ListPush,
    ListPop,
    ListInsert,
    ListRemove,
    ListClear,
    ListContains,
    ListIndexOf,
    ListFirst,
    ListLast,
    ListReverse,
    ListExtend,
    ListGet,
    MapLen,
    MapIsEmpty,
    MapGet,
    /// `m.get_or(key, default)`
    MapGetOr,
    /// `m.entries() -> List[(K, V)]`
    MapEntries,
    MapContainsKey,
    MapInsert,
    MapRemove,
    MapKeys,
    MapValues,
    MapClear,
    /// `m.extend(other)`: adds every entry of `other` into `m` in place.
    MapExtend,
    /// `m.update(key, default, f)`: replaces `m[key]` with `f(m.get_or(key, default))`.
    MapUpdate,
    SetLen,
    SetIsEmpty,
    SetAdd,
    SetRemove,
    SetContains,
    SetClear,
    SetUnion,
    SetIntersection,
    SetDifference,
    SetSymmetricDifference,
    SetIsSubset,
    SetIsSuperset,
    SetIsDisjoint,
    /// `Set[T]()`
    SetNew,
    /// `List[T](capacity: n)`: an empty list with room for `n` elements. The one argument is `n`.
    ListWithCapacity,
    /// `StrBuilder()`
    StrBuilderNew,
    StrBuilderPush,
    StrBuilderPushChar,
    StrBuilderLen,
    StrBuilderIsEmpty,
    StrBuilderClear,
    StrBuilderToStr,
    /// `Set(list)`
    SetFromList,
    // ---- closure-taking and ordering list methods (DESIGN §6.3, §9.2) ----
    ListMap,
    ListFilter,
    ListRetain,
    ListAny,
    ListAll,
    ListFind,
    ListFindIndex,
    ListFold,
    ListForEach,
    ListSort,
    ListSortBy,
    ListSortByKey,
    ListMin,
    ListMax,
    ListSum,
    ListJoin,
    /// `xs.zip(ys)`: pairs up to the shorter list.
    ListZip,
    ListFlatMap,
    ListFilterMap,
    ListTryMap,
    /// `xs.sorted()`: a sorted copy.
    ListSorted,
    ListSortedBy,
    ListSortedByKey,
    /// `xs.dedup()`: removes consecutive equal elements in place.
    ListDedup,
    ListChunks,
    ListWindows,
    /// `xs[lo..hi]`: `args` are the list, `lo` and `hi` as `int?` (`none` for an open end) and
    /// whether `hi` is inclusive.
    ListSlice,
    // ---- used only by the prelude's Colibri bodies of the closure built-ins ----
    /// `xs.__guard()`: the panic of a change to a list that a loop or call holds, if it is held.
    ListGuardCheck,
    /// `xs.__keep(mask)`: keeps the elements whose flag in `mask` is true, in place.
    ListKeepMask,
    /// `xs.__reorder(order)`: puts the elements in the order of these positions, in place.
    ListSetOrder,
    /// `xs.__pick(order)`: a new list of the elements at these positions.
    ListPickOrder,
    // ---- strings ----
    StrChars,
    StrBytes,
    StrContains,
    StrStartsWith,
    StrEndsWith,
    StrSplit,
    StrTrim,
    StrToUpper,
    StrToLower,
    StrReplace,
    StrFind,
    /// `s.rfind(sub)`: the byte offset of the last match, as `int?`.
    StrRFind,
    /// `s.find_from(sub, start)`: the byte offset in the whole string of the first match at or
    /// after `start`, as `int?`; `none` when `start` is out of range or not on a boundary.
    StrFindFrom,
    /// `s.is_char_boundary(i)`: whether byte `i` starts a character, or is `0` or the length.
    StrIsCharBoundary,
    /// `s.get(range)`: the slice of a range value, or `none` where `s[range]` would panic.
    StrGet,
    /// `s.is_ascii()`: whether every byte is ASCII.
    StrIsAscii,
    /// `s.char_count()`: the number of characters, as `int`.
    StrCharCount,
    /// `s.split_once(sep)`: `(before, after)` at the first `sep`, as `(str, str)?`.
    StrSplitOnce,
    /// `s.rsplit_once(sep)`: the same at the last `sep`.
    StrRSplitOnce,
    /// `s.display_width()`: the columns the text takes in a terminal, as `int`.
    StrDisplayWidth,
    /// `s.graphemes()`: the extended grapheme clusters, as `List[str]`.
    StrGraphemes,
    /// `s.strip_ansi()`: the text without its terminal escape sequences.
    StrStripAnsi,
    /// `s.truncate_width(width, ellipsis)`: at most `width` columns, ending in `ellipsis` when
    /// something was cut.
    StrTruncateWidth,
    /// `s.pad_left(width)`, or with a fill `char`: pad on the left up to `width` characters.
    StrPadLeft,
    /// `s.pad_right(width)`, or with a fill `char`.
    StrPadRight,
    /// `s[lo..hi]`, with the arguments of [`Builtin::ListSlice`].
    StrSlice,
    /// `s.to_bytes()`: the UTF-8 bytes of a string.
    StrToBytes,
    /// `s.trim_start()`: without the white space at the start.
    StrTrimStart,
    /// `s.trim_end()`: without the white space at the end.
    StrTrimEnd,
    /// `s.trim_matches(chars)`: without any leading or trailing character in `chars`.
    StrTrimMatches,
    /// `s.trim_start_matches(chars)`: without any leading character in `chars`.
    StrTrimStartMatches,
    /// `s.trim_end_matches(chars)`: without any trailing character in `chars`.
    StrTrimEndMatches,
    /// `s.strip_prefix(p)`: the rest after `p`, as `str?`.
    StrStripPrefix,
    /// `s.strip_suffix(p)`: the start before `p`, as `str?`.
    StrStripSuffix,
    /// `s.repeat(n)`: the text written `n` times.
    StrRepeat,
    /// `s.lines()`: the lines of a text, as `List[str]`.
    StrLines,
    // ---- char ----
    /// `c.is_digit()`: an ASCII decimal digit.
    CharIsDigit,
    CharIsNumeric,
    CharIsAlphabetic,
    CharIsAlphanumeric,
    CharIsWhitespace,
    CharIsUppercase,
    CharIsLowercase,
    CharIsAscii,
    /// `c.to_upper()`: the upper case of a character, as a `str` (it may be several characters).
    CharToUpper,
    CharToLower,
    // ---- Bytes and BytesBuilder (DESIGN §5.1, §12) ----
    /// `Bytes(list)`: the bytes of a `List[u8]`.
    BytesFromList,
    /// `Bytes()`: no bytes.
    BytesEmpty,
    BytesLen,
    BytesIsEmpty,
    /// `b[i]`: the byte at `i`, or a panic.
    BytesAt,
    /// `b.get(i) -> u8?`
    BytesGet,
    /// `b[lo..hi]`, with the arguments of [`Builtin::ListSlice`].
    BytesSlice,
    /// `b.slice(start, end)`: the same with two plain positions.
    BytesSliceOf,
    BytesToList,
    BytesToStr,
    BytesToStrLossy,
    BytesStartsWith,
    BytesEndsWith,
    BytesFind,
    /// `b.rfind(sub)`: the byte offset of the last match, as `int?`.
    BytesRFind,
    /// `b.find_from(sub, start)`: the byte offset in `b` of the first match at or after `start`,
    /// as `int?`; `none` when `start` is out of range.
    BytesFindFrom,
    BytesContains,
    /// `BytesBuilder()`
    BytesBuilderNew,
    BytesBuilderPush,
    BytesBuilderPushBytes,
    BytesBuilderPushStr,
    BytesBuilderLen,
    BytesBuilderIsEmpty,
    BytesBuilderClear,
    BytesBuilderToBytes,
    // Little-endian numbers: `BytesBuilder.push_u32_le(v)` and `Bytes.u32_le(at)`.
    BytesBuilderPushU16Le,
    BytesBuilderPushU32Le,
    BytesBuilderPushU64Le,
    BytesBuilderPushI32Le,
    BytesBuilderPushI64Le,
    BytesBuilderPushF32Le,
    BytesBuilderPushF64Le,
    BytesU16Le,
    BytesU32Le,
    BytesU64Le,
    BytesI32Le,
    BytesI64Le,
    BytesF32Le,
    BytesF64Le,
    // ---- Buffer[T] (real-time design §3) ----
    /// What `show` prints for a `Slice` or `SliceMut` (the object is a `Buffer`'s): the second
    /// argument is an `int` literal, 0 for `Slice` and 1 for `SliceMut`.
    BufShow,
    /// `Buffer[T](n)`: a zeroed buffer of `n` elements. The second argument is the element type, an
    /// `int` literal: the number of `colibri_core::buf::ElemKind`.
    BufNew,
    /// `b.len()`.
    BufLen,
    /// `b.fill(x)`: `x` is of the element type.
    BufFill,
    /// `b.copy_from(src)`: same length, regions may overlap (`memmove`).
    BufCopyFrom,
    /// `b.scale(k)`: `b[i] *= k`, floating-point buffers.
    BufScale,
    /// `b.add_from(src, k)`: `b[i] += src[i] * k`, floating-point buffers.
    BufAddFrom,
    /// `b.scale_from(src, k)`: `b[i] = src[i] * k`, floating-point buffers.
    BufScaleFrom,
    // ---- Atomic[T] and ParamValues (real-time design 8.4) ----
    /// `Atomic[T](v)`: a new cell holding `v`. The second argument is the kind, an `int`
    /// literal: `colibri_core::sync::KIND_BOOL`, `KIND_INT` or `KIND_FLOAT`.
    AtomicNew,
    /// `a.load()`: acquire.
    AtomicLoad,
    /// `a.store(v)`: release.
    AtomicStore,
    /// `a.swap(v)`: returns the old value.
    AtomicSwap,
    /// `a.fetch_add(d)` of an `Atomic[int]`: returns the old value, wraps on overflow.
    AtomicFetchAdd,
    /// `a.compare_exchange(expected, new)` of an `Atomic[int]` or `Atomic[bool]`: whether it swapped.
    AtomicCompareExchange,
    /// `ParamValues(n)`: `n` parameters, all `0.0`.
    ParamsNew,
    /// `p.get(id)`.
    ParamsGet,
    /// `p.set(id, v)`.
    ParamsSet,
    /// `p.len()`.
    ParamsLen,
    // ---- Ring[T] (real-time design 8.4) ----
    /// `Ring[T](capacity: n)`: a new queue. The arguments are the capacity, the shape word
    /// (`colibri_core::sync::RingShape::encode`) and the field kinds, two bits each.
    RingNew,
    /// `r.try_push_from(x)`: copies a scalar or the fields of a class instance in; `false` when
    /// the ring is full.
    RingPushFrom,
    /// `r.try_pop_into(x)` of a ring of a class: writes the oldest element into `x`; `false`
    /// when the ring is empty.
    RingPopInto,
    /// `r.try_pop_or(default)` of a ring of scalars: the oldest element, or `default`.
    RingPopOr,
    // ---- BufferSlot[T] (real-time design 8.4) ----
    /// `BufferSlot[T]()`: a new buffer swap. The argument is the element kind (the number of
    /// `colibri_core::buf::ElemKind`).
    SlotNew,
    /// `s.publish(b)`: hands the whole buffer `b` over; `b` is empty afterwards.
    SlotPublish,
    /// `s.collect()`: frees the buffers the audio side gave back; how many.
    SlotCollect,
    /// `s.latch()`: the audio side takes the newest published buffer (if any); whether it did.
    SlotLatch,
    /// `s.current()`: the latched buffer as a `Slice[T]` (empty before the first latch).
    SlotCurrent,
    /// `s.swapped()`: whether the last `latch` installed a new buffer.
    SlotSwapped,
    // ---- ranges and iterators ----
    RangeContains,
    RangeLen,
    RangeIsEmpty,
    /// `r.rev()`: an iterator that counts down.
    RangeRev,
    /// `r.to_list()`: the integers of the range as a `List[int]`.
    RangeToList,
    /// `x.iter()` on a `List`, `Set`, `Map` or `Range`: an iterator object (`Iter[T]`).
    Iter,
    /// `it.enumerate()` on an iterator: `Iter[(int, T)]`. The receiver is already an `Iter`.
    IterEnumerate,
    /// `it.to_list()`: the items left, as a `List[T]`. Eager, and a prelude function.
    IterToList,
    IterCount,
    IterAny,
    IterAll,
    IterFind,
    IterFold,
    /// `it.map(f)`: a lazy iterator of `f(item)`. A prelude function.
    IterMap,
    IterFilter,
    IterTake,
    IterZip,
    IterSkip,
    IterChain,
    IterFlatMap,
    IterFlatMapList,
    IterTakeWhile,
    IterSkipWhile,
    IterForEach,
    IterLast,
    IterSum,
    IterMin,
    IterMax,
    IterJoin,
    // ---- Option (DESIGN §5.2) ----
    OptionIsSome,
    OptionIsNone,
    /// `opt.expect(msg)`: the value, or a panic with `msg`.
    OptionExpect,
    OptionMap,
    OptionAndThen,
    /// `opt.flatten()`: unwraps one level of `T??` to `T?`.
    OptionFlatten,
    // ---- Result (DESIGN §10) ----
    ResultIsOk,
    ResultIsErr,
    /// `r.expect(msg)`: the value, or a panic with `msg` and the error.
    ResultExpect,
    ResultMap,
    ResultMapErr,
    ResultAndThen,
    /// `r.flatten()`: unwraps one level of `Result[Result[T, E], E]` to `Result[T, E]`.
    ResultFlatten,
    /// `r.ok() -> T?`
    ResultOk,
    /// `r.err() -> E?`
    ResultErr,
    /// `r.context(msg)`: the receiver is already a `Result[T, Error]` (the checker converts
    /// it with [`Coercion::ResultIntoError`]).
    ResultContext,
    // ---- Error (DESIGN §10.2) ----
    /// `e.message() -> str`: the outermost message, without the chain.
    ErrorMessage,
    /// `e.context(msg) -> Error`
    ErrorContext,
    /// `e.cause() -> Error?`
    ErrorCause,
    // ---- Coroutine[T] (DESIGN §14.2) ----
    /// `c.cancel()`
    CoroutineCancel,
    /// `c.done() -> bool`
    CoroutineDone,
    /// `c.join() -> T`
    CoroutineJoin,
    /// `c.join_result() -> Result[T]`
    CoroutineJoinResult,
    // ---- CoGroup and Signal (DESIGN §14.2) ----
    /// `g.cancel()`
    CoGroupCancel,
    /// `g.count() -> int`
    CoGroupCount,
    /// `g.join_all()`
    CoGroupJoinAll,
    /// `s.emit()`
    SignalEmit,
    // ---- Task, Channel and Shared (DESIGN §14.1) ----
    /// `t.join() -> Result[T]`
    TaskJoin,
    /// `t.done() -> bool`
    TaskDone,
    /// `t.try_join() -> Result[T]?`
    TaskTryJoin,
    /// `ch.send(v)`
    ChannelSend,
    /// `ch.try_send(v) -> Result[()]`
    ChannelTrySend,
    /// `ch.recv() -> T?`
    ChannelRecv,
    /// `task.select(channels, timeout) -> (int, T?)?`: waits for the first channel of the list
    /// that has a value (or is closed and empty); the arguments are the list and the timeout in
    /// seconds, with no receiver.
    ChannelSelect,
    /// `ch.try_recv() -> T?`
    ChannelTryRecv,
    /// `ch.close()`
    ChannelClose,
    /// `ch.iter()`, and what `for x in ch` loops over: an iterator that ends when the channel is
    /// closed and empty.
    ChannelIter,
    /// `s.get() -> T`
    SharedGet,
    /// `m.get() -> T`
    MutexGet,
    /// `m.set(v)`
    MutexSet,
    /// `m.with(f) -> R`
    MutexWith,
}

#[derive(Clone, Debug)]
pub enum Arg {
    Value(Expr),
    /// A mutable receiver (`mut self`): the engine moves the value in and writes it back when
    /// the call ends, on every path.
    Place(Place),
}

/// A numeric type as an operation sees it: integer width, `f32` or `float`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Num {
    Int(IntTy),
    F32,
    Float,
}

impl Num {
    /// `int`.
    pub const INT: Num = Num::Int(IntTy::I64);

    /// The numeric type `ty` is, if it is one.
    pub fn of(ty: &Ty) -> Option<Num> {
        match ty {
            Ty::Int(i) => Some(Num::Int(*i)),
            Ty::F32 => Some(Num::F32),
            Ty::Float => Some(Num::Float),
            _ => None,
        }
    }

    /// The source name of the type.
    pub fn name(self) -> &'static str {
        match self {
            Num::Int(i) => i.name(),
            Num::F32 => "f32",
            Num::Float => "float",
        }
    }
}

/// What a comparison compares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operand {
    Int(IntTy),
    Float,
    F32,
    Bool,
    Char,
    Str,
    Unit,
    /// Structs, enums, tuples, `Option` and the collections: the derived structural `Eq`, and
    /// `Ord` for tuples and payload-free enums (DESIGN §7.4, §5.3). A class inside is compared
    /// by identity.
    Structural,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArithOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

/// A bitwise operator (DESIGN §5.1). `Shl` and `Shr` take any integer type as the count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitOp {
    And,
    Or,
    Xor,
    Shl,
    Shr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// A binary operator resolved to its operand type. Integer operations carry their width, so
/// overflow traps are static (DESIGN §5.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Arith(ArithOp, Num),
    /// `& | ^ << >>` on integers of this type (the left operand's).
    Bit(BitOp, IntTy),
    /// `str + str`
    Concat,
    Cmp(CmpOp, Operand),
    /// `a + b` (and `-`, `*`, `/`) on a type that implements the operator interface.
    User(UserOp),
    /// `a is b`: whether two references are the same object (DESIGN §5.3).
    Is,
}

/// An operator that runs a user-written implementation of `Add`, `Sub`, `Mul`, `Div` or `Neg`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserOp {
    /// The checker knew both operand types and chose the impl: this is its method, called
    /// directly with the operands.
    Fn(FnId),
    /// The left operand is a type parameter bounded by the interface (`T: Add`): the impl is
    /// found when the operator runs, from the runtime types of the operands. `rhs` is the head
    /// of the bound's right-hand type when it is known statically (`T: Mul[float]`), and `None`
    /// when it is a type parameter (`T: Add`), which the runtime type of the right operand tells.
    Bound { iface: TypeId, rhs: Option<TypeKey> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnOp {
    Neg(Num),
    /// `-a` on a type that implements `Neg`.
    User(UserOp),
    Not,
    /// `~x` on an integer of this type.
    BitNot(IntTy),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
    Center,
}

/// The conversion letter of a format spec.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatType {
    LowerHex,
    UpperHex,
    Binary,
    Octal,
}

/// A validated format spec (DESIGN §12): `[[fill]align][0][width][.precision][type]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormatSpec {
    pub fill: char,
    pub align: Option<Align>,
    /// The `0` flag: pad numbers with zeros after the sign.
    pub zero: bool,
    pub width: usize,
    pub precision: Option<usize>,
    pub ty: Option<FormatType>,
}
