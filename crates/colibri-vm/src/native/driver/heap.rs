//! What compiled code does with class objects, lists and reference counts (`lower/inline.rs`),
//! step for step, in Rust: raw reads and writes through the offsets the probe found, from the
//! pointer a register holds, and nothing else. No `&` or `&mut` to an object, a field or an
//! element is made, as none is in machine code, so what Miri checks is that the pointers compiled
//! code derives from the `Rc` word of a register stay valid while the Rust side (`ClassObj`,
//! `ListObj`, `Guard`) reads and writes the same memory with references, as the helpers do.
//!
//! Each function returns `None` where the machine code leaves for its slow block (nothing changed
//! by then) and the result of the instruction where it does the work.
//!
//! # The contract of the `unsafe fn`s here
//!
//! Every pointer to a `Value` (`at`, `to`, `from`) is the address of a live register: 24
//! initialised bytes of the register file, that the Rust side does not use while the function
//! runs, and `hl` is the layout the probe found (`Hl::get`), whose every offset `layout::check_heap`
//! read back from real objects. What each function reads through an offset it reads after the
//! tag of the register says what is there (`rc_object` tests the tag before it follows the word),
//! and the objects the words lead to are alive because the register (or the local of the scenario)
//! holds a reference. Every index is tested against the length that the object states before it
//! is used (`obj_field`: `idx < len`; `list_elem`: `idx < len`; `list_push`: `len < cap`), and a
//! pointer word (the block of fields, the buffer, the guard) is followed only when the object's
//! own flags and counts were read first, exactly as the machine code does. So each `SAFETY`
//! comment below says "the caller's" and names what it adds.
//!
//! The reference counts are changed by hand (`count`): by the protocol that `Rc` has in the layout
//! the probe checked (`probe_rc` finds the strong count by experiment), and the scenarios compare
//! them with `Rc::strong_count` after every step. The tests of this file are the Miri cases of
//! those claims (`native::driver`, the Miri job).

use std::rc::Rc;

use colibri_check::types::TypeId;
use colibri_core::heap::{ClassObj, ListObj};
use colibri_core::value::Value;

use crate::native::Kind;
use crate::native::layout::{self, Heap, Layout};

/// The layout the probe found, whole.
pub struct Hl {
    pub lay: Layout,
    pub h: Heap,
}

impl Hl {
    pub fn get() -> Hl {
        let lay = layout::get().expect("the layout the native tier assumes");
        let h = lay.heap.expect("the heap layout the native tier assumes");
        Hl { lay, h }
    }

    fn tag_of_kind(&self, k: Kind) -> u8 {
        match k {
            Kind::Unit => self.lay.tag_unit,
            Kind::Int => self.lay.tag_int,
            Kind::Float => self.lay.tag_float,
            Kind::Bool => self.lay.tag_bool,
        }
    }
}

unsafe fn rd<T: Copy>(p: *const u8, off: i32) -> T {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe { p.offset(off as isize).cast::<T>().read() }
}

unsafe fn wr<T>(p: *mut u8, off: i32, v: T) {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe { p.offset(off as isize).cast::<T>().write(v) }
}

/// # Safety
/// `at` is a value.
unsafe fn tag(at: *const Value) -> u8 {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe { rd::<u8>(at.cast(), 0) }
}

/// The `Rc` word of the value at `at`, as a pointer.
unsafe fn word(hl: &Hl, at: *const Value) -> *mut u8 {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe { rd::<*mut u8>(at.cast(), hl.lay.word) }
}

/// `rc_object`: the object of the `Rc` in the register at `at`, when it has tag `t`.
unsafe fn rc_object(hl: &Hl, at: *const Value, t: u8) -> Option<*mut u8> {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe { (tag(at) == t).then(|| word(hl, at).offset(hl.h.rc_data as isize)) }
}

/// `need_tag_in` of `rc_tag_mask`: a tag of 32 or more is in no mask.
fn counted(hl: &Hl, t: u8) -> bool {
    t < 32 && hl.h.rc_tag_mask() >> t & 1 != 0
}

