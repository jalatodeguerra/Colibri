//! The probe of the layout that compiled code relies on: what a `Value`, an `Rc`, a class object,
//! a list and a guard look like in the running binary, read back from live objects.
//!
//! It began in the native tier of `colibri-vm` and lives here so that a runtime built without
//! `native` has it too: the ahead-of-time layout contract (`crate::layout`, real-time design
//! 7.4.6) is built from the same measurements, and the native tier uses them from here
//! unchanged. Only targets with 64-bit pointers have it, as for `value::layout`.
//!
//! # The contract
//!
//! It is written down in `crate::value::layout` (read that first): a `Value` is 24 bytes,
//! `repr(u8)`, its first byte is the tag (the declaration index of the variant), `Int` and `Float`
//! keep their 8 bytes at offset 8, `Bool` its byte at offset 1, the `Rc` of a `List` is the word at
//! offset 8, every plain scalar has a tag below `FIRST_BOXED` and letting one go is writing the
//! unit tag. The build checks what a constant can read, `colibri-core`'s tests the rest.
//!
//! Nothing about the heap is assumed without the probe: the layout of an `Rc`, of a `ListObj`, of a
//! `ClassObj` and of a `Guard` (offsets from the object, `value::layout`) is read back by [`probe_heap`] and
//! compiled code uses what it found ([`FoundHeap`]); where an `Rc`'s count is, and how far the `Rc`'s pointer is
//! from the object, is something only the probe knows ([`probe_rc`]). No `rustc` version is
//! involved anywhere: the standard library's `Rc` is measured, never assumed.
//!
//! # The probe
//!
//! [`probe`] builds one value of each variant that native code touches and reads it back through
//! the offsets that compiled code will use. It runs once per process ([`get`]). When it finds
//! anything else, [`get`] is `None` and native code is compiled without an inline access of a
//! value in memory: every register in memory goes through the helpers, which are Rust and need no
//! layout (leaf loops are not compiled at all). A layout that is not the one assumed makes native
//! code slower, never wrong.
//!
//! The offsets and tags compiled code uses are the fields of [`Found`], read from the probe, never
//! the constants of the contract directly, so that what was checked is what is emitted.
//!
//! The names `Found` and `FoundHeap` are what the probe found; `colibri-vm`'s native tier calls
//! them `Layout` and `Heap`. `crate::layout::Layout` is the published description built on top.

use std::rc::Rc;
use std::sync::OnceLock;

use crate::heap::{ClassObj, ListObj};
use crate::value::{Value, layout as contract};
use colibri_check::types::TypeId;

/// Where the parts of a `Value` are, as the probe found them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Found {
    pub tag_unit: u8,
    pub tag_int: u8,
    pub tag_float: u8,
    pub tag_bool: u8,
    pub tag_list: u8,
    /// Every tag below this is a plain scalar (nothing to release), every other tag is not.
    pub first_boxed: u8,
    /// The offset of the payload of `Int` and `Float`, and of the word of a `List`.
    pub word: i32,
    /// The offset of the payload of `Bool`.
    pub byte: i32,
    /// The size of a `Value`: the stride of the register file and of a list's buffer.
    pub size: i64,
    /// Objects, lists and reference counts, when the probe of the heap found what was assumed;
    /// without it, only the scalar and register parts above may be used inline.
    pub heap: Option<FoundHeap>,
}

/// Where the parts of a class object, a list and an `Rc` are, as the probe found them (see
/// `crate::value::layout` for what each one means). Offsets from the `Rc`'s word (the one a
/// `Value` holds at `Found::word`) are named `rc_*`; the others are from the object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FoundHeap {
    pub tag_obj: u8,
    pub tag_some_obj: u8,
    /// From the `Rc`'s word: the strong count (a `usize`), and the object.
    pub rc_strong: i32,
    pub rc_data: i32,
    /// A class object: the borrow flag (`i32`), the number of fields (`u32`), the frozen flag (a
    /// byte), where the fields start, and how many fit there before they are in a block that the
    /// word at `obj_fields` points to.
    pub obj_borrow: i32,
    pub obj_len: i32,
    pub obj_frozen: i32,
    pub obj_fields: i32,
    pub obj_inline: u32,
    /// A list: the borrow flag (`isize`), the length and the capacity (`usize`), the buffer, and
    /// the `Rc<Guard>` of the list.
    pub list_borrow: i32,
    pub list_len: i32,
    pub list_cap: i32,
    pub list_ptr: i32,
    pub list_guard: i32,
    /// From the guard's object: the 8 bytes that are 0 when the list may be changed.
    pub guard_held: i32,
}

