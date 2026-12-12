//! [`Core`]: the state that every engine of Colibri shares.

use std::io::Write;
use std::rc::Rc;

use colibri_check::hir::{FnId, TypeDef};

use crate::budget::Budget;
use crate::closure::ClosureObj;
use crate::ctl::PanicInfo;
use crate::dispatch::Tables;
use crate::host::HostSide;
use crate::leaks::LeakTracker;
use crate::sched::Scheduler;
use crate::value::Value;

/// What an engine and the engine-neutral runtime code share: the output writer, the drop trace,
/// the `Drop` hooks' panics, the instruction budget, and the tables of the loaded program.
///
/// An engine owns one `Core` and reaches the fields directly (`self.core.budget`), so that the
/// borrows of two fields stay disjoint. The fields are internals: hosts go through
/// `colibri-runtime`.
#[doc(hidden)]
pub struct Core {
    /// Where `print` writes. Private: every write goes through [`Core::writer`] or
    /// [`Core::write_stdout`], which note that something was written, so that
    /// [`Core::flush`] can tell an entry that wrote nothing from one that did.
    out: Box<dyn Write>,
    /// Something was written to `out` since the last [`Core::flush`].
    dirty: bool,
    /// The engine runs on one thread and never starts another (see [`Core::set_thread_free`]).
    thread_free: bool,
    /// The labels of destroyed class objects, when tracing is on (`set_trace_drops`).
    pub trace: Option<Vec<String>>,
    /// Panics in `Drop` hooks that no running statement has picked up yet.
    pub hook_panics: Vec<PanicInfo>,
    /// How many `Drop` hooks are running, one inside another.
    pub hook_depth: u32,
    /// The instruction budget (EMBEDDING §5).
    pub budget: Budget,
    /// What the consumers of safepoints asked for (see [`crate::safepoint`]).
    pub safepoints: crate::safepoint::Safepoints,
    /// A slice of the budget ended and its safepoint has not run yet.
    pub safepoint_due: bool,
    /// Set by the pool of a worker's `Vm` to stop the entry that runs (`SafepointKind::Cancel`).
    pub(crate) cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// The host's cancellation of the run in progress (`Vm::cancel_handle`), once it asked for
    /// one. Separate from `cancel`, which a pool (or `Vm::stop_handle`) sets.
    pub(crate) host_cancel: Option<std::sync::Arc<crate::cancel::HostCancel>>,
    /// How many times a map or set key was looked up by scanning the stored keys.
    pub key_scans: u64,
    /// The user-defined types, which `Show` and drop tracing need for names.
    pub types: Rc<[TypeDef]>,
    /// Interface implementations and the user-written methods that replace derived behaviour.
    pub dispatch: Tables,
    /// For each extension of the program (`session_extend`), how the function ids of the
    /// generation before map to the one after (`u32::MAX`: the function is gone).
    pub closure_maps: Vec<Vec<u32>>,
    /// What the embedding program attached: state, roots, host types and the host heap.
    pub host: HostSide,
    /// The thread tasks this engine started that still have a handle, and the pool they run on.
    pub tasks: crate::taskrun::TaskTable,
    /// The channels this engine holds a handle of (DESIGN §14.1).
    pub chans: crate::chan::ChanTable,
    /// The `Shared`s this engine holds a handle of, and its frozen copies of them (DESIGN §14.1).
    pub shareds: crate::shared::SharedTable,
    /// The `Mutex`es this engine holds a handle of, and the one whose `with` it is running.
    pub mutexes: crate::mutex::MutexTable,
    /// The registry of the leak detector, when it is on (ARCHITECTURE §18).
    pub leaks: Option<Box<LeakTracker>>,
    /// The coroutine scheduler (ARCHITECTURE §16). Last, so it drops last: dropping it cancels
    /// the background operations that are still pending, which is the last thing that happens
    /// to an engine.
    pub sched: Scheduler,
    /// The prelude's `none`, shared by every `T?` that has no value: enum values are
    /// immutable and nothing can tell two empty enum values apart, so one is enough.
    none: Value,
    /// The unit variants (`Color.Red`) built so far, by enum and variant: one shared value for
    /// each, made the first time the variant is built. An enum value is immutable and a variant
    /// without a payload holds nothing, so two of them cannot be told apart and one serves every
    /// use; building a `Color.Red` again is a reference count, not an allocation.
    unit_variants: Vec<Vec<Option<Value>>>,
    /// The worklist of the last `release`, kept empty for the next one so that releasing a
    /// value with children does not allocate one every time.
    pub release_work: Vec<crate::value::Value>,
    /// The memory account of this engine: what its entries allocate is charged to it, when the
    /// counting allocator is installed (ARCHITECTURE §35).
    pub mem: crate::mem::MemAccount,
    /// The memory limit and where the current entry stands with it.
    pub memlimit: crate::budget::MemLimit,
    /// Entries that were dropped without ending, because a panic unwound past them.
    pub(crate) lost_entries: Rc<std::cell::Cell<u32>>,
}