/// `obj_field`.
pub unsafe fn obj_field(hl: &Hl, at: *const Value, idx: u16, write: bool) -> Option<*mut u8> {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe {
        let o = rc_object(hl, at, hl.h.tag_obj)?;
        if write && rd::<u8>(o, hl.h.obj_frozen) != 0 {
            return None;
        }
        let borrow = rd::<i32>(o, hl.h.obj_borrow);
        if (write && borrow != 0) || (!write && borrow < 0) {
            return None;
        }
        let len = rd::<u32>(o, hl.h.obj_len);
        if len <= u32::from(idx) {
            return None;
        }
        let base = if len <= hl.h.obj_inline {
            o.offset(hl.h.obj_fields as isize)
        } else {
            rd::<*mut u8>(o, hl.h.obj_fields)
        };
        Some(base.offset(idx as isize * hl.lay.size as isize))
    }
}

/// `scalar_at`: the bits of the scalar of kind `k` at `at`.
pub unsafe fn scalar_at(hl: &Hl, at: *const u8, k: Kind) -> Option<i64> {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe {
        if rd::<u8>(at, 0) != hl.tag_of_kind(k) {
            return None;
        }
        Some(match k {
            Kind::Int | Kind::Float => rd::<i64>(at, hl.lay.word),
            Kind::Bool => i64::from(rd::<u8>(at, hl.lay.byte)),
            Kind::Unit => 0,
        })
    }
}

/// `put_scalar`.
unsafe fn put_scalar(hl: &Hl, at: *mut u8, k: Kind, bits: i64) {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe {
        wr::<u8>(at, 0, hl.tag_of_kind(k));
        match k {
            Kind::Int | Kind::Float => wr::<i64>(at, hl.lay.word, bits),
            Kind::Bool => wr::<u8>(at, hl.lay.byte, bits as u8),
            Kind::Unit => {}
        }
    }
}

unsafe fn is_plain(hl: &Hl, at: *const u8) -> bool {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe { rd::<u8>(at, 0) < hl.lay.first_boxed }
}

/// `copy_words`: 24 bytes, as bytes (what is not initialised stays so).
unsafe fn copy_words(from: *const u8, to: *mut u8) {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe { std::ptr::copy_nonoverlapping(from, to, 24) }
}

unsafe fn count(hl: &Hl, w: *mut u8, by: isize) {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe {
        let n = rd::<usize>(w, hl.h.rc_strong);
        wr::<usize>(w, hl.h.rc_strong, n.wrapping_add_signed(by));
    }
}

/// `dup_into`: `*to = (*from).dup()` for a plain scalar or a counted `Rc`, over a plain scalar.
pub unsafe fn dup_into(hl: &Hl, from: *const Value, to: *mut Value) -> Option<()> {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe {
        if !is_plain(hl, to.cast()) {
            return None;
        }
        let t = tag(from);
        if t < hl.lay.first_boxed {
            copy_words(from.cast(), to.cast());
        } else if counted(hl, t) {
            count(hl, word(hl, from), 1);
            copy_words(from.cast(), to.cast());
        } else {
            return None;
        }
        Some(())
    }
}

/// `drop_inline`: a plain scalar becomes `()`; a counted `Rc` with another reference becomes `()`
/// and then loses one count; the last reference is not touched.
pub unsafe fn drop_inline(hl: &Hl, at: *mut Value) -> Option<()> {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe {
        let t = tag(at);
        if t < hl.lay.first_boxed {
            wr::<u8>(at.cast(), 0, hl.lay.tag_unit);
            return Some(());
        }
        if !counted(hl, t) {
            return None;
        }
        let w = word(hl, at);
        if rd::<usize>(w, hl.h.rc_strong) <= 1 {
            return None;
        }
        wr::<u8>(at.cast(), 0, hl.lay.tag_unit);
        count(hl, w, -1);
        Some(())
    }
}

