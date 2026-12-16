//! The prelude: the built-in interfaces of DESIGN §9.2, written in Colibri.
//!
//! The text is parsed once and its interfaces are declared before the user's file, so their
//! type ids are the constants of [`crate::types`] (`EQ`, `ORD`, ...). Their implementations
//! for built-in types are derived by the checker (§7.4), not written here.
//!
//! `Add`, `Sub`, `Mul` and `Div` take the right-hand type `R` and give `O`, both defaulting to
//! `Self`; `Neg` is `Self` to `Self`. The checker resolves `a + b` to the impl itself when it
//! can, see `crate::operators`.
//!
//! `Ord.cmp` returns an `int`: negative, zero or positive (ARCHITECTURE §6). `IntoError` is
//! the interface of types that convert to `Error` (DESIGN §10.1); its default `message` is the
//! type's `Show`. `Error` itself is declared as an empty class so that the checker treats it
//! as the reference type it is; it has no fields to build and its methods are built in
//! (`crate::optres`).

use std::sync::OnceLock;

use colibri_syntax::ast::File;

use crate::hir::Builtin;
use colibri_syntax::{FileId, Span};

/// The source file id of the prelude; its spans never point into a user's file, and
/// diagnostics never label them.
pub(crate) const PRELUDE_FILE: FileId = FileId(u32::MAX);