/// What a thread-free engine says when something is asked of it that needs another thread or
/// would block this one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadFreeRefusal {
    /// What was refused: "`go`", "`Channel`", ...
    pub what: &'static str,
}

impl std::fmt::Display for ThreadFreeRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} is not available here: this `Vm` is thread-free (it runs on the calling thread only and never starts or waits for another)",
            self.what
        )
    }
}

impl std::error::Error for ThreadFreeRefusal {}

impl Core {
    /// Writes text to the program's standard output, where `print` writes (without a newline).
    pub fn write_stdout(&mut self, text: &str) {
        self.dirty = true;
        let _ = self.out.write_all(text.as_bytes());
    }

    /// The writer `print` writes to, for `write!`. Taking it counts as writing: the next
    /// [`Core::flush`] flushes the writer.
    #[inline]
    pub fn writer(&mut self) -> &mut dyn Write {
        self.dirty = true;
        &mut *self.out
    }

    /// Writes buffered output through to the writer, if anything was written since the last
    /// flush. An entry that wrote nothing costs this one branch: no call into the writer, which
    /// for a locked or system writer is a lock or a system call. Output that reached the writer
    /// by another way (a host that wrote to the same underlying stream itself) is not flushed
    /// here; the host that wrote it flushes it.
    #[inline]
    pub fn flush(&mut self) {
        if self.dirty {
            self.flush_written();
        }
    }

    #[inline(never)]
    fn flush_written(&mut self) {
        // A flush that fails may leave text in the writer's buffer (a pipe that would block,
        // say): the flag stays set, so the next flush tries again, as every entry did before
        // there was a flag.
        if self.out.flush().is_ok() {
            self.dirty = false;
        }
    }

    /// Makes this engine thread-free (see [`Core::thread_free`]): from now on it refuses what
    /// needs a second thread or blocks the one it runs on. Set once, when the `Vm` is built.
    pub fn set_thread_free(&mut self, on: bool) {
        self.thread_free = on;
    }

    /// Whether this engine is thread-free: it runs on the thread that calls it and never starts
    /// another, and it never blocks that thread to wait. A thread-free engine refuses thread
    /// tasks, coroutines (`go`), `wait` on the main fiber, the handles of `Channel`, `Shared`
    /// and `Mutex`, and background operations; each refusal is a Colibri panic (or an error of
    /// the host call) that says so ([`ThreadFreeRefusal`]).
    #[inline]
    pub fn thread_free(&self) -> bool {
        self.thread_free
    }

    /// `Err` with the refusal for `what` when this engine is thread-free.
    #[inline]
    pub fn refuse_if_thread_free(&self, what: &'static str) -> Result<(), ThreadFreeRefusal> {
        if self.thread_free {
            Err(ThreadFreeRefusal { what })
        } else {
            Ok(())
        }
    }

    /// Whether something was written that no [`Core::flush`] has flushed yet.
    pub fn has_unflushed_output(&self) -> bool {
        self.dirty
    }