/// `store_local_inline`: `to = take(from)`, letting go of what `to` held as `drop_inline` does.
pub unsafe fn store_local_inline(hl: &Hl, to: *mut Value, from: *mut Value) -> Option<()> {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe {
        let t = tag(to);
        let old = if t < hl.lay.first_boxed {
            None
        } else if counted(hl, t) {
            let w = word(hl, to);
            if rd::<usize>(w, hl.h.rc_strong) <= 1 {
                return None;
            }
            Some(w)
        } else {
            return None;
        };
        copy_words(from.cast(), to.cast());
        wr::<u8>(from.cast(), 0, hl.lay.tag_unit);
        if let Some(w) = old {
            count(hl, w, -1);
        }
        Some(())
    }
}

/// `obj_get_inline` of a scalar of kind `k`.
pub unsafe fn obj_get(hl: &Hl, at: *const Value, idx: u16, k: Kind) -> Option<i64> {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe { scalar_at(hl, obj_field(hl, at, idx, false)?, k) }
}

/// `obj_get_inline` of any value, into `to`.
pub unsafe fn obj_get_value(hl: &Hl, at: *const Value, idx: u16, to: *mut Value) -> Option<()> {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe { dup_into(hl, obj_field(hl, at, idx, false)?.cast(), to) }
}

/// `obj_set_inline` of a scalar.
pub unsafe fn obj_set(hl: &Hl, at: *const Value, idx: u16, k: Kind, bits: i64) -> Option<()> {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe {
        let field = obj_field(hl, at, idx, true)?;
        if !is_plain(hl, field) {
            return None;
        }
        put_scalar(hl, field, k, bits);
        Some(())
    }
}

/// `obj_set_inline` of the value in `from`, which moves.
pub unsafe fn obj_set_value(hl: &Hl, at: *const Value, idx: u16, from: *mut Value) -> Option<()> {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe {
        let field = obj_field(hl, at, idx, true)?;
        if !is_plain(hl, field) {
            return None;
        }
        copy_words(from.cast(), field);
        wr::<u8>(from.cast(), 0, hl.lay.tag_unit);
        Some(())
    }
}

/// `unpack_inline` of part 0 into `to`: an object's field 0, or the object of a `SomeObj`.
pub unsafe fn unpack_value(hl: &Hl, at: *const Value, i: u16, to: *mut Value) -> Option<()> {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe {
        if i == 0 && tag(at) == hl.h.tag_some_obj {
            if !is_plain(hl, to.cast()) {
                return None;
            }
            let w = word(hl, at);
            count(hl, w, 1);
            wr::<u8>(to.cast(), 0, hl.h.tag_obj);
            wr::<*mut u8>(to.cast(), hl.lay.word, w);
            return Some(());
        }
        obj_get_value(hl, at, i, to)
    }
}

/// `list_object`.
unsafe fn list_object(hl: &Hl, at: *const Value, write: bool) -> Option<*mut u8> {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe {
        let l = rc_object(hl, at, hl.lay.tag_list)?;
        let borrow = rd::<isize>(l, hl.h.list_borrow);
        if (write && borrow != 0) || (!write && borrow < 0) {
            return None;
        }
        if write {
            let g = rd::<*mut u8>(l, hl.h.list_guard).offset(hl.h.rc_data as isize);
            if rd::<u64>(g, hl.h.guard_held) != 0 {
                return None;
            }
        }
        Some(l)
    }
}

/// `list_elem`: the address of element `idx`, unsigned.
unsafe fn list_elem(hl: &Hl, l: *mut u8, idx: i64) -> Option<*mut u8> {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe {
        if (idx as u64) >= rd::<usize>(l, hl.h.list_len) as u64 {
            return None;
        }
        let buf = rd::<*mut u8>(l, hl.h.list_ptr);
        Some(buf.offset(idx as isize * hl.lay.size as isize))
    }
}

/// `list_len_inline`.
pub unsafe fn list_len(hl: &Hl, at: *const Value) -> Option<i64> {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe { Some(rd::<usize>(list_object(hl, at, false)?, hl.h.list_len) as i64) }
}

/// `list_get_inline` of a scalar.
pub unsafe fn list_get(hl: &Hl, at: *const Value, idx: i64, k: Kind) -> Option<i64> {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe { scalar_at(hl, list_elem(hl, list_object(hl, at, false)?, idx)?, k) }
}

