//! The layout contract of compiled code: every number about the memory of the runtime that code
//! compiled ahead of time bakes in, in one list that can be hashed and compared.
//!
//! Real-time design 7.4.6 says compiled code dereferences exactly the object kinds of a table and
//! nothing else, and that the object records the numbers it was compiled against. This module is
//! that record: [`Layout::running`] is what the running binary has, [`Layout::hash`] is a stable
//! hash of it, and [`Layout::compare`] says which number differs between a recorded layout (the
//! build's, found in the object) and the running one. The build compares them, and so does
//! `activate`, so that an object is never run against a heap it was not compiled for.
//!
//! # Where each number comes from
//!
//! * **Measured in the running binary.** The distance from the `Rc` pointer a `Value` holds to
//!   the object (`rc.data`: compiled code applies it, whatever `std` does with its header), by
//!   the probe (`probe::probe_rc`), checked against every kind of object that has an `Rc` (a
//!   class object, a list, a guard, a buffer, an interface value); and the fat pointer of an
//!   `Rc<str>` (`str.*`), whose field order `std` does not promise. The probe also finds where
//!   the strong count is, and the checks below use it, but it is not an entry: compiled code
//!   never reads or writes a count (7.4.6), so a standard library that moved the counts and
//!   kept the data where it was would run the same compiled code correctly.
//! * **`offset_of!` and `size_of` of our own types**, of `repr(C)` types (`ClassObj`, `ListBody`,
//!   `ListObj`, `Guard`, `BufObj`, `DynVal`), published as the constants of `value::layout`. Each
//!   is read back from a live object before it is trusted (the probe's `check_heap`, and the
//!   checks of this module for buffers, interface values, strings and the frozen bit of a guard):
//!   a constant that a refactor made wrong is an error from [`Layout::measure`], not a wrong read
//!   in compiled code.
//! * **The tags** of the `Value` variants that compiled code writes or tests, from the contract.
//!
//! No version of `rustc` is in the numbers or the hash. A compiler that lays out `Rc` or `RefCell`
//! differently changes numbers, and a change of numbers is what the comparison catches (design
//! D8, question 16). Same numbers means same layout, whoever built either side.
//!
//! # What is not in it
//!
//! Only what compiled code reads or writes: not the reference counts, the borrow flags, the
//! capacity of a list, the `released` and `hooked` flags of a class object, or the sizes of the
//! objects of the Vm, which compiled code never touches (7.4.9), so a change to one does not
//! refuse an object. The one exception is the buffer: every number that `value::layout`
//! publishes for `BufObj` (design 3.2) is an entry, `storage` and the size included, so that the
//! field set agreed for compiled buffers is pinned as one. `StructVal`, `EnumVal` and
//! `TupleVal` are not compiled-code objects in phase 1 (the table says so); the `none` of an
//! `Option[C]` is a value whose tag is `tag.enum`, and compiled code tells it from `some` (tag
//! `tag.some_obj`) by the tag alone.
//!
//! # Extending it
//!
//! A [`Layout`] is an ordered list of named numbers. The rows of the plan that add payload structs
//! add their entries after the core's, under the prefixes below, with [`Layout::push`] on a clone
//! of [`Layout::running`]; the hash and the comparison need no other change. `push` takes only
//! these prefixes ([`EXTENSION_PREFIXES`]) and names of lower-case words joined by dots, so an
//! extension can neither shadow nor imitate a core entry:
//!
//! * `sync.*` (rows 7c and 10): the `Value::Sync` handle and its payloads
//!   (`sync.handle.*`, `sync.atomic_cell.*`, `sync.atomic_array.*`, `sync.ring.*`,
//!   `sync.buffer_slot.*` and `sync.kind.*`) are core entries, each a `repr(C)` struct of core
//!   with its own `offset_of!` constants: see [`crate::sync`]. An extension's `sync.*` entry has
//!   another name.
//! * `io.*` (row 7b): the `IoBlock`, its `abi` number and its `size`.
//!
//! Adding an entry changes the hash, as it must. Changing the meaning of an entry's number, or
//! the list's own encoding, bumps `format.version` ([`VERSION`]).
//!
//! # The hash
//!
//! [`Layout::hash`] is 64-bit FNV-1a over [`Layout::to_bytes`] (the encoding below). FNV-1a is
//! fixed by its two constants, so the value is the same on every platform and every Rust
//! version, unlike `std`'s `DefaultHasher`. It guards against a stale object, not an adversary:
//! the full list is compared as well, and it is what names the field that differs.
//!
//! The encoding: the number of entries as a `u32`, then for each entry the length of its name as a
//! `u32`, the name's UTF-8 bytes and the value as a `u64`, all integers little-endian. Every part
//! has its length, so two different lists never have the same bytes, and the first entry is
//! always `format.version`. The bytes are also what a program hash (design 7.2) takes in as the
//! layout numbers.
//!
//! Like `value::layout`, this is the layout of 64-bit targets.

use std::fmt;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use crate::buf::{BufObj, ElemKind};
use crate::heap::ListObj;
use crate::probe::{self, Scratch, ptr_at, read_at, tag_of};
use crate::sync::{
    self, AtomicArray, AtomicCell, Published, RingBuf, RingShape, SlotBuf, SyncHandle,
};
use crate::value::{DynVal, Value, layout as contract};

/// The version of the list's meaning and encoding (the value of `format.version`).
pub const VERSION: u64 = 1;

/// The first word of the name of every entry that [`Layout::push`] adds to the core's: `io` (the
/// `IoBlock`, row 7b) and `sync` (the payloads of `Value::Sync`, row 7c).
pub const EXTENSION_PREFIXES: [&str; 2] = ["io", "sync"];

/// The longest name an entry may have, in bytes.
pub const MAX_NAME: usize = 64;

/// The offset basis and the prime of 64-bit FNV-1a.
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// One number of the contract.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// A dotted lower-case name, `kind.field` (`buf.len`, `tag.int`, `rc.data`).
    pub name: String,
    /// The number: an offset, a size, a tag, a mask or a version.
    pub value: u64,
}

/// Why a layout could not be made, read or extended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayoutError {
    /// The running binary does not have the layout that compiled code could be built for: the
    /// probe refused it (`what` says which part).
    Unsupported { what: &'static str },
    /// Two measurements of the same thing disagree, or a constant is not what a live object
    /// shows: `what` names it, `found` is what was read and `expected` what the contract says.
    Inconsistent {
        what: &'static str,
        found: u64,
        expected: u64,
    },
    /// An entry of this name is already in the layout.
    Duplicate(String),
    /// [`Layout::push`] was given a name that is not lower-case words joined by dots (at most
    /// [`MAX_NAME`] bytes), or that does not start with one of [`EXTENSION_PREFIXES`].
    Name(String),
    /// Bytes that are not an encoded layout.
    Malformed(&'static str),
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LayoutError::Unsupported { what } => {
                write!(f, "the layout of {what} is not one compiled code can use")
            }
            LayoutError::Inconsistent {
                what,
                found,
                expected,
            } => write!(
                f,
                "the layout of {what} is not what the contract says: found {found}, expected {expected}"
            ),
            LayoutError::Duplicate(name) => write!(f, "the layout already has an entry `{name}`"),
            LayoutError::Name(name) => write!(
                f,
                "`{name}` is not the name of a layout extension: lower-case words joined by dots, \
                 starting with `io.` or `sync.`"
            ),
            LayoutError::Malformed(why) => write!(f, "not an encoded layout: {why}"),
        }
    }
}

impl std::error::Error for LayoutError {}

/// Why a recorded layout is not the running one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mismatch {
    /// The same entry has two numbers.
    Value {
        name: String,
        recorded: u64,
        running: u64,
    },
    /// The recorded layout has an entry that the running one does not describe.
    NotRunning { name: String, recorded: u64 },
    /// The running layout has an entry that the recorded one does not have.
    NotRecorded { name: String, running: u64 },
    /// The recorded hash is not the hash of the recorded numbers (a damaged or hand-edited
    /// object).
    Hash { claimed: u64, computed: u64 },
    /// The running binary has no layout to compare with.
    Running(LayoutError),
}