    /// A core with nothing loaded, writing program output to `out`.
    pub fn new(out: Box<dyn Write>) -> Core {
        Core {
            out,
            dirty: false,
            thread_free: false,
            trace: None,
            hook_panics: Vec::new(),
            hook_depth: 0,
            budget: Budget::new(),
            safepoints: crate::safepoint::Safepoints::default(),
            safepoint_due: false,
            cancel: None,
            host_cancel: None,
            key_scans: 0,
            types: Rc::from(Vec::new()),
            dispatch: Tables::default(),
            closure_maps: Vec::new(),
            host: HostSide::default(),
            tasks: crate::taskrun::TaskTable::default(),
            chans: crate::chan::ChanTable::default(),
            shareds: crate::shared::SharedTable::default(),
            mutexes: crate::mutex::MutexTable::default(),
            leaks: None,
            sched: Scheduler::new(),
            none: Value::option(None),
            unit_variants: Vec::new(),
            release_work: Vec::new(),
            mem: crate::mem::MemAccount::new(),
            memlimit: crate::budget::MemLimit::new(),
            lost_entries: Rc::new(std::cell::Cell::new(0)),
        }
    }

    /// Makes this engine charge what it allocates to a new account under the account `tag`
    /// names (another `Vm`'s, see [`crate::mem::MemAccount::child_of`]) with its own `limit`
    /// and grace state. A thread task's worker calls it before each task, between entries. What
    /// the previous task left allocated keeps counting to the parent it was charged to.
    pub fn adopt_memory_account(&mut self, tag: u64, limit: Option<u64>) {
        self.mem = crate::mem::MemAccount::child_of(tag);
        self.set_memory_limit(limit);
    }

    /// `none`, without an allocation.
    #[inline]
    pub fn none(&self) -> Value {
        self.none.clone()
    }

    /// The shared `none`, borrowed.
    #[inline]
    pub fn none_ref(&self) -> &Value {
        &self.none
    }

    /// The variant `variant` of enum `ty` when it has no payload: the shared value of that
    /// variant, without an allocation after the first use of it.
    #[inline]
    pub fn unit_variant(&mut self, ty: colibri_check::types::TypeId, variant: u32) -> Value {
        match self
            .unit_variants
            .get(ty.0 as usize)
            .and_then(|variants| variants.get(variant as usize))
        {
            Some(Some(v)) => v.clone(),
            _ => self.intern_unit_variant(ty, variant),
        }
    }

    /// The first use of a unit variant: makes its shared value.
    #[cold]
    #[inline(never)]
    fn intern_unit_variant(&mut self, ty: colibri_check::types::TypeId, variant: u32) -> Value {
        let (t, i) = (ty.0 as usize, variant as usize);
        if self.unit_variants.len() <= t {
            self.unit_variants.resize_with(t + 1, Vec::new);
        }
        let variants = &mut self.unit_variants[t];
        if variants.len() <= i {
            variants.resize(i + 1, None);
        }
        variants[i]
            .get_or_insert_with(|| Value::variant(ty, variant, crate::value::Payload::new()))
            .clone()
    }

    /// The prelude `Option`: the shared `none`, or `some(v)`.
    #[inline]
    pub fn option(&self, inner: Option<Value>) -> Value {
        match inner {
            Some(v) => Value::option(Some(v)),
            None => self.none(),
        }
    }

    /// How many times the program was extended since it was loaded.
    #[inline]
    pub fn generation(&self) -> u32 {
        self.closure_maps.len() as u32
    }

    /// A session entry that extended the program (its map is `closure_maps[maps_len]`) failed
    /// and the old code tables came back. The generations are not given up, because a closure
    /// the entry made or stored carries the generation it saw: a map back to the old numbering is
    /// added after the entry's map (`failed_fns` is the size of the entry's function table).
    /// A closure made in code that survives finds its old body again; one made in code that
    /// only the entry had finds none (`closure_fn` says so) instead of a function that happens
    /// to have its number.
    pub fn retire_extension_closures(&mut self, maps_len: usize, failed_fns: usize) {
        self.closure_maps.truncate(maps_len + 1);
        let Some(forward) = self.closure_maps.get_mut(maps_len) else {
            return;
        };
        let mut back = vec![u32::MAX; failed_fns];
        for (old, new) in forward.iter_mut().enumerate() {
            if *new == u32::MAX {
                // The entry's program has no counterpart of this old function, but the restored
                // one does: a slot past the entry's table, which no closure of the entry holds,
                // so going forward and back is the identity on every old id.
                *new = back.len() as u32;
                back.push(old as u32);
            } else if let Some(slot) = back.get_mut(*new as usize) {
                *slot = old as u32;
            }
        }
        self.closure_maps.push(back);
    }

