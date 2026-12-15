//! Private frozen deep copies for `activate` (real-time design 8.3, leaf rule (b), rev 5c V3).
//!
//! A processor graph that the audio thread runs on may not share a frozen object (a `const`
//! aggregate, a `Shared` copy) with the Vm: the Vm writes header words of it (a frozen list's
//! `Guard.iterations` is the word every iteration on the main thread increments and decrements),
//! and compiled code reads the same words. So `activate` gives the graph its own frozen copies.
//!
//! [`FrozenCopier`] makes them. It is a structural routine over the nodes the walk allows
//! (class objects, lists, interface values, `Option` of a class object, and the leaves that may be
//! shared: scalars, strings, bytes, `Sync` handles) and **runs no user code**: it never goes
//! through `Overrides::clone_value`, which Colibri's own deep copy consults for struct, enum and
//! object values and which would run a user `impl Clone` inside the Vm after `quiesce`, where it
//! could stash a reference to a copy. Everything it uses is plain data access (`snapshot`,
//! `set_field`, `write_back`), and its only allocations are the copies.
//!
//! One memo (source object to copy) serves a whole activation, so aliasing is kept: two fields
//! that held the same `const` list hold the same copy. Each copy's frozen state is set by the
//! routine: a list's guard becomes `FROZEN | 1` (what `Guard::freeze` gives), an object's frozen
//! byte is set. Any other kind of node is refused with the path from the copied root; a `Buffer`
//! is refused separately, as it has no frozen copy in phase 1.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use colibri_check::types::{OPTION_TYPE, TypeId, VARIANT_NONE, VARIANT_SOME};

use crate::heap::{ClassObj, ListObj};
use crate::value::{DynVal, Value};

/// One step from a node to a child: the field `index` of an object of class `.0`, or the element
/// `index` of a list. The caller turns the class into field names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Field(TypeId, usize),
    Index(usize),
}

/// What the copy routine refuses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    /// A `Buffer` under a frozen root: it has no frozen copy in phase 1.
    Buffer,
    /// Any other kind of value that the graph does not allow, by name (`closure`, `map`, `set`,
    /// `struct value`, `tuple value`, `enum value`, `host object`, `weak reference`, ...).
    Kind(&'static str),
}

/// A refusal and where it was met, from the root that was being copied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyError {
    pub path: Vec<Step>,
    pub refused: Refused,
}

/// A source node whose children are still to be copied.
struct Work {
    src: Value,
    dst: Value,
    /// Index into `trail` of this node's own step record.
    trail: usize,
}

/// The copy routine and its memo. See the module documentation.
#[derive(Default)]
pub struct FrozenCopier {
    /// Source address to the index of its copy in `copies` (a class object, a list or an
    /// interface value). An index, not a second reference: a copy has exactly one owner here.
    memo: HashMap<usize, usize>,
    /// The addresses of every copy made: a value that is one of these is not copied again.
    made: HashSet<usize>,
    /// The copies, in the order they were made. The instance holds these (one strong reference
    /// each) until `deactivate`.
    copies: Vec<Value>,
}

fn addr<T: ?Sized>(rc: &Rc<T>) -> usize {
    Rc::as_ptr(rc).cast::<()>() as usize
}

/// The name of a value that is not allowed as a node of the graph.
fn refused_kind(v: &Value) -> Refused {
    Refused::Kind(match v {
        Value::Buf(_) => return Refused::Buffer,
        Value::Struct(_) => "struct value",
        Value::Tuple(_) => "tuple value",
        Value::Enum(_) => "enum value",
        Value::Map(_) => "map",
        Value::Set(_) => "set",
        Value::Closure(_) => "closure",
        Value::Host(_) => "host object",
        Value::Weak(_) => "weak reference",
        Value::Iter(_) => "iterator",
        Value::Fn(..) => "function value",
        Value::Range(_) => "range",
        Value::Cell(_) | Value::ByteBuf(_) => "internal value",
        // The allowed kinds never get here.
        _ => "value",
    })
}

impl FrozenCopier {
    pub fn new() -> FrozenCopier {
        FrozenCopier::default()
    }

    /// Whether `v` is (a reference to) one of the copies this routine made.
    pub fn is_copy(&self, v: &Value) -> bool {
        match v {
            Value::Obj(o) | Value::SomeObj(o) => self.made.contains(&addr(o)),
            Value::List(l) => self.made.contains(&addr(l)),
            Value::Dyn(d) => self.made.contains(&addr(d)),
            _ => false,
        }
    }

