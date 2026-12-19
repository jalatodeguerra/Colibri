//! The compiler from HIR to register bytecode (vm-plan §2).
//!
//! One [`FnCompiler`] per body. Locals are registers `0..locals.len()` (parameters first, as in
//! the HIR); temporaries are allocated above them, stack-like, and dropped as the plan's Unit
//! invariant requires: a register that does not own a value holds `()`.
//!
//! Which temporaries are dropped when:
//!
//! * scalars need no drop and their registers are reused as soon as the operation that read
//!   them is emitted;
//! * strings (and `Bytes`) are *inert*: nothing can observe when they die, so they are dropped
//!   eagerly too, right after the operation that used them;
//! * every other value is kept alive until the end of the statement and dropped newest first
//!   (ARCHITECTURE §2 rule 2).
//!
//! What has to die when control leaves is one compile-time stack of [`Item`]s: registers to
//! drop, registered `defer`s, a hook-folding mark at every statement and scope, and `mut self`
//! receivers to write back. A normal exit (a block's end, `break`, `continue`, `return`) emits
//! the items above its depth, newest first. A panic does the same from a landing pad: every
//! instruction is tagged with the stack node it runs under, and the unwind table maps a range
//! of instructions to the pad of its node (`unwind.rs` of the runtime side, vm-plan §2.4).

mod call;
mod cond;
mod expr;
mod host;
mod isolate;
mod pattern;
mod place;
mod stmt;

use std::collections::HashMap;
use std::rc::Rc;

use colibri_check::hir::{Body, Builtin, FnId, Program, Stmt, Storage};
use colibri_check::types::Ty;
use colibri_core::value::Value;
use colibri_syntax::Span;

use crate::bytecode::{Chunk, JumpSlot, Op, RcKind, Reg, Site, UnwindEntry};

/// What the compiler needs to know about the loaded program.
#[derive(Debug, Default, Clone)]
pub struct CompileEnv {
    /// By global id: the global is a script value, which may be used before its line has run,
    /// so reads and writes check that it is initialised.
    pub checked_globals: Vec<bool>,
    /// By function id: the function is the `Drop` hook of a class. A hook runs while the panics
    /// of earlier hooks may be pending, and the tree-walker folds them at its next statement
    /// end, so every statement of a hook checks.
    pub hook_fns: Vec<bool>,
    /// By function id: the name a function value of it shows.
    pub fn_names: Vec<Rc<str>>,
    /// By type id: the name of the type, for messages.
    pub type_names: Vec<String>,
    /// The built-ins that take a closure and the function written in Colibri that stands for
    /// each: a call of the built-in is compiled as a call of that function.
    pub builtin_fns: Vec<(Builtin, FnId)>,
    /// By type id: a struct or enum with no `Drop` hook whose fields are all release-inert
    /// (type parameters count as inert; a use checks its arguments). See [`CompileEnv::inert`].
    pub type_inert: Vec<bool>,
    /// By type id: a type whose release can run nothing a statement-end hook check could see:
    /// no `Drop` hook, not a prelude handle or host class, and every strong field of the same
    /// kind (type parameters count as free; a use checks its arguments). See
    /// [`CompileEnv::observer_free`].
    pub type_free: Vec<bool>,
    /// By type id: a class (its values are `Value::Obj`, and `Value::SomeObj` for an optional
    /// one). For the native tier's hints only ([`Inline`]).
    pub type_class: Vec<bool>,
    /// Compile for `--profile-rc`: an [`Op::Count`] goes with each instruction that copies,
    /// clones or releases a reference-counted value, so a run can say which lines do it. Off,
    /// the code is the same as if the mode did not exist.
    pub count_rc: bool,
    /// By function id: the function is `@realtime` and an audit is installed, so its slot holds
    /// a stub beside the body (`rtguard`). Empty (no function is guarded) unless one is.
    pub rt_guarded: Vec<bool>,
    /// Compile for a debugger (`Machine::set_debug`): every statement gets a `Step` of its own
    /// (the totals are the same), the chunk keeps a statement table and its scopes, jumps are
    /// not fused, nothing runs as a leaf, and the chunk is entered in the debugger's list so a
    /// breakpoint can be put into it (`crate::debug`).
    pub(crate) debug: Option<Rc<crate::debug::DebugShared>>,
    /// By function id: the body, `None` for a host function. For [`CompileEnv::isolated_from`],
    /// which looks into the callee of a `mut self` call on a global.
    bodies: Vec<Option<Rc<Body>>>,
    /// What `isolated_from` has worked out so far: each body walked once, each answer kept.
    isolation: std::cell::RefCell<isolate::Memo>,
}

impl CompileEnv {
    /// Whether releasing a value of the type can never be observed (DESIGN §11.2: no `Drop`, no
    /// weak reference anywhere in it): scalars, strings, and structs, tuples, enums and
    /// collections of such types. A class, a closure, an interface value or a type parameter is
    /// not inert. Such a value may be released earlier or later than the lexical rule says.
    pub(crate) fn inert(&self, ty: &Ty) -> bool {
        self.inert_in(ty, false)
    }

    /// `inert`, where `params` says whether a type parameter counts as inert.
    fn inert_in(&self, ty: &Ty, params: bool) -> bool {
        match ty {
            Ty::Int(_)
            | Ty::Float
            | Ty::F32
            | Ty::Bool
            | Ty::Char
            | Ty::Str
            | Ty::Bytes
            | Ty::Unit
            | Ty::Never
            | Ty::Ptr(_) => true,
            Ty::Tuple(ts) => ts.iter().all(|t| self.inert_in(t, params)),
            Ty::List(t) | Ty::Set(t) | Ty::Option(t) | Ty::Range(t) => self.inert_in(t, params),
            Ty::Map(k, v) => self.inert_in(k, params) && self.inert_in(v, params),
            Ty::Adt(t, args) => {
                self.type_inert.get(t.0 as usize).copied().unwrap_or(false)
                    && args.iter().all(|a| self.inert_in(a, params))
            }
            Ty::Param(..) => params,
            Ty::Fn(..) | Ty::Dyn(..) | Ty::Infer(_) | Ty::Error => false,
        }
    }

    /// Whether releasing a value of the type can never push to the hook-panic list (a `Drop`
    /// hook's panic, a coroutine refusal, a host free), which is all a statement-end
    /// `CheckHooks` looks for. Weaker than [`CompileEnv::inert`]: classes are allowed, and weak
    /// fields do not count (dropping a weak reference runs nothing). Releasing can run code
    /// through more than `Drop`: a `CoGroup` cancels its coroutines (their `defer`s run), and
    /// `Task`, `Channel`, `Shared`, `Mutex` and host objects have side effects. So the type must
    /// contain no hook, no prelude handle class, no host class, no closure, interface value or
    /// type parameter, anywhere, transitively.
    pub(crate) fn observer_free(&self, ty: &Ty) -> bool {
        self.free_in(ty, false)
    }

    /// What native code may expect of a value of type `ty` in a register (see [`Inline`]).
    fn inline_of(&self, ty: &Ty) -> Inline {
        let class = |t: &Ty| match t {
            Ty::Adt(id, _) => self.type_class.get(id.0 as usize).copied().unwrap_or(false),
            _ => false,
        };
        match ty {
            _ if kind_of(ty) == Kind::Scalar => Inline::Plain,
            Ty::List(_) => Inline::Counted {
                free: self.observer_free(ty),
            },
            Ty::Option(t) if class(t) => Inline::Counted {
                free: self.observer_free(ty),
            },
            _ if class(ty) => Inline::Counted {
                free: self.observer_free(ty),
            },
            _ => Inline::Other,
        }
    }

    fn free_in(&self, ty: &Ty, params: bool) -> bool {
        match ty {
            Ty::Int(_)
            | Ty::Float
            | Ty::F32
            | Ty::Bool
            | Ty::Char
            | Ty::Str
            | Ty::Bytes
            | Ty::Unit
            | Ty::Never
            | Ty::Ptr(_) => true,
            Ty::Tuple(ts) => ts.iter().all(|t| self.free_in(t, params)),
            Ty::List(t) | Ty::Set(t) | Ty::Option(t) | Ty::Range(t) => self.free_in(t, params),
            Ty::Map(k, v) => self.free_in(k, params) && self.free_in(v, params),
            Ty::Adt(t, args) => {
                self.type_free.get(t.0 as usize).copied().unwrap_or(false)
                    && args.iter().all(|a| self.free_in(a, params))
            }
            Ty::Param(..) => params,
            Ty::Fn(..) | Ty::Dyn(..) | Ty::Infer(_) | Ty::Error => false,
        }
    }

    /// The function that does what the built-in `b` does, if it is written in Colibri.
    pub(crate) fn builtin_fn(&self, b: Builtin) -> Option<FnId> {
        self.builtin_fns
            .iter()
            .find(|(x, _)| *x == b)
            .map(|(_, f)| *f)
    }
}

impl CompileEnv {
    /// What the compiler needs from a checked program.
    pub fn for_program(program: &Program) -> CompileEnv {
        let mut checked_globals = vec![false; program.globals.len()];
        for g in &program.init_order[program.script_from.min(program.init_order.len())..] {
            checked_globals[g.0 as usize] = true;
        }
        let mut hook_fns = vec![false; program.fns.len()];
        for imp in &program.impls {
            if imp.iface == colibri_check::types::DROP
                && !imp.derived
                && matches!(imp.key, colibri_check::hir::TypeKey::Adt(_))
                && let Some(Some(f)) = imp.methods.first()
                && let Some(slot) = hook_fns.get_mut(f.0 as usize)
            {
                *slot = true;
            }
        }
        let type_inert = inert_types(program);
        let type_free = free_types(program);
        let type_class = program
            .types
            .iter()
            .map(|t| matches!(t.kind, colibri_check::hir::TypeDefKind::Class { .. }))
            .collect();
        CompileEnv {
            count_rc: false,
            rt_guarded: Vec::new(),
            debug: None,
            type_inert,
            type_free,
            type_class,
            checked_globals,
            hook_fns,
            bodies: program
                .fns
                .iter()
                .map(|f| f.host.is_none().then(|| Rc::clone(&f.body)))
                .collect(),
            isolation: Default::default(),
            type_names: program.types.iter().map(|t| t.name.clone()).collect(),
            builtin_fns: program.builtin_fns.clone(),
            fn_names: program
                .fns
                .iter()
                .map(|f| Rc::from(f.body.name.as_str()))
                .collect(),
        }
    }
}

