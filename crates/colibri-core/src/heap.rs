//! The reference objects of the heap: lists, maps, sets and class objects, and the mutation
//! guard (ARCHITECTURE §3).
//!
//! This is the only module that touches a `RefCell` (maps and sets) or the borrow flags that stand in
//! for one on the owned storage of lists (`listbody`) and class objects. Every function here borrows, does its
//! work and releases the borrow before returning, and none of them evaluates Colibri code or
//! calls back into the engine, so a borrow can never be held across evaluation and a
//! borrow panic is impossible. Values that leave a collection (removed, replaced, cleared) are
//! handed back to the caller, which releases them after the borrow has ended, because a
//! release can run `Drop` hooks.
//!
//! Operations that change the structure of a collection check the *mutation guard* first
//! (DESIGN §6.3, §11.6): while a `for` loop iterates a collection, or a place into it is live
//! (a `mut self` call on an element, a `for mut` loop), a structural change is rejected with a
//! [`Violation`] and the arguments are returned to the caller untouched.

use std::cell::{Cell, RefCell, UnsafeCell};
use std::fmt;
use std::rc::Rc;

use colibri_check::types::TypeId;

use crate::listbody::ListBody;
use crate::objfields::{ObjFields, Store};
use crate::ordered::OrderedMap;
use crate::value::Value;

// ---- the guard ----

/// The top bit of `iterations`: the collection is frozen (see [`Guard::freeze`]).
const FROZEN: u32 = 1 << 31;

/// What a write to a frozen value panics with: the value is a `const` or came from a `Shared`
/// (DESIGN §14.1).
pub const FROZEN_MESSAGE: &str =
    "cannot modify a frozen value (it is a `const`, or it came from `Shared`)";

/// Freezes every list, map, set and class object that `v` reaches, once, and says how many
/// shared nodes it walked (each only once) (a `const`'s value:
/// nothing in it can change afterwards, through any name or any thread's copy). A closure's
/// captures are not followed: a list a `const` closure captures stays writable (the guide says so).
pub fn freeze_deep(v: &Value) -> usize {
    // A work list, not recursion: a constant can nest as deep as its initialiser built it.
    let mut seen = std::collections::HashSet::new();
    let mut todo = vec![v.clone()];
    let mut visited = 0usize;
    while let Some(v) = todo.pop() {
        // Structs, tuples, enums and interface values are shared by reference count too, and a
        // value built from itself twice per level (a shared DAG) must be walked once.
        let shared = match &v {
            Value::Struct(s) => Some(Rc::as_ptr(s) as *const () as usize),
            Value::Tuple(t) => Some(Rc::as_ptr(t) as *const () as usize),
            Value::Enum(e) => Some(Rc::as_ptr(e) as *const () as usize),
            Value::Dyn(d) => Some(Rc::as_ptr(d) as *const () as usize),
            _ => None,
        };
        if let Some(p) = shared {
            if !seen.insert(p) {
                continue;
            }
            visited += 1;
        }
        match &v {
            Value::List(l) => {
                if seen.insert(Rc::as_ptr(l) as usize) {
                    visited += 1;
                    l.freeze();
                    todo.extend(l.snapshot());
                }
            }
            Value::Map(m) => {
                if seen.insert(Rc::as_ptr(m) as usize) {
                    visited += 1;
                    m.freeze();
                    for (k, val) in m.snapshot() {
                        todo.push(k);
                        todo.push(val);
                    }
                }
            }
            Value::Set(s) => {
                if seen.insert(Rc::as_ptr(s) as usize) {
                    visited += 1;
                    s.freeze();
                    todo.extend(s.snapshot());
                }
            }
            Value::Obj(o) | Value::SomeObj(o) => {
                if seen.insert(Rc::as_ptr(o) as usize) {
                    visited += 1;
                    o.freeze();
                    todo.extend(o.snapshot());
                }
            }
            Value::Buf(b) => {
                if seen.insert(Rc::as_ptr(b) as usize) {
                    visited += 1;
                    b.freeze();
                }
            }
            Value::Struct(s) => todo.extend(s.fields.iter().cloned()),
            Value::Tuple(items) => todo.extend(items.iter().cloned()),
            Value::Enum(e) => todo.extend(e.payload.iter().cloned()),
            Value::Dyn(d) => todo.push(d.val.clone()),
            _ => {}
        }
        // A deep value dropped here would recurse through its own `Drop`; the work list holds
        // each node by reference count, and a node is only released when the list lets go.
    }
    visited
}

#[cfg(test)]
mod freeze_tests {
    use super::*;
    use crate::value::EnumVal;

    fn node(a: &Value, b: &Value) -> Value {
        Value::Enum(Rc::new(EnumVal {
            ty: TypeId(0),
            variant: 1,
            payload: [a.clone(), b.clone()].into_iter().collect(),
        }))
    }

    #[test]
    fn a_shared_dag_is_visited_once_per_node() {
        let mut t = Value::Int(0);
        for _ in 0..20 {
            t = node(&t, &t);
        }
        // 40 nodes: the leaf is not a shared object. Walked once per path this would be 2^40.
        assert_eq!(freeze_deep(&t), 20);
    }

    #[test]
    fn lists_and_what_they_hold_are_frozen_once() {
        let inner = Value::list(vec![Value::Int(1)]);
        let outer = Value::list(vec![inner.clone(), inner.clone()]);
        assert_eq!(freeze_deep(&outer), 2);
        let Value::List(l) = &inner else { panic!() };
        assert!(l.guard().check().is_err());
    }

    #[test]
    #[should_panic(expected = "too many concurrent iterations")]
    fn guard_token_iteration_cannot_overflow_into_frozen_bit() {
        let guard = Guard::new("list");
        guard.iterations.set(FROZEN - 1);
        let _token = GuardToken::new(&guard, Hold::Iteration, None);
    }

    #[test]
    fn frozen_guard_stays_frozen_after_iteration_token_drops() {
        let guard = Guard::new("list");
        guard.freeze();
        assert!(guard.is_frozen());
        {
            let _token = GuardToken::new(&guard, Hold::Iteration, None);
            assert!(guard.is_frozen());
        }
        assert!(guard.is_frozen());
        assert!(guard.check().is_err());
    }
}

/// Counts the live iterations and places of one collection.
///
/// A frozen collection (the copy a `Shared` hands out) holds its guard for ever: one iteration is
/// added that nothing releases, so `check` fails for every write through the one comparison it
/// always made, and only the failure path looks at the `FROZEN` bit that says why.
#[derive(Debug)]
#[repr(C)]
pub struct Guard {
    /// First, at offset 0, with `places` right after it: the layout contract reads both at once
    /// (`value::layout::GUARD_HELD`). Their sum of bits is zero exactly when [`Guard::check`] passes.
    iterations: Cell<u32>,
    places: Cell<u32>,
    /// The display text of the most recent place, for the message.
    place_name: RefCell<Option<Rc<str>>>,
    /// `list`, `map` or `set`.
    what: &'static str,
}

/// A structural change (or an element write) that the guard refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Violation(pub String);

/// Arguments handed back when the guard refused an operation.
pub struct Rejected<A> {
    pub violation: Violation,
    pub args: A,
}

impl Guard {
    fn new(what: &'static str) -> Rc<Guard> {
        Rc::new(Guard {
            iterations: Cell::new(0),
            places: Cell::new(0),
            place_name: RefCell::new(None),
            what,
        })
    }

    /// Fails when the collection is being iterated or has a live place.
    #[inline]
    pub(crate) fn check(&self) -> Result<(), Violation> {
        if self.places.get() == 0 && self.iterations.get() == 0 {
            return Ok(());
        }
        self.violation()
    }

    /// Whether `check` would fail: something iterates the collection, a place is live, or it is
    /// frozen. Builds no message.
    #[inline]
    pub(crate) fn is_held(&self) -> bool {
        self.places.get() != 0 || self.iterations.get() != 0
    }

    /// Freezes the collection: every later change is refused, with the message of a frozen value.
    pub(crate) fn freeze(&self) {
        let held = self.iterations.get();
        if held & FROZEN == 0 {
            self.iterations.set(held.saturating_add(1) | FROZEN);
        }
    }

    /// Whether the collection is frozen.
    #[inline]
    pub fn is_frozen(&self) -> bool {
        self.iterations.get() & FROZEN != 0
    }

    /// The two words compiled code reads and writes: `iterations` (the frozen bit is its top
    /// bit) and `places`. For the activate-time walk, which records them (real-time design 8.3).
    #[doc(hidden)]
    #[inline]
    pub fn words(&self) -> (u32, u32) {
        (self.iterations.get(), self.places.get())
    }

    /// Stores the two words back: the restore after a fault left a hold set (design 8.3). Not
    /// a way to unfreeze anything: the caller passes what [`Guard::words`] gave it.
    #[doc(hidden)]
    #[inline]
    pub fn restore_words(&self, (iterations, places): (u32, u32)) {
        self.iterations.set(iterations);
        self.places.set(places);
    }