    /// The copies made so far, in the order they were made: one per distinct object, list or
    /// interface value.
    pub fn copies(&self) -> &[Value] {
        &self.copies
    }

    /// Gives the copies up (the instance's owning vector).
    pub fn into_copies(self) -> Vec<Value> {
        self.copies
    }

    /// Takes every copy apart without running anything, after an `activate` that failed: a class
    /// object may not just be dropped (its destructor asserts that it was released), and a copy
    /// has not been seen by any program, so nothing needs to run for it.
    pub fn abandon(self) {
        for v in &self.copies {
            if let Value::Obj(o) = v {
                o.discard();
            }
        }
    }

    /// A deep, frozen copy of `src` (the whole of what it reaches), or the first thing that
    /// cannot be copied. A scalar, a string, a `Sync` handle and `none` are their own copy.
    pub fn copy(&mut self, src: &Value) -> Result<Value, CopyError> {
        // `trail[i]` is where node `i` hangs: its parent's trail index and the step to it.
        let mut trail: Vec<(Option<usize>, Option<Step>)> = Vec::new();
        let mut work: Vec<Work> = Vec::new();
        let first_new = self.copies.len();
        let top = match self.shell(src, &mut work, &mut trail, None, None) {
            Ok(v) => v,
            Err(refused) => {
                return Err(CopyError {
                    path: Vec::new(),
                    refused,
                });
            }
        };
        while let Some(w) = work.pop() {
            let children = match &w.src {
                Value::Obj(o) => o.snapshot(),
                Value::List(l) => l.snapshot(),
                _ => Vec::new(),
            };
            for (i, child) in children.iter().enumerate() {
                let step = match &w.src {
                    Value::Obj(o) => Step::Field(o.ty(), i),
                    _ => Step::Index(i),
                };
                let made = match self.shell(child, &mut work, &mut trail, Some(w.trail), Some(step))
                {
                    Ok(v) => v,
                    Err(refused) => {
                        let mut path = vec![step];
                        let mut at = w.trail;
                        loop {
                            let (parent, s) = trail[at];
                            if let Some(s) = s {
                                path.push(s);
                            }
                            match parent {
                                Some(p) => at = p,
                                None => break,
                            }
                        }
                        path.reverse();
                        return Err(CopyError { path, refused });
                    }
                };
                match &w.dst {
                    Value::Obj(o) => {
                        // A fresh object that nothing else holds: no borrow can be active.
                        let _ = o.set_field(i, made);
                    }
                    Value::List(l) => {
                        let _ = l.write_back(i as i64, made);
                    }
                    _ => {}
                }
            }
        }
        // Every copy this call made is complete: freeze them. (A list built from a shell is
        // frozen last, so that filling it was an ordinary write.)
        for v in &self.copies[first_new..] {
            match v {
                Value::Obj(o) => o.freeze(),
                Value::List(l) => l.freeze(),
                _ => {}
            }
        }
        Ok(top)
    }

