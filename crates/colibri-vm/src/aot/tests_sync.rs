//! The tests of the `Atomic[T]` and `ParamValues` lowering (plan row 7c, part 2; design 7.4.6,
//! 7.4.9 and 8.4). Every method runs in the interpreter and compiled, on two equal handles that
//! name two cells of their own; the results are compared bit for bit and so is what the cells
//! hold afterwards. Every expected value that a test can state without the interpreter (a
//! wrapped sum, whether a compare-exchange swapped) is stated, so that two tiers that are wrong
//! in the same way still fail.
//!
//! The memory orderings cannot be observed by a test of values (a sequentially consistent access
//! is a valid acquire or release one): `the_accesses_are_atomic_instructions...` reads the machine
//! code instead, and the two-thread tests run compiled code against the embedding API's side of
//! the same `Arc`s.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use colibri_core::sync::{
    AtomicArray, AtomicCell, KIND_BOOL, KIND_FLOAT, KIND_INT, KIND_PARAMS, SyncHandle,
};
use colibri_core::value::Value as CoValue;
use colibri_rt_abi::{FAULT_BOUNDS, FAULT_NONE, IoBlock};

use super::tests::{Arg, FLOATS, Harness, INTS, Observed, Outcome};
use super::{EntrySpec, ObjectSpec, Target, emit_object};

/// The words that stand for a handle in a comparison of two objects: its kind, then the bits of
/// every cell it names.
pub(super) fn sync_words(h: &SyncHandle) -> Vec<u64> {
    let mut out = vec![u64::from(h.kind())];
    if let Some(c) = h.cell_arc() {
        out.push(c.bits.load(Ordering::SeqCst));
    }
    if let Some(a) = h.array_arc() {
        out.push(a.len() as u64);
        out.extend((0..a.len()).map(|i| a.get(i).expect("in range").to_bits()));
    }
    out
}

/// What a handle of a test starts as.
#[derive(Clone, Debug)]
enum Cell {
    /// An `Atomic[T]` of this kind over a word of these bits.
    Bits(u32, u64),
    /// A `ParamValues` over cells of these bits.
    Table(Vec<u64>),
}

fn handle(c: &Cell) -> Rc<SyncHandle> {
    match c {
        Cell::Bits(kind, bits) => {
            SyncHandle::atomic(*kind, AtomicCell::new(*bits)).expect("a kind of a cell")
        }
        Cell::Table(bits) => {
            let values: Vec<f64> = bits.iter().map(|b| f64::from_bits(*b)).collect();
            SyncHandle::params(AtomicArray::from_values(&values))
        }
    }
}

fn arg(h: &Rc<SyncHandle>) -> Arg {
    Arg::Ref(CoValue::Sync(Rc::clone(h)))
}

/// Runs `name` on two copies of `cells` (the interpreter on one, compiled code on the other), then
/// `rest`; asserts that the outcomes and the final words of every handle agree, and gives the
/// outcome, the block and the words that the compiled run left.
fn both(h: &mut Harness, name: &str, cells: &[Cell], rest: &[Arg]) -> (Outcome, IoBlock, Vec<u64>) {
    let (a, b): (Vec<_>, Vec<_>) = cells.iter().map(|c| (handle(c), handle(c))).unzip();
    let args = |hs: &[Rc<SyncHandle>]| -> Vec<Arg> {
        hs.iter().map(arg).chain(rest.iter().cloned()).collect()
    };
    let want = h.interpret(name, &args(&a));
    let (got, io) = h.run_compiled(name, &args(&b));
    assert_eq!(
        got, want,
        "{name}({cells:?}, {rest:?}): compiled {got:?}, interpreter {want:?}"
    );
    let words =
        |hs: &[Rc<SyncHandle>]| -> Vec<u64> { hs.iter().flat_map(|h| sync_words(h)).collect() };
    assert_eq!(
        words(&a),
        words(&b),
        "{name}({cells:?}, {rest:?}): what the cells hold"
    );
    if let Outcome::Fault(o) = &got {
        assert_eq!(io.fault.code, o.code);
    } else {
        assert_eq!(io.fault.code, FAULT_NONE);
    }
    (got, io, words(&b))
}

pub(super) const SRC: &str = r#"
fn ld_f(a: Atomic[float]) -> float { return a.load() }
fn st_f(a: Atomic[float], x: float) { a.store(x) }
fn sw_f(a: Atomic[float], x: float) -> float { return a.swap(x) }
fn ld_i(a: Atomic[int]) -> int { return a.load() }
fn st_i(a: Atomic[int], x: int) { a.store(x) }
fn sw_i(a: Atomic[int], x: int) -> int { return a.swap(x) }
fn ld_b(a: Atomic[bool]) -> bool { return a.load() }
fn st_b(a: Atomic[bool], x: bool) { a.store(x) }
fn sw_b(a: Atomic[bool], x: bool) -> bool { return a.swap(x) }
fn add_i(a: Atomic[int], d: int) -> int { return a.fetch_add(d) }
fn cx_i(a: Atomic[int], e: int, n: int) -> bool { return a.compare_exchange(e, n) }
fn cx_b(a: Atomic[bool], e: bool, n: bool) -> bool { return a.compare_exchange(e, n) }
fn get(p: ParamValues, i: int) -> float {
    return p.get(i)
}
fn put(p: ParamValues, i: int, v: float) {
    p.set(i, v)
}
fn size(p: ParamValues) -> int { return p.len() }

