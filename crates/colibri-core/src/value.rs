//! Runtime values (ARCHITECTURE §3).
//!
//! Closures and host handles are variants of this enum, like the scalars. Strings, structs, tuples and enums
//! are reference counted, so copying a value is a pointer bump; a write goes through `Rc::make_mut`, which copies only
//! when the value is shared. That is exact value semantics (DESIGN §7.1), not an accidental
//! copy. Lists, maps, sets and class objects are reference types (DESIGN §5.3, §7.2): copying
//! the value shares the object, and equality of the `Rc` is identity.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

pub use smallvec::{Array, SmallVec};

use colibri_check::hir::FnId;
use colibri_check::types::TypeId;

pub use crate::buf::BufObj;
pub use crate::closure::{CellObj, ClosureObj};
pub use crate::heap::{ClassObj, ListObj, MapObj, SetObj};
pub use crate::hostheap::HostRef;
pub use crate::iter::IterObj;

/// A Colibri value.
///
/// `repr(u8)`: the layout is a `u8` tag at offset 0 and then the variant's fields laid out as
/// `repr(C)` (RFC 2195), so `Int(i64)` and `Float(f64)` keep their payload at offset 8 and
/// `Bool(bool)` at offset 1. This is a contract, not an accident: the native tier
/// (`colibri-vm`, `native/`) tests tags and moves the scalar payloads of values in memory by
/// those offsets, and so will code compiled ahead of time (`crate::layout`). It is written down,
/// and checked at build time, in [`layout`]; it is checked once more at start by the only probe
/// (`crate::probe`), and the native tier compiles no inline access when that finds anything else.
/// Reordering or adding a variant, or dropping `repr(u8)`, fails
/// the build or that probe, never the program.
#[derive(Clone, Debug)]
#[repr(u8)]
pub enum Value {
    Unit,
    Bool(bool),
    /// Every integer type but `u64` (`int` is 64-bit; narrower types are range-checked on
    /// operations by the width the operator carries).
    Int(i64),
    /// A `u64` (every value of that type, so `Show`, comparison and hashing need no static
    /// type; the other unsigned widths fit `Int`). ARCHITECTURE §6.
    U64(u64),
    /// A raw C pointer (`ptr[T]`, DESIGN §15.3): an address. A `ptr[T]` is never NULL; a
    /// nullable pointer is `ptr[T]?` and NULL is its `none`.
    Ptr(usize),
    Float(f64),
    /// An `f32`, rounded to single precision after every operation.
    F32(f32),
    Char(char),
    Str(Rc<str>),
    /// A `Bytes`: immutable, one byte per byte.
    Bytes(Rc<[u8]>),
    /// The buffer of a `BytesBuilder`: the field of its object, never visible to Colibri code.
    ByteBuf(Rc<RefCell<Vec<u8>>>),
    Struct(Rc<StructVal>),
    Tuple(Rc<TupleVal>),
    /// Enums are immutable (a payload is not a place), so sharing is unobservable.
    Enum(Rc<EnumVal>),
    List(Rc<ListObj>),
    Map(Rc<MapObj>),
    Set(Rc<SetObj>),
    /// A class object (reference type).
    Obj(Rc<ClassObj>),
    /// `some(obj)` of an `Option` whose payload is a class object, without the box a general
    /// `some(..)` has: the object itself, tagged. It means exactly what the boxed
    /// `Enum { OPTION, SOME, [Obj(obj)] }` means, which every consumer still accepts too
    /// ([`Value::unsugar`] turns one into the other). Only the bytecode VM makes these.
    SomeObj(Rc<ClassObj>),
    /// An object of the embedding program, held through the host heap (EMBEDDING §3). Equal
    /// when it names the same slot and generation.
    Host(Rc<HostRef>),
    /// The content of a `weak` class field; an empty `Weak` stands for a cleared reference.
    Weak(Weak<ClassObj>),
    /// An interface value: a value boxed with the implementation that dispatches its methods
    /// (DESIGN §9.2). A struct inside is copied lazily like any struct; a class is shared.
    Dyn(Rc<DynVal>),
    /// A function used as a value; the name is for `Show` (`<fn add>`).
    Fn(FnId, Rc<str>),
    /// A closure (DESIGN §6.2).
    Closure(Rc<ClosureObj>),
    /// The storage of a captured variable (never visible to Colibri code): a local whose
    /// storage is `Cell` holds one in its frame slot.
    Cell(Rc<CellObj>),
    /// `a..b` or `a..=b`.
    Range(Rc<RangeVal>),
    /// An iterator object of a built-in collection, string or range; it implements `Iter[T]`
    /// for the program (reference semantics).
    Iter(Rc<IterObj>),
    /// A `Buffer[T]`: numeric elements in one block of memory (reference type, real-time design
    /// §3).
    Buf(Rc<BufObj>),
    /// An `Atomic[T]` or a `ParamValues`: a handle on state that threads share (real-time
    /// design 8.4, `crate::sync`). Equal when it names the same payload.
    Sync(Rc<crate::sync::SyncHandle>),
}

// A value is a tag and at most 16 bytes of payload (`Str(Rc<str>)` is a fat pointer, `Fn(FnId, Rc<str>)`
// a name and an id): 24 bytes. Nothing is stored inline beyond a scalar, so a struct such as a
// vector is a reference to its fields like any other.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Value>() == 24);
// Pointers are half as wide on wasm32, so a value is smaller there; it must never be larger.
#[cfg(not(target_pointer_width = "64"))]
const _: () = assert!(std::mem::size_of::<Value>() <= 24);
// `repr(u8)` must not cost the `Option` its niche (it is in the tag).
const _: () = assert!(std::mem::size_of::<Option<Value>>() == std::mem::size_of::<Value>());