const SOURCE: &str = r#"
interface Eq {
    fn eq(self, other: Self) -> bool
}
interface Ord {
    fn cmp(self, other: Self) -> int
}
interface Hash {
    fn hash(self) -> int
}
interface Show {
    fn show(self) -> str
}
interface Clone {
    fn clone(self) -> Self
}
interface Drop {
    fn drop(self)
}
interface Iter[T] {
    fn next(mut self) -> T?
}
interface Iterable[T] {
    fn iter(self) -> Iter[T]
}
interface IntoError {
    fn message(self) -> str => "{self}"
}
class Error {}
class Coroutine[T] {}
class CoGroup {}
class Signal {}
class StrBuilder {}
class BytesBuilder {}
interface Add[R = Self, O = Self] {
    fn add(self, other: R) -> O
}
interface Sub[R = Self, O = Self] {
    fn sub(self, other: R) -> O
}
interface Mul[R = Self, O = Self] {
    fn mul(self, other: R) -> O
}
interface Div[R = Self, O = Self] {
    fn div(self, other: R) -> O
}
interface Neg {
    fn neg(self) -> Self
}
class Task[T] {}
class Channel[T] {}
class Shared[T] {}
class Mutex[T] {}
// These are classes on purpose: `fn next(self)` of a class shares its fields (a class method
// cannot take `mut self`), so `left` counts down in the one object a `for` and every copy of the
// handle see. As structs, `next` could not change them and the adapters would silently stall.
class __IterMap[T, U] {
    src: Iter[T]
    f: fn(T) -> U
}
class __IterFilter[T] {
    src: Iter[T]
    f: fn(T) -> bool
}
class __IterTake[T] {
    src: Iter[T]
    left: int
}
class __IterZip[T, U] {
    a: Iter[T]
    b: Iter[U]
    done: bool
}
class __IterSkip[T] {
    src: Iter[T]
    left: int
    done: bool
}
class __IterChain[T] {
    first: Iter[T]
    second: Iter[T]
    on_first: bool
}
class __IterFlatMap[T, U] {
    src: Iter[T]
    f: fn(T) -> Iter[U]
    cur: Iter[U]?
}
class __IterTakeWhile[T] {
    src: Iter[T]
    f: fn(T) -> bool
    done: bool
}
class __IterSkipWhile[T] {
    src: Iter[T]
    f: fn(T) -> bool
    skipping: bool
}
class Buffer[T] {}
class Slice[T] {}
class SliceMut[T] {}
class Atomic[T] {}
class ParamValues {}
class Ring[T] {}
class BufferSlot[T] {}
impl[T, U] Iter[U] for __IterMap[T, U] {
    fn next(self) -> U? {
        match self.src.next() {
            some(x) => return some((self.f)(x))
            none => return none
        }
    }
}
impl[T] Iter[T] for __IterFilter[T] {
    fn next(self) -> T? {
        while true {
            match self.src.next() {
                some(x) => {
                    if (self.f)(x) {
                        return some(x)
                    }
                }
                none => return none
            }
        }
        return none
    }
}
impl[T] Iter[T] for __IterTake[T] {
    fn next(self) -> T? {
        if self.left <= 0 {
            return none
        }
        self.left -= 1
        return self.src.next()
    }
}
impl[T, U] Iter[(T, U)] for __IterZip[T, U] {
    fn next(self) -> (T, U)? {
        if self.done {
            return none
        }
        match self.a.next() {
            some(x) => {
                match self.b.next() {
                    some(y) => return some((x, y))
                    none => {
                        self.done = true
                        return none
                    }
                }
            }
            none => {
                self.done = true
                return none
            }
        }
    }
}
impl[T] Iter[T] for __IterSkip[T] {
    fn next(self) -> T? {
        if self.done {
            return none
        }
        while self.left > 0 {
            self.left -= 1
            match self.src.next() {
                some(_) => {}
                none => {
                    self.left = 0
                    self.done = true
                    return none
                }
            }
        }
        match self.src.next() {
            some(x) => return some(x)
            none => {
                self.done = true
                return none
            }
        }
    }
}
impl[T] Iter[T] for __IterChain[T] {
    fn next(self) -> T? {
        if self.on_first {
            match self.first.next() {
                some(x) => return some(x)
                none => self.on_first = false
            }
        }
        return self.second.next()
    }
}
impl[T, U] Iter[U] for __IterFlatMap[T, U] {
    fn next(self) -> U? {
        while true {
            match self.cur {
                some(held) => {
                    let mut inner = held
                    match inner.next() {
                        some(y) => return some(y)
                        none => self.cur = none
                    }
                }
                none => {
                    match self.src.next() {
                        some(x) => self.cur = some((self.f)(x))
                        none => return none
                    }
                }
            }
        }
        return none
    }
}
impl[T] Iter[T] for __IterTakeWhile[T] {
    fn next(self) -> T? {
        if self.done {
            return none
        }
        match self.src.next() {
            some(x) => {
                if (self.f)(x) {
                    return some(x)
                }
                self.done = true
                return none
            }
            none => {
                self.done = true
                return none
            }
        }
    }
}
impl[T] Iter[T] for __IterSkipWhile[T] {
    fn next(self) -> T? {
        if !self.skipping {
            return self.src.next()
        }
        while true {
            match self.src.next() {
                some(x) => {
                    if !(self.f)(x) {
                        self.skipping = false
                        return some(x)
                    }
                }
                none => return none
            }
        }
        return none
    }
}
"#;