    #[cold]
    #[inline(never)]
    fn violation(&self) -> Result<(), Violation> {
        if self.is_frozen() {
            return Err(Violation(FROZEN_MESSAGE.to_string()));
        }
        if self.places.get() > 0 {
            let guard_name = self.place_name.borrow();
            let name = guard_name.as_deref().unwrap_or("the collection");
            return Err(Violation(format!(
                "`{name}` modified while an element is being updated; collect the changes in a separate {} and apply them afterwards",
                self.what
            )));
        }
        if self.iterations.get() > 0 {
            return Err(Violation(format!(
                "{} modified during iteration",
                self.what
            )));
        }
        Ok(())
    }
}

/// How a token holds a collection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hold {
    Iteration,
    Place,
}

/// RAII proof that a guard is held; dropping it releases the hold, on every exit path.
pub struct GuardToken {
    guard: Rc<Guard>,
    hold: Hold,
}

impl GuardToken {
    fn new(guard: &Rc<Guard>, hold: Hold, name: Option<&Rc<str>>) -> GuardToken {
        match hold {
            Hold::Iteration => {
                let held = guard.iterations.get();
                assert!(
                    held & !FROZEN < FROZEN - 1,
                    "too many concurrent iterations on {}",
                    guard.what
                );
                guard.iterations.set(held + 1);
            }
            Hold::Place => {
                guard.places.set(
                    guard
                        .places
                        .get()
                        .checked_add(1)
                        .expect("too many concurrent place holds"),
                );
                if let Some(name) = name {
                    *guard.place_name.borrow_mut() = Some(Rc::clone(name));
                }
            }
        }
        GuardToken {
            guard: Rc::clone(guard),
            hold,
        }
    }
}

impl Drop for GuardToken {
    fn drop(&mut self) {
        let cell = match self.hold {
            Hold::Iteration => &self.guard.iterations,
            Hold::Place => &self.guard.places,
        };
        cell.set(cell.get().saturating_sub(1));
    }
}

impl fmt::Debug for GuardToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GuardToken({:?})", self.hold)
    }
}

/// A list index that is not inside the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutOfBounds {
    pub index: i64,
    pub len: usize,
}

/// Why a list operation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListError {
    Guard(Violation),
    Bounds(OutOfBounds),
}

impl From<Violation> for ListError {
    fn from(v: Violation) -> Self {
        ListError::Guard(v)
    }
}

impl From<OutOfBounds> for ListError {
    fn from(e: OutOfBounds) -> Self {
        ListError::Bounds(e)
    }
}

#[inline]
fn in_bounds(index: i64, len: usize) -> Result<usize, OutOfBounds> {
    usize::try_from(index)
        .ok()
        .filter(|&i| i < len)
        .ok_or(OutOfBounds { index, len })
}

// ---- lists ----

/// A `List`: a growable vector with a guard. The elements live in a [`ListBody`], whose layout is
/// a contract (`value::layout`).
#[repr(C)]
pub struct ListObj {
    /// First, at offset 0: the layout contract is that of the body from the start of the object.
    body: ListBody,
    guard: Rc<Guard>,
}

/// Where the list body is in a `ListObj`: at its start (a contract, `value::layout`).
#[cfg(target_pointer_width = "64")]
pub(crate) const LIST_BODY: usize = std::mem::offset_of!(ListObj, body);

/// Where the `Rc<Guard>` of a `ListObj` is, and where a guard keeps what says it is held (a
/// contract, `value::layout`).
#[cfg(target_pointer_width = "64")]
pub(crate) mod guard_offsets {
    use super::{Guard, ListObj};
    use std::mem::offset_of;
    pub(crate) const LIST_GUARD: usize = offset_of!(ListObj, guard);
    pub(crate) const ITERATIONS: usize = offset_of!(Guard, iterations);
    pub(crate) const PLACES: usize = offset_of!(Guard, places);
    /// The bit of `iterations` that says the collection is frozen.
    pub(crate) const FROZEN_MASK: u32 = super::FROZEN;
}