impl fmt::Display for Mismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Mismatch::Value {
                name,
                recorded,
                running,
            } => write!(
                f,
                "layout mismatch in `{name}`: the compiled code was built for {recorded}, this runtime has {running}"
            ),
            Mismatch::NotRunning { name, recorded } => write!(
                f,
                "layout mismatch: the compiled code was built for `{name}` = {recorded}, which this runtime does not have"
            ),
            Mismatch::NotRecorded { name, running } => write!(
                f,
                "layout mismatch: this runtime has `{name}` = {running}, which the compiled code was not built for"
            ),
            Mismatch::Hash { claimed, computed } => write!(
                f,
                "layout hash mismatch: the object claims {claimed:#018x}, its numbers hash to {computed:#018x}"
            ),
            Mismatch::Running(e) => write!(f, "this runtime has no layout to compare with: {e}"),
        }
    }
}

impl std::error::Error for Mismatch {}

/// An ordered list of named numbers: what compiled code assumes of the runtime's memory. See the
/// module documentation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    entries: Vec<Entry>,
}

impl Layout {
    /// An empty layout (a recorded one is made by [`Layout::from_bytes`], the running one by
    /// [`Layout::running`]).
    pub fn new() -> Layout {
        Layout::default()
    }

    /// Adds an extension entry after the others: its name is lower-case words joined by dots and
    /// starts with one of [`EXTENSION_PREFIXES`] (`io.abi`, `sync.ring.head`). A name that is
    /// already there, or another name, is refused.
    pub fn push(&mut self, name: impl Into<String>, value: u64) -> Result<(), LayoutError> {
        let name = name.into();
        let prefix = name.split('.').next().unwrap_or_default();
        if !well_formed(&name) || !EXTENSION_PREFIXES.contains(&prefix) {
            return Err(LayoutError::Name(name));
        }
        self.push_any(name, value)
    }

    /// Adds an entry with any name not already there: the core's own, and a recorded one.
    fn push_any(&mut self, name: String, value: u64) -> Result<(), LayoutError> {
        if self.get(&name).is_some() {
            return Err(LayoutError::Duplicate(name));
        }
        self.entries.push(Entry { name, value });
        Ok(())
    }

    /// The entries, in order.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The number of the entry with this name.
    pub fn get(&self, name: &str) -> Option<u64> {
        self.entries
            .iter()
            .find(|e| e.name == name)
            .map(|e| e.value)
    }

    /// The layout of the running binary, measured once per process (the core entries only: a
    /// row that has more clones this and pushes its own).
    pub fn running() -> Result<&'static Layout, LayoutError> {
        static RUNNING: OnceLock<Result<Layout, LayoutError>> = OnceLock::new();
        RUNNING
            .get_or_init(Layout::measure)
            .as_ref()
            .map_err(Clone::clone)
    }

    /// Measures the core entries now: builds one object of each kind and reads it back (see the
    /// module documentation).
    pub fn measure() -> Result<Layout, LayoutError> {
        let found = probe::get().ok_or(LayoutError::Unsupported { what: "a value" })?;
        let heap = found.heap.ok_or(LayoutError::Unsupported {
            what: "objects, lists and reference counts",
        })?;
        let rc_data =
            u64::try_from(heap.rc_data).map_err(|_| LayoutError::Unsupported { what: "an Rc" })?;
        check_tags()?;
        check_narrow()?;
        check_rc_word_and_data(rc_data)?;
        let (str_ptr, str_len, str_data) = measure_str(&heap)?;
        check_buf(&heap)?;
        check_dyn(&heap)?;
        check_sync(&heap)?;
        check_guard_frozen(&heap)?;

        let mut l = Layout::new();
        let mut e = |name: &str, value: u64| {
            debug_assert!(well_formed(name), "{name}");
            l.push_any(name.to_owned(), value)
                .expect("the core entries have distinct names");
        };
        e("format.version", VERSION);
        e("format.pointer_bytes", std::mem::size_of::<usize>() as u64);

        e("value.size", found.size as u64);
        e("value.align", contract::ALIGN as u64);
        e("value.tag", 0);
        e("value.word", found.word as u64);
        e("value.byte", found.byte as u64);
        e("value.narrow", contract::NARROW as u64);
        e("value.rc_word", contract::WORD as u64);
        e("value.first_boxed", u64::from(found.first_boxed));
        e("tag.unit", u64::from(found.tag_unit));
        e("tag.bool", u64::from(found.tag_bool));
        e("tag.int", u64::from(found.tag_int));
        e("tag.u64", u64::from(contract::TAG_U64));
        e("tag.ptr", u64::from(contract::TAG_PTR));
        e("tag.float", u64::from(found.tag_float));
        e("tag.f32", u64::from(contract::TAG_F32));
        e("tag.char", u64::from(contract::TAG_CHAR));
        e("tag.str", u64::from(contract::TAG_STR));
        e("tag.enum", u64::from(contract::TAG_ENUM));
        e("tag.list", u64::from(found.tag_list));
        e("tag.obj", u64::from(heap.tag_obj));
        e("tag.some_obj", u64::from(heap.tag_some_obj));
        e("tag.dyn", u64::from(contract::TAG_DYN));
        e("tag.buf", u64::from(contract::TAG_BUF));
        e("tag.sync", u64::from(contract::TAG_SYNC));

        e("rc.data", rc_data);

        e("str.ptr", str_ptr);
        e("str.len", str_len);
        e("str.data", str_data);

        e("class.ty", contract::OBJ_TY as u64);
        e("class.len", heap.obj_len as u64);
        e("class.frozen", heap.obj_frozen as u64);
        e("class.fields", heap.obj_fields as u64);
        e("class.inline", u64::from(heap.obj_inline));

        e("list.len", heap.list_len as u64);
        e("list.ptr", heap.list_ptr as u64);
        e("list.guard", heap.list_guard as u64);
        e("guard.iterations", heap.guard_held as u64);
        e("guard.places", contract::GUARD_PLACES as u64);
        e("guard.frozen_mask", u64::from(contract::GUARD_FROZEN));

        e("buf.ptr", contract::BUF_PTR as u64);
        e("buf.len", contract::BUF_LEN as u64);
        e("buf.elem", contract::BUF_ELEM as u64);
        e("buf.frozen", contract::BUF_FROZEN as u64);
        e("buf.storage", contract::BUF_STORAGE as u64);
        e("buf.size", contract::BUF_SIZE as u64);
        for kind in ElemKind::ALL {
            let n = elem_name(kind);
            e(&format!("buf.kind.{n}"), kind as u64);
            e(&format!("buf.stride.{n}"), kind.size() as u64);
        }

        e("dyn.impl_id", contract::DYN_IMPL_ID as u64);
        e("dyn.val", contract::DYN_VAL as u64);

        // The core `Value::Sync` handles and their payloads (row 7c, design 8.4).
        e("sync.handle.kind", SyncHandle::KIND as u64);
        e("sync.handle.payload", SyncHandle::PAYLOAD as u64);
        e("sync.atomic_cell.bits", AtomicCell::BITS as u64);
        e("sync.atomic_cell.size", AtomicCell::SIZE as u64);
        e("sync.atomic_array.len", AtomicArray::LEN as u64);
        e("sync.atomic_array.cells", AtomicArray::CELLS as u64);
        e("sync.kind.bool", u64::from(sync::KIND_BOOL));
        e("sync.kind.int", u64::from(sync::KIND_INT));
        e("sync.kind.float", u64::from(sync::KIND_FLOAT));
        e("sync.kind.params", u64::from(sync::KIND_PARAMS));
        // The `Ring` payload (row 10, design 8.4): the capacity and its mask, the fields of a
        // slot, the slot block and the two indices (on lines of their own).
        e("sync.ring.cap", RingBuf::CAP as u64);
        e("sync.ring.mask", RingBuf::MASK as u64);
        e("sync.ring.nfields", RingBuf::NFIELDS as u64);
        e("sync.ring.slots", RingBuf::SLOTS as u64);
        e("sync.ring.tail", RingBuf::TAIL as u64);
        e("sync.ring.head", RingBuf::HEAD as u64);
        e("sync.ring.size", RingBuf::SIZE as u64);
        e("sync.kind.ring", u64::from(sync::KIND_RING));
        // The `BufferSlot` payload (row 10, design 8.4): what the latch and `current()` read and
        // write, the queue that gives buffers back, and the two words of a published buffer.
        e("sync.buffer_slot.pending", SlotBuf::PENDING as u64);
        e("sync.buffer_slot.cur_ptr", SlotBuf::CUR_PTR as u64);
        e("sync.buffer_slot.cur_len", SlotBuf::CUR_LEN as u64);
        e("sync.buffer_slot.swapped", SlotBuf::SWAPPED as u64);
        e("sync.buffer_slot.cur", SlotBuf::CUR as u64);
        e("sync.buffer_slot.ret_tail", SlotBuf::RET_TAIL as u64);
        e("sync.buffer_slot.ret_head", SlotBuf::RET_HEAD as u64);
        e("sync.buffer_slot.ret", SlotBuf::RET as u64);
        e("sync.buffer_slot.ret_cap", sync::RETURN_CAP as u64);
        e("sync.buffer_slot.pub_ptr", Published::PTR as u64);
        e("sync.buffer_slot.pub_len", Published::LEN as u64);
        e("sync.buffer_slot.size", SlotBuf::SIZE as u64);
        e("sync.kind.buffer_slot", u64::from(sync::KIND_BUFFER_SLOT));
        Ok(l)
    }

    /// The bytes that [`Layout::hash`] is taken over (see the module documentation).
    pub fn to_bytes(&self) -> Vec<u8> {
        // Neither cast truncates: a name is at most `MAX_NAME` bytes (a recorded one at most what
        // a `u32` says), and a list of 2^32 entries would not fit in memory as `Entry`s.
        let mut out = Vec::new();
        out.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for e in &self.entries {
            out.extend_from_slice(&(e.name.len() as u32).to_le_bytes());
            out.extend_from_slice(e.name.as_bytes());
            out.extend_from_slice(&e.value.to_le_bytes());
        }
        out
    }

    /// The layout that [`Layout::to_bytes`] encoded (how the build's numbers are read back from
    /// the object). Bytes that are not one are an error, never a panic; names are taken as they
    /// are (only distinct and UTF-8), so that an entry this runtime does not know is named by
    /// [`Layout::compare`] rather than refused here.
    pub fn from_bytes(bytes: &[u8]) -> Result<Layout, LayoutError> {
        fn take<'a>(b: &mut &'a [u8], n: usize) -> Result<&'a [u8], LayoutError> {
            if b.len() < n {
                return Err(LayoutError::Malformed("it ends early"));
            }
            let (head, rest) = b.split_at(n);
            *b = rest;
            Ok(head)
        }
        fn take_u32(b: &mut &[u8]) -> Result<u32, LayoutError> {
            let raw = take(b, 4)?;
            Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
        }
        let mut rest = bytes;
        let count = take_u32(&mut rest)?;
        let mut l = Layout::new();
        // Distinct names through a set: `push_any`'s own lookup is linear, and the bytes may say
        // anything.
        let mut seen = std::collections::HashSet::new();
        for _ in 0..count {
            let n = take_u32(&mut rest)? as usize;
            let name = std::str::from_utf8(take(&mut rest, n)?)
                .map_err(|_| LayoutError::Malformed("a name is not UTF-8"))?;
            let raw = take(&mut rest, 8)?;
            let value = u64::from_le_bytes([
                raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
            ]);
            if !seen.insert(name) {
                return Err(LayoutError::Duplicate(name.to_owned()));
            }
            l.entries.push(Entry {
                name: name.to_owned(),
                value,
            });
        }
        if !rest.is_empty() {
            return Err(LayoutError::Malformed("bytes follow the last entry"));
        }
        Ok(l)
    }

    /// The hash of the layout: 64-bit FNV-1a of [`Layout::to_bytes`]. Stable across platforms
    /// and Rust versions; it changes exactly when a name, a number or their order does.
    pub fn hash(&self) -> u64 {
        self.to_bytes().iter().fold(FNV_OFFSET, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(FNV_PRIME)
        })
    }

    /// Whether `running` is the layout this (recorded) one was built for: `Ok`, or the first
    /// difference. Every recorded entry is looked up by name in the running layout, then every
    /// running entry the record lacks is reported.
    pub fn compare(&self, running: &Layout) -> Result<(), Mismatch> {
        for rec in &self.entries {
            match running.get(&rec.name) {
                Some(v) if v == rec.value => {}
                Some(v) => {
                    return Err(Mismatch::Value {
                        name: rec.name.clone(),
                        recorded: rec.value,
                        running: v,
                    });
                }
                None => {
                    return Err(Mismatch::NotRunning {
                        name: rec.name.clone(),
                        recorded: rec.value,
                    });
                }
            }
        }
        match running.entries.iter().find(|e| self.get(&e.name).is_none()) {
            Some(e) => Err(Mismatch::NotRecorded {
                name: e.name.clone(),
                running: e.value,
            }),
            None => Ok(()),
        }
    }

    /// [`Layout::compare`] with the hash that the object recorded next to its numbers: the hash
    /// must be the numbers' own (else the object is damaged) before they are compared.
    pub fn compare_with_hash(&self, claimed: u64, running: &Layout) -> Result<(), Mismatch> {
        let computed = self.hash();
        if computed != claimed {
            return Err(Mismatch::Hash { claimed, computed });
        }
        self.compare(running)
    }
}