fn row_als(af: Atomic[float], ai: Atomic[int], ab: Atomic[bool]) -> float {
    let mut s = 0.0
    for i in 0..100 {
        af.store(af.load() * 0.5 + 1.0)
        s += af.swap(float(i))
        ai.store(ai.load() + 1)
        s += float(ai.swap(i))
        ab.store(!ab.load())
        if ab.swap(i % 2 == 0) { s += 1.0 }
    }
    return s
}
fn row_cx(ai: Atomic[int], ab: Atomic[bool]) -> int {
    let mut n = 0
    for i in 0..100 {
        n += ai.fetch_add(2)
        if ai.compare_exchange(n, n + 1) { n += 1 }
        if ab.compare_exchange(false, true) { n += 1 }
        if ab.compare_exchange(true, false) { n += 1 }
    }
    return n
}
fn row_pv(pv: ParamValues) -> float {
    let mut s = 0.0
    for i in 0..100 {
        let id = i % pv.len()
        s += pv.get(id)
        pv.set(id, s * 0.5 + 1.0)
    }
    return s
}
"#;

fn harness() -> Harness {
    Harness::new(
        SRC,
        &[
            "ld_f", "st_f", "sw_f", "ld_i", "st_i", "sw_i", "ld_b", "st_b", "sw_b", "add_i",
            "cx_i", "cx_b", "get", "put", "size", "row_als", "row_cx", "row_pv",
        ],
    )
}

/// Words that a `bool` cell may hold: the two a script writes, and others that a host may have
/// filled it with (any nonzero word reads as `true`).
const BOOL_BITS: [u64; 6] = [0, 1, 2, 0xff00, 1 << 63, u64::MAX];

/// Floats with the payloads and signs that a bit cast must keep.
fn nasty_floats() -> Vec<f64> {
    let mut v = FLOATS.to_vec();
    v.extend([
        f64::from_bits(0x7ff0_0000_0000_0001),
        f64::from_bits(0xfff8_dead_beef_0001),
        f64::from_bits(0x0000_0000_0000_0001),
        f64::MAX,
        f64::MIN,
    ]);
    v
}

#[test]
fn row_atomic_load_store_swap_is_the_interpreters() {
    let mut h = harness();
    for init in nasty_floats() {
        let cell = [Cell::Bits(KIND_FLOAT, init.to_bits())];
        let (out, _, _) = both(&mut h, "ld_f", &cell, &[]);
        assert_eq!(out, Outcome::Float(init.to_bits()));
        for x in nasty_floats() {
            let (out, _, words) = both(&mut h, "st_f", &cell, &[Arg::Float(x)]);
            assert_eq!(out, Outcome::Unit);
            assert_eq!(
                words,
                [u64::from(KIND_FLOAT), x.to_bits()],
                "-0.0, NaN payloads"
            );
            let (out, _, words) = both(&mut h, "sw_f", &cell, &[Arg::Float(x)]);
            assert_eq!(out, Outcome::Float(init.to_bits()));
            assert_eq!(words, [u64::from(KIND_FLOAT), x.to_bits()]);
        }
    }
    for init in INTS {
        let cell = [Cell::Bits(KIND_INT, init as u64)];
        let (out, _, _) = both(&mut h, "ld_i", &cell, &[]);
        assert_eq!(out, Outcome::Int(init));
        for x in INTS {
            let (_, _, words) = both(&mut h, "st_i", &cell, &[Arg::Int(x)]);
            assert_eq!(words, [u64::from(KIND_INT), x as u64]);
            let (out, _, words) = both(&mut h, "sw_i", &cell, &[Arg::Int(x)]);
            assert_eq!(out, Outcome::Int(init));
            assert_eq!(words, [u64::from(KIND_INT), x as u64]);
        }
    }
    for init in BOOL_BITS {
        let cell = [Cell::Bits(KIND_BOOL, init)];
        let (out, _, _) = both(&mut h, "ld_b", &cell, &[]);
        assert_eq!(out, Outcome::Bool(init != 0));
        for x in [false, true] {
            let (_, _, words) = both(&mut h, "st_b", &cell, &[Arg::Bool(x)]);
            assert_eq!(words, [u64::from(KIND_BOOL), u64::from(x)]);
            let (out, _, words) = both(&mut h, "sw_b", &cell, &[Arg::Bool(x)]);
            assert_eq!(out, Outcome::Bool(init != 0));
            assert_eq!(words, [u64::from(KIND_BOOL), u64::from(x)]);
        }
    }
    // The loop of the allocation row: the three kinds, many steps, the same sum and cells.
    let cells = [
        Cell::Bits(KIND_FLOAT, 0.25f64.to_bits()),
        Cell::Bits(KIND_INT, 7),
        Cell::Bits(KIND_BOOL, 1),
    ];
    let (out, _, words) = both(&mut h, "row_als", &cells, &[]);
    let Outcome::Float(bits) = out else {
        panic!("{out:?}")
    };
    assert!(f64::from_bits(bits) > 100.0);
    assert_eq!(words[3], 99, "the last `ai.swap(i)`");
}

#[test]
fn row_atomic_fetch_add_and_compare_exchange_are_the_interpreters() {
    let mut h = harness();
    // `fetch_add` wraps and gives the old value.
    for init in INTS {
        let cell = [Cell::Bits(KIND_INT, init as u64)];
        for d in INTS {
            let (out, _, words) = both(&mut h, "add_i", &cell, &[Arg::Int(d)]);
            assert_eq!(out, Outcome::Int(init));
            assert_eq!(words[1], init.wrapping_add(d) as u64, "{init} + {d}");
        }
    }
    let (out, _, words) = both(
        &mut h,
        "add_i",
        &[Cell::Bits(KIND_INT, i64::MAX as u64)],
        &[Arg::Int(1)],
    );
    assert_eq!(out, Outcome::Int(i64::MAX));
    assert_eq!(words[1] as i64, i64::MIN);
    // `compare_exchange` of an `int`: success and failure, `new` written only on success.
    for init in INTS {
        let cell = [Cell::Bits(KIND_INT, init as u64)];
        for e in [init, init.wrapping_add(1), 0, -1, i64::MIN] {
            for n in [5, init, -9] {
                let (out, _, words) = both(&mut h, "cx_i", &cell, &[Arg::Int(e), Arg::Int(n)]);
                let swapped = e == init;
                assert_eq!(out, Outcome::Bool(swapped), "{init} {e} {n}");
                assert_eq!(words[1], if swapped { n as u64 } else { init as u64 });
            }
        }
    }
    // The `bool` one agrees with `load` on every word: it swaps exactly when the cell reads as
    // `e`, whatever nonzero bits `true` is (the retry loop).
    for init in BOOL_BITS {
        let cell = [Cell::Bits(KIND_BOOL, init)];
        for e in [false, true] {
            for n in [false, true] {
                let (out, _, words) = both(&mut h, "cx_b", &cell, &[Arg::Bool(e), Arg::Bool(n)]);
                let swapped = (init != 0) == e;
                assert_eq!(
                    out,
                    Outcome::Bool(swapped),
                    "bits {init:#x} expect {e} new {n}"
                );
                let want = if swapped { u64::from(n) } else { init };
                assert_eq!(words[1], want, "bits {init:#x} expect {e} new {n}");
            }
        }
    }
    // The loop of the allocation row.
    let cells = [Cell::Bits(KIND_INT, 3), Cell::Bits(KIND_BOOL, 0)];
    let (out, _, _) = both(&mut h, "row_cx", &cells, &[]);
    let Outcome::Int(n) = out else {
        panic!("{out:?}")
    };
    assert!(n > 400);
}