impl FoundHeap {
    /// The tags whose payload is a thin `Rc` that lets go of a reference by counting down: the
    /// only ones an inline copy or drop may touch (bit `tag` of the mask).
    pub fn rc_tag_mask(&self) -> u32 {
        (1 << self.tag_obj) | (1 << self.tag_some_obj) | (1 << contract::TAG_LIST)
    }
}

/// The tag byte of `v`: the contract's own read (`value::layout::tag_byte`), which is safe.
pub(crate) fn tag_of(v: &Value) -> u8 {
    contract::tag_byte(v)
}

/// The 8 bytes at `off` of `v`.
///
/// # Safety
/// `v` must have 8 initialised bytes at `off` (`Int`, `Float`, `List`), `off + 8 <= 24`.
unsafe fn word_at(v: &Value, off: usize) -> i64 {
    // SAFETY: the caller's: the 8 bytes are in the value and initialised.
    unsafe {
        std::ptr::from_ref(v)
            .cast::<u8>()
            .add(off)
            .cast::<i64>()
            .read()
    }
}

/// The byte at `off` of `v`.
///
/// # Safety
/// `v` must have an initialised byte at `off` (`Bool`), `off < 24`.
unsafe fn byte_at(v: &Value, off: usize) -> u8 {
    // SAFETY: the caller's.
    unsafe { std::ptr::from_ref(v).cast::<u8>().add(off).read() }
}

/// The layout, checked by building a value of each kind and reading it back through the offsets
/// that compiled code uses. `None` when it is not the one assumed.
pub(crate) fn probe() -> Option<Found> {
    if std::mem::size_of::<Value>() != contract::SIZE
        || std::mem::align_of::<Value>() != contract::ALIGN
        || std::mem::size_of::<Option<Value>>() != contract::SIZE
    {
        return None;
    }
    let lay = Found {
        tag_unit: 0,
        tag_int: 0,
        tag_float: 0,
        tag_bool: 0,
        tag_list: 0,
        first_boxed: contract::FIRST_BOXED,
        word: contract::WORD as i32,
        byte: contract::BYTE as i32,
        size: contract::SIZE as i64,
        heap: None,
    };
    let (word, byte) = (lay.word as usize, lay.byte as usize);
    let int = Value::Int(0x0102_0304_0506_0708);
    let float = Value::Float(1.5);
    let (yes, no) = (Value::Bool(true), Value::Bool(false));
    // SAFETY: `int` and `float` have their payload at `word`, `yes` and `no` at `byte`.
    let scalars = unsafe {
        word_at(&int, word) == 0x0102_0304_0506_0708
            && word_at(&float, word) == 1.5f64.to_bits() as i64
            && byte_at(&yes, byte) == 1
            && byte_at(&no, byte) == 0
    };
    // A list is told from another by the word at `word`, and a clone of it is told from neither.
    let list = ListObj::new(Vec::new());
    let (a, a2, b) = (
        Value::List(std::rc::Rc::clone(&list)),
        Value::List(list),
        Value::List(ListObj::new(Vec::new())),
    );
    // SAFETY: all three are `List`s, a thin pointer at `word`.
    let lists = unsafe {
        word_at(&a, word) == word_at(&a2, word)
            && word_at(&a, word) != word_at(&b, word)
            && word_at(&a, word) != 0
    };
    let lay = Found {
        tag_unit: tag_of(&Value::Unit),
        tag_int: tag_of(&int),
        tag_float: tag_of(&float),
        tag_bool: tag_of(&yes),
        tag_list: tag_of(&a),
        ..lay
    };
    // The tags are the ones the contract declares, are all different, and plain scalars are
    // exactly the tags below `first_boxed`.
    let declared = lay.tag_unit == contract::TAG_UNIT
        && lay.tag_int == contract::TAG_INT
        && lay.tag_float == contract::TAG_FLOAT
        && lay.tag_bool == contract::TAG_BOOL
        && lay.tag_list == contract::TAG_LIST
        && tag_of(&no) == lay.tag_bool;
    let plain = [
        Value::Unit,
        Value::Bool(false),
        Value::Int(0),
        Value::U64(0),
        Value::Ptr(0),
        Value::Float(0.0),
        Value::F32(0.0),
        Value::Char('a'),
    ];
    let boxed = [
        Value::str(""),
        Value::bytes(b""),
        a.clone(),
        Value::tuple(vec![]),
    ];
    let split = plain.iter().all(|v| tag_of(v) < lay.first_boxed)
        && boxed.iter().all(|v| tag_of(v) >= lay.first_boxed);
    let distinct = lay.tag_int != lay.tag_float
        && lay.tag_int != lay.tag_bool
        && lay.tag_float != lay.tag_bool
        && lay.tag_list != lay.tag_int
        && lay.tag_list != lay.tag_float
        && lay.tag_list != lay.tag_bool;
    (scalars && lists && declared && split && distinct).then_some(Found {
        heap: probe_heap(&lay),
        ..lay
    })
}

