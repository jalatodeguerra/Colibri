//! The fields of a class object: inline for a small number of them, in one block for more.
//!
//! This is owned storage with a layout that is a contract (see `value::layout`), not a small
//! vector: an object of at most [`INLINE`] fields keeps them in the object itself, one after the
//! other from [`Store`]'s start; an object of more has a pointer there to a block of exactly its
//! number of fields (the global allocator's, `len * size_of::<Value>()` bytes, never grown). Which
//! of the two it is, is a function of the length alone (`len <= INLINE`), so there is no tag to
//! read and none to get wrong.
//!
//! [`ObjFields`] is the owned value of that storage (what a class object is made from, and what
//! `ClassObj::take_fields` gives back when it dies), and [`Store`] is the part that the object
//! embeds next to its own length.
//!
//! ## The inline cut-off
//! [`INLINE`] is 2. Of the classes in this repository's tests, 273 have one field (the engine's own
//! handles have one `int`), 71 have two, 12 have three and 2 have four, and the benchmarks'
//! `Node` has two: two covers 96% of them, and each extra inline field is 24 bytes in every object,
//! used or not. The cut-off is the same as the small vector it replaces had, so no object got
//! larger.

use std::mem::{ManuallyDrop, MaybeUninit};

use crate::value::Value;

/// How many fields an object keeps inline.
pub const INLINE: usize = 2;

/// The storage of an object's fields: `INLINE` inline values or a pointer to a block. Which
/// member is live is decided by the length (kept next to it): at most `INLINE` is inline.
#[repr(C)]
pub union Store {
    inline: ManuallyDrop<[MaybeUninit<Value>; INLINE]>,
    heap: *mut Value,
}

impl Store {
    pub(crate) const EMPTY: Store = Store {
        heap: std::ptr::null_mut(),
    };

    /// A store of one field.
    #[inline(always)]
    pub(crate) fn of_one(a: Value) -> Store {
        let mut out = Store::EMPTY;
        // SAFETY: slot 0 of the inline member, which is `INLINE >= 1` slots of `Value`'s size and
        // alignment inside `out`; the slot is uninitialised, so the write drops nothing.
        unsafe { std::ptr::addr_of_mut!(out.inline).cast::<Value>().write(a) };
        out
    }

    /// A store of two fields (`INLINE` is 2).
    #[inline(always)]
    pub(crate) fn of_two(a: Value, b: Value) -> Store {
        const _: () = assert!(INLINE == 2);
        let mut out = Store::EMPTY;
        // SAFETY: slots 0 and 1 of the inline member (`INLINE` is 2, asserted above), which are
        // uninitialised, so the writes drop nothing.
        unsafe {
            let inline = std::ptr::addr_of_mut!(out.inline).cast::<Value>();
            inline.write(a);
            inline.add(1).write(b);
        }
        out
    }

    /// The first field, for a store of `len` fields.
    ///
    /// # Safety
    /// `this` must point to a `Store` that holds `len` fields (so that the member `len` selects is
    /// the live one), for as long as the pointer is used.
    #[inline(always)]
    pub(crate) unsafe fn base(this: *mut Store, len: usize) -> *mut Value {
        // SAFETY: the caller's; `addr_of_mut!` takes the address of the member without making a
        // reference to the union.
        unsafe {
            if len <= INLINE {
                std::ptr::addr_of_mut!((*this).inline).cast::<Value>()
            } else {
                (*this).heap
            }
        }
    }

    /// Drops the first `len` fields in place, in order, and frees the block if there is one.
    ///
    /// # Safety
    /// `this` holds exactly `len` initialised fields and nothing reads them afterwards.
    pub(crate) unsafe fn destroy(this: *mut Store, len: usize) {
        // SAFETY: the caller's.
        unsafe {
            let base = Self::base(this, len);
            // The block is freed even if a field's drop panics.
            let _free = FreeBlock {
                ptr: base,
                len,
                inline: len <= INLINE,
            };
            let fields = std::ptr::slice_from_raw_parts_mut(base, len);
            // Plain scalars own nothing: when that is all there is (a dead object whose containers
            // were moved out, most of them), there is no drop to run, call by call.
            if !(*fields).iter().all(Value::is_plain) {
                std::ptr::drop_in_place(fields);
            }
        }
    }
}

/// Frees a block of fields (not the fields) on drop.
struct FreeBlock {
    ptr: *mut Value,
    len: usize,
    inline: bool,
}

