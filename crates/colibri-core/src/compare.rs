//! The structural `Eq` and `Ord` every struct, enum and tuple derives (DESIGN §7.4).

use std::cell::Cell;
use std::cmp::Ordering;
use std::rc::{Rc, Weak};

use crate::hooks::{Overrides, Plain, Stop, WALK_BLOCK, WALK_FREE};
use crate::value::Value;

/// Values nested deeper than this are not compared (the answer would need a deeper Rust
/// recursion than is safe); the caller turns it into a panic.
const MAX_DEPTH: u32 = 2_000;

/// How much of the native stack one comparison may use when its caller names no budget
/// ([`values_equal`], [`values_cmp`]). An optimised build reaches [`MAX_DEPTH`] long before
/// this; an unoptimised one has frames several times larger and would otherwise overflow a
/// thread with a 2 MiB stack.
const STACK_BUDGET: usize = 1 << 20;

/// How many nodes a comparison with no engine ([`values_equal`]: the lookup of a `Map` or `Set`
/// key, a constant pattern) visits before it gives up. Values that share their parts are cheap
/// to build and expensive to walk, and nothing here can charge the budget for the walk.
const PLAIN_NODES: u64 = 1 << 20;

/// Where a comparison has to give up to stay on the native stack: once the recursion is
/// `budget` bytes away from `base`.
#[doc(hidden)]
pub struct Guard {
    base: usize,
    budget: usize,
    /// How many nodes this comparison has visited.
    visits: Cell<u64>,
    /// The comparison gives up after this many nodes (a comparison of keys, which has no
    /// engine to charge, is bounded this way). Lookups of `Map` and `Set` keys made inside the
    /// walk lower it by the nodes they visited.
    cap: Cell<u64>,
}

impl Guard {
    /// A guard measuring from `base` (a [`crate::stack_position`]).
    #[doc(hidden)]
    pub fn new(base: usize, budget: usize) -> Self {
        Guard {
            base,
            budget,
            visits: Cell::new(0),
            cap: Cell::new(u64::MAX),
        }
    }

    /// A guard measuring from here, with the default budget, for a comparison that has no
    /// engine to charge: it gives up after [`PLAIN_NODES`] nodes.
    fn here() -> Self {
        Guard {
            cap: Cell::new(PLAIN_NODES),
            ..Guard::new(crate::stack_position(), STACK_BUDGET)
        }
    }

    /// Counts a visited node; whether the recursion `depth` levels in has to stop.
    #[inline]
    fn spent(&self, depth: u32) -> bool {
        let n = self.visits.get() + 1;
        self.visits.set(n);
        depth > MAX_DEPTH
            || n > self.cap.get()
            || crate::stack_position().abs_diff(self.base) > self.budget
    }

    /// Counts the nodes that a lookup of a key made inside this walk visited (`Map` and `Set`
    /// equality look their keys up, with no engine): they are reported to `ov` and count toward
    /// the cap.
    fn nested_lookup(&self, before: u64, ov: &mut dyn Overrides) -> Result<(), Stop> {
        let nodes = lookup_nodes().saturating_sub(before);
        if nodes == 0 {
            return Ok(());
        }
        // Charged here: the evaluator must not charge them again.
        LOOKUP_NODES.set(before);
        let cap = self.cap.get().saturating_sub(nodes);
        self.cap.set(cap);
        if self.visits.get() > cap {
            return Err(Stop::TooDeep);
        }
        ov.visited(u32::try_from(nodes).unwrap_or(u32::MAX))
    }

    /// Whether a block of nodes has been visited since the last report.
    #[inline]
    fn block_done(&self) -> bool {
        self.visits.get() & u64::from(WALK_BLOCK - 1) == 0
    }

    /// Reports the nodes of a finished walk that no block covered.
    fn finish(&self, ov: &mut dyn Overrides) -> Result<(), Stop> {
        let rest = (self.visits.get() & u64::from(WALK_BLOCK - 1)) as u32;
        if rest > WALK_FREE {
            ov.visited(rest)?;
        }
        Ok(())
    }
}

/// A comparison gave up because the values nest too deeply.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TooDeep;

thread_local! {
    /// Set when a comparison that has no way to report an error gave up: the lookup of a
    /// `Map` or `Set` key, a constant pattern. The evaluator checks it around every expression
    /// and panics, so the stand-in answer is never used.
    static GAVE_UP: Cell<bool> = const { Cell::new(false) };
    /// How many nodes the lookups of keys on this thread have visited and nothing has charged
    /// yet. A walk that looks keys up (`Map` and `Set` equality) charges its own and takes them
    /// out again; the evaluator charges the rest to the budget after each instruction that may
    /// look a key up ([`take_lookup_nodes`]).
    static LOOKUP_NODES: Cell<u64> = const { Cell::new(0) };
}