#[test]
fn row_param_values_get_set_len_are_the_interpreters_with_the_bounds_fault() {
    let mut h = harness();
    let table: Vec<u64> = nasty_floats().iter().map(|f| f.to_bits()).collect();
    let len = table.len() as i64;
    let cell = [Cell::Table(table.clone())];
    let (out, _, _) = both(&mut h, "size", &cell, &[]);
    assert_eq!(out, Outcome::Int(len));
    let (out, _, _) = both(&mut h, "size", &[Cell::Table(vec![])], &[]);
    assert_eq!(out, Outcome::Int(0));
    for (i, bits) in table.iter().enumerate() {
        let (out, _, _) = both(&mut h, "get", &cell, &[Arg::Int(i as i64)]);
        assert_eq!(out, Outcome::Float(*bits), "get({i})");
        for x in nasty_floats() {
            let (_, _, words) = both(&mut h, "put", &cell, &[Arg::Int(i as i64), Arg::Float(x)]);
            assert_eq!(
                words[2 + i],
                x.to_bits(),
                "set({i}) keeps -0.0 and NaN payloads"
            );
            // The other cells are as they were.
            for (j, b) in table.iter().enumerate().filter(|(j, _)| *j != i) {
                assert_eq!(words[2 + j], *b, "set({i}) touched {j}");
            }
        }
    }
    let (out, _, _) = both(
        &mut h,
        "row_pv",
        &[Cell::Table(
            vec![1, 2, 3, 4]
                .into_iter()
                .map(|i: u64| (i as f64).to_bits())
                .collect(),
        )],
        &[],
    );
    assert!(matches!(out, Outcome::Float(_)));
}

/// `aux` of a bounds fault, as the compiler makes it (the module documentation of the fault
/// codes): the length in the high 32 bits, the index as a saturated `i32` in the low 32.
fn bounds_aux(index: i64, len: usize) -> i64 {
    let low = index.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32 as u32;
    (((len as u64).min(u64::from(u32::MAX)) << 32) | u64::from(low)) as i64
}

/// The 1-based line of the first line of `SRC` that contains `what`.
fn line_of(what: &str) -> u32 {
    SRC.lines()
        .position(|l| l.contains(what))
        .map(|i| i as u32 + 1)
        .unwrap_or_else(|| panic!("no line with {what}"))
}

#[test]
fn param_values_out_of_range_is_the_bounds_fault_of_the_interpreter() {
    let mut h = harness();
    for len in [0usize, 1, 4, 9] {
        let cell = [Cell::Table(
            (0..len).map(|i| (i as f64 + 0.5).to_bits()).collect(),
        )];
        let l = len as i64;
        for index in [
            l,
            l + 1,
            l + 1000,
            1 << 31,
            1 << 32,
            (1 << 32) + 2,
            i64::MAX,
            -1,
            -(1 << 31) - 5,
            i64::MIN,
        ] {
            for (name, rest, marker) in [
                ("get", vec![Arg::Int(index)], "return p.get(i)"),
                (
                    "put",
                    vec![Arg::Int(index), Arg::Float(-3.5)],
                    "p.set(i, v)",
                ),
            ] {
                let (out, io, words) = both(&mut h, name, &cell, &rest);
                let fault = Observed {
                    code: FAULT_BOUNDS,
                    function: name.to_string(),
                    line: line_of(marker),
                };
                assert_eq!(out, Outcome::Fault(fault), "{name} len {len} index {index}");
                assert_eq!(io.fault.code, FAULT_BOUNDS);
                assert_eq!(io.fault.fn_id, h.fn_id(name).0, "the function that faulted");
                assert_eq!(io.fault.line, line_of(marker));
                assert_eq!(
                    io.fault.aux,
                    bounds_aux(index, len),
                    "{name} len {len} index {index}"
                );
                // A failed set writes nothing.
                let before: Vec<u64> = std::iter::once(u64::from(KIND_PARAMS))
                    .chain([len as u64])
                    .chain((0..len).map(|i| (i as f64 + 0.5).to_bits()))
                    .collect();
                assert_eq!(words, before, "{name} len {len} index {index}");
            }
            // The interpreter's message says the same two numbers.
            let a = handle(&cell[0]);
            let id = h.fn_id("get");
            let err = h
                .machine
                .call(
                    &mut h.fiber,
                    id,
                    vec![CoValue::Sync(a), CoValue::Int(index)],
                )
                .expect_err("out of range");
            assert!(
                err.message.contains(&format!(
                    "parameter {index} out of bounds for ParamValues of length {len}"
                )),
                "{}",
                err.message
            );
        }
        // The last cell is in range, the one past it is not.
        if len > 0 {
            let (out, _, _) = both(&mut h, "get", &cell, &[Arg::Int(l - 1)]);
            assert!(matches!(out, Outcome::Float(_)));
        }
        let (out, _, _) = both(&mut h, "get", &cell, &[Arg::Int(l)]);
        assert!(matches!(out, Outcome::Fault(_)));
    }
}