impl Drop for FreeBlock {
    fn drop(&mut self) {
        if !self.inline {
            // SAFETY: a store of more than `INLINE` fields has a block from `Box::<[Value]>::into_raw`
            // of exactly `len` values (`ObjFields::from_vec`, the only maker of one), which has the
            // layout of a `[MaybeUninit<Value>]` of `len`; as `MaybeUninit` its contents are not
            // dropped again (the caller has dropped or moved them).
            drop(unsafe {
                Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                    self.ptr.cast::<MaybeUninit<Value>>(),
                    self.len,
                ))
            });
        }
    }
}

/// The fields of one object, owned: at most `INLINE` of them inline, more in a block of their
/// exact number.
pub struct ObjFields {
    len: u32,
    store: Store,
}

impl ObjFields {
    #[inline]
    pub const fn new() -> ObjFields {
        ObjFields {
            len: 0,
            store: Store::EMPTY,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len as usize
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The first field, for reading only (the pointer is derived from a shared reference).
    #[inline]
    fn base(&self) -> *const Value {
        // SAFETY: `self.store` holds `self.len` fields; nothing is written through the result.
        unsafe { Store::base(std::ptr::addr_of!(self.store).cast_mut(), self.len()) }
    }

    /// The first field, for moving out of or writing to.
    #[inline]
    fn base_mut(&mut self) -> *mut Value {
        let len = self.len();
        // SAFETY: `self.store` holds `self.len` fields.
        unsafe { Store::base(&raw mut self.store, len) }
    }

    /// `len` fields, field `i` being `f(i)`, called in order.
    #[inline]
    pub fn from_fn(len: usize, mut f: impl FnMut(usize) -> Value) -> ObjFields {
        const _: () = assert!(INLINE == 2);
        match len {
            0 => ObjFields::new(),
            1 => ObjFields::one(f(0)),
            2 => {
                let a = f(0);
                // A panic in `f` drops `a` here, like any value that is live in a frame.
                let b = f(1);
                ObjFields::two(a, b)
            }
            _ => {
                // One block of exactly `len`, which `Vec` makes without a copy when it is full.
                let mut items = Vec::with_capacity(len);
                for i in 0..len {
                    items.push(f(i));
                }
                ObjFields::from_vec(items)
            }
        }
    }

    /// A single field.
    #[inline]
    pub fn one(a: Value) -> ObjFields {
        ObjFields {
            len: 1,
            store: Store::of_one(a),
        }
    }

    /// Two fields.
    #[inline]
    pub fn two(a: Value, b: Value) -> ObjFields {
        ObjFields {
            len: 2,
            store: Store::of_two(a, b),
        }
    }

    /// `n` copies of `v`.
    pub fn from_elem(v: Value, n: usize) -> ObjFields {
        let out = ObjFields::from_fn(n, |_| v.clone());
        drop(v);
        out
    }

    /// The fields of `items`, in a block of their number if there are more than `INLINE`.
    pub fn from_vec(items: Vec<Value>) -> ObjFields {
        let len = items.len();
        assert!(u32::try_from(len).is_ok(), "an object with {len} fields");
        if len <= INLINE {
            let mut items = ManuallyDrop::new(items);
            let mut out = ObjFields::new();
            // SAFETY: `len <= INLINE` slots written from the vector's `len` initialised values,
            // which then belong to the new store (the vector's length is set to 0 and it is
            // dropped, freeing its block only).
            unsafe {
                std::ptr::copy_nonoverlapping(
                    items.as_ptr(),
                    Store::base(&mut out.store, INLINE),
                    len,
                );
                items.set_len(0);
                out.len = len as u32;
                ManuallyDrop::drop(&mut items);
            }
            out
        } else {
            // Gives back any spare capacity: the block is exactly the number of fields.
            let block: Box<[Value]> = items.into_boxed_slice();
            let ptr = Box::into_raw(block).cast::<Value>();
            ObjFields {
                len: len as u32,
                store: Store { heap: ptr },
            }
        }
    }

    /// The fields as a vector (a block is reused as it is).
    pub fn into_vec(self) -> Vec<Value> {
        let mut me = ManuallyDrop::new(self);
        let len = me.len();
        let base = me.base_mut();
        if len <= INLINE {
            let mut out = Vec::with_capacity(len);
            // SAFETY: `len` initialised fields, moved; `me` is never dropped.
            unsafe {
                std::ptr::copy_nonoverlapping(base, out.as_mut_ptr(), len);
                out.set_len(len);
            }
            out
        } else {
            me.len = 0;
            // SAFETY: the block is `len` initialised values allocated as a boxed slice of them,
            // which is what a `Vec` of capacity `len` is.
            unsafe { Vec::from_raw_parts(base, len, len) }
        }
    }

    /// Splits into the length and the store, which the caller then owns.
    #[inline]
    pub(crate) fn into_raw(self) -> (u32, Store) {
        let me = ManuallyDrop::new(self);
        // SAFETY: moves the store out of a value that is never dropped.
        (me.len, unsafe { std::ptr::read(&raw const me.store) })
    }

    /// The inverse of [`ObjFields::into_raw`].
    ///
    /// # Safety
    /// `store` holds exactly `len` initialised fields that the result may own.
    #[inline]
    pub(crate) unsafe fn from_raw(len: u32, store: Store) -> ObjFields {
        ObjFields { len, store }
    }
}

impl Default for ObjFields {
    fn default() -> Self {
        ObjFields::new()
    }
}

impl Drop for ObjFields {
    fn drop(&mut self) {
        // SAFETY: `store` holds `len` initialised fields, and `self` is dying.
        unsafe { Store::destroy(&mut self.store, self.len()) };
    }
}

impl std::ops::Deref for ObjFields {
    type Target = [Value];

    #[inline]
    fn deref(&self) -> &[Value] {
        // SAFETY: `len` initialised fields at `base`, for as long as `self` is borrowed.
        unsafe { std::slice::from_raw_parts(self.base(), self.len()) }
    }
}

impl std::ops::DerefMut for ObjFields {
    #[inline]
    fn deref_mut(&mut self) -> &mut [Value] {
        // SAFETY: as in `deref`, and `&mut self` is the only way to them.
        unsafe { std::slice::from_raw_parts_mut(self.base_mut(), self.len()) }
    }
}

impl std::fmt::Debug for ObjFields {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl From<Vec<Value>> for ObjFields {
    #[inline]
    fn from(items: Vec<Value>) -> ObjFields {
        ObjFields::from_vec(items)
    }
}

impl<const N: usize> From<[Value; N]> for ObjFields {
    #[inline]
    fn from(items: [Value; N]) -> ObjFields {
        let mut items = items.into_iter();
        ObjFields::from_fn(N, |_| items.next().expect("N values"))
    }
}

/// The fields of a dead object, one by one.
pub struct IntoIter {
    fields: ManuallyDrop<ObjFields>,
    next: usize,
}

impl Iterator for IntoIter {
    type Item = Value;

    #[inline]
    fn next(&mut self) -> Option<Value> {
        if self.next >= self.fields.len() {
            return None;
        }
        // SAFETY: field `next` is initialised and is moved out exactly once (`next` moves on).
        let v = unsafe { self.fields.base_mut().add(self.next).read() };
        self.next += 1;
        Some(v)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.fields.len() - self.next;
        (n, Some(n))
    }
}

impl ExactSizeIterator for IntoIter {}

impl Drop for IntoIter {
    fn drop(&mut self) {
        let len = self.fields.len();
        let base = self.fields.base_mut();
        // SAFETY: the fields from `next` on are initialised and still ours; the block (if any) is
        // freed, and `fields` is never dropped.
        unsafe {
            let _free = FreeBlock {
                ptr: base,
                len,
                inline: len <= INLINE,
            };
            std::ptr::drop_in_place(std::ptr::slice_from_raw_parts_mut(
                base.add(self.next),
                len - self.next,
            ));
        }
    }
}

impl IntoIterator for ObjFields {
    type Item = Value;
    type IntoIter = IntoIter;

    #[inline]
    fn into_iter(self) -> IntoIter {
        IntoIter {
            fields: ManuallyDrop::new(self),
            next: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    fn text(s: &str) -> (Rc<str>, Value) {
        let rc: Rc<str> = Rc::from(s);
        (Rc::clone(&rc), Value::Str(rc))
    }

    /// Every way of making fields, around the cut-off (`INLINE` and `INLINE + 1`): the values are
    /// in order, the number is right, and each holds its references exactly once.
    #[test]
    fn fields_of_every_arity_keep_their_order_and_their_references() {
        for n in 0..=INLINE + 3 {
            let marks: Vec<_> = (0..n).map(|i| text(&format!("f{i}"))).collect();
            let values = || marks.iter().map(|(_, v)| v.clone()).collect::<Vec<_>>();
            let built = [
                ObjFields::from_vec(values()),
                ObjFields::from_fn(n, |i| marks[i].1.clone()),
                ObjFields::from(values()),
            ];
            for fields in &built {
                assert_eq!(fields.len(), n);
                for (i, v) in fields.iter().enumerate() {
                    assert_eq!(*v, marks[i].1, "arity {n}, field {i}");
                }
            }
            // The originals, and one in each of the three.
            assert!(
                marks
                    .iter()
                    .all(|(rc, _)| Rc::strong_count(rc) == 1 + 1 + 3)
            );
            drop(built);
            assert!(marks.iter().all(|(rc, _)| Rc::strong_count(rc) == 2));
        }
    }

    /// Fields up to `INLINE` are in the object, one more is in a block: the pointer is not inside
    /// the value for 3 fields and is for 2.
    #[test]
    fn the_cut_off_is_between_inline_and_a_block() {
        let in_value = |f: &ObjFields| {
            let start = std::ptr::from_ref(f) as usize;
            let at = f.as_ptr() as usize;
            at >= start && at < start + std::mem::size_of::<ObjFields>()
        };
        let ints = |n: usize| ObjFields::from_fn(n, |i| Value::Int(i as i64));
        assert!(in_value(&ints(0)));
        assert!(in_value(&ints(1)));
        assert!(in_value(&ints(INLINE)));
        assert!(!in_value(&ints(INLINE + 1)));
        assert!(!in_value(&ObjFields::from_vec(vec![
            Value::Unit;
            INLINE + 1
        ])));
        assert!(in_value(&ObjFields::from_vec(vec![Value::Unit; INLINE])));
    }

    /// A vector with room to spare becomes a block of exactly its length (nothing is kept), and
    /// a block turns back into a vector of the same capacity.
    #[test]
    fn a_block_is_exactly_as_long_as_its_fields() {
        let mut v = Vec::with_capacity(40);
        v.extend((0..INLINE as i64 + 2).map(Value::Int));
        let fields = ObjFields::from_vec(v);
        let back = fields.into_vec();
        assert_eq!(back.len(), INLINE + 2);
        assert_eq!(back.capacity(), INLINE + 2);
        let small = ObjFields::from_vec(vec![Value::Int(1)]).into_vec();
        assert_eq!(small, vec![Value::Int(1)]);
    }

    /// Fields go out in index order, whole or half used, and what was not taken is dropped
    /// (once) with the iterator.
    #[test]
    fn into_iter_yields_in_order_and_drops_the_rest() {
        for n in 0..=INLINE + 2 {
            let marks: Vec<_> = (0..n).map(|i| text(&format!("g{i}"))).collect();
            let fields = ObjFields::from_fn(n, |i| marks[i].1.clone());
            let all: Vec<Value> = fields.into_iter().collect();
            assert_eq!(all.len(), n);
            for (i, v) in all.iter().enumerate() {
                assert_eq!(*v, marks[i].1);
            }
            drop(all);
            assert!(marks.iter().all(|(rc, _)| Rc::strong_count(rc) == 2));
            // Take one, drop the iterator: the others are released.
            let fields = ObjFields::from_fn(n, |i| marks[i].1.clone());
            let mut it = fields.into_iter();
            assert_eq!(it.len(), n);
            let first = it.next();
            drop(it);
            assert_eq!(first.is_some(), n > 0);
            drop(first);
            assert!(marks.iter().all(|(rc, _)| Rc::strong_count(rc) == 2), "{n}");
        }
    }

    #[test]
    fn from_elem_makes_that_many_references() {
        let (rc, v) = text("e");
        let fields = ObjFields::from_elem(v, INLINE + 1);
        assert_eq!(fields.len(), INLINE + 1);
        assert_eq!(Rc::strong_count(&rc), INLINE + 2);
        drop(fields);
        assert_eq!(Rc::strong_count(&rc), 1);
        let none = ObjFields::from_elem(text("z").1, 0);
        assert!(none.is_empty());
    }

    /// A construction that panics half way drops what was made (and frees what it allocated),
    /// whichever side of the cut-off it is on.
    #[test]
    fn a_panic_while_making_fields_drops_the_made_ones() {
        for n in [INLINE, INLINE + 2] {
            let (rc, v) = text("p");
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                ObjFields::from_fn(n, |i| {
                    assert!(i + 1 < n, "the last one fails");
                    v.clone()
                })
            }));
            assert!(r.is_err());
            drop(v);
            assert_eq!(Rc::strong_count(&rc), 1, "{n} fields");
        }
    }
}
