//! The layout of `Value` that native code relies on, and the one probe that checks it at start.
//!
//! # The contract
//!
//! It is written down in `colibri_core::value::layout` (read that first): a `Value` is 24 bytes,
//! `repr(u8)`, its first byte is the tag (the declaration index of the variant), `Int` and `Float`
//! keep their 8 bytes at offset 8, `Bool` its byte at offset 1, the `Rc` of a `List` is the word at
//! offset 8, every plain scalar has a tag below `FIRST_BOXED` and letting one go is writing the
//! unit tag. The build checks what a constant can read, `colibri-core`'s tests the rest.
//!
//! Nothing here assumes the layout of an `Rc`, a `ListObj`, a `Vec` or a `RefCell`.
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
//! The offsets and tags compiled code uses are the fields of [`Layout`], read from the probe, never
//! the constants of the contract directly, so that what was checked is what is emitted.

use std::sync::OnceLock;

use colibri_core::heap::ListObj;
use colibri_core::value::{Value, layout as contract};

/// Where the parts of a `Value` are, as the probe found them.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Layout {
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
}

/// The tag byte of `v`.
fn tag_of(v: &Value) -> u8 {
    // SAFETY: `Value` is `repr(u8)`: the first byte of any value is its tag, initialised.
    unsafe { std::ptr::from_ref(v).cast::<u8>().read() }
}

/// The 8 bytes at `off` of `v`.
///
/// SAFETY: `v` must have 8 initialised bytes at `off` (`Int`, `Float`, `List`).
unsafe fn word_at(v: &Value, off: usize) -> i64 {
    // SAFETY: the caller's.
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
/// SAFETY: `v` must have an initialised byte at `off` (`Bool`).
unsafe fn byte_at(v: &Value, off: usize) -> u8 {
    // SAFETY: the caller's.
    unsafe { std::ptr::from_ref(v).cast::<u8>().add(off).read() }
}

/// The layout, checked by building a value of each kind and reading it back through the offsets
/// that compiled code uses. `None` when it is not the one assumed.
pub(crate) fn probe() -> Option<Layout> {
    if std::mem::size_of::<Value>() != contract::SIZE
        || std::mem::align_of::<Value>() != contract::ALIGN
        || std::mem::size_of::<Option<Value>>() != contract::SIZE
    {
        return None;
    }
    let lay = Layout {
        tag_unit: 0,
        tag_int: 0,
        tag_float: 0,
        tag_bool: 0,
        tag_list: 0,
        first_boxed: contract::FIRST_BOXED,
        word: contract::WORD as i32,
        byte: contract::BYTE as i32,
        size: contract::SIZE as i64,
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
    let lay = Layout {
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
    (scalars && lists && declared && split && distinct).then_some(lay)
}

/// The layout native code may use, or `None` (checked once per process).
pub(crate) fn get() -> Option<Layout> {
    static LAYOUT: OnceLock<Option<Layout>> = OnceLock::new();
    *LAYOUT.get_or_init(probe)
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
        assert_ne!(lay.tag_int, lay.tag_float);
        assert_eq!(get().map(|l| l.tag_list), Some(lay.tag_list));
    }
}