    /// The copy of one value, as a node that is still to be filled when it is an object or a
    /// list (the work item says so); a leaf is its own copy; a node that was copied already
    /// comes from the memo.
    fn shell(
        &mut self,
        v: &Value,
        work: &mut Vec<Work>,
        trail: &mut Vec<(Option<usize>, Option<Step>)>,
        parent: Option<usize>,
        step: Option<Step>,
    ) -> Result<Value, Refused> {
        match v {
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
            | Value::Sync(_) => Ok(v.clone()),
            Value::Obj(o) | Value::SomeObj(o) => {
                let copy = self.object(o, work, trail, parent, step);
                Ok(if matches!(v, Value::SomeObj(_)) {
                    match copy {
                        Value::Obj(c) => Value::SomeObj(c),
                        other => other,
                    }
                } else {
                    copy
                })
            }
            Value::List(l) => {
                if let Some(&i) = self.memo.get(&addr(l)) {
                    return Ok(self.copies[i].clone());
                }
                let n = l.len();
                let copy = Value::List(ListObj::new(vec![Value::Unit; n]));
                self.record(addr(l), copy.clone());
                trail.push((parent, step));
                work.push(Work {
                    src: v.clone(),
                    dst: copy.clone(),
                    trail: trail.len() - 1,
                });
                Ok(copy)
            }
            Value::Dyn(d) => {
                if let Some(&i) = self.memo.get(&addr(d)) {
                    return Ok(self.copies[i].clone());
                }
                // The wrapper is immutable and holds the object that implements the interface.
                let Value::Obj(inner) = &d.val else {
                    return Err(refused_kind(&d.val));
                };
                let val = self.object(inner, work, trail, parent, step);
                let copy = Value::Dyn(Rc::new(DynVal {
                    impl_id: d.impl_id,
                    val,
                }));
                self.record(addr(d), copy.clone());
                Ok(copy)
            }
            Value::Enum(e) if e.ty == OPTION_TYPE && e.variant == VARIANT_NONE => Ok(v.clone()),
            // The boxed `some(obj)`: the copy is the unboxed form (design 7.4.6).
            Value::Enum(e)
                if e.ty == OPTION_TYPE
                    && e.variant == VARIANT_SOME
                    && matches!(e.payload.as_slice(), [Value::Obj(_) | Value::SomeObj(_)]) =>
            {
                let (Value::Obj(o) | Value::SomeObj(o)) = &e.payload[0] else {
                    return Err(refused_kind(v));
                };
                match self.object(o, work, trail, parent, step) {
                    Value::Obj(c) => Ok(Value::SomeObj(c)),
                    other => Ok(other),
                }
            }
            Value::Enum(e) if e.ty == OPTION_TYPE => {
                Err(Refused::Kind("option of a non-class payload"))
            }
            other => Err(refused_kind(other)),
        }
    }

    /// The copy of a class object: from the memo, or a new object with its fields to be filled.
    fn object(
        &mut self,
        o: &Rc<ClassObj>,
        work: &mut Vec<Work>,
        trail: &mut Vec<(Option<usize>, Option<Step>)>,
        parent: Option<usize>,
        step: Option<Step>,
    ) -> Value {
        if let Some(&i) = self.memo.get(&addr(o)) {
            return self.copies[i].clone();
        }
        let copy = Value::Obj(ClassObj::new(o.ty(), vec![Value::Unit; o.field_count()]));
        self.record(addr(o), copy.clone());
        trail.push((parent, step));
        work.push(Work {
            src: Value::Obj(Rc::clone(o)),
            dst: copy.clone(),
            trail: trail.len() - 1,
        });
        copy
    }

    fn record(&mut self, src: usize, copy: Value) {
        let made = match &copy {
            Value::Obj(o) => addr(o),
            Value::List(l) => addr(l),
            Value::Dyn(d) => addr(d),
            _ => return,
        };
        self.made.insert(made);
        self.memo.insert(src, self.copies.len());
        self.copies.push(copy);
    }
}

#[cfg(test)]
mod tests {
    use colibri_check::types::{OPTION_TYPE, VARIANT_NONE};

    use super::*;
    use crate::buf::{BufObj, ElemKind};

    const CLASS: TypeId = TypeId(40);

    fn obj(fields: Vec<Value>) -> Value {
        Value::Obj(ClassObj::new(CLASS, fields))
    }

    fn as_obj(v: &Value) -> &Rc<ClassObj> {
        match v {
            Value::Obj(o) | Value::SomeObj(o) => o,
            other => panic!("{other:?}"),
        }
    }

    fn as_list(v: &Value) -> &Rc<ListObj> {
        match v {
            Value::List(l) => l,
            other => panic!("{other:?}"),
        }
    }

    /// Objects may only die through the engine's `release`; these have no program, so they are
    /// taken apart the way the copier's own `abandon` does it.
    fn dispose(c: FrozenCopier, sources: &[&Value]) {
        c.abandon();
        for s in sources {
            if let Value::Obj(o) = s {
                o.discard();
            }
        }
    }