/// The built-ins that take a closure, written in Colibri (vm-plan §2.9): the bytecode VM calls
/// these, so a closure runs as ordinary bytecode and may pause. Each function visits the elements in
/// order (a sort compares in the order of core's `merge_order`), and holds the list as a `for`
/// does, so the guards and their messages are the same. The `__` methods
/// of lists are built-ins only this text may call. Their names cannot be written in a program
/// that does not mean to.
const FN_SOURCE: &str = r#"
fn __list_map[T, U](xs: List[T], f: fn(T) -> U) -> List[U] {
    let mut out: List[U] = []
    for x in xs {
        out.push(f(x))
    }
    return out
}
fn __list_filter[T](xs: List[T], f: fn(T) -> bool) -> List[T] {
    let mut out: List[T] = []
    for x in xs {
        if f(x) {
            out.push(x)
        }
    }
    return out
}
fn __list_retain[T](xs: List[T], f: fn(T) -> bool) {
    xs.__guard()
    let mut keep: List[bool] = []
    for x in xs {
        keep.push(f(x))
    }
    xs.__keep(keep)
}
fn __list_any[T](xs: List[T], f: fn(T) -> bool) -> bool {
    for x in xs {
        if f(x) {
            return true
        }
    }
    return false
}
fn __list_all[T](xs: List[T], f: fn(T) -> bool) -> bool {
    for x in xs {
        if !f(x) {
            return false
        }
    }
    return true
}
fn __list_find[T](xs: List[T], f: fn(T) -> bool) -> T? {
    for x in xs {
        if f(x) {
            return some(x)
        }
    }
    return none
}
fn __list_find_index[T](xs: List[T], f: fn(T) -> bool) -> int? {
    let mut i = 0
    for x in xs {
        if f(x) {
            return some(i)
        }
        i += 1
    }
    return none
}
fn __list_fold[T, U](xs: List[T], init: U, f: fn(U, T) -> U) -> U {
    let mut acc = init
    for x in xs {
        acc = f(acc, x)
    }
    return acc
}
fn __list_for_each[T](xs: List[T], f: fn(T)) {
    for x in xs {
        f(x)
    }
}
fn __list_flat_map[T, U](xs: List[T], f: fn(T) -> List[U]) -> List[U] {
    let mut out: List[U] = []
    for x in xs {
        // `extend` charges the elements it adds, which is what this call costs.
        out.extend(f(x))
    }
    return out
}
fn __list_filter_map[T, U](xs: List[T], f: fn(T) -> U?) -> List[U] {
    let mut out: List[U] = []
    for x in xs {
        match f(x) {
            some(v) => out.push(v)
            none => {}
        }
    }
    return out
}
fn __list_try_map[T, U, E](xs: List[T], f: fn(T) -> Result[U, E]) -> Result[List[U], E] {
    let mut out: List[U] = []
    for x in xs {
        match f(x) {
            ok(v) => out.push(v)
            err(e) => return err(e)
        }
    }
    return ok(out)
}
// The loop of core's `merge_order`: runs of `width` elements are merged, the right element going
// first only when the left is strictly greater, so the comparator is asked in the same order.
fn __merge_order[T](items: List[T], f: fn(T, T) -> int) -> List[int] {
    let n = items.len()
    let mut src: List[int] = []
    let mut dst: List[int] = []
    let mut p = 0
    while p < n {
        src.push(p)
        dst.push(p)
        p += 1
    }
    let mut width = 1
    while width < n {
        let mut start = 0
        while start < n {
            let mid = if start + width < n { start + width } else { n }
            let end = if start + 2 * width < n { start + 2 * width } else { n }
            let mut i = start
            let mut j = mid
            let mut k = start
            while i < mid && j < end {
                if f(items[src[i]], items[src[j]]) > 0 {
                    dst[k] = src[j]
                    j += 1
                } else {
                    dst[k] = src[i]
                    i += 1
                }
                k += 1
            }
            while i < mid {
                dst[k] = src[i]
                i += 1
                k += 1
            }
            while j < end {
                dst[k] = src[j]
                j += 1
                k += 1
            }
            start += 2 * width
        }
        let t = src
        src = dst
        dst = t
        width *= 2
    }
    return src
}
// The same loop, ordering by `compare` (which panics on a `nan`) with no call in between.
fn __merge_order_keys[K: Ord](items: List[K]) -> List[int] {
    let n = items.len()
    let mut src: List[int] = []
    let mut dst: List[int] = []
    let mut p = 0
    while p < n {
        src.push(p)
        dst.push(p)
        p += 1
    }
    let mut width = 1
    while width < n {
        let mut start = 0
        while start < n {
            let mid = if start + width < n { start + width } else { n }
            let end = if start + 2 * width < n { start + 2 * width } else { n }
            let mut i = start
            let mut j = mid
            let mut k = start
            while i < mid && j < end {
                if compare(items[src[i]], items[src[j]]) > 0 {
                    dst[k] = src[j]
                    j += 1
                } else {
                    dst[k] = src[i]
                    i += 1
                }
                k += 1
            }
            while i < mid {
                dst[k] = src[i]
                i += 1
                k += 1
            }
            while j < end {
                dst[k] = src[j]
                j += 1
                k += 1
            }
            start += 2 * width
        }
        let t = src
        src = dst
        dst = t
        width *= 2
    }
    return src
}
fn __sort_order[T](xs: List[T], f: fn(T, T) -> int) -> List[int] {
    let mut order: List[int] = []
    for _ in xs {
        order = __merge_order(xs, f)
        break
    }
    return order
}
fn __key_order[T, K: Ord](xs: List[T], f: fn(T) -> K) -> List[int] {
    let mut keys: List[K] = []
    for x in xs {
        keys.push(f(x))
    }
    let mut order: List[int] = []
    for _ in xs {
        order = __merge_order_keys(keys)
        break
    }
    return order
}
fn __list_sort_by[T](xs: List[T], f: fn(T, T) -> int) {
    xs.__guard()
    let order = __sort_order(xs, f)
    xs.__reorder(order)
}
fn __list_sort_by_key[T, K: Ord](xs: List[T], f: fn(T) -> K) {
    xs.__guard()
    let order = __key_order(xs, f)
    xs.__reorder(order)
}
fn __list_sorted_by[T](xs: List[T], f: fn(T, T) -> int) -> List[T] {
    let order = __sort_order(xs, f)
    return xs.__pick(order)
}
fn __list_sorted_by_key[T, K: Ord](xs: List[T], f: fn(T) -> K) -> List[T] {
    let order = __key_order(xs, f)
    return xs.__pick(order)
}
fn __map_extend[K: Hash + Eq, V](m: Map[K, V], other: Map[K, V]) {
    for (k, v) in other.entries() {
        m.insert(k, v)
    }
}
fn __map_update[K: Hash + Eq, V](m: Map[K, V], key: K, default: V, f: fn(V) -> V) {
    let cur = m.get_or(key, default)
    m.insert(key, f(cur))
}
fn __iter_to_list[T](it: Iter[T]) -> List[T] {
    let mut out: List[T] = []
    for x in it {
        out.push(x)
    }
    return out
}
fn __iter_count[T](it: Iter[T]) -> int {
    let mut n = 0
    for _ in it {
        n += 1
    }
    return n
}
fn __iter_any[T](it: Iter[T], f: fn(T) -> bool) -> bool {
    for x in it {
        if f(x) {
            return true
        }
    }
    return false
}
fn __iter_all[T](it: Iter[T], f: fn(T) -> bool) -> bool {
    for x in it {
        if !f(x) {
            return false
        }
    }
    return true
}
fn __iter_find[T](it: Iter[T], f: fn(T) -> bool) -> T? {
    for x in it {
        if f(x) {
            return some(x)
        }
    }
    return none
}
fn __iter_fold[T, U](it: Iter[T], init: U, f: fn(U, T) -> U) -> U {
    let mut acc = init
    for x in it {
        acc = f(acc, x)
    }
    return acc
}
fn __iter_map[T, U](it: Iter[T], f: fn(T) -> U) -> Iter[U] {
    return __IterMap { src: it, f: f }
}
fn __iter_filter[T](it: Iter[T], f: fn(T) -> bool) -> Iter[T] {
    return __IterFilter { src: it, f: f }
}
fn __iter_take[T](it: Iter[T], n: int) -> Iter[T] {
    return __IterTake { src: it, left: n }
}
fn __iter_zip[T, U](it: Iter[T], other: Iter[U]) -> Iter[(T, U)] {
    return __IterZip { a: it, b: other, done: false }
}
fn __iter_skip[T](it: Iter[T], n: int) -> Iter[T] {
    return __IterSkip { src: it, left: n, done: false }
}
fn __iter_chain[T](it: Iter[T], other: Iter[T]) -> Iter[T] {
    return __IterChain { first: it, second: other, on_first: true }
}
fn __iter_flat_map[T, U](it: Iter[T], f: fn(T) -> Iter[U]) -> Iter[U] {
    return __IterFlatMap { src: it, f: f, cur: none }
}
fn __iter_flat_map_list[T, U](it: Iter[T], f: fn(T) -> List[U]) -> Iter[U] {
    return __IterFlatMap { src: it, f: fn(x: T) -> Iter[U] => f(x).iter(), cur: none }
}
fn __iter_take_while[T](it: Iter[T], f: fn(T) -> bool) -> Iter[T] {
    return __IterTakeWhile { src: it, f: f, done: false }
}
fn __iter_skip_while[T](it: Iter[T], f: fn(T) -> bool) -> Iter[T] {
    return __IterSkipWhile { src: it, f: f, skipping: true }
}
fn __iter_for_each[T](it: Iter[T], f: fn(T)) {
    for x in it {
        f(x)
    }
}
fn __iter_last[T](it: Iter[T]) -> T? {
    let mut out: T? = none
    for x in it {
        out = some(x)
    }
    return out
}
// `zero` is `0` or `0.0`, which the checker adds to the call (zonk): the engine cannot tell
// the type of an empty sum. The items are added one pair at a time, as `List.sum` adds them
// (same overflow panic), so no list of all the items is built.
fn __iter_sum[T](it: Iter[T], zero: T) -> T {
    let mut acc = zero
    for x in it {
        let pair: List[T] = [acc, x]
        acc = pair.sum()
    }
    return acc
}
fn __iter_min[T: Ord](it: Iter[T]) -> T? {
    let mut best: T? = none
    for x in it {
        let cur = best
        match cur {
            some(b) => {
                if compare(x, b) < 0 {
                    best = some(x)
                }
            }
            none => best = some(x)
        }
    }
    return best
}
fn __iter_max[T: Ord](it: Iter[T]) -> T? {
    let mut best: T? = none
    for x in it {
        let cur = best
        match cur {
            some(b) => {
                if compare(x, b) > 0 {
                    best = some(x)
                }
            }
            none => best = some(x)
        }
    }
    return best
}
fn __iter_join[T](it: Iter[T], sep: str) -> str {
    return __iter_to_list(it).join(sep)
}
fn __option_map[T, U](o: T?, f: fn(T) -> U) -> U? {
    match o {
        some(v) => return some(f(v))
        none => return none
    }
}
fn __option_and_then[T, U](o: T?, f: fn(T) -> U?) -> U? {
    match o {
        some(v) => return f(v)
        none => return none
    }
}
fn __option_flatten[T](o: T??) -> T? {
    match o {
        some(inner) => return inner
        none => return none
    }
}
fn __result_map[T, U, E](r: Result[T, E], f: fn(T) -> U) -> Result[U, E] {
    match r {
        ok(v) => return ok(f(v))
        err(e) => return err(e)
    }
}
fn __result_map_err[T, E, F](r: Result[T, E], f: fn(E) -> F) -> Result[T, F] {
    match r {
        ok(v) => return ok(v)
        err(e) => return err(f(e))
    }
}
fn __result_and_then[T, U, E](r: Result[T, E], f: fn(T) -> Result[U, E]) -> Result[U, E] {
    match r {
        ok(v) => return f(v)
        err(e) => return err(e)
    }
}
fn __result_flatten[T, E](r: Result[Result[T, E], E]) -> Result[T, E] {
    match r {
        ok(inner) => return inner
        err(e) => return err(e)
    }
}
fn assert_ne[T: Eq](left: T, right: T, message: str = "") {
    if left == right {
        if message == "" {
            panic("assertion failed: both sides equal {left}")
        }
        panic(message)
    }
}
fn assert_ok[T, E](result: Result[T, E], message: str = "") -> T {
    match result {
        ok(v) => return v
        err(e) => {
            if message == "" {
                panic("assertion failed: expected ok, got err({e})")
            }
            panic("{message}: got err({e})")
        }
    }
}
fn assert_err[T, E](result: Result[T, E], message: str = "") -> E {
    match result {
        ok(v) => {
            if message == "" {
                panic("assertion failed: expected err, got ok({v})")
            }
            panic("{message}: got ok({v})")
        }
        err(e) => return e
    }
}
fn assert_panics(f: fn(), message: str = "") -> str {
    let outcome = (go f()).join_result()
    match outcome {
        ok(_) => {
            if message == "" {
                panic("assertion failed: expected a panic, but the function returned")
            }
            panic("{message}: expected a panic, but the function returned")
        }
        err(e) => {
            // The error reads "the coroutine `<name>` panicked: <message>".
            let text = e.message()
            match text.split_once("panicked: ") {
                some((_, panic_message)) => return panic_message
                none => return text
            }
        }
    }
}
fn assert_near(actual: float, expected: float, eps: float = 0.000001, message: str = "") {
    if !(eps >= 0.0) || !((actual - expected).abs() <= eps) {
        if message == "" {
            panic("assertion failed: {actual} is not within {eps} of {expected}")
        }
        panic("{message}: {actual} is not within {eps} of {expected}")
    }
}
"#;

