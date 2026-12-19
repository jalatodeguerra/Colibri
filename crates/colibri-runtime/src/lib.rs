//! Embedding Colibri in a Rust program.
//!
//! Hosts write `use colibri_runtime as colibri;`:
//!
//! ```
//! use colibri_runtime as colibri;
//!
//! # fn main() -> Result<(), colibri::Error> {
//! let out = colibri::SharedBuffer::new();
//! let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
//! vm.load_source("math.colibri", "fn add(a: int, b: int) -> int => a + b")?;
//! let add = vm.get_fn::<(i64, i64), i64>("add")?;
//! assert_eq!(add.call(&mut vm, (1, 2))?, 3);
//! # Ok(())
//! # }
//! ```
//!
//! A [`Vm`] runs one program. Functions are called through typed [`Fn`] handles whose Rust
//! signature is checked against the Colibri one when the handle is made. A Colibri panic comes
//! back as an [`Error::Panic`] and leaves the `Vm` usable. No engine type appears in this
//! API; values cross through [`IntoColibri`] and [`FromColibri`].
//!
//! A `Vm` runs the program on a register bytecode VM. The step counts that
//! [`VmBuilder::instruction_budget`] is measured in are approximate, so a budget is a bound, not
//! an exact figure.
//!
//! # Host functions and state
//!
//! Scripts call Rust closures registered with [`Vm::register_fn`]. A closure may take a leading
//! `&mut` [`Ctx`] to reach host state ([`Vm::insert_state`]); a `Result<T, E: Display>` return
//! becomes a Colibri `Result[T]`, and a Rust panic becomes a Colibri panic:
//!
//! ```
//! use colibri_runtime as colibri;
//!
//! struct Total(i64);
//!
//! # fn main() -> Result<(), colibri::Error> {
//! let out = colibri::SharedBuffer::new();
//! let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
//! vm.insert_state(Total(0));
//! vm.register_fn("add", |cx: &mut colibri::Ctx, points: i64| {
//!     let total = cx.state_mut::<Total>().expect("the total was inserted");
//!     total.0 += points;
//!     total.0
//! })?;
//! vm.load_source("tally.colibri", "fn main() {\n    add(3)\n    print(add(4))\n}\n")?;
//! vm.run_main()?;
//! assert_eq!(out.contents(), "7\n");
//! assert_eq!(vm.state_mut::<Total>().map(|t| t.0), Some(7));
//! # Ok(())
//! # }
//! ```
//!
//! What the host registered is described by an interface text (`.cbi`, [`Vm::interface_text`],
//! [`Vm::write_interface`], [`Vm::verify_interface`]) that `colibri check --interface` reads.
//! Items that reach outside the program are tagged with a [`Cap`] and callable only when the
//! host granted it ([`VmBuilder::allow`]); [`VmBuilder::instruction_budget`] bounds how long one
//! entry may run ([`Error::BudgetExhausted`]); [`Vm::find_fn`] gives a [`Callback`] that the
//! host can keep and call later.
//!
//! The VM keeps the frames of Colibri calls on the heap, so [`VmBuilder::max_call_depth`] is not
//! bounded by the thread's stack. Host functions that call back into Colibri, and the deep
//! operations on values, do use Rust stack: see [`VmBuilder::native_stack_budget`].
#![deny(unsafe_code)]

// The code `#[colibri::export]` writes names the crate `colibri_runtime`; this makes that name
// work inside the crate too (its own tests and docs).
extern crate self as colibri_runtime;

mod buffer;
mod callback;
mod cancel;
mod cap;
mod class;
mod convert;
mod ctx;
mod engine;
mod engine_vm;
mod error;
mod func;
mod handle;
mod host;
mod iface;
mod main_thread;
mod numbuf;
mod reload;
mod render;
mod repl;
mod repl_input;
mod ringval;
mod slotval;
mod syncval;
#[doc(hidden)]
pub mod tasks;
mod types;
mod vm;