impl ListObj {
    #[inline]
    pub fn new(items: Vec<Value>) -> Rc<ListObj> {
        Rc::new(ListObj {
            body: ListBody::new(items),
            guard: Guard::new("list"),
        })
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.body.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// A copy of the element list (each element is a reference bump).
    #[inline]
    pub fn snapshot(&self) -> Vec<Value> {
        // SAFETY: `to_vec` clones each element (a reference bump, no Colibri code runs) and
        // cannot reach the list.
        unsafe { self.body.read(<[Value]>::to_vec) }
    }

    /// The element at `index`, or why there is none.
    #[inline]
    pub fn get(&self, index: i64) -> Result<Value, OutOfBounds> {
        // SAFETY: the closure indexes the slice and clones one element (`Value::dup`, a
        // reference bump), and so cannot reach the list.
        unsafe {
            self.body.read(|items| {
                let i = in_bounds(index, items.len())?;
                Ok(items[i].dup())
            })
        }
    }

    /// The element at a position, `None` past the end (for iteration).
    #[inline]
    pub fn at(&self, i: usize) -> Option<Value> {
        // SAFETY: the closure indexes the slice and clones one element, which cannot reach the
        // list.
        unsafe { self.body.read(|items| items.get(i).map(Value::dup)) }
    }

    #[inline]
    pub fn first(&self) -> Option<Value> {
        // SAFETY: as in `at`.
        unsafe { self.body.read(|items| items.first().map(Value::dup)) }
    }

    #[inline]
    pub fn last(&self) -> Option<Value> {
        // SAFETY: as in `at`.
        unsafe { self.body.read(|items| items.last().map(Value::dup)) }
    }

    /// Runs `f` on the elements. `f` must not run Colibri code.
    pub fn with<R>(&self, f: impl FnOnce(&[Value]) -> R) -> R {
        self.body.with(f)
    }

    /// The start and the length of the element buffer, for native code that reads the elements of a
    /// list that is held (it is iterated, or frozen) without a call per element.
    ///
    /// What makes the pair stay true for as long as the list is held: every operation that changes
    /// the length or may move the buffer (`push`, `pop`, `insert`, `remove`, `clear`, `reverse`,
    /// `extend`, `assign`) asks the guard first and is refused while a hold is on it; the ones that
    /// do not ask (`replace_all`, `take_all`, `forget_plain`) are the engine's own, called by code
    /// that has checked the guard or that frees the list (and then nothing holds it). What is
    /// left is changing an element in place (`write_back`, `update`, `lend_at`, `unlend_at`), which
    /// neither moves nor resizes the buffer; the elements read through the pointer are those the
    /// list has at that time. The pointer is valid for reads of `len` values for as long as the
    /// hold lasts and nothing else is promised: it is the caller's to drop it when the hold ends.
    ///
    /// Aliasing: the pointer is the one the body stores (the block's own, the allocation's),
    /// not one derived from a slice reference; the `&mut [Value]` that an element write makes
    /// over the same buffer is a child of that pointer and does not invalidate it (Stacked
    /// Borrows). The model of this is in `colibri-vm`'s native driver.
    #[doc(hidden)]
    #[inline]
    pub fn buffer(&self) -> (*const Value, usize) {
        let (ptr, len) = self.body.raw();
        (ptr.cast_const(), len)
    }

    /// Whether the list refuses structural changes at this moment: it is iterated, has a live
    /// place, or is frozen. That is when [`ListObj::buffer`] is a pair that holds.
    #[doc(hidden)]
    #[inline]
    pub fn is_held(&self) -> bool {
        self.guard.is_held()
    }

    /// Lends an element: moves it out and leaves `()` in its place, for a `for mut` loop that
    /// holds the list and is the only one to see it. `None` past the end.
    ///
    /// Engine use only: the slot must be refilled with `unlend_at` before anything else can see
    /// the list, since a `()` hole breaks the list's element invariant.
    #[doc(hidden)]
    #[inline]
    pub fn lend_at(&self, i: usize) -> Option<Value> {
        self.body.lend(i)
    }

    /// Puts a lent element back into its slot, which holds `()` (so nothing is released).
    /// Gives the value back when the position does not exist.
    ///
    /// Engine use only (see `lend_at`).
    #[doc(hidden)]
    #[inline(always)]
    pub fn unlend_at(&self, i: usize, v: Value) -> Result<(), Value> {
        self.body.unlend(i, v)
    }

    #[inline]
    pub fn iter_hold(&self) -> GuardToken {
        GuardToken::new(&self.guard, Hold::Iteration, None)
    }

    /// A hold on one element's place. The name is the compiler's own `Rc<str>`, shared (a
    /// reference count, no copy of the text), so that holding a place allocates nothing.
    #[inline]
    pub fn place_hold(&self, name: &Rc<str>) -> GuardToken {
        GuardToken::new(&self.guard, Hold::Place, Some(name))
    }

    #[inline]
    pub(crate) fn check_guard(&self) -> Result<(), Violation> {
        self.guard.check()
    }

    /// Freezes the list: no later change is accepted (a `Shared`'s copy).
    pub fn freeze(&self) {
        self.guard.freeze();
    }

    #[inline]
    pub fn guard(&self) -> &Guard {
        &self.guard
    }

    /// How many strong and weak references the list's guard has: 1 and 0 unless something
    /// (an iteration token, a place) holds it. For the activate-time walk.
    #[doc(hidden)]
    #[inline]
    pub fn guard_refs(&self) -> (usize, usize) {
        (Rc::strong_count(&self.guard), Rc::weak_count(&self.guard))
    }

    /// Whether the element storage is borrowed (a `with` or `update` is running on it).
    #[doc(hidden)]
    #[inline]
    pub fn is_borrowed(&self) -> bool {
        self.body.is_borrowed()
    }

    #[inline]
    pub fn push(&self, v: Value) -> Result<(), Rejected<Value>> {
        match self.guard.check() {
            Ok(()) => {
                self.body.push(v);
                Ok(())
            }
            Err(violation) => Err(Rejected { violation, args: v }),
        }
    }

    /// `push` of a plain scalar (`Value::is_plain`) for a caller that only wants to know whether it
    /// was accepted: no message is built for a refusal and no value comes back (a plain scalar owns
    /// nothing, so nothing is lost). `false` when the guard refuses it.
    #[doc(hidden)]
    #[inline]
    pub fn push_plain(&self, v: Value) -> bool {
        debug_assert!(v.is_plain(), "push_plain of {v:?}");
        if self.guard.is_held() {
            return false;
        }
        self.body.push(v);
        true
    }

    #[inline]
    pub fn pop(&self) -> Result<Option<Value>, Violation> {
        self.guard.check()?;
        Ok(self.body.vec(Vec::pop))
    }

    /// Inserts before `index` (`index == len` appends). On failure the value comes back.
    #[inline]
    pub fn insert(&self, index: i64, v: Value) -> Result<(), (ListError, Value)> {
        if let Err(violation) = self.guard.check() {
            return Err((violation.into(), v));
        }
        self.body.vec(|items| {
            let len = items.len();
            match usize::try_from(index).ok().filter(|&i| i <= len) {
                Some(i) => {
                    items.insert(i, v);
                    Ok(())
                }
                None => Err((OutOfBounds { index, len }.into(), v)),
            }
        })
    }

    #[inline]
    pub fn remove(&self, index: i64) -> Result<Value, ListError> {
        self.guard.check()?;
        self.body.vec(|items| {
            let i = in_bounds(index, items.len())?;
            Ok(items.remove(i))
        })
    }

    /// Removes every element and returns them (to be released).
    #[inline]
    pub fn clear(&self) -> Result<Vec<Value>, Violation> {
        self.guard.check()?;
        Ok(self.body.take())
    }

    #[inline]
    pub fn reverse(&self) -> Result<(), Violation> {
        self.guard.check()?;
        // SAFETY: `reverse` swaps elements of the slice and runs no other code.
        unsafe { self.body.write(<[Value]>::reverse) };
        Ok(())
    }

    #[inline]
    pub fn extend(&self, more: Vec<Value>) -> Result<(), Rejected<Vec<Value>>> {
        match self.guard.check() {
            Ok(()) => {
                self.body.vec(|items| items.extend(more));
                Ok(())
            }
            Err(violation) => Err(Rejected {
                violation,
                args: more,
            }),
        }
    }

    /// `xs[i] = v` from user code: refused while the list is held. Returns the old element,
    /// or the value back on failure.
    #[inline]
    pub fn assign(&self, index: i64, v: Value) -> Result<Value, (ListError, Value)> {
        if let Err(violation) = self.guard.check() {
            return Err((violation.into(), v));
        }
        self.replace_at(index, v)
    }

    /// Stores an element and returns the old one. Unguarded: the write-back of a place that
    /// holds the guard itself.
    #[inline]
    pub fn write_back(&self, index: i64, v: Value) -> Result<Value, (ListError, Value)> {
        self.replace_at(index, v)
    }

    #[inline]
    fn replace_at(&self, index: i64, v: Value) -> Result<Value, (ListError, Value)> {
        // SAFETY: the closure indexes the slice and swaps one element for `v` with
        // `mem::replace`, which moves values and runs no code; the old element is returned, not
        // dropped here.
        unsafe {
            self.body
                .write(|items| match in_bounds(index, items.len()) {
                    Ok(i) => Ok(std::mem::replace(&mut items[i], v)),
                    Err(e) => Err((e.into(), v)),
                })
        }
    }

    /// Changes an element in place with `f` (which must not run Colibri code); `guarded`
    /// says whether the guard applies (a write from user code) or not (a place write-back).
    pub fn update<R>(
        &self,
        index: i64,
        guarded: bool,
        f: impl FnOnce(&mut Value) -> R,
    ) -> Result<R, ListError> {
        if guarded {
            self.guard.check()?;
        }
        // The writer hold first, then the index: a conflicting borrow is a panic even for an
        // index past the end, as with the `RefCell`.
        self.body.update(|items| {
            let i = in_bounds(index, items.len())?;
            Ok(f(&mut items[i]))
        })
    }

    /// Takes every element out, for destruction. Unguarded.
    #[inline]
    pub(crate) fn take_all(&self) -> Vec<Value> {
        self.body.take()
    }

    /// Replaces all elements and returns the old ones (to be released). Unguarded: the caller
    /// has checked the guard, since it held the guard itself while it worked.
    #[inline]
    pub fn replace_all(&self, items: Vec<Value>) -> Vec<Value> {
        self.body.replace(items)
    }

    /// For a list that is being freed: when every element is a plain scalar (`Value::is_plain`:
    /// nothing to release, nothing to drop), forgets them all at once, so that dropping the list
    /// only frees its buffer and does not visit each element. `true` when it did; the list is
    /// then empty. A list with any other element is left alone.
    #[inline]
    pub(crate) fn forget_plain(&self) -> bool {
        // Every element is a plain scalar, a variant without a destructor (its fields are `Copy`
        // data), so not dropping it leaks nothing; the length goes to zero, so the list never
        // reads the forgotten elements again.
        // SAFETY: the predicate only looks at the tags of the elements (`Value::is_plain`), which
        // runs no code and cannot reach the list.
        unsafe {
            self.body
                .forget_if(|items| items.iter().all(Value::is_plain))
        }
    }
}

impl fmt::Debug for ListObj {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "List(len {})", self.len())
    }
}

// ---- maps and sets ----

/// A `Map`: insertion-ordered, with a guard.
pub struct MapObj {
    map: RefCell<OrderedMap>,
    guard: Rc<Guard>,
}

/// What `Map.insert` replaced.
pub struct Replaced {
    /// The previous value of an existing key.
    pub old: Option<Value>,
    /// The new key, when the key already existed (the old key object stays).
    pub spare_key: Option<Value>,
}