/// Which types of the program are release-inert: the greatest fixed point of "a struct or enum
/// without a `Drop` hook whose field types are inert" (a recursive enum is inert when its other
/// parts are).
///
/// The lending `for mut` relies on this being conservative: a type that can run user code when
/// it is cloned, moved or released (a hook, a class, a closure, an interface value, or any new
/// kind with a finaliser) must stay out of the set, or a lent slot could be seen empty.
fn inert_types(program: &Program) -> Vec<bool> {
    use colibri_check::hir::TypeDefKind;
    let mut hooked = vec![false; program.types.len()];
    for imp in &program.impls {
        if imp.iface == colibri_check::types::DROP
            && let colibri_check::hir::TypeKey::Adt(t) = imp.key
            && let Some(h) = hooked.get_mut(t.0 as usize)
        {
            *h = true;
        }
    }
    let mut inert: Vec<bool> = program
        .types
        .iter()
        .zip(&hooked)
        .map(|(t, &h)| {
            !h && matches!(
                t.kind,
                TypeDefKind::Struct { .. } | TypeDefKind::Enum { .. }
            )
        })
        .collect();
    loop {
        let env = CompileEnv {
            type_inert: inert.clone(),
            ..CompileEnv::default()
        };
        let mut changed = false;
        for (i, t) in program.types.iter().enumerate() {
            if !inert[i] {
                continue;
            }
            let fields: Box<dyn Iterator<Item = &colibri_check::hir::FieldDef>> = match &t.kind {
                TypeDefKind::Struct { fields } => Box::new(fields.iter()),
                TypeDefKind::Enum { variants } => {
                    Box::new(variants.iter().flat_map(|v| v.fields.iter()))
                }
                _ => Box::new(std::iter::empty()),
            };
            for f in fields {
                // A type parameter stands for whatever the use gives, which the use checks.
                if !f.weak && env.inert_in(&f.ty, true) {
                    continue;
                }
                inert[i] = false;
                changed = true;
                break;
            }
        }
        if !changed {
            return inert;
        }
    }
}

/// Which types of the program are observer-free: the greatest fixed point of "a struct, enum or
/// user class without a `Drop` hook whose strong field types are observer-free". The prelude's
/// classes (`Error`, `Coroutine`, `CoGroup`, `Signal`, the builders, `Task`, `Channel`, `Shared`,
/// `Mutex`, the iterator adapters), host classes and interfaces never are. Weak fields are
/// skipped: dropping a weak reference runs nothing.
fn free_types(program: &Program) -> Vec<bool> {
    use colibri_check::hir::TypeDefKind;
    let mut hooked = vec![false; program.types.len()];
    for imp in &program.impls {
        if imp.iface == colibri_check::types::DROP
            && let colibri_check::hir::TypeKey::Adt(t) = imp.key
            && let Some(h) = hooked.get_mut(t.0 as usize)
        {
            *h = true;
        }
    }
    let mut free: Vec<bool> = program
        .types
        .iter()
        .enumerate()
        .zip(&hooked)
        .map(|((i, t), &h)| {
            !h && match t.kind {
                TypeDefKind::Struct { .. } | TypeDefKind::Enum { .. } => true,
                TypeDefKind::Class { .. } => i as u32 >= colibri_check::types::FIRST_USER_TYPE,
                TypeDefKind::HostClass | TypeDefKind::Interface { .. } => false,
            }
        })
        .collect();
    loop {
        let env = CompileEnv {
            type_free: free.clone(),
            ..CompileEnv::default()
        };
        let mut changed = false;
        for (i, t) in program.types.iter().enumerate() {
            if !free[i] {
                continue;
            }
            let fields: Box<dyn Iterator<Item = &colibri_check::hir::FieldDef>> = match &t.kind {
                TypeDefKind::Struct { fields } | TypeDefKind::Class { fields } => {
                    Box::new(fields.iter())
                }
                TypeDefKind::Enum { variants } => {
                    Box::new(variants.iter().flat_map(|v| v.fields.iter()))
                }
                _ => Box::new(std::iter::empty()),
            };
            for f in fields {
                // A type parameter stands for whatever the use gives, which the use checks.
                if f.weak || env.free_in(&f.ty, true) {
                    continue;
                }
                free[i] = false;
                changed = true;
                break;
            }
        }
        if !changed {
            return free;
        }
    }
}

/// Why a body did not compile. Two are the program's doing (the checker's bounds on locals,
/// list elements and interpolation parts keep most bodies away from them, but the temporaries
/// of the expressions around them, and every call, count too): they reach the user as plain
/// panics. Anything else is the compiler's own failure, an internal error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompileError {
    /// The body needs more registers than a frame can number.
    TooManyRegisters { name: String },
    /// The body has more call sites than a chunk's site table can number.
    TooManySites { name: String },
    /// The checker accepted a body that the compiler cannot compile.
    Internal { name: String, why: String },
}

impl CompileError {
    /// Whether the program's own size is at fault, not the compiler.
    pub fn is_program_limit(&self) -> bool {
        !matches!(self, CompileError::Internal { .. })
    }

    /// The text of the panic that reports this failure when a run needs the body: the
    /// program's own doing is said plainly, anything else is an internal error.
    pub fn panic_message(&self) -> String {
        match self {
            CompileError::Internal { .. } => format!("internal error: {self}"),
            _ => self.to_string(),
        }
    }
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompileError::TooManyRegisters { name } => write!(
                f,
                "`{name}` needs more than 65,535 registers; split it into smaller functions"
            ),
            CompileError::TooManySites { name } => write!(
                f,
                "`{name}` has more than 65,535 call sites; split it into smaller functions"
            ),
            CompileError::Internal { name, why } => write!(f, "cannot compile `{name}`: {why}"),
        }
    }
}

/// Why one compile of a body failed.
#[derive(Debug)]
pub(crate) enum Fail {
    /// A fused compare-and-branch jumps too far for its 16-bit offset: compile again unfused.
    TooFar,
    TooManyRegisters,
    TooManySites,
    Message(String),
}

/// Compiles one body. `fn_id` is set for a function body.
pub fn compile_body(
    body: &Rc<Body>,
    fn_id: Option<FnId>,
    env: &CompileEnv,
) -> Result<Chunk, CompileError> {
    // A debugger sees one instruction per step of the source, so nothing is fused for it.
    let failed = match FnCompiler::compile(body, fn_id, env, env.debug.is_none()) {
        Ok(chunk) => return Ok(chunk),
        Err(Fail::TooFar) => match FnCompiler::compile(body, fn_id, env, false) {
            Ok(chunk) => return Ok(chunk),
            Err(f) => f,
        },
        Err(f) => f,
    };
    let name = body.name.clone();
    Err(match failed {
        Fail::TooManyRegisters => CompileError::TooManyRegisters { name },
        Fail::TooManySites => CompileError::TooManySites { name },
        Fail::TooFar => CompileError::Internal {
            name,
            why: "a jump is too far for the bytecode".to_string(),
        },
        Fail::Message(why) => CompileError::Internal { name, why },
    })
}

/// A jump target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Label(usize);

#[derive(Default)]
struct LabelState {
    pos: Option<usize>,
    patches: Vec<usize>,
}

/// How a temporary's value dies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// No drop is ever needed.
    Scalar,
    /// A string or bytes: dropped eagerly (right after the operation that used it).
    Inert,
    /// Anything else: dropped at the end of the statement.
    Owned,
}

/// What the native tier may expect of a value of a register, by its static type: its inline
/// paths work on plain scalars and on the counted references (a class object, an optional one, a
/// list), and they let go only of a reference that is not the last (the last one is the helper's:
/// cheap when its release runs no code, `free`). A hint for `Worth`, never for soundness: every
/// inline path tests the value itself.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Inline {
    Plain,
    Counted { free: bool },
    Other,
}

/// What the native tier may expect of an instruction, by the static types of its registers
/// (`FnCompiler::inline_hint`, kept in `ChunkNative`). A hint for `Worth`, never for soundness.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum Hint {
    /// Its inline path, if it has one, mostly does the work.
    Likely,
    /// Its inline path would mostly fail: it is left to its helper.
    Unlikely,
    /// As `Unlikely`, and the value it lets go of may run code when it is the last reference (a
    /// `Drop` hook): from native code that release costs about what an exit does.
    Hook,
}

pub(crate) fn kind_of(ty: &Ty) -> Kind {
    match ty {
        Ty::Int(_)
        | Ty::Float
        | Ty::F32
        | Ty::Bool
        | Ty::Char
        | Ty::Unit
        | Ty::Never
        | Ty::Ptr(_) => Kind::Scalar,
        Ty::Str | Ty::Bytes => Kind::Inert,
        _ => Kind::Owned,
    }
}

pub(crate) fn is_scalar(ty: &Ty) -> bool {
    kind_of(ty) == Kind::Scalar
}

/// What the release counters stood at when a group began.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Mark3 {
    releases: u32,
    free: u32,
}

/// Where the last hook check was emitted, with the counters as they stood right after it: the
/// code emitted since then runs, on every path, after that check (see
/// [`FnCompiler::hooks_clear`]).
#[derive(Clone, Copy)]
struct Checked {
    releases: u32,
    calls: u32,
}

/// A live temporary register.
#[derive(Clone, Copy)]
struct Temp {
    kind: Kind,
    /// What native code may expect of the value (see [`Inline`]).
    inline: Inline,
    /// The value is owned and of an observer-free type: releasing it cannot run a hook.
    free: bool,
}

/// Something that has to happen when control leaves the code that registered it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Item {
    /// A register that owns a value to drop: a temporary or a bound local.
    Reg(Reg),
    /// A register that owns a string or bytes value: dropping it cannot run a `Drop` hook.
    Plain(Reg),
    /// A register that owns a value of an observer-free type (`CompileEnv::observer_free`):
    /// dropped like `Reg`, but it does not count as a release for the statement-end hook check.
    Free(Reg),
    /// A `defer` statement (index into the compiler's list), run at the exit.
    Defer(u32),
    /// The end of a statement or scope, where `Drop` hook panics fold into the outcome. The
    /// payload is what the release counters stood at when the group began.
    Fold(Mark3),
    /// A `mut self` receiver moved into a call window: written back into its local.
    Recv { l: Reg, r: Reg },
    /// A mutation guard held on the fiber's hold stack, released at the exit.
    Hold,
    /// A `mut self` receiver copied out of a place: written back (unguarded) through the place
    /// whose operands are in `a` and `b`, with the site naming it.
    Place { site: u16, a: Reg, b: Reg, r: Reg },
    /// The binding of a `for mut` iteration: its final value goes back into the list.
    ForBack { l: Reg, a: Reg },
    /// `ForBack` of a loop that may lend the slot of the element.
    ForBackLend { l: Reg, a: Reg },
    /// The receiver of a `mut self` interface call, unwrapped from its interface value in
    /// `shell`: boxed again before it is written back.
    Rewrap { shell: Reg, recv: Reg },
}