/// `list_get_inline` of any value, into `to`.
pub unsafe fn list_get_value(hl: &Hl, at: *const Value, idx: i64, to: *mut Value) -> Option<()> {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe {
        let e = list_elem(hl, list_object(hl, at, false)?, idx)?;
        dup_into(hl, e.cast(), to)
    }
}

/// `list_set_inline` of a scalar.
pub unsafe fn list_set(hl: &Hl, at: *const Value, idx: i64, k: Kind, bits: i64) -> Option<()> {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe {
        let e = list_elem(hl, list_object(hl, at, true)?, idx)?;
        if !is_plain(hl, e) {
            return None;
        }
        put_scalar(hl, e, k, bits);
        Some(())
    }
}

/// `list_set_inline` of the value in `from`, which moves.
pub unsafe fn list_set_value(hl: &Hl, at: *const Value, idx: i64, from: *mut Value) -> Option<()> {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe {
        let e = list_elem(hl, list_object(hl, at, true)?, idx)?;
        if !is_plain(hl, e) {
            return None;
        }
        copy_words(from.cast(), e);
        wr::<u8>(from.cast(), 0, hl.lay.tag_unit);
        Some(())
    }
}

/// `list_push_inline` of a scalar.
pub unsafe fn list_push(hl: &Hl, at: *const Value, k: Kind, bits: i64) -> Option<()> {
    // SAFETY: the caller's: the contract of the module doc.
    unsafe {
        let l = list_object(hl, at, true)?;
        let len = rd::<usize>(l, hl.h.list_len);
        if len >= rd::<usize>(l, hl.h.list_cap) {
            return None;
        }
        let slot = rd::<*mut u8>(l, hl.h.list_ptr).add(len * hl.lay.size as usize);
        put_scalar(hl, slot, k, bits);
        wr::<usize>(l, hl.h.list_len, len + 1);
        Some(())
    }
}

// ---- the scenarios ----

fn obj(fields: Vec<Value>) -> Rc<ClassObj> {
    ClassObj::new(TypeId(7), fields)
}

/// Lets a test object go the way `release` does: not through a hook.
fn bury(o: &Rc<ClassObj>) {
    o.discard();
}

fn counts(o: &Rc<ClassObj>) -> usize {
    Rc::strong_count(o)
}