/// The layout contract of [`Value`], which the native tier reads and writes by offset.
///
/// What is promised (`repr(u8)`, RFC 2195: the value is a union of `repr(C)` structs that each
/// start with the `u8` tag):
/// - a `Value` is [`SIZE`] bytes, aligned to [`ALIGN`], and so is an `Option<Value>` (the `None`
///   is a tag no variant has);
/// - byte 0 is the tag, the declaration index of the variant: the `TAG_*` constants. Every plain
///   scalar (`Unit`, `Bool`, `Int`, `U64`, `Ptr`, `Float`, `F32`, `Char`) has a tag below
///   [`FIRST_BOXED`] and every other variant a tag at or above it. Letting go of a plain scalar
///   runs nothing and is writing `TAG_UNIT` to byte 0;
/// - `Int`, `U64`, `Ptr` and `Float` keep their 8 bytes at offset [`WORD`], `Bool` its byte at
///   offset [`BYTE`], and the `Rc` of a `List` (a thin pointer) is the word at offset [`WORD`];
/// - nothing else is promised: not the layout of an `Rc`, of a `ListObj` or of a `Vec`.
///
/// The build checks all of it that a `const` can read (the scalars: every assertion below), and
/// the tests the rest (`every_variant_has_its_declared_tag`). The probe (`crate::probe`) reads
/// the layout back again at start before native code uses it, and `crate::layout` before code
/// compiled ahead of time is run against it.
///
/// The contract is that of 64-bit targets, the only ones with a native tier: on wasm32 a pointer
/// is 4 bytes, a `Value` is 16 and `Ptr`'s payload is not a word, so the module does not exist
/// there (the size check above is the one that holds on every target).
#[cfg(target_pointer_width = "64")]
pub mod layout {
    use super::Value;
    use std::mem::{align_of, size_of};

    pub const SIZE: usize = 24;
    pub const ALIGN: usize = 8;
    /// The payload of `Int`, `U64`, `Ptr` and `Float`, and the pointer of a `List`.
    pub const WORD: usize = 8;
    /// The payload of `Bool`.
    pub const BYTE: usize = 1;
    /// The payload of `F32` and `Char` (4 bytes, 4-aligned).
    pub const NARROW: usize = 4;

    pub const TAG_UNIT: u8 = 0;
    pub const TAG_BOOL: u8 = 1;
    pub const TAG_INT: u8 = 2;
    pub const TAG_U64: u8 = 3;
    pub const TAG_PTR: u8 = 4;
    pub const TAG_FLOAT: u8 = 5;
    pub const TAG_F32: u8 = 6;
    pub const TAG_CHAR: u8 = 7;
    pub const TAG_STR: u8 = 8;
    pub const TAG_BYTES: u8 = 9;
    pub const TAG_BYTE_BUF: u8 = 10;
    pub const TAG_STRUCT: u8 = 11;
    pub const TAG_TUPLE: u8 = 12;
    pub const TAG_ENUM: u8 = 13;
    pub const TAG_LIST: u8 = 14;
    pub const TAG_MAP: u8 = 15;
    pub const TAG_SET: u8 = 16;
    pub const TAG_OBJ: u8 = 17;
    pub const TAG_SOME_OBJ: u8 = 18;
    pub const TAG_HOST: u8 = 19;
    pub const TAG_WEAK: u8 = 20;
    pub const TAG_DYN: u8 = 21;
    pub const TAG_FN: u8 = 22;
    pub const TAG_CLOSURE: u8 = 23;
    pub const TAG_CELL: u8 = 24;
    pub const TAG_RANGE: u8 = 25;
    pub const TAG_ITER: u8 = 26;
    pub const TAG_BUF: u8 = 27;
    pub const TAG_SYNC: u8 = 28;
    /// The first tag of a variant that is not a plain scalar.
    pub const FIRST_BOXED: u8 = TAG_STR;

    /// The tag that the contract declares for the variant of `v`. Exhaustive on purpose: a new
    /// variant does not compile until it is given a tag here.
    pub const fn declared_tag(v: &Value) -> u8 {
        match v {
            Value::Unit => TAG_UNIT,
            Value::Bool(_) => TAG_BOOL,
            Value::Int(_) => TAG_INT,
            Value::U64(_) => TAG_U64,
            Value::Ptr(_) => TAG_PTR,
            Value::Float(_) => TAG_FLOAT,
            Value::F32(_) => TAG_F32,
            Value::Char(_) => TAG_CHAR,
            Value::Str(_) => TAG_STR,
            Value::Bytes(_) => TAG_BYTES,
            Value::ByteBuf(_) => TAG_BYTE_BUF,
            Value::Struct(_) => TAG_STRUCT,
            Value::Tuple(_) => TAG_TUPLE,
            Value::Enum(_) => TAG_ENUM,
            Value::List(_) => TAG_LIST,
            Value::Map(_) => TAG_MAP,
            Value::Set(_) => TAG_SET,
            Value::Obj(_) => TAG_OBJ,
            Value::SomeObj(_) => TAG_SOME_OBJ,
            Value::Host(_) => TAG_HOST,
            Value::Weak(_) => TAG_WEAK,
            Value::Dyn(_) => TAG_DYN,
            Value::Fn(..) => TAG_FN,
            Value::Closure(_) => TAG_CLOSURE,
            Value::Cell(_) => TAG_CELL,
            Value::Range(_) => TAG_RANGE,
            Value::Iter(_) => TAG_ITER,
            Value::Buf(_) => TAG_BUF,
            Value::Sync(_) => TAG_SYNC,
        }
    }

    /// The tag byte of `v`, read from its memory.
    #[inline]
    pub const fn tag_byte(v: &Value) -> u8 {
        // SAFETY: `Value` is `repr(u8)`: byte 0 of any value is its tag, always initialised.
        unsafe { std::ptr::from_ref(v).cast::<u8>().read() }
    }

    /// The 8 bytes at offset [`WORD`] of `v`, which only a variant that has a word there (`Int`,
    /// `U64`, `Ptr`, `Float`, and the `Rc` of a `List`) may be asked for.
    ///
    /// # Safety
    /// `v` must be a variant whose payload is the 8 initialised bytes at offset [`WORD`].
    #[inline]
    pub const unsafe fn word(v: &Value) -> u64 {
        // SAFETY: the caller's.
        unsafe {
            std::ptr::from_ref(v)
                .cast::<u8>()
                .add(WORD)
                .cast::<u64>()
                .read()
        }
    }

    /// The 4 bytes at offset [`NARROW`] of an `F32` (its bits) or a `Char`.
    ///
    /// # Safety
    /// `v` must be an `F32` or a `Char`.
    #[inline]
    pub const unsafe fn narrow(v: &Value) -> u32 {
        // SAFETY: the caller's.
        unsafe {
            std::ptr::from_ref(v)
                .cast::<u8>()
                .add(NARROW)
                .cast::<u32>()
                .read()
        }
    }

    /// The byte at offset [`BYTE`] of a `Bool`.
    ///
    /// # Safety
    /// `v` must be a `Bool`.
    #[inline]
    pub const unsafe fn byte(v: &Value) -> u8 {
        // SAFETY: the caller's.
        unsafe { std::ptr::from_ref(v).cast::<u8>().add(BYTE).read() }
    }