// ---- handles in fields, elements and calls ----

pub(super) const FIELDS: &str = r#"
class Proc {
    level: Atomic[float]
    hits: Atomic[int]
    on: Atomic[bool]
    params: ParamValues
    gain: float
}
class Duo { a: Atomic[int], b: Atomic[int] }
fn shared() -> Proc {
    return Proc {
        level: Atomic[float](0.25),
        hits: Atomic[int](5),
        on: Atomic[bool](false),
        params: ParamValues(4),
        gain: 0.5,
    }
}
fn duo() -> Duo { return Duo { a: Atomic[int](1), b: Atomic[int](100) } }
fn counters() -> List[Atomic[int]] { return [Atomic[int](0), Atomic[int](10), Atomic[int](20)] }
fn row(sh: Proc) -> float {
    let mut s = 0.0
    for i in 0..100 {
        sh.level.store(sh.level.load() + 0.5)
        sh.hits.fetch_add(1)
        sh.params.set(i % 4, sh.level.load())
        s += sh.params.get((i + 1) % 4)
        if sh.on.compare_exchange(false, true) { s += 1.0 } else { sh.on.store(false) }
    }
    return s + float(sh.hits.load())
}
fn bump(a: Atomic[int], d: int) -> int { return a.fetch_add(d) }
fn pick(sh: Proc) -> Atomic[int] { return sh.hits }
fn calls(sh: Proc, d: int) -> int {
    let a = pick(sh)
    let before = bump(a, d)
    return before + bump(sh.hits, d) + a.load()
}
fn local(sh: Proc) -> float {
    let p = sh.params
    let l = sh.level
    let mut s = 0.0
    for i in 0..p.len() {
        p.set(i, l.load() * float(i))
        s += p.get(i)
    }
    return s
}
fn duo_sum(d: Duo) -> int {
    let r = d.a.swap(d.b.load())
    d.b.store(r + d.a.load())
    return d.a.fetch_add(d.b.load())
}
impl Proc {
    fn tick(self, x: float) -> int {
        self.level.store(x * self.gain)
        return self.hits.fetch_add(1)
    }
}
fn ticks(sh: Proc) -> int {
    let mut n = 0
    for i in 0..10 { n += sh.tick(float(i)) }
    return n
}
fn tally(xs: List[Atomic[int]], i: int) -> int {
    return xs[i].fetch_add(1) + xs[i].load()
}
fn param_at(sh: Proc, i: int) -> float { return sh.params.get(i) }
"#;

pub(super) const FIELD_ROOTS: [&str; 9] = [
    "row", "calls", "local", "duo_sum", "ticks", "tally", "param_at", "bump", "pick",
];

fn two(h: &mut Harness, make: &str) -> (Arg, Arg) {
    (Arg::Ref(h.make(make)), Arg::Ref(h.make(make)))
}

#[test]
fn row_sync_handles_in_a_field_and_a_list_are_the_interpreters() {
    let mut h = Harness::new(FIELDS, &FIELD_ROOTS);
    // Five fields: the handles are in the object's block; two: inline in the object.
    let (a, b) = two(&mut h, "shared");
    let Outcome::Float(bits) = h.check_state("row", &a, &b, &[]) else {
        panic!()
    };
    assert!(f64::from_bits(bits) > 100.0);
    for d in [1, -3, i64::MAX, i64::MIN, 0] {
        h.check_state("calls", &a, &b, &[Arg::Int(d)]);
    }
    h.check_state("local", &a, &b, &[]);
    h.check_state("ticks", &a, &b, &[]);
    for i in [0, 3] {
        h.check_state("param_at", &a, &b, &[Arg::Int(i)]);
    }
    // A fault through a field: the same fault in the same function.
    for i in [4, -1, i64::MAX] {
        let out = h.check_state("param_at", &a, &b, &[Arg::Int(i)]);
        assert!(matches!(out, Outcome::Fault(_)), "{out:?}");
    }
    let (a, b) = two(&mut h, "duo");
    for _ in 0..3 {
        h.check_state("duo_sum", &a, &b, &[]);
    }
    // Handles in a list: the element is read from the list's buffer like any reference.
    let (a, b) = two(&mut h, "counters");
    for i in [0, 1, 2, 1, 2] {
        let Outcome::Int(_) = h.check_state("tally", &a, &b, &[Arg::Int(i)]) else {
            panic!()
        };
    }
    for i in [3, -1] {
        let out = h.check_state("tally", &a, &b, &[Arg::Int(i)]);
        assert!(matches!(out, Outcome::Fault(_)), "{out:?}");
    }
    // The call returned the handle of the field: it is the handle the interpreter gives.
    let (a, b) = two(&mut h, "shared");
    h.check_state("calls", &a, &b, &[Arg::Int(2)]);
}

/// `==` and `!=` of two handles (whether they name the same cell) are not lowered: the refusal
/// names the operator. A handle as a result is one machine word and compiles.
#[test]
fn what_is_still_refused_names_the_form() {
    for op in ["==", "!="] {
        let src = format!("fn f(a: Atomic[int], b: Atomic[int]) -> bool {{ return a {op} b }}");
        let e = Harness::try_new(&src, &["f"])
            .err()
            .unwrap_or_else(|| panic!("`{op}` of two handles compiled"))
            .to_string();
        assert!(e.contains("operator"), "{op}: {e}");
    }
    let src = "fn f(a: Atomic[float]) -> Atomic[float] { return a }\n\
               fn g(a: Atomic[float]) -> float { return f(a).load() }";
    assert!(Harness::try_new(src, &["g"]).is_ok());
}

// ---- the layout contract ----

