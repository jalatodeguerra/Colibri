//! The Colibri bytecode virtual machine (vm-plan, phase 3).
//!
//! HIR from `colibri-check` is compiled to register bytecode ([`bytecode`], `compile`) and run
//! by a dispatch loop over a heap frame stack (`run`, `fiber`). The machine builds on
//! `colibri-core` and implements its `Engine` trait.
//!
//! The machine is the engine behind `colibri-runtime`. Hosts do not use
//! this crate directly; [`run_source`] is a small entry for tests. A construct the compiler has no
//! instruction for would compile to one that panics with "the bytecode VM does not support
//! <node> yet", which a checked program does not reach today.

// `deny`, not `forbid`: the module `unchecked` (register accesses of the dispatch loop, with the
// proof in `Chunk::verify_registers` and `Chunk::verify_control`), the five `unsafe` blocks of
// `cffi` (opening a library, calling a C function, and reads and writes of C memory, which the
// program asks for inside its own `unsafe` blocks, and which the `ffi` capability gates) and the
// module `stacks` (the native stacks of host functions that wait, vm-plan §3.2) are the only
// places that are allowed to use it, besides `native` (the machine code tier). The audit is in
// `colibri/phase7/unsafe-audit.md`.
#![deny(unsafe_code)]

#[cfg(feature = "activate")]
pub mod activate;
#[cfg(aot_tier)]
pub mod aot;
pub mod bytecode;
mod calls;
#[allow(unsafe_code)]
mod cffi;
mod chan;
mod compile;
mod coro;
#[doc(hidden)]
pub mod debug;
mod embed;
mod engine;
mod fiber;
mod heap;
mod host;
mod host_async;
mod leaf;
mod load;
mod machine;
mod mutex;
#[cfg(native_tier)]
#[allow(unsafe_code)]
mod native;
mod patterns;
mod places;
mod profile;
#[cfg(feature = "activate")]
mod quiesce;
mod rc;
mod rtguard;
mod run;
mod safepoint;
mod shared;
mod source;
#[allow(unsafe_code)]
#[cfg_attr(target_family = "wasm", path = "stacks_web.rs")]
mod stacks;
mod tasks;
#[allow(unsafe_code)]
mod unchecked;
mod unwind;

pub use compile::{CompileEnv, CompileError, compile_body};
pub use coro::FiberSlab;
pub use embed::SessionUndo;
pub use fiber::VmFiber;
pub use host::{HostClassHooks, HostFault, HostImpl};
pub use load::EntryPart;
#[cfg(feature = "activate")]
pub use quiesce::{QuiesceError, QuiesceReport};

/// Runs the probe of the layout of `Value` that the native tier relies on now, if nothing has:
/// the first native compile in the process otherwise does it, on whatever thread compiles. Returns
/// whether native code may use the layout. Without the native tier there is nothing to probe
/// and it returns `false`. Idempotent.
pub fn prime_native_layout() -> bool {
    #[cfg(native_tier)]
    {
        native::layout::get().is_some()
    }
    #[cfg(not(native_tier))]
    {
        false
    }
}

/// Whether the layout probe has run in this process ([`prime_native_layout`], or a compile).
/// Always `false` without the native tier.
#[doc(hidden)]
pub fn native_layout_is_primed() -> bool {
    #[cfg(native_tier)]
    {
        native::layout::is_primed()
    }
    #[cfg(not(native_tier))]
    {
        false
    }
}
#[cfg(not(native_tier))]
#[doc(hidden)]
pub use machine::native_totals;
pub use machine::{
    DEFAULT_NATIVE_STACK_BUDGET, Machine, NATIVE_AVAILABLE, NativeMode, NativeStats,
};
#[cfg(native_tier)]
#[doc(hidden)]
pub use native::native_totals;
pub use profile::{PROFILE_SLICE, Profile, ProfileSample, ProfileWeight};
pub use rc::{RcLine, RcProfile};
pub use rtguard::{RtCall, RtHooks, RtResult};
pub use source::{
    Options, Outcome, compile_source, run_source, run_source_native, run_source_with,
};
pub use stacks::{
    RECEIVER_EXTRA_BUDGET, SENDER_WALK_BUDGET, WALK_STACK, WalkRole, on_walk_stack,
    refuse_walk_stacks, skip_switch_headroom, walk_stacks_pooled,
};

#[cfg(test)]
mod debug_tests;
#[cfg(test)]
mod tests;