    // ---- owned storage: lists and class objects (speed plan 3b) ----
    //
    // The offsets below are from the start of the object, that is from `Rc::as_ptr` of the `Rc`
    // that a `List` or an `Obj` value holds (where the `Rc`'s own header is, and how far the
    // pointer in the value is from it, is not promised: the native tier probes that).

    /// A list object (`ListObj`): its body, `{borrow: isize, len: usize, cap: usize, ptr: *mut
    /// Value}` at offset 0, then the guard. The block `ptr` points to is the global allocator's, of
    /// `cap` values of which `len` are initialised; `ptr` is dangling while `cap` is 0. `borrow` is
    /// 0 free, `n > 0` shared borrows, -1 a writer. Native code that reads must see `borrow >= 0`;
    /// native code that writes must see 0 *and* a free guard (see `LIST_GUARD`: the borrow flag is
    /// the Rust accessors', whether a list may be changed at all is the guard's, a separate thing),
    /// and may then write an element over a plain scalar, or push into spare room (write the free
    /// slot at `len`, then `len + 1`, only when `len < cap`). It never changes `cap` or `ptr`, and
    /// it does not set the borrow flag, as the leaf accessors of `ListObj` do not: nothing runs
    /// between its check and its write.
    pub const LIST_BORROW: usize = crate::listbody::BORROW;
    pub const LIST_LEN: usize = crate::listbody::LEN;
    pub const LIST_CAP: usize = crate::listbody::CAP;
    pub const LIST_PTR: usize = crate::listbody::PTR;
    /// The size of the list body (the object has the guard after it).
    pub const LIST_BODY_SIZE: usize = crate::listbody::SIZE;
    /// The guard of a list: the `Rc<Guard>` is the word at `LIST_GUARD` of the list object. The
    /// guard (`Guard`, `repr(C)`) keeps two `u32`: how many iterations hold the collection (and the
    /// frozen bit, which counts as one that is never released) at `GUARD_ITERATIONS`, and how many
    /// places do at `GUARD_PLACES`, next to each other. The list may be changed (pushed to, an
    /// element written) only when both are 0: the 8 bytes at `GUARD_ITERATIONS` are 0. A list whose
    /// guard says otherwise is changed by the helpers alone, which build the message. Native code
    /// only reads the guard.
    pub const LIST_GUARD: usize = crate::heap::guard_offsets::LIST_GUARD;
    pub const GUARD_ITERATIONS: usize = crate::heap::guard_offsets::ITERATIONS;
    pub const GUARD_PLACES: usize = crate::heap::guard_offsets::PLACES;
    /// The bit of the word at `GUARD_ITERATIONS` (a `u32`) that says the collection is frozen;
    /// the other bits count the iterations that hold it.
    pub const GUARD_FROZEN: u32 = crate::heap::guard_offsets::FROZEN_MASK;

    /// A class object (`ClassObj`): `borrow: i32` (0 free, `n > 0` readers, -1 a writer) at
    /// [`OBJ_BORROW`], the type id (`u32`) at [`OBJ_TY`], the number of fields (`u32`) at
    /// [`OBJ_LEN`], the `released`, `hooked` and `frozen` flags (a `bool` byte each) at
    /// [`OBJ_RELEASED`], [`OBJ_HOOKED`] and [`OBJ_FROZEN`], and the fields from [`OBJ_FIELDS`]:
    /// field `i` is the `Value` at `OBJ_FIELDS + i * SIZE` when the number of fields is at most
    /// [`OBJ_INLINE`], and otherwise at `ptr + i * SIZE` where `ptr` is the pointer stored at
    /// [`OBJ_FIELDS`] (a block of exactly that number of values). The number of fields is 0 once
    /// the fields are taken out (a dead object); it never changes otherwise.
    pub const OBJ_BORROW: usize = crate::heap::obj_offsets::BORROW;
    pub const OBJ_TY: usize = crate::heap::obj_offsets::TY;
    pub const OBJ_LEN: usize = crate::heap::obj_offsets::LEN;
    pub const OBJ_RELEASED: usize = crate::heap::obj_offsets::RELEASED;
    pub const OBJ_HOOKED: usize = crate::heap::obj_offsets::HOOKED;
    pub const OBJ_FROZEN: usize = crate::heap::obj_offsets::FROZEN;
    pub const OBJ_FIELDS: usize = crate::heap::obj_offsets::FIELDS;
    /// How many fields an object keeps inline.
    pub const OBJ_INLINE: usize = crate::objfields::INLINE;
    /// The size of a class object.
    pub const OBJ_SIZE: usize = size_of::<crate::heap::ClassObj>();

    /// A numeric buffer (`BufObj`, real-time design §3.2 and §7.4.6), at `Rc::as_ptr` of the `Rc`
    /// that a `Buf` value holds: the pointer to the first element at [`BUF_PTR`], the number of
    /// elements (a `usize`) at [`BUF_LEN`], the element type (a `u8`, the number of
    /// `buf::ElemKind`: 0 `f32`, 1 `float`, 2 `i32`, 3 `int`, 4 `u8`) at [`BUF_ELEM`], the
    /// `frozen` flag (a `bool` byte) at [`BUF_FROZEN`] (code that writes elements must see 0
    /// there), and the block the object owns at [`BUF_STORAGE`] (freed by the object; never read
    /// by compiled code). Element `i` is at `ptr + i * size` (4, 8, 4, 8, 1 bytes), naturally
    /// aligned: the block is 8-aligned. Nothing is read through `ptr` while the length is 0 (it
    /// may be dangling or null then). The pointer and the length of an owned buffer do not change
    /// while the buffer lives; a field added later goes after `storage`. Reading and writing
    /// elements through `ptr` is allowed to code that has checked `i < len` (native code must not
    /// treat the loads as read-only or move them across a call: a bulk operation or another
    /// reference may write the same memory).
    pub const BUF_PTR: usize = crate::buf::PTR;
    pub const BUF_LEN: usize = crate::buf::LEN;
    pub const BUF_ELEM: usize = crate::buf::ELEM;
    pub const BUF_FROZEN: usize = crate::buf::FROZEN;
    pub const BUF_STORAGE: usize = crate::buf::STORAGE;
    /// The size of a buffer object.
    pub const BUF_SIZE: usize = crate::buf::SIZE;