pub use buffer::{NullWriter, SharedBuffer, SyncBuffer};
pub use callback::Callback;
pub use cancel::CancelHandle;
pub use cap::{Cap, CapSet};
pub use class::{
    HostMethod, HostMethodMut, HostType, TypeBuilder, ValueBuilder, ValueMethod, ValueMethodOwned,
};
/// Exports a Rust struct, enum, `impl` block or function to Colibri (EMBEDDING §2).
///
/// * `#[colibri::export(value)]` on a struct with `pub` fields, or on an enum without
///   payloads: a Colibri `struct` or `enum`, converted by value.
/// * `#[colibri::export]` on a struct: an opaque host class ([`HostType`]).
/// * `#[colibri::export] impl Name { .. }`: its `pub fn`s become the class's methods (`&self`,
///   `&mut self`) and static functions, under their Rust names and parameter names.
/// * `#[colibri::export] fn name(..)`: register it with `name::register(&mut vm)`.
///
/// ```
/// use colibri_runtime as colibri;
///
/// #[colibri::export(value)]
/// #[derive(Clone, Copy, Debug, PartialEq)]
/// pub struct Vec2 {
///     pub x: f32,
///     pub y: f32,
/// }
///
/// #[colibri::export]
/// pub struct Ship {
///     pos: Vec2,
/// }
///
/// #[colibri::export]
/// impl Ship {
///     pub fn new(pos: Vec2) -> Ship {
///         Ship { pos }
///     }
///     pub fn push(&mut self, dx: f32, dy: f32) {
///         self.pos = Vec2 { x: self.pos.x + dx, y: self.pos.y + dy };
///     }
///     pub fn pos(&self) -> Vec2 {
///         self.pos
///     }
/// }
///
/// #[colibri::export]
/// pub fn double(n: i64) -> i64 {
///     n * 2
/// }
///
/// # fn main() -> Result<(), colibri::Error> {
/// let out = colibri::SharedBuffer::new();
/// let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
/// vm.register_type::<Ship>()?;
/// double::register(&mut vm)?;
/// vm.load_source(
///     "a.colibri",
///     "fn main() {\n    let s = Ship.new(Vec2 { x: 1.0, y: 2.0 })\n    s.push(dx: 0.5, dy: 0.5)\n    print(s.pos())\n    print(double(21))\n}\n",
/// )?;
/// vm.run_main()?;
/// assert_eq!(out.contents(), "Vec2 { x: 1.5, y: 2.5 }\n42\n");
/// # Ok(())
/// # }
/// ```
///
/// Every field of a `value` struct must be `pub`:
///
/// ```compile_fail
/// use colibri_runtime as colibri;
///
/// #[colibri::export(value)]
/// #[derive(Clone, Copy)]
/// pub struct Hidden {
///     pub x: f32,
///     y: f32,
/// }
/// ```
/// A `value` type crosses by copy, so an exported method of it cannot take `&mut self` (the
/// build fails with a message that says so):
///
/// ```compile_fail,E0080
/// use colibri_runtime as colibri;
///
/// #[colibri::export(value)]
/// #[derive(Clone, Copy)]
/// pub struct Counter {
///     pub n: i64,
/// }
///
/// #[colibri::export]
/// impl Counter {
///     pub fn bump(&mut self) {
///         self.n += 1;
///     }
/// }
///
/// fn main() {
///     let mut vm = colibri::Vm::new();
///     vm.register_value_methods::<Counter>().unwrap();
/// }
/// ```
///
/// `#[colibri::module]` goes at the crate root, where a runner finds `__colibri_binding`:
///
/// ```compile_fail
/// use colibri_runtime as colibri;
///
/// mod inner {
///     use super::colibri;
///     #[colibri::module]
///     pub fn physics(m: &mut colibri::Module<'_>) -> Result<(), colibri::Error> {
///         Ok(())
///     }
/// }
/// ```
///
/// `#[colibri::export(realtime)]` on a function, and `#[colibri(realtime)]` on a method of an
/// exported host class, mark what `@realtime` code may call (the mark of
/// [`Registration::realtime`] and `@realtime` in an interface file). The build refuses a
/// signature that code could not call: numbers, bools, buffers, views and host objects go in
/// (`Handle<T>`, `&T`, `&mut T`), and nothing, a number, a bool, a view or a `Handle` comes out.
///
/// ```
/// use colibri_runtime as colibri;
///
/// #[colibri::export]
/// pub struct Meter {
///     level: f64,
/// }
///
/// #[colibri::export]
/// impl Meter {
///     #[colibri(realtime)]
///     pub fn level(&self) -> f64 {
///         self.level
///     }
/// }
///
/// #[colibri::export(realtime)]
/// pub fn mix(a: f64, b: f64, wet: f64) -> f64 {
///     a + (b - a) * wet
/// }
/// # fn main() {}
/// ```
///
/// A `String` is made by the call, so it is refused where it is written:
///
/// ```compile_fail,E0277
/// use colibri_runtime as colibri;
///
/// #[colibri::export(realtime)]
/// pub fn label(text: String) -> f64 {
///     text.len() as f64
/// }
/// # fn main() {}
/// ```
///
/// So is a list in the result, a `Result`, and a host object by value (a fresh object):
///
/// ```compile_fail,E0277
/// use colibri_runtime as colibri;
///
/// #[colibri::export(realtime)]
/// pub fn levels() -> Vec<f64> {
///     Vec::new()
/// }
/// # fn main() {}
/// ```
///
/// ```compile_fail,E0277
/// use colibri_runtime as colibri;
///
/// #[colibri::export]
/// pub struct Meter;
///
/// #[colibri::export]
/// impl Meter {
///     #[colibri(realtime)]
///     pub fn new() -> Meter {
///         Meter
///     }
/// }
/// # fn main() {}
/// ```
///
/// A method refuses a parameter that is not a number, a bool, a view or a host object as well:
///
/// ```compile_fail,E0277
/// use colibri_runtime as colibri;
///
/// #[colibri::export]
/// pub struct Meter;
///
/// #[colibri::export]
/// impl Meter {
///     #[colibri(realtime)]
///     pub fn rename(&mut self, text: &str) {}
/// }
/// # fn main() {}
/// ```
///
/// A realtime function takes no `Ctx` (through it a call could make objects, call into the
/// script or wait), so it fails with a panic rather than an `Err`:
///
/// ```compile_fail
/// use colibri_runtime as colibri;
///
/// #[colibri::export(realtime)]
/// pub fn checked(cx: &mut colibri::Ctx<'_>, x: f64) -> f64 {
///     if x < 0.0 {
///         cx.raise("negative");
///     }
///     x
/// }
/// # fn main() {}
/// ```
///
/// A method is marked on its own, not through the `impl` block, and not on a value type:
///
/// ```compile_fail
/// use colibri_runtime as colibri;
///
/// #[colibri::export]
/// pub struct Meter;
///
/// #[colibri::export(realtime)]
/// impl Meter {
///     pub fn level(&self) -> f64 {
///         0.0
///     }
/// }
/// # fn main() {}
/// ```
///
/// ```compile_fail,E0080
/// use colibri_runtime as colibri;
///
/// #[colibri::export(value)]
/// #[derive(Clone, Copy)]
/// pub struct Gain {
///     pub db: f64,
/// }
///
/// #[colibri::export]
/// impl Gain {
///     #[colibri(realtime)]
///     pub fn linear(&self) -> f64 {
///         self.db
///     }
/// }
///
/// fn main() {
///     let mut vm = colibri::Vm::new();
///     vm.register_value_methods::<Gain>().unwrap();
/// }
/// ```
pub use colibri_bind::{export, module};
/// The checked program, for the audit of `@realtime` calls (not part of the embedding interface).
#[doc(hidden)]
pub use colibri_check::hir::Program;
pub use colibri_check::package::{
    AssetPatterns, Build, GitSpec, Manifest, RustDependency, RustSource, asset_path_problem,
    parse_manifest,
};
pub use colibri_check::package::{
    BuildCfg, COMPLETE_MARKER, DiskFs, Entry, MemoryFs, Recorded, RecordingFs, SourceFs, WEB_OS,
    WEB_UNAVAILABLE_STD, cache_root, checkout_dir, feature_name_problem,
};
/// Git dependencies and `colibri.lock`: what the command line tool does before it loads a
/// program (the loader itself never uses the network).
pub use colibri_check::package::{
    HOME_VAR as COLIBRI_HOME_VAR, LOCK_FILE, MANIFEST_FILE, SyncOptions, SyncReport, Update,
    sync as sync_dependencies,
};
pub use colibri_check::package::{is_package_name, not_a_script, not_a_script_plainly};
/// The `@realtime` pass: its forms, refusals and the report `colibri check --realtime-report` prints.
pub use colibri_check::realtime;
pub use colibri_core::clock::{Clock, SystemClock};
pub use colibri_core::external::CancelToken;
#[doc(hidden)]
pub use colibri_core::external::Completer;
pub use colibri_core::leaks::Leak;
pub use colibri_core::mem::CountingAlloc;
pub use colibri_core::ordered::{prime_table_seed, set_table_seed};
/// The ends of a [`Ring`], the guard that holds one ([`Ring::hold_end`]) and the refusal of a
/// call on a held end.
pub use colibri_core::sync::{RingBusy, RingEnd, RingEndHold};
/// The refusals of [`BufferSlot`]'s calls.
pub use colibri_core::sync::{SlotBusy, SlotError};
pub use colibri_syntax::{Diagnostic, Severity, SourceMap, Span};
#[doc(hidden)]
pub use colibri_vm::{
    NATIVE_AVAILABLE, NativeMode, NativeStats, Profile, ProfileSample, ProfileWeight, RcLine,
    RcProfile, RtCall, RtHooks, RtResult, native_totals,
};
#[doc(hidden)]
pub use convert::ArgBuf;
pub use convert::{
    Args, Bytes, FromColibri, IntoColibri, Never, SendOutcome, StrChannel, TypedError, Value,
    ValueKind, WeakStrChannel,
};
#[doc(hidden)]
pub use ctx::Incomplete;
pub use ctx::{Caller, Ctx, Cx, raised_message};
pub use numbuf::{BufferError, NumBuffer, Sample, Slice, SliceMut};
pub use ringval::Ring;
pub use slotval::BufferSlot;
pub use syncval::{Atomic, AtomicScalar, ParamValues};
/// The default of [`VmBuilder::native_stack_budget`]: 1 MiB.
pub const DEFAULT_NATIVE_STACK_BUDGET: usize = colibri_vm::DEFAULT_NATIVE_STACK_BUDGET;
pub use error::{Error, Location, Report, StackFrame};
pub use func::Fn;
pub use handle::{Handle, Ref, RefMut};
pub use host::{HostFault, HostFn, Plain, RawHostFn, Registration, WithCtx};
pub use iface::{DefaultValue, Interface};
pub use main_thread::{MainThread, MainThreadWork, main_thread};
pub use reload::{ReloadOptions, ReloadOutcome};
pub use render::{render_diagnostic, render_diagnostics};
pub use repl::{Repl, ReplError, ReplErrorKind, ReplOutput, ReplValue};
pub use types::{EnumVariantDesc, SigDesc, TypeDesc, TypeRegistry, VariantPayloadDesc};
#[cfg(feature = "activate")]
pub use vm::{
    ActivateError, ActivateReason, Activation, ActivationPlan, ActivationStats, HashMismatch,
    ParamPlan, PlanError, ProgramId, RtShim, ShimTy, SlotLatch, check_handle_param, plan_of,
    program_id,
};
pub use vm::{
    DEFAULT_MAX_BACKGROUND_OPERATIONS, DEFAULT_MAX_CALL_DEPTH, Failed, HostModule, LoopWaker,
    MainLoop, MainLoopError, Module, Quiescence, RemoteLoop, SessionCheck, SessionError, Step,
    TestInfo, Vm, VmBuilder,
};
#[cfg(feature = "activate")]
pub use vm::{QuiesceError, QuiesceReport};

