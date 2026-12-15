//! Deep copy, `x.clone()` (DESIGN §5.3).
//!
//! The copy is made with a memo from each reference object visited to its copy, so a
//! substructure that is shared inside the cloned graph is shared in the copy, and a cycle
//! comes out as a cycle. Objects outside the graph are never reached. A weak reference whose
//! target was copied points at the copy; any other weak reference is kept as it is. Strings
//! are immutable, so the copy shares them.

use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};

use crate::heap::{ClassObj, ListObj, MapObj, SetObj};
use crate::hooks::{Overrides, Stop, WALK_BLOCK, WALK_FREE};
use crate::ordered::OrderedMap;
use crate::value::Value;

/// One deep copy in progress.
pub(crate) struct Cloner {
    /// Copies by the address of the original reference object.
    memo: HashMap<usize, Value>,
    /// Copies made for a weak reference that was reached before its target: the object exists
    /// (so the weak reference can point at it) but its fields are filled when the target is
    /// reached through a strong path.
    pending: HashSet<usize>,
    /// Copies made for a weak reference that nothing strong reached in the end (a user `impl
    /// Clone` hid the target, or changed the graph while it was copied): empty, to be released
    /// by the caller ([`Cloner::take_stranded`]).
    stranded: Vec<Value>,
    /// The values `clone_value` was called on from outside: the graph being copied.
    roots: Vec<Value>,
    /// The class objects of the graph (by address), found when a weak reference first needs to
    /// know whether its target is copied; dropped when a root is added.
    inside: Option<HashSet<usize>>,
    depth: usize,
    stack_base: usize,
    budget: usize,
    /// How many values the copy has visited: a value that shares its parts is cheap to build
    /// and, copied as a tree, as big as the tree, so the copy reports them to
    /// [`Overrides::visited`] in blocks (the engine charges them).
    visits: u64,
    /// How many of them the caller has charged already (the elements of a collection that
    /// `clone()` was called on).
    prepaid: u64,
}

impl Cloner {
    /// A cloner that gives up (rather than overflow the native stack) once the recursion has
    /// used `budget` bytes below `stack_base`.
    #[doc(hidden)]
    pub fn new(stack_base: usize, budget: usize) -> Self {
        Cloner {
            memo: HashMap::new(),
            pending: HashSet::new(),
            stranded: Vec::new(),
            roots: Vec::new(),
            inside: None,
            depth: 0,
            stack_base,
            budget,
            visits: 0,
            prepaid: 0,
        }
    }

    /// The first `n` values visited were charged by the caller.
    pub(crate) fn prepaid(&mut self, n: u64) {
        self.prepaid = n;
    }

    /// Reports the values visited that no block covered (a copy of up to [`WALK_FREE`] more
    /// than was prepaid is not charged).
    pub(crate) fn finish(&self, ov: &mut dyn Overrides) -> Result<(), Stop> {
        let rest = self.visits.saturating_sub(self.prepaid) % u64::from(WALK_BLOCK);
        if rest > u64::from(WALK_FREE) {
            ov.visited(rest as u32)?;
        }
        Ok(())
    }

    /// The objects made so far, to be taken apart when the copy is abandoned.
    pub(crate) fn into_copies(self) -> Vec<Value> {
        self.memo.into_values().collect()
    }

    pub(crate) fn clone_value(&mut self, v: &Value, ov: &mut dyn Overrides) -> Result<Value, Stop> {
        if self.depth == 0 {
            self.roots.push(v.clone());
            self.inside = None;
        }
        self.depth += 1;
        let copy = self.clone_inner(v, ov);
        self.depth -= 1;
        if self.depth == 0 {
            self.strand_pending();
        }
        copy
    }

    /// The weak targets that no strong path reached: their copies leave the memo and wait for
    /// the caller to release them.
    fn strand_pending(&mut self) {
        for key in std::mem::take(&mut self.pending) {
            if let Some(copy) = self.memo.remove(&key) {
                self.stranded.push(copy);
            }
        }
    }