/// The word at `off` of `v` as a pointer (the `Rc` of a `List`, `Obj`, `SomeObj`).
///
/// # Safety
/// `v` must have a pointer in the 8 initialised bytes at `off` (`off + 8 <= 24`). The pointer is
/// only read, not followed.
pub(crate) unsafe fn ptr_at(v: &Value, off: usize) -> *const u8 {
    // SAFETY: the caller's.
    unsafe {
        std::ptr::from_ref(v)
            .cast::<u8>()
            .add(off)
            .cast::<*const u8>()
            .read()
    }
}

/// `T` at `off` of the object at `obj`, read the way compiled code reads it.
///
/// # Safety
/// `obj + off` must be an initialised, aligned `T` inside a live allocation (`obj` is an object,
/// the start of an `Rc`'s data or of its box, or a block that `check_heap` found to be the real
/// one; `off` is inside what [`offsets_inside`] says).
pub(crate) unsafe fn read_at<T: Copy>(obj: *const u8, off: i32) -> T {
    // SAFETY: the caller's.
    unsafe { obj.offset(off as isize).cast::<T>().read() }
}

/// The class objects a probe builds: a program never sees them, so they are discarded (which is
/// what lets one go without a release) when the probe is done, whichever way it ends.
#[derive(Default)]
pub(crate) struct Scratch(Vec<Rc<ClassObj>>);

impl Scratch {
    pub(crate) fn obj(&mut self, o: Rc<ClassObj>) -> Rc<ClassObj> {
        self.0.push(Rc::clone(&o));
        o
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        for o in &self.0 {
            o.discard();
        }
    }
}

/// Where a reference count and an object are in an `Rc`: `(strong, data)` from the `Rc`'s word, or
/// `None`. The count is found by experiment: the offset that reads the strong count as it is
/// changed (n, then n + 1, then n - 1, with two weak references alive, so that the weak count, whatever its
/// encoding, is not mistaken for it); the object is where `Rc::as_ptr` says.
pub(crate) fn probe_rc() -> Option<(i32, i32)> {
    let mut scratch = Scratch::default();
    let rc: Rc<ClassObj> = scratch.obj(ClassObj::one(TypeId(1), Value::Int(1)));
    let v = Value::Obj(Rc::clone(&rc));
    let mut extra: Vec<Rc<ClassObj>> = (0..3).map(|_| Rc::clone(&rc)).collect();
    let _weak = [Rc::downgrade(&rc), Rc::downgrade(&rc)];
    // SAFETY: `v` is an `Obj`: an `Rc` pointer at `WORD` (checked by `probe` before this runs: it
    // reads the word of a `List`, the same place), 8 initialised bytes of the 24.
    let word = unsafe { ptr_at(&v, contract::WORD) };
    let data = (Rc::as_ptr(&rc) as usize).checked_sub(word as usize)?;
    if !(16..=64).contains(&data) || data % 8 != 0 {
        return None;
    }
    let n = Rc::strong_count(&rc);
    let counts_at = |extra: &mut Vec<Rc<ClassObj>>, off: usize| -> Option<[usize; 3]> {
        // SAFETY: `off + 8 <= data`: `off` is a multiple of 8 below `data`, and `data` is the
        // distance from the `Rc`'s word to the object (16..=64, a multiple of 8, tested above).
        // The bytes between them are the header of the `RcInner` (the two counts) that the live
        // `rc` (a count held by `v`) keeps allocated, `word` being the start of it, 8-aligned: an
        // assumption about the standard library's `Rc`, which Miri checks at every run of the
        // tests of `probe` (it refuses a read outside the allocation). They are plain integers.
        let read = || unsafe { word.add(off).cast::<usize>().read() };
        let five = read();
        let six = {
            let more = Rc::clone(&rc);
            let n = read();
            drop(more);
            n
        };
        let four = {
            drop(extra.pop()?);
            let n = read();
            extra.push(Rc::clone(&rc));
            n
        };
        Some([five, six, four])
    };
    let mut found = (0..data / 8)
        .map(|i| i * 8)
        .filter(|&off| counts_at(&mut extra, off) == Some([n, n + 1, n - 1]));
    let strong = found.next()?;
    found
        .next()
        .is_none()
        .then_some((strong as i32, data as i32))
}