/// The closure built-ins and the prelude function that stands for each.
pub(crate) const BUILTIN_FNS: &[(Builtin, &str)] = &[
    (Builtin::ListMap, "__list_map"),
    (Builtin::ListFilter, "__list_filter"),
    (Builtin::ListRetain, "__list_retain"),
    (Builtin::ListAny, "__list_any"),
    (Builtin::ListAll, "__list_all"),
    (Builtin::ListFind, "__list_find"),
    (Builtin::ListFindIndex, "__list_find_index"),
    (Builtin::ListFold, "__list_fold"),
    (Builtin::ListForEach, "__list_for_each"),
    (Builtin::ListFlatMap, "__list_flat_map"),
    (Builtin::ListFilterMap, "__list_filter_map"),
    (Builtin::ListTryMap, "__list_try_map"),
    (Builtin::ListSortBy, "__list_sort_by"),
    (Builtin::ListSortByKey, "__list_sort_by_key"),
    (Builtin::ListSortedBy, "__list_sorted_by"),
    (Builtin::ListSortedByKey, "__list_sorted_by_key"),
    (Builtin::MapExtend, "__map_extend"),
    (Builtin::MapUpdate, "__map_update"),
    (Builtin::IterToList, "__iter_to_list"),
    (Builtin::IterCount, "__iter_count"),
    (Builtin::IterAny, "__iter_any"),
    (Builtin::IterAll, "__iter_all"),
    (Builtin::IterFind, "__iter_find"),
    (Builtin::IterFold, "__iter_fold"),
    (Builtin::IterMap, "__iter_map"),
    (Builtin::IterFilter, "__iter_filter"),
    (Builtin::IterTake, "__iter_take"),
    (Builtin::IterZip, "__iter_zip"),
    (Builtin::IterSkip, "__iter_skip"),
    (Builtin::IterChain, "__iter_chain"),
    (Builtin::IterFlatMap, "__iter_flat_map"),
    (Builtin::IterFlatMapList, "__iter_flat_map_list"),
    (Builtin::IterTakeWhile, "__iter_take_while"),
    (Builtin::IterSkipWhile, "__iter_skip_while"),
    (Builtin::IterForEach, "__iter_for_each"),
    (Builtin::IterLast, "__iter_last"),
    (Builtin::IterSum, "__iter_sum"),
    (Builtin::IterMin, "__iter_min"),
    (Builtin::IterMax, "__iter_max"),
    (Builtin::IterJoin, "__iter_join"),
    (Builtin::OptionMap, "__option_map"),
    (Builtin::OptionAndThen, "__option_and_then"),
    (Builtin::OptionFlatten, "__option_flatten"),
    (Builtin::ResultMap, "__result_map"),
    (Builtin::ResultMapErr, "__result_map_err"),
    (Builtin::ResultAndThen, "__result_and_then"),
    (Builtin::ResultFlatten, "__result_flatten"),
];