/// Reading and writing the fields of class objects, inline: scalars of each kind, fields inline and
/// in a block, a field that is not the kind asked for, a field that does not exist, a dead object,
/// a frozen one, one that is borrowed by a reader and one by a writer.
pub fn class_objects_are_read_and_written_by_offset(regs: *mut Value) {
    let hl = &Hl::get();
    let own = obj(vec![Value::Int(5), Value::Float(2.5)]);
    let three = obj(vec![Value::Int(1), Value::Bool(true), Value::str("s")]);
    // SAFETY: everywhere below: `regs` points at registers that are live and not used by the
    // Rust side while a function here runs (the closures that borrow an object read its flag
    // only); the objects are alive as long as the register or the local that holds them.
    unsafe {
        regs.add(0).write(Value::Obj(Rc::clone(&own)));
        regs.add(1).write(Value::Obj(Rc::clone(&three)));
        regs.add(2).write(Value::Int(4));
        let (r0, r1, r2) = (regs.add(0), regs.add(1), regs.add(2));
        assert_eq!(obj_get(hl, r0, 0, Kind::Int), Some(5));
        assert_eq!(
            obj_get(hl, r0, 1, Kind::Float).map(|b| f64::from_bits(b as u64)),
            Some(2.5)
        );
        assert_eq!(
            obj_get(hl, r0, 1, Kind::Int),
            None,
            "not the kind asked for"
        );
        assert_eq!(obj_get(hl, r0, 2, Kind::Int), None, "no such field");
        assert_eq!(obj_get(hl, r1, 1, Kind::Bool), Some(1), "in a block");
        assert_eq!(
            obj_get(hl, r1, 2, Kind::Int),
            None,
            "a string is not an int"
        );
        assert_eq!(obj_get(hl, r2, 0, Kind::Int), None, "not an object");

        // The same through the Rust side.
        assert!(matches!(own.field(0), Some(Value::Int(5))));

        // A write: the field is a plain scalar, the object free.
        assert_eq!(obj_set(hl, r0, 0, Kind::Int, -9), Some(()));
        assert!(matches!(own.field(0), Some(Value::Int(-9))));
        assert_eq!(
            obj_set(hl, r0, 1, Kind::Float, 0.5f64.to_bits() as i64),
            Some(())
        );
        assert!(matches!(own.field(1), Some(Value::Float(f)) if f == 0.5));
        // A write over a field of another kind is a plain overwrite (the type checker keeps kinds
        // apart; native code does not care), but never over a string, which would leak it.
        assert_eq!(
            obj_set(hl, r1, 2, Kind::Int, 1),
            None,
            "the string is the helper's"
        );
        assert!(matches!(three.field(2), Some(Value::Str(s)) if &*s == "s"));
        assert_eq!(obj_set(hl, r1, 1, Kind::Bool, 0), Some(()));
        assert!(matches!(three.field(1), Some(Value::Bool(false))));

        // The flags: a reader lets a read through and refuses a write; a writer refuses both; a
        // frozen object refuses a write and not a read.
        own.with_fields(|_| {
            assert_eq!(obj_get(hl, r0, 0, Kind::Int), Some(-9), "a reader reads");
            assert_eq!(
                obj_set(hl, r0, 0, Kind::Int, 1),
                None,
                "and is not written under"
            );
        });
        own.update_field(0, |_| {
            assert_eq!(
                obj_get(hl, r0, 1, Kind::Float),
                None,
                "a writer is read by none"
            );
            assert_eq!(obj_set(hl, r0, 1, Kind::Float, 0), None);
        });
        own.freeze();
        assert_eq!(obj_set(hl, r0, 0, Kind::Int, 1), None, "frozen");
        assert_eq!(
            obj_get(hl, r0, 0, Kind::Int),
            Some(-9),
            "frozen objects are read"
        );
        own.unfreeze();
        assert_eq!(obj_set(hl, r0, 0, Kind::Int, 11), Some(()));
        assert!(matches!(own.field(0), Some(Value::Int(11))));

        // A dead object has no fields.
        regs.add(3).write(Value::Obj(obj(vec![Value::Int(1)])));
        let dead = match &*regs.add(3) {
            Value::Obj(o) => Rc::clone(o),
            _ => unreachable!(),
        };
        bury(&dead);
        assert_eq!(obj_get(hl, regs.add(3), 0, Kind::Int), None);
        assert_eq!(obj_set(hl, regs.add(3), 0, Kind::Int, 1), None);
        drop(regs.add(3).replace(Value::Unit));

        // A value moves into a field that holds a plain scalar and leaves `()` behind; what it
        // held is not counted again.
        let inner = obj(vec![Value::Int(0)]);
        regs.add(4).write(Value::Obj(Rc::clone(&inner)));
        assert_eq!(counts(&inner), 2);
        assert_eq!(obj_set_value(hl, r0, 1, regs.add(4)), Some(()));
        assert!(matches!(&*regs.add(4), Value::Unit));
        assert_eq!(counts(&inner), 2, "a move counts nothing");
        assert!(matches!(own.field(1), Some(Value::Obj(o)) if Rc::ptr_eq(&o, &inner)));
        // The field holds an object now: a write over it is the helper's (it releases).
        assert_eq!(obj_set(hl, r0, 1, Kind::Int, 1), None);
        // Put the field right, and let the inner object go the way a release does.
        drop(own.set_field(1, Value::Float(1.0)).ok());
        bury(&inner);
        drop(regs.add(0).replace(Value::Unit));
        drop(regs.add(1).replace(Value::Unit));
    }
    bury(&own);
    bury(&three);
}