/// The layout of class objects, lists, guards and reference counts, built and read back through the
/// offsets of the contract. `None` when anything differs: native code then keeps every access to an
/// object or a list in the helpers.
pub(crate) fn probe_heap(lay: &Found) -> Option<FoundHeap> {
    let (rc_strong, rc_data) = probe_rc()?;
    let heap = FoundHeap {
        tag_obj: contract::TAG_OBJ,
        tag_some_obj: contract::TAG_SOME_OBJ,
        rc_strong,
        rc_data,
        obj_borrow: contract::OBJ_BORROW as i32,
        obj_len: contract::OBJ_LEN as i32,
        obj_frozen: contract::OBJ_FROZEN as i32,
        obj_fields: contract::OBJ_FIELDS as i32,
        obj_inline: contract::OBJ_INLINE as u32,
        list_borrow: contract::LIST_BORROW as i32,
        list_len: contract::LIST_LEN as i32,
        list_cap: contract::LIST_CAP as i32,
        list_ptr: contract::LIST_PTR as i32,
        list_guard: contract::LIST_GUARD as i32,
        guard_held: contract::GUARD_ITERATIONS as i32,
    };
    // SAFETY: the offsets are the contract's (`offset_of!` of the fields they name) and those
    // that `probe_rc` found the counts at, so each is on initialised bytes of its object.
    unsafe { check_heap(lay, &heap) }.then_some(heap)
}