static PARSED: OnceLock<File> = OnceLock::new();

/// Parses the prelude now, if nothing has: the first check in the process otherwise does it,
/// for as long as that takes (about a millisecond), on whatever thread checks first. Also
/// makes the one other lazily built constant of the checker. Idempotent.
pub fn prime_globals() {
    let _ = prelude();
    crate::builtins::prime_defaults();
}

/// Whether [`prime_globals`] (or a first check) has run: the prelude is parsed and the
/// checker's default values are built.
#[doc(hidden)]
pub fn globals_are_primed() -> bool {
    PARSED.get().is_some() && crate::builtins::defaults_are_primed()
}

/// The parsed prelude.
pub(crate) fn prelude() -> &'static File {
    PARSED.get_or_init(|| {
        let text = format!("{SOURCE}{FN_SOURCE}");
        let (file, problems) = colibri_syntax::parse_file(PRELUDE_FILE, &text);
        debug_assert!(
            problems.is_empty(),
            "the prelude does not parse: {problems:?}"
        );
        file
    })
}

/// Whether `name` is a type the language or its prelude declares (`int`, `Option`, `Show`,
/// `Error`, ..): a program or a host module cannot declare another type with it.
pub fn is_reserved_type_name(name: &str) -> bool {
    use colibri_syntax::ast::{ItemKind, TopLevel};
    crate::decls::BUILTIN_TYPES.contains(&name)
        || prelude().items.iter().any(|top| match top {
            TopLevel::Item(item) => match &item.kind {
                ItemKind::Struct(s) => s.name.name == name,
                ItemKind::Enum(e) => e.name.name == name,
                ItemKind::Interface(i) => i.name.name == name,
                _ => false,
            },
            TopLevel::Stmt(_) => false,
        })
}