/// The stack of items as a path in a trie, so equal stacks share one node and the landing pad
/// of a node is built once. Node 0 is the empty stack.
struct Trie {
    nodes: Vec<(u32, Item)>,
    index: HashMap<(u32, Item), u32>,
}

impl Trie {
    fn new() -> Trie {
        Trie {
            nodes: vec![(
                0,
                Item::Fold(Mark3 {
                    releases: 0,
                    free: 0,
                }),
            )],
            index: HashMap::new(),
        }
    }

    fn child(&mut self, parent: u32, item: Item) -> u32 {
        if let Some(&n) = self.index.get(&(parent, item)) {
            return n;
        }
        let n = self.nodes.len() as u32;
        self.nodes.push((parent, item));
        self.index.insert((parent, item), n);
        n
    }

    /// The items of the stack a node stands for, bottom first.
    fn items(&self, mut node: u32) -> Vec<Item> {
        let mut out = Vec::new();
        while node != 0 {
            let (parent, item) = self.nodes[node as usize];
            out.push(item);
            node = parent;
        }
        out.reverse();
        out
    }
}

/// The compile-time stack: `nodes[i]` is the trie node of `items[..=i]`.
#[derive(Default)]
struct Stack {
    items: Vec<Item>,
    nodes: Vec<u32>,
}

impl Stack {
    fn top(&self) -> u32 {
        self.nodes.last().copied().unwrap_or(0)
    }
}

fn is_scalar_const(v: &Value) -> bool {
    crate::fiber::is_scalar_value(v)
}

/// Instructions that cannot raise a panic, so no landing pad covers them. (A `Drop` runs hooks,
/// but their panics wait for the statement end.)
fn cannot_fail(op: &Op) -> bool {
    matches!(
        op,
        Op::Drop { .. }
            | Op::Count { .. }
            | Op::DropN { .. }
            | Op::DropInert { .. }
            | Op::Move { .. }
            | Op::Copy { .. }
            | Op::LoadUnit { .. }
            | Op::LoadBool { .. }
            | Op::LoadInt { .. }
            | Op::LoadK { .. }
            | Op::Jmp { .. }
            | Op::UnwrapCell { .. }
            | Op::Unhold
            | Op::Rewrap { .. }
            | Op::ForWriteBack { .. }
            | Op::ForWriteBackLend { .. }
            | Op::SkipIfDead { .. }
            | Op::FoldHooks
            | Op::Resume
            | Op::Return { .. }
            | Op::ReturnUnit
    )
}

/// Whether an instruction leaves the `Drop` hook panic list as it found it, apart from the
/// releases that the compiler counts (`releases`, `free_releases`) where it emits them: it runs
/// no code of the program, no host code, no other coroutine, and folds or settles nothing.
/// Everything not listed (calls of every kind, built-ins, intrinsics, operators that may be
/// user code, map operations that may call a user `Eq`, printing, globals that may initialise,
/// iterator steps, coroutine and channel instructions, the debugger's, and any instruction
/// added later) counts as one that may, so forgetting an instruction here costs a check, never
/// a missing one.
fn keeps_hook_panics(op: &Op) -> bool {
    matches!(
        op,
        Op::LoadUnit { .. }
            | Op::LoadBool { .. }
            | Op::LoadInt { .. }
            | Op::LoadK { .. }
            | Op::Copy { .. }
            | Op::Move { .. }
            | Op::Drop { .. }
            | Op::DropInert { .. }
            | Op::DropN { .. }
            | Op::Count { .. }
            | Op::StoreLocal { .. }
            | Op::NewCell { .. }
            | Op::CellGet { .. }
            | Op::CellSet { .. }
            | Op::UnwrapCell { .. }
            | Op::GetGlobal { .. }
            | Op::AddI { .. }
            | Op::SubI { .. }
            | Op::MulI { .. }
            | Op::DivI { .. }
            | Op::RemI { .. }
            | Op::AddIK { .. }
            | Op::MulIK { .. }
            | Op::DivIK { .. }
            | Op::RemIK { .. }
            | Op::EqIK { .. }
            | Op::NeIK { .. }
            | Op::NegI { .. }
            | Op::LtI { .. }
            | Op::LeI { .. }
            | Op::EqI { .. }
            | Op::NeI { .. }
            | Op::AddF { .. }
            | Op::SubF { .. }
            | Op::MulF { .. }
            | Op::DivF { .. }
            | Op::NegF { .. }
            | Op::Math { .. }
            | Op::LtF { .. }
            | Op::LeF { .. }
            | Op::EqF { .. }
            | Op::NeF { .. }
            | Op::Not { .. }
            | Op::Site { .. }
            | Op::Jmp { .. }
            | Op::JmpIf { .. }
            | Op::JmpIfNot { .. }
            | Op::Loop { .. }
            | Op::Step { .. }
            | Op::JmpNotLtI { .. }
            | Op::JmpNotLeI { .. }
            | Op::JmpNotEqI { .. }
            | Op::JmpNotNeI { .. }
            | Op::JmpNotLtIK { .. }
            | Op::JmpNotLeIK { .. }
            | Op::JmpNotGtIK { .. }
            | Op::JmpNotGeIK { .. }
            | Op::JmpNotEqIK { .. }
            | Op::JmpNotNeIK { .. }
            | Op::ForRangeNext { .. }
            | Op::ForRangeNextIncl { .. }
            | Op::MakeClosure { .. }
            | Op::Return { .. }
            | Op::ReturnCopy { .. }
            | Op::ReturnUnit
            | Op::ListPush { .. }
            | Op::ListPushMove { .. }
            | Op::ListLen { .. }
            | Op::StrLen { .. }
            | Op::StrStartsWith { .. }
            | Op::StrStartsWithK { .. }
            | Op::NewStruct { .. }
            | Op::NewObject { .. }
            | Op::NewVariant { .. }
            | Op::NewSomeObj { .. }
            | Op::NewTuple { .. }
            | Op::NewList { .. }
            | Op::NewMap { .. }
            | Op::NewRange { .. }
            | Op::GetPath { .. }
            | Op::GetField { .. }
            | Op::ObjGet { .. }
            | Op::ToWeak { .. }
            | Op::FromWeak { .. }
            | Op::ListGetAt { .. }
            | Op::ListSetAt { .. }
            | Op::SetPath { .. }
            | Op::SetField { .. }
            | Op::FieldAddF { .. }
            | Op::FieldSubF { .. }
            | Op::FieldMulF { .. }
            | Op::FieldDivF { .. }
            | Op::FieldAddI { .. }
            | Op::FieldSubI { .. }
            | Op::FieldMulI { .. }
            | Op::AddFieldF { .. }
            | Op::SubFieldF { .. }
            | Op::MulFieldF { .. }
            | Op::DivFieldF { .. }
            | Op::FieldAddMulF { .. }
            | Op::FieldSubMulF { .. }
            | Op::HoldIter { .. }
            | Op::HoldListPlace { .. }
            | Op::HoldListLend { .. }
            | Op::Unhold
            | Op::ForListNext { .. }
            | Op::ForListNextVar { .. }
            | Op::ForListNextLend { .. }
            | Op::ForMapNext { .. }
            | Op::ForSetNext { .. }
            | Op::ForWriteBack { .. }
            | Op::ForWriteBackLend { .. }
            | Op::TestVariant { .. }
            | Op::TestInt { .. }
            | Op::TestLit { .. }
            | Op::TestRange { .. }
            | Op::TestConst { .. }
            | Op::Unpack { .. }
            | Op::UnpackMove { .. }
            | Op::SkipIfDead { .. }
            | Op::CheckHooks
            | Op::DropCheck { .. }
            | Op::Trap
    )
}

/// Whether `items` holds the register `r`.
fn holds(items: &[Item], r: Reg) -> bool {
    items
        .iter()
        .any(|&i| i == Item::Reg(r) || i == Item::Plain(r) || i == Item::Free(r))
}

/// A registered `defer`.
struct DeferInfo {
    stmt: Rc<Stmt>,
    /// How many temporaries were live when it was registered: its code uses the registers
    /// above them.
    temps: usize,
}

/// Where a statement's temporaries start.
#[derive(Clone, Copy)]
pub(crate) struct Mark {
    temps: usize,
    cleanups: usize,
}

/// An enclosing loop, for `break` and `continue`.
pub(crate) struct LoopCtx {
    pub id: colibri_check::hir::LoopId,
    /// The loop's own span: a `break` with this span is the loop's lowering, not source.
    pub span: Span,
    /// How many items were on the stack when the loop began.
    pub cleanups: usize,
    pub brk: Label,
    pub cont: Label,
}

/// The state of an instruction that no pad covers.
const NO_STATE: u32 = u32::MAX;

/// Key for deduplicating scalar and string constants in the constant pool.
#[derive(Clone, PartialEq, Eq, Hash)]
enum ConstKey {
    Int(i64),
    Float(u64),
    Bool(bool),
    Str(Rc<str>),
    Unit,
    Char(char),
}