/// Builds objects and lists and reads them back through `heap`: true when every offset is where
/// `heap` says. A pointer that was read is followed only after it was found to be the real
/// address (a wrong offset must make this false, not a wild read); an offset outside its object,
/// or not aligned for its read, is refused before any read ([`offsets_inside`]); every other read
/// is inside the object, so an offset a little off reads other bytes of it.
///
/// # Safety
/// Every offset of `heap` that [`offsets_inside`] accepts must land on initialised bytes of the
/// objects this builds (a class object of two inline fields and one of three, a list of three
/// in a buffer of eight, its guard, and the header of their `Rc`s). The offsets of the contract
/// do (`probe_heap`: `offset_of!` of the very fields, and the counts `probe_rc` found), and so does
/// each edit of the tests, which Miri runs. Inside an object is not enough: a class object has a
/// byte of padding after its flags (a `u8` read of `obj_frozen + 1` is undefined behaviour,
/// which Miri reports), and the inline storage of an object with fewer fields is uninitialised.
pub(crate) unsafe fn check_heap(lay: &Found, heap: &FoundHeap) -> bool {
    // Before any read: every offset puts its read inside the object, so that what follows reads
    // the object's own bytes whatever `heap` holds (a layout that is not the one assumed is
    // refused here, or by a value that does not read back, never by a wild read).
    if !offsets_inside(lay, heap) {
        return false;
    }
    let word = lay.word as usize;
    let size = lay.size as i32;
    // The tags of objects are the ones the contract declares.
    let mut scratch = Scratch::default();
    let (a, b) = (
        Value::Obj(scratch.obj(ClassObj::one(TypeId(1), Value::Unit))),
        Value::SomeObj(scratch.obj(ClassObj::one(TypeId(1), Value::Unit))),
    );
    if tag_of(&a) != heap.tag_obj || tag_of(&b) != heap.tag_some_obj {
        return false;
    }
    // A class object of two fields (inline) and one of three (in a block).
    let (tyv, f0, f1) = (
        0x0A0B_0C0Du32,
        Value::Int(0x0102_0304_0506_0708),
        Value::Float(2.5),
    );
    let two = scratch.obj(ClassObj::two(TypeId(tyv), f0, f1));
    let three = scratch.obj(ClassObj::new(
        TypeId(9),
        vec![Value::Int(-7), Value::Bool(true), Value::Float(-0.5)],
    ));
    let (two_v, three_v) = (Value::Obj(Rc::clone(&two)), Value::Obj(Rc::clone(&three)));
    let block_at = three.with_fields(|f| f.as_ptr().cast::<u8>());
    let objects = 'objects: {
        // SAFETY: both are `Obj`s, a pointer in the 8 bytes at `word` (`offsets_inside` put the word
        // inside the value). `o2` and `o3` are checked to be the real objects (`Rc::as_ptr`) before a
        // read starts from them, so `rc_data` is the real distance; then every offset is inside the
        // object it is read from and aligned (`offsets_inside`: the sizes of `ClassObj` and of the
        // header), on initialised bytes (this function's `# Safety`), and the `Rc`s are alive (`two` and `three` hold them). The block is followed only when it is the
        // real one (`ptr::eq` with `block_at`, before its first read), and a block of three values
        // is `3 * size` bytes. Each group of reads is made only if the one before it was right, so a
        // wrong offset ends in `false` at its first wrong read and never reads on from a place it
        // should not be.
        unsafe {
            let (w2, w3) = (ptr_at(&two_v, word), ptr_at(&three_v, word));
            let (o2, o3) = (
                w2.wrapping_offset(heap.rc_data as isize),
                w3.wrapping_offset(heap.rc_data as isize),
            );
            if !(std::ptr::eq(o2, Rc::as_ptr(&two).cast::<u8>())
                && std::ptr::eq(o3, Rc::as_ptr(&three).cast::<u8>()))
            {
                break 'objects false;
            }
            if !(read_at::<usize>(w2, heap.rc_strong) == Rc::strong_count(&two)) {
                break 'objects false;
            }
            if !(read_at::<u32>(o2, contract::OBJ_TY as i32) == tyv) {
                break 'objects false;
            }
            if !(read_at::<u32>(o2, heap.obj_len) == 2 && read_at::<u32>(o3, heap.obj_len) == 3) {
                break 'objects false;
            }
            if !(read_at::<i32>(o2, heap.obj_borrow) == 0
                && read_at::<u8>(o2, heap.obj_frozen) == 0
                && read_at::<u8>(o3, heap.obj_frozen) == 0)
            {
                break 'objects false;
            }
            // Inline fields: at `obj_fields`; more of them: in the block the word there points to.
            let f2 = o2.wrapping_offset(heap.obj_fields as isize);
            if !(read_at::<u8>(f2, 0) == lay.tag_int
                && read_at::<i64>(f2, lay.word) == 0x0102_0304_0506_0708
                && read_at::<u8>(f2, size) == lay.tag_float
                && read_at::<f64>(f2, size + lay.word) == 2.5)
            {
                break 'objects false;
            }
            let block = read_at::<*const u8>(o3, heap.obj_fields);
            if !(std::ptr::eq(block, block_at)
                && read_at::<u8>(block, 0) == lay.tag_int
                && read_at::<i64>(block, lay.word) == -7
                && read_at::<u8>(block, size) == lay.tag_bool
                && read_at::<u8>(block, size + lay.byte) == 1
                && read_at::<u8>(block, 2 * size) == lay.tag_float
                && read_at::<f64>(block, 2 * size + lay.word) == -0.5)
            {
                break 'objects false;
            }
            heap.obj_inline == contract::OBJ_INLINE as u32
        }
    };
    if !objects {
        return false;
    }
    // The flags move as the borrow protocol says: a reader counts 1, a writer -1, and freezing
    // sets the flag.
    // SAFETY: `two_v` is an `Obj`; `o2` is the live object of `two` (it was checked to be
    // `Rc::as_ptr(&two)` above, or `check_heap` returned), and the offsets of the reads below are
    // inside it and aligned (`offsets_inside`), on initialised bytes (`# Safety`).
    let o2 = unsafe { ptr_at(&two_v, word).wrapping_offset(heap.rc_data as isize) };
    let (mut reader, mut writer) = (0, 0);
    // SAFETY: `o2` as above, alive while `two` is; the closure runs inside `with_fields`, which
    // holds a shared borrow, and reads the borrow flag, an `i32`, through the pointer.
    two.with_fields(|_| reader = unsafe { read_at::<i32>(o2, heap.obj_borrow) });
    two.update_field(0, |_| {
        // SAFETY: as above, inside the writer's borrow.
        writer = unsafe { read_at::<i32>(o2, heap.obj_borrow) }
    });
    two.freeze();
    // SAFETY: as above.
    let frozen = unsafe { read_at::<u8>(o2, heap.obj_frozen) };
    two.unfreeze();
    // SAFETY: as above.
    let thawed = unsafe { read_at::<u8>(o2, heap.obj_frozen) };
    if (reader, writer, frozen, thawed) != (1, -1, 1, 0) {
        return false;
    }
    // A list that has grown, with room left, and its guard.
    let mut items = Vec::with_capacity(8);
    items.extend([Value::Int(5), Value::Int(6), Value::Int(7)]);
    let list = ListObj::new(items);
    let list_v = Value::List(Rc::clone(&list));
    let buf_at = list.buffer().0.cast::<u8>();
    'lists: {
        // SAFETY: `list_v` is a `List`. `l` is checked to be the real list object (`Rc::as_ptr`)
        // before the first read from it, so `rc_data` is the real distance, and every offset is
        // inside the list object or the guard's and aligned (`offsets_inside`), on initialised
        // bytes (`# Safety`); the `Rc`s are alive (`list`
        // holds the list, which holds the guard). The buffer is followed only when it is the real one
        // (`ptr::eq` with `buf_at`; it holds 8 values of room, and only 3 are read), the guard only
        // when `g` is the real guard, before its header is read.
        unsafe {
            let w = ptr_at(&list_v, word);
            let l = w.wrapping_offset(heap.rc_data as isize);
            if !std::ptr::eq(l, Rc::as_ptr(&list).cast::<u8>()) {
                break 'lists false;
            }
            if !(read_at::<usize>(w, heap.rc_strong) == Rc::strong_count(&list)) {
                break 'lists false;
            }
            if !(read_at::<usize>(l, heap.list_len) == 3
                && read_at::<usize>(l, heap.list_cap) == 8
                && read_at::<isize>(l, heap.list_borrow) == 0)
            {
                break 'lists false;
            }
            let buf = read_at::<*const u8>(l, heap.list_ptr);
            if !(std::ptr::eq(buf, buf_at)
                && (0..3).all(|i| {
                    read_at::<u8>(buf, i * size) == lay.tag_int
                        && read_at::<i64>(buf, i * size + lay.word) == 5 + i64::from(i)
                }))
            {
                break 'lists false;
            }
            let readers_ok = {
                let mut seen = 0;
                list.with(|_| seen = read_at::<isize>(l, heap.list_borrow));
                seen == 1
            };
            if !readers_ok {
                break 'lists false;
            }
            // The guard: its `Rc` is at `list_guard`, with the same header and object offsets.
            let gw = read_at::<*const u8>(l, heap.list_guard);
            let g = gw.wrapping_offset(heap.rc_data as isize);
            let guard_ok = std::ptr::eq(g, std::ptr::from_ref(list.guard()).cast::<u8>())
                && read_at::<usize>(gw, heap.rc_strong) == 1;
            if !guard_ok {
                break 'lists false;
            }
            let held = || read_at::<u64>(g, heap.guard_held);
            let free = held() == 0;
            let iter = list.iter_hold();
            let iterated = held() != 0;
            drop(iter);
            let place = list.place_hold(&Rc::from("probe"));
            let placed = held() != 0;
            drop(place);
            let released = held() == 0;
            list.freeze();
            let frozen = held() != 0;
            free && iterated && placed && released && frozen
        }
    }
}