/// One lookup of a `Map` or `Set` key: the comparisons with every stored key it meets share
/// one allowance of [`PLAIN_NODES`] nodes, so keys that hash alike cannot multiply the work of
/// a lookup that nothing charges. When the allowance is used up, the answer is "not equal" and
/// [`take_gave_up`] says so (the evaluator panics: the values nest too deeply to compare).
pub(crate) struct KeyLookup {
    guard: Guard,
}

impl KeyLookup {
    #[inline]
    pub(crate) fn new() -> Self {
        KeyLookup {
            guard: Guard::here(),
        }
    }

    /// Whether the stored key `stored` equals the key looked up, `key`.
    #[inline]
    pub(crate) fn equal(&self, stored: &Value, key: &Value) -> bool {
        match (stored, key) {
            (Value::Int(x), Value::Int(y)) => return x == y,
            (Value::Str(x), Value::Str(y)) => return x == y,
            _ => {}
        }
        equal(stored, key, 0, &self.guard, &mut Plain).unwrap_or_else(|_| {
            GAVE_UP.set(true);
            false
        })
    }
}

impl KeyLookup {
    /// The lookup is over: its nodes are added to [`LOOKUP_NODES`] (a lookup of up to
    /// [`WALK_FREE`] nodes is free, as other walks are).
    #[inline]
    pub(crate) fn done(self) {
        let n = self.guard.visits.get();
        if n > u64::from(WALK_FREE) {
            LOOKUP_NODES.set(LOOKUP_NODES.get().saturating_add(n));
        }
    }
}

/// [`LOOKUP_NODES`] now.
#[inline]
fn lookup_nodes() -> u64 {
    LOOKUP_NODES.get()
}

/// The nodes that key lookups have visited since the last call, and nobody has charged; asking
/// clears them. The evaluator charges them as steps, so that a budget or a cancel is seen
/// during a run of lookups of large keys, as it is during any other loop.
#[inline]
#[doc(hidden)]
pub fn take_lookup_nodes() -> usize {
    let n = LOOKUP_NODES.get();
    if n == 0 {
        return 0;
    }
    LOOKUP_NODES.set(0);
    usize::try_from(n).unwrap_or(usize::MAX)
}

/// [`values_equal`] for callers that cannot report an error: when the comparison gives up the
/// answer is `false` and [`take_gave_up`] says so until the evaluator has turned it into a panic.
#[inline]
#[doc(hidden)]
pub fn equal_or_give_up(a: &Value, b: &Value) -> bool {
    // Integers and strings, the commonest keys, are equal as they are written: no user `Eq`
    // can apply and no nesting can be too deep.
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => return x == y,
        (Value::Str(x), Value::Str(y)) => return x == y,
        _ => {}
    }
    values_equal(a, b).unwrap_or_else(|TooDeep| {
        GAVE_UP.set(true);
        false
    })
}

/// Whether a comparison gave up since the last call; asking clears it.
#[inline]
#[doc(hidden)]
pub fn take_gave_up() -> bool {
    GAVE_UP.get() && GAVE_UP.replace(false)
}

/// Structural equality. Floats compare as IEEE numbers, so a value containing `nan` is not
/// equal to itself, exactly as `nan == nan` is false.
#[inline]
pub(crate) fn values_equal(a: &Value, b: &Value) -> Result<bool, TooDeep> {
    equal(a, b, 0, &Guard::here(), &mut Plain).map_err(|_| TooDeep)
}

/// Equality that consults `ov` first for every user-defined value (a user `impl Eq`).
pub(crate) fn equal_with(
    a: &Value,
    b: &Value,
    guard: &Guard,
    ov: &mut dyn Overrides,
) -> Result<bool, Stop> {
    let answer = equal(a, b, 0, guard, ov)?;
    guard.finish(ov)?;
    Ok(answer)
}

/// `==` on two scalars; `None` if they are not both of one scalar type. (Kept out of the
/// recursive function so that its stack frame stays small.)
#[inline(never)]
fn scalar_eq(a: &Value, b: &Value) -> Option<bool> {
    Some(match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Int(x), Value::Int(y)) => x == y,
        (Value::U64(x), Value::U64(y)) => x == y,
        (Value::Ptr(x), Value::Ptr(y)) => x == y,
        (Value::Float(x), Value::Float(y)) => x == y,
        (Value::F32(x), Value::F32(y)) => x == y,
        (Value::Char(x), Value::Char(y)) => x == y,
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Bytes(x), Value::Bytes(y)) => x == y,
        _ => return None,
    })
}