pub(crate) struct FnCompiler<'a> {
    pub env: &'a CompileEnv,
    pub body: &'a Body,
    pub fuse: bool,
    code: Vec<Op>,
    spans: Vec<Span>,
    /// Parallel to `code`: the trie node the instruction runs under.
    states: Vec<u32>,
    /// Parallel to `code`: what the native tier may expect of the instruction (see [`Hint`]).
    #[cfg_attr(not(native_tier), allow(dead_code))]
    inline: Vec<Hint>,
    consts: Vec<Value>,
    const_map: HashMap<ConstKey, u32>,
    sites: Vec<Site>,
    nlocals: usize,
    temps: Vec<Temp>,
    max_temps: usize,
    stack: Stack,
    trie: Trie,
    defers: Vec<DeferInfo>,
    /// Where the bodies of the `defer`s are in `code` (see `Chunk::defers`).
    defer_ranges: Vec<(u32, u32)>,
    /// Instructions run under this node instead of the stack's (an exit sequence in progress).
    state_override: Option<u32>,
    /// Compiling a landing pad: the empty stack is a state of its own there.
    in_pad: bool,
    /// Every statement ends with a hook check (a `Drop` hook, a deferred statement).
    always_check: bool,
    /// How many instructions that can release a value (and so run a `Drop` hook) were emitted.
    releases: u32,
    /// How many releases of observer-free values were emitted: they cannot add to the hook
    /// panic list, so they leave [`Self::hooks_clear`] alone.
    free_releases: u32,
    /// The register a statement is about to evaluate its right-hand side into, when that
    /// register's value goes to a local that outlives the statement (`expr` takes it).
    persist_dst: Option<Reg>,
    /// The register a statement `x = rhs` evaluates `rhs` into, and the plain local `x` that the
    /// statement then overwrites with it (`expr` takes it; see `take_slot`).
    overwrite: Option<(Reg, colibri_check::hir::LocalId)>,
    /// How many instructions that may add to the hook panic list other than by a counted
    /// release (calls, scheduling, built-ins, host calls: see [`keeps_hook_panics`]) were
    /// emitted.
    calls: u32,
    /// The last hook check emitted, while no label has been bound since: see
    /// [`Self::hooks_clear`].
    checked: Option<Checked>,
    labels: Vec<LabelState>,
    bound_at: usize,
    pub loops: Vec<LoopCtx>,
    /// The `Step` instruction of the straight-line run being emitted.
    step_at: Option<usize>,
    /// Debug mode: the statement table and the scopes (see `Chunk::stmts`, `Chunk::scopes`).
    stmts: Vec<(u32, Span)>,
    /// Debug mode: the statement being counted is a lowering (a `while`'s `break`) and is not
    /// in the table.
    pub(crate) unlisted: bool,
    /// Debug mode: the body's locals by where they start (span start, span end, file, index),
    /// built when the first statement needs it.
    pub(crate) locals_by_start: Option<Vec<(u32, u32, colibri_syntax::FileId, u32)>>,
    scopes: Vec<crate::bytecode::ScopeInfo>,
    /// The body is the prelude's own code: it takes no budget steps (the call that reaches it
    /// charges what the native built-in did, see `Op::CallHidden`).
    pub(crate) free: bool,
    failure: Option<Fail>,
    /// The statement being compiled, for the line a `Count` of an instruction with no span of
    /// its own goes to.
    pub(crate) stmt_span: Span,
    /// The pad of each node that has one, once the pads are emitted.
    pad_labels: HashMap<u32, Label>,
}

impl<'a> FnCompiler<'a> {
    fn compile(
        body: &'a Rc<Body>,
        fn_id: Option<FnId>,
        env: &'a CompileEnv,
        fuse: bool,
    ) -> Result<Chunk, Fail> {
        let mut c = FnCompiler {
            env,
            body,
            fuse,
            code: Vec::new(),
            spans: Vec::new(),
            states: Vec::new(),
            inline: Vec::new(),
            consts: Vec::new(),
            const_map: HashMap::new(),
            sites: Vec::new(),
            nlocals: body.locals.len(),
            temps: Vec::new(),
            max_temps: 0,
            stack: Stack::default(),
            trie: Trie::new(),
            defers: Vec::new(),
            defer_ranges: Vec::new(),
            state_override: None,
            in_pad: false,
            always_check: fn_id
                .is_some_and(|f| env.hook_fns.get(f.0 as usize).copied() == Some(true)),
            releases: 0,
            free_releases: 0,
            persist_dst: None,
            overwrite: None,
            calls: 0,
            checked: None,
            labels: Vec::new(),
            bound_at: usize::MAX,
            loops: Vec::new(),
            step_at: None,
            stmts: Vec::new(),
            unlisted: false,
            locals_by_start: None,
            scopes: Vec::new(),
            free: colibri_check::is_prelude_span(body.span),
            failure: None,
            stmt_span: body.span,
            pad_labels: HashMap::new(),
        };
        c.function();
        c.emit_pads();
        if let Some(f) = c.failure.take() {
            return Err(f);
        }
        let nregs = c.nlocals + c.max_temps;
        if nregs >= usize::from(u16::MAX) {
            return Err(Fail::TooManyRegisters);
        }
        // Never in a chunk compiled for a debugger: it may exchange the `Step` a back edge
        // would skip for a `Breakpoint`.
        if env.debug.is_none() {
            resolve_back_edges(&mut c.code);
        }
        // The padding that lets the dispatch loop fetch without a bounds check (see
        // `Chunk::verify_control`).
        let pad_span = c.spans.last().copied().unwrap_or(body.span);
        for _ in 0..crate::bytecode::PAD {
            c.code.push(Op::Trap);
            c.spans.push(pad_span);
            c.inline.push(Hint::Likely);
        }
        let unwind = c.unwind_table();
        let defers = std::mem::take(&mut c.defer_ranges).into_boxed_slice();
        let (nlocals, plain) = (c.nlocals, c.fuse && !env.count_rc);
        let chunk = Chunk {
            fn_id,
            body: Rc::clone(body),
            code: c.code.into_iter().map(std::cell::Cell::new).collect(),
            spans: c.spans.into_boxed_slice(),
            consts: c.consts.into_boxed_slice(),
            sites: c.sites.into_boxed_slice(),
            unwind,
            defers,
            nregs: nregs as u16,
            nparams: body.param_count as u16,
            hidden: colibri_check::is_prelude_span(body.span),
            debug: env.debug.is_some().then(|| {
                Box::new(crate::bytecode::DebugInfo {
                    stmts: c.stmts.into_boxed_slice(),
                    scopes: c.scopes.into_boxed_slice(),
                    patches: Default::default(),
                })
            }),
            leaf: None,
            verified_len: 0,
            #[cfg(native_tier)]
            native: Box::new(crate::native::ChunkNative::with_inline(&c.inline)),
        };
        let mut chunk = chunk;
        // A debugger stops in every function, so there is no native loop for a closure.
        if env.debug.is_none() {
            chunk.leaf = crate::leaf::Leaf::build(&chunk);
        }
        if chunk.leaf.is_none() && env.debug.is_none() && plain {
            fuse_field_ops(&chunk.code, nlocals);
        }
        // After `Leaf::build`, which reads plain `Copy`/`Return` and knows no fused form. The
        // fused ops are made after emission, so none is in `cannot_fail` (it is read while emitting).
        if env.debug.is_none() {
            fuse_returns(&chunk.code);
            fuse_unpacks(&chunk.code, nlocals);
        }
        // The dispatch loop indexes registers unchecked; this is what makes that sound.
        chunk.verify_registers().map_err(Fail::Message)?;
        // After every pass that changes the code: the dispatch loop fetches unchecked.
        chunk.verify_control().map_err(Fail::Message)?;
        Ok(chunk)
    }

    pub(crate) fn fail(&mut self, message: impl Into<String>) {
        if self.failure.is_none() {
            self.failure = Some(Fail::Message(message.into()));
        }
    }

    // ---- emitting ----

    pub(crate) fn emit(&mut self, op: Op, span: Span) -> usize {
        if self.env.count_rc && !self.in_pad {
            return self.emit_counted(op, span);
        }
        self.emit_op(op, span)
    }

    /// `emit` for `--profile-rc`: the instructions that move reference counts get an
    /// `Op::Count`. A release is counted before it (the register is empty afterwards), a copy or
    /// clone after it. Landing pads are not counted: they run only when a panic unwinds.
    fn emit_counted(&mut self, op: Op, span: Span) -> usize {
        // Drops made with the span of the whole body (a window the callee only borrowed) go to
        // the statement that made them.
        let at_span = if span == self.body.span {
            self.stmt_span
        } else {
            span
        };
        match op {
            Op::Drop { r } | Op::DropInert { r } | Op::StoreLocal { l: r, .. } => {
                self.emit_op(
                    Op::Count {
                        r,
                        n: 1,
                        kind: RcKind::Drop,
                    },
                    at_span,
                );
            }
            Op::DropN { r, n } => {
                self.emit_op(
                    Op::Count {
                        r,
                        n,
                        kind: RcKind::Drop,
                    },
                    at_span,
                );
            }
            _ => {}
        }
        let at = self.emit_op(op, span);
        let after = match op {
            Op::Copy { d, .. } if !self.reg_is_scalar(d) => Some((d, RcKind::Copy)),
            Op::ListPush { v, .. } => Some((v, RcKind::Copy)),
            Op::LoadK { d, k }
                if self
                    .consts
                    .get(k as usize)
                    .is_some_and(|v| !is_scalar_const(v)) =>
            {
                Some((d, RcKind::Copy))
            }
            Op::CellGet { d, .. }
            | Op::GetGlobal { d, .. }
            | Op::GetGlobalChecked { d, .. }
            | Op::Unpack { d, .. }
            | Op::GetField { d, .. }
            | Op::GetPath { d, .. }
            | Op::ObjGet { d, .. }
            | Op::ListGetAt { d, .. }
            | Op::MapGetAt { d, .. }
                if !self.reg_is_scalar(d) =>
            {
                Some((d, RcKind::Copy))
            }
            // `x.clone()`: the deep copy.
            Op::Builtin { d, site, .. }
                if matches!(
                    self.sites.get(usize::from(site)),
                    Some(Site::Intrinsic {
                        which: colibri_check::hir::Intrinsic::Builtin(Builtin::Clone),
                        ..
                    })
                ) =>
            {
                Some((d, RcKind::Clone))
            }
            _ => None,
        };
        if let Some((r, kind)) = after {
            self.emit_op(Op::Count { r, n: 1, kind }, at_span);
        }
        // A closure takes a reference to each value it captures.
        if let Op::MakeClosure { site, .. } = op
            && let Some(Site::Closure { captures, .. }) = self.sites.get(usize::from(site))
        {
            let regs: Vec<Reg> = captures
                .iter()
                .filter(|c| {
                    c.mode != colibri_check::hir::CaptureMode::Weak
                        && (c.mode == colibri_check::hir::CaptureMode::Cell
                            || !is_scalar(&self.body.locals[c.outer.0 as usize].ty))
                })
                .map(|c| c.outer.0 as Reg)
                .collect();
            for r in regs {
                self.emit_op(
                    Op::Count {
                        r,
                        n: 1,
                        kind: RcKind::Copy,
                    },
                    at_span,
                );
            }
        }
        // A constructor clones the values of its registers.
        if let Op::NewStruct { site, .. }
        | Op::NewObject { site, .. }
        | Op::NewSomeObj { site, .. }
        | Op::NewVariant { site, .. }
        | Op::NewTuple { site, .. }
        | Op::NewList { site, .. } = op
            && let Some((
                Site::Struct(_, regs)
                | Site::Object(_, regs)
                | Site::Variant(_, _, regs)
                | Site::Regs(regs),
                take,
            )) = self.sites.get(usize::from(site)).map(Site::untake)
        {
            // A taken register is moved, not cloned: no count.
            let regs: Vec<Reg> = regs
                .iter()
                .enumerate()
                .filter(|&(i, &r)| Some(i) != take && !self.reg_is_scalar(r))
                .map(|(_, &r)| r)
                .collect();
            for r in regs {
                self.emit_op(
                    Op::Count {
                        r,
                        n: 1,
                        kind: RcKind::Copy,
                    },
                    at_span,
                );
            }
        }
        at
    }