#[test]
fn a_layout_whose_sync_numbers_the_compiler_cannot_use_is_refused() {
    let l = super::contract_layout().unwrap();
    let running = super::Contract::running().unwrap();
    // The numbers the lowering reads are the contract's.
    assert_eq!(running.sync_payload as usize, SyncHandle::PAYLOAD);
    assert_eq!(running.sync_cell_bits as usize, AtomicCell::BITS);
    assert_eq!(running.sync_array_len as usize, AtomicArray::LEN);
    assert_eq!(running.sync_array_cells as usize, AtomicArray::CELLS);
    // An 8-byte atomic access at a misaligned offset traps: refused. So is a cell too small for
    // the word, and a handle kind that is not the core's.
    for (name, value, says) in [
        ("sync.atomic_cell.bits", 4, "sync.atomic_cell.bits"),
        ("sync.atomic_cell.size", 4, "sync.atomic_cell.bits"),
        ("sync.atomic_array.len", 4, "sync.atomic_array.len"),
        ("sync.atomic_array.cells", 12, "sync.atomic_array.cells"),
        ("sync.handle.payload", 6, "sync.handle.payload"),
        ("sync.kind.float", 9, "sync.kind.float"),
        ("sync.kind.params", 2, "sync.kind.params"),
    ] {
        let err = super::Contract::from_layout(&super::tests::with_entry(&l, name, value))
            .expect_err(name);
        assert!(err.contains(says), "{name}: {err}");
    }
    // The alignment alone, in a cell large enough for the word.
    let roomy = super::tests::with_entry(&l, "sync.atomic_cell.size", 24);
    let err = super::Contract::from_layout(&super::tests::with_entry(
        &roomy,
        "sync.atomic_cell.bits",
        4,
    ))
    .expect_err("a misaligned word");
    assert!(err.contains("sync.atomic_cell.bits"), "{err}");
    assert!(
        super::Contract::from_layout(&super::tests::with_entry(
            &roomy,
            "sync.atomic_cell.bits",
            8
        ))
        .is_ok()
    );
}

/// What the activate-time walk (row 12) compares with the `kind` word of a handle it finds in a
/// field: the number that the field's type needs, from the program, in the numbers of the layout
/// contract.
#[test]
fn the_kind_a_field_type_needs_is_the_layouts_kind_number() {
    let h = Harness::new(FIELDS, &FIELD_ROOTS);
    let layout = super::contract_layout().unwrap();
    let class = |name: &str| {
        h.program
            .types
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("no class {name}"))
    };
    let colibri_check::hir::TypeDefKind::Class { fields } = &class("Proc").kind else {
        panic!("a class")
    };
    let kinds: Vec<(&str, Option<u32>)> = fields
        .iter()
        .map(|f| (f.name.as_str(), super::sync_handle_kind(&h.program, &f.ty)))
        .collect();
    let num = |n: &str| Some(layout.get(n).expect(n) as u32);
    assert_eq!(
        kinds,
        [
            ("level", num("sync.kind.float")),
            ("hits", num("sync.kind.int")),
            ("on", num("sync.kind.bool")),
            ("params", num("sync.kind.params")),
            ("gain", None),
        ]
    );
}

// ---- no undefined symbol, and the instructions that were made ----

pub(super) fn emit(h: &Harness, target: Target, roots: &[&str]) -> Vec<u8> {
    let entries: Vec<EntrySpec> = roots
        .iter()
        .enumerate()
        .map(|(i, n)| EntrySpec {
            key: 0x1000 + i as u64,
            role: 1 + i as u32,
            root: h.fn_id(n),
        })
        .collect();
    let spec = ObjectSpec::new(target, b"the pack of the sync tests", &entries);
    emit_object(&h.program, &spec, &|s| super::tests::line_in(&h.sources, s))
        .unwrap_or_else(|e| panic!("{}: {e}", target.triple()))
        .bytes
}

/// Every program of this file is an object for the three targets with no undefined symbol (the
/// gate runs inside `emit_object`, and `Harness` emits every corpus program for every target:
/// `gated`), and the atomic accesses are the machine's own instructions: no libcall, no helper
/// of the table.
#[test]
fn every_sync_program_is_an_object_without_undefined_symbols_on_every_target() {
    let h = harness();
    assert_eq!(h.gated, Target::ALL.len());
    let fields = Harness::new(FIELDS, &FIELD_ROOTS);
    assert_eq!(fields.gated, Target::ALL.len());
    for target in Target::ALL {
        for (harness, roots) in [
            (
                &h,
                vec![
                    "ld_f", "sw_i", "add_i", "cx_i", "cx_b", "get", "put", "size", "row_als",
                ],
            ),
            (&fields, FIELD_ROOTS.to_vec()),
        ] {
            let bytes = emit(harness, target, &roots);
            assert!(!bytes.is_empty());
            // The gate again, on the bytes that were made.
            super::gate::check_object(&bytes)
                .unwrap_or_else(|e| panic!("{}: {e}", target.triple()));
        }
    }
}

/// The bytes of the code sections of an object (not its headers, symbols or data, whose bytes
/// could look like an instruction).
pub(super) fn text_of(object: &[u8]) -> Vec<u8> {
    use object::{Object, ObjectSection, SectionKind};
    let file = object::File::parse(object).expect("an object");
    let text: Vec<u8> = file
        .sections()
        .filter(|s| s.kind() == SectionKind::Text)
        .flat_map(|s| s.data().expect("section data").to_vec())
        .collect();
    assert!(!text.is_empty(), "an object with code");
    text
}

pub(super) fn words32(bytes: &[u8]) -> Vec<u32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect()
}

fn has_word(words: &[u32], mask: u32, value: u32) -> bool {
    words.iter().any(|w| w & mask == value)
}