impl MapObj {
    #[inline]
    pub fn new(entries: OrderedMap) -> Rc<MapObj> {
        Rc::new(MapObj {
            map: RefCell::new(entries),
            guard: Guard::new("map"),
        })
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.map.borrow().len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn get(&self, key: &Value) -> Option<Value> {
        self.map.borrow().get(key).map(Value::dup)
    }

    /// `get` for an `int` or `str` key (outer `None`: another kind of key).
    #[inline]
    pub fn get_plain(&self, key: &Value) -> Option<Option<Value>> {
        self.map.borrow().get_plain(key).map(|v| v.map(Value::dup))
    }

    /// `insert` for an `int` or `str` key that the guard allows: the previous value of the key.
    /// Gives `value` back for any other kind of key and when the guard refuses (the caller
    /// then takes the general path, which says why).
    #[inline]
    pub fn insert_plain(&self, key: &Value, value: Value) -> Result<Option<Value>, Value> {
        if self.guard.check().is_err() {
            return Err(value);
        }
        self.map.borrow_mut().insert_plain(key, value)
    }

    #[inline]
    pub fn contains_key(&self, key: &Value) -> bool {
        self.map.borrow().contains(key)
    }

    /// Runs `f` on the entries. `f` must not run Colibri code.
    pub fn with<R>(&self, f: impl FnOnce(&OrderedMap) -> R) -> R {
        f(&self.map.borrow())
    }

    /// Entries in insertion order (each a reference bump).
    #[inline]
    pub fn snapshot(&self) -> Vec<(Value, Value)> {
        self.map.borrow().iter().cloned().collect()
    }

    #[inline]
    pub fn keys(&self) -> Vec<Value> {
        self.map.borrow().iter().map(|(k, _)| k.clone()).collect()
    }

    #[inline]
    pub fn values(&self) -> Vec<Value> {
        self.map.borrow().iter().map(|(_, v)| v.clone()).collect()
    }

    /// The first live entry at or after a position, with the position after it (for
    /// iteration, which holds the guard so positions stay valid).
    #[inline]
    pub fn next_entry(&self, from: usize) -> Option<(Value, Value, usize)> {
        let map = self.map.borrow();
        (from..map.slots())
            .find_map(|p| map.entry_at(p).map(|(k, v)| (k.clone(), v.clone(), p + 1)))
    }

    #[inline]
    pub fn iter_hold(&self) -> GuardToken {
        GuardToken::new(&self.guard, Hold::Iteration, None)
    }

    /// A hold on one element's place. The name is the compiler's own `Rc<str>`, shared (a
    /// reference count, no copy of the text), so that holding a place allocates nothing.
    #[inline]
    pub fn place_hold(&self, name: &Rc<str>) -> GuardToken {
        GuardToken::new(&self.guard, Hold::Place, Some(name))
    }

    #[inline]
    pub fn guard(&self) -> &Guard {
        &self.guard
    }

    /// Freezes the map: no later change is accepted (a `Shared`'s copy).
    pub fn freeze(&self) {
        self.guard.freeze();
    }

    #[inline]
    pub fn insert(&self, key: Value, value: Value) -> Result<Replaced, Rejected<(Value, Value)>> {
        if let Err(violation) = self.guard.check() {
            return Err(Rejected {
                violation,
                args: (key, value),
            });
        }
        let (old, spare_key) = self.map.borrow_mut().insert(key, value);
        Ok(Replaced { old, spare_key })
    }

    #[inline]
    pub fn remove(&self, key: &Value) -> Result<Option<(Value, Value)>, Violation> {
        self.guard.check()?;
        Ok(self.map.borrow_mut().remove(key))
    }

    #[inline]
    pub fn clear(&self) -> Result<Vec<(Value, Value)>, Violation> {
        self.guard.check()?;
        Ok(self.map.borrow_mut().take_all())
    }

    /// Changes the value of an existing key with `f` (which must not run Colibri code).
    /// `None` when the key is missing.
    pub fn update<R>(
        &self,
        key: &Value,
        guarded: bool,
        f: impl FnOnce(&mut Value) -> R,
    ) -> Result<Option<R>, Violation> {
        if guarded {
            self.guard.check()?;
        }
        Ok(self.map.borrow_mut().get_mut(key).map(f))
    }

    /// `m[k] = v` from user code: refused while the map is held; adds the key if missing.
    #[inline]
    pub fn assign(&self, key: Value, value: Value) -> Result<Replaced, Rejected<(Value, Value)>> {
        self.insert(key, value)
    }

    /// Replaces the value of a key that exists. Unguarded write-back of a place.
    #[inline]
    pub fn write_back(&self, key: &Value, value: Value) -> Option<Value> {
        let mut map = self.map.borrow_mut();
        map.get_mut(key).map(|slot| std::mem::replace(slot, value))
    }

    #[inline]
    pub(crate) fn take_all(&self) -> Vec<(Value, Value)> {
        self.map.borrow_mut().take_all()
    }
}

impl fmt::Debug for MapObj {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Map(len {})", self.len())
    }
}

/// A `Set`: the keys of an insertion-ordered map, with a guard.
pub struct SetObj {
    map: RefCell<OrderedMap>,
    guard: Rc<Guard>,
}

impl SetObj {
    #[inline]
    pub fn new(items: OrderedMap) -> Rc<SetObj> {
        Rc::new(SetObj {
            map: RefCell::new(items),
            guard: Guard::new("set"),
        })
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.map.borrow().len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn contains(&self, item: &Value) -> bool {
        self.map.borrow().contains(item)
    }

    /// Runs `f` on the elements (the keys of the map). `f` must not run Colibri code.
    pub fn with<R>(&self, f: impl FnOnce(&OrderedMap) -> R) -> R {
        f(&self.map.borrow())
    }

    #[inline]
    pub fn snapshot(&self) -> Vec<Value> {
        self.map.borrow().iter().map(|(k, _)| k.clone()).collect()
    }

    /// The first live element at or after a position, with the position after it.
    #[inline]
    pub fn next_item(&self, from: usize) -> Option<(Value, usize)> {
        let map = self.map.borrow();
        (from..map.slots()).find_map(|p| map.entry_at(p).map(|(k, _)| (k.clone(), p + 1)))
    }

    #[inline]
    pub fn iter_hold(&self) -> GuardToken {
        GuardToken::new(&self.guard, Hold::Iteration, None)
    }

    #[inline]
    pub fn guard(&self) -> &Guard {
        &self.guard
    }

    /// Freezes the set: no later change is accepted (a `Shared`'s copy).
    pub fn freeze(&self) {
        self.guard.freeze();
    }

    /// Adds an element; returns whether it was new, and the argument back if it was not
    /// (the caller releases it).
    #[inline]
    pub fn add(&self, item: Value) -> Result<(bool, Option<Value>), Rejected<Value>> {
        if let Err(violation) = self.guard.check() {
            return Err(Rejected {
                violation,
                args: item,
            });
        }
        let (old, spare) = self.map.borrow_mut().insert(item, Value::Unit);
        Ok((old.is_none(), spare))
    }

    #[inline]
    pub fn remove(&self, item: &Value) -> Result<Option<Value>, Violation> {
        self.guard.check()?;
        Ok(self.map.borrow_mut().remove(item).map(|(k, _)| k))
    }

    #[inline]
    pub fn clear(&self) -> Result<Vec<Value>, Violation> {
        self.guard.check()?;
        Ok(self
            .map
            .borrow_mut()
            .take_all()
            .into_iter()
            .map(|(k, _)| k)
            .collect())
    }

    #[inline]
    pub(crate) fn take_all(&self) -> Vec<Value> {
        self.map
            .borrow_mut()
            .take_all()
            .into_iter()
            .map(|(k, _)| k)
            .collect()
    }
}

impl fmt::Debug for SetObj {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Set(len {})", self.len())
    }
}

// ---- class objects ----

/// A class object: its type and its fields in declaration order.
///
/// Objects die only through the engine's `release` (ARCHITECTURE §3), which takes the
/// fields out first. A debug build asserts that an object is never dropped any other way.
///
/// The fields are owned storage with a layout that is a contract (`value::layout`,
/// [`crate::objfields`]): up to [`crate::objfields::INLINE`] of them inline in the object, more in a block of their
/// number. The object keeps the borrow protocol of a `RefCell` over them (`borrow`: 0 free, `n > 0`
/// readers, -1 a writer; the same panics for a conflict), though every borrow here is short and
/// none runs Colibri code.
#[repr(C)]
pub struct ClassObj {
    borrow: Cell<i32>,
    ty: TypeId,
    /// The number of fields (0 once they are taken out): it says where they are.
    len: Cell<u32>,
    released: Cell<bool>,
    /// The object's `Drop` hook has run (or is running); it runs at most once.
    hooked: Cell<bool>,
    /// The object is part of a `Shared`'s copy: its fields cannot be written (the three flags
    /// and the type id fit the space the struct has anyway).
    frozen: Cell<bool>,
    store: UnsafeCell<Store>,
}

/// Offsets in a `ClassObj`, for `value::layout`.
#[cfg(target_pointer_width = "64")]
pub(crate) mod obj_offsets {
    use super::ClassObj;
    use std::mem::offset_of;
    pub(crate) const BORROW: usize = offset_of!(ClassObj, borrow);
    pub(crate) const TY: usize = offset_of!(ClassObj, ty);
    pub(crate) const LEN: usize = offset_of!(ClassObj, len);
    pub(crate) const RELEASED: usize = offset_of!(ClassObj, released);
    pub(crate) const HOOKED: usize = offset_of!(ClassObj, hooked);
    pub(crate) const FROZEN: usize = offset_of!(ClassObj, frozen);
    pub(crate) const FIELDS: usize = offset_of!(ClassObj, store);
}

#[cold]
#[inline(never)]
fn fields_borrowed(writer: bool) -> ! {
    if writer {
        panic!("RefCell already mutably borrowed")
    } else {
        panic!("RefCell already borrowed")
    }
}

/// A hold on the fields of an object, given back on every exit.
struct FieldsHold<'a> {
    obj: &'a ClassObj,
    release: i32,
}

impl Drop for FieldsHold<'_> {
    #[inline]
    fn drop(&mut self) {
        self.obj.borrow.set(self.obj.borrow.get() + self.release);
    }
}

impl ClassObj {
    #[inline]
    pub fn new(ty: TypeId, fields: impl Into<ObjFields>) -> Rc<ClassObj> {
        Self::new_exact(ty, fields.into())
    }

    /// [`ClassObj::new`] for fields already of exactly their number (they always are).
    #[inline]
    pub fn new_exact(ty: TypeId, fields: ObjFields) -> Rc<ClassObj> {
        let (len, store) = fields.into_raw();
        Rc::new(ClassObj {
            borrow: Cell::new(0),
            ty,
            len: Cell::new(len),
            released: Cell::new(false),
            hooked: Cell::new(false),
            frozen: Cell::new(false),
            store: UnsafeCell::new(store),
        })
    }

    /// The first field. Valid for `len` fields while the object lives and is not written.
    #[inline(always)]
    fn base(&self) -> *mut Value {
        // SAFETY: the store holds `len` initialised fields (the invariant of the object).
        unsafe { Store::base(self.store.get(), self.len.get() as usize) }
    }