    /// Counts the item a `for` loop just bound (a reference taken out of the collection).
    pub(crate) fn count_item(&mut self, r: Reg, span: Span) {
        if self.env.count_rc && !self.in_pad {
            self.emit_op(
                Op::Count {
                    r,
                    n: 1,
                    kind: RcKind::Copy,
                },
                span,
            );
        }
    }

    /// Whether the register can only hold a scalar, by its local's or temporary's type.
    fn reg_is_scalar(&self, r: Reg) -> bool {
        match usize::from(r).checked_sub(self.nlocals) {
            None => {
                self.body.locals[usize::from(r)].storage == Storage::Slot
                    && is_scalar(&self.body.locals[usize::from(r)].ty)
            }
            Some(_) => self.temp_kind(r) == Some(Kind::Scalar),
        }
    }

    /// What native code may expect of the value in register `r` (see [`Inline`]).
    fn reg_inline(&self, r: Reg) -> Inline {
        match usize::from(r).checked_sub(self.nlocals) {
            None => {
                let local = &self.body.locals[usize::from(r)];
                if local.storage == Storage::Slot {
                    self.env.inline_of(&local.ty)
                } else {
                    Inline::Other
                }
            }
            Some(i) => self.temps.get(i).map_or(Inline::Other, |t| t.inline),
        }
    }

    /// What the native tier may expect of `op` (see [`Hint`]), for the instructions whose inline
    /// path works only on some values. Likely: a copy of a plain scalar or a counted reference, a
    /// drop or an overwrite of one whose last release runs no code, a read of a part into such a
    /// register, a write of a plain scalar over the plain scalar a slot of that type holds. A drop
    /// or an overwrite of a counted reference whose release may run code is `Hook`. Any other
    /// instruction is `Likely` (its inline path does not depend on the value, or there is none).
    fn inline_hint(&self, op: Op) -> Hint {
        let likely = |ok: bool| if ok { Hint::Likely } else { Hint::Unlikely };
        let any = |i: Inline| matches!(i, Inline::Plain | Inline::Counted { .. });
        let lets_go = |i: Inline| match i {
            Inline::Plain | Inline::Counted { free: true } => Hint::Likely,
            Inline::Counted { free: false } => Hint::Hook,
            Inline::Other => Hint::Unlikely,
        };
        match op {
            Op::Copy { s, .. } => likely(any(self.reg_inline(s))),
            Op::ListGetAt { d, .. }
            | Op::ObjGet { d, .. }
            | Op::Unpack { d, .. }
            | Op::PlaceGet { d, .. } => likely(any(self.reg_inline(d))),
            Op::StoreLocal { l: r, .. } | Op::Drop { r } | Op::DropCheck { r } => {
                lets_go(self.reg_inline(r))
            }
            Op::DropN { r, n } => (r..r + n)
                .map(|x| lets_go(self.reg_inline(x)))
                .max()
                .unwrap_or(Hint::Likely),
            // The slot holds a value of the same type, which the write lets go of.
            Op::ListSetAt { v, .. } | Op::PlaceSet { v, .. } => match self.reg_inline(v) {
                Inline::Plain => Hint::Likely,
                other => lets_go(other).max(Hint::Unlikely),
            },
            _ => Hint::Likely,
        }
    }

    pub(crate) fn code_len(&self) -> usize {
        self.code.len()
    }

    fn emit_op(&mut self, op: Op, span: Span) -> usize {
        let node = self.state_override.unwrap_or_else(|| self.stack.top());
        // Without a pad or a receiver to hand back, the empty stack has nothing to run.
        let state = if (node == 0 && !self.in_pad && !self.root_is_real()) || cannot_fail(&op) {
            NO_STATE
        } else {
            node
        };
        if !keeps_hook_panics(&op) {
            self.calls += 1;
        }
        let inline = self.inline_hint(op);
        self.code.push(op);
        self.spans.push(span);
        self.states.push(state);
        self.inline.push(inline);
        self.code.len() - 1
    }

    /// Emits `CheckHooks`; right after a `Drop` that nothing jumps past, the two become one
    /// `DropCheck` (the drop cannot fail, so only the check's landing pad counts).
    fn emit_check_hooks(&mut self, span: Span) {
        if let Some(&Op::Drop { r }) = self.code.last()
            && self.bound_at != self.code.len()
        {
            let at = self.emit(Op::DropCheck { r }, span);
            // The pair is one instruction: the `Drop` it replaces is dropped from the tables.
            self.code.swap_remove(at - 1);
            self.spans.swap_remove(at - 1);
            self.states.swap_remove(at - 1);
            self.inline.swap_remove(at - 1);
        } else {
            self.emit(Op::CheckHooks, span);
        }
        // Past the check, the list is empty: a check that finds a panic raises it.
        self.checked = Some(Checked {
            releases: self.releases,
            calls: self.calls,
        });
    }

    /// Whether the hook panic list is empty here on every path: the last check emitted is
    /// behind this point in straight-line code (no label bound since, so no jump arrives
    /// around it), and nothing since then can have added to the list (no release of a value
    /// that may reach an observer, no instruction that may run other code). A panic pending
    /// from before (a caller's argument released a hooked value, an enclosing `Drop` hook's
    /// sibling panicked, a cancelled coroutine's group died) is raised by the check, so the
    /// first check of a function, of a loop trip and after a call always stays.
    fn hooks_clear(&self) -> bool {
        self.checked
            .is_some_and(|c| c.releases == self.releases && c.calls == self.calls)
    }

    /// The parameters that live in a cell (captured by a closure and assigned).
    fn cell_params(&self) -> Vec<Reg> {
        self.body
            .locals
            .iter()
            .enumerate()
            .take(self.body.param_count as usize)
            .filter(|(_, l)| l.storage == Storage::Cell)
            .map(|(i, _)| i as Reg)
            .collect()
    }

    /// Puts the final value of every parameter that lives in a cell back into its register, where
    /// the caller reads it (see `function`).
    pub(super) fn unwrap_param_cells(&mut self, span: Span) {
        for r in self.cell_params() {
            self.emit(Op::UnwrapCell { r }, span);
        }
    }

    /// Whether a panic with nothing to clean up still has to run the end of the function: a
    /// parameter in a cell is unwrapped before it goes back to the caller.
    fn root_is_real(&self) -> bool {
        self.body
            .locals
            .iter()
            .take(self.body.param_count as usize)
            .any(|l| l.storage == Storage::Cell)
    }

    pub(crate) fn add_const(&mut self, v: Value) -> u32 {
        let key = match &v {
            Value::Int(i) => Some(ConstKey::Int(*i)),
            Value::Float(f) => Some(ConstKey::Float(f.to_bits())),
            Value::Bool(b) => Some(ConstKey::Bool(*b)),
            Value::Str(s) => Some(ConstKey::Str(Rc::clone(s))),
            Value::Unit => Some(ConstKey::Unit),
            Value::Char(c) => Some(ConstKey::Char(*c)),
            _ => None,
        };
        if let Some(ref k) = key
            && let Some(&idx) = self.const_map.get(k)
        {
            return idx;
        }
        let idx = self.consts.len() as u32;
        self.consts.push(v);
        if let Some(k) = key {
            self.const_map.insert(k, idx);
        }
        idx
    }

    pub(crate) fn add_site(&mut self, s: Site) -> u16 {
        if self.sites.len() >= usize::from(u16::MAX) {
            self.failure.get_or_insert(Fail::TooManySites);
            return 0;
        }
        self.sites.push(s);
        (self.sites.len() - 1) as u16
    }

    pub(crate) fn unsupported(&mut self, what: &str, span: Span) {
        let site = self.add_site(Site::Unsupported(format!(
            "the bytecode VM does not support {what} yet"
        )));
        self.emit(Op::Unsupported { site }, span);
    }

    // ---- labels and jumps ----

    pub(crate) fn new_label(&mut self) -> Label {
        self.labels.push(LabelState::default());
        Label(self.labels.len() - 1)
    }

    /// Binds `l` to the next instruction. A label is a join point, so it ends a run of
    /// statements that share a `Step`.
    pub(crate) fn bind(&mut self, l: Label) {
        self.step_at = None;
        // Code that a jump can reach may come from a path that skipped the last check.
        self.checked = None;
        let pos = self.code.len();
        self.bound_at = pos;
        self.labels[l.0].pos = Some(pos);
        for at in std::mem::take(&mut self.labels[l.0].patches) {
            self.set_target(at, pos);
        }
    }

    /// Emits a jump-like instruction whose offset is filled in when the label is bound.
    pub(crate) fn emit_to(&mut self, op: Op, span: Span, l: Label) {
        self.step_at = None;
        let at = self.emit(op, span);
        match self.labels[l.0].pos {
            Some(pos) => self.set_target(at, pos),
            None => self.labels[l.0].patches.push(at),
        }
    }

    fn set_target(&mut self, at: usize, target: usize) {
        let off = target as i64 - (at as i64 + 1);
        let wide = i32::try_from(off).ok();
        let narrow = i16::try_from(off).ok();
        let mut too_far = false;
        let op = self.code[at];
        match self.code[at].jump_slot() {
            Some(JumpSlot::Wide(o)) => match wide {
                Some(w) => *o = w,
                None => too_far = true,
            },
            Some(JumpSlot::Narrow(o)) => match narrow {
                Some(n) => *o = n,
                None => too_far = true,
            },
            None => unreachable!("not a jump: {op:?}"),
        }
        if too_far && self.failure.is_none() {
            self.failure = Some(if self.fuse {
                Fail::TooFar
            } else {
                Fail::Message("a jump is too far for the bytecode".to_string())
            });
        }
    }

