//! The owned storage of a list: `{borrow, len, cap, ptr}` in a fixed layout (`repr(C)`), in place
//! of a `RefCell<Vec<Value>>`.
//!
//! The layout is part of the contract that the native tier reads by offset (see
//! `value::layout`): the offsets of the four words are [`BORROW`], [`LEN`], [`CAP`] and [`PTR`], a
//! body is [`SIZE`] bytes, and `ptr` is the start of a heap block of `cap` values, of which the
//! first `len` are initialised (`ptr` is dangling, aligned and never read or freed while `cap` is
//! 0). The block is the global allocator's, of `cap * size_of::<Value>()` bytes, exactly as a
//! `Vec<Value>` owns it; every operation that changes the length or the capacity runs *the
//! `Vec`'s own code* on the same three words (`Vec::from_raw_parts`, the operation, and the three
//! words written back), so the growth policy and the sizes the memory account sees are `Vec`'s,
//! whatever the std version.
//!
//! `borrow` is the `RefCell` protocol: 0 free, `n > 0` that many shared borrows, `-1` a writer, and
//! the same panics for a conflict. Every borrow here is short: no operation of this module runs
//! Colibri code or calls back into the engine, except the closures of [`ListBody::with`] and
//! [`ListBody::update`], which must not (their borrow is the one that catches a closure that
//! does).
//!
//! The leaf reads (`len`, `read`) only check that no writer is active, without counting
//! themselves: what they hand to their closure cannot be reached again from it, since the
//! closures given to them are the callers' own, in this crate, and run no code but a clone.
//!
//! # What the safe signatures rely on
//! [`ListBody::read`], [`ListBody::write`] and [`ListBody::forget_if`] do not take a hold in a
//! release build (a hold costs two writes of the flag on the path of every element access), so a
//! closure that reached back into the same body (a `push`, a second `write`) would overlap the
//! slice it was given. They are `unsafe fn`, with the convention as their `# Safety` section, and
//! every caller (all in `heap::ListObj`) says why its closure cannot reach a list: an index, a
//! clone, a `mem::replace`, `reverse`. A new caller must keep that: a closure that may do more
//! goes to [`ListBody::with`] or [`ListBody::update`], whose hold turns the overlap into the
//! `RefCell` panic. `lend`, `unlend`, `take` and `replace` run no closure of the caller's.
//!
//! A debug build checks the convention: there `read` and `forget_if`'s predicate run under a
//! shared borrow and `write` under the writer hold, exactly as `with` and `update` do, so a
//! closure that reaches back into the body panics in the tests and under Miri instead of
//! overlapping the slice (`tests::a_debug_build_holds_the_body_for_read_and_write`). A release
//! build only checks the flag.

use std::cell::Cell;
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
#[cfg(target_pointer_width = "64")]
use std::mem::{offset_of, size_of};

use crate::value::Value;

/// The storage of a list.
#[repr(C)]
pub struct ListBody {
    borrow: Cell<isize>,
    len: Cell<usize>,
    cap: Cell<usize>,
    ptr: Cell<*mut Value>,
    /// The body owns its values (drop check).
    _own: PhantomData<Value>,
}

/// Offset of the borrow flag in the body.
#[cfg(target_pointer_width = "64")]
pub const BORROW: usize = offset_of!(ListBody, borrow);
/// Offset of the length (a `usize`, in values).
#[cfg(target_pointer_width = "64")]
pub const LEN: usize = offset_of!(ListBody, len);
/// Offset of the capacity (a `usize`, in values).
#[cfg(target_pointer_width = "64")]
pub const CAP: usize = offset_of!(ListBody, cap);
/// Offset of the pointer to the first value.
#[cfg(target_pointer_width = "64")]
pub const PTR: usize = offset_of!(ListBody, ptr);
/// Size of a body.
#[cfg(target_pointer_width = "64")]
pub const SIZE: usize = size_of::<ListBody>();

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(BORROW == 0 && LEN == 8 && CAP == 16 && PTR == 24 && SIZE == 32);
    assert!(size_of::<Value>() == 24);
};

#[cold]
#[inline(never)]
fn already_mutably_borrowed() -> ! {
    panic!("RefCell already mutably borrowed")
}

#[cold]
#[inline(never)]
fn already_borrowed() -> ! {
    panic!("RefCell already borrowed")
}