/// Initialises, now and on this thread, the process-wide state that the engine otherwise builds
/// lazily on whichever thread first needs it:
///
/// * the seed of the hash of `Map` and `Set` ([`prime_table_seed`]): operating-system randomness,
///   a system call, read by the first table of the process;
/// * the layout probe of the native tier (`NATIVE_AVAILABLE` builds only), read by the first
///   native compile;
/// * the parsed prelude and the checker's default values, built by the first load.
///
/// A host that runs a `Vm` on a thread where a first touch must not happen (a real-time audio
/// thread) calls this once while it sets up, so that none of it falls on that thread. It is
/// idempotent, cheap after the first call, and does not change any seed that is set. It does not
/// build the thread-local state of the engine: that is `const`-initialised and needs no priming
/// (see the thread-local list in `crates/colibri-runtime/tests/thread_local_lint.rs`).
pub fn prime_process_globals() {
    colibri_core::ordered::prime_table_seed();
    colibri_check::prime_globals();
    colibri_vm::prime_native_layout();
}

/// The debugger interface (L10), hidden until it has settled: what `colibri debug` builds on,
/// and what an embedder will use to debug scripts inside its own process. See
/// [`Vm::set_debugger`].
#[doc(hidden)]
pub mod debug {
    pub use colibri_syntax::FileId;
    pub use colibri_vm::debug::{
        BreakpointInfo, BreakpointSpec, DEBUG_SLICE, DebugFiber, DebugFrame, DebugScope, DebugVar,
        DebugView, Debugger, HitCondition, PauseHandle, Resume, StepKind, Stop,
    };
}