    /// The jump back to the head of a loop: it charges one budget step, except in the prelude's
    /// own code, which charges nothing.
    pub(crate) fn back_edge(&mut self, head: Label, span: Span) {
        let op = if self.free {
            Op::Jmp { off: 0 }
        } else if self.env.debug.is_some() {
            // The edge's step is its own, and the jump is plain: a `Loop` would take the step
            // of the first statement of the loop with it and skip the instruction a
            // breakpoint or a step stops at.
            self.emit(Op::Step { n: 1 }, span);
            Op::Jmp { off: 0 }
        } else {
            Op::Loop { off: 0, steps: 0 }
        };
        self.emit_to(op, span, head);
    }

    pub(crate) fn jmp(&mut self, l: Label, span: Span) {
        self.emit_to(Op::Jmp { off: 0 }, span, l);
    }

    // ---- the budget ----

    /// Counts one statement in the current straight-line run, starting the run's `Step` when
    /// there is none.
    pub(crate) fn count_statement(&mut self, span: Span) {
        if self.free {
            return;
        }
        if self.env.debug.is_some() {
            // One `Step` per statement, in the statement table.
            let at = self.emit(Op::Step { n: 1 }, span);
            self.step_at = None;
            if !self.unlisted {
                self.list_stmt(at, span);
            }
            return;
        }
        match self.step_at {
            Some(at) => {
                if let Op::Step { n } = &mut self.code[at] {
                    *n += 1;
                }
            }
            None => {
                let at = self.emit(Op::Step { n: 1 }, span);
                self.step_at = Some(at);
            }
        }
    }

    /// Debug mode: puts the statement (or tail) starting at `at` in the statement table. A
    /// statement that starts at the next instruction with the same span is the first one's
    /// lowering (the `if` inside a `while`): only the inner one is listed, so a breakpoint on
    /// the line hits where the condition is evaluated.
    pub(crate) fn list_stmt(&mut self, at: usize, span: Span) {
        if let Some(&(prev, prev_span)) = self.stmts.last()
            && prev as usize + 1 == at
            && prev_span == span
        {
            self.stmts.pop();
        }
        self.stmts.push((at as u32, span));
    }

    // ---- registers ----

    pub(crate) fn local(&self, id: colibri_check::hir::LocalId) -> Reg {
        id.0 as Reg
    }

    pub(crate) fn storage(&self, id: colibri_check::hir::LocalId) -> Storage {
        self.body.locals[id.0 as usize].storage
    }