/// A hold on the body (a shared borrow, or the writer) that gives it back on every exit.
struct Hold<'a> {
    body: &'a ListBody,
    /// What to add to `borrow` to release: -1 for a shared borrow, +1 for the writer.
    release: isize,
}

impl Drop for Hold<'_> {
    #[inline]
    fn drop(&mut self) {
        self.body.borrow.set(self.body.borrow.get() + self.release);
    }
}

/// The body's block as a `Vec` while an operation of the `Vec` runs; the three words are written
/// back when it ends, panic or not. The writer hold is on for the whole time.
struct Lent<'a> {
    body: &'a ListBody,
    vec: ManuallyDrop<Vec<Value>>,
}

impl Drop for Lent<'_> {
    #[inline]
    fn drop(&mut self) {
        let b = self.body;
        b.ptr.set(self.vec.as_mut_ptr());
        b.len.set(self.vec.len());
        b.cap.set(self.vec.capacity());
        b.borrow.set(0);
    }
}

impl ListBody {
    /// A body that owns the block of `items`.
    #[inline]
    pub fn new(items: Vec<Value>) -> ListBody {
        let mut items = ManuallyDrop::new(items);
        ListBody {
            borrow: Cell::new(0),
            len: Cell::new(items.len()),
            cap: Cell::new(items.capacity()),
            ptr: Cell::new(items.as_mut_ptr()),
            _own: PhantomData,
        }
    }

    /// The pointer and the length, for a caller that knows what keeps them true.
    #[inline]
    pub fn raw(&self) -> (*mut Value, usize) {
        (self.ptr.get(), self.len.get())
    }

    #[inline]
    fn check_readable(&self) {
        if self.borrow.get() < 0 {
            already_mutably_borrowed();
        }
    }

    #[inline]
    fn check_writable(&self) {
        if self.borrow.get() != 0 {
            self.conflict();
        }
    }

    /// A writer found the body borrowed.
    #[cold]
    #[inline(never)]
    fn conflict(&self) -> ! {
        if self.borrow.get() < 0 {
            already_mutably_borrowed()
        } else {
            already_borrowed()
        }
    }

    /// The capacity, for the tests that compare it with a `Vec`'s.
    #[cfg(test)]
    pub(crate) fn cap_for_test(&self) -> usize {
        self.cap.get()
    }

    /// Whether a reader or a writer is active on the body.
    #[inline]
    pub fn is_borrowed(&self) -> bool {
        self.borrow.get() != 0
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.check_readable();
        self.len.get()
    }

    /// Reads the elements for a closure that runs no code (a clone, an index). A debug build
    /// holds a shared borrow meanwhile, as [`ListBody::with`] does (see the module docs).
    ///
    /// # Safety
    /// `f` must not change this body, directly or through anything it calls: no `push`,
    /// `write`, `update`, `vec`, `lend`, `unlend`, `take`, `replace` or `forget_if` on it, and no
    /// code that can do so (Colibri code, a drop hook, a call into the engine). Reading it again
    /// (a nested `read`, `with` or `len`) is allowed: shared slices may overlap. The slice it is
    /// given is only valid while the body is not changed, and no hold stops a change (a debug
    /// build panics on one). A clone, an index or a `to_vec` of the elements is the intended
    /// use; a closure that may do more goes to [`ListBody::with`].
    #[inline]
    pub unsafe fn read<R>(&self, f: impl FnOnce(&[Value]) -> R) -> R {
        #[cfg(debug_assertions)]
        let _hold = self.read_hold();
        #[cfg(not(debug_assertions))]
        self.check_readable();
        // SAFETY: `ptr` is valid for `len` initialised values (the struct's invariant) and no
        // writer is active (checked); `f` cannot reach the list (the caller's contract; in a
        // debug build, one that does panics on the hold instead).
        f(unsafe { std::slice::from_raw_parts(self.ptr.get(), self.len.get()) })
    }