/// Whether every offset that [`check_heap`] reads from puts the read inside the object it is read
/// from, aligned for what is read there: the header of an `Rc` (`rc_strong`, `rc_data` bytes
/// long), a class object, a list object or a guard, by the sizes Rust gives them. The layout of a
/// value (`size`, `word`, `byte`) must be the contract's, which `probe` read back: another offset
/// inside the 24 bytes of a value may be padding. A heap that fails this is not one to read back,
/// whatever else it says. (The distance `rc_data` itself is checked against `Rc::as_ptr` at the
/// first read, which needs the objects; that the bytes at an accepted offset are initialised is
/// the `# Safety` of `check_heap`.)
fn offsets_inside(lay: &Found, heap: &FoundHeap) -> bool {
    use crate::heap::Guard;
    use std::mem::size_of;
    // A read of `width` bytes at `off`, inside `extent` bytes and at a multiple of `align` (the
    // objects themselves are aligned to 8).
    let fits = |off: i32, width: usize, align: usize, extent: usize| {
        usize::try_from(off)
            .is_ok_and(|o| o % align == 0 && o.checked_add(width).is_some_and(|end| end <= extent))
    };
    let (obj, list, guard) = (
        size_of::<ClassObj>(),
        size_of::<ListObj>(),
        size_of::<Guard>(),
    );
    let Ok(header) = usize::try_from(heap.rc_data) else {
        return false;
    };
    let size = size_of::<Value>();
    lay.size == size as i64
        && lay.word == contract::WORD as i32
        && lay.byte == contract::BYTE as i32
        && header <= 64
        && fits(heap.rc_strong, 8, 8, header)
        && fits(contract::OBJ_TY as i32, 4, 4, obj)
        && fits(heap.obj_borrow, 4, 4, obj)
        && fits(heap.obj_len, 4, 4, obj)
        && fits(heap.obj_frozen, 1, 1, obj)
        && fits(heap.obj_fields, 2 * size, 8, obj)
        && fits(heap.list_borrow, 8, 8, list)
        && fits(heap.list_len, 8, 8, list)
        && fits(heap.list_cap, 8, 8, list)
        && fits(heap.list_ptr, 8, 8, list)
        && fits(heap.list_guard, 8, 8, list)
        && fits(heap.guard_held, 8, 8, guard)
}

