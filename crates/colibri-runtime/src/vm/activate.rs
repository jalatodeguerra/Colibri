//! Handing an object graph to compiled code, and taking it back (the realtime design's 8.3).
//!
//! [`Vm::quiesce`], [`Vm::activate`], [`Vm::activate_object`] and [`Vm::deactivate`] are behind
//! the `activate` feature (a plugin's runner turns it on; a plain program has no use for them):
//! the walk, the private frozen copies and the guard restore are `colibri_vm::activate`'s,
//! and they need no compiler. Only *compiling* the `@realtime` call graph needs the `aot` feature
//! of `colibri-vm`. A plugin's runner, built without it, activates from the object record that
//! the build linked into it ([`Vm::activate_object`]); [`Vm::activate`] takes the expectations
//! from the loaded program instead, for tests and for hosts that check a graph without a record.

pub use colibri_vm::activate::{
    ActivateError, ActivationStats, HashMismatch, ParamPlan, Plan as ActivationPlan, PlanError,
    ProgramId, Reason as ActivateReason, RtShim, ShimTy,
};
pub use colibri_vm::{QuiesceError, QuiesceReport};

use colibri_vm::activate as vm;

use colibri_core::sync::{RingBusy, RingEnd, RingEndHold};

use super::Vm;
use crate::Value;
use crate::reflect::GlobalId;

impl Vm {
    /// Drops what finished calls left in the main fiber's registers, so that nothing but the
    /// graph handed to compiled code refers to its objects (design 8.3). Call it between
    /// entries, from the thread that owns the `Vm`, after the host has dropped its own `Value`s
    /// of the graph.
    ///
    /// # Errors
    ///
    /// [`QuiesceError::EntryRunning`] when an entry is running or was started and has not ended
    /// ([`Vm::quiescence`]); [`QuiesceError::FramesLive`] when the main fiber has frames.
    pub fn quiesce(&mut self) -> Result<QuiesceReport, QuiesceError> {
        if self.quiescence().entry_running {
            return Err(QuiesceError::EntryRunning);
        }
        self.engine.quiesce()
    }
}

/// What [`Activation::latch_slots`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlotLatch {
    /// The slots that installed a newly published buffer.
    pub swapped: usize,
    /// The slots skipped because another thread was on their audio side.
    pub busy: usize,
}

/// A graph that compiled code may run on: what [`Vm::activate`] returns and
/// [`Vm::deactivate`] takes back. Dropping it without `deactivate` leaks the graph (it is
/// never freed on a thread that does not own it).
pub struct Activation(vm::Activation);

impl Activation {
    /// The root object's address, for the compiled entry; `None` after a fault.
    pub fn root_addr(&self) -> Option<usize> {
        self.0.root_addr()
    }

    /// The key of the root's class in an object's entry table: an entry whose `key` equals it is
    /// compiled code for this root (a build's `--implements` gives each implementing class's
    /// entries the class's type number as their key). A runner selects the entries of the
    /// class `make` returned with it, never by guessing from the table.
    pub fn entry_key(&self) -> u64 {
        u64::from(self.0.root_type().0)
    }

    /// What the walk visited and copied.
    pub fn stats(&self) -> ActivationStats {
        self.0.stats()
    }

    /// Records that compiled code faulted: the graph may be half-written, so
    /// [`Activation::root_addr`] stops handing it out.
    pub fn mark_faulted(&mut self) {
        self.0.mark_faulted();
    }

    /// Whether [`Activation::mark_faulted`] was called.
    pub fn is_faulted(&self) -> bool {
        self.0.is_faulted()
    }

    /// Puts the guard words back as they were at activation (after a fault).
    pub fn restore_guards(&self) {
        self.0.restore_guards();
    }

    /// How many `BufferSlot`s the walk met in the graph (each once, however many fields hold it).
    /// The activation holds the audio side of each until [`Vm::deactivate`]: the interpreter's
    /// `latch`, `current` and `swapped` on any copy of the handle outside the graph (a module
    /// global that kept one, say) fail "busy" instead of racing compiled code, and so does
    /// [`BufferSlot::latch`](crate::BufferSlot::latch) of the host's own copy; the host
    /// latches through [`Activation::latch_slots`]. `publish` and `collect` are not affected. A
    /// slot that another live activation holds refuses this one ([`ActivateReason::SlotInUse`]):
    /// two live activations never share a slot (the same reason is given, and may be transient,
    /// when a call on the slot is in progress on another thread at that moment).
    /// A token dropped without `deactivate` leaves the sides held (the graph is leaked).
    pub fn slot_count(&self) -> usize {
        self.0.slots().len()
    }