    /// An interface value (`DynVal`, `repr(C)`), at `Rc::as_ptr` of the `Rc` that a `Dyn` value
    /// holds: the implementation (a `u32`) at [`DYN_IMPL_ID`] and the boxed value at [`DYN_VAL`].
    pub const DYN_IMPL_ID: usize = std::mem::offset_of!(super::DynVal, impl_id);
    pub const DYN_VAL: usize = std::mem::offset_of!(super::DynVal, val);
    /// The size of an interface value's object.
    pub const DYN_SIZE: usize = size_of::<super::DynVal>();

    const _: () = {
        assert!(DYN_IMPL_ID == 0 && DYN_VAL == 8 && DYN_SIZE == 32);
        assert!(BUF_PTR == 0 && BUF_LEN == 8 && BUF_ELEM == 16 && BUF_FROZEN == 17);
        assert!(BUF_STORAGE == 24 && BUF_SIZE == 32);
        assert!(crate::heap::LIST_BODY == 0);
        assert!(LIST_BORROW == 0 && LIST_LEN == 8 && LIST_CAP == 16 && LIST_PTR == 24);
        assert!(LIST_BODY_SIZE == 32);
        assert!(LIST_GUARD == LIST_BODY_SIZE && GUARD_ITERATIONS == 0 && GUARD_PLACES == 4);
        assert!(OBJ_BORROW == 0 && OBJ_TY == 4 && OBJ_LEN == 8);
        assert!(OBJ_RELEASED == 12 && OBJ_HOOKED == 13 && OBJ_FROZEN == 14);
        assert!(OBJ_FIELDS == 16 && OBJ_INLINE == 2);
        assert!(OBJ_SIZE == OBJ_FIELDS + OBJ_INLINE * SIZE);
    };

    const _: () = assert!(size_of::<Value>() == SIZE && align_of::<Value>() == ALIGN);
    const _: () = assert!(size_of::<Option<Value>>() == SIZE);
    const _: () = assert!(TAG_BUF as usize + 1 == 28, "a variant was added");

    /// What can be read at build time: every scalar the native tier touches, built as a constant.
    const _: () = {
        let unit = Value::Unit;
        assert!(tag_byte(&unit) == TAG_UNIT && declared_tag(&unit) == TAG_UNIT);
        let yes = Value::Bool(true);
        let no = Value::Bool(false);
        assert!(tag_byte(&yes) == TAG_BOOL && declared_tag(&yes) == TAG_BOOL);
        // SAFETY: both are `Bool`s.
        assert!(unsafe { byte(&yes) } == 1 && unsafe { byte(&no) } == 0);
        let int = Value::Int(0x0102_0304_0506_0708);
        assert!(tag_byte(&int) == TAG_INT && declared_tag(&int) == TAG_INT);
        // SAFETY: an `Int`.
        assert!(unsafe { word(&int) } == 0x0102_0304_0506_0708);
        let float = Value::Float(1.5);
        assert!(tag_byte(&float) == TAG_FLOAT && declared_tag(&float) == TAG_FLOAT);
        // SAFETY: a `Float`.
        assert!(unsafe { word(&float) } == 1.5f64.to_bits());
        let u = Value::U64(u64::MAX - 1);
        assert!(tag_byte(&u) == TAG_U64 && declared_tag(&u) == TAG_U64);
        // SAFETY: a `U64`.
        assert!(unsafe { word(&u) } == u64::MAX - 1);
        let p = Value::Ptr(0x1000);
        assert!(tag_byte(&p) == TAG_PTR && declared_tag(&p) == TAG_PTR);
        // SAFETY: a `Ptr`.
        assert!(unsafe { word(&p) } == 0x1000);
        let f = Value::F32(1.5);
        assert!(tag_byte(&f) == TAG_F32 && declared_tag(&f) == TAG_F32);
        let c = Value::Char('a');
        assert!(tag_byte(&c) == TAG_CHAR && declared_tag(&c) == TAG_CHAR);
        // SAFETY: an `F32` and a `Char` have their 4 initialised payload bytes at `NARROW`.
        assert!(unsafe { narrow(&f) } == 1.5f32.to_bits() && unsafe { narrow(&c) } == 'a' as u32);
        // Plain scalars: nothing to drop, and a constant may not run a destructor.
        std::mem::forget((unit, yes, no, int, float, u, p, f, c));
    };
}

/// The ends of a range value (`Range[int]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RangeVal {
    pub start: i64,
    pub end: i64,
    pub inclusive: bool,
}

impl RangeVal {
    /// How many integers the range holds, saturating at `u64::MAX` (the full
    /// inclusive `i64` range holds 2^64).
    #[inline]
    pub fn len(&self) -> u64 {
        let span = i128::from(self.end) - i128::from(self.start) + i128::from(self.inclusive);
        u64::try_from(span.max(0)).unwrap_or(u64::MAX)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn contains(&self, x: i64) -> bool {
        x >= self.start && (x < self.end || (self.inclusive && x == self.end))
    }
}

/// The contents of an interface value.
///
/// `repr(C)`, and it is a layout contract (`value::layout`, real-time design 7.4.6): code that is
/// compiled ahead of time reads `impl_id` (a `u32`) at offset 0 and `val` (a `Value`) at offset 8
/// of the object that the `Rc` of a `Dyn` value points to. The size is 32.
#[derive(Clone, Debug, PartialEq)]
#[repr(C)]
pub struct DynVal {
    /// The implementation (an index into the program's `impls`).
    pub impl_id: u32,
    pub val: Value,
}

impl PartialEq for Value {
    /// Scalars, strings, structs, tuples and enums by content; reference types and weak
    /// references by identity. (Colibri's own `==` is `crate::compare::values_equal`.)
    fn eq(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::Unit, Value::Unit) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::U64(a), Value::U64(b)) => a == b,
            (Value::Ptr(a), Value::Ptr(b)) => a == b,
            (Value::Float(a), Value::Float(b)) => a == b,
            (Value::F32(a), Value::F32(b)) => a == b,
            (Value::Char(a), Value::Char(b)) => a == b,
            (Value::Str(a), Value::Str(b)) => a == b,
            (Value::Bytes(a), Value::Bytes(b)) => a == b,
            (Value::ByteBuf(a), Value::ByteBuf(b)) => Rc::ptr_eq(a, b),
            (Value::Struct(a), Value::Struct(b)) => a == b,
            (Value::Tuple(a), Value::Tuple(b)) => a == b,
            (Value::Enum(a), Value::Enum(b)) => a == b,
            (Value::List(a), Value::List(b)) => Rc::ptr_eq(a, b),
            (Value::Map(a), Value::Map(b)) => Rc::ptr_eq(a, b),
            (Value::Set(a), Value::Set(b)) => Rc::ptr_eq(a, b),
            (Value::Obj(a), Value::Obj(b)) => Rc::ptr_eq(a, b),
            (Value::SomeObj(a), Value::SomeObj(b)) => Rc::ptr_eq(a, b),
            (Value::SomeObj(_), Value::Enum(_)) | (Value::Enum(_), Value::SomeObj(_)) => {
                *self.unsugar() == *other.unsugar()
            }
            (Value::Host(a), Value::Host(b)) => a.index == b.index && a.generation == b.generation,
            (Value::Weak(a), Value::Weak(b)) => Weak::ptr_eq(a, b),
            (Value::Dyn(a), Value::Dyn(b)) => a == b,
            (Value::Fn(a, _), Value::Fn(b, _)) => a == b,
            (Value::Closure(a), Value::Closure(b)) => Rc::ptr_eq(a, b),
            (Value::Cell(a), Value::Cell(b)) => Rc::ptr_eq(a, b),
            (Value::Range(a), Value::Range(b)) => a == b,
            (Value::Iter(a), Value::Iter(b)) => Rc::ptr_eq(a, b),
            (Value::Buf(a), Value::Buf(b)) => Rc::ptr_eq(a, b),
            (Value::Sync(a), Value::Sync(b)) => a.same_payload(b),
            _ => false,
        }
    }
}