/// The ordering of two scalars; the outer `None` if they are not both of one scalar type.
#[inline(never)]
fn scalar_cmp(a: &Value, b: &Value) -> Option<Option<Ordering>> {
    Some(match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => x.partial_cmp(y),
        (Value::Int(x), Value::Int(y)) => x.partial_cmp(y),
        (Value::U64(x), Value::U64(y)) => x.partial_cmp(y),
        (Value::Float(x), Value::Float(y)) => x.partial_cmp(y),
        (Value::F32(x), Value::F32(y)) => x.partial_cmp(y),
        (Value::Char(x), Value::Char(y)) => x.partial_cmp(y),
        (Value::Str(x), Value::Str(y)) => x.partial_cmp(y),
        (Value::Bytes(x), Value::Bytes(y)) => x.partial_cmp(y),
        _ => return None,
    })
}

fn equal(
    a: &Value,
    b: &Value,
    depth: u32,
    guard: &Guard,
    ov: &mut dyn Overrides,
) -> Result<bool, Stop> {
    if guard.spent(depth) {
        return Err(Stop::TooDeep);
    }
    if guard.block_done() {
        ov.visited(WALK_BLOCK)?;
    }
    if matches!(a, Value::SomeObj(_)) || matches!(b, Value::SomeObj(_)) {
        return equal(&a.unsugar(), &b.unsugar(), depth, guard, ov);
    }
    if let Some(answer) = override_eq(a, b, ov) {
        return answer;
    }
    Ok(match (a, b) {
        (Value::Unit, Value::Unit) => true,
        _ if let Some(answer) = scalar_eq(a, b) => answer,
        (Value::Tuple(x), Value::Tuple(y)) => equal_all(x, y, depth, guard, ov)?,
        (Value::Struct(x), Value::Struct(y)) => {
            x.ty == y.ty && equal_all(&x.fields, &y.fields, depth, guard, ov)?
        }
        (Value::Enum(x), Value::Enum(y)) => {
            x.ty == y.ty
                && x.variant == y.variant
                && equal_all(&x.payload, &y.payload, depth, guard, ov)?
        }
        (Value::List(_) | Value::Map(_) | Value::Set(_), _) => {
            equal_collections(a, b, depth, guard, ov)?
        }
        // A class is compared by identity (DESIGN §7.2).
        (Value::Obj(x), Value::Obj(y)) => Rc::ptr_eq(x, y),
        // So is a buffer: two are equal when they are one buffer, whatever they hold.
        (Value::Buf(x), Value::Buf(y)) => Rc::ptr_eq(x, y),
        // A handle is equal to every handle on the same cell.
        (Value::Sync(x), Value::Sync(y)) => x.same_payload(y),
        (Value::Host(x), Value::Host(y)) => x.index == y.index && x.generation == y.generation,
        (Value::Weak(x), Value::Weak(y)) => Weak::ptr_eq(x, y),
        _ => same_range(a, b),
    })
}

/// `a..b == c..d`: ranges are equal when their ends are.
#[inline(never)]
fn same_range(a: &Value, b: &Value) -> bool {
    matches!((a, b), (Value::Range(x), Value::Range(y)) if x == y)
}

/// The user-written `Eq` of a user-defined value, if it has one.
#[inline(never)]
fn override_eq(a: &Value, b: &Value, ov: &mut dyn Overrides) -> Option<Result<bool, Stop>> {
    match a {
        Value::Struct(_) | Value::Enum(_) | Value::Obj(_) | Value::Host(_) => ov.eq(a, b),
        _ => None,
    }
}

/// The user-written `Ord` of a user-defined value, if it has one.
#[inline(never)]
fn override_cmp(
    a: &Value,
    b: &Value,
    ov: &mut dyn Overrides,
) -> Option<Result<Option<Ordering>, Stop>> {
    match a {
        Value::Struct(_) | Value::Enum(_) | Value::Obj(_) | Value::Host(_) => ov.cmp(a, b),
        _ => None,
    }
}