/// The type descriptors of the loaded program, for host functions that work on any type
/// (serializers, DESIGN §7.5): what [`Ctx::type_args`] and [`Ctx::type_defs`] return.
pub mod reflect {
    pub use colibri_check::hir::{FieldDef, FnId, GlobalId, TypeDef, TypeDefKind, VariantDef};
    pub use colibri_check::types::{
        ERROR_TYPE, IntTy, OPTION_TYPE, RESULT_TYPE, Ty, TypeId, VARIANT_NONE, VARIANT_SOME,
    };
}

use std::path::Path;

/// What `#[colibri::export]` expands to. Not part of the API: the names may change with the
/// VM, which is why the macro only goes through this module (EMBEDDING §0 C).
#[doc(hidden)]
pub mod __private {
    pub use crate::class::{
        ExportBuilder, ExportReceiver, ExportTarget, ExportedMethods, HostType, TypeBuilder,
        host_borrow_mut, host_borrow_shared, value_borrow_mut, value_borrow_shared,
    };
    pub use crate::convert::{FromColibri, IntoColibri, Value};
    pub use crate::ctx::Cx;
    pub use crate::error::Error;
    pub use crate::handle::{
        MutParam, RealtimeParam, RealtimeResult, RefParam, realtime_param, realtime_result,
    };
    pub use crate::host::HostFault;
    pub use crate::iface::DefaultValue;
    pub use crate::types::{EnumVariantDesc, TypeDesc, TypeRegistry, VariantPayloadDesc};

    use crate::{HostFn, HostModule, Registration, Vm};