/// A reference is copied, let go of and moved inline, with the protocol of `inline.rs`: a copy
/// counts one more, a let-go counts one fewer only when another remains and writes `()` first, and
/// the last reference, a value that is not a plain `Rc` (a weak reference, a string) and a
/// register that holds something are left to the helper without any change.
pub fn references_are_counted_inline_by_the_protocol(regs: *mut Value) {
    let hl = &Hl::get();
    let node = obj(vec![Value::Int(1), Value::Int(2)]);
    let weak = Rc::downgrade(&node);
    // SAFETY: as above.
    unsafe {
        let r = |i: usize| regs.add(i);
        r(0).write(Value::Obj(Rc::clone(&node)));
        assert_eq!(counts(&node), 2);
        // A copy into an empty register counts one more, and makes an equal value.
        assert_eq!(dup_into(hl, r(0), r(1)), Some(()));
        assert_eq!(counts(&node), 3);
        assert!(matches!(&*r(1), Value::Obj(o) if Rc::ptr_eq(o, &node)));
        // Into a register that holds a value: not done, nothing counted.
        assert_eq!(dup_into(hl, r(0), r(1)), None);
        assert_eq!(counts(&node), 3);
        // A plain scalar is a bit copy, a string and a weak reference are the helper's.
        r(2).write(Value::Int(8));
        assert_eq!(dup_into(hl, r(2), r(3)), Some(()));
        assert!(matches!(&*r(3), Value::Int(8)));
        r(4).write(Value::str("str"));
        assert_eq!(dup_into(hl, r(4), r(5)), None);
        r(6).write(Value::Weak(weak.clone()));
        assert_eq!(dup_into(hl, r(6), r(5)), None);
        assert_eq!(
            (Rc::weak_count(&node), counts(&node)),
            (2, 3),
            "the weak count is the helper's"
        );

        // A let-go counts down, and writes `()` first. The count is 3 (two registers and `node`).
        assert_eq!(drop_inline(hl, r(1)), Some(()));
        assert!(matches!(&*r(1), Value::Unit));
        assert_eq!(counts(&node), 2);
        // The last reference of a register is the helper's: the register keeps it.
        drop(node.clone());
        let last = obj(vec![Value::Int(3)]);
        r(7).write(Value::Obj(Rc::clone(&last)));
        drop(last);
        assert_eq!(
            drop_inline(hl, r(7)),
            None,
            "the last reference runs hooks: not inline"
        );
        assert!(matches!(&*r(7), Value::Obj(o) if Rc::strong_count(o) == 1));
        // A weak reference and a string are never counted inline.
        assert_eq!(drop_inline(hl, r(6)), None);
        assert_eq!(drop_inline(hl, r(4)), None);
        assert!(matches!(&*r(6), Value::Weak(_)) && matches!(&*r(4), Value::Str(_)));
        // A plain scalar is `()`.
        assert_eq!(drop_inline(hl, r(2)), Some(()));
        assert!(matches!(&*r(2), Value::Unit));

        // `StoreLocal`: the value moves, the old reference is counted down after the register has
        // the new one; over the last reference it is the helper's, and nothing moves.
        r(8).write(Value::Obj(Rc::clone(&node)));
        assert_eq!(counts(&node), 3);
        let other = obj(vec![Value::Int(9)]);
        r(9).write(Value::Obj(Rc::clone(&other)));
        assert_eq!(store_local_inline(hl, r(8), r(9)), Some(()));
        assert!(matches!(&*r(8), Value::Obj(o) if Rc::ptr_eq(o, &other)));
        assert!(matches!(&*r(9), Value::Unit));
        assert_eq!((counts(&node), counts(&other)), (2, 2));
        // Over the last reference (`r(7)`): refused, both registers as they were.
        r(10).write(Value::Obj(Rc::clone(&other)));
        assert_eq!(store_local_inline(hl, r(7), r(10)), None);
        assert!(matches!(&*r(10), Value::Obj(o) if Rc::ptr_eq(o, &other)));
        // Over a plain scalar: a move.
        assert_eq!(store_local_inline(hl, r(3), r(10)), Some(()));
        assert!(matches!(&*r(3), Value::Obj(o) if Rc::ptr_eq(o, &other)));
        assert_eq!(counts(&other), 3, "register 3, register 8 and `other`");

        // `SomeObj` unpacks to an `Obj` with one more reference; a plain scalar field is a copy.
        r(11).write(Value::SomeObj(Rc::clone(&node)));
        assert_eq!(unpack_value(hl, r(11), 0, r(12)), Some(()));
        assert!(matches!(&*r(12), Value::Obj(o) if Rc::ptr_eq(o, &node)));
        assert_eq!(counts(&node), 4);
        assert_eq!(
            unpack_value(hl, r(12), 1, r(13)),
            Some(()),
            "field 1 of an object"
        );
        assert!(matches!(&*r(13), Value::Int(2)));
        assert_eq!(unpack_value(hl, r(11), 0, r(12)), None, "over a value");

        // Let everything go: the registers by the helper's way, the objects as a release does.
        if let Value::Obj(o) = &*r(7) {
            bury(o);
        }
        for i in 0..14 {
            drop(r(i).replace(Value::Unit));
        }
        assert_eq!(counts(&node), 1);
        assert_eq!(counts(&other), 1);
        bury(&node);
        bury(&other);
    }
}