    #[inline]
    fn check_readable(&self) {
        if self.borrow.get() < 0 {
            fields_borrowed(true);
        }
    }

    #[inline]
    fn check_writable(&self) {
        if self.borrow.get() != 0 {
            fields_borrowed(self.borrow.get() < 0);
        }
    }

    /// Marks the `Drop` hook as run; `true` if it had run before.
    #[inline]
    pub(crate) fn mark_hooked(&self) -> bool {
        self.hooked.replace(true)
    }

    #[inline]
    pub fn ty(&self) -> TypeId {
        self.ty
    }

    /// How many fields the object has (0 once it is released).
    #[inline]
    pub fn field_count(&self) -> usize {
        self.len.get() as usize
    }

    /// Whether the fields are borrowed (a reader or a writer is active). For the activate-time
    /// walk, which refuses a graph that is in the middle of an access.
    #[doc(hidden)]
    #[inline]
    pub fn is_borrowed(&self) -> bool {
        self.borrow.get() != 0
    }

    /// Freezes the object: a write to one of its fields panics (a `Shared`'s copy).
    pub fn freeze(&self) {
        self.frozen.set(true);
    }

    /// Lets the object be written again. Only a dying object's own `Drop` hook uses it: nothing
    /// else can see the object then, and what it holds stays frozen.
    pub fn unfreeze(&self) {
        self.frozen.set(false);
    }

    /// Whether the object is frozen.
    #[inline]
    pub fn is_frozen(&self) -> bool {
        self.frozen.get()
    }

    #[inline]
    pub fn field(&self, idx: usize) -> Option<Value> {
        self.check_readable();
        if idx >= self.len.get() as usize {
            return None;
        }
        // SAFETY: `idx < len`: an initialised field, read while no writer is active (checked).
        Some(unsafe { (*self.base().add(idx)).dup() })
    }

    /// Reads the fields in place, without touching their reference counts.
    #[doc(hidden)]
    pub fn with_fields<R>(&self, f: impl FnOnce(&[Value]) -> R) -> R {
        self.check_readable();
        self.borrow.set(self.borrow.get() + 1);
        let _hold = FieldsHold {
            obj: self,
            release: -1,
        };
        // SAFETY: `len` initialised fields; the shared borrow is held until `f` is done.
        f(unsafe { std::slice::from_raw_parts(self.base(), self.len.get() as usize) })
    }

    /// A copy of every field (each a reference bump).
    #[inline]
    pub fn snapshot(&self) -> Vec<Value> {
        self.check_readable();
        // SAFETY: as in `field`.
        unsafe { std::slice::from_raw_parts(self.base(), self.len.get() as usize) }.to_vec()
    }

    /// Stores a field and returns the old value, or hands the value back when there is no
    /// such field.
    #[inline]
    pub fn set_field(&self, idx: usize, v: Value) -> Result<Value, Value> {
        self.check_writable();
        if idx >= self.len.get() as usize {
            return Err(v);
        }
        // SAFETY: `idx < len`, an initialised field, and no borrow is active (checked), so this is
        // the only access.
        Ok(std::mem::replace(unsafe { &mut *self.base().add(idx) }, v))
    }

    /// Changes a field in place with `f` (which must not run Colibri code).
    pub fn update_field<R>(&self, idx: usize, f: impl FnOnce(&mut Value) -> R) -> Option<R> {
        self.check_writable();
        if idx >= self.len.get() as usize {
            return None;
        }
        self.borrow.set(-1);
        let _hold = FieldsHold {
            obj: self,
            release: 1,
        };
        // SAFETY: as in `set_field`, and the writer hold keeps it so while `f` runs.
        Some(f(unsafe { &mut *self.base().add(idx) }))
    }

    /// An object of one field.
    #[inline]
    pub fn one(ty: TypeId, a: Value) -> Rc<ClassObj> {
        Rc::new(ClassObj {
            borrow: Cell::new(0),
            ty,
            len: Cell::new(1),
            released: Cell::new(false),
            hooked: Cell::new(false),
            frozen: Cell::new(false),
            store: UnsafeCell::new(Store::of_one(a)),
        })
    }

    /// An object of two fields.
    #[inline]
    pub fn two(ty: TypeId, a: Value, b: Value) -> Rc<ClassObj> {
        Rc::new(ClassObj {
            borrow: Cell::new(0),
            ty,
            len: Cell::new(2),
            released: Cell::new(false),
            hooked: Cell::new(false),
            frozen: Cell::new(false),
            store: UnsafeCell::new(Store::of_two(a, b)),
        })
    }

    /// Marks the object destroyed and hands its fields, in place, to `f`, which moves out of them
    /// what it needs (it must not run Colibri code, nor reach this object); then drops what is
    /// left, in order, and frees the block if there is one. The object is empty afterwards. For
    /// `release`, which has no use for the fields as a value of their own (see
    /// [`ClassObj::take_fields`]).
    ///
    /// No hold is taken for `f` in a release build (its callers move values out and push them on a
    /// `Vec`); a debug build takes the writer hold, so that an `f` that reaches the object panics
    /// in the tests and under Miri instead of overlapping the slice it was given.
    ///
    /// # Safety
    /// `f` must not reach this object, directly or through anything it calls (`field`,
    /// `set_field`, `update_field`, `with_fields`, `snapshot`, another `release_fields`, a clone
    /// of the `Rc` that is then used on it), and must not run code that can: Colibri code, a
    /// `Drop` hook, a call into the engine. It is given `&mut [Value]` over the fields with no
    /// hold, so a second access would overlap it. Moving values out with `mem::replace`, or
    /// pushing them on a `Vec` of another owner, is the intended use.
    #[inline]
    pub(crate) unsafe fn release_fields(&self, f: impl FnOnce(&mut [Value])) {
        self.released.set(true);
        self.check_writable();
        let len = self.len.get() as usize;
        if len == 0 {
            return;
        }
        {
            #[cfg(debug_assertions)]
            let _hold = {
                self.borrow.set(-1);
                FieldsHold {
                    obj: self,
                    release: 1,
                }
            };
            // SAFETY: `len` initialised fields, and no borrow is active (checked), so `f` has the
            // only access; it cannot reach the object (the caller's contract; in a debug build,
            // one that does panics on the hold instead).
            f(unsafe { std::slice::from_raw_parts_mut(self.base(), len) });
        }
        // The length goes to 0 before the fields are dropped: a field that drops by running
        // something would find the object empty. (A panic in `f` leaves them for `Drop`.)
        self.len.set(0);
        // SAFETY: the store held `len` initialised fields; the object no longer claims them.
        unsafe { Store::destroy(self.store.get(), len) };
    }

    /// Marks the object destroyed and drops its fields, running nothing: for code that builds an
    /// object only to look at its memory (the native tier's layout probe), which no program ever
    /// sees. A program's object goes through `release`.
    #[doc(hidden)]
    pub fn discard(&self) {
        // SAFETY: the closure does nothing.
        unsafe { self.release_fields(|_| ()) };
    }

    /// What `release` has to take apart in this object's fields, for its fast path: `Some(None)`
    /// if no field is a container (strings, scalars and weak references only), `Some(Some(i))`
    /// if field `i` is the only container and it is a class object (or a `some` of one), `None`
    /// for anything else. Reads in place and changes nothing.
    #[inline]
    pub(crate) fn sole_object_field(&self) -> Option<Option<usize>> {
        self.check_writable();
        let len = self.len.get() as usize;
        // SAFETY: `len` initialised fields, and no borrow is active (checked); nothing runs here.
        let fields = unsafe { std::slice::from_raw_parts(self.base(), len) };
        let mut found = None;
        for (i, f) in fields.iter().enumerate() {
            match f {
                Value::Obj(_) | Value::SomeObj(_) => {
                    if found.is_some() {
                        return None;
                    }
                    found = Some(i);
                }
                other if crate::release::is_container(other) => return None,
                _ => {}
            }
        }
        Some(found)
    }

    /// Takes the fields out and marks the object destroyed. Only `release` calls this.
    #[inline]
    pub(crate) fn take_fields(&self) -> ObjFields {
        self.released.set(true);
        self.check_writable();
        let len = self.len.replace(0);
        // SAFETY: the store held `len` fields, which now belong to the result; with the length 0
        // the object never reads or drops them again.
        unsafe { ObjFields::from_raw(len, std::ptr::read(self.store.get())) }
    }
}

impl Drop for ClassObj {
    fn drop(&mut self) {
        // Every object must go through `release`; a Rust-side drop would skip its `Drop` hook
        // and its trace entry. (Not checked while unwinding from some other failure.)
        debug_assert!(
            self.released.get() || std::thread::panicking(),
            "a class object was dropped without being released"
        );
        // Fields still here (an object that was not released) are dropped in order.
        let len = *self.len.get_mut() as usize;
        if len != 0 {
            // SAFETY: the store holds `len` initialised fields, and the object is dying.
            unsafe { Store::destroy(self.store.get(), len) };
        }
    }
}