/// The layout native code may use, or `None` (checked once per process).
pub fn get() -> Option<Found> {
    *LAYOUT.get_or_init(probe)
}

static LAYOUT: OnceLock<Option<Found>> = OnceLock::new();

/// Whether the probe has run in this process.
pub fn is_primed() -> bool {
    LAYOUT.get().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The probe reads only initialised bytes (Miri checks the reads) and finds the layout the
    /// native tier assumes. A wrong offset, a tag out of place or a payload that is not where it is
    /// read makes it `None`: native code then compiles without inline access to values in memory.
    #[test]
    fn the_layout_probe_finds_the_assumed_layout() {
        let lay = probe().expect("the layout the native tier assumes");
        assert_eq!(lay.size, 24);
        assert_eq!((lay.word, lay.byte), (8, 1));
        let heap = lay.heap.expect("the heap layout the native tier assumes");
        assert_eq!((heap.rc_strong, heap.rc_data), (0, 16));
        assert_eq!(heap.obj_inline, 2);
    }

    /// Every offset and number the heap probe reads is checked: a layout with any one of them
    /// changed is refused (it would be read from the wrong bytes), so native code compiles without
    /// inline access to objects and lists. (The probe follows a pointer only once it is the real
    /// address, so a wrong offset is a refusal and not a wild read.)
    #[test]
    fn a_wrong_offset_is_caught_by_the_heap_probe() {
        let lay = probe().expect("the layout the native tier assumes");
        let heap = lay.heap.expect("the heap layout the native tier assumes");
        // SAFETY: the contract's offsets (`probe_heap`).
        let read = unsafe { check_heap(&lay, &heap) };
        assert!(read, "the layout itself passes");
        type Edit = (&'static str, fn(&mut FoundHeap));
        let edits: [Edit; 16] = [
            ("rc_strong", |h| h.rc_strong += 8),
            ("rc_data", |h| h.rc_data -= 8),
            // Inside the limit of `offsets_inside`, so only the check against `Rc::as_ptr` stops
            // it: the objects would be read 8 bytes late.
            ("rc_data further", |h| h.rc_data += 8),
            ("tag_obj", |h| h.tag_obj += 1),
            ("tag_some_obj", |h| h.tag_some_obj += 1),
            ("obj_borrow", |h| h.obj_borrow += 4),
            ("obj_len", |h| h.obj_len -= 4),
            ("obj_frozen", |h| h.obj_frozen -= 1),
            ("obj_fields", |h| h.obj_fields += 8),
            ("obj_inline", |h| h.obj_inline += 1),
            ("list_borrow", |h| h.list_borrow += 8),
            ("list_len", |h| h.list_len += 8),
            ("list_cap", |h| h.list_cap += 8),
            ("list_ptr", |h| h.list_ptr += 8),
            ("list_guard", |h| h.list_guard -= 8),
            ("guard_held", |h| h.guard_held -= 8),
        ];
        for (name, edit) in edits {
            let mut wrong = heap;
            edit(&mut wrong);
            // SAFETY: each edit moves one offset onto other initialised bytes of its object (a
            // neighbouring field), or outside the object or off its alignment, which
            // `offsets_inside` refuses before any read. Miri runs this test, and reports an edit
            // that reads padding.
            let read = unsafe { check_heap(&lay, &wrong) };
            assert!(!read, "{name} off by some: not caught");
        }
    }

    /// The heap probe reads at the offsets it is given, so each must put the read inside the object
    /// it is read from (`offsets_inside`): the real layout does, and an offset that is negative, past
    /// the object's size, or so large that adding the width overflows, does not, whichever field
    /// it is in. (`check_heap` then refuses at once, before any read: a wild offset is not a wild
    /// read.)
    #[test]
    fn an_offset_outside_its_object_is_refused_before_it_is_read() {
        let lay = probe().expect("the layout the native tier assumes");
        let heap = lay.heap.expect("the heap layout the native tier assumes");
        assert!(offsets_inside(&lay, &heap), "the layout itself");
        type Edit = (&'static str, fn(&mut FoundHeap, i32));
        let fields: [Edit; 13] = [
            ("rc_strong", |h, v| h.rc_strong = v),
            ("rc_data", |h, v| h.rc_data = v),
            ("obj_borrow", |h, v| h.obj_borrow = v),
            ("obj_len", |h, v| h.obj_len = v),
            ("obj_frozen", |h, v| h.obj_frozen = v),
            ("obj_fields", |h, v| h.obj_fields = v),
            ("list_borrow", |h, v| h.list_borrow = v),
            ("list_len", |h, v| h.list_len = v),
            ("list_cap", |h, v| h.list_cap = v),
            ("list_ptr", |h, v| h.list_ptr = v),
            ("list_guard", |h, v| h.list_guard = v),
            ("guard_held", |h, v| h.guard_held = v),
            ("rc_data (too far)", |h, v| {
                h.rc_data = v.saturating_abs() / 2 + 4096
            }),
        ];
        for (name, set) in fields {
            for v in [-1, i32::MIN, i32::MAX, 4096, 1 << 20] {
                let mut wild = heap;
                set(&mut wild, v);
                assert!(
                    !offsets_inside(&lay, &wild),
                    "{name} = {v} is outside its object"
                );
                // SAFETY: `offsets_inside` refuses this heap (asserted above), and `check_heap`
                // asks it before any read.
                assert!(!unsafe { check_heap(&lay, &wild) }, "{name} = {v} was read");
            }
        }
        for wild in [
            Found { word: 20, ..lay },
            Found { byte: -1, ..lay },
            Found { size: 25, ..lay },
        ] {
            assert!(!offsets_inside(&wild, &heap));
            // SAFETY: as above.
            assert!(!unsafe { check_heap(&wild, &heap) });
        }
    }

    /// Inside its object is not enough for a read to be defined: it must be aligned for what is
    /// read, and a value's word and byte must be the ones `probe` read back (the rest of a value's
    /// 24 bytes may be padding). `offsets_inside` refuses an offset off its alignment, in every
    /// field read wider than a byte, and any other layout of a value, before `check_heap` reads.
    #[test]
    fn a_misaligned_offset_or_another_value_layout_is_refused_before_it_is_read() {
        let lay = probe().expect("the layout the native tier assumes");
        let heap = lay.heap.expect("the heap layout the native tier assumes");
        type Edit = (&'static str, fn(&mut FoundHeap));
        // Each stays inside its object, a byte or a few off the field's alignment.
        let edits: [Edit; 11] = [
            ("rc_strong", |h| h.rc_strong += 4),
            ("obj_borrow", |h| h.obj_borrow += 1),
            ("obj_len", |h| h.obj_len += 2),
            ("obj_fields", |h| h.obj_fields -= 4),
            ("list_borrow", |h| h.list_borrow += 1),
            ("list_len", |h| h.list_len += 4),
            ("list_cap", |h| h.list_cap += 2),
            ("list_ptr", |h| h.list_ptr -= 4),
            ("list_guard", |h| h.list_guard += 4),
            ("guard_held", |h| h.guard_held += 4),
            ("guard_held, a byte", |h| h.guard_held += 1),
        ];
        for (name, edit) in edits {
            let mut wrong = heap;
            edit(&mut wrong);
            assert!(!offsets_inside(&lay, &wrong), "{name} off its alignment");
            // SAFETY: `offsets_inside` refuses this heap (asserted above), and `check_heap` asks
            // it before any read.
            assert!(!unsafe { check_heap(&lay, &wrong) }, "{name} was read");
        }
        for wild in [
            Found { word: 16, ..lay },
            Found { word: 0, ..lay },
            Found { byte: 0, ..lay },
            Found { byte: 2, ..lay },
        ] {
            assert!(!offsets_inside(&wild, &heap), "{wild:?}");
            // SAFETY: as above.
            assert!(!unsafe { check_heap(&wild, &heap) });
        }
    }

    /// Inline counting is for a thin `Rc` that counts down to a release: an object, an optional
    /// object, a list. Not a weak value, a closure, a host value, a string (a fat `Rc`), a map, a
    /// handle: those are the helpers', by the tag.
    #[test]
    fn only_objects_and_lists_are_counted_inline() {
        use crate::value::layout as contract;
        let heap = probe().and_then(|l| l.heap).expect("the heap layout");
        let mask = heap.rc_tag_mask();
        let counted = [
            contract::TAG_OBJ,
            contract::TAG_SOME_OBJ,
            contract::TAG_LIST,
        ];
        for tag in 0..32u8 {
            let in_mask = mask & (1 << tag) != 0;
            assert_eq!(in_mask, counted.contains(&tag), "tag {tag}");
        }
    }
}