    /// Runs the registration function `f` of the binding `rust_name` under the import name
    /// `name`: claims the name (a second registration is an error), catches a panic of `f`
    /// as an `Error::Registration` that names the binding, and gives the name back when the
    /// registration failed, so that a retry reports its own error.
    pub fn run_binding(
        vm: &mut Vm,
        rust_name: &str,
        name: &str,
        f: impl FnOnce(&mut HostModule<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        vm.claim_binding(name)?;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut module = vm.module(name);
            f(&mut module)
        }));
        let result = outcome.unwrap_or_else(|payload| {
            Err(Error::Registration {
                name: name.to_string(),
                message: format!(
                    "the binding `{rust_name}` panicked while registering: {}",
                    crate::host::payload_message(payload.as_ref())
                ),
            })
        });
        if result.is_err() {
            vm.release_binding(name);
        }
        result
    }

    /// Registers an exported function into a module.
    pub fn register_exported_in<M, F: HostFn<M>, const N: usize>(
        module: &mut HostModule<'_>,
        name: &str,
        params: [&str; N],
        f: F,
    ) -> Result<(), Error> {
        module.register_fn_named(name, params, f).map(|_| ())
    }

    /// Registers an exported function into a module with its doc comment.
    pub fn register_exported_in_doc<M, F: HostFn<M>, const N: usize>(
        module: &mut HostModule<'_>,
        name: &str,
        params: [&str; N],
        f: F,
        doc: &str,
    ) -> Result<(), Error> {
        module.register_fn_named(name, params, f).map(|r| {
            let _ = r.doc(doc);
        })
    }

    /// Registers an exported function into a module, with its doc comment when it has one, and
    /// marks it realtime when `realtime` (`#[colibri::export(realtime)]`).
    pub fn register_exported_in_marked<M, F: HostFn<M>, const N: usize>(
        module: &mut HostModule<'_>,
        name: &str,
        params: [&str; N],
        f: F,
        doc: Option<&str>,
        realtime: bool,
    ) -> Result<(), Error> {
        module.register_fn_named(name, params, f).map(|r| {
            let r = match doc {
                Some(doc) => r.doc(doc),
                None => r,
            };
            if realtime {
                let _ = r.realtime();
            }
        })
    }

    /// The `i`th field of a struct value, or the error that says what was wrong.
    pub fn field(value: &Value, i: usize, type_name: &str) -> Result<Value, Error> {
        value.field(i).ok_or_else(|| {
            Error::Convert(format!(
                "expected a `{type_name}` struct with a field at position {i}"
            ))
        })
    }

    /// Constructs an enum value with optional payload values in declaration order.
    pub fn make_enum_val(
        cx: &Cx<'_>,
        rust: std::any::TypeId,
        name: &str,
        variant: u32,
        payload: Vec<Value>,
    ) -> Value {
        cx.new_variant_payload_of(rust, name, variant, payload)
    }

    /// Verifies that an enum value has the expected payload field count.
    pub fn check_enum_arity(
        value: &Value,
        expected: usize,
        type_name: &str,
        variant_name: &str,
    ) -> Result<(), Error> {
        match value.variant_payload_len() {
            Some(got) if got == expected => Ok(()),
            Some(got) => Err(Error::Convert(format!(
                "expected `{type_name}.{variant_name}` with {expected} field(s), got {got}"
            ))),
            None => Err(Error::Convert(format!(
                "expected a `{type_name}` enum value"
            ))),
        }
    }

    /// The `i`th payload field of an enum value, or the error that says what was wrong.
    pub fn enum_field(
        value: &Value,
        i: usize,
        type_name: &str,
        variant_name: &str,
    ) -> Result<Value, Error> {
        value.variant_field(i).ok_or_else(|| {
            Error::Convert(format!(
                "expected `{type_name}.{variant_name}` with a payload field at position {i}"
            ))
        })
    }

    /// Registers an exported function with its parameter names.
    pub fn register_exported<'a, M, F: HostFn<M>, const N: usize>(
        vm: &'a mut Vm,
        name: &str,
        params: [&str; N],
        f: F,
    ) -> Result<Registration<'a>, Error> {
        vm.register_fn_named(name, params, f)
    }
}

/// What checking a source needs besides the source: the host interfaces it may use and the
/// capabilities the host grants (the defaults are no interface and no capability, which is
/// also what [`check_source`] uses).
#[derive(Clone, Debug)]
pub struct CheckConfig {
    /// How much native stack checking may use (see [`VmBuilder::native_stack_budget`]).
    pub stack_budget: usize,
    /// Interface (`.cbi`) files describing what the host provides, as `colibri check
    /// --interface engine.cbi` reads them.
    pub interfaces: Vec<Interface>,
    pub caps: CapSet,
    /// What `@when` conditions are decided with (see [`VmBuilder::build_cfg`]).
    pub cfg: BuildCfg,
    /// Standard modules written in Colibri that `import` may name (`colibri_std::sources()`).
    pub sources: Vec<SourceModule>,
}

/// A standard library module written in Colibri, embedded in the toolchain: `import name` and
/// `import std.name` read `text` as the module `std.name` (its file is virtual:
/// `<std>/name.colibri`). Unlike a host module it has no interface (`.cbi`) text.
#[derive(Clone, Copy, Debug)]
pub struct SourceModule {
    pub name: &'static str,
    pub text: &'static str,
}

impl Default for CheckConfig {
    fn default() -> Self {
        CheckConfig {
            stack_budget: DEFAULT_NATIVE_STACK_BUDGET,
            interfaces: Vec::new(),
            caps: CapSet::none(),
            cfg: BuildCfg::default(),
            sources: Vec::new(),
        }
    }
}

/// Parses and checks `source` without running it. Warnings and errors are in the report.
pub fn check_source(name: &str, source: &str) -> Report {
    check_source_with(name, source, &CheckConfig::default())
}

/// Like [`check_source`], with the native stack budget of [`VmBuilder::native_stack_budget`]:
/// how deeply nested an expression may be before it is rejected rather than overflowing the
/// Rust stack.
pub fn check_source_with_stack_budget(name: &str, source: &str, budget: usize) -> Report {
    let config = CheckConfig {
        stack_budget: budget,
        ..CheckConfig::default()
    };
    check_source_with(name, source, &config)
}

/// Like [`check_source`], against the host interfaces and capabilities of `config`.
pub fn check_source_with(name: &str, source: &str, config: &CheckConfig) -> Report {
    check_sources_with(&[(name, source)], config)
}