    pub(crate) fn local_ty(&self, id: colibri_check::hir::LocalId) -> &'a Ty {
        &self.body.locals[id.0 as usize].ty
    }

    /// The register the next temporary gets.
    pub(crate) fn next_reg(&self) -> usize {
        self.nlocals + self.temps.len()
    }

    pub(crate) fn alloc(&mut self, kind: Kind) -> Reg {
        let r = self.next_reg();
        if r >= usize::from(u16::MAX) {
            self.failure.get_or_insert(Fail::TooManyRegisters);
            return 0;
        }
        let inline = if kind == Kind::Scalar {
            Inline::Plain
        } else {
            Inline::Other
        };
        self.temps.push(Temp {
            kind,
            free: false,
            inline,
        });
        self.max_temps = self.max_temps.max(self.temps.len());
        r as Reg
    }

    /// Registers a temporary's value for dropping at an exit. Called when the value has been
    /// written, not when the register was allocated, so that values die newest first in the
    /// order they were made (a result register is allocated before the operands that produce
    /// it, but the value comes after theirs).
    pub(crate) fn own(&mut self, r: Reg) {
        match self.temp_kind(r) {
            Some(Kind::Owned) if self.temp_free(r) => self.push_item(Item::Free(r)),
            Some(Kind::Owned) => self.push_item(Item::Reg(r)),
            Some(Kind::Inert) => self.push_item(Item::Plain(r)),
            _ => {}
        }
    }

    pub(crate) fn alloc_for(&mut self, ty: &Ty) -> Reg {
        let kind = kind_of(ty);
        let r = self.alloc(kind);
        let inline = self.env.inline_of(ty);
        if let Some(t) = self.temps.last_mut() {
            t.free = kind == Kind::Owned && self.env.observer_free(ty);
            t.inline = inline;
        }
        r
    }

    fn temp_free(&self, r: Reg) -> bool {
        usize::from(r)
            .checked_sub(self.nlocals)
            .and_then(|i| self.temps.get(i))
            .is_some_and(|t| t.free)
    }

    pub(crate) fn temp_kind(&self, r: Reg) -> Option<Kind> {
        let idx = usize::from(r).checked_sub(self.nlocals)?;
        self.temps.get(idx).map(|t| t.kind)
    }

    /// Releases an operand temporary right after the instruction that used it: a scalar just
    /// frees its register, a string is dropped now, anything else lives to the statement end.
    /// Not for locals. Temporaries must be freed newest first to give their registers back.
    pub(crate) fn free(&mut self, r: Reg, span: Span) {
        let Some(kind) = self.temp_kind(r) else {
            return;
        };
        match kind {
            Kind::Scalar => {}
            Kind::Inert => {
                self.emit(Op::DropInert { r }, span);
                self.forget_cleanup(r);
            }
            Kind::Owned => return,
        }
        if usize::from(r) + 1 == self.next_reg() {
            self.temps.pop();
        }
    }

    /// Drops the value a register owns right now (it has a cleanup item), and forgets the item.
    /// A register without one holds nothing to drop.
    pub(crate) fn drop_now(&mut self, r: Reg) {
        let Some(i) = self
            .stack
            .items
            .iter()
            .rposition(|&c| c == Item::Reg(r) || c == Item::Plain(r) || c == Item::Free(r))
        else {
            return;
        };
        let op = match self.stack.items[i] {
            Item::Plain(_) => Op::DropInert { r },
            Item::Free(_) => {
                self.free_releases += 1;
                Op::Drop { r }
            }
            _ => {
                self.releases += 1;
                Op::Drop { r }
            }
        };
        self.emit(op, self.body.span);
        self.forget_cleanup(r);
    }

    /// Frees a temporary whose value was moved out (an instruction took it): no drop.
    pub(crate) fn free_moved(&mut self, r: Reg) {
        if self.temp_kind(r).is_none() {
            return;
        }
        self.forget_cleanup(r);
        if usize::from(r) + 1 == self.next_reg() {
            self.temps.pop();
        }
    }

    // ---- the item stack ----

    pub(crate) fn push_item(&mut self, item: Item) {
        let node = self.trie.child(self.stack.top(), item);
        self.stack.items.push(item);
        self.stack.nodes.push(node);
    }

    /// Registers `items` at position `at` of the stack, below what is there: they outlive it.
    pub(crate) fn insert_items(&mut self, at: usize, items: &[Item]) {
        let tail = self.stack.items.split_off(at);
        self.stack.nodes.truncate(at);
        for &item in items.iter().chain(tail.iter()) {
            self.push_item(item);
        }
    }

    pub(crate) fn truncate_stack(&mut self, len: usize) {
        self.stack.items.truncate(len);
        self.stack.nodes.truncate(len);
    }

    /// Removes the newest item that is the register `r`, wherever it sits.
    fn forget_cleanup(&mut self, r: Reg) {
        let Some(i) = self
            .stack
            .items
            .iter()
            .rposition(|&c| c == Item::Reg(r) || c == Item::Plain(r) || c == Item::Free(r))
        else {
            return;
        };
        self.stack.items.remove(i);
        self.stack.nodes.truncate(i);
        for j in i..self.stack.items.len() {
            let item = self.stack.items[j];
            let node = self.trie.child(self.stack.top(), item);
            self.stack.nodes.push(node);
        }
    }

    /// The node of `items` followed by `extra`.
    fn node_of(&mut self, items: &[Item], extra: Option<Item>) -> u32 {
        let mut node = 0;
        for &item in items.iter().chain(extra.iter()) {
            node = self.trie.child(node, item);
        }
        node
    }

    pub(crate) fn mark(&self) -> Mark {
        Mark {
            temps: self.temps.len(),
            cleanups: self.stack.items.len(),
        }
    }

    /// Opens a statement: whatever it leaves alive is dropped at its end, newest first, and the
    /// panics of `Drop` hooks that ran meanwhile fold in there.
    pub(crate) fn begin_group(&mut self) -> Mark {
        let m = self.mark();
        self.push_fold();
        m
    }

    /// Marks a group end on the stack (a statement's or a scope's).
    pub(crate) fn push_fold(&mut self) {
        self.push_item(Item::Fold(Mark3 {
            releases: self.releases,
            free: self.free_releases,
        }));
    }

    /// An instruction that can release a value of type `ty` was emitted: if it is a class
    /// object (or holds one), a `Drop` hook may run and panic.
    pub(crate) fn note_release(&mut self, ty: &Ty) {
        if kind_of(ty) == Kind::Owned {
            self.count_release(ty);
        }
    }

    /// A release of a value of type `ty` was emitted: a release of an observer-free type
    /// leaves the hook panic list as it was, so it keeps [`Self::hooks_clear`].
    pub(crate) fn count_release(&mut self, ty: &Ty) {
        if self.env.observer_free(ty) {
            self.free_releases += 1;
        } else {
            self.releases += 1;
        }
    }

    /// Ends a statement or tail: the items above `m` run, newest first.
    pub(crate) fn end_group(&mut self, m: Mark, span: Span) {
        self.emit_exit(m.cleanups, None, span);
        self.abandon(m);
    }

    /// [`Self::end_group`] for a `let`: the new local `l` is not on the stack yet, but a hook
    /// panic at the statement end must drop it with the rest.
    pub(crate) fn end_group_keeping(&mut self, m: Mark, l: Reg, span: Span) {
        self.emit_exit(m.cleanups, Some(l), span);
        self.abandon(m);
    }

    /// Resets the compile-time state to `m` without emitting drops (the code that follows is
    /// unreachable, or the registers were consumed).
    pub(crate) fn abandon(&mut self, m: Mark) {
        self.truncate_stack(m.cleanups);
        self.temps.truncate(m.temps);
    }

    /// Binds a non-scalar local: it is dropped when its scope ends.
    pub(crate) fn bind_local_cleanup(&mut self, r: Reg, ty: &Ty) {
        match kind_of(ty) {
            Kind::Scalar => {}
            Kind::Inert => self.push_item(Item::Plain(r)),
            Kind::Owned if self.env.observer_free(ty) => self.push_item(Item::Free(r)),
            Kind::Owned => self.push_item(Item::Reg(r)),
        }
    }

    pub(crate) fn cleanup_depth(&self) -> usize {
        self.stack.items.len()
    }

    /// Whether the group that began when the release counters stood at `start` needs its hook
    /// check: it can have released a value (of any type, as the check has always been placed),
    /// and the panic list is not known to be empty here ([`Self::hooks_clear`]). A check that
    /// can only find an empty list is the only one left out, so no panic surfaces at another
    /// statement than it did.
    fn may_have_released(&self, start: Mark3) -> bool {
        // The prelude's code checks like any other: `fold` releases its old accumulator in the
        // prelude's frame, where the native one released it in the closure's.
        self.always_check
            || ((self.releases != start.releases || self.free_releases != start.free)
                && !self.hooks_clear())
    }

    /// Emits what leaving down to `depth` does: the registers above it dropped, defers run,
    /// receivers written back, hook panics folded, newest first, without forgetting any of it
    /// (a `break` leaves the scope on one path only). `keep` is a register that must survive
    /// (the value being returned or the value of a block); a panic raised on the way drops it.
    pub(crate) fn emit_exit(&mut self, depth: usize, keep: Option<Reg>, span: Span) {
        let items = self.stack.items.clone();
        let mut i = items.len();
        while i > depth {
            i -= 1;
            // What a panic raised by the code of item `i` still has to clean up: everything
            // below it, and the value being kept.
            let below = |c: &mut Self| {
                let extra = keep.filter(|&k| !holds(&items[..i], k)).map(Item::Reg);
                c.node_of(&items[..i], extra)
            };
            match items[i] {
                Item::Reg(r) | Item::Plain(r) | Item::Free(r) if Some(r) == keep => {}
                Item::Plain(r) => {
                    self.emit(Op::DropInert { r }, span);
                }
                Item::Reg(r) | Item::Free(r) => {
                    // A run of consecutive registers is one instruction.
                    let mut lo = r;
                    let mut all_free = matches!(items[i], Item::Free(_));
                    while i > depth
                        && let Item::Reg(q) | Item::Free(q) = items[i - 1]
                        && Some(q) != keep
                        && q + 1 == lo
                    {
                        all_free &= matches!(items[i - 1], Item::Free(_));
                        lo = q;
                        i -= 1;
                    }
                    if all_free {
                        self.free_releases += 1;
                    } else {
                        self.releases += 1;
                    }
                    if lo == r {
                        self.emit(Op::Drop { r }, span);
                    } else {
                        self.emit(
                            Op::DropN {
                                r: lo,
                                n: r - lo + 1,
                            },
                            span,
                        );
                    }
                }
                Item::Defer(idx) => {
                    let node = below(self);
                    let mut prefix = items[..i].to_vec();
                    prefix.extend(keep.filter(|&k| !holds(&items[..i], k)).map(Item::Reg));
                    self.emit_defer(idx, &prefix, node, span, self.temps.len());
                }
                Item::Fold(start) => {
                    let redundant = matches!(
                        self.code.last(),
                        Some(Op::CheckHooks | Op::DropCheck { .. })
                    ) && self.bound_at != self.code.len();
                    if self.may_have_released(start) && !redundant {
                        let node = below(self);
                        self.state_override = Some(node);
                        self.emit_check_hooks(span);
                        self.state_override = None;
                    }
                }
                Item::Recv { l, r } => {
                    self.emit(Op::Move { d: l, s: r }, span);
                }
                Item::Hold => {
                    self.emit(Op::Unhold, span);
                }
                Item::Place { site, a, b, r } => {
                    let node = below(self);
                    self.state_override = Some(node);
                    self.emit(Op::PlaceSet { a, b, v: r }, span);
                    self.emit(Op::Site { site }, span);
                    self.state_override = None;
                    self.releases += 1;
                }
                Item::ForBack { l, a } => {
                    self.emit(Op::ForWriteBack { l, a }, span);
                    self.releases += 1;
                }
                Item::ForBackLend { l, a } => {
                    // The element type is release-inert (`for_each` lends only then), and a
                    // lent slot holds `()`: the write-back releases nothing a hook could see,
                    // so it is not a release for the hook fold that follows.
                    self.emit(Op::ForWriteBackLend { l, a }, span);
                }
                Item::Rewrap { shell, recv } => {
                    self.emit(Op::Rewrap { shell, recv }, span);
                }
            }
        }
    }

    /// Ends a block scope: runs what it registered and forgets it. `keep` holds the value of
    /// the block.
    pub(crate) fn end_scope(&mut self, depth: usize, keep: Option<Reg>, span: Span) {
        self.emit_exit(depth, keep, span);
        self.truncate_stack(depth);
    }

    // ---- defer ----

    /// Whether a `defer` is registered where the code being emitted is.
    pub(crate) fn has_defer(&self) -> bool {
        self.stack.items.iter().any(|i| matches!(i, Item::Defer(_)))
    }

    /// Registers a `defer` statement; it runs at every exit of the scope it is in.
    pub(crate) fn register_defer(&mut self, stmt: &Rc<Stmt>) {
        let idx = self.defers.len() as u32;
        self.defers.push(DeferInfo {
            stmt: Rc::clone(stmt),
            temps: self.temps.len(),
        });
        self.push_item(Item::Defer(idx));
    }

    /// The code of a deferred statement, skipped past the grace of an exhausted budget. It runs
    /// with `prefix` on the stack (what is still to be cleaned up if it panics) and, as a
    /// statement, folds hook panics at its end.
    fn emit_defer(&mut self, idx: u32, prefix: &[Item], node: u32, span: Span, floor: usize) {
        let stmt = Rc::clone(&self.defers[idx as usize].stmt);
        // Its registers start above the temporaries live where it was registered, and above any
        // the exit it runs for keeps alive (`floor`).
        let temps = self.defers[idx as usize].temps.max(floor);
        let skip = self.new_label();
        self.state_override = Some(node);
        self.emit_to(Op::SkipIfDead { off: 0 }, span, skip);
        self.state_override = None;
        let body_start = self.code.len() as u32;
        // Its own statements see the stack as it is once the defer has been taken off.
        let mut stack = Stack::default();
        for &item in prefix {
            let n = self.trie.child(stack.top(), item);
            stack.items.push(item);
            stack.nodes.push(n);
        }
        let saved_stack = std::mem::replace(&mut self.stack, stack);
        let dummy = Temp {
            kind: Kind::Scalar,
            free: false,
            inline: Inline::Other,
        };
        let saved_temps = std::mem::replace(&mut self.temps, vec![dummy; temps]);
        let saved_check = std::mem::replace(&mut self.always_check, true);
        self.step_at = None;
        self.stmt(&stmt);
        self.step_at = None;
        self.always_check = saved_check;
        self.temps = saved_temps;
        self.stack = saved_stack;
        self.defer_ranges.push((body_start, self.code.len() as u32));
        self.bind(skip);
    }

    // ---- landing pads and the unwind table ----

    /// Emits the landing pads after the body: one per stack node that an instruction runs
    /// under, each doing the work of its top item and then jumping to the pad of the node
    /// below, down to the end that resumes the panic in the caller.
    fn emit_pads(&mut self) {
        if self.failure.is_some() {
            return;
        }
        let has_release = self.releases > 0 || self.free_releases > 0 || !self.defers.is_empty();
        let mut pads: HashMap<u32, Label> = HashMap::new();
        let mut emitted: std::collections::HashSet<u32> = std::collections::HashSet::new();
        let mut work: Vec<u32> = Vec::new();
        let mut scanned = 0;
        self.in_pad = true;
        let mut root_needed = self.root_is_real();
        loop {
            while scanned < self.states.len() {
                let st = self.states[scanned];
                scanned += 1;
                if st == NO_STATE || pads.contains_key(&st) {
                    continue;
                }
                if !self.pad_needed(st, has_release) {
                    self.states[scanned - 1] = NO_STATE;
                    continue;
                }
                let l = self.new_label();
                pads.insert(st, l);
                work.push(st);
            }
            let Some(n) = work.pop() else { break };
            if emitted.contains(&n) {
                continue;
            }
            let mut cur = n;
            loop {
                if emitted.contains(&cur) || cur == 0 {
                    // The rest is emitted elsewhere (or is the end): jump to it.
                    root_needed |= cur == 0;
                    let span = self.body.span;
                    self.state_override = Some(NO_STATE);
                    self.emit_to(Op::Jmp { off: 0 }, span, pads[&cur]);
                    self.state_override = None;
                    break;
                }
                emitted.insert(cur);
                let (parent, item) = self.trie.nodes[cur as usize];
                let label = match pads.get(&cur) {
                    Some(&l) => l,
                    None => {
                        let l = self.new_label();
                        pads.insert(cur, l);
                        l
                    }
                };
                self.bind(label);
                let span = self.body.span;
                self.state_override = Some(parent);
                match item {
                    Item::Reg(r) | Item::Plain(r) | Item::Free(r) => {
                        self.emit(Op::Drop { r }, span);
                    }
                    Item::Defer(idx) => {
                        let prefix = self.trie.items(parent);
                        self.emit_defer(idx, &prefix, parent, span, 0);
                    }
                    Item::Fold(_) => {
                        // Nothing in this body can release a value, so no hook ran in it.
                        if has_release || self.always_check {
                            self.emit(Op::FoldHooks, span);
                        }
                    }
                    Item::Recv { l, r } => {
                        self.emit(Op::Move { d: l, s: r }, span);
                    }
                    Item::Hold => {
                        self.emit(Op::Unhold, span);
                    }
                    Item::Place { site, a, b, r } => {
                        self.emit(Op::PlaceSet { a, b, v: r }, span);
                        self.emit(Op::Site { site }, span);
                    }
                    Item::ForBack { l, a } => {
                        self.emit(Op::ForWriteBack { l, a }, span);
                    }
                    Item::ForBackLend { l, a } => {
                        self.emit(Op::ForWriteBackLend { l, a }, span);
                    }
                    Item::Rewrap { shell, recv } => {
                        self.emit(Op::Rewrap { shell, recv }, span);
                    }
                }
                self.state_override = None;
                // The pad of the node below follows directly.
                if let std::collections::hash_map::Entry::Vacant(e) = pads.entry(parent) {
                    e.insert(self.new_label());
                }
                cur = parent;
            }
        }
        if root_needed || pads.contains_key(&0) {
            let l = match pads.get(&0) {
                Some(&l) => l,
                None => self.new_label(),
            };
            pads.insert(0, l);
            self.bind(l);
            let span = self.body.span;
            self.unwrap_param_cells(span);
            self.emit(Op::Resume, span);
        }
        self.pad_labels = pads;
    }

    /// Whether an instruction under node `n` needs a landing pad: not when nothing it could
    /// have to run is more than a hook fold in a body that never releases anything.
    fn pad_needed(&self, n: u32, has_release: bool) -> bool {
        if n == 0 || has_release || self.root_is_real() {
            return true;
        }
        let mut node = n;
        while node != 0 {
            let (parent, item) = self.trie.nodes[node as usize];
            if !matches!(item, Item::Fold(_)) {
                return true;
            }
            node = parent;
        }
        false
    }

    /// The unwind table: runs of instructions under the same node, with the pc of its pad.
    fn unwind_table(&self) -> Box<[UnwindEntry]> {
        let mut out: Vec<UnwindEntry> = Vec::new();
        let mut pc = 0;
        while pc < self.states.len() {
            let st = self.states[pc];
            if st == NO_STATE {
                pc += 1;
                continue;
            }
            let start = pc;
            while pc < self.states.len() && self.states[pc] == st {
                pc += 1;
            }
            let pad = self.labels[self.pad_labels[&st].0].pos.unwrap_or(0) as u32;
            out.push(UnwindEntry {
                start: start as u32,
                end: pc as u32,
                pad,
            });
        }
        out.into_boxed_slice()
    }
}