impl fmt::Debug for ClassObj {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Object(type#{})", self.ty.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objfields::INLINE as INLINE_TEST;

    fn ints(xs: &[i64]) -> Vec<Value> {
        xs.iter().map(|&i| Value::Int(i)).collect()
    }

    /// While a list is held nothing changes its length or moves its buffer, whichever way it is
    /// asked: the guard refuses `push_plain` as it refuses `push`, and `buffer` is the same pair
    /// until the hold ends. (Native code reads a held list through that pair.)
    #[test]
    fn a_held_list_keeps_its_length_and_its_buffer() {
        let list = ListObj::new(ints(&[1, 2, 3]));
        assert!(!list.is_held());
        assert!(list.push_plain(Value::Int(4)));
        let before = list.buffer();
        assert_eq!(before.1, 4);
        let hold = list.iter_hold();
        assert!(list.is_held());
        assert!(!list.push_plain(Value::Int(5)));
        assert!(list.push(Value::Int(5)).is_err());
        assert!(list.pop().is_err());
        assert!(list.assign(0, Value::Int(9)).is_err());
        assert!(list.insert(0, Value::Int(9)).is_err());
        assert!(list.remove(0).is_err());
        assert!(list.clear().is_err());
        assert!(list.reverse().is_err());
        assert!(list.extend(ints(&[1])).is_err());
        // In place is allowed, and moves nothing.
        drop(list.write_back(1, Value::Int(20)));
        list.update(2, false, |v| *v = Value::Int(30)).ok();
        assert_eq!(list.buffer(), before);
        assert_eq!(list.snapshot(), ints(&[1, 20, 30, 4]));
        drop(hold);
        assert!(!list.is_held());
        assert!(list.push_plain(Value::Int(5)));
        assert_eq!(list.len(), 5);
        // A frozen list is held for good.
        list.freeze();
        assert!(list.is_held() && !list.push_plain(Value::Int(6)));
    }

    #[test]
    fn forget_plain_empties_a_list_of_scalars_and_leaves_any_other_alone() {
        let all = ListObj::new(vec![
            Value::Unit,
            Value::Bool(true),
            Value::Int(-3),
            Value::U64(7),
            Value::Ptr(8),
            Value::Float(1.5),
            Value::F32(2.5),
            Value::Char('x'),
        ]);
        assert!(all.forget_plain());
        assert_eq!(all.len(), 0);
        // An empty list is trivially plain.
        assert!(ListObj::new(vec![]).forget_plain());
        // Anything with a destructor, anywhere in the list: nothing is forgotten, so nothing
        // leaks when the list is dropped.
        let text: Rc<str> = Rc::from("kept");
        let inner = ListObj::new(ints(&[1]));
        for odd in [Value::Str(Rc::clone(&text)), Value::List(Rc::clone(&inner))] {
            for at in [0usize, 1, 2] {
                let mut xs = ints(&[1, 2, 3]);
                xs.insert(at, odd.clone());
                let list = ListObj::new(xs);
                assert!(!list.forget_plain());
                assert_eq!(list.len(), 4);
            }
        }
        // The lists above are gone: nothing but our own handle is left of `text` and `inner`.
        assert_eq!(Rc::strong_count(&text), 1);
        assert_eq!(Rc::strong_count(&inner), 1);
        // A list that is borrowed is left alone.
        let busy = ListObj::new(ints(&[1]));
        busy.with(|_| assert!(!busy.forget_plain()));
        assert_eq!(busy.len(), 1);
    }

    #[test]
    fn an_iteration_blocks_changes_until_its_token_drops() {
        let list = ListObj::new(ints(&[1, 2]));
        let token = list.iter_hold();
        let Err(rejected) = list.push(Value::Int(3)) else {
            panic!("a held list refused the push")
        };
        assert_eq!(rejected.violation.0, "list modified during iteration");
        assert_eq!(rejected.args, Value::Int(3));
        assert!(list.assign(0, Value::Int(9)).is_err());
        drop(token);
        assert!(list.push(Value::Int(3)).is_ok());
        assert_eq!(list.len(), 3);
    }

    #[test]
    fn a_place_blocks_changes_with_its_own_message_and_wins_over_iteration() {
        let list = ListObj::new(ints(&[1]));
        let _iter = list.iter_hold();
        let _place = list.place_hold(&Rc::from("enemies"));
        let err = list.pop().unwrap_err();
        assert!(
            err.0
                .starts_with("`enemies` modified while an element is being updated")
        );
        assert!(err.0.contains("separate list"));
    }

    #[test]
    fn write_back_ignores_the_guard() {
        let list = ListObj::new(ints(&[1]));
        let _place = list.place_hold(&Rc::from("xs"));
        assert!(list.assign(0, Value::Int(2)).is_err());
        assert_eq!(list.write_back(0, Value::Int(3)).ok(), Some(Value::Int(1)));
        assert_eq!(list.get(0).ok(), Some(Value::Int(3)));
    }

    #[test]
    fn bounds_are_checked_for_every_index() {
        let list = ListObj::new(ints(&[1, 2]));
        assert_eq!(list.get(2), Err(OutOfBounds { index: 2, len: 2 }));
        assert_eq!(list.get(-1), Err(OutOfBounds { index: -1, len: 2 }));
        assert!(list.remove(5).is_err());
        let (err, back) = list.insert(3, Value::Int(0)).unwrap_err();
        assert!(matches!(err, ListError::Bounds(_)));
        assert_eq!(back, Value::Int(0));
        assert!(list.insert(2, Value::Int(0)).is_ok());
    }

    #[test]
    fn maps_and_sets_have_guards_too() {
        let map = MapObj::new(OrderedMap::new());
        assert!(map.insert(Value::Int(1), Value::Int(1)).is_ok());
        let token = map.iter_hold();
        let rejected = map
            .insert(Value::Int(2), Value::Int(2))
            .err()
            .expect("guarded");
        assert_eq!(rejected.violation.0, "map modified during iteration");
        drop(token);
        assert!(map.insert(Value::Int(2), Value::Int(2)).is_ok());
        let set = SetObj::new(OrderedMap::new());
        let token = set.iter_hold();
        assert!(set.add(Value::Int(1)).is_err());
        drop(token);
        assert!(set.add(Value::Int(1)).is_ok());
    }

    fn frozen_error<T: fmt::Debug>(r: Result<T, Violation>) {
        assert_eq!(r.unwrap_err().0, FROZEN_MESSAGE);
    }

    #[test]
    fn every_change_of_a_frozen_list_is_refused_with_the_frozen_message() {
        let list = ListObj::new(ints(&[3, 1, 2]));
        assert!(list.push(Value::Int(0)).is_ok());
        list.freeze();
        assert!(list.guard().is_frozen());
        let items = list.snapshot();
        let rejected = list.push(Value::Int(9)).expect_err("frozen");
        assert_eq!(
            (rejected.violation.0.as_str(), rejected.args),
            (FROZEN_MESSAGE, Value::Int(9))
        );
        frozen_error(list.pop());
        frozen_error(list.clear());
        frozen_error(list.reverse());
        frozen_error(list.check_guard());
        let (err, back) = list.insert(0, Value::Int(9)).unwrap_err();
        assert_eq!(
            (err, back),
            (
                ListError::Guard(Violation(FROZEN_MESSAGE.into())),
                Value::Int(9)
            )
        );
        assert_eq!(
            list.remove(0).unwrap_err(),
            ListError::Guard(Violation(FROZEN_MESSAGE.into()))
        );
        let rejected = list.extend(ints(&[1])).expect_err("frozen");
        assert_eq!(rejected.violation.0, FROZEN_MESSAGE);
        let (err, _) = list.assign(0, Value::Int(9)).unwrap_err();
        assert_eq!(err, ListError::Guard(Violation(FROZEN_MESSAGE.into())));
        // A guarded `update` (a write of user code into the element) is refused as well.
        assert!(list.update(0, true, |v| *v = Value::Int(9)).is_err());
        // Nothing changed, however many were tried.
        assert_eq!(list.snapshot(), items);
        // Reading and iterating are not changes: an iteration takes a hold and gives it back.
        assert_eq!(list.get(1), Ok(Value::Int(1)));
        drop(list.iter_hold());
        frozen_error(list.pop());
    }

    #[test]
    fn every_change_of_a_frozen_map_and_set_is_refused_with_the_frozen_message() {
        let map = MapObj::new(OrderedMap::new());
        assert!(map.insert(Value::Int(1), Value::Int(1)).is_ok());
        map.freeze();
        let rejected = map
            .insert(Value::Int(2), Value::Int(2))
            .err()
            .expect("frozen");
        assert_eq!(rejected.violation.0, FROZEN_MESSAGE);
        let rejected = map
            .assign(Value::Int(1), Value::Int(5))
            .err()
            .expect("frozen");
        assert_eq!(rejected.violation.0, FROZEN_MESSAGE);
        // The fast path for `int` and `str` keys hands the value back, as a held map does.
        assert!(map.insert_plain(&Value::Int(1), Value::Int(5)).is_err());
        frozen_error(map.remove(&Value::Int(1)));
        frozen_error(map.clear());
        frozen_error(map.update(&Value::Int(1), true, |v| *v = Value::Int(5)));
        assert_eq!(map.get(&Value::Int(1)), Some(Value::Int(1)));
        assert_eq!(map.len(), 1);

        let set = SetObj::new(OrderedMap::new());
        assert!(set.add(Value::Int(1)).is_ok());
        set.freeze();
        let rejected = set.add(Value::Int(2)).expect_err("frozen");
        assert_eq!(rejected.violation.0, FROZEN_MESSAGE);
        frozen_error(set.remove(&Value::Int(1)));
        frozen_error(set.clear());
        assert_eq!(set.len(), 1);
    }

    #[test]
    fn freezing_is_permanent_and_idempotent_and_a_place_cannot_unfreeze_it() {
        let list = ListObj::new(ints(&[1]));
        list.freeze();
        list.freeze();
        // Iterations and places come and go, and each leaves the list as frozen as it found it.
        for _ in 0..3 {
            let iter = list.iter_hold();
            let place = list.place_hold(&Rc::from("xs"));
            frozen_error(list.pop());
            drop((iter, place));
            frozen_error(list.pop());
        }
        assert!(list.guard().is_frozen());
        // The frozen message wins over the other two reasons.
        let _place = list.place_hold(&Rc::from("xs"));
        assert_eq!(list.pop().unwrap_err().0, FROZEN_MESSAGE);
    }

    #[test]
    fn a_collection_that_is_not_frozen_is_untouched_by_the_flag() {
        let list = ListObj::new(ints(&[1]));
        let other = ListObj::new(ints(&[2]));
        other.freeze();
        assert!(!list.guard().is_frozen());
        assert!(list.push(Value::Int(2)).is_ok());
        assert!(list.pop().is_ok());
        // The guard messages are the ones they were.
        let _hold = list.iter_hold();
        assert_eq!(list.pop().unwrap_err().0, "list modified during iteration");
    }

    #[test]
    fn a_frozen_object_says_so_and_the_flag_costs_no_space() {
        let obj = ClassObj::new(TypeId(1), ints(&[1]));
        assert!(!obj.is_frozen());
        obj.freeze();
        assert!(obj.is_frozen());
        // Fields can still be read and, for the engine that built it, taken out when it dies.
        assert_eq!(obj.field(0), Some(Value::Int(1)));
        assert_eq!(obj.take_fields().into_vec(), ints(&[1]));
        // The frozen bits live where space was spare: the sizes are what they were before them.
        assert_eq!(std::mem::size_of::<Guard>(), 48);
        // Header (borrow, type, length, three flags) and the inline fields, nothing else.
        #[cfg(target_pointer_width = "64")]
        assert_eq!(
            std::mem::size_of::<ClassObj>(),
            16 + crate::objfields::INLINE * std::mem::size_of::<Value>()
        );
    }

    #[test]
    fn taking_the_fields_marks_an_object_destroyed() {
        let obj = ClassObj::new(TypeId(1), ints(&[1, 2]));
        assert_eq!(obj.take_fields().into_vec(), ints(&[1, 2]));
        assert!(obj.field(0).is_none());
    }

    #[test]
    fn unnamed_place_hold_falls_back_to_the_collection() {
        let guard = Guard::new("list");
        let _place = GuardToken::new(&guard, Hold::Place, None);
        let err = guard.check().unwrap_err();
        assert!(
            err.0
                .starts_with("`the collection` modified while an element is being updated")
        );
    }

    /// `catch_unwind` of `f`, and the message it panicked with.
    fn panic_message(f: impl FnOnce()) -> Option<String> {
        let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).err()?;
        err.downcast_ref::<String>()
            .cloned()
            .or_else(|| err.downcast_ref::<&str>().map(|s| s.to_string()))
    }