    /// The empty copies that [`Cloner::clone_value`] made for weak references and left unfilled.
    pub(crate) fn take_stranded(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.stranded)
    }

    fn fill_object(
        &mut self,
        src: &Rc<ClassObj>,
        copy: &Rc<ClassObj>,
        ov: &mut dyn Overrides,
    ) -> Result<(), Stop> {
        for (i, field) in src.snapshot().iter().enumerate() {
            let new = self.clone_inner(field, ov)?;
            let _ = copy.set_field(i, new);
        }
        Ok(())
    }

    fn clone_inner(&mut self, v: &Value, ov: &mut dyn Overrides) -> Result<Value, Stop> {
        if crate::stack_position().abs_diff(self.stack_base) > self.budget {
            return Err(Stop::TooDeep);
        }
        self.visits += 1;
        if self.visits > self.prepaid
            && (self.visits - self.prepaid).is_multiple_of(u64::from(WALK_BLOCK))
        {
            ov.visited(WALK_BLOCK)?;
        }
        if matches!(v, Value::Struct(_) | Value::Enum(_) | Value::Obj(_))
            && let Some(answer) = ov.clone_value(v)
        {
            return answer;
        }
        Ok(match v {
            Value::Unit
            | Value::Bool(_)
            | Value::Int(_)
            | Value::U64(_)
            | Value::Ptr(_)
            | Value::Float(_)
            | Value::F32(_)
            | Value::Char(_)
            | Value::Str(_)
            | Value::Bytes(_)
            | Value::Fn(..)
            | Value::Closure(_)
            | Value::Cell(_)
            | Value::Range(_)
            | Value::Iter(_)
            // There is one host object, however many references name it.
            | Value::Host(_) => v.clone(),
            Value::ByteBuf(b) => Value::ByteBuf(Rc::new(std::cell::RefCell::new(b.borrow().clone()))),
            Value::Struct(s) => Value::strukt(s.ty, self.clone_fields(&s.fields, ov)?),
            Value::Tuple(items) => Value::tuple(self.clone_all(items, ov)?),
            Value::Enum(e) => Value::variant(e.ty, e.variant, self.clone_fields(&e.payload, ov)?),
            Value::SomeObj(_) => return self.clone_value(&v.unsugar(), ov),
            Value::Weak(w) => self.clone_weak(w, ov),
            Value::Dyn(d) => Value::Dyn(Rc::new(crate::value::DynVal {
                impl_id: d.impl_id,
                val: self.clone_value(&d.val, ov)?,
            })),
            Value::Obj(src) => {
                if src.ty() == colibri_check::types::TASK_TYPE {
                    return Err(Stop::Task);
                }
                // A channel handle is one object however many names it has: a clone is the same
                // handle (the channel is shared by every thread that holds it anyway).
                if src.ty() == colibri_check::types::CHANNEL_TYPE
                    || src.ty() == colibri_check::types::SHARED_TYPE
                    || src.ty() == colibri_check::types::MUTEX_TYPE
                {
                    return Ok(v.clone());
                }
                let key = Rc::as_ptr(src) as usize;
                let copy = match self.memo.get(&key) {
                    Some(done) if !self.pending.contains(&key) => return Ok(done.clone()),
                    // Made for a weak reference that came first: now it gets its contents.
                    Some(Value::Obj(shell)) => {
                        let shell = Rc::clone(shell);
                        self.pending.remove(&key);
                        shell
                    }
                    _ => {
                        let n = src.snapshot().len();
                        let copy = ClassObj::new(src.ty(), crate::value::ObjFields::from_elem(Value::Unit, n));
                        self.memo.insert(key, Value::Obj(Rc::clone(&copy)));
                        copy
                    }
                };
                self.fill_object(src, &copy, ov)?;
                Value::Obj(copy)
            }
            Value::List(src) => {
                let key = Rc::as_ptr(src) as usize;
                if let Some(done) = self.memo.get(&key) {
                    return Ok(done.clone());
                }
                let copy = ListObj::new(Vec::new());
                self.memo.insert(key, Value::List(Rc::clone(&copy)));
                for item in src.snapshot() {
                    let new = self.clone_value(&item, ov)?;
                    let _ = copy.push(new);
                }
                Value::List(copy)
            }
            Value::Map(src) => {
                let key = Rc::as_ptr(src) as usize;
                if let Some(done) = self.memo.get(&key) {
                    return Ok(done.clone());
                }
                let copy = MapObj::new(OrderedMap::new());
                self.memo.insert(key, Value::Map(Rc::clone(&copy)));
                for (k, v) in src.snapshot() {
                    let (k, v) = (self.clone_value(&k, ov)?, self.clone_value(&v, ov)?);
                    let _ = copy.insert(k, v);
                }
                Value::Map(copy)
            }
            Value::Set(src) => {
                let key = Rc::as_ptr(src) as usize;
                if let Some(done) = self.memo.get(&key) {
                    return Ok(done.clone());
                }
                let copy = SetObj::new(OrderedMap::new());
                self.memo.insert(key, Value::Set(Rc::clone(&copy)));
                for item in src.snapshot() {
                    let new = self.clone_value(&item, ov)?;
                    let _ = copy.add(new);
                }
                Value::Set(copy)
            }
            // The elements are copied, and the copy is not frozen. A buffer reached twice in the
            // graph is copied once, so the copy shares it as the original does.
            // A handle is shared, not copied: the clone names the same cell (it is how the audio
            // side, or a thread, gets the same atomic).
            Value::Sync(h) => Value::Sync(Rc::clone(h)),
            Value::Buf(src) => {
                let key = Rc::as_ptr(src) as usize;
                if let Some(done) = self.memo.get(&key) {
                    return Ok(done.clone());
                }
                let bytes = src.byte_len();
                ov.reserve(bytes)?;
                let steps = crate::builtin::bytes_steps(bytes);
                if steps > 0 {
                    ov.visited(u32::try_from(steps).unwrap_or(u32::MAX))?;
                }
                let copy = Value::Buf(src.duplicate());
                self.memo.insert(key, copy.clone());
                copy
            }
        })
    }

    fn clone_all(&mut self, items: &[Value], ov: &mut dyn Overrides) -> Result<Vec<Value>, Stop> {
        items.iter().map(|v| self.clone_value(v, ov)).collect()
    }

    /// [`Cloner::clone_all`] into inline storage of exactly the needed capacity.
    fn clone_fields<A: crate::value::Array<Item = Value>>(
        &mut self,
        items: &[Value],
        ov: &mut dyn Overrides,
    ) -> Result<crate::value::SmallVec<A>, Stop> {
        let mut out = crate::value::SmallVec::with_capacity(items.len());
        for v in items {
            out.push(self.clone_value(v, ov)?);
        }
        Ok(out)
    }

    /// A weak reference follows its target into the copy when the target is part of the copied
    /// graph, whether it was copied already or not yet: in the second case the copy is made now,
    /// empty, and filled when a strong path reaches the target. A target outside the graph is
    /// kept as it is.
    fn clone_weak(&mut self, w: &Weak<ClassObj>, ov: &mut dyn Overrides) -> Value {
        let key = w.as_ptr() as usize;
        if let Some(Value::Obj(copy)) = self.memo.get(&key) {
            return Value::Weak(Rc::downgrade(copy));
        }
        let Some(target) = w.upgrade() else {
            return Value::Weak(w.clone());
        };
        if !self.in_graph(key, ov) {
            return Value::Weak(w.clone());
        }
        let n = target.snapshot().len();
        let shell = ClassObj::new(
            target.ty(),
            crate::value::ObjFields::from_elem(Value::Unit, n),
        );
        self.memo.insert(key, Value::Obj(Rc::clone(&shell)));
        self.pending.insert(key);
        Value::Weak(Rc::downgrade(&shell))
    }

    /// Whether the class object at `key` is reached by strong references from what is being
    /// copied. The walk is made once, the first time a weak reference needs the answer.
    fn in_graph(&mut self, key: usize, ov: &mut dyn Overrides) -> bool {
        if self.inside.is_none() {
            let mut seen = HashSet::new();
            let mut seen_other = HashSet::new();
            let mut work: Vec<Value> = self.roots.clone();
            while let Some(v) = work.pop() {
                // What a user `impl Clone` makes the copy of is not copied by this walk's rules:
                // nothing under it counts as part of the graph.
                if matches!(v, Value::Struct(_) | Value::Enum(_) | Value::Obj(_))
                    && ov.has_clone(&v)
                {
                    continue;
                }
                match &v {
                    Value::Struct(s) => work.extend(s.fields.iter().cloned()),
                    Value::Tuple(items) => work.extend(items.iter().cloned()),
                    Value::Enum(e) => work.extend(e.payload.iter().cloned()),
                    Value::SomeObj(_) => work.push(v.unsugar().into_owned()),
                    Value::Dyn(d) => work.push(d.val.clone()),
                    Value::Obj(o) => {
                        let ty = o.ty();
                        if ty == colibri_check::types::TASK_TYPE
                            || ty == colibri_check::types::CHANNEL_TYPE
                            || ty == colibri_check::types::SHARED_TYPE
                            || ty == colibri_check::types::MUTEX_TYPE
                        {
                            continue;
                        }
                        if seen.insert(Rc::as_ptr(o) as usize) {
                            work.extend(o.snapshot());
                        }
                    }
                    Value::List(l) if seen_other.insert(Rc::as_ptr(l) as usize) => {
                        work.extend(l.snapshot());
                    }
                    Value::Map(m) if seen_other.insert(Rc::as_ptr(m) as usize) => {
                        for (k, v) in m.snapshot() {
                            work.push(k);
                            work.push(v);
                        }
                    }
                    Value::Set(s) if seen_other.insert(Rc::as_ptr(s) as usize) => {
                        work.extend(s.snapshot());
                    }
                    _ => {}
                }
            }
            self.inside = Some(seen);
        }
        self.inside.as_ref().is_some_and(|s| s.contains(&key))
    }
}