/// The ordering of a lowered access cannot be seen in a value, but it is in the instruction: on
/// aarch64 a `load` is `ldar` and a `store` is `stlr` (an acquire load, a release store; a plain
/// `ldr` or `str` would be relaxed), and the read-modify-writes are exclusive loads and stores
/// with acquire and release (`ldaxr`, `stlxr`) or the `lse` forms with both bits (`ldaddal`,
/// `swpal`, `casal`). On x86-64 they are a `lock`-prefixed instruction or `xchg`, which are full
/// barriers. The program of each function is one instruction kind, so an access that lost its
/// ordering fails here.
#[test]
fn the_accesses_are_atomic_instructions_of_the_ordering_that_core_promises() {
    let h = harness();
    let a64 = |names: &[&str]| words32(&text_of(&emit(&h, Target::Aarch64LinuxGnu, names)));
    // ldar x, [x]: 1100 1000 110 11111 1 11111 Rn Rt.
    const LDAR: (u32, u32) = (0xffff_fc00, 0xc8df_fc00);
    // stlr x, [x]: 1100 1000 100 11111 1 11111 Rn Rt.
    const STLR: (u32, u32) = (0xffff_fc00, 0xc89f_fc00);
    // ldaxr x, [x]: 1100 1000 010 11111 1 11111 Rn Rt.
    const LDAXR: (u32, u32) = (0xffff_fc00, 0xc85f_fc00);
    // stlxr w, x, [x]: 1100 1000 000 Rs 1 11111 Rn Rt.
    const STLXR: (u32, u32) = (0xffe0_fc00, 0xc800_fc00);
    // Large System Extensions, acquire+release forms: ldaddal, swpal, casal (64-bit).
    const LDADDAL: (u32, u32) = (0xffe0_fc00, 0xf8e0_0000);
    const SWPAL: (u32, u32) = (0xffe0_fc00, 0xf8e0_8000);
    const CASAL: (u32, u32) = (0xffe0_fc00, 0xc8e0_fc00);
    let any = |w: &[u32], pairs: &[(u32, u32)]| pairs.iter().any(|(m, v)| has_word(w, *m, *v));
    let load = a64(&["ld_i"]);
    assert!(any(&load, &[LDAR]), "a load is an acquire load");
    let store = a64(&["st_i"]);
    assert!(any(&store, &[STLR]), "a store is a release store");
    for (name, lse) in [("sw_i", SWPAL), ("add_i", LDADDAL), ("cx_i", CASAL)] {
        let w = a64(&[name]);
        let llsc = has_word(&w, LDAXR.0, LDAXR.1) && has_word(&w, STLXR.0, STLXR.1);
        assert!(
            llsc || has_word(&w, lse.0, lse.1),
            "{name}: acquire-release read-modify-write"
        );
    }
    for name in ["get", "put"] {
        let w = a64(&[name]);
        let want = if name == "get" { LDAR } else { STLR };
        assert!(
            has_word(&w, want.0, want.1),
            "{name}: an acquire load, a release store"
        );
    }
    // x86-64: `lock xadd` (F0 REX 0F C1), `xchg` (REX 87), `lock cmpxchg` (F0 REX 0F B1).
    let x = |names: &[&str]| text_of(&emit(&h, Target::X86_64LinuxGnu, names));
    let add = x(&["add_i"]);
    assert!(
        add.windows(4)
            .any(|w| w[0] == 0xf0 && w[1] & 0xf0 == 0x40 && w[2] == 0x0f && w[3] == 0xc1),
        "lock xadd"
    );
    let cas = x(&["cx_i"]);
    assert!(
        cas.windows(4)
            .any(|w| w[0] == 0xf0 && w[1] & 0xf0 == 0x40 && w[2] == 0x0f && w[3] == 0xb1),
        "lock cmpxchg"
    );
    let swap = x(&["sw_i"]);
    assert!(
        swap.windows(2).any(|w| w[0] & 0xf0 == 0x40 && w[1] == 0x87),
        "xchg"
    );
    // The store is the sequentially consistent one: a `mov` and an `mfence` (`0F AE F0`, what
    // Cranelift emits) or an `xchg` (what other compilers emit); a plain `mov` alone would be a
    // release store, and a non-atomic store the same bytes.
    let st = x(&["st_i"]);
    assert!(
        st.windows(3).any(|w| w == [0x0f, 0xae, 0xf0])
            || st.windows(2).any(|w| w[0] & 0xf0 == 0x40 && w[1] == 0x87),
        "a store is followed by a fence, or is an `xchg`"
    );
}

// ---- two threads ----

/// The loop budget of a call of the two-thread tests: far more than any of them charges (a
/// counted loop charges its `n`, at most `4 * ROUNDS`; `cas_inc` adds one `while` back edge per
/// failed attempt, and an attempt fails only when the other thread changed the cell since the
/// load, at most `2 * ROUNDS` times), so a compiled loop that does not end (a compare-exchange
/// that reports failure after swapping) is a `BUDGET` fault, not a test that never returns.
const BUDGET: i64 = 16 * ROUNDS;

/// A block for a call of the two-thread tests: no channels, the budget [`BUDGET`].
fn thread_io() -> IoBlock {
    let mut io = IoBlock::empty();
    io.budget = BUDGET;
    io
}

/// Waits until `until` holds or `thread` has ended (a thread that panicked never makes `until`
/// hold: the test then fails at its `join` instead of spinning for ever).
fn spin_until<T>(thread: &std::thread::ScopedJoinHandle<'_, T>, mut until: impl FnMut() -> bool) {
    while !until() && !thread.is_finished() {
        std::hint::spin_loop();
    }
}

/// A raw call of a compiled function from another thread.
///
/// # Safety
/// `code` must be the address of a function with the signature `(io, handle, i64, i64) -> i64`
/// that stays valid for the call.
unsafe fn call_hammer(code: usize, h: &Rc<SyncHandle>, a: i64, b: i64) -> (i64, IoBlock) {
    let mut io = thread_io();
    // SAFETY: the caller's contract; `io` is a live block, `h` a live handle (its address is
    // what a compiled function takes for an `Atomic`).
    let r = unsafe {
        std::mem::transmute::<usize, extern "C" fn(*mut IoBlock, *const SyncHandle, i64, i64) -> i64>(
            code,
        )(&mut io, Rc::as_ptr(h), a, b)
    };
    (r, io)
}