/// Checks a recorded layout (and the hash recorded next to it) against the running binary's
/// core layout: what `activate` and the build gate do for the core entries. A row that adds
/// entries compares against its own extended layout with [`Layout::compare_with_hash`].
pub fn check_recorded(recorded: &Layout, claimed_hash: u64) -> Result<(), Mismatch> {
    let running = Layout::running().map_err(Mismatch::Running)?;
    recorded.compare_with_hash(claimed_hash, running)
}

/// Lower-case ASCII words (letters, digits, `_`) joined by dots, at least two of them, at most
/// [`MAX_NAME`] bytes.
fn well_formed(name: &str) -> bool {
    name.len() <= MAX_NAME
        && name.contains('.')
        && name.split('.').all(|w| {
            !w.is_empty()
                && w.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
}

/// The name of an element kind in the entries: fixed here, not the name a program uses
/// (`ElemKind::name`), so that renaming a type of the language does not change the hash. A new
/// kind must be named here (the match is exhaustive), and adds entries.
fn elem_name(kind: ElemKind) -> &'static str {
    match kind {
        ElemKind::F32 => "f32",
        ElemKind::F64 => "f64",
        ElemKind::I32 => "i32",
        ElemKind::I64 => "i64",
        ElemKind::U8 => "u8",
    }
}

fn inconsistent<T: TryInto<u64>>(what: &'static str, found: T, expected: u64) -> LayoutError {
    LayoutError::Inconsistent {
        what,
        found: found.try_into().unwrap_or(u64::MAX),
        expected,
    }
}

/// Every tag that the entries name is the one the contract declares, as built values show.
fn check_tags() -> Result<(), LayoutError> {
    let built: [(&'static str, Value, u8); 9] = [
        ("tag.u64", Value::U64(1), contract::TAG_U64),
        ("tag.ptr", Value::Ptr(1), contract::TAG_PTR),
        ("tag.f32", Value::F32(1.0), contract::TAG_F32),
        ("tag.char", Value::Char('a'), contract::TAG_CHAR),
        ("tag.str", Value::str("tag"), contract::TAG_STR),
        ("tag.enum", Value::option(None), contract::TAG_ENUM),
        (
            "tag.dyn",
            Value::Dyn(Rc::new(DynVal {
                impl_id: 0,
                val: Value::Unit,
            })),
            contract::TAG_DYN,
        ),
        (
            "tag.buf",
            Value::Buf(
                BufObj::zeroed(ElemKind::U8, 0)
                    .map_err(|_| LayoutError::Unsupported { what: "a buffer" })?,
            ),
            contract::TAG_BUF,
        ),
        (
            "tag.sync",
            Value::Sync(SyncHandle::params(AtomicArray::new(0))),
            contract::TAG_SYNC,
        ),
    ];
    for (what, v, tag) in built {
        if tag_of(&v) != tag || contract::declared_tag(&v) != tag {
            return Err(inconsistent(what, tag_of(&v), u64::from(tag)));
        }
    }
    Ok(())
}

/// The payload of `F32` and `Char` is where `value.narrow` says.
fn check_narrow() -> Result<(), LayoutError> {
    let (f, c) = (
        Value::F32(f32::from_bits(0x0102_0304)),
        Value::Char('\u{1F426}'),
    );
    // SAFETY: an `F32` and a `Char` have 4 initialised bytes at `NARROW`.
    let (fb, cb) = unsafe { (contract::narrow(&f), contract::narrow(&c)) };
    if fb != 0x0102_0304 {
        return Err(inconsistent("value.narrow of an f32", fb, 0x0102_0304));
    }
    if cb != '\u{1F426}' as u32 {
        return Err(inconsistent("value.narrow of a char", cb, 0x1F426));
    }
    Ok(())
}

/// A `Value` of each kind that holds a thin `Rc` has the pointer at `value.rc_word`, and the
/// object is `rc.data` bytes after it, whatever the type of the object (`Rc` puts the data after a
/// header whose size depends on the alignment of the type).
fn check_rc_word_and_data(rc_data: u64) -> Result<(), LayoutError> {
    let mut scratch = Scratch::default();
    let class = scratch.obj(crate::heap::ClassObj::one(
        colibri_check::types::TypeId(1),
        Value::Unit,
    ));
    let list = ListObj::new(Vec::new());
    let buf = BufObj::zeroed(ElemKind::I32, 2)
        .map_err(|_| LayoutError::Unsupported { what: "a buffer" })?;
    let dynv = Rc::new(DynVal {
        impl_id: 7,
        val: Value::Unit,
    });
    let sync = SyncHandle::params(AtomicArray::new(0));
    // The distance of each object from the pointer in its value.
    let distance = |v: &Value, obj: *const u8| -> u64 {
        // SAFETY: every value here holds a thin `Rc` in the 8 bytes at `WORD`, which are
        // initialised and only read, not followed.
        let word = unsafe { ptr_at(v, contract::WORD) };
        (obj as usize).wrapping_sub(word as usize) as u64
    };
    let guard_word_distance = {
        // SAFETY: `list` is live and `LIST_GUARD` is the offset of its `Rc<Guard>`, an
        // initialised pointer that is only read, not followed.
        let gw = unsafe {
            read_at::<*const u8>(Rc::as_ptr(&list).cast::<u8>(), contract::LIST_GUARD as i32)
        };
        (std::ptr::from_ref(list.guard()).cast::<u8>() as usize).wrapping_sub(gw as usize) as u64
    };
    let kinds: [(&'static str, u64); 7] = [
        (
            "rc.data of a class object",
            distance(
                &Value::Obj(Rc::clone(&class)),
                Rc::as_ptr(&class).cast::<u8>(),
            ),
        ),
        (
            "rc.data of a `some` object",
            distance(
                &Value::SomeObj(Rc::clone(&class)),
                Rc::as_ptr(&class).cast::<u8>(),
            ),
        ),
        (
            "rc.data of a list",
            distance(
                &Value::List(Rc::clone(&list)),
                Rc::as_ptr(&list).cast::<u8>(),
            ),
        ),
        (
            "rc.data of a buffer",
            distance(&Value::Buf(Rc::clone(&buf)), Rc::as_ptr(&buf).cast::<u8>()),
        ),
        (
            "rc.data of an interface value",
            distance(
                &Value::Dyn(Rc::clone(&dynv)),
                Rc::as_ptr(&dynv).cast::<u8>(),
            ),
        ),
        (
            "rc.data of a sync handle",
            distance(
                &Value::Sync(Rc::clone(&sync)),
                Rc::as_ptr(&sync).cast::<u8>(),
            ),
        ),
        ("rc.data of a guard", guard_word_distance),
    ];
    for (what, found) in kinds {
        if found != rc_data {
            return Err(LayoutError::Inconsistent {
                what,
                found,
                expected: rc_data,
            });
        }
    }
    Ok(())
}

/// The fat pointer of an `Rc<str>` inside a `Value`: `(ptr, len, data)`, the offsets from the
/// start of the value of the pointer to the `Rc`'s box and of the length, and the distance from
/// the pointer to the bytes of the string.
fn measure_str(heap: &probe::FoundHeap) -> Result<(u64, u64, u64), LayoutError> {
    const TEXT: &str = "colibri layout probe";
    let rc: Rc<str> = Rc::from(TEXT);
    let v = Value::Str(Rc::clone(&rc));
    let w = contract::WORD;
    // SAFETY: a `Str` holds an `Rc<str>`, two initialised words, at `WORD` and `WORD + 8`
    // (`SIZE` is 24); they are read as integers only.
    let words = unsafe {
        [
            read_at::<usize>(std::ptr::from_ref(&v).cast::<u8>(), w as i32),
            read_at::<usize>(std::ptr::from_ref(&v).cast::<u8>(), w as i32 + 8),
        ]
    };
    let which = match (words[0] == TEXT.len(), words[1] == TEXT.len()) {
        (true, false) => 1,
        (false, true) => 0,
        _ => return Err(LayoutError::Unsupported { what: "a string" }),
    };
    let (ptr_off, len_off) = (w + 8 * which, w + 8 * (1 - which));
    let data = (rc.as_ptr() as usize).wrapping_sub(words[which]);
    if !(16..=64).contains(&data) || data % 8 != 0 {
        return Err(LayoutError::Unsupported { what: "a string" });
    }
    // The count must be a whole aligned word of that header before it is read.
    let strong_at = usize::try_from(heap.rc_strong)
        .ok()
        .filter(|&s| s % 8 == 0 && s + 8 <= data)
        .ok_or(LayoutError::Unsupported { what: "a string" })?;
    // The pointer is the `Rc`'s box: its strong count is where the probe found it, and it is
    // 2 (`rc` and `v`).
    // SAFETY: the word at `ptr_off` of a live `Str` is the pointer to the `Rc`'s box (the
    // distance to the bytes was just checked to be that of a header: `data` bytes, 16 to 64,
    // a multiple of 8, the box being 8-aligned); the strong count is read at `strong_at`, an
    // aligned word inside that header (checked just above), an initialised count of the live box
    // that `rc` and `v` keep allocated.
    let strong = unsafe {
        let boxed = read_at::<*const u8>(std::ptr::from_ref(&v).cast::<u8>(), ptr_off as i32);
        read_at::<usize>(boxed, strong_at as i32)
    };
    if strong != Rc::strong_count(&rc) {
        return Err(inconsistent(
            "the strong count of a string",
            strong,
            Rc::strong_count(&rc) as u64,
        ));
    }
    Ok((ptr_off as u64, len_off as u64, data as u64))
}

/// A buffer read back through the offsets of the contract.
fn check_buf(heap: &probe::FoundHeap) -> Result<(), LayoutError> {
    let unsupported = || LayoutError::Unsupported { what: "a buffer" };
    let buf = BufObj::zeroed(ElemKind::I32, 6).map_err(|_| unsupported())?;
    buf.set(2, &Value::Int(-77)).map_err(|_| unsupported())?;
    let v = Value::Buf(Rc::clone(&buf));
    // SAFETY: `v` is a `Buf`: a thin `Rc` at `WORD`, whose object is `rc_data` bytes on (checked
    // against `Rc::as_ptr` before anything is read from it). Every offset is the contract's
    // `offset_of!` of a field of the live `BufObj` and it is read with the field's own type; the
    // block `ptr` names holds 6 `i32`, and element 2 is read from it only after `ptr` was found
    // to be the buffer's own block (`storage`, the same pointer).
    let (len, elem, before, e2) = unsafe {
        let w = ptr_at(&v, contract::WORD);
        let o = w.wrapping_offset(heap.rc_data as isize);
        if !std::ptr::eq(o, Rc::as_ptr(&buf).cast::<u8>()) {
            return Err(unsupported());
        }
        let ptr = read_at::<*const u8>(o, contract::BUF_PTR as i32);
        let storage = read_at::<*const u8>(o, contract::BUF_STORAGE as i32);
        if !std::ptr::eq(ptr, storage) {
            return Err(inconsistent(
                "buf.storage",
                storage as usize as u64,
                ptr as usize as u64,
            ));
        }
        (
            read_at::<usize>(o, contract::BUF_LEN as i32),
            read_at::<u8>(o, contract::BUF_ELEM as i32),
            read_at::<u8>(o, contract::BUF_FROZEN as i32),
            read_at::<i32>(ptr, 8),
        )
    };
    buf.freeze();
    // SAFETY: as above: the buffer is alive, and the frozen byte is a `bool` of its object.
    let after = unsafe {
        let o = ptr_at(&v, contract::WORD).wrapping_offset(heap.rc_data as isize);
        read_at::<u8>(o, contract::BUF_FROZEN as i32)
    };
    let checks: [(&'static str, u64, u64); 6] = [
        ("buf.len", len as u64, 6),
        ("buf.elem", u64::from(elem), ElemKind::I32 as u64),
        (
            "buf.ptr (element 2)",
            e2 as u32 as u64,
            (-77i32) as u32 as u64,
        ),
        ("buf.frozen (thawed)", u64::from(before), 0),
        ("buf.frozen (frozen)", u64::from(after), 1),
        (
            "buf.size",
            contract::BUF_SIZE as u64,
            std::mem::size_of::<BufObj>() as u64,
        ),
    ];
    for (what, found, expected) in checks {
        if found != expected {
            return Err(LayoutError::Inconsistent {
                what,
                found,
                expected,
            });
        }
    }
    Ok(())
}

/// An interface value read back through the offsets of the contract.
fn check_dyn(heap: &probe::FoundHeap) -> Result<(), LayoutError> {
    let inner = Value::Int(0x0102_0304_0506_0708);
    let rc = Rc::new(DynVal {
        impl_id: 0x0A0B_0C0D,
        val: inner,
    });
    let v = Value::Dyn(Rc::clone(&rc));
    // SAFETY: `v` is a `Dyn`: a thin `Rc` at `WORD`; the object is `rc_data` bytes on, checked
    // against `Rc::as_ptr` before it is read from. `impl_id` is a `u32` and `val` an `Int`
    // (a tag byte at its start and 8 initialised bytes at `WORD`), both inside the live
    // `DynVal`, at the offsets that `offset_of!` gives.
    let (id, tag, word) = unsafe {
        let o = ptr_at(&v, contract::WORD).wrapping_offset(heap.rc_data as isize);
        if !std::ptr::eq(o, Rc::as_ptr(&rc).cast::<u8>()) {
            return Err(LayoutError::Unsupported {
                what: "an interface value",
            });
        }
        let val = o.wrapping_add(contract::DYN_VAL);
        (
            read_at::<u32>(o, contract::DYN_IMPL_ID as i32),
            read_at::<u8>(val, 0),
            read_at::<u64>(val, contract::WORD as i32),
        )
    };
    let checks: [(&'static str, u64, u64); 3] = [
        ("dyn.impl_id", u64::from(id), 0x0A0B_0C0D),
        (
            "dyn.val (tag)",
            u64::from(tag),
            u64::from(contract::TAG_INT),
        ),
        ("dyn.val (payload)", word, 0x0102_0304_0506_0708),
    ];
    for (what, found, expected) in checks {
        if found != expected {
            return Err(LayoutError::Inconsistent {
                what,
                found,
                expected,
            });
        }
    }
    Ok(())
}

/// A `Value::Sync` handle and its payloads read back through the offsets of the contract: the
/// handle's `kind` and `payload`, then the cell's word, and the array's `len` and `cells`.
fn check_sync(heap: &probe::FoundHeap) -> Result<(), LayoutError> {
    let unsupported = || LayoutError::Unsupported {
        what: "a sync handle",
    };
    let cell = SyncHandle::atomic_with(sync::KIND_INT, &Value::Int(0x0102_0304_0506_0708))
        .ok_or_else(unsupported)?;
    let array = SyncHandle::params(AtomicArray::from_values(&[1.5, -2.0, 4.0]));
    let (vc, va) = (
        Value::Sync(Rc::clone(&cell)),
        Value::Sync(Rc::clone(&array)),
    );
    // SAFETY: each value is a `Sync`: a thin `Rc` at `WORD`, whose object (a live `SyncHandle`) is
    // `rc_data` bytes on, checked against `Rc::as_ptr` before anything is read from it. `kind` is
    // a `u32` and `payload` a pointer at the offsets that `offset_of!` gives, both initialised.
    // The payload of the cell is a live `AtomicCell` whose word is read at `BITS`; the payload of
    // the array is a live `AtomicArray`, whose `len` and `cells` are read at their offsets, and
    // `cells` names 3 initialised words, the third of which is read.
    let (ckind, cbits, akind, alen, a2) = unsafe {
        let handle = |v: &Value, rc: *const SyncHandle| -> Result<*const u8, LayoutError> {
            let o = ptr_at(v, contract::WORD).wrapping_offset(heap.rc_data as isize);
            if std::ptr::eq(o, rc.cast::<u8>()) {
                Ok(o)
            } else {
                Err(unsupported())
            }
        };
        let oc = handle(&vc, Rc::as_ptr(&cell))?;
        let oa = handle(&va, Rc::as_ptr(&array))?;
        let cp = read_at::<*const u8>(oc, SyncHandle::PAYLOAD as i32);
        let ap = read_at::<*const u8>(oa, SyncHandle::PAYLOAD as i32);
        let cells = read_at::<*const u64>(ap, AtomicArray::CELLS as i32);
        (
            read_at::<u32>(oc, SyncHandle::KIND as i32),
            read_at::<u64>(cp, AtomicCell::BITS as i32),
            read_at::<u32>(oa, SyncHandle::KIND as i32),
            read_at::<u64>(ap, AtomicArray::LEN as i32),
            read_at::<u64>(cells.cast::<u8>(), 16),
        )
    };
    // The ring: one element of two words pushed, the payload read back at the layout's offsets.
    let ring = RingBuf::new(
        8,
        RingShape::class(&[sync::KIND_INT, sync::KIND_FLOAT]).ok_or_else(unsupported)?,
    )
    .map_err(|_| unsupported())?;
    let rh = SyncHandle::ring(Arc::clone(&ring));
    let vr = Value::Sync(Rc::clone(&rh));
    if ring.try_push(&[7, 2.5f64.to_bits()]) != Ok(true) {
        return Err(unsupported());
    }
    // SAFETY: as for the cell and the array above, for a live `RingBuf` that the handle keeps
    // alive: `cap`, `mask`, `nfields`, `slots`, `tail` and `head` are initialised words at the
    // offsets that `offset_of!` gives, and `slots` names `cap * nfields` initialised words.
    let (rkind, rcap, rmask, rn, rtail, rhead, rslot0, rslot1) = unsafe {
        let o = ptr_at(&vr, contract::WORD).wrapping_offset(heap.rc_data as isize);
        if !std::ptr::eq(o, Rc::as_ptr(&rh).cast::<u8>()) {
            return Err(unsupported());
        }
        let rp = read_at::<*const u8>(o, SyncHandle::PAYLOAD as i32);
        let slots = read_at::<*const u64>(rp, RingBuf::SLOTS as i32);
        (
            read_at::<u32>(o, SyncHandle::KIND as i32),
            read_at::<u64>(rp, RingBuf::CAP as i32),
            read_at::<u64>(rp, RingBuf::MASK as i32),
            read_at::<u64>(rp, RingBuf::NFIELDS as i32),
            read_at::<u64>(rp, RingBuf::TAIL as i32),
            read_at::<u64>(rp, RingBuf::HEAD as i32),
            read_at::<u64>(slots.cast::<u8>(), 0),
            read_at::<u64>(slots.cast::<u8>(), 8),
        )
    };
    // The buffer slot: a buffer of three `f64` published and latched, then a second one, so that
    // the first goes into the queue; every word read back at the layout's offsets.
    let slot = SlotBuf::new(ElemKind::F64);
    let first = Published::from_bytes(ElemKind::F64, &[0u8; 24]).ok_or_else(unsupported)?;
    let first_at = first.as_ptr() as u64;
    let second = Published::from_bytes(ElemKind::F64, &[0u8; 8]).ok_or_else(unsupported)?;
    let second_at = second.as_ptr() as u64;
    let sh = SyncHandle::slot(Arc::clone(&slot));
    let vs = Value::Sync(Rc::clone(&sh));
    let read_slot = || -> Result<[u64; 11], LayoutError> {
        // SAFETY: as for the ring above, for a live `SlotBuf` that the handle keeps alive: every
        // word read is an initialised word at the offset that `offset_of!` gives, and `cur` and
        // `ret[0]` are the pointers of live `Published` buffers that the slot owns (when not
        // null), whose `ptr` and `len` are read.
        unsafe {
            let o = ptr_at(&vs, contract::WORD).wrapping_offset(heap.rc_data as isize);
            if !std::ptr::eq(o, Rc::as_ptr(&sh).cast::<u8>()) {
                return Err(unsupported());
            }
            let sp = read_at::<*const u8>(o, SyncHandle::PAYLOAD as i32);
            let cur = read_at::<*const u8>(sp, SlotBuf::CUR as i32);
            let ret0 = read_at::<*const u8>(sp, SlotBuf::RET as i32);
            let of = |p: *const u8, off: usize| {
                if p.is_null() {
                    0
                } else {
                    read_at::<u64>(p, off as i32)
                }
            };
            Ok([
                u64::from(read_at::<u32>(o, SyncHandle::KIND as i32)),
                read_at::<u64>(sp, SlotBuf::PENDING as i32),
                read_at::<u64>(sp, SlotBuf::CUR_PTR as i32),
                read_at::<u64>(sp, SlotBuf::CUR_LEN as i32),
                read_at::<u64>(sp, SlotBuf::SWAPPED as i32),
                of(cur, Published::PTR),
                of(cur, Published::LEN),
                read_at::<u64>(sp, SlotBuf::RET_TAIL as i32),
                read_at::<u64>(sp, SlotBuf::RET_HEAD as i32),
                of(ret0, Published::PTR),
                of(ret0, Published::LEN),
            ])
        }
    };
    if slot.publish(first) != Ok(false) || slot.latch() != Ok(true) {
        return Err(unsupported());
    }
    let one = read_slot()?;
    if slot.publish(second) != Ok(false) || slot.latch() != Ok(true) {
        return Err(unsupported());
    }
    let two = read_slot()?;
    let checks: [(&'static str, u64, u64); 27] = [
        (
            "sync.handle.kind (buffer slot)",
            one[0],
            u64::from(sync::KIND_BUFFER_SLOT),
        ),
        ("sync.buffer_slot.pending (after a latch)", one[1], 0),
        ("sync.buffer_slot.cur_ptr", one[2], first_at),
        ("sync.buffer_slot.cur_len", one[3], 3),
        ("sync.buffer_slot.swapped", one[4], 1),
        ("sync.buffer_slot.cur, pub_ptr", one[5], first_at),
        ("sync.buffer_slot.cur, pub_len", one[6], 3),
        ("sync.buffer_slot.ret_tail (before a give-back)", one[7], 0),
        ("sync.buffer_slot.ret_head", one[8], 0),
        ("sync.buffer_slot.cur_ptr (second)", two[2], second_at),
        ("sync.buffer_slot.cur_len (second)", two[3], 1),
        ("sync.buffer_slot.ret_tail (after a give-back)", two[7], 1),
        ("sync.buffer_slot.ret, pub_ptr (place 0)", two[9], first_at),
        ("sync.buffer_slot.ret, pub_len (place 0)", two[10], 3),
        (
            "sync.handle.kind (ring)",
            u64::from(rkind),
            u64::from(sync::KIND_RING),
        ),
        ("sync.ring.cap", rcap, 8),
        ("sync.ring.mask", rmask, 7),
        ("sync.ring.nfields", rn, 2),
        ("sync.ring.tail (after a push)", rtail, 1),
        ("sync.ring.head", rhead, 0),
        ("sync.ring.slots (word 0 of slot 0)", rslot0, 7),
        (
            "sync.ring.slots (word 1 of slot 0)",
            rslot1,
            2.5f64.to_bits(),
        ),
        (
            "sync.handle.kind (cell)",
            u64::from(ckind),
            u64::from(sync::KIND_INT),
        ),
        ("sync.atomic_cell.bits", cbits, 0x0102_0304_0506_0708),
        (
            "sync.handle.kind (array)",
            u64::from(akind),
            u64::from(sync::KIND_PARAMS),
        ),
        ("sync.atomic_array.len", alen, 3),
        ("sync.atomic_array.cells (element 2)", a2, 4.0f64.to_bits()),
    ];
    for (what, found, expected) in checks {
        if found != expected {
            return Err(LayoutError::Inconsistent {
                what,
                found,
                expected,
            });
        }
    }
    Ok(())
}

/// The frozen bit of a guard is `guard.frozen_mask` of the word at `guard.iterations`, and an
/// idle list has none of it.
fn check_guard_frozen(heap: &probe::FoundHeap) -> Result<(), LayoutError> {
    let list = ListObj::new(vec![Value::Int(1)]);
    let guard = std::ptr::from_ref(list.guard()).cast::<u8>();
    // SAFETY: `list` is alive; its `Rc<Guard>` is the word at `LIST_GUARD` of the object (an
    // initialised pointer, the contract's `offset_of!`), only read here, not followed.
    let gw = unsafe {
        read_at::<*const u8>(Rc::as_ptr(&list).cast::<u8>(), contract::LIST_GUARD as i32)
    };
    let g = gw.wrapping_offset(heap.rc_data as isize);
    if !std::ptr::eq(g, guard) {
        return Err(LayoutError::Unsupported { what: "a guard" });
    }
    // Only a `u32` field of the guard is read: the rest of it may hold uninitialised bytes (the
    // length of a `None` place name).
    let held = usize::try_from(heap.guard_held).ok();
    if held != Some(contract::GUARD_ITERATIONS) && held != Some(contract::GUARD_PLACES) {
        return Err(LayoutError::Unsupported { what: "a guard" });
    }
    // SAFETY: `g` is the live guard of `list` (checked just above against `list.guard()`), and
    // `guard_held` is the offset of one of its two `u32` fields (checked too, `offset_of!`):
    // initialised and aligned.
    let read = || unsafe { read_at::<u32>(g, heap.guard_held) };
    let idle = read();
    list.freeze();
    // Freezing sets the bit and counts one hold that is never released: the other bits are the
    // holds, and compiled code tests the bit alone.
    let frozen = read() & contract::GUARD_FROZEN;
    for (what, found, expected) in [
        ("guard.iterations (idle)", idle, 0),
        ("guard.frozen_mask", frozen, contract::GUARD_FROZEN),
    ] {
        if found != expected {
            return Err(LayoutError::Inconsistent {
                what,
                found: u64::from(found),
                expected: u64::from(expected),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    fn running() -> &'static Layout {
        Layout::running().expect("the layout of the running binary")
    }

    fn entry(l: &Layout, name: &str) -> u64 {
        l.get(name).unwrap_or_else(|| panic!("no entry `{name}`"))
    }

    /// The numbers of the running layout agree with the ones that `offset_of!` and `size_of` give
    /// for the types that are ours, and with a second, independent measurement of the `Rc`
    /// (`Rc::as_ptr` against the word a value holds), where both apply.
    #[test]
    fn the_running_layout_agrees_with_offset_of_and_the_probe() {
        let l = running();
        // `repr(C)` types with public fields: `offset_of!` right here.
        assert_eq!(entry(l, "dyn.impl_id"), offset_of!(DynVal, impl_id) as u64);
        assert_eq!(entry(l, "dyn.val"), offset_of!(DynVal, val) as u64);
        assert_eq!(std::mem::size_of::<DynVal>(), 32);
        // The others through the crate's own `offset_of!` constants.
        use crate::heap::{guard_offsets as g, obj_offsets as o};
        assert_eq!(entry(l, "class.ty"), o::TY as u64);
        assert_eq!(entry(l, "class.len"), o::LEN as u64);
        assert_eq!(entry(l, "class.frozen"), o::FROZEN as u64);
        assert_eq!(entry(l, "class.fields"), o::FIELDS as u64);
        assert_eq!(entry(l, "class.inline"), crate::objfields::INLINE as u64);
        assert_eq!(entry(l, "list.len"), crate::listbody::LEN as u64);
        assert_eq!(entry(l, "list.ptr"), crate::listbody::PTR as u64);
        assert_eq!(entry(l, "list.guard"), g::LIST_GUARD as u64);
        assert_eq!(entry(l, "guard.iterations"), g::ITERATIONS as u64);
        assert_eq!(entry(l, "guard.places"), g::PLACES as u64);
        assert_eq!(entry(l, "buf.ptr"), crate::buf::PTR as u64);
        assert_eq!(entry(l, "buf.len"), crate::buf::LEN as u64);
        assert_eq!(entry(l, "buf.elem"), crate::buf::ELEM as u64);
        assert_eq!(entry(l, "buf.frozen"), crate::buf::FROZEN as u64);
        assert_eq!(entry(l, "buf.storage"), crate::buf::STORAGE as u64);
        assert_eq!(entry(l, "buf.size"), std::mem::size_of::<BufObj>() as u64);
        // The numbers the task names for a buffer.
        let buf: Vec<u64> = ["ptr", "len", "elem", "frozen", "storage", "size"]
            .iter()
            .map(|f| entry(l, &format!("buf.{f}")))
            .collect();
        assert_eq!(buf, [0, 8, 16, 17, 24, 32]);
        assert_eq!(entry(l, "value.size"), std::mem::size_of::<Value>() as u64);
        assert_eq!(
            entry(l, "value.align"),
            std::mem::align_of::<Value>() as u64
        );
        for (name, kind, stride) in [
            ("f32", ElemKind::F32, 4),
            ("f64", ElemKind::F64, 8),
            ("i32", ElemKind::I32, 4),
            ("i64", ElemKind::I64, 8),
            ("u8", ElemKind::U8, 1),
        ] {
            assert_eq!(entry(l, &format!("buf.kind.{name}")), kind as u64);
            assert_eq!(entry(l, &format!("buf.stride.{name}")), stride);
        }
        let kinds = l
            .entries()
            .iter()
            .filter(|e| e.name.starts_with("buf.kind."));
        assert_eq!(kinds.count(), ElemKind::ALL.len());
        // The `Rc`: measured by the probe, and again here from a value and `Rc::as_ptr`. Its
        // counts are not in the contract.
        let (_, data) = probe::probe_rc().expect("the Rc layout");
        assert_eq!(entry(l, "rc.data"), data as u64);
        assert!(l.entries().iter().all(|e| !e.name.contains("strong")));
        let rc = Rc::new(DynVal {
            impl_id: 0,
            val: Value::Unit,
        });
        let v = Value::Dyn(Rc::clone(&rc));
        // SAFETY: a `Dyn` holds a thin `Rc` in the 8 initialised bytes at `WORD`; only read.
        let word = unsafe { ptr_at(&v, contract::WORD) };
        assert_eq!(
            Rc::as_ptr(&rc) as usize - word as usize,
            entry(l, "rc.data") as usize
        );
        // A string: pointer then length (what `std` happens to do today), and the data after a
        // header as far as `rc.data`.
        assert_eq!(entry(l, "str.ptr"), 8);
        assert_eq!(entry(l, "str.len"), 16);
        assert_eq!(entry(l, "str.data"), entry(l, "rc.data"));
        assert_eq!(entry(l, "value.rc_word"), contract::WORD as u64);
        // The tags are the declared ones, for every variant the entries name.
        for (name, tag) in [
            ("tag.unit", contract::TAG_UNIT),
            ("tag.bool", contract::TAG_BOOL),
            ("tag.int", contract::TAG_INT),
            ("tag.u64", contract::TAG_U64),
            ("tag.ptr", contract::TAG_PTR),
            ("tag.float", contract::TAG_FLOAT),
            ("tag.f32", contract::TAG_F32),
            ("tag.char", contract::TAG_CHAR),
            ("tag.str", contract::TAG_STR),
            ("tag.enum", contract::TAG_ENUM),
            ("tag.list", contract::TAG_LIST),
            ("tag.obj", contract::TAG_OBJ),
            ("tag.some_obj", contract::TAG_SOME_OBJ),
            ("tag.dyn", contract::TAG_DYN),
            ("tag.buf", contract::TAG_BUF),
        ] {
            assert_eq!(entry(l, name), u64::from(tag), "{name}");
        }
        assert_eq!(entry(l, "guard.frozen_mask"), 1 << 31);
    }

    /// `DynVal` is `repr(C)`: the fields are where `offset_of!` says on a live object, and the
    /// object is not smaller than the contract.
    #[test]
    fn dyn_val_is_laid_out_as_repr_c() {
        let d = DynVal {
            impl_id: 5,
            val: Value::Int(9),
        };
        let base = std::ptr::from_ref(&d) as usize;
        assert_eq!(std::ptr::from_ref(&d.impl_id) as usize - base, 0);
        assert_eq!(std::ptr::from_ref(&d.val) as usize - base, 8);
        assert_eq!(std::mem::size_of::<DynVal>(), 32);
    }

    /// The hash function and the encoding are fixed: a small list whose hash was computed by an
    /// independent FNV-1a over the bytes below (a script, not this code).
    ///
    /// This must never change. If it fails, `to_bytes` or `hash` changed, which makes every
    /// recorded layout unreadable: bump `VERSION` and say so in the PR, do not edit the number.
    #[test]
    fn the_encoding_and_the_hash_function_are_fixed() {
        let l = Layout {
            entries: vec![
                Entry {
                    name: "a".into(),
                    value: 1,
                },
                Entry {
                    name: "b.c".into(),
                    value: 0x0102_0304_0506_0708,
                },
            ],
        };
        let bytes = [
            2, 0, 0, 0, // two entries
            1, 0, 0, 0, b'a', 1, 0, 0, 0, 0, 0, 0, 0, // "a" = 1
            3, 0, 0, 0, b'b', b'.', b'c', 8, 7, 6, 5, 4, 3, 2,
            1, // "b.c" = 0x0102030405060708
        ];
        assert_eq!(l.to_bytes(), bytes);
        assert_eq!(l.hash(), 0x311a_81af_79c4_7d78);
        assert_eq!(Layout::new().hash(), {
            // 4 bytes of zero, folded by hand: the hash of an empty list.
            let mut h = FNV_OFFSET;
            for _ in 0..4 {
                h = h.wrapping_mul(FNV_PRIME);
            }
            h
        });
        assert_eq!(Layout::from_bytes(&bytes).unwrap(), l);
    }

    /// The hash of the running layout, pinned.
    ///
    /// It may change, and only on purpose: when a number of the contract changes (a field
    /// moves, a `repr(C)` type grows, a tag is renumbered, the standard library lays out `Rc`
    /// differently) or an entry is added (row 7b adds its own to a clone, not to this list;
    /// a new core entry, such as row 7c's `sync.*` ones, is a change of the contract). Then compiled code built before is refused,
    /// which is the point. Update `GOLDEN`, and `GOLDEN_ENTRIES`, in the same commit as the change,
    /// and say why in its message. It does not depend on the platform or the compiler version: a
    /// change of this number between two machines is a layout that differs. (The value below was
    /// also computed from the failure message's list by an FNV-1a written apart from this code.)
    const GOLDEN: u64 = 0xc87d_1981_d3b6_182d;
    const GOLDEN_ENTRIES: usize = 90;

    #[test]
    fn the_hash_of_the_running_layout_is_the_pinned_one() {
        let l = running();
        assert_eq!(l.entries().len(), GOLDEN_ENTRIES);
        assert_eq!(l.hash(), GOLDEN, "{:#x}: {}", l.hash(), dump(l));
    }

    fn dump(l: &Layout) -> String {
        l.entries()
            .iter()
            .map(|e| format!("{}={}", e.name, e.value))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// A recorded layout that differs in one number from the running one is refused, whichever
    /// number it is, and the error names that field and both values.
    #[test]
    fn a_changed_number_is_refused_and_named() {
        let l = running();
        assert_eq!(l.compare(l), Ok(()));
        for (i, e) in l.entries().iter().enumerate() {
            let mut altered = l.clone();
            altered.entries[i].value = e.value + 8;
            let err = altered.compare(l).expect_err(&e.name);
            assert_eq!(
                err,
                Mismatch::Value {
                    name: e.name.clone(),
                    recorded: e.value + 8,
                    running: e.value,
                }
            );
            let text = err.to_string();
            assert!(text.contains(&format!("`{}`", e.name)), "{text}");
            assert!(text.contains(&(e.value + 8).to_string()), "{text}");
            assert!(text.contains(&e.value.to_string()), "{text}");
            // The hash differs too, so a changed object is caught even by the hash alone.
            assert_ne!(altered.hash(), l.hash(), "{}", e.name);
        }
    }

    /// An entry that only one side has is refused and named, an extension (the `io.` and `sync.`
    /// entries of later rows) changes the hash, and the order is part of the hash.
    #[test]
    fn missing_and_extra_entries_and_order() {
        let l = running();
        let mut ext = l.clone();
        ext.push("io.abi", 1).unwrap();
        assert_ne!(ext.hash(), l.hash());
        assert_eq!(
            ext.compare(l),
            Err(Mismatch::NotRunning {
                name: "io.abi".into(),
                recorded: 1
            })
        );
        assert_eq!(
            l.compare(&ext),
            Err(Mismatch::NotRecorded {
                name: "io.abi".into(),
                running: 1
            })
        );
        assert_eq!(ext.compare(&ext), Ok(()));
        assert!(ext.compare(l).unwrap_err().to_string().contains("io.abi"));
        let mut swapped = l.clone();
        swapped.entries.swap(0, 1);
        assert_ne!(swapped.hash(), l.hash());
        assert_eq!(swapped.compare(l), Ok(()), "compare is by name");
        assert_eq!(
            ext.push("io.abi", 2),
            Err(LayoutError::Duplicate("io.abi".into()))
        );
    }

    /// `check_recorded`: what `activate` does with the numbers and the hash an object carries.
    #[test]
    fn a_recorded_layout_is_checked_against_the_running_one() {
        let l = running();
        assert_eq!(check_recorded(l, l.hash()), Ok(()));
        let bytes = l.to_bytes();
        let back = Layout::from_bytes(&bytes).unwrap();
        assert_eq!(&back, l);
        assert_eq!(check_recorded(&back, l.hash()), Ok(()));
        // A hash that is not the numbers' own: a damaged object.
        assert_eq!(
            check_recorded(l, l.hash() ^ 1),
            Err(Mismatch::Hash {
                claimed: l.hash() ^ 1,
                computed: l.hash()
            })
        );
        // A build with another `Rc` header: refused, naming `rc.data`, with the numbers.
        let mut other = l.clone();
        let i = other
            .entries
            .iter()
            .position(|e| e.name == "rc.data")
            .unwrap();
        other.entries[i].value = 24;
        let err = check_recorded(&other, other.hash()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "layout mismatch in `rc.data`: the compiled code was built for 24, this runtime has 16"
        );
    }

    #[test]
    fn bytes_that_are_not_a_layout_are_refused() {
        let good = running().to_bytes();
        for cut in [0, 3, 5, good.len() - 1] {
            assert!(matches!(
                Layout::from_bytes(&good[..cut]),
                Err(LayoutError::Malformed(_))
            ));
        }
        let mut extra = good.clone();
        extra.push(0);
        assert!(matches!(
            Layout::from_bytes(&extra),
            Err(LayoutError::Malformed(_))
        ));
        let dup = Layout::from_bytes(&[
            2, 0, 0, 0, 1, 0, 0, 0, b'a', 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, b'a', 0, 0, 0, 0, 0,
            0, 0, 0,
        ]);
        assert!(matches!(dup, Err(LayoutError::Duplicate(_))));
        let not_utf8 = Layout::from_bytes(&[1, 0, 0, 0, 1, 0, 0, 0, 0xff, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(matches!(not_utf8, Err(LayoutError::Malformed(_))));
    }

    /// The running layout is made once, and its names are distinct `kind.field` words.
    #[test]
    fn the_running_layout_is_made_once_and_its_names_are_distinct() {
        assert!(std::ptr::eq(running(), running()));
        assert_eq!(Layout::measure().unwrap(), *running());
        let l = running();
        let mut names: Vec<&str> = l.entries().iter().map(|e| e.name.as_str()).collect();
        assert!(names.iter().all(|n| well_formed(n)), "{names:?}");
        assert_eq!(names[0], "format.version");
        // None of them is an extension's (`io.*`), and the only `sync.*` entries are the handle
        // and the payloads of rows 7c and 10.
        assert!(names.iter().all(|n| !n.starts_with("io.")));
        assert!(names.iter().filter(|n| n.starts_with("sync.")).all(|n| {
            [
                "sync.handle.",
                "sync.atomic_cell.",
                "sync.atomic_array.",
                "sync.ring.",
                "sync.buffer_slot.",
                "sync.kind.",
            ]
            .iter()
            .any(|p| n.starts_with(p))
        }));
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), l.entries().len());
    }

    /// The read-back checks refuse a heap that is not the one measured: a strong count read from
    /// the wrong word, an object found at the wrong distance, a guard word that is not the
    /// iteration count. (Each edit moves a read onto other bytes of the same object, or is
    /// refused before any read: Miri runs this test.)
    #[test]
    fn the_read_back_checks_refuse_a_heap_that_is_not_the_measured_one() {
        let heap = probe::get().and_then(|f| f.heap).expect("the heap layout");
        assert_eq!(measure_str(&heap).map(|_| ()), Ok(()));
        assert_eq!(check_buf(&heap), Ok(()));
        assert_eq!(check_dyn(&heap), Ok(()));
        assert_eq!(check_guard_frozen(&heap), Ok(()));
        let wrong_strong = probe::FoundHeap {
            rc_strong: heap.rc_strong + 8,
            ..heap
        };
        assert!(matches!(
            measure_str(&wrong_strong),
            Err(LayoutError::Inconsistent { .. })
        ));
        let wrong_data = probe::FoundHeap {
            rc_data: heap.rc_data + 8,
            ..heap
        };
        assert!(check_buf(&wrong_data).is_err());
        assert!(check_dyn(&wrong_data).is_err());
        let wrong_guard = probe::FoundHeap {
            guard_held: heap.guard_held + 4,
            ..heap
        };
        assert_eq!(
            check_guard_frozen(&wrong_guard),
            Err(LayoutError::Inconsistent {
                what: "guard.frozen_mask",
                found: 0,
                expected: 1 << 31
            })
        );
        assert_eq!(check_rc_word_and_data(16), Ok(()));
        assert_eq!(
            check_rc_word_and_data(24),
            Err(LayoutError::Inconsistent {
                what: "rc.data of a class object",
                found: 16,
                expected: 24
            })
        );
    }

    /// `push` adds only extension entries (`io.*`, `sync.*`) with well-formed names: an extension
    /// cannot add or shadow a core entry, and a name the encoding would carry badly is refused.
    #[test]
    fn push_takes_only_extension_names() {
        let mut l = running().clone();
        assert_eq!(l.push("io.abi", 1), Ok(()));
        assert_eq!(l.push("sync.extra.word", 16), Ok(()));
        // A core entry of the `sync.` family cannot be pushed again, whatever its number.
        assert_eq!(
            l.push("sync.atomic_cell.bits", 0),
            Err(LayoutError::Duplicate("sync.atomic_cell.bits".into()))
        );
        for bad in [
            "rc.data",
            "rc.strong",
            "buf.len2",
            "io",
            "io.",
            ".io.abi",
            "io..abi",
            "IO.abi",
            "io.Abi",
            "io.a-b",
            "io.a b",
            "ioo.abi",
            "",
        ] {
            assert_eq!(
                l.push(bad, 1),
                Err(LayoutError::Name(bad.to_owned())),
                "{bad}"
            );
        }
        let long = format!("io.{}", "a".repeat(MAX_NAME - 2));
        assert_eq!(l.push(long.clone(), 1), Err(LayoutError::Name(long)));
        let longest = format!("io.{}", "a".repeat(MAX_NAME - 3));
        assert_eq!(l.push(longest, 1), Ok(()));
        assert_eq!(
            l.push("io.abi", 2),
            Err(LayoutError::Duplicate("io.abi".into()))
        );
        assert_eq!(l.get("io.abi"), Some(1));
        assert!(
            LayoutError::Name("x".into())
                .to_string()
                .contains("`io.` or `sync.`")
        );
    }

    /// The read-back checks of strings and guards refuse an offset they cannot read safely
    /// before reading it (Miri runs this test: a read past the header of the string's `Rc`, or
    /// into the place name of the guard, would be reported).
    #[test]
    fn unsafe_offsets_are_refused_before_they_are_read() {
        let heap = probe::get().and_then(|f| f.heap).expect("the heap layout");
        for rc_strong in [-8, 4, 16, 24, 64] {
            assert_eq!(
                measure_str(&probe::FoundHeap { rc_strong, ..heap }),
                Err(LayoutError::Unsupported { what: "a string" }),
                "{rc_strong}"
            );
        }
        for guard_held in [-4, 2, 8, 16, 24] {
            assert_eq!(
                check_guard_frozen(&probe::FoundHeap { guard_held, ..heap }),
                Err(LayoutError::Unsupported { what: "a guard" }),
                "{guard_held}"
            );
        }
        for rc_data in [0, 8, 24, -16] {
            assert_eq!(
                check_guard_frozen(&probe::FoundHeap { rc_data, ..heap }),
                Err(LayoutError::Unsupported { what: "a guard" }),
                "{rc_data}"
            );
        }
    }
}