    /// The audio side's latch of every `BufferSlot` of the graph: each takes the buffer the host
    /// published last, if any (design 8.3: "the audio side latches at every block"). Call it
    /// before each call of an entry, from the thread that runs the entries.
    ///
    /// It allocates and frees nothing and does not block (a flag per slot, no lock), so it is
    /// fit for an audio thread. Thread rules: it must not run while compiled code is running on
    /// the graph (a latch gives the previous buffer back, and code that holds a view of it
    /// would read freed memory once the host collects it), so call it between entries on the
    /// thread that calls them, never from another thread. The host side
    /// ([`BufferSlot::publish`](crate::BufferSlot::publish) and `collect`) may run on any
    /// other thread at the same time. A slot another thread is latching at that moment is
    /// skipped and counted in [`SlotLatch::busy`] (only another call of this method can be on
    /// it: the activation holds the side against everything else). Not valid after
    /// [`Vm::deactivate`].
    ///
    /// # Safety
    ///
    /// The caller is the audio side of the graph: no compiled code runs on the graph while this
    /// call does (call it between entries, on the thread that calls them, or on one ordered
    /// with it). A latch gives the previous buffer back, which the main side may then free, so
    /// code that still reads it in place would read freed memory.
    #[allow(unsafe_code)]
    pub unsafe fn latch_slots(&self) -> SlotLatch {
        let mut out = SlotLatch::default();
        for s in self.0.slots() {
            // SAFETY: the caller's contract.
            match unsafe { s.latch() } {
                Ok(true) => out.swapped += 1,
                Ok(false) => {}
                Err(_) => out.busy += 1,
            }
        }
        out
    }

    /// How many `Ring`s the walk met in the graph (each once). See [`Activation::hold_ring_end`].
    pub fn ring_count(&self) -> usize {
        self.0.rings().len()
    }

    /// Holds one end of ring number `index` (`0..ring_count()`, in the order the walk met them)
    /// until the returned guard drops: the interpreter's use of that end, on any copy of the
    /// handle outside the graph, fails "busy" meanwhile, and compiled code (which takes no flag)
    /// is unaffected. The walk cannot know which end the processor uses, so the host that knows
    /// calls this once per ring and end and keeps the guards (they are `Send`) in its activation
    /// state until the audio thread has stopped, dropping them with or after [`Vm::deactivate`].
    /// The host's own [`Ring::try_pop`](crate::Ring::try_pop) or `try_push` on the held end is
    /// busy too. `None` for an index out of range or after deactivation.
    ///
    /// # Errors
    ///
    /// [`RingBusy`] if the end is held already or in use at this moment.
    pub fn hold_ring_end(
        &self,
        index: usize,
        end: RingEnd,
    ) -> Option<Result<RingEndHold, RingBusy>> {
        self.0.rings().get(index).map(|r| r.hold_end(end))
    }

    /// The table that `IoBlock.consts` points at (module values compiled code reads through the
    /// const table, design 7.3): one entry per value the object's plan names
    /// ([`Vm::activate_object`]) or the caller listed ([`Vm::activate_with_consts`]), in order.
    /// Valid until [`Vm::deactivate`]; empty for [`Vm::activate`].
    pub fn const_entries(&self) -> &[vm::ConstEntry] {
        self.0.const_entries()
    }
}

/// What a runner compares an object's recorded program hash with (design 7.2): the bytes of the
/// pack it loaded (`colibri_pack::Pack::program_bytes` makes them), this `colibri`'s version and
/// the hash of its own layout numbers. Computed without the compiler.
///
/// # Errors
///
/// [`ActivateReason::Layout`] on a target that has no layout contract (not 64-bit).
pub fn program_id(pack_bytes: &[u8]) -> Result<ProgramId<'_>, ActivateError> {
    vm::program_id(pack_bytes).map_err(|reason| ActivateError {
        path: "program".to_string(),
        reason,
    })
}

/// The activation plan in an object record, for the checks a runner makes at a call without the
/// program ([`check_handle_param`]). Decode it once and keep it.
///
/// # Errors
///
/// [`ActivateReason::Object`] if the record or its plan is damaged.
pub fn plan_of(object: &[u8]) -> Result<ActivationPlan, ActivateError> {
    vm::plan_of_record(object).map_err(|reason| ActivateError {
        path: "object".to_string(),
        reason,
    })
}

/// The handle check for an argument of an entry (design 7.4.1): a `Atomic` or `ParamValues` that
/// the host passes must have the kind its declared parameter type needs, because compiled code
/// never reads it. `fn_id` and `index` name the parameter in the entry's signature; the declared
/// types are in the plan the build recorded, so no program is needed.
///
/// # Errors
///
/// [`ActivateReason::WrongHandleKind`], [`ActivateReason::WrongTag`] (not a handle),
/// [`ActivateReason::UnsupportedHandle`] (the parameter is not a handle type) or
/// [`ActivateReason::Object`] (the plan has no such parameter).
pub fn check_handle_param(
    plan: &ActivationPlan,
    fn_id: u32,
    index: usize,
    value: &Value,
) -> Result<(), ActivateError> {
    vm::check_handle_param(plan, fn_id, index, &value.0)
}