/// The key of a function of the prelude in the table of module-level names. The prelude's own
/// functions (`__list_map`, `__merge_order`, ..) live under a key that no program can write, so
/// a program can neither call them nor clash with them: only a use inside the prelude resolves
/// to them.
pub(crate) fn value_key(name: &str, span: Span) -> std::borrow::Cow<'_, str> {
    if name.starts_with("__") && in_prelude(span) {
        std::borrow::Cow::Owned(format!("\u{1}{name}"))
    } else {
        std::borrow::Cow::Borrowed(name)
    }
}

/// Whether a span belongs to the prelude.
pub(crate) fn in_prelude(span: Span) -> bool {
    span.file == PRELUDE_FILE
}

/// Whether a span is in the prelude's own code, which a program never sees: the Colibri bodies
/// of the closure built-ins. An engine reports a position there as the call of the built-in.
pub fn is_prelude_span(span: Span) -> bool {
    in_prelude(span)
}

#[cfg(test)]
mod tests {
    #[test]
    fn assert_near_rejects_nan_eps_in_prelude_body() {
        let (ast, diags) = colibri_syntax::parse_file(
            colibri_syntax::FileId(0),
            "fn main() {\n    assert_near(1.0, 9999.0, 0.0 / 0.0)\n}\n",
        );
        assert!(diags.is_empty(), "{diags:?}");
        let checked = crate::check(&ast);
        assert!(
            checked.diagnostics.is_empty(),
            "unexpected diagnostics: {:?}",
            checked.diagnostics
        );
        let program = checked.program.expect("program");
        let body = &program
            .fns
            .iter()
            .find(|f| f.name == "assert_near")
            .expect("assert_near fn")
            .body;
        // Verify the lowered `if` condition checks `!(eps >= 0.0) || !((actual - expected).abs() <= eps)`
        // rather than `> eps` (which silently evaluated to false for NaN eps).
        let Some(crate::hir::StmtKind::Expr(if_expr)) = body.block.stmts.first().map(|s| &s.kind)
        else {
            panic!("expected if stmt in assert_near: {:?}", body.block.stmts);
        };
        let crate::hir::ExprKind::If { cond, .. } = &if_expr.kind else {
            panic!("expected If expr: {:?}", if_expr.kind);
        };
        assert!(
            matches!(cond.kind, crate::hir::ExprKind::Or(..)),
            "expected `!(eps >= 0.0) || !((actual - expected).abs() <= eps)`, got {:?}",
            cond.kind
        );
    }
}