    /// Takes a shared borrow.
    #[inline]
    fn read_hold(&self) -> Hold<'_> {
        self.check_readable();
        self.borrow.set(self.borrow.get() + 1);
        Hold {
            body: self,
            release: -1,
        }
    }

    /// Runs `f` on the elements under a shared borrow, which a writer cannot overlap.
    pub fn with<R>(&self, f: impl FnOnce(&[Value]) -> R) -> R {
        let _hold = self.read_hold();
        // SAFETY: as in `read`; the shared borrow is held until `f` is done.
        f(unsafe { std::slice::from_raw_parts(self.ptr.get(), self.len.get()) })
    }

    /// Takes the writer hold.
    #[inline]
    fn write_hold(&self) -> Hold<'_> {
        self.check_writable();
        self.borrow.set(-1);
        Hold {
            body: self,
            release: 1,
        }
    }

    /// Runs `f` on the elements as a mutable slice, for a closure that runs no code at all (an
    /// index, a `mem::replace`, an assignment over a `()`): only the check that nothing else is
    /// borrowed, no hold, since nothing can come back to the list meanwhile (a debug build takes
    /// the writer hold all the same; see the module docs). A change of the length or of the
    /// buffer is not possible from a slice.
    ///
    /// # Safety
    /// `f` must not reach this body again, directly or through anything it calls (the list of
    /// [`ListBody::read`], and also a `read`, `with` or `len`, which would see the slice that `f`
    /// holds mutably), and must not run code that can. A closure that may do more goes to
    /// [`ListBody::update`], whose hold turns the overlap into a panic.
    #[inline(always)]
    pub unsafe fn write<R>(&self, f: impl FnOnce(&mut [Value]) -> R) -> R {
        #[cfg(debug_assertions)]
        let _hold = self.write_hold();
        #[cfg(not(debug_assertions))]
        self.check_writable();
        // SAFETY: `ptr` is valid for `len` initialised values; nothing is borrowed (checked) and
        // `f` cannot reach the list (the caller's contract), so no other slice over them exists
        // (in a debug build, a closure that does reach it panics on the hold instead).
        f(unsafe { std::slice::from_raw_parts_mut(self.ptr.get(), self.len.get()) })
    }

    /// Moves the element at `i` out and leaves `()` (`None` past the end). No code runs.
    #[inline(always)]
    pub fn lend(&self, i: usize) -> Option<Value> {
        self.check_writable();
        if i < self.len.get() {
            // SAFETY: `i < len`, an initialised element; nothing is borrowed (checked).
            Some(unsafe { std::mem::replace(&mut *self.ptr.get().add(i), Value::Unit) })
        } else {
            None
        }
    }

    /// Stores `v` in the slot `i`, which holds `()` (so nothing is dropped that matters), and
    /// gives it back when there is no such slot.
    #[inline(always)]
    pub fn unlend(&self, i: usize, v: Value) -> Result<(), Value> {
        self.check_writable();
        if i < self.len.get() {
            // SAFETY: as in `lend`.
            let slot = unsafe { &mut *self.ptr.get().add(i) };
            debug_assert!(matches!(slot, Value::Unit), "a slot that was not lent");
            *slot = v;
            Ok(())
        } else {
            Err(v)
        }
    }

    /// `Vec::push`: the element goes to the free slot of the block when there is one, and
    /// otherwise the `Vec`'s own `push` grows the block, so the growth is exactly its.
    #[inline(always)]
    pub fn push(&self, v: Value) {
        self.check_writable();
        let len = self.len.get();
        if len < self.cap.get() {
            // SAFETY: `len < cap`: the slot is inside the block and uninitialised, so the write
            // drops nothing; the length counts it once it is written.
            unsafe { self.ptr.get().add(len).write(v) };
            self.len.set(len + 1);
        } else {
            self.push_grow(v);
        }
    }

    #[cold]
    #[inline(never)]
    fn push_grow(&self, v: Value) {
        self.vec(|items| items.push(v));
    }

    /// Runs `f` on the block as a `Vec`: its `push`, `insert`, `extend` and the rest are the
    /// ones that decide the growth. The block, the length and the capacity are the body's again
    /// when `f` returns or unwinds.
    #[inline]
    pub fn vec<R>(&self, f: impl FnOnce(&mut Vec<Value>) -> R) -> R {
        self.check_writable();
        self.borrow.set(-1);
        // SAFETY: the invariant of the body is that `(ptr, len, cap)` describe a block the
        // global allocator gave out for `cap` values with `len` of them initialised (or, for a
        // `cap` of 0, a dangling aligned pointer): exactly what `Vec::from_raw_parts` takes.
        // Ownership of the block goes to the `Vec`, and `Lent` hands it back with whatever the
        // operation made of it. No other access exists meanwhile (the writer hold).
        let vec = unsafe { Vec::from_raw_parts(self.ptr.get(), self.len.get(), self.cap.get()) };
        let mut lent = Lent {
            body: self,
            vec: ManuallyDrop::new(vec),
        };
        f(&mut lent.vec)
    }

    /// The writer hold for a closure that must not run code (it is the guard against one that
    /// does): `update`. The hold is taken before `f` looks at anything, the index included, as a
    /// `borrow_mut` was.
    pub fn update<R>(&self, f: impl FnOnce(&mut [Value]) -> R) -> R {
        let _hold = self.write_hold();
        // SAFETY: as in `write`.
        f(unsafe { std::slice::from_raw_parts_mut(self.ptr.get(), self.len.get()) })
    }

    /// Takes the block out as a `Vec` (keeping its capacity), leaving the body empty.
    #[inline]
    pub fn take(&self) -> Vec<Value> {
        self.replace(Vec::new())
    }

    /// Puts the block of `items` in place of the body's and returns the old one as a `Vec`.
    #[inline]
    pub fn replace(&self, items: Vec<Value>) -> Vec<Value> {
        self.check_writable();
        let mut items = ManuallyDrop::new(items);
        // SAFETY: as in `vec`; the old block is handed over and the three words are replaced
        // right away, so the block has one owner at every moment.
        let old = unsafe { Vec::from_raw_parts(self.ptr.get(), self.len.get(), self.cap.get()) };
        self.ptr.set(items.as_mut_ptr());
        self.len.set(items.len());
        self.cap.set(items.capacity());
        old
    }

    /// For a list that is being freed: when every element is plain (`all_plain`), forgets them all
    /// at once (the length becomes 0, the block stays) and says so; otherwise, or when the body is
    /// borrowed, leaves it alone.
    ///
    /// # Safety
    /// `all_plain` is a `read` closure: it must not change this body (see [`ListBody::read`]).
    /// (Not a condition of memory safety, but of the account: when it says `true` the elements
    /// are forgotten, not dropped, so each should be one with nothing to drop or release,
    /// `Value::is_plain`, or it leaks.)
    #[inline]
    pub unsafe fn forget_if(&self, all_plain: impl FnOnce(&[Value]) -> bool) -> bool {
        if self.borrow.get() != 0 {
            return false;
        }
        {
            #[cfg(debug_assertions)]
            let _hold = self.read_hold();
            // SAFETY: as in `read`: the body is not borrowed (checked above), and `all_plain`
            // cannot reach it (the caller's contract).
            let items = unsafe { std::slice::from_raw_parts(self.ptr.get(), self.len.get()) };
            if !all_plain(items) {
                return false;
            }
        }
        // The caller vouches that the elements have no destructor, so not dropping them leaks
        // nothing; with the length 0 nothing reads them again.
        self.len.set(0);
        true
    }
}