/// Element-wise equality, kept out of [`equal`] so that its frame stays small.
#[inline(never)]
fn equal_all(
    xs: &[Value],
    ys: &[Value],
    depth: u32,
    guard: &Guard,
    ov: &mut dyn Overrides,
) -> Result<bool, Stop> {
    if xs.len() != ys.len() {
        return Ok(false);
    }
    for (x, y) in xs.iter().zip(ys) {
        if !equal(x, y, depth + 1, guard, ov)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Structural equality of two collections, kept out of [`equal`] so that its frame stays small
/// (it recurses once per nesting level).
#[inline(never)]
fn equal_collections(
    a: &Value,
    b: &Value,
    depth: u32,
    guard: &Guard,
    ov: &mut dyn Overrides,
) -> Result<bool, Stop> {
    Ok(match (a, b) {
        (Value::List(x), Value::List(y)) => {
            if x.len() != y.len() {
                return Ok(false);
            }
            for (p, q) in x.snapshot().iter().zip(y.snapshot().iter()) {
                if !equal(p, q, depth + 1, guard, ov)? {
                    return Ok(false);
                }
            }
            true
        }
        (Value::Map(x), Value::Map(y)) => {
            if x.len() != y.len() {
                return Ok(false);
            }
            for (k, v) in x.snapshot() {
                let before = lookup_nodes();
                let found = y.get(&k);
                guard.nested_lookup(before, ov)?;
                match found {
                    Some(other) if equal(&v, &other, depth + 1, guard, ov)? => {}
                    _ => return Ok(false),
                }
            }
            true
        }
        (Value::Set(x), Value::Set(y)) => {
            if x.len() != y.len() {
                return Ok(false);
            }
            for item in x.snapshot() {
                let before = lookup_nodes();
                let found = y.contains(&item);
                guard.nested_lookup(before, ov)?;
                if !found {
                    return Ok(false);
                }
            }
            true
        }
        _ => false,
    })
}

/// `a is b`: whether two reference values are the same object.
#[inline]
pub(crate) fn values_identical(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::List(x), Value::List(y)) => Rc::ptr_eq(x, y),
        (Value::Map(x), Value::Map(y)) => Rc::ptr_eq(x, y),
        (Value::Set(x), Value::Set(y)) => Rc::ptr_eq(x, y),
        (Value::Obj(x), Value::Obj(y)) => Rc::ptr_eq(x, y),
        (Value::Buf(x), Value::Buf(y)) => Rc::ptr_eq(x, y),
        (Value::Sync(x), Value::Sync(y)) => x.same_payload(y),
        (Value::Host(x), Value::Host(y)) => x.index == y.index && x.generation == y.generation,
        _ => false,
    }
}

/// Structural ordering: enums by variant (then payload), tuples and structs field by field.
/// `None` when a float `nan` makes two values unordered.
#[cfg(test)]
pub(crate) fn values_cmp(a: &Value, b: &Value) -> Result<Option<Ordering>, TooDeep> {
    cmp(a, b, 0, &Guard::here(), &mut Plain).map_err(|_| TooDeep)
}

/// Ordering that consults `ov` first for every user-defined value (a user `impl Ord`).
pub(crate) fn cmp_with(
    a: &Value,
    b: &Value,
    guard: &Guard,
    ov: &mut dyn Overrides,
) -> Result<Option<Ordering>, Stop> {
    let answer = cmp(a, b, 0, guard, ov)?;
    guard.finish(ov)?;
    Ok(answer)
}

fn cmp(
    a: &Value,
    b: &Value,
    depth: u32,
    guard: &Guard,
    ov: &mut dyn Overrides,
) -> Result<Option<Ordering>, Stop> {
    if guard.spent(depth) {
        return Err(Stop::TooDeep);
    }
    if guard.block_done() {
        ov.visited(WALK_BLOCK)?;
    }
    if matches!(a, Value::SomeObj(_)) || matches!(b, Value::SomeObj(_)) {
        return cmp(&a.unsugar(), &b.unsugar(), depth, guard, ov);
    }
    if let Some(answer) = override_cmp(a, b, ov) {
        return answer;
    }
    Ok(match (a, b) {
        (Value::Unit, Value::Unit) => Some(Ordering::Equal),
        _ if let Some(answer) = scalar_cmp(a, b) => answer,
        (Value::Tuple(x), Value::Tuple(y)) => lexicographic(x, y, depth, guard, ov)?,
        (Value::Struct(x), Value::Struct(y)) => {
            lexicographic(&x.fields, &y.fields, depth, guard, ov)?
        }
        (Value::Enum(x), Value::Enum(y)) => match x.variant.cmp(&y.variant) {
            Ordering::Equal => lexicographic(&x.payload, &y.payload, depth, guard, ov)?,
            other => Some(other),
        },
        _ => None,
    })
}