/// `Unpack t s i; Move l t` (a pattern's binding of a part of its scrutinee) becomes `UnpackMove l s i`
/// on the `Unpack`, for a temporary `t`: one dispatch less, and the same reference counts (the
/// part is cloned once, into `l`). The `Move` stays for a jump that lands on it; `t` is empty
/// after it in either form, so the fused one only does not write it.
fn fuse_unpacks(code: &[std::cell::Cell<Op>], nlocals: usize) {
    for i in 0..code.len().saturating_sub(1) {
        if let Op::Unpack { d: t, s, i: part } = code[i].get()
            && let Op::Move { d: l, s: from } = code[i + 1].get()
            && from == t
            && usize::from(t) >= nlocals
            && l != s
        {
            code[i].set(Op::UnpackMove { l, s, i: part });
        }
    }
}

/// `Copy t s; Return t` becomes `ReturnCopy s` on the `Copy` (the common leaf return,
/// `fib`'s base case). The `Return` stays: a jump may land on it, and then `t` holds the value.
/// Nothing reads `t` afterwards (the frame ends), so it need not be written.
fn fuse_returns(code: &[std::cell::Cell<Op>]) {
    for i in 0..code.len().saturating_sub(1) {
        if let Op::Copy { d, s } = code[i].get()
            && let Op::Return { s: t } = code[i + 1].get()
            && t == d
        {
            code[i].set(Op::ReturnCopy { s });
        }
    }
}

/// Replaces the first instruction of a few field-reading sequences by one instruction that does
/// the whole sequence when it can (floats, a struct that is held alone where it writes) and
/// skips the rest; when it cannot, it does nothing and the original instructions run, so the
/// code keeps its length, its jumps, its spans and its landing pads. A jump into the middle of
/// a sequence runs the original instructions too. Only registers that are temporaries (at or
/// above `nlocals`) are left unwritten by the fused form, and a temporary the sequence
/// produces is read by the sequence only.
///
/// - `GetField t l.j; MulF m t x; FieldAddF l.i m` becomes `FieldAddMulF` (and `FieldSubF`:
///   `FieldSubMulF`): `l.i += l.j * x`.
/// - `GetField t l.j; <AddF|SubF|MulF|DivF> d t x` becomes the matching `…FieldF`: `d = l.j op x`.
fn fuse_field_ops(code: &[std::cell::Cell<Op>], nlocals: usize) {
    let temp = |r: Reg| usize::from(r) >= nlocals;
    let mut i = 0;
    while i + 1 < code.len() {
        let Op::GetField { d: t, s: l, idx } = code[i].get() else {
            i += 1;
            continue;
        };
        let (Ok(j), true) = (u8::try_from(idx), temp(t)) else {
            i += 1;
            continue;
        };
        let second = code[i + 1].get();
        let third = code.get(i + 2).map(std::cell::Cell::get);
        // The triple: `m = t * x` and a field update of the same struct by `m`.
        if let Op::MulF { d: m, a, b: x } = second
            && a == t
            && x != t
            && temp(m)
            && let Some(update) = third
        {
            let fused = match update {
                Op::FieldAddF { idx: i2, l: l2, b } if l2 == l && b == m && m != l => {
                    Some(Op::FieldAddMulF {
                        dst: i2,
                        src: j,
                        l,
                        b: x,
                    })
                }
                Op::FieldSubF { idx: i2, l: l2, b } if l2 == l && b == m && m != l => {
                    Some(Op::FieldSubMulF {
                        dst: i2,
                        src: j,
                        l,
                        b: x,
                    })
                }
                _ => None,
            };
            if let Some(fused) = fused {
                code[i].set(fused);
                i += 3;
                continue;
            }
        }
        let fused = match second {
            Op::AddF { d, a, b } if a == t && b != t => Some(Op::AddFieldF { idx: j, d, l, b }),
            Op::SubF { d, a, b } if a == t && b != t => Some(Op::SubFieldF { idx: j, d, l, b }),
            Op::MulF { d, a, b } if a == t && b != t => Some(Op::MulFieldF { idx: j, d, l, b }),
            Op::DivF { d, a, b } if a == t && b != t => Some(Op::DivFieldF { idx: j, d, l, b }),
            _ => None,
        };
        if let Some(fused) = fused {
            code[i].set(fused);
            i += 2;
        } else {
            i += 1;
        }
    }
}

/// Resolves the back edges of finished code: a `Loop` or `ForRangeNext` charges the step of
/// the edge together with the `Step` that opens its target, and then jumps past that `Step`.
/// The dispatch loop used to look at the target on every trip; the count and the landing place
/// are fixed once the code is complete, so they are computed once here. The edge is left
/// unresolved (`steps` 0: the loop looks, as before) when the sum does not fit the operand.
///
/// This is only sound while nothing exchanges the target `Step` afterwards. The debugger does
/// (a `Step` becomes a `Breakpoint`), but only in chunks compiled for it, and the caller does
/// not run this pass for those (`env.debug` is set): `back_edge` emits a `Step` and a plain
/// `Jmp` there, and the one `Loop` they keep (`wait_until`) targets no `Step`.
fn resolve_back_edges(code: &mut [Op]) {
    for pc in 0..code.len() {
        let off = match code[pc] {
            Op::Loop { off, .. } => i64::from(off),
            Op::ForRangeNext { off, .. } | Op::ForRangeNextIncl { off, .. } => i64::from(off),
            _ => continue,
        };
        let Some(&target) = usize::try_from(pc as i64 + 1 + off)
            .ok()
            .and_then(|t| code.get(t))
        else {
            continue;
        };
        let (steps, skip) = match target {
            Op::Step { n } => match u8::try_from(u64::from(n) + 1) {
                Ok(s) => (s, 1),
                Err(_) => continue,
            },
            _ => (1, 0),
        };
        match &mut code[pc] {
            Op::Loop { off, steps: s } => {
                if let Some(o) = off.checked_add(skip) {
                    (*off, *s) = (o, steps);
                }
            }
            Op::ForRangeNext { off, steps: s, .. } | Op::ForRangeNextIncl { off, steps: s, .. } => {
                if let Some(o) = off.checked_add(skip as i16) {
                    (*off, *s) = (o, steps);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use colibri_check::hir::Block;
    use colibri_syntax::FileId;

    #[test]
    fn add_const_deduplicates_scalars_and_strings() {
        let span = Span::new(FileId(0), 0, 0);
        let body = Body {
            name: "const_dedup".to_string(),
            span,
            param_count: 0,
            locals: Vec::new(),
            block: Block {
                locals: Vec::new(),
                stmts: Vec::new(),
                tail: None,
                ty: Ty::Unit,
                span,
            },
            ret: Ty::Unit,
            mutates_self: false,
            captures: Vec::new(),
        };
        let env = CompileEnv::default();
        let mut c = FnCompiler {
            env: &env,
            body: &body,
            fuse: false,
            code: Vec::new(),
            spans: Vec::new(),
            states: Vec::new(),
            inline: Vec::new(),
            consts: Vec::new(),
            const_map: HashMap::new(),
            sites: Vec::new(),
            nlocals: 0,
            temps: Vec::new(),
            max_temps: 0,
            stack: Stack::default(),
            trie: Trie::new(),
            defers: Vec::new(),
            defer_ranges: Vec::new(),
            state_override: None,
            in_pad: false,
            always_check: false,
            releases: 0,
            free_releases: 0,
            persist_dst: None,
            overwrite: None,
            calls: 0,
            checked: None,
            labels: Vec::new(),
            bound_at: usize::MAX,
            loops: Vec::new(),
            step_at: None,
            stmts: Vec::new(),
            unlisted: false,
            locals_by_start: None,
            scopes: Vec::new(),
            free: false,
            failure: None,
            stmt_span: span,
            pad_labels: HashMap::new(),
        };

        let i0 = c.add_const(Value::Int(42));
        let i1 = c.add_const(Value::Int(42));
        assert_eq!(i0, i1);

        let s0 = c.add_const(Value::str("hello"));
        let s1 = c.add_const(Value::str("hello"));
        assert_eq!(s0, s1);

        let f_pos = c.add_const(Value::Float(0.0));
        let f_pos2 = c.add_const(Value::Float(0.0));
        let f_neg = c.add_const(Value::Float(-0.0));
        assert_eq!(f_pos, f_pos2);
        assert_ne!(f_pos, f_neg);

        let b0 = c.add_const(Value::Bool(true));
        let b1 = c.add_const(Value::Bool(true));
        let u0 = c.add_const(Value::Unit);
        let u1 = c.add_const(Value::Unit);
        let ch0 = c.add_const(Value::Char('x'));
        let ch1 = c.add_const(Value::Char('x'));
        assert_eq!(b0, b1);
        assert_eq!(u0, u1);
        assert_eq!(ch0, ch1);
        assert_eq!(c.consts.len(), 7);
    }
}