impl Drop for ListBody {
    fn drop(&mut self) {
        // SAFETY: as in `vec`; the body is dying, so the block goes to a `Vec` that drops the
        // elements in order and frees it.
        drop(unsafe { Vec::from_raw_parts(self.ptr.get(), self.len.get(), self.cap.get()) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::rc::Rc;

    fn texts(rc: &Rc<str>, n: usize) -> Vec<Value> {
        (0..n).map(|_| Value::Str(Rc::clone(rc))).collect()
    }

    /// An operation of the `Vec` that unwinds leaves the body as the `Vec` was when it did: a
    /// block that grew is the body's (not the freed old one, not leaked), the length counts what
    /// was pushed and not what was taken out, and the body is free again. (No operation of a list
    /// unwinds out of `vec` today; this is the guard that makes one safe.)
    #[test]
    fn an_operation_that_unwinds_writes_the_vec_back() {
        let held: Rc<str> = Rc::from("u");
        let body = ListBody::new(texts(&held, 4));
        assert_eq!(body.cap.get(), 4);
        let unwound = catch_unwind(AssertUnwindSafe(|| {
            body.vec(|items| {
                items.push(Value::Str(Rc::clone(&held)));
                panic!("after the growth")
            })
        }));
        assert!(unwound.is_err());
        let mut mirror = texts(&held, 4);
        mirror.push(Value::Unit);
        assert_eq!(body.borrow.get(), 0);
        assert_eq!((body.len(), body.cap.get()), (5, mirror.capacity()));
        assert_eq!(Rc::strong_count(&held), 1 + 4 + 5);
        drop(mirror);
        // Taken out, then an unwind: the element is the caller's, the length says so.
        let unwound = catch_unwind(AssertUnwindSafe(|| {
            body.vec(|items| {
                let last = items.pop();
                assert!(last.is_some());
                panic!("after the pop")
            })
        }));
        assert!(unwound.is_err());
        assert_eq!((body.borrow.get(), body.len()), (0, 4));
        assert_eq!(Rc::strong_count(&held), 1 + 4);
        body.push(Value::Str(Rc::clone(&held)));
        // SAFETY: the closure only looks at the elements.
        unsafe { body.read(|items| assert!(items.iter().all(|v| matches!(v, Value::Str(_))))) };
        drop(body);
        assert_eq!(Rc::strong_count(&held), 1);
    }

    /// The message of the panic of `f`, if it panics.
    #[cfg(debug_assertions)]
    fn panic_message(f: impl FnOnce()) -> Option<String> {
        let err = catch_unwind(AssertUnwindSafe(f)).err()?;
        err.downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| err.downcast_ref::<String>().cloned())
    }

    /// core-01 of the unsafe audit: in a debug build `read`, `write` and the predicate of
    /// `forget_if` hold the body, so a closure that breaks the convention of the module (it reaches
    /// the same body) panics with the `RefCell` message instead of making a second slice over the
    /// elements; the body is free again afterwards. (A release build takes no hold: there the
    /// closures below would be undefined behaviour, which is why this test is for debug builds.)
    #[cfg(debug_assertions)]
    #[test]
    fn a_debug_build_holds_the_body_for_read_and_write() {
        let mut items = Vec::with_capacity(8);
        items.extend([Value::Int(1), Value::Int(2)]);
        let body = ListBody::new(items);
        // SAFETY: each closure of the `unsafe` blocks of this test breaks the contract on
        // purpose, by reaching the body it was given the slice of. A debug build holds the body
        // for it, so the reach panics at its first check, before it touches the elements or
        // makes a second slice, and that panic is what is asserted.
        let msg = panic_message(|| unsafe { body.read(|_| body.push(Value::Int(3))) });
        assert_eq!(
            msg.as_deref(),
            Some("RefCell already borrowed"),
            "push in read"
        );
        // SAFETY: as above, a closure that breaks the contract on purpose and panics first.
        let msg = panic_message(|| unsafe {
            body.write(|_| {
                let _ = body.len();
            })
        });
        assert_eq!(
            msg.as_deref(),
            Some("RefCell already mutably borrowed"),
            "len in write"
        );
        // SAFETY: as above, a closure that breaks the contract on purpose and panics first.
        let msg = panic_message(|| unsafe { body.write(|_| drop(body.lend(0))) });
        assert_eq!(
            msg.as_deref(),
            Some("RefCell already mutably borrowed"),
            "lend in write"
        );
        // SAFETY: as above, a closure that breaks the contract on purpose and panics first.
        let msg = panic_message(|| unsafe {
            body.forget_if(|_| {
                body.push(Value::Int(3));
                true
            });
        });
        assert_eq!(
            msg.as_deref(),
            Some("RefCell already borrowed"),
            "push in forget_if"
        );
        // Nested reads are fine, and nothing is left held.
        // SAFETY: two shared reads of the same body only look at it.
        let both = unsafe { body.read(|a| body.read(|b| a.len() + b.len())) };
        assert_eq!(both, 4);
        assert_eq!(body.borrow.get(), 0);
        body.push(Value::Int(3));
        assert_eq!(body.len(), 3);
    }

    /// The same for a body that starts with no block (the dangling pointer of an empty `Vec`).
    #[test]
    fn an_empty_body_grows_and_unwinds_from_no_block() {
        let held: Rc<str> = Rc::from("e");
        let body = ListBody::new(Vec::new());
        assert_eq!((body.len(), body.cap.get()), (0, 0));
        // SAFETY: the closure only looks at the length.
        assert_eq!(unsafe { body.read(<[Value]>::len) }, 0);
        let unwound = catch_unwind(AssertUnwindSafe(|| {
            body.vec(|items| {
                items.extend(texts(&held, 3));
                panic!("after the first block")
            })
        }));
        assert!(unwound.is_err());
        assert_eq!((body.borrow.get(), body.len()), (0, 3));
        assert!(body.cap.get() >= 3);
        assert_eq!(body.take().len(), 3);
        assert_eq!((body.len(), body.cap.get()), (0, 0));
        drop(body);
        assert_eq!(Rc::strong_count(&held), 1);
    }
}