/// Checks a program given as text without running it: `(path, text)` pairs as in
/// [`Vm::load_sources`] (the first is the entry, and its folder the root of `import`s).
pub fn check_sources_with(files: &[(&str, &str)], config: &CheckConfig) -> Report {
    let Some((entry, _)) = files.first() else {
        return Report {
            sources: SourceMap::new(),
            diagnostics: Vec::new(),
            realtime: None,
        };
    };
    let mut fs = MemoryFs::new();
    for (path, text) in files {
        fs.insert(path, *text);
    }
    check_entry(&fs, Entry::File(Path::new(entry)), config, false).unwrap_or_else(|e| {
        // Unreachable for files in memory except an unusable entry name; say so in a report.
        let mut sources = SourceMap::new();
        let file = sources.add_file(entry.to_string(), String::new());
        Report {
            sources,
            diagnostics: vec![Diagnostic::error(e.to_string(), Span::new(file, 0, 0))],
            realtime: None,
        }
    })
}

fn check_entry(
    fs: &dyn SourceFs,
    entry: Entry<'_>,
    config: &CheckConfig,
    all_modules: bool,
) -> Result<Report, Error> {
    check_entry_lazy(fs, entry, config, all_modules, &[], &mut |_| None)
}

/// Asks for the interface of every lazy module that an interface in `env` says it uses and
/// that is not there yet.
fn ask_lazy_uses<'a>(
    env: &mut colibri_check::HostEnv,
    lazy_names: &'a [String],
    asked: &mut Vec<&'a str>,
    interface: &mut dyn FnMut(&str) -> Option<Interface>,
) {
    while let Some(name) = env
        .missing_uses()
        .into_iter()
        .map(|(_, used)| used)
        .find_map(|used| {
            lazy_names
                .iter()
                .find(|n| **n == used && !asked.contains(&n.as_str()))
        })
    {
        asked.push(name);
        match interface(name) {
            Some(found) => env.merge(found.env),
            None => break,
        }
    }
}

/// A `[rust-dependencies]` entry of one package of a program.
#[derive(Clone, Debug)]
pub struct ProjectBinding {
    pub dep: RustDependency,
    /// The folder of the manifest that declares it (a path source is relative to it).
    pub dir: std::path::PathBuf,
    /// Where its `<key>.cbi` is (it may not exist yet).
    pub interface: std::path::PathBuf,
    /// Declared by a git package: its folder is a checkout in the cache, which is not written to.
    pub from_git: bool,
}

/// Every Rust binding the program at `entry` declares, the root's and each dependency's, for the
/// tool that builds the project runner. The program is only loaded, not checked, and a missing
/// `.cbi` is no problem here (the runner makes it). A git dependency that declares bindings
/// without the root's `allow-rust` is refused with the loader's message: nothing of it may be
/// built.
pub fn project_bindings(
    fs: &dyn SourceFs,
    entry: Entry<'_>,
    cfg: BuildCfg,
    host_modules: &[String],
) -> Result<Vec<ProjectBinding>, String> {
    let mut sources = SourceMap::new();
    let options = colibri_check::package::LoadOptions {
        cfg,
        ..colibri_check::package::LoadOptions::default()
    };
    let loaded = colibri_check::package::load_with(fs, &mut sources, entry, host_modules, options)
        .map_err(|e| format!("{}: {}", e.path, e.message))?;
    if let Some(b) = loaded.rust_bindings.iter().find(|b| !b.allowed) {
        return Err(format!(
            "the git dependency in `{}` declares the Rust dependency `{}` (it may build Rust code), and the root package has not allowed it\n  add its name to `allow-rust = [..]` in the `[package]` table of the root `colibri.toml`",
            b.interface
                .parent()
                .map_or(String::new(), |d| d.display().to_string()),
            b.key
        ));
    }
    let mut out = Vec::new();
    for binding in &loaded.rust_bindings {
        let Some(dir) = binding.interface.parent() else {
            continue;
        };
        let manifest_path = dir.join(MANIFEST_FILE);
        let text = fs
            .read(&manifest_path)
            .map_err(|e| format!("{}: {e}", manifest_path.display()))?;
        let manifest = parse_manifest(colibri_syntax::FileId(0), &text).map_err(|errors| {
            format!(
                "{} is not valid: {}",
                manifest_path.display(),
                errors.first().map_or(String::new(), |d| d.message.clone())
            )
        })?;
        if let Some(dep) = manifest
            .rust_dependencies
            .into_iter()
            .find(|d| d.name == binding.key)
        {
            out.push(ProjectBinding {
                dep,
                dir: dir.to_path_buf(),
                interface: binding.interface.clone(),
                from_git: binding.from_git,
            });
        }
    }
    Ok(out)
}

/// Whether the package in `dir` or any package it depends on declares Rust bindings, from the
/// manifests alone (no source file is read): what `colibri run` asks before it knows whether to
/// hand over to a project runner.
pub fn declares_rust_bindings(
    fs: &dyn SourceFs,
    dir: &Path,
    cfg: BuildCfg,
) -> Result<bool, String> {
    colibri_check::package::declares_rust_bindings(fs, dir, cfg)
        .map_err(|e| format!("{}: {}", e.path, e.message))
}

/// [`check_entry`] where the standard modules `lazy_names` are known by name only: the
/// interface of one is asked from `interface` when the program imports it.
fn check_entry_lazy(
    fs: &dyn SourceFs,
    entry: Entry<'_>,
    config: &CheckConfig,
    all_modules: bool,
    lazy_names: &[String],
    interface: &mut dyn FnMut(&str) -> Option<Interface>,
) -> Result<Report, Error> {
    check_entry_program(fs, entry, config, all_modules, lazy_names, interface).map(|(r, _)| r)
}