// Small values keep their fields inline, so a struct, an enum value or an object is one
// allocation. The inline sizes are per kind (chosen by measurement, see the step 3
// notes): an `Option`/`Result` payload is one value, structs and objects are mostly small.
/// The fields of a struct.
pub type StructFields = SmallVec<StructInline>;
/// The payload of an enum value.
pub type Payload = SmallVec<PayloadInline>;
/// The fields of a class object.
pub use crate::objfields::ObjFields;
/// The inline storage of each kind.
pub type StructInline = [Value; 4];
pub type PayloadInline = [Value; 1];

/// A payload of one value, built inline.
#[inline]
pub fn one(v: Value) -> Payload {
    let mut payload = Payload::new();
    payload.push(v);
    payload
}

/// A small vector of exactly the length of `iter`: no slack is kept for a value that lives
/// as long as its owner.
#[inline]
pub fn exact<A: smallvec::Array<Item = Value>>(
    iter: impl ExactSizeIterator<Item = Value>,
) -> SmallVec<A> {
    let mut out = SmallVec::with_capacity(iter.len());
    out.extend(iter);
    out
}

/// A struct value: its type and its fields in declaration order.
#[derive(Debug, PartialEq)]
pub struct StructVal {
    pub ty: TypeId,
    pub fields: StructFields,
}

impl Clone for StructVal {
    /// The fields are copied with the scalars inline (`Value::dup`): a struct of floats is
    /// the commonest copy-on-write there is.
    #[inline]
    fn clone(&self) -> Self {
        let mut fields = StructFields::with_capacity(self.fields.len());
        for f in &self.fields {
            fields.push(f.dup());
        }
        StructVal {
            ty: self.ty,
            fields,
        }
    }
}

/// An enum value: its type, which variant, and the variant's payload.
#[derive(Clone, Debug, PartialEq)]
pub struct EnumVal {
    pub ty: TypeId,
    pub variant: u32,
    pub payload: Payload,
}

/// The elements of a tuple value.
#[derive(Debug, PartialEq)]
pub struct TupleVal(pub Box<[Value]>);

impl Clone for TupleVal {
    #[inline]
    fn clone(&self) -> Self {
        let mut items = Vec::with_capacity(self.0.len());
        for v in &self.0 {
            items.push(v.dup());
        }
        TupleVal(items.into_boxed_slice())
    }
}

impl std::ops::Deref for TupleVal {
    type Target = [Value];

    #[inline]
    fn deref(&self) -> &[Value] {
        &self.0
    }
}

impl std::ops::DerefMut for TupleVal {
    #[inline]
    fn deref_mut(&mut self) -> &mut [Value] {
        &mut self.0
    }
}

impl Value {
    /// Whether the value is a plain scalar: no reference count, nothing to drop.
    #[inline(always)]
    pub fn is_plain(&self) -> bool {
        matches!(
            self,
            Value::Unit
                | Value::Bool(_)
                | Value::Int(_)
                | Value::U64(_)
                | Value::Ptr(_)
                | Value::Float(_)
                | Value::F32(_)
                | Value::Char(_)
        )
    }

    /// `clone`, with every plain scalar (no reference count, nothing to drop) copied inline: a
    /// register copy of an integer or a float is the commonest clone there is, and the derived
    /// one is a call that dispatches on the variant.
    #[inline(always)]
    pub fn dup(&self) -> Value {
        match self {
            Value::Int(i) => Value::Int(*i),
            Value::Float(f) => Value::Float(*f),
            Value::Bool(b) => Value::Bool(*b),
            Value::Unit => Value::Unit,
            Value::U64(n) => Value::U64(*n),
            Value::Ptr(p) => Value::Ptr(*p),
            Value::F32(f) => Value::F32(*f),
            Value::Char(c) => Value::Char(*c),
            other => other.clone(),
        }
    }
    #[inline]
    pub fn str(s: &str) -> Value {
        Value::Str(Rc::from(s))
    }

    #[inline]
    pub fn bytes(b: &[u8]) -> Value {
        Value::Bytes(Rc::from(b))
    }

    #[inline]
    pub fn range(start: i64, end: i64, inclusive: bool) -> Value {
        Value::Range(Rc::new(RangeVal {
            start,
            end,
            inclusive,
        }))
    }

    #[inline]
    pub fn tuple(items: Vec<Value>) -> Value {
        Value::Tuple(Rc::new(TupleVal(items.into_boxed_slice())))
    }

    #[inline]
    pub fn strukt(ty: TypeId, fields: impl Into<StructFields>) -> Value {
        let mut fields = fields.into();
        fields.shrink_to_fit();
        Value::Struct(Rc::new(StructVal { ty, fields }))
    }