    /// The body keeps the `RefCell` protocol: a writer while a reader runs, and the other way
    /// round, is a panic with the same words, and after it the list is as it was and free again.
    #[test]
    fn a_borrowed_list_panics_on_a_conflicting_borrow_and_is_free_afterwards() {
        let list = ListObj::new(ints(&[1, 2]));
        // A write from inside a read.
        let msg = panic_message(|| list.with(|_| drop(list.push(Value::Int(3)))));
        assert_eq!(msg.as_deref(), Some("RefCell already borrowed"));
        // A read from inside a write.
        let msg = panic_message(|| {
            drop(list.update(0, false, |_| drop(list.get(0))));
        });
        assert_eq!(msg.as_deref(), Some("RefCell already mutably borrowed"));
        // A write from inside a write.
        let msg = panic_message(|| {
            drop(list.update(0, false, |_| drop(list.write_back(1, Value::Int(9)))));
        });
        assert_eq!(msg.as_deref(), Some("RefCell already mutably borrowed"));
        // Every leaf write checks too, though it takes no hold of its own: a push into spare room
        // (no growth), a lend and a put-back (`push_plain` and `unlend_at` the same way).
        let roomy = ListObj::new(Vec::with_capacity(8));
        assert!(roomy.push(Value::Int(1)).is_ok());
        let leaf_writes: [(&str, &dyn Fn()); 4] = [
            ("push", &|| drop(roomy.push(Value::Int(2)))),
            ("push_plain", &|| {
                let _ = roomy.push_plain(Value::Int(2));
            }),
            ("lend_at", &|| drop(roomy.lend_at(0))),
            ("unlend_at", &|| drop(roomy.unlend_at(0, Value::Unit))),
        ];
        for (what, write) in leaf_writes {
            let msg = panic_message(|| roomy.with(|_| write()));
            assert_eq!(msg.as_deref(), Some("RefCell already borrowed"), "{what}");
            let msg = panic_message(|| drop(roomy.update(0, false, |_| write())));
            assert_eq!(
                msg.as_deref(),
                Some("RefCell already mutably borrowed"),
                "{what}"
            );
        }
        // And the leaf reads, from inside a write.
        let leaf_reads: [(&str, &dyn Fn()); 3] = [
            ("len", &|| {
                let _ = roomy.len();
            }),
            ("at", &|| drop(roomy.at(0))),
            ("snapshot", &|| drop(roomy.snapshot())),
        ];
        for (what, read) in leaf_reads {
            let msg = panic_message(|| drop(roomy.update(0, false, |_| read())));
            assert_eq!(
                msg.as_deref(),
                Some("RefCell already mutably borrowed"),
                "{what}"
            );
        }
        assert_eq!(roomy.snapshot(), ints(&[1]));
        // A write from inside a read, at an index past the end: the borrow is checked first.
        let msg = panic_message(|| list.with(|_| drop(list.update(9, false, |_| ()))));
        assert_eq!(msg.as_deref(), Some("RefCell already borrowed"));
        // Reads under reads are fine, and the borrows were all given back by the unwinding.
        list.with(|a| list.with(|b| assert_eq!(a.len() + b.len(), 4)));
        assert!(list.push(Value::Int(3)).is_ok());
        assert_eq!(list.snapshot(), ints(&[1, 2, 3]));
        // `forget_plain` of a borrowed list is a refusal, not a panic.
        list.with(|_| assert!(!list.forget_plain()));
        assert_eq!(list.len(), 3);
    }

    /// The same for the fields of an object.
    #[test]
    fn a_borrowed_object_panics_on_a_conflicting_borrow_and_is_free_afterwards() {
        for n in [1, 3] {
            let obj = ClassObj::new(TypeId(1), ints(&(0..n).collect::<Vec<_>>()));
            // Every writer, inside a reader and inside a writer.
            let writers: [(&str, &dyn Fn()); 4] = [
                ("set_field", &|| drop(obj.set_field(0, Value::Int(9)))),
                ("update_field", &|| {
                    let _ = obj.update_field(0, |_| ());
                }),
                ("take_fields", &|| drop(obj.take_fields())),
                // SAFETY: the closure given does nothing, and the call is made while the object
                // is borrowed, so it panics at its first check, before it touches the fields.
                ("release_fields", &|| unsafe { obj.release_fields(|_| ()) }),
            ];
            for (what, write) in writers {
                let msg = panic_message(|| obj.with_fields(|_| write()));
                assert_eq!(msg.as_deref(), Some("RefCell already borrowed"), "{what}");
                let msg = panic_message(|| {
                    let _ = obj.update_field(0, |_| write());
                });
                assert_eq!(
                    msg.as_deref(),
                    Some("RefCell already mutably borrowed"),
                    "{what}"
                );
            }
            // Every reader inside a writer; readers nest.
            let readers: [(&str, &dyn Fn()); 3] = [
                ("field", &|| drop(obj.field(0))),
                ("with_fields", &|| obj.with_fields(|_| ())),
                ("snapshot", &|| drop(obj.snapshot())),
            ];
            for (what, read) in readers {
                let msg = panic_message(|| {
                    let _ = obj.update_field(0, |_| read());
                });
                assert_eq!(
                    msg.as_deref(),
                    Some("RefCell already mutably borrowed"),
                    "{what}"
                );
                obj.with_fields(|_| read());
            }
            let msg = panic_message(|| {
                let _ = obj.update_field(0, |_| drop(obj.field(0)));
            });
            assert_eq!(msg.as_deref(), Some("RefCell already mutably borrowed"));
            let msg = panic_message(|| {
                let _ = obj.update_field(0, |_| drop(obj.take_fields()));
            });
            assert_eq!(msg.as_deref(), Some("RefCell already mutably borrowed"));
            assert_eq!(obj.field(0), Some(Value::Int(0)), "{n} fields");
            assert_eq!(obj.set_field(0, Value::Int(5)), Ok(Value::Int(0)));
            assert_eq!(
                obj.update_field(0, |v| std::mem::replace(v, Value::Int(6))),
                Some(Value::Int(5))
            );
            drop(obj.take_fields());
        }
    }