const THREADS: &str = r#"
fn hammer(c: Atomic[int], n: int, d: int) -> int {
    let mut last = 0
    for i in 0..n { last = c.fetch_add(d) }
    return last
}
fn cas_inc(c: Atomic[int], n: int, d: int) -> int {
    let mut tries = 0
    for i in 0..n {
        let mut done = false
        while !done {
            tries += 1
            let v = c.load()
            done = c.compare_exchange(v, v + d)
        }
    }
    return tries
}
fn flip(c: Atomic[int], n: int, x: int) -> int {
    for i in 0..n {
        c.store(x)
        c.store(0 - x)
    }
    return 0
}
fn watch(c: Atomic[int], n: int, x: int) -> int {
    let mut bad = 0
    for i in 0..n {
        let v = c.load()
        if v != x && v != 0 - x && v != 0 { bad += 1 }
    }
    return bad
}
fn sweep(p: ParamValues, n: int, k: int) -> int {
    let mut bad = 0
    for i in 0..n {
        let v = p.get(i % k)
        if v != 1.0000000000000002 && v != 2.0 && v != 0.0 { bad += 1 }
    }
    return bad
}
fn writer(p: ParamValues, n: int, k: int) -> int {
    for i in 0..n {
        p.set(i % k, if i % 2 == 0 { 1.0000000000000002 } else { 2.0 })
    }
    return 0
}
fn publish(c: Atomic[int], flag: Atomic[bool], v: int) -> int {
    c.store(v)
    flag.store(true)
    return 0
}
"#;

/// The iteration count of the two-thread tests: enough to interleave a great deal, few enough for
/// an emulated target.
const ROUNDS: i64 = 50_000;

#[test]
fn compiled_code_on_a_thread_and_the_embedding_api_on_another_count_exactly() {
    let h = Harness::new(
        THREADS,
        &[
            "hammer", "cas_inc", "flip", "watch", "sweep", "writer", "publish",
        ],
    );
    let hammer = h.code_of("hammer") as usize;
    let cas = h.code_of("cas_inc") as usize;
    let cell = AtomicCell::new(0);
    let tries = std::thread::scope(|s| {
        // Compiled: `ROUNDS` fetch_adds of 1, then `ROUNDS` compare-exchange increments of 10.
        let compiled = {
            let cell = Arc::clone(&cell);
            s.spawn(move || {
                let handle = SyncHandle::atomic(KIND_INT, cell).unwrap();
                // SAFETY: the code of `hammer` and `cas_inc` has this signature (`Atomic[int]`, two
                // `int`s, an `int`), and the harness outlives the scope.
                let (_, io) = unsafe { call_hammer(hammer, &handle, ROUNDS, 1) };
                assert_eq!(io.fault.code, FAULT_NONE);
                // SAFETY: as above.
                let (tries, io) = unsafe { call_hammer(cas, &handle, ROUNDS, 10) };
                assert_eq!(io.fault.code, FAULT_NONE);
                tries
            })
        };
        // The embedding API's side: the same word through the `Arc`, `ROUNDS` of +100 and the same
        // number of compare-exchange +1000 loops, at the same time.
        for _ in 0..ROUNDS {
            cell.bits.fetch_add(100, Ordering::AcqRel);
        }
        for _ in 0..ROUNDS {
            loop {
                let v = cell.bits.load(Ordering::Acquire);
                if cell
                    .bits
                    .compare_exchange(v, v.wrapping_add(1000), Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    break;
                }
            }
        }
        compiled.join().expect("the compiled thread ran")
    });
    // One try per increment, and one more for each time the host changed the cell between the
    // load and the compare-exchange (the host changes it `2 * ROUNDS` times).
    assert!(
        (ROUNDS..=3 * ROUNDS).contains(&tries),
        "one try per increment at least, a failed try per change at most: {tries}"
    );
    let want = ROUNDS * (1 + 10 + 100 + 1000);
    assert_eq!(
        cell.bits.load(Ordering::SeqCst) as i64,
        want,
        "no lost update"
    );
}

#[test]
fn a_cell_is_never_torn_in_either_direction() {
    let h = Harness::new(
        THREADS,
        &[
            "hammer", "cas_inc", "flip", "watch", "sweep", "writer", "publish",
        ],
    );
    let (flip, watch) = (h.code_of("flip") as usize, h.code_of("watch") as usize);
    // Two patterns whose halves differ in every byte: a torn 64-bit store or load would show a
    // mix of them.
    let x: i64 = 0x1122_3344_5566_7788;
    let cell = AtomicCell::new(0);
    let done = Arc::new(AtomicBool::new(false));
    let seen_bad = Arc::new(AtomicU64::new(0));
    std::thread::scope(|s| {
        // Compiled code stores `x` and `-x`; the embedding side loads and checks every value.
        let writer = {
            let (cell, done) = (Arc::clone(&cell), Arc::clone(&done));
            s.spawn(move || {
                let handle = SyncHandle::atomic(KIND_INT, cell).unwrap();
                // SAFETY: `flip` is `(io, Atomic[int], int, int) -> int`; the harness outlives the scope.
                let (_, io) = unsafe { call_hammer(flip, &handle, ROUNDS * 4, x) };
                assert_eq!(io.fault.code, FAULT_NONE);
                done.store(true, Ordering::Release);
            })
        };
        spin_until(&writer, || {
            let v = cell.bits.load(Ordering::Acquire) as i64;
            if v != x && v != -x && v != 0 {
                seen_bad.fetch_add(1, Ordering::Relaxed);
            }
            done.load(Ordering::Acquire)
        });
        writer.join().unwrap();
    });
    assert_eq!(seen_bad.load(Ordering::SeqCst), 0, "a torn store");
    // The other way: the embedding side stores, compiled code loads and counts.
    let done = Arc::new(AtomicBool::new(false));
    let bad = std::thread::scope(|s| {
        let reader = {
            let cell = Arc::clone(&cell);
            let done = Arc::clone(&done);
            s.spawn(move || {
                let handle = SyncHandle::atomic(KIND_INT, cell).unwrap();
                let mut bad = 0;
                while !done.load(Ordering::Acquire) {
                    // SAFETY: `watch` is `(io, Atomic[int], int, int) -> int`.
                    let (b, io) = unsafe { call_hammer(watch, &handle, 1000, x) };
                    assert_eq!(io.fault.code, FAULT_NONE);
                    bad += b;
                }
                bad
            })
        };
        for _ in 0..ROUNDS * 4 {
            cell.bits.store(x as u64, Ordering::Release);
            cell.bits.store((-x) as u64, Ordering::Release);
        }
        done.store(true, Ordering::Release);
        reader.join().unwrap()
    });
    assert_eq!(bad, 0, "a torn load");
}