/// [`check_entry_lazy`] that also returns the checked program (`None` when there are errors).
fn check_entry_program(
    fs: &dyn SourceFs,
    entry: Entry<'_>,
    config: &CheckConfig,
    all_modules: bool,
    lazy_names: &[String],
    interface: &mut dyn FnMut(&str) -> Option<Interface>,
) -> Result<(Report, Option<colibri_check::hir::Program>), Error> {
    let mut env = colibri_check::HostEnv::new();
    for interface in &config.interfaces {
        env.merge(interface.env.clone());
    }
    // An interface that names the types of a lazy standard module (`uses = ["std.json"]`)
    // gets that module's interface asked for here: the host has it, the user cannot pass it.
    let mut asked: Vec<&str> = Vec::new();
    ask_lazy_uses(&mut env, lazy_names, &mut asked, interface);
    // An interface that names the types of another module is checked with that module's
    // interface, which has to be given too.
    if let Some((module, used)) = env.missing_uses().into_iter().next() {
        let path = config
            .interfaces
            .iter()
            .find(|i| i.env.module_names().contains(&module))
            .map_or(module.clone(), |i| i.path().to_string());
        return Err(Error::Interface {
            path,
            message: format!(
                "the module `{module}` names types of the module `{used}`, whose interface file was not given: pass it too (`--interface`)"
            ),
        });
    }
    for cap in config.caps.iter() {
        env.grant(cap.name());
    }
    env.set_web(config.cfg.os == colibri_check::package::WEB_OS);
    let options = colibri_check::package::LoadOptions {
        all_modules,
        cfg: config.cfg.clone(),
        std_sources: config
            .sources
            .iter()
            .map(|s| {
                (
                    format!("{}{}", colibri_check::host::STD_PREFIX, s.name),
                    s.text,
                )
            })
            .collect(),
        enclosing_package: false,
    };
    // One load: the loader knows every package's `[rust-dependencies]` before it resolves an
    // import, and treats a key whose `<key>.cbi` exists as a host module of the package that
    // declares it. The interfaces are read afterwards, through `fs` (nothing calls cargo).
    let mut names = env.named_modules();
    names.extend(lazy_names.iter().cloned());
    let mut sources = SourceMap::new();
    let loaded = colibri_check::package::load_with(fs, &mut sources, entry, &names, options)
        .map_err(|e| Error::Io {
            path: e.path,
            message: e.message,
        })?;
    let mut binding_problems: Vec<colibri_syntax::Diagnostic> = Vec::new();
    let mut malformed: Vec<String> = Vec::new();
    for b in &loaded.rust_bindings {
        if !fs.is_file(&b.interface) {
            continue;
        }
        let path = b.interface.display().to_string();
        let read = fs
            .read(&b.interface)
            .map_err(|message| Error::Io {
                path: path.clone(),
                message,
            })
            .and_then(|text| Interface::from_text(&path, &text));
        match read {
            Ok(found) => env.merge(found.env),
            Err(e) => {
                malformed.push(b.key.clone());
                binding_problems.push(
                    colibri_syntax::Diagnostic::error(
                        format!("`{}.cbi` is not a valid interface: {e}", b.key),
                        b.span,
                    )
                    .with_hint("regenerate it with `colibri bindings`"),
                );
            }
        }
    }
    // The interfaces just merged are granted what the others were.
    for cap in config.caps.iter() {
        env.grant(cap.name());
    }
    env.set_web(config.cfg.os == colibri_check::package::WEB_OS);
    for meta in &loaded.metas {
        for target in meta.imports.values() {
            if let colibri_check::package::ImportTarget::Host(name) = target
                && lazy_names.contains(name)
                && !asked.contains(&name.as_str())
            {
                asked.push(name);
                if let Some(found) = interface(name) {
                    env.merge(found.env);
                }
            }
        }
    }
    // An interface just asked for may name the types of another lazy module (`toml` names
    // `json.Value`): that one is asked for too, though the program does not import it.
    ask_lazy_uses(&mut env, lazy_names, &mut asked, interface);
    let mut diagnostics = loaded.diagnostics.clone();
    // Each problem with a binding interface is one error: checking stops after it.
    let mut binding_error = !binding_problems.is_empty();
    diagnostics.extend(binding_problems);
    // A binding interface that names the types of a module nobody provides.
    for (module, used) in env.missing_uses() {
        if let Some(b) = loaded.rust_bindings.iter().find(|b| b.key == module) {
            binding_error = true;
            diagnostics.push(
                colibri_syntax::Diagnostic::error(
                    format!(
                        "the interface of the Rust binding `{module}` names types of the module `{used}`, which is not available"
                    ),
                    b.span,
                )
                .with_hint("a binding may use the standard library's modules only"),
            );
        }
    }
    // A binding interface whose header names another module is no use under its key.
    let described = env.module_names();
    for b in &loaded.rust_bindings {
        if fs.is_file(&b.interface) && !malformed.contains(&b.key) && !described.contains(&b.key) {
            binding_error = true;
            diagnostics.push(
                colibri_syntax::Diagnostic::error(
                    format!("`{}.cbi` does not describe the module `{}`", b.key, b.key),
                    b.span,
                )
                .with_hint(format!(
                    "its `@interface` header must say `module = \"{}\"`",
                    b.key
                )),
            );
        }
    }
    // A tree with syntax errors would only produce follow-on errors.
    let mut realtime = None;
    let mut program = None;
    if !loaded.has_errors() && !binding_error {
        // The loader's own warnings (an unknown `allow-ffi` name) stay.
        let checked = colibri_check::check_modules(
            &loaded.inputs(),
            &loaded.packages,
            &env,
            config.stack_budget,
        );
        diagnostics.extend(checked.diagnostics);
        realtime = checked.realtime;
        program = checked.program;
    }
    Ok((
        Report {
            sources,
            diagnostics,
            realtime,
        },
        program,
    ))
}

