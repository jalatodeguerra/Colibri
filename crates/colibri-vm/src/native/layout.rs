//! The layout of `Value` that native code relies on, and the one probe that checks it at start.
//!
//! The probe and the structs it fills live in `colibri_core::probe` (a runtime built without
//! `native` needs them too: the ahead-of-time layout contract, `colibri_core::layout`, is made
//! from the same measurements). This module is where the native tier names them: [`Layout`] is
//! what the probe found of a `Value`, [`Heap`] of objects, lists, guards and `Rc`s, and [`get`]
//! gives them, probed once per process, or `None` when the layout is not the one assumed (native
//! code is then compiled without an inline access of a value in memory, never wrong).
//!
//! The offsets and tags compiled code uses are the fields of [`Layout`], read from the probe, never
//! the constants of the contract (`colibri_core::value::layout`) directly, so that what was
//! checked is what is emitted.

pub(crate) use colibri_core::probe::{Found as Layout, FoundHeap as Heap, get, is_primed};