    #[inline]
    pub fn variant(ty: TypeId, variant: u32, payload: impl Into<Payload>) -> Value {
        let mut payload = payload.into();
        payload.shrink_to_fit();
        Value::Enum(Rc::new(EnumVal {
            ty,
            variant,
            payload,
        }))
    }

    /// [`Value::variant`] for a payload already of exactly its length (no capacity to give back).
    #[inline]
    pub fn variant_exact(ty: TypeId, variant: u32, payload: Payload) -> Value {
        Value::Enum(Rc::new(EnumVal {
            ty,
            variant,
            payload,
        }))
    }

    #[inline]
    pub fn list(items: Vec<Value>) -> Value {
        Value::List(ListObj::new(items))
    }

    /// The value with `SomeObj` spelled as the boxed enum it stands for; any other value as it is.
    /// For the walkers (`show`, comparison, hashing, cloning, conversion) that read an `Option`
    /// through its enum shape.
    #[inline]
    pub fn unsugar(&self) -> std::borrow::Cow<'_, Value> {
        match self {
            Value::SomeObj(rc) => {
                std::borrow::Cow::Owned(Value::option(Some(Value::Obj(Rc::clone(rc)))))
            }
            other => std::borrow::Cow::Borrowed(other),
        }
    }

    /// The prelude `Option`: `none`, or `some(v)`.
    #[inline]
    pub fn option(inner: Option<Value>) -> Value {
        use colibri_check::types::{OPTION_TYPE, VARIANT_NONE, VARIANT_SOME};
        match inner {
            Some(v) => Value::variant(OPTION_TYPE, VARIANT_SOME, one(v)),
            None => Value::variant(OPTION_TYPE, VARIANT_NONE, Payload::new()),
        }
    }

    /// Whether the value owns other values.
    fn is_composite(&self) -> bool {
        matches!(
            self,
            Value::Struct(_) | Value::Tuple(_) | Value::Enum(_) | Value::Dyn(_)
        )
    }
}

/// The value of a variable slot, looking through a cell.
#[inline]
pub fn unwrap_cell_ref(v: &Value) -> Value {
    match v {
        Value::Cell(c) => c.get(),
        other => other.clone(),
    }
}

/// The value a cell holds, for a variable that is handed back to its owner.
#[inline]
pub fn unwrap_cell(v: Value) -> Value {
    match v {
        Value::Cell(c) if Rc::strong_count(&c) == 1 => c.take(),
        Value::Cell(c) => c.get(),
        other => other,
    }
}

// ---- dropping deeply nested values ----
//
// A list built as `Cons(1, Cons(2, ...))` a million deep would overflow the Rust stack if its
// destructor recursed once per node. Past a modest depth, destruction switches to an explicit
// worklist.

/// How many nested destructors may run recursively before switching to the worklist.
const MAX_DROP_DEPTH: u32 = 256;