    #[test]
    fn a_copy_is_deep_frozen_and_alias_preserving() {
        let shared = Value::list(vec![Value::Int(1), Value::Int(2)]);
        let inner = obj(vec![Value::Float(1.5)]);
        let src = obj(vec![
            shared.clone(),
            shared.clone(),
            inner.clone(),
            Value::Str("s".into()),
        ]);
        let mut c = FrozenCopier::new();
        let copy = c.copy(&src).expect("copies");
        let (c0, c1, c2) = {
            let f = as_obj(&copy).snapshot();
            (f[0].clone(), f[1].clone(), f[2].clone())
        };
        assert!(
            Rc::ptr_eq(as_list(&c0), as_list(&c1)),
            "one copy per source object"
        );
        assert!(!Rc::ptr_eq(as_list(&c0), as_list(&shared)));
        assert_eq!(as_list(&c0).snapshot(), as_list(&shared).snapshot());
        assert!(as_obj(&copy).is_frozen() && as_obj(&c2).is_frozen());
        assert_eq!(as_list(&c0).guard().words(), ((1 << 31) | 1, 0));
        // The source stays as it was: not frozen, not shared.
        assert!(!as_obj(&src).is_frozen() && !as_list(&shared).guard().is_frozen());
        assert_eq!(
            c.copies().len(),
            3,
            "the object, the list and the inner object"
        );
        assert!(c.is_copy(&copy) && c.is_copy(&c0) && !c.is_copy(&src));
        // A second copy of the same source is the same copy, and a leaf is its own copy.
        let again = c.copy(&inner).expect("copies");
        assert!(Rc::ptr_eq(as_obj(&again), as_obj(&c2)));
        assert_eq!(c.copy(&Value::Float(2.0)).unwrap(), Value::Float(2.0));
        drop((copy, c0, c1, c2, again));
        dispose(c, &[&src, &inner]);
    }

    #[test]
    fn a_cycle_is_copied_as_a_cycle() {
        let a = obj(vec![Value::Unit]);
        as_obj(&a).set_field(0, a.clone()).unwrap();
        let mut c = FrozenCopier::new();
        let copy = c.copy(&a).expect("copies");
        let f = as_obj(&copy).field(0).unwrap();
        assert!(
            Rc::ptr_eq(as_obj(&f), as_obj(&copy)),
            "the copy points at itself"
        );
        assert!(!Rc::ptr_eq(as_obj(&copy), as_obj(&a)));
        drop((copy, f));
        c.abandon();
        as_obj(&a).discard();
    }

    #[test]
    fn a_boxed_option_of_an_object_is_copied_unboxed_and_none_is_shared() {
        let payload = obj(vec![Value::Int(3)]);
        let boxed = Value::option(Some(payload.clone()));
        let none = Value::option(None);
        let src = obj(vec![boxed, none.clone()]);
        let mut c = FrozenCopier::new();
        let copy = c.copy(&src).expect("copies");
        let f = as_obj(&copy).snapshot();
        assert!(
            matches!(&f[0], Value::SomeObj(o) if o.is_frozen() && !Rc::ptr_eq(o, as_obj(&payload)))
        );
        assert!(
            matches!(&f[1], Value::Enum(e) if e.ty == OPTION_TYPE && e.variant == VARIANT_NONE)
        );
        drop((copy, f));
        dispose(c, &[&src, &payload]);
    }

    #[test]
    fn what_the_graph_does_not_allow_is_refused_with_the_path() {
        let cases: Vec<(&str, Value, Refused)> = vec![
            (
                "map",
                Value::Map(crate::heap::MapObj::new(Default::default())),
                Refused::Kind("map"),
            ),
            (
                "set",
                Value::Set(crate::heap::SetObj::new(Default::default())),
                Refused::Kind("set"),
            ),
            (
                "tuple",
                Value::Tuple(Rc::new(crate::value::TupleVal(Box::new([])))),
                Refused::Kind("tuple value"),
            ),
            (
                "weak",
                Value::Weak(std::rc::Weak::new()),
                Refused::Kind("weak reference"),
            ),
            (
                "buffer",
                Value::Buf(BufObj::zeroed(ElemKind::F64, 2).unwrap()),
                Refused::Buffer,
            ),
            (
                "option of a scalar",
                Value::option(Some(Value::Int(1))),
                Refused::Kind("option of a non-class payload"),
            ),
        ];
        for (what, bad, want) in cases {
            let inner = Value::list(vec![Value::Int(0), bad]);
            let src = obj(vec![Value::Int(1), inner]);
            let mut c = FrozenCopier::new();
            let e = c.copy(&src).expect_err(what);
            assert_eq!(e.refused, want, "{what}");
            assert_eq!(
                e.path,
                vec![Step::Field(CLASS, 1), Step::Index(1)],
                "{what}"
            );
            dispose(c, &[&src]);
        }
    }
}
