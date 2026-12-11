//! Where user-written implementations take over from the structural defaults.
//!
//! Equality, ordering, `Show` and `clone` are implemented structurally (DESIGN §7.4), over
//! plain values, by functions that know nothing of the engine. A user `impl Eq for T`
//! (or `Ord`, `Show`, `Clone`) replaces the default for `T` wherever `T` appears, also nested
//! inside a list or a struct. Those functions therefore ask an [`Overrides`] first; the
//! engine answers by running the user's method, and [`Plain`] never overrides anything.

use std::cmp::Ordering;

use crate::ctl::Ctl;
use crate::value::Value;

/// Why a structural operation stopped early.
#[derive(Debug)]
#[doc(hidden)]
pub enum Stop {
    /// The values nest too deeply for the native stack.
    TooDeep,
    /// A `Task` handle has one owner: it cannot be copied.
    Task,
    /// A user-written method panicked.
    Ctl(Box<Ctl>),
}

/// How many nodes a walk visits between two reports to [`Overrides::visited`] (a power of two).
pub(crate) const WALK_BLOCK: u32 = 1024;

/// A walk of up to this many nodes is not charged for the remainder when it ends: the
/// instruction that started it paid for it, as before.
pub(crate) const WALK_FREE: u32 = 16;

/// An answer from a user-written method: `None` means "no implementation, use the default".
pub(crate) type Answer<T> = Option<Result<T, Stop>>;

/// The user-written implementations that replace structural defaults.
pub(crate) trait Overrides {
    fn eq(&mut self, _a: &Value, _b: &Value) -> Answer<bool> {
        None
    }
    fn cmp(&mut self, _a: &Value, _b: &Value) -> Answer<Option<Ordering>> {
        None
    }
    fn show(&mut self, _v: &Value) -> Answer<String> {
        None
    }
    fn clone_value(&mut self, _v: &Value) -> Answer<Value> {
        None
    }
    /// Whether a user-written `impl Clone` takes over for this value (without running it).
    fn has_clone(&mut self, _v: &Value) -> bool {
        false
    }
    /// A walk over a value has visited `n` more nodes: the engine charges them to the budget
    /// (which also brings the cancel and the memory safepoints), and `Err` ends the walk. Nodes
    /// are reported in blocks of [`WALK_BLOCK`], and the remainder when the walk ends, so the
    /// cost of the check is paid once for a block, not for each node. [`Plain`] charges nothing.
    fn visited(&mut self, _n: u32) -> Result<(), Stop> {
        Ok(())
    }
    /// A walk that builds text now holds `bytes` of it: asks the memory limit for as much again
    /// (the text may be copied when it grows). [`Plain`] asks nothing.
    fn reserve(&mut self, _bytes: usize) -> Result<(), Stop> {
        Ok(())
    }
    /// The message of the root of an `Error`: the user's `IntoError.message`, run on the kept
    /// value (`None`: use its `Show`).
    fn error_message(&mut self, _value: &Value, _impl_id: i64) -> Answer<String> {
        None
    }
}

/// No user-written implementations.
#[doc(hidden)]
pub struct Plain;

impl Overrides for Plain {}