thread_local! {
    static DROP_DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// Destroys the children of a struct or enum that is being dropped.
#[inline]
fn drop_children<A: smallvec::Array<Item = Value>>(children: &mut SmallVec<A>) {
    if !children.iter().any(Value::is_composite) {
        return;
    }
    drop_deep(std::mem::take(children));
}

/// The part of [`drop_children`] (and `TupleVal` / `DynVal` drops) for children that own
/// composites.
#[cold]
fn drop_deep<I: IntoIterator<Item = Value>>(children: I) {
    let depth = DROP_DEPTH.with(Cell::get);
    if depth < MAX_DROP_DEPTH {
        DROP_DEPTH.with(|d| d.set(depth + 1));
        drop(children);
        DROP_DEPTH.with(|d| d.set(depth));
        return;
    }
    let mut work: Vec<Value> = children.into_iter().collect();
    while let Some(value) = work.pop() {
        dismantle(value, &mut work);
    }
}

/// Moves the children of `value` onto `work` when it is the last owner, then drops the (now
/// shallow) value.
fn dismantle(mut value: Value, work: &mut Vec<Value>) {
    let mut take = |items: &mut [Value]| {
        work.extend(
            items
                .iter_mut()
                .filter(|v| v.is_composite())
                .map(|v| std::mem::replace(v, Value::Unit)),
        );
    };
    match &mut value {
        Value::Struct(rc) => {
            if let Some(s) = Rc::get_mut(rc) {
                take(&mut s.fields);
            }
        }
        Value::Enum(rc) => {
            if let Some(e) = Rc::get_mut(rc) {
                take(&mut e.payload);
            }
        }
        Value::Tuple(rc) => {
            if let Some(items) = Rc::get_mut(rc) {
                take(items);
            }
        }
        Value::Dyn(rc) => {
            if let Some(d) = Rc::get_mut(rc)
                && d.val.is_composite()
            {
                work.push(std::mem::replace(&mut d.val, Value::Unit));
            }
        }
        _ => {}
    }
}

impl Drop for StructVal {
    fn drop(&mut self) {
        drop_children(&mut self.fields);
    }
}

impl Drop for EnumVal {
    fn drop(&mut self) {
        drop_children(&mut self.payload);
    }
}

impl Drop for TupleVal {
    fn drop(&mut self) {
        if self.0.iter().any(Value::is_composite) {
            drop_deep(Vec::from(std::mem::take(&mut self.0)));
        }
    }
}

impl Drop for DynVal {
    fn drop(&mut self) {
        if self.val.is_composite() {
            drop_deep(Some(std::mem::replace(&mut self.val, Value::Unit)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chain a million values deep, built and dropped without recursing a million times.
    #[test]
    fn dropping_a_very_deep_value_does_not_overflow_the_stack() {
        let mut list = Value::variant(TypeId(0), 0, Vec::new());
        for i in 0..1_000_000 {
            list = Value::variant(TypeId(0), 1, vec![Value::Int(i), list]);
        }
        drop(list);
    }

    #[test]
    fn nested_tuples_and_structs_drop_too() {
        let mut v = Value::Unit;
        for _ in 0..200_000 {
            v = Value::tuple(vec![Value::strukt(TypeId(0), vec![v])]);
        }
        drop(v);
    }

    #[test]
    fn dropping_a_very_deep_tuple_chain_does_not_overflow_the_stack() {
        let mut v = Value::Unit;
        for _ in 0..20_000 {
            v = Value::tuple(vec![v]);
        }
        drop(v);
    }

    #[test]
    fn dropping_a_very_deep_dyn_chain_does_not_overflow_the_stack() {
        let mut v = Value::Unit;
        for i in 0..20_000 {
            v = Value::Dyn(Rc::new(DynVal { impl_id: i, val: v }));
        }
        drop(v);
    }

    #[test]
    fn a_shared_value_survives_the_drop_of_one_owner() {
        let inner = Value::strukt(TypeId(0), vec![Value::Int(1)]);
        let outer = Value::tuple(vec![inner.clone(), inner.clone()]);
        drop(outer);
        assert!(matches!(inner, Value::Struct(_)));
    }

    #[test]
    fn make_mut_on_a_shared_struct_copies_it_once() {
        let inner = Value::str("kept");
        let a = Value::strukt(TypeId(0), vec![Value::Int(1), inner.clone()]);
        let Value::Struct(mut one) = a.clone() else {
            unreachable!()
        };
        let Value::Struct(shared) = &a else {
            unreachable!()
        };
        let Value::Str(text) = &inner else {
            unreachable!()
        };
        // `inner`, and the field of `a`.
        assert_eq!(Rc::strong_count(text), 2);
        Rc::make_mut(&mut one).fields[0] = Value::Int(2);
        // The copy holds the string too (one more reference); the original is untouched.
        assert_eq!(Rc::strong_count(text), 3);
        assert_eq!(Rc::strong_count(shared), 1);
        assert_eq!(shared.fields[0], Value::Int(1));
        assert_eq!(one.fields[0], Value::Int(2));
        // Now unshared: a second write does not copy again.
        Rc::make_mut(&mut one).fields[0] = Value::Int(3);
        assert_eq!(Rc::strong_count(text), 3);
    }

    #[cfg(target_pointer_width = "64")]
    /// One value of every variant, with its name.
    fn every_variant() -> Vec<(&'static str, Value)> {
        use crate::heap::{MapObj, SetObj};
        use crate::ordered::OrderedMap;
        let list = ListObj::new(vec![Value::Int(1)]);
        let obj = ClassObj::new(TypeId(0), vec![Value::Int(1)]);
        // Marked released: a class object that is dropped otherwise is a bug the debug build says.
        drop(obj.take_fields());
        vec![
            ("Unit", Value::Unit),
            ("Bool", Value::Bool(true)),
            ("Int", Value::Int(-7)),
            ("U64", Value::U64(u64::MAX)),
            ("Ptr", Value::Ptr(0x1000)),
            ("Float", Value::Float(2.5)),
            ("F32", Value::F32(2.5)),
            ("Char", Value::Char('x')),
            ("Str", Value::str("abc")),
            ("Bytes", Value::bytes(b"abc")),
            ("ByteBuf", Value::ByteBuf(Rc::new(RefCell::new(vec![1u8])))),
            ("Struct", Value::strukt(TypeId(0), vec![Value::Int(1)])),
            ("Tuple", Value::tuple(vec![Value::Int(1)])),
            ("Enum", Value::variant(TypeId(0), 1, vec![Value::Int(1)])),
            ("List", Value::List(Rc::clone(&list))),
            ("Map", Value::Map(MapObj::new(OrderedMap::new()))),
            ("Set", Value::Set(SetObj::new(OrderedMap::new()))),
            ("Obj", Value::Obj(Rc::clone(&obj))),
            ("SomeObj", Value::SomeObj(obj)),
            (
                "Host",
                Value::Host(Rc::new(HostRef {
                    ty: TypeId(0),
                    index: 0,
                    generation: 0,
                })),
            ),
            ("Weak", Value::Weak(Weak::new())),
            (
                "Dyn",
                Value::Dyn(Rc::new(DynVal {
                    impl_id: 0,
                    val: Value::Int(1),
                })),
            ),
            ("Fn", Value::Fn(FnId(0), Rc::from("f"))),
            (
                "Closure",
                Value::Closure(Rc::new(ClosureObj {
                    f: FnId(0),
                    generation: 0,
                    captures: Vec::new(),
                })),
            ),
            ("Cell", Value::Cell(CellObj::new(Value::Int(1)))),
            (
                "Range",
                Value::Range(Rc::new(RangeVal {
                    start: 0,
                    end: 1,
                    inclusive: false,
                })),
            ),
            ("Iter", Value::Iter(IterObj::over_list(list))),
            (
                "Buf",
                Value::Buf(BufObj::zeroed(crate::buf::ElemKind::F32, 2).unwrap()),
            ),
            (
                "Sync",
                Value::Sync(crate::sync::SyncHandle::params(
                    crate::sync::AtomicArray::new(1),
                )),
            ),
        ]
    }

    #[cfg(target_pointer_width = "64")]
    /// The tag byte of every variant is the one the contract declares (`layout::declared_tag`), they
    /// are 0, 1, 2, ... in declaration order, and a plain scalar is exactly a tag below
    /// `layout::FIRST_BOXED`. The native tier tests tags with those constants.
    #[test]
    fn every_variant_has_its_declared_tag() {
        let all = every_variant();
        assert_eq!(all.len(), usize::from(layout::TAG_SYNC) + 1);
        for (i, (name, v)) in all.iter().enumerate() {
            assert_eq!(layout::tag_byte(v), layout::declared_tag(v), "{name}");
            assert_eq!(
                usize::from(layout::tag_byte(v)),
                i,
                "{name}: declaration order"
            );
            assert_eq!(
                v.is_plain(),
                layout::tag_byte(v) < layout::FIRST_BOXED,
                "{name}: plain scalars are the tags below FIRST_BOXED"
            );
        }
    }

    #[cfg(target_pointer_width = "64")]
    /// Letting go of a plain scalar is writing the unit tag over its first byte (the inline drop of
    /// native code): whatever the payload bytes say afterwards, the value is `()` and nothing runs.
    #[test]
    fn a_plain_scalar_becomes_unit_by_writing_its_tag_byte() {
        for (name, mut v) in every_variant() {
            if !v.is_plain() {
                continue;
            }
            // SAFETY: byte 0 of a `Value` is its tag; `TAG_UNIT` is a valid tag, and a `Unit`
            // reads no payload, so the payload bytes that stay are never looked at.
            unsafe {
                std::ptr::from_mut(&mut v)
                    .cast::<u8>()
                    .write(layout::TAG_UNIT)
            };
            assert!(matches!(v, Value::Unit), "{name}");
        }
    }

    #[cfg(target_pointer_width = "64")]
    /// The word at `layout::WORD` of a `List` is the same for every clone of one list and differs
    /// between lists: it is what native code compares to know a list again.
    #[test]
    fn the_word_of_a_list_identifies_the_list() {
        let a = ListObj::new(Vec::new());
        let b = ListObj::new(Vec::new());
        let (va, va2, vb) = (
            Value::List(Rc::clone(&a)),
            Value::List(Rc::clone(&a)),
            Value::List(b),
        );
        // SAFETY: all three are `List`s: a thin pointer at `WORD`.
        let (wa, wa2, wb) = unsafe { (layout::word(&va), layout::word(&va2), layout::word(&vb)) };
        assert_eq!(wa, wa2);
        assert_ne!(wa, wb);
        assert_ne!(wa, 0);
    }

    #[cfg(target_pointer_width = "64")]
    /// Reads a word of `object` at `offset`, as native code does.
    ///
    /// # Safety
    /// `offset` must be inside the object and hold a `T`.
    unsafe fn read_at<T: Copy, O>(object: *const O, offset: usize) -> T {
        // SAFETY: the caller's.
        unsafe { object.cast::<u8>().add(offset).cast::<T>().read() }
    }

    #[cfg(target_pointer_width = "64")]
    /// The body of a list, read by the offsets of the contract, says what the list says: the
    /// length, the buffer, the borrow flag (0 free, 1 while a reader runs, -1 while a writer does),
    /// and a capacity that is the one a `Vec` pushed the same way has at every step (the memory
    /// account sees the same block sizes as before the body was owned).
    #[test]
    fn a_list_body_is_read_through_its_offsets() {
        let list = ListObj::new(Vec::new());
        let at = Rc::as_ptr(&list);
        let mut mirror: Vec<Value> = Vec::new();
        let read = |what: usize| -> usize {
            // SAFETY: the word at each of these offsets is a `usize`/`isize`/pointer.
            unsafe { read_at::<usize, _>(at, what) }
        };
        assert_eq!(read(layout::LIST_LEN), 0);
        assert_eq!(read(layout::LIST_CAP), 0);
        for i in 0..70 {
            assert!(list.push(Value::Int(i)).is_ok());
            mirror.push(Value::Int(i));
            assert_eq!(read(layout::LIST_LEN), mirror.len());
            assert_eq!(read(layout::LIST_CAP), mirror.capacity(), "after {i}");
            assert_eq!(read(layout::LIST_PTR), list.buffer().0 as usize);
        }
        // The elements are where the pointer says.
        // SAFETY: `len` initialised values at the pointer.
        let first: Value = unsafe {
            read_at::<*const Value, _>(at, layout::LIST_PTR)
                .add(41)
                .read()
        };
        assert_eq!(first, Value::Int(41));
        std::mem::forget(first);
        // A list built from a vector with slack keeps the slack, and `clear` hands out the block.
        let mut v = Vec::with_capacity(10);
        v.push(Value::Int(1));
        let slack = ListObj::new(v);
        // SAFETY: `LIST_CAP` is the offset of a `usize` in the live list object `slack`.
        let cap = unsafe { read_at::<usize, _>(Rc::as_ptr(&slack), layout::LIST_CAP) };
        assert_eq!(cap, 10);
        let taken = slack.clear().unwrap();
        assert_eq!(taken.capacity(), 10);
        // SAFETY: `LIST_CAP` is the offset of a `usize` in the live list object `slack`.
        let cap = unsafe { read_at::<usize, _>(Rc::as_ptr(&slack), layout::LIST_CAP) };
        assert_eq!(cap, 0);
        // The borrow flag: 0 at rest, 1 under `with`, -1 under `update`.
        let flag = || {
            // SAFETY: `borrow` is an `isize` at its offset.
            unsafe { read_at::<isize, _>(at, layout::LIST_BORROW) }
        };
        assert_eq!(flag(), 0);
        list.with(|_| assert_eq!(flag(), 1));
        list.update(0, false, |_| assert_eq!(flag(), -1)).unwrap();
        assert_eq!(flag(), 0);
    }

    #[cfg(target_pointer_width = "64")]
    /// A class object read by the offsets of the contract, for every number of fields around the
    /// inline cut-off: where the fields are, the length, the type id and the flags.
    #[test]
    fn a_class_object_is_read_through_its_offsets() {
        for n in 0..=(layout::OBJ_INLINE + 3) {
            let fields: Vec<Value> = (0..n as i64).map(|i| Value::Int(100 + i)).collect();
            let obj = ClassObj::new(TypeId(7), fields);
            let at = Rc::as_ptr(&obj);
            // SAFETY: the offsets are of a `u32`, `i32` and `bool`s of the object.
            unsafe {
                assert_eq!(read_at::<u32, _>(at, layout::OBJ_TY), 7);
                assert_eq!(read_at::<u32, _>(at, layout::OBJ_LEN) as usize, n);
                assert_eq!(read_at::<i32, _>(at, layout::OBJ_BORROW), 0);
                assert!(!read_at::<bool, _>(at, layout::OBJ_FROZEN));
            }
            let base: *const Value = if n <= layout::OBJ_INLINE {
                // SAFETY: the fields start there, inline.
                unsafe { at.cast::<u8>().add(layout::OBJ_FIELDS).cast() }
            } else {
                // SAFETY: a pointer to the block is stored there.
                unsafe { read_at::<*const Value, _>(at, layout::OBJ_FIELDS) }
            };
            for i in 0..n {
                // SAFETY: field `i < n` is initialised there.
                let v = unsafe { &*base.add(i) };
                assert_eq!(*v, Value::Int(100 + i as i64), "{n} fields, field {i}");
            }
            obj.freeze();
            // SAFETY: `OBJ_FROZEN` is the offset of a `bool` in the live object.
            assert!(unsafe { read_at::<bool, _>(at, layout::OBJ_FROZEN) });
            obj.with_fields(|_| {
                // SAFETY: `OBJ_BORROW` is the offset of an `i32` in the live object.
                assert_eq!(unsafe { read_at::<i32, _>(at, layout::OBJ_BORROW) }, 1);
            });
            drop(obj.take_fields());
            // SAFETY: `OBJ_LEN` and `OBJ_RELEASED` are the offsets of a `u32` and a `bool` of the
            // object, which `take_fields` leaves live (only its fields are gone).
            unsafe {
                assert_eq!(read_at::<u32, _>(at, layout::OBJ_LEN), 0);
                assert!(read_at::<bool, _>(at, layout::OBJ_RELEASED));
            }
        }
    }
}