impl Vm {
    /// Checks that `root` (an object, or an interface value over one) and everything it
    /// reaches is what compiled code expects, and makes the private frozen copies, with the
    /// expectations taken from the loaded program. `root` is consumed; on `Err` the graph is
    /// unchanged and released. The const table is empty: for compiled code that reads module
    /// values, use [`Vm::activate_with_consts`] (or [`Vm::activate_object`]).
    ///
    /// # Errors
    ///
    /// [`ActivateError`] names the path to the first thing refused and why
    /// ([`ActivateError::reason`], an [`ActivateReason`] to match on); while an entry is running
    /// ([`Vm::quiescence`]) the reason is that the machine is not idle.
    ///
    /// # Panics
    ///
    /// If no program is loaded.
    pub fn activate(&mut self, root: Value) -> Result<Activation, ActivateError> {
        self.activate_with_consts(root, &[])
    }

    /// [`Vm::activate`] for compiled code built in this process from the loaded program: `consts`
    /// are the module values that code reads through the const table, in the table's order (the
    /// compiler's `Compiled::consts`). Each is read from the program's module values, checked
    /// against its declared type and copied as [`Vm::activate_object`] does from a record, and
    /// [`Activation::const_entries`] is the table to point `IoBlock.consts` at.
    ///
    /// # Errors
    ///
    /// As [`Vm::activate`]; a module value that the program does not have, or a script-level
    /// `let` whose initialiser has not run, is [`ActivateReason::Object`].
    ///
    /// # Panics
    ///
    /// If no program is loaded.
    pub fn activate_with_consts(
        &mut self,
        root: Value,
        consts: &[GlobalId],
    ) -> Result<Activation, ActivateError> {
        let program = self.program.clone().expect("activate: no program loaded");
        if let Some(e) = self.entry_running_error(&root) {
            self.engine.release_in_entry(root.0);
            return Err(e);
        }
        self.engine
            .activate(&program, root.0, consts)
            .map(Activation)
    }

    /// [`Vm::activate`] for a runner that has the object record and needs nothing else of the
    /// compiler: `object` is the record that the build linked in (the bytes of the symbol
    /// `colibri_object`, `colibri_rt_abi::object`, of the size the linked static has).
    /// `program` is what the runner knows of the program it loaded ([`program_id`] of the pack
    /// bytes it read). The record's layout numbers and hash, and its `IoBlock` abi and size, are
    /// compared with this binary's first; then its program hash with the one computed from
    /// `program`, this `colibri`'s version and layout, and the options the record holds (design
    /// 7.2); then the activation plan in it gives the expectations of every class, the
    /// implementation table and the const table (which this fills from the program's module
    /// values, [`Activation::const_entries`]). A record for another layout, or one that is
    /// damaged, or one that was not made from this program is [`ActivateReason::Layout`],
    /// [`ActivateReason::Object`] or [`ActivateReason::Program`], with the path `object`: it
    /// never runs. This is for a host with no shims: a record whose code calls a host function
    /// is [`ActivateReason::Shim`] (use [`Vm::activate_object_with_shims`]).
    ///
    /// # Errors
    ///
    /// As [`Vm::activate`], and the record's own.
    pub fn activate_object(
        &mut self,
        root: Value,
        object: &[u8],
        program: &ProgramId<'_>,
    ) -> Result<Activation, ActivateError> {
        self.activate_object_with_shims(root, object, program, &|_| None)
    }

    /// [`Vm::activate_object`] for a host whose table holds shims of host functions: `shims`
    /// gives each by its `module.name` (the lookup `RtTableBuilder::with_object_shims` of
    /// `colibri-rt-abi` fills the table with). After the program hash, which covers the record's
    /// shim table, every shim of that table is looked up and must have the signature the code
    /// was compiled against and a function pointer: otherwise [`ActivateReason::Shim`], which
    /// names the function, with the path `object`.
    ///
    /// # Errors
    ///
    /// As [`Vm::activate_object`].
    pub fn activate_object_with_shims(
        &mut self,
        root: Value,
        object: &[u8],
        program: &ProgramId<'_>,
        shims: &dyn Fn(&str) -> Option<RtShim>,
    ) -> Result<Activation, ActivateError> {
        if let Some(e) = self.entry_running_error(&root) {
            self.engine.release_in_entry(root.0);
            return Err(e);
        }
        self.engine
            .activate_record(object, program, shims, root.0)
            .map(Activation)
    }

    /// Takes the graph back: restores the guard words and frees everything the token owns,
    /// here, on the main thread.
    pub fn deactivate(&mut self, activation: Activation) {
        self.engine.deactivate(activation.0);
    }

    /// As `Vm::quiesce`: an error, not the machine's debug-build panic on a live frame.
    fn entry_running_error(&self, _root: &Value) -> Option<ActivateError> {
        self.quiescence().entry_running.then(|| ActivateError {
            path: "root".to_string(),
            reason: ActivateReason::Quiesce(QuiesceError::EntryRunning),
        })
    }
}