#[test]
fn a_parameter_table_is_shared_between_compiled_code_and_the_host_without_tearing() {
    let h = Harness::new(
        THREADS,
        &[
            "hammer", "cas_inc", "flip", "watch", "sweep", "writer", "publish",
        ],
    );
    let (writer, sweep) = (h.code_of("writer") as usize, h.code_of("sweep") as usize);
    let k = 8usize;
    let table = AtomicArray::new(k);
    let (x, y) = (1.000_000_000_000_000_2f64, 2.0f64);
    // Compiled code `set`s alternately 1.0000000000000002 and 2.0 (patterns that differ in
    // every word of the double); the host checks every cell it reads.
    let done = Arc::new(AtomicBool::new(false));
    let bad = std::thread::scope(|s| {
        let w = {
            let (table, done) = (Arc::clone(&table), Arc::clone(&done));
            s.spawn(move || {
                let handle = SyncHandle::params(table);
                // SAFETY: `writer` is `(io, ParamValues, int, int) -> int`.
                let (_, io) = unsafe { call_hammer(writer, &handle, ROUNDS * 4, k as i64) };
                assert_eq!(io.fault.code, FAULT_NONE);
                done.store(true, Ordering::Release);
            })
        };
        let mut bad = 0;
        spin_until(&w, || {
            for i in 0..k {
                let v = table.get(i).unwrap();
                if v != x && v != y && v != 0.0 {
                    bad += 1;
                }
            }
            done.load(Ordering::Acquire)
        });
        w.join().unwrap();
        bad
    });
    assert_eq!(bad, 0, "a torn `set`");
    for i in 0..k {
        let v = table.get(i).unwrap();
        assert!(
            v == x || v == y,
            "cell {i} holds what compiled code stored last"
        );
    }
    // The host stores, compiled code `get`s.
    let done = Arc::new(AtomicBool::new(false));
    let bad = std::thread::scope(|s| {
        let r = {
            let (table, done) = (Arc::clone(&table), Arc::clone(&done));
            s.spawn(move || {
                let handle = SyncHandle::params(table);
                let mut bad = 0;
                while !done.load(Ordering::Acquire) {
                    // SAFETY: `sweep` is `(io, ParamValues, int, int) -> int`.
                    let (b, io) = unsafe { call_hammer(sweep, &handle, 1000, k as i64) };
                    assert_eq!(io.fault.code, FAULT_NONE);
                    bad += b;
                }
                bad
            })
        };
        for round in 0..ROUNDS {
            for i in 0..k {
                table.set(
                    i,
                    if (round as usize + i).is_multiple_of(2) {
                        x
                    } else {
                        y
                    },
                );
            }
        }
        done.store(true, Ordering::Release);
        r.join().unwrap()
    });
    assert_eq!(bad, 0, "a torn `get`");
}

/// Release and acquire: what compiled code writes before a `store` of a flag is there when the
/// host's acquire load sees the flag, and the other way round.
#[test]
fn a_value_published_before_a_flag_is_there_when_the_flag_is_seen() {
    let h = Harness::new(
        THREADS,
        &[
            "hammer", "cas_inc", "flip", "watch", "sweep", "writer", "publish",
        ],
    );
    let publish = h.code_of("publish") as usize;
    for round in 0..200i64 {
        let (data, flag) = (AtomicCell::new(0), AtomicCell::new(0));
        let seen = std::thread::scope(|s| {
            let t = {
                let (data, flag) = (Arc::clone(&data), Arc::clone(&flag));
                s.spawn(move || {
                    let d = SyncHandle::atomic(KIND_INT, data).unwrap();
                    let f = SyncHandle::atomic(KIND_BOOL, flag).unwrap();
                    let mut io = thread_io();
                    // SAFETY: `publish` is `(io, Atomic[int], Atomic[bool], int) -> int`.
                    unsafe {
                        std::mem::transmute::<
                            usize,
                            extern "C" fn(
                                *mut IoBlock,
                                *const SyncHandle,
                                *const SyncHandle,
                                i64,
                            ) -> i64,
                        >(publish)(
                            &mut io, Rc::as_ptr(&d), Rc::as_ptr(&f), round + 1
                        );
                    }
                    assert_eq!(io.fault.code, FAULT_NONE);
                })
            };
            spin_until(&t, || flag.bits.load(Ordering::Acquire) != 0);
            // The value next to the flag that an acquire load saw. (The thread may have ended
            // before this side saw its flag, or panicked: `join` says so, and after it the
            // value is read again, ordered by the join.)
            let early =
                (flag.bits.load(Ordering::Acquire) != 0).then(|| data.bits.load(Ordering::Relaxed));
            t.join().unwrap();
            early.unwrap_or_else(|| data.bits.load(Ordering::Relaxed))
        });
        assert_eq!(seen as i64, round + 1);
    }
}