    /// core-02 of the unsafe audit: in a debug build the closure of `release_fields` runs under
    /// the writer hold, so one that reaches the object it is given the fields of panics instead of
    /// reading them through a second reference; the fields are then still the object's, and its
    /// `Drop` takes them. (A release build takes no hold, and this would be undefined behaviour
    /// there, which is why the test is for debug builds.)
    #[cfg(debug_assertions)]
    #[test]
    fn a_debug_build_holds_the_object_for_release_fields() {
        let held: Rc<str> = Rc::from("kept");
        for n in [1, 3] {
            let obj = ClassObj::new(
                TypeId(1),
                (0..n)
                    .map(|_| Value::Str(Rc::clone(&held)))
                    .collect::<Vec<_>>(),
            );
            // SAFETY: the closure breaks the contract on purpose, by reaching the object. A debug
            // build holds the object for it, so `field` panics at its first check, before it
            // reads the fields, and that panic is what is asserted.
            let msg = panic_message(|| unsafe { obj.release_fields(|_| drop(obj.field(0))) });
            assert_eq!(
                msg.as_deref(),
                Some("RefCell already mutably borrowed"),
                "{n} fields"
            );
            assert_eq!(obj.with_fields(<[Value]>::len), n);
            drop(obj);
            assert_eq!(Rc::strong_count(&held), 1, "{n} fields");
        }
    }

    /// Fields are read and written by index on both sides of the inline cut-off; an index past
    /// the end hands the value back, and a dead object has none.
    #[test]
    fn object_fields_work_inline_and_in_a_block() {
        for n in 0..=INLINE_TEST + 2 {
            let obj = ClassObj::new(TypeId(4), ints(&(0..n as i64).collect::<Vec<_>>()));
            assert_eq!(obj.ty(), TypeId(4));
            for i in 0..n {
                assert_eq!(obj.field(i), Some(Value::Int(i as i64)));
                assert_eq!(
                    obj.set_field(i, Value::Int(-(i as i64))),
                    Ok(Value::Int(i as i64))
                );
            }
            assert_eq!(obj.field(n), None);
            assert_eq!(obj.set_field(n, Value::Int(1)), Err(Value::Int(1)));
            assert_eq!(obj.update_field(n, |_| ()), None);
            assert_eq!(
                obj.snapshot(),
                ints(&(0..n as i64).map(|i| -i).collect::<Vec<_>>())
            );
            obj.with_fields(|f| assert_eq!(f.len(), n));
            assert_eq!(
                obj.take_fields().into_vec(),
                ints(&(0..n as i64).map(|i| -i).collect::<Vec<_>>())
            );
            assert_eq!(obj.field(0), None);
            assert_eq!(obj.snapshot(), Vec::<Value>::new());
        }
    }

    /// An object that dies without a release (a bug the debug build reports, and a panic that
    /// unwinds through one) still drops every field once, inline or in a block.
    #[test]
    fn a_dropped_object_releases_what_it_holds() {
        for n in [1, INLINE_TEST, INLINE_TEST + 1, INLINE_TEST + 3] {
            let held: Rc<str> = Rc::from("held");
            let fields: Vec<Value> = (0..n).map(|_| Value::Str(Rc::clone(&held))).collect();
            let obj = ClassObj::new(TypeId(1), fields);
            assert_eq!(Rc::strong_count(&held), n + 1);
            // Dropped by hand because a drop outside `release` is what is under test.
            let released = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // `take_fields` then drop is the supported way, but a panic unwinding through the
                // object takes the other: simulate it with the debug check silenced by `released`.
                obj.released.set(true);
                drop(obj);
            }));
            assert!(released.is_ok());
            assert_eq!(Rc::strong_count(&held), 1, "{n} fields");
        }
    }

    /// A list grows exactly as a `Vec` does, for every operation that can grow it (the account of
    /// memory sees the same blocks as with a `Vec` in the list): the capacity after each step is
    /// the mirror's, and so is every other result.
    #[test]
    fn a_list_grows_like_a_vec_for_every_operation() {
        fn cap(list: &ListObj) -> usize {
            list.body.cap_for_test()
        }
        let list = ListObj::new(Vec::new());
        let mut mirror: Vec<Value> = Vec::new();
        for i in 0..40i64 {
            assert!(list.push(Value::Int(i)).is_ok());
            mirror.push(Value::Int(i));
            assert_eq!(cap(&list), mirror.capacity(), "push {i}");
        }
        for round in 0..5usize {
            let at = (round * 7) as i64;
            assert!(list.insert(at, Value::Int(-1)).is_ok());
            mirror.insert(at as usize, Value::Int(-1));
            assert_eq!(cap(&list), mirror.capacity());
            let more = ints(&[
                1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20,
            ]);
            assert!(list.extend(more.clone()).is_ok());
            mirror.extend(more);
            assert_eq!(cap(&list), mirror.capacity(), "extend {round}");
            assert_eq!(list.remove(1).ok(), Some(mirror.remove(1)));
            assert_eq!(list.pop().ok().flatten(), mirror.pop());
            assert!(list.reverse().is_ok());
            mirror.reverse();
            assert_eq!(cap(&list), mirror.capacity());
            assert_eq!(list.snapshot(), mirror);
        }
        // `clear` gives the block out with its capacity and leaves none; `replace_all` swaps blocks.
        let before = mirror.capacity();
        let out = list.clear().unwrap();
        assert_eq!((out.capacity(), cap(&list), list.len()), (before, 0, 0));
        let old = list.replace_all(out);
        assert_eq!((old.capacity(), cap(&list)), (0, before));
        assert_eq!(list.len(), mirror.len());
        // `take_all` the same.
        let all = list.take_all();
        assert_eq!(
            (all.len(), all.capacity(), cap(&list)),
            (mirror.len(), before, 0)
        );
    }

    /// The elements of a dropped list are released in order, once, with the list buffer freed;
    /// and `forget_plain` leaves the buffer to be freed with the list.
    #[test]
    fn dropping_a_list_drops_each_element_once() {
        let held: Rc<str> = Rc::from("held");
        let list = ListObj::new((0..9).map(|_| Value::Str(Rc::clone(&held))).collect());
        assert!(list.push(Value::Str(Rc::clone(&held))).is_ok());
        assert_eq!(Rc::strong_count(&held), 11);
        drop(list);
        assert_eq!(Rc::strong_count(&held), 1);
        // A list whose elements were taken out, put back, and cleared along the way.
        let list = ListObj::new(vec![Value::Str(Rc::clone(&held))]);
        let taken = list.take_all();
        assert_eq!(list.len(), 0);
        drop(taken);
        assert!(list.push(Value::Str(Rc::clone(&held))).is_ok());
        drop(list);
        assert_eq!(Rc::strong_count(&held), 1);
    }

    /// The pointer that `buffer` gives out stays good for reads through every change in place of
    /// the held list: an element written, updated or lent and put back (each makes a `&mut`
    /// over the elements, which must not invalidate it: Miri checks this).
    #[test]
    fn the_buffer_pointer_reads_through_writes_in_place() {
        let list = ListObj::new(ints(&[1, 2, 3, 4]));
        let _hold = list.iter_hold();
        let (p, n) = list.buffer();
        assert_eq!(n, 4);
        let read = |i: usize| {
            // SAFETY: `i < 4`, and the list is held, so the buffer is as `buffer` said.
            unsafe { (*p.add(i)).clone() }
        };
        assert_eq!(read(0), Value::Int(1));
        assert_eq!(list.write_back(1, Value::Int(20)).ok(), Some(Value::Int(2)));
        assert_eq!(read(1), Value::Int(20));
        list.update(2, false, |v| *v = Value::Int(30)).unwrap();
        assert_eq!(read(2), Value::Int(30));
        let lent = list.lend_at(3).unwrap();
        assert_eq!(read(3), Value::Unit);
        assert!(list.unlend_at(3, lent).is_ok());
        assert_eq!(read(3), Value::Int(4));
        assert_eq!(read(0), Value::Int(1));
        assert_eq!(list.buffer(), (p, n));
    }
}