/// A list is read and written by offset, inline: a scalar read in range, an index out of range or
/// negative, an element of another kind (or a lent `()`), a push into spare room, a full list, a
/// list that is borrowed, iterated, held by a place or frozen. The Rust side keeps using the list
/// between the inline accesses (its own `&mut [Value]` over the same buffer).
pub fn lists_are_read_and_written_by_offset(regs: *mut Value) {
    let hl = &Hl::get();
    let mut items = Vec::with_capacity(6);
    items.extend([Value::Int(10), Value::Int(11), Value::Int(12)]);
    let list = ListObj::new(items);
    // SAFETY: as above.
    unsafe {
        let r = |i: usize| regs.add(i);
        r(0).write(Value::List(Rc::clone(&list)));
        assert_eq!(list_len(hl, r(0)), Some(3));
        assert_eq!(list_get(hl, r(0), 1, Kind::Int), Some(11));
        assert_eq!(list_get(hl, r(0), 3, Kind::Int), None, "past the end");
        assert_eq!(list_get(hl, r(0), -1, Kind::Int), None, "negative");
        assert_eq!(list_get(hl, r(0), 0, Kind::Float), None, "not a float");
        // A write, seen by the Rust side, which then writes in place itself and is seen again.
        assert_eq!(list_set(hl, r(0), 1, Kind::Int, 99), Some(()));
        assert!(matches!(list.get(1), Ok(Value::Int(99))));
        drop(list.write_back(2, Value::Int(77)).unwrap());
        assert_eq!(list_get(hl, r(0), 2, Kind::Int), Some(77));
        assert_eq!(
            list_set(hl, r(0), 3, Kind::Int, 1),
            None,
            "set past the end"
        );
        assert_eq!(list_set(hl, r(0), -1, Kind::Int, 1), None);
        // A push into the spare room: the buffer stays where it is.
        let (before, _) = list.buffer();
        for i in 0..3 {
            assert_eq!(list_push(hl, r(0), Kind::Int, 100 + i), Some(()));
        }
        assert_eq!(list.buffer(), (before, 6), "no growth, the same buffer");
        assert_eq!(
            list_push(hl, r(0), Kind::Int, 1),
            None,
            "full: the helper grows it"
        );
        assert_eq!(list.len(), 6);
        assert!(matches!(list.get(5), Ok(Value::Int(102))));
        assert_eq!(list_len(hl, r(0)), Some(6));
        // After the Rust side grows it, there is room again and the buffer is the new one.
        assert!(list.push(Value::Int(1000)).is_ok());
        assert_eq!(list_push(hl, r(0), Kind::Int, 7), Some(()));
        assert_eq!(list_get(hl, r(0), 7, Kind::Int), Some(7));
        assert_eq!(list_get(hl, r(0), 6, Kind::Int), Some(1000));
        // Other kinds, with the tags they have.
        assert_eq!(list_push(hl, r(0), Kind::Bool, 1), Some(()));
        assert_eq!(list_get(hl, r(0), 8, Kind::Bool), Some(1));
        assert_eq!(list_get(hl, r(0), 8, Kind::Int), None);
        assert_eq!(
            list_push(hl, r(0), Kind::Float, 2.5f64.to_bits() as i64),
            Some(())
        );
        assert!(matches!(list.get(9), Ok(Value::Float(f)) if f == 2.5));

        // Guards: iterated, a place, frozen: no write (a read goes on).
        let iter = list.iter_hold();
        assert_eq!(list_push(hl, r(0), Kind::Int, 1), None);
        assert_eq!(list_set(hl, r(0), 0, Kind::Int, 1), None);
        assert_eq!(list_get(hl, r(0), 0, Kind::Int), Some(10));
        drop(iter);
        let place = list.place_hold(&Rc::from("xs"));
        assert_eq!(list_set(hl, r(0), 0, Kind::Int, 1), None);
        drop(place);
        assert_eq!(list_set(hl, r(0), 0, Kind::Int, 1), Some(()));
        // Borrowed by a reader: a read goes on, a write does not.
        list.with(|_| {
            assert_eq!(list_get(hl, r(0), 0, Kind::Int), Some(1));
            assert_eq!(list_push(hl, r(0), Kind::Int, 1), None);
            assert_eq!(list_set(hl, r(0), 0, Kind::Int, 5), None);
        });
        // A lent element is `()`: not an int, not a plain scalar a write may take over.
        let lent = list.lend_at(4).unwrap();
        assert_eq!(list_get(hl, r(0), 4, Kind::Int), None);
        list.unlend_at(4, lent).unwrap();
        assert_eq!(list_get(hl, r(0), 4, Kind::Int), Some(101));
        // A boxed element is never written over inline (it would leak), nor read as a scalar.
        let strs = ListObj::new(vec![Value::str("a"), Value::Int(1)]);
        r(1).write(Value::List(Rc::clone(&strs)));
        assert_eq!(list_get(hl, r(1), 0, Kind::Int), None);
        assert_eq!(list_set(hl, r(1), 0, Kind::Int, 1), None);
        assert_eq!(list_set(hl, r(1), 1, Kind::Int, 2), Some(()));
        // A value moves in over a plain scalar, and a boxed element is copied out with a count.
        r(2).write(Value::str("moved"));
        assert_eq!(list_set_value(hl, r(1), 1, r(2)), Some(()));
        assert!(matches!(&*r(2), Value::Unit));
        assert!(matches!(strs.get(1), Ok(Value::Str(s)) if &*s == "moved"));
        // `Str` is not counted inline, so a copy of it is the helper's.
        assert_eq!(list_get_value(hl, r(1), 1, r(3)), None);
        let objs = ListObj::new(vec![Value::Obj(obj(vec![Value::Int(1)])), Value::Int(4)]);
        r(4).write(Value::List(Rc::clone(&objs)));
        let node = match objs.get(0) {
            Ok(Value::Obj(o)) => o,
            _ => unreachable!(),
        };
        assert_eq!(counts(&node), 2);
        assert_eq!(list_get_value(hl, r(4), 0, r(5)), Some(()));
        assert_eq!(counts(&node), 3);
        assert_eq!(list_get_value(hl, r(4), 1, r(6)), Some(()));
        assert!(matches!(&*r(6), Value::Int(4)));
        assert_eq!(
            list_set_value(hl, r(4), 0, r(6)),
            None,
            "over an object: the helper releases"
        );
        // Frozen: reads only.
        list.freeze();
        assert_eq!(list_push(hl, r(0), Kind::Int, 1), None);
        assert_eq!(list_set(hl, r(0), 0, Kind::Int, 1), None);
        assert_eq!(list_get(hl, r(0), 0, Kind::Int), Some(1));
        assert_eq!(list_len(hl, r(0)), Some(10));

        for i in 0..7 {
            drop(r(i).replace(Value::Unit));
        }
        drop(objs);
        assert_eq!(counts(&node), 1);
        bury(&node);
    }
}