/// Field-by-field ordering, kept out of [`cmp`] so that its frame stays small.
#[inline(never)]
fn lexicographic(
    xs: &[Value],
    ys: &[Value],
    depth: u32,
    guard: &Guard,
    ov: &mut dyn Overrides,
) -> Result<Option<Ordering>, Stop> {
    for (x, y) in xs.iter().zip(ys) {
        match cmp(x, y, depth + 1, guard, ov)? {
            Some(Ordering::Equal) => {}
            other => return Ok(other),
        }
    }
    Ok(xs.len().partial_cmp(&ys.len()))
}

#[cfg(test)]
mod tests {
    use colibri_check::types::TypeId;

    use super::*;

    fn int(i: i64) -> Value {
        Value::Int(i)
    }

    #[test]
    fn tuples_compare_lexicographically() {
        let a = Value::tuple(vec![int(1), Value::str("b")]);
        let b = Value::tuple(vec![int(1), Value::str("c")]);
        let c = Value::tuple(vec![int(2), Value::str("a")]);
        assert_eq!(values_cmp(&a, &b), Ok(Some(Ordering::Less)));
        assert_eq!(values_cmp(&c, &b), Ok(Some(Ordering::Greater)));
        assert_eq!(values_cmp(&a, &a), Ok(Some(Ordering::Equal)));
    }

    #[test]
    fn enums_order_by_declaration() {
        let (n, e) = (
            Value::variant(TypeId(0), 0, vec![]),
            Value::variant(TypeId(0), 1, vec![]),
        );
        assert_eq!(values_cmp(&n, &e), Ok(Some(Ordering::Less)));
        assert_eq!(values_equal(&n, &e), Ok(false));
        assert_eq!(values_equal(&e, &e), Ok(true));
    }

    #[test]
    fn nan_makes_values_unordered_and_unequal() {
        let nan = Value::tuple(vec![Value::Float(f64::NAN)]);
        assert_eq!(values_equal(&nan, &nan), Ok(false));
        assert_eq!(values_cmp(&nan, &nan), Ok(None));
    }

    #[test]
    fn structural_equality_looks_inside() {
        let a = Value::strukt(TypeId(0), vec![int(1), Value::tuple(vec![int(2)])]);
        let b = Value::strukt(TypeId(0), vec![int(1), Value::tuple(vec![int(2)])]);
        let c = Value::strukt(TypeId(0), vec![int(1), Value::tuple(vec![int(3)])]);
        assert_eq!(values_equal(&a, &b), Ok(true));
        assert_eq!(values_equal(&a, &c), Ok(false));
    }

    #[test]
    fn very_deep_values_give_up_instead_of_overflowing() {
        let mut a = Value::Unit;
        let mut b = Value::Unit;
        for _ in 0..50_000 {
            a = Value::variant(TypeId(0), 0, vec![a]);
            b = Value::variant(TypeId(0), 0, vec![b]);
        }
        assert_eq!(values_equal(&a, &b), Err(TooDeep));
        assert_eq!(values_cmp(&a, &b), Err(TooDeep));
    }

    /// The limit is far away for anything a program builds by hand.
    #[test]
    fn a_few_hundred_levels_compare() {
        let mut a = int(1);
        let mut b = int(1);
        let mut c = int(2);
        for _ in 0..300 {
            a = Value::variant(TypeId(0), 0, vec![a]);
            b = Value::variant(TypeId(0), 0, vec![b]);
            c = Value::variant(TypeId(0), 0, vec![c]);
        }
        assert_eq!(values_equal(&a, &b), Ok(true));
        assert_eq!(values_equal(&a, &c), Ok(false));
        assert_eq!(values_cmp(&a, &c), Ok(Some(Ordering::Less)));
    }

    /// A caller deep in its own recursion gets less: the guard measures from the base it names.
    #[test]
    fn the_guard_measures_from_the_base_it_is_given() {
        let mut a = Value::Unit;
        let mut b = Value::Unit;
        for _ in 0..50 {
            a = Value::tuple(vec![a]);
            b = Value::tuple(vec![b]);
        }
        let roomy = Guard::new(crate::stack_position(), STACK_BUDGET);
        assert!(matches!(equal_with(&a, &b, &roomy, &mut Plain), Ok(true)));
        let used_up = Guard::new(crate::stack_position(), 64);
        assert!(matches!(
            equal_with(&a, &b, &used_up, &mut Plain),
            Err(Stop::TooDeep)
        ));
        assert!(matches!(
            cmp_with(&a, &b, &used_up, &mut Plain),
            Err(Stop::TooDeep)
        ));
    }
}