/// Like [`check_path_with`] (and with `all_modules`, [`check_package_all_with`]) for a host
/// whose interfaces are many and mostly unused, such as the standard library: `lazy_names`
/// (`std.math`, ...) are known by name, and `interface(name)` is called, once, only for those
/// the program imports. The diagnostics are the same as with all the interfaces in `config`.
pub fn check_path_lazy(
    path: impl AsRef<Path>,
    config: &CheckConfig,
    all_modules: bool,
    lazy_names: &[String],
    interface: &mut dyn FnMut(&str) -> Option<Interface>,
) -> Result<Report, Error> {
    check_path_lazy_on(&DiskFs, path, config, all_modules, lazy_names, interface)
}

/// [`check_path_lazy`] reading through `fs` instead of the disk (`path` still says whether the
/// entry is a folder by looking at the disk): a tool that wants to know which files a program
/// reads wraps the disk in a [`RecordingFs`].
pub fn check_path_lazy_on(
    fs: &dyn SourceFs,
    path: impl AsRef<Path>,
    config: &CheckConfig,
    all_modules: bool,
    lazy_names: &[String],
    interface: &mut dyn FnMut(&str) -> Option<Interface>,
) -> Result<Report, Error> {
    let path = path.as_ref();
    let entry = if path.is_dir() {
        Entry::Package(path)
    } else {
        Entry::File(path)
    };
    let all_modules = all_modules && path.is_dir();
    check_entry_lazy(fs, entry, config, all_modules, lazy_names, interface)
}

/// [`check_path_lazy_on`] that also gives the checked program (`None` when the report has
/// errors): for the tools that compile it (`colibri build-rt`, the ahead-of-time build of
/// `@realtime` code), which must not run the program's initialisers. Nothing in the program runs.
#[doc(hidden)]
pub fn check_program_lazy_on(
    fs: &dyn SourceFs,
    path: impl AsRef<Path>,
    config: &CheckConfig,
    lazy_names: &[String],
    interface: &mut dyn FnMut(&str) -> Option<Interface>,
) -> Result<(Report, Option<colibri_check::hir::Program>), Error> {
    let path = path.as_ref();
    let entry = if path.is_dir() {
        Entry::Package(path)
    } else {
        Entry::File(path)
    };
    check_entry_program(fs, entry, config, false, lazy_names, interface)
}

/// Like [`check_source`], reading the source from a file. The file's folder is its implicit
/// package: what it `import`s is read from there and checked with it (see [`Vm::load_file`]).
pub fn check_file(path: impl AsRef<Path>) -> Result<Report, Error> {
    check_file_with(path, &CheckConfig::default())
}

/// Like [`check_source_with_stack_budget`], reading the source from a file.
pub fn check_file_with_stack_budget(
    path: impl AsRef<Path>,
    budget: usize,
) -> Result<Report, Error> {
    let config = CheckConfig {
        stack_budget: budget,
        ..CheckConfig::default()
    };
    check_file_with(path, &config)
}

/// Like [`check_source_with`], reading the source from a file.
pub fn check_file_with(path: impl AsRef<Path>, config: &CheckConfig) -> Result<Report, Error> {
    check_entry(&DiskFs, Entry::File(path.as_ref()), config, false)
}

/// Checks the package in folder `dir` (its `colibri.toml` and everything its `main.colibri`
/// imports) without running it; see [`Vm::load_package`].
pub fn check_package_with(dir: impl AsRef<Path>, config: &CheckConfig) -> Result<Report, Error> {
    check_entry(&DiskFs, Entry::Package(dir.as_ref()), config, false)
}

/// Like [`check_package_with`], and also checks every `.colibri` file under the package root,
/// including modules `main.colibri` does not import (see [`Vm::load_tests`]).
pub fn check_package_all_with(
    dir: impl AsRef<Path>,
    config: &CheckConfig,
) -> Result<Report, Error> {
    check_entry(&DiskFs, Entry::Package(dir.as_ref()), config, true)
}

/// [`check_package_with`] for a folder, [`check_file_with`] for anything else: what `colibri
/// check <path>` does.
pub fn check_path_with(path: impl AsRef<Path>, config: &CheckConfig) -> Result<Report, Error> {
    let path = path.as_ref();
    if path.is_dir() {
        check_package_with(path, config)
    } else {
        check_file_with(path, config)
    }
}