    /// The function id a closure made in an earlier generation has now.
    #[inline]
    pub fn closure_fn(&self, c: &ClosureObj) -> Option<FnId> {
        self.closure_fn_at(c.f, c.generation)
    }

    /// [`Core::closure_fn`] for a function id and the generation it was made in.
    pub fn closure_fn_at(&self, f: FnId, generation: u32) -> Option<FnId> {
        let mut id = f.0;
        for map in self.closure_maps.get(generation as usize..).unwrap_or(&[]) {
            id = *map.get(id as usize)?;
            if id == u32::MAX {
                return None;
            }
        }
        Some(FnId(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chan::ChanHandle;
    use crate::mutex::MutexHandle;
    use crate::portable::{CrossesAsIs, Portable};
    use crate::shared::SharedHandle;
    use colibri_check::types::TypeId;
    use std::cell::RefCell;
    use std::io;
    use std::sync::Arc;

    #[test]
    fn a_unit_variant_is_one_shared_value() {
        let mut core = Core::new(Box::new(std::io::sink()));
        let red = core.unit_variant(TypeId(7), 0);
        let green = core.unit_variant(TypeId(7), 2);
        let (Value::Enum(a), Value::Enum(b)) = (&red, &core.unit_variant(TypeId(7), 0)) else {
            panic!("a unit variant is an enum value");
        };
        assert!(Rc::ptr_eq(a, b), "asked twice, one value");
        assert_eq!(red, Value::variant(TypeId(7), 0, Vec::new()));
        assert_eq!(green, Value::variant(TypeId(7), 2, Vec::new()));
        assert_ne!(red, green);
        let other = core.unit_variant(TypeId(3), 0);
        assert_eq!(other, Value::variant(TypeId(3), 0, Vec::new()));
    }

    #[derive(Default)]
    struct Calls {
        writes: usize,
        flushes: usize,
    }

    struct Counting(Rc<RefCell<Calls>>);

    impl Write for Counting {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().writes += 1;
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            self.0.borrow_mut().flushes += 1;
            Ok(())
        }
    }

    fn core_with_counts() -> (Core, Rc<RefCell<Calls>>) {
        let calls = Rc::new(RefCell::new(Calls::default()));
        (Core::new(Box::new(Counting(Rc::clone(&calls)))), calls)
    }

    /// A flush with nothing written is not passed to the writer; what any of the two ways of
    /// writing wrote is flushed once, and then the flag is clear again.
    #[test]
    fn a_flush_reaches_the_writer_only_after_a_write() {
        let (mut core, calls) = core_with_counts();
        core.flush();
        core.flush();
        assert_eq!(calls.borrow().flushes, 0);
        assert!(!core.has_unflushed_output());

        core.write_stdout("a");
        assert!(core.has_unflushed_output());
        core.flush();
        assert_eq!(calls.borrow().flushes, 1);
        assert!(!core.has_unflushed_output());
        core.flush();
        assert_eq!(calls.borrow().flushes, 1);

        writeln!(core.writer(), "b").unwrap();
        assert!(core.has_unflushed_output());
        core.flush();
        assert_eq!(calls.borrow().flushes, 2);
        assert!(calls.borrow().writes >= 2);
    }

    /// Every handle of the three thread-crossing primitives is made through one function each,
    /// and a thread-free engine refuses in all of them and keeps no entry.
    #[test]
    fn a_thread_free_engine_makes_no_channel_shared_or_mutex_handle() {
        let mut core = Core::new(Box::new(io::sink()));
        core.set_thread_free(true);
        assert!(core.thread_free());
        let chan = crate::chan::ChanInner::new(None);
        let shared = crate::shared::SharedInner::new(Portable::Int(1));
        let mutex = crate::mutex::MutexInner::new(Portable::Int(1));
        assert_eq!(
            core.channel_handle(Arc::clone(&chan)).unwrap_err().what,
            "`Channel`"
        );
        assert_eq!(
            core.shared_handle(Arc::clone(&shared)).unwrap_err().what,
            "`Shared`"
        );
        assert_eq!(
            core.mutex_handle(Arc::clone(&mutex)).unwrap_err().what,
            "`Mutex`"
        );
        assert!(core.new_channel(Some(1)).is_err());
        assert!(core.new_shared(Portable::Int(1)).is_err());
        assert!(core.new_mutex(Portable::Int(1)).is_err());
        assert_eq!((core.chan_count(), core.mutex_count()), (0, 0));
        // The handles that arrive from another isolate are refused the same way.
        assert_eq!(
            ChanHandle(Arc::clone(&chan))
                .try_materialise(&mut core)
                .unwrap_err(),
            "Channel"
        );
        assert_eq!(
            SharedHandle(Arc::clone(&shared))
                .try_materialise(&mut core)
                .unwrap_err(),
            "Shared"
        );
        assert_eq!(
            MutexHandle(Arc::clone(&mutex))
                .try_materialise(&mut core)
                .unwrap_err(),
            "Mutex"
        );
        // Nothing kept the `Arc`s.
        assert_eq!(Arc::strong_count(&chan), 1);
        assert_eq!(Arc::strong_count(&shared), 1);
        assert_eq!(Arc::strong_count(&mutex), 1);
        let text = ThreadFreeRefusal { what: "`go`" }.to_string();
        assert!(text.starts_with("`go` is not available here"), "{text}");
        assert!(text.contains("thread-free"), "{text}");
    }

    /// A flush that fails keeps the flag: the text the writer still holds is flushed by the next
    /// flush, even if nothing is written in between.
    #[test]
    fn a_failed_flush_is_tried_again_by_the_next_one() {
        struct FailsOnce(Rc<RefCell<Calls>>);
        impl Write for FailsOnce {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.borrow_mut().writes += 1;
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                let mut calls = self.0.borrow_mut();
                calls.flushes += 1;
                if calls.flushes == 1 {
                    Err(io::ErrorKind::WouldBlock.into())
                } else {
                    Ok(())
                }
            }
        }
        let calls = Rc::new(RefCell::new(Calls::default()));
        let mut core = Core::new(Box::new(FailsOnce(Rc::clone(&calls))));
        core.write_stdout("held");
        core.flush();
        assert!(
            core.has_unflushed_output(),
            "the failed flush kept the flag"
        );
        core.flush();
        assert_eq!(calls.borrow().flushes, 2);
        assert!(!core.has_unflushed_output());
        core.flush();
        assert_eq!(calls.borrow().flushes, 2);
    }

    /// The depth of the entries from the host, which `Vm::quiescence` reports as a running entry.
    #[test]
    fn the_entry_depth_follows_the_entries() {
        let mut core = Core::new(Box::new(io::sink()));
        assert_eq!(core.entry_depth(), 0);
        let outer = core.begin_entry();
        let inner = core.begin_entry();
        assert_eq!(core.entry_depth(), 2);
        core.end_entry(inner, false);
        assert_eq!(core.entry_depth(), 1);
        core.end_entry(outer, false);
        assert_eq!(core.entry_depth(), 0);
        // An entry dropped by an unwind is not a running one once the engine settles its books.
        let lost = core.begin_entry();
        drop(lost);
        assert_eq!(core.entry_depth(), 0);
    }

    #[test]
    fn an_engine_that_is_not_thread_free_makes_them() {
        let mut core = Core::new(Box::new(io::sink()));
        assert!(!core.thread_free());
        // A class object must be released by the engine; these tests have none running, so the
        // handles are leaked on purpose.
        std::mem::forget(core.new_channel(None).unwrap());
        std::mem::forget(core.new_shared(Portable::Int(1)).unwrap());
        std::mem::forget(core.new_mutex(Portable::Int(1)).unwrap());
        assert!(core.refuse_if_thread_free("`go`").is_ok());
    }
}
