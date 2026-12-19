//! The differential runner (real-time design 7.6, row 13): a program runs compiled and in the
//! interpreter over a set of inputs, and every call is compared on three things: the result bit
//! for bit, the fault (code, function, line and `aux`) against what the interpreter's panic says,
//! and the whole reachable state of every object, list, buffer and handle the call was given, as
//! bits, on both sides (the state is not compared after a fault: the interpreter runs `defer` on
//! a panic and compiled code does not, a faulted graph is not reused, design 7.6 and 8.3, so the
//! runner makes a fresh one).
//!
//! The runner is data driven. A [`Spec`] names the functions to compile and the constructors
//! (zero-argument functions, or with one `int` parameter that takes the seed) of the reference
//! arguments; the parameters are read from each function's signature: an `int`, `float` or `bool`
//! takes the edge values of [`DIFF_INTS`] and [`DIFF_FLOATS`] (a parameter named `trips...` takes
//! the loop bounds of [`TRIPS`] instead, so that a bound is never `1 << 32`), a `Buffer` or a
//! `Slice` of an element type is made here, and any other reference is made by the constructor
//! whose result has that type. Every call runs on two equal graphs, one the interpreter's and one
//! the compiled code's, which is the replay of 7.6: the state is compared after each call, and
//! the calls accumulate. With [`Spec::activate`] the compiled side's root is an *activated* graph
//! (`crate::activate`: the ownership walk, the private frozen copies, the const table), the
//! interpreter's an ordinary one, and the two are compared again after `deactivate`.
//!
//! Where a result is unspecified across tiers it is compared by class ([`Spec::loose`]): the bulk
//! kernels of buffers (design 7.5, lever 1) are Rust code of the runtime and of `colibri-core`,
//! and when an element and the factor are both NaNs, which payload `x * k` keeps is the choice of
//! the code rustc made (the operands of a commutative operation may be swapped). Only programs
//! that run `scale`, `add_from` or `scale_from` are compared so, and then every NaN of the run is
//! one pattern (the element read back later carries it into results and fields). Everything else,
//! the vector loops of the compiler included (the same operation per lane, in the order of the
//! scalar loop), is compared bit for bit.
//!
//! Built for the unit tests and, with the `aot-fuzz` feature, for the fuzz target
//! ([`run_generated`]).

#![cfg_attr(not(test), allow(dead_code))]

use std::collections::HashMap;
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::Arc;

use colibri_check::types::{BUFFER_TYPE, IntTy, SLICE_MUT_TYPE, SLICE_TYPE, Ty};
use colibri_core::buf::{BufObj, ElemKind};
use colibri_core::sync::{KIND_FLOAT, SlotHold, SyncHandle};
use colibri_core::value::Value as CoValue;
use colibri_rt_abi::{FAULT_NONE, fault_name};

use super::fault_aux::expected_aux;
use super::harness::{Arg, Harness, Outcome, Setup};
use crate::activate::{ActivateOptions, Activation, activate};

/// The integers of the runner: zero, the signs, small indices on both sides of the length 8 of
/// the buffers the runner makes, powers, and the edges of `i64` (the `INTS` of the unit tests and
/// the indices around 8).
pub(super) const DIFF_INTS: [i64; 24] = [
    0,
    1,
    -1,
    2,
    3,
    4,
    5,
    7,
    8,
    9,
    -7,
    10,
    50,
    96,
    100,
    1 << 32,
    i64::MAX,
    i64::MIN,
    i64::MAX - 1,
    i64::MIN + 1,
    4_611_686_018_427_387_904,
    -4_611_686_018_427_387_905,
    255,
    65_536,
];

/// The floats of the runner: both zeros, the infinities, three NaNs (one of each sign and two
/// payloads), `1e300` and `-1e300`, the smallest normal and a subnormal, ties, a recurring
/// fraction, `f64::MAX`, and values at and above `2^52`.
pub(super) const DIFF_FLOATS: [f64; 24] = [
    0.0,
    -0.0,
    1.0,
    0.5,
    -2.5,
    3.0,
    1e300,
    -1e300,
    f64::INFINITY,
    f64::NEG_INFINITY,
    f64::NAN,
    f64::from_bits(0x7ff8_0000_0000_0001),
    f64::from_bits(0xfff4_0000_0000_0002),
    f64::MIN_POSITIVE,
    5e-324,
    1.0 / 3.0,
    f64::MAX,
    4_503_599_627_370_496.0,
    9_007_199_254_740_993.0,
    2.5,
    -0.5,
    7.0,
    0.1,
    -8.0,
];

/// The `f32`s of the runner: both zeros, the infinities, two NaNs (two signs, two payloads), the
/// smallest normal and a subnormal, the last integer an `f32` holds exactly and the next two, a
/// third, ties, `f32::MAX` and a value that is not an `f32` in `f64` (`0.1`).
pub(super) const DIFF_F32: [u32; 20] = [
    0x0000_0000, // 0.0
    0x8000_0000, // -0.0
    0x3f80_0000, // 1.0
    0x3f00_0000, // 0.5
    0xc020_0000, // -2.5
    0x4040_0000, // 3.0
    0x7f80_0000, // inf
    0xff80_0000, // -inf
    0x7fc0_0000, // nan
    0xffa0_0005, // a negative signaling nan
    0x0080_0000, // the smallest normal
    0x0000_0001, // a subnormal
    0x4b80_0000, // 2^24
    0x4b80_0001, // 2^24 + 2
    0x3eaa_aaab, // 1/3
    0x7f7f_ffff, // f32::MAX
    0x3dcc_cccd, // 0.1
    0x40e0_0000, // 7.0
    0xc100_0000, // -8.0
    0x4c00_0000, // 2^25
];

/// The values of a parameter of integer type `ty` other than `int`: the edges of the type and of
/// the types narrower than it that matter to a conversion or a shift, zero, the signs, the small
/// indices around the length 8 of the buffers the runner makes, and the powers. A `u64` is its
/// bits.
pub(super) fn narrow_edges(ty: IntTy) -> Vec<i128> {
    let mut v: Vec<i128> = vec![
        ty.min(),
        ty.min() + 1,
        -1,
        0,
        1,
        2,
        3,
        4,
        5,
        7,
        8,
        9,
        10,
        63,
        64,
        100,
        127,
        128,
        255,
        256,
        1000,
        32_767,
        32_768,
        65_535,
        65_536,
        2_147_483_647,
        2_147_483_648,
        4_294_967_295,
        4_294_967_296,
        ty.max() / 2,
        ty.max() - 1,
        ty.max(),
        -2,
        -7,
        -100,
        -128,
        -129,
        -32_768,
        -32_769,
        -2_147_483_648,
    ];
    v.retain(|x| ty.fits(*x));
    v.sort_unstable();
    v.dedup();
    v
}

/// An argument of integer type `ty` with value `v` (which fits).
pub(super) fn narrow_arg(ty: IntTy, v: i128) -> Arg {
    if ty == IntTy::U64 {
        Arg::U64(v as u64)
    } else {
        Arg::Int(v as i64)
    }
}

/// The loop bounds of a parameter whose name starts with `trips`.
pub(super) const TRIPS: [i64; 9] = [0, 1, 2, 3, 7, 8, 50, 100, -1];

/// What a runner is asked to do with a program.
#[derive(Clone, Debug)]
pub(super) struct Spec<'a> {
    /// The functions to call: the compiled roots.
    pub roots: &'a [&'a str],
    /// The constructors of the reference arguments (see the module documentation).
    pub makers: &'a [&'a str],
    /// A constructor from `makers` whose result is the root of an activated graph on the compiled
    /// side: every parameter of that type takes the activated root.
    pub activate: Option<&'a str>,
    /// Compare a NaN with a NaN as equal (see the module documentation).
    pub loose: bool,
    /// At most this many calls of each function in each variant of its arguments.
    pub cap: usize,
    /// Each combination of inputs is called this many times in a row (the state accumulates).
    pub repeat: usize,
    /// The seed of the constructors that take one, of the buffers' data and of the sample of
    /// the calls when the inputs are more than `cap`.
    pub seed: u64,
    /// The interfaces and shims of a host, and the compiler's options.
    pub options: crate::aot::Options,
}

impl<'a> Spec<'a> {
    pub(super) fn new(roots: &'a [&'a str], makers: &'a [&'a str]) -> Spec<'a> {
        Spec {
            roots,
            makers,
            activate: None,
            loose: false,
            cap: 400,
            repeat: 1,
            seed: 0,
            options: crate::aot::Options::default(),
        }
    }
}

/// What a run saw.
#[derive(Debug, Default)]
pub(super) struct Report {
    /// Calls compared.
    pub calls: usize,
    /// Of them, calls that faulted (in both tiers, the same fault).
    pub faults: usize,
    /// Calls whose state was compared after the call: those that did not fault and were given
    /// a reference (a call of scalars only leaves no state of its own).
    pub states: usize,
    /// Every disagreement, with the call that made it (the first `MAX_KEPT`).
    pub mismatches: Vec<String>,
    /// How many disagreements there were.
    pub mismatch_count: usize,
    /// Per function: how many of its calls faulted and how many did not.
    pub per_fn: Vec<(String, usize, usize)>,
    /// The roots that give a reference: compiled, not called (see [`run_in`]).
    pub not_called: Vec<String>,
    /// How many disagreements there were of each [`Miss`].
    pub by_kind: [usize; 5],
    /// How many calls faulted alike in both tiers, by fault code.
    pub fault_codes: [usize; colibri_rt_abi::FAULT_CODES as usize],
    /// The calls the compiler inlined, as `(caller, callee)` names, one per call site
    /// ([`crate::aot::Compiled::inlined`]).
    pub inlined: Vec<(String, String)>,
    /// The functions in which loop-carried fields were promoted
    /// ([`crate::aot::Compiled::promoted`]), by name.
    pub promoted: Vec<(String, crate::aot::PromoteStats)>,
}

/// What a disagreement was about (the positive controls check that the comparison they aim at
/// is the one that saw the defect).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Miss {
    /// The result, or one side faulted and the other did not.
    Result,
    /// Both faulted, with another code, function or line.
    Fault,
    /// Both faulted alike, with another `aux`.
    Aux,
    /// The state left by a call, or handed back by `deactivate`.
    State,
    /// The program or its arguments could not be run.
    Other,
}

const MAX_KEPT: usize = 12;

impl Report {
    pub(super) fn mismatch(&mut self, text: String) {
        self.miss(Miss::Other, text);
    }

    pub(super) fn miss(&mut self, kind: Miss, text: String) {
        self.by_kind[kind as usize] += 1;
        self.mismatch_count += 1;
        if self.mismatches.len() < MAX_KEPT {
            self.mismatches.push(text);
        }
    }

    /// Adds the disagreements of `other`, a run of the same program with other options, saying
    /// which in each.
    pub(super) fn absorb(&mut self, what: &str, other: Report) {
        for (i, n) in other.by_kind.iter().enumerate() {
            self.by_kind[i] += n;
        }
        self.mismatch_count += other.mismatch_count;
        for m in other.mismatches {
            if self.mismatches.len() < MAX_KEPT {
                self.mismatches.push(format!("[{what}] {m}"));
            }
        }
    }

    /// How many disagreements were of `kind`.
    pub(super) fn count(&self, kind: Miss) -> usize {
        self.by_kind[kind as usize]
    }

    /// Panics with the disagreements, if there are any.
    #[track_caller]
    pub(super) fn assert_clean(&self, what: &str) {
        assert!(
            self.mismatch_count == 0,
            "{what}: {} disagreements between the interpreter and compiled code ({} calls):\n{}",
            self.mismatch_count,
            self.calls,
            self.mismatches.join("\n")
        );
    }
}

// ---- the state of a graph, as bits ----

/// A NaN of one pattern, in place of every NaN of a loose comparison.
const CANONICAL_NAN: u64 = 0x7ff8_0000_0000_0000;

struct Walk<'a> {
    loose: bool,
    /// The holds of the activated graph's slots: read through them (the checked calls of a held
    /// slot are busy).
    holds: &'a [SlotHold],
    ids: HashMap<usize, u64>,
    out: Vec<u64>,
}

impl Walk<'_> {
    fn float(&mut self, f: f64) {
        self.out.push(if self.loose && f.is_nan() {
            CANONICAL_NAN
        } else {
            f.to_bits()
        });
    }

    /// Whether `addr` was met before: a node is written in full the first time and as a
    /// back-reference after, so that aliasing and cycles are part of the state.
    fn seen(&mut self, addr: usize) -> bool {
        if let Some(id) = self.ids.get(&addr) {
            self.out.extend([13, *id]);
            return true;
        }
        let id = self.ids.len() as u64;
        self.ids.insert(addr, id);
        false
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.out.push(bytes.len() as u64);
        self.out.extend(bytes.chunks(8).map(|c| {
            let mut w = [0u8; 8];
            w[..c.len()].copy_from_slice(c);
            u64::from_le_bytes(w)
        }));
    }

    fn buf(&mut self, b: &BufObj) {
        self.out.extend([
            11,
            b.elem() as u64,
            u64::from(b.is_frozen()),
            b.len() as u64,
        ]);
        let bytes = b.to_bytes();
        match b.elem() {
            ElemKind::F64 if self.loose => {
                for c in bytes.chunks(8) {
                    self.float(f64::from_le_bytes(c.try_into().expect("8 bytes")));
                }
            }
            ElemKind::F32 if self.loose => {
                for c in bytes.chunks(4) {
                    let f = f32::from_le_bytes(c.try_into().expect("4 bytes"));
                    self.out.push(if f.is_nan() {
                        0x7fc0_0000
                    } else {
                        u64::from(f.to_bits())
                    });
                }
            }
            _ => self.bytes(&bytes),
        }
    }

    #[allow(unsafe_code)]
    fn sync(&mut self, h: &SyncHandle) {
        self.out.extend([12, u64::from(h.kind())]);
        if let Some(c) = h.cell_arc() {
            let bits = c.bits.load(std::sync::atomic::Ordering::SeqCst);
            if self.loose && h.kind() == KIND_FLOAT {
                self.float(f64::from_bits(bits));
            } else {
                self.out.push(bits);
            }
        }
        if let Some(a) = h.array_arc() {
            self.out.push(a.len() as u64);
            for i in 0..a.len() {
                self.float(a.get(i).expect("in range"));
            }
        }
        // A buffer slot: what the audio side sees (swapped, the current buffer's bytes), and what
        // waits (whether a buffer is pending, how many were given back). The runner is the only
        // user of the slot while it compares.
        if let Some(sl) = h.slot_arc() {
            self.out.push(u64::from(sl.has_pending()));
            self.out.push(sl.returned() as u64);
            let hold = self.holds.iter().find(|x| Arc::ptr_eq(x.slot(), &sl));
            let (swapped, current) = match hold {
                // SAFETY: no compiled code runs while the runner compares (between calls), and
                // the runner is the only user of the hold.
                Some(x) => unsafe { (x.swapped(), x.current_shared()) },
                None => (sl.swapped(), sl.current_shared()),
            };
            self.out
                .push(u64::from(swapped.expect("no audio call is in progress")));
            match current.expect("no audio call is in progress") {
                Some(p) => {
                    let bytes = p.to_bytes();
                    self.out.extend([1, p.len() as u64]);
                    self.bytes(&bytes);
                }
                None => self.out.push(0),
            }
        }
        // A ring: its two indices and the words it holds, oldest first (taken with the consumer
        // end, which nothing else uses while the runner compares).
        if let Some(r) = h.ring_arc() {
            let (tail, head, words) = r.snapshot().expect("no pop is in progress");
            self.out.extend([tail, head, words.len() as u64]);
            let kinds: Vec<u32> = r.shape().kinds().collect();
            for (i, w) in words.iter().enumerate() {
                if self.loose && kinds[i % kinds.len()] == KIND_FLOAT {
                    self.float(f64::from_bits(*w));
                } else {
                    self.out.push(*w);
                }
            }
        }
    }

    fn value(&mut self, v: &CoValue) {
        match v {
            CoValue::Unit => self.out.push(0),
            CoValue::Bool(b) => self.out.extend([1, u64::from(*b)]),
            CoValue::Int(i) => self.out.extend([2, *i as u64]),
            CoValue::U64(u) => self.out.extend([3, *u]),
            CoValue::Float(f) => {
                self.out.push(4);
                self.float(*f);
            }
            CoValue::F32(f) => self.out.extend([
                5,
                if self.loose && f.is_nan() {
                    0x7fc0_0000
                } else {
                    u64::from(f.to_bits())
                },
            ]),
            CoValue::Char(c) => self.out.extend([6, u64::from(u32::from(*c))]),
            CoValue::Str(s) => {
                self.out.push(7);
                self.bytes(s.as_bytes());
            }
            CoValue::Obj(o) => {
                if !self.seen(Rc::as_ptr(o) as usize) {
                    self.out
                        .extend([8, u64::from(o.ty().0), u64::from(o.is_frozen())]);
                    let fields = o.snapshot();
                    self.out.push(fields.len() as u64);
                    for f in &fields {
                        self.value(f);
                    }
                }
            }
            // An interface value: the implementation it was made for, then what it wraps.
            CoValue::Dyn(d) => {
                self.out.extend([15, u64::from(d.impl_id)]);
                self.value(&d.val);
            }
            CoValue::SomeObj(o) => {
                self.out.push(9);
                self.value(&CoValue::Obj(Rc::clone(o)));
            }
            CoValue::List(l) => {
                if !self.seen(Rc::as_ptr(l) as usize) {
                    let items = l.snapshot();
                    // The guard's two counters: a `for` that did not let go of its list would
                    // show here (a faulted call's graph is not compared, see `run_in`).
                    let (iterations, places) = l.guard().words();
                    self.out.extend([
                        10,
                        u64::from(l.guard().is_frozen()),
                        u64::from(iterations),
                        u64::from(places),
                        items.len() as u64,
                    ]);
                    for x in &items {
                        self.value(x);
                    }
                }
            }
            CoValue::Buf(b) => {
                if !self.seen(Rc::as_ptr(b) as usize) {
                    self.buf(b);
                }
            }
            CoValue::Sync(h) => {
                if !self.seen(Rc::as_ptr(h) as usize) {
                    self.sync(h);
                }
            }
            // `none` and `some(x)` of an option that is not an object (the node kinds of the
            // graph keep a tagged object as `SomeObj`).
            CoValue::Enum(e) => {
                self.out
                    .extend([14, u64::from(e.ty.0), u64::from(e.variant)]);
                self.out.push(e.payload.len() as u64);
                for x in e.payload.iter() {
                    self.value(x);
                }
            }
            other => panic!("a value the runner does not compare: {other:?}"),
        }
    }
}

/// The state reachable from `roots`, as words: every field of every object, every element of
/// every list and buffer, the cells of the handles, which of them are frozen, and which of them
/// are the same node (aliasing). With `loose`, every NaN is one pattern.
pub(super) fn graph_bits(roots: &[CoValue], holds: &[SlotHold], loose: bool) -> Vec<u64> {
    let mut w = Walk {
        loose,
        holds,
        ids: HashMap::new(),
        out: Vec::new(),
    };
    for r in roots {
        w.value(r);
    }
    w.out
}

// ---- the arguments ----

/// What a parameter of a root is, and so what the runner gives it.
#[derive(Clone, Debug, PartialEq)]
enum Kind {
    Int,
    Trips,
    Float,
    /// An `f32`: the values of [`DIFF_F32`].
    F32,
    /// An integer type other than `int`: the values of [`narrow_edges`].
    Narrow(IntTy),
    Bool,
    /// An object, list or handle made by the constructor of this index in `makers`.
    Made(usize),
    /// A `Buffer` or a `Slice` of this element type.
    Buf(ElemKind),
}

fn elem_of(ty: &Ty) -> Option<ElemKind> {
    match ty {
        Ty::Float => Some(ElemKind::F64),
        Ty::F32 => Some(ElemKind::F32),
        Ty::Int(IntTy::I32) => Some(ElemKind::I32),
        Ty::Int(IntTy::I64) => Some(ElemKind::I64),
        Ty::Int(IntTy::U8) => Some(ElemKind::U8),
        _ => None,
    }
}

impl Kind {
    /// Whether the runner makes the value of a parameter of this kind itself, as a scalar.
    fn is_scalar(&self) -> bool {
        matches!(
            self,
            Kind::Int | Kind::Trips | Kind::Float | Kind::F32 | Kind::Narrow(_) | Kind::Bool
        )
    }
}

/// The kinds of the parameters of `name`, from its signature and the constructors' results.
fn kinds_of(h: &Harness, name: &str, makers: &[&str]) -> Vec<Kind> {
    let id = h.fn_id(name);
    let f = &h.program.fns[id.0 as usize];
    let names: Vec<&str> = f
        .body
        .locals
        .iter()
        .take(f.body.param_count as usize)
        .map(|l| l.name.as_str())
        .collect();
    f.sig
        .params
        .iter()
        .enumerate()
        .map(|(i, ty)| match ty {
            Ty::Int(IntTy::I64) if names.get(i).is_some_and(|n| n.starts_with("trips")) => {
                Kind::Trips
            }
            Ty::Int(IntTy::I64) => Kind::Int,
            Ty::Int(ty) => Kind::Narrow(*ty),
            Ty::Float => Kind::Float,
            Ty::F32 => Kind::F32,
            Ty::Bool => Kind::Bool,
            Ty::Adt(t, args)
                if (*t == BUFFER_TYPE || *t == SLICE_TYPE || *t == SLICE_MUT_TYPE)
                    && args.first().and_then(elem_of).is_some() =>
            {
                Kind::Buf(args.first().and_then(elem_of).expect("checked"))
            }
            other => {
                let at = makers
                    .iter()
                    .position(|m| h.program.fns[h.fn_id(m).0 as usize].sig.ret == *other)
                    .unwrap_or_else(|| panic!("{name}: no constructor makes a {other:?}"));
                Kind::Made(at)
            }
        })
        .collect()
}

fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// A buffer of `len` elements whose data is made from `seed`: the edge values of the element type
/// in an order that depends on the seed.
fn make_buf(elem: ElemKind, len: usize, seed: u64) -> Rc<BufObj> {
    let b = BufObj::zeroed(elem, len).expect("a small buffer");
    for i in 0..len {
        let r = mix(seed ^ (i as u64).wrapping_mul(0x1234_5678_9abc_def1));
        let v = match elem {
            ElemKind::F64 => CoValue::Float(DIFF_FLOATS[(r % DIFF_FLOATS.len() as u64) as usize]),
            ElemKind::F32 => CoValue::F32(match r % 10 {
                0 => f32::NAN,
                1 => f32::from_bits(0x7fa0_0005),
                2 => -0.0,
                3 => f32::INFINITY,
                4 => f32::MIN_POSITIVE,
                5 => 1e30,
                _ => ((r >> 8) % 2001) as f32 * 0.001 - 1.0,
            }),
            ElemKind::I32 => CoValue::Int(match r % 6 {
                0 => i64::from(i32::MIN),
                1 => i64::from(i32::MAX),
                2 => 0,
                _ => i64::from((r >> 8) as i32),
            }),
            ElemKind::I64 => CoValue::Int(match r % 6 {
                0 => i64::MIN,
                1 => i64::MAX,
                2 => 0,
                _ => (r >> 8) as i64,
            }),
            ElemKind::U8 => CoValue::Int(i64::from((r >> 8) as u8)),
        };
        b.set(i as i64, &v).expect("an element of the type");
    }
    b
}

/// How the reference arguments of one session are made.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Variant {
    /// Buffers of 8 elements, each reference argument of its own.
    Plain,
    /// Buffers of no element.
    Empty,
    /// Two parameters of one kind get one object (an alias).
    Alias,
    /// Every reference argument is frozen.
    Frozen,
}

/// The arguments of the calls of one function, on the interpreter's side and the compiled side,
/// kept between calls: the replay.
struct Session {
    a: Vec<Option<Arg>>,
    b: Vec<Option<Arg>>,
    act: Option<Activation>,
}

impl Session {
    /// Hands an activated graph back to the Vm, if the session has one: the guard words are
    /// restored first and the state the Vm gets back is compared with the interpreter's replay
    /// (design 7.6, "state comparison"); then the compiled side's references are dropped (the
    /// root's release must be the last one) and the graph is deactivated. `true` when the two
    /// states are the same (or there was nothing to hand back).
    fn finish(&mut self, h: &mut Harness, loose: bool) -> bool {
        let Some(act) = self.act.take() else {
            return true;
        };
        act.restore_guards();
        let same = state_of(&self.a, &[], loose) == state_of(&self.b, act.slots(), loose);
        self.b.clear();
        h.consts = std::ptr::null();
        act.deactivate(&mut h.machine);
        same
    }
}

fn call_maker(h: &mut Harness, name: &str, seed: u64, record: bool) -> CoValue {
    let id = h.fn_id(name);
    let takes_seed = !h.program.fns[id.0 as usize].sig.params.is_empty();
    let args = if takes_seed {
        vec![CoValue::Int(seed as i64)]
    } else {
        Vec::new()
    };
    let v = h
        .machine
        .call(&mut h.fiber, id, args)
        .unwrap_or_else(|p| panic!("the constructor {name}: {}", p.message));
    if record {
        h.keep(&v);
    }
    v
}

fn new_session(
    h: &mut Harness,
    spec: &Spec<'_>,
    kinds: &[Kind],
    variant: Variant,
    seed: u64,
) -> Result<Session, String> {
    let mut s = Session {
        a: Vec::new(),
        b: Vec::new(),
        act: None,
    };
    let mut first_of: Vec<(Kind, usize)> = Vec::new();
    for (i, k) in kinds.iter().enumerate() {
        let alias = if variant == Variant::Alias {
            first_of.iter().find(|(k2, _)| k2 == k).map(|(_, j)| *j)
        } else {
            None
        };
        let (a, b) = match k {
            _ if k.is_scalar() => (None, None),
            _ if alias.is_some() => {
                let j = alias.expect("an alias");
                (s.a[j].clone(), s.b[j].clone())
            }
            Kind::Int | Kind::Trips | Kind::Float | Kind::F32 | Kind::Narrow(_) | Kind::Bool => {
                unreachable!("a scalar is handled above")
            }
            Kind::Buf(e) => {
                let len = if variant == Variant::Empty { 0 } else { 8 };
                let sd = seed ^ (i as u64) << 8;
                let (x, y) = (make_buf(*e, len, sd), make_buf(*e, len, sd));
                if variant == Variant::Frozen {
                    x.freeze();
                    y.freeze();
                }
                (Some(Arg::Buf(x)), Some(Arg::Buf(y)))
            }
            Kind::Made(m) => {
                let name = spec.makers[*m];
                let sd = seed ^ (i as u64) << 8;
                let x = call_maker(h, name, sd, true);
                let activated = spec.activate == Some(name) && s.act.is_none();
                let y = if activated {
                    activate_root(h, &mut s, name, sd)?
                } else {
                    call_maker(h, name, sd, true)
                };
                if variant == Variant::Frozen && !activated {
                    colibri_core::heap::freeze_deep(&x);
                    colibri_core::heap::freeze_deep(&y);
                }
                (Some(Arg::Ref(x)), Some(Arg::Ref(y)))
            }
        };
        if !k.is_scalar() {
            first_of.push((k.clone(), i));
        }
        s.a.push(a);
        s.b.push(b);
    }
    // A program that reads module values has the const table of an activation even when no
    // parameter is the root.
    if let (Some(name), None) = (spec.activate, &s.act) {
        activate_root(h, &mut s, name, seed)?;
    }
    Ok(s)
}

/// Makes the root `name` for the compiled side and activates it (see [`Spec::activate`]); the
/// session holds the activation, and the block of the harness points at its const table. Gives the
/// activated root.
fn activate_root(
    h: &mut Harness,
    s: &mut Session,
    name: &str,
    seed: u64,
) -> Result<CoValue, String> {
    // Through the machine without a record of the harness (the count check of `activate`
    // would see it).
    let y = call_maker(h, name, seed, false);
    let opts = ActivateOptions {
        const_globals: h.compiled.consts.clone(),
        ..Default::default()
    };
    let act = activate(&mut h.machine, &mut h.fiber, &h.program, y, opts)
        .map_err(|e| format!("activate refused the graph of {name}: {e:?}"))?;
    h.consts = act.const_entries().as_ptr();
    let root = act.root().expect("live").clone();
    s.act = Some(act);
    Ok(root)
}

// ---- the calls ----

fn describe(args: &[Arg]) -> String {
    let mut s = String::new();
    for a in args {
        match a {
            Arg::Int(i) => write!(s, " {i}"),
            Arg::U64(u) => write!(s, " {u}u64"),
            Arg::F32(f) => write!(s, " {f:?}f32[{:#010x}]", f.to_bits()),
            Arg::Float(f) => write!(s, " {f:?}[{:#018x}]", f.to_bits()),
            Arg::Bool(b) => write!(s, " {b}"),
            Arg::Ref(_) => write!(s, " <ref>"),
            Arg::Buf(_) => write!(s, " <buf>"),
            Arg::View(..) => write!(s, " <view>"),
            Arg::Io(_) => write!(s, " <io>"),
        }
        .expect("a string");
    }
    s
}

fn same_outcome(a: &Outcome, b: &Outcome, loose: bool) -> bool {
    a == b
        || (loose
            && match (a, b) {
                (Outcome::Float(x), Outcome::Float(y)) => {
                    f64::from_bits(*x).is_nan() && f64::from_bits(*y).is_nan()
                }
                (Outcome::F32(x), Outcome::F32(y)) => {
                    f32::from_bits(*x).is_nan() && f32::from_bits(*y).is_nan()
                }
                _ => false,
            })
}

fn state_of(args: &[Option<Arg>], holds: &[SlotHold], loose: bool) -> Vec<u64> {
    let vals: Vec<CoValue> = args
        .iter()
        .flatten()
        .map(|a| match a {
            Arg::Ref(v) => v.clone(),
            Arg::Buf(b) => CoValue::Buf(Rc::clone(b)),
            other => panic!("not a reference argument: {other:?}"),
        })
        .collect();
    graph_bits(&vals, holds, loose)
}

/// One call on both sides. `Ok(true)` when it faulted in both, the same fault.
fn one_call(
    h: &mut Harness,
    spec: &Spec<'_>,
    name: &str,
    scalars: &[Arg],
    kinds: &[Kind],
    s: &Session,
    r: &mut Report,
) -> bool {
    let build = |side: &[Option<Arg>]| -> Vec<Arg> {
        let mut next = scalars.iter();
        kinds
            .iter()
            .zip(side)
            .map(|(k, a)| match (k, a) {
                (k, _) if k.is_scalar() => next
                    .next()
                    .expect("a scalar for each scalar parameter")
                    .clone(),
                (_, Some(a)) => a.clone(),
                (_, None) => unreachable!("a reference parameter has an argument"),
            })
            .collect()
    };
    let args_a = build(&s.a);
    let args_b = build(&s.b);
    let (want, message) = h.interpret_detail(name, &args_a);
    let (got, io) = h.run_compiled(name, &args_b);
    r.calls += 1;
    let at = |r: &mut Report, kind: Miss, why: String| {
        r.miss(kind, format!("{name}({}): {why}", describe(&args_a)));
    };
    if !same_outcome(&got, &want, spec.loose) {
        let kind = match (&got, &want) {
            (Outcome::Fault(_), Outcome::Fault(_)) => Miss::Fault,
            _ => Miss::Result,
        };
        at(r, kind, format!("compiled {got:?}, interpreter {want:?}"));
        return matches!(want, Outcome::Fault(_)) || matches!(got, Outcome::Fault(_));
    }
    if let (Outcome::Fault(o), Some(message)) = (&want, &message) {
        r.faults += 1;
        if let Some(n) = r.fault_codes.get_mut(o.code as usize) {
            *n += 1;
        }
        let f = io.fault;
        if f.code != o.code {
            at(
                r,
                Miss::Fault,
                format!(
                    "fault code {} against {}",
                    fault_name(f.code),
                    fault_name(o.code)
                ),
            );
        }
        let fname = &h.program.fns[f.fn_id as usize].name;
        if *fname != o.function || f.line != o.line {
            at(
                r,
                Miss::Fault,
                format!(
                    "fault at {fname}:{} against {}:{}",
                    f.line, o.function, o.line
                ),
            );
        }
        match expected_aux(o.code, message, &h.compiled.literals) {
            Ok(aux) if aux == f.aux => {}
            Ok(aux) => at(
                r,
                Miss::Aux,
                format!("fault aux {:#x} against {aux:#x} ({message})", f.aux),
            ),
            Err(e) => at(r, Miss::Aux, e),
        }
        return true;
    }
    if io.fault.code != FAULT_NONE {
        at(
            r,
            Miss::Result,
            format!(
                "the block has the fault {} on a call that returned",
                fault_name(io.fault.code)
            ),
        );
    }
    let holds = s.act.as_ref().map_or(&[][..], |a| a.slots());
    let (sa, sb) = (
        state_of(&s.a, &[], spec.loose),
        state_of(&s.b, holds, spec.loose),
    );
    r.states += usize::from(!sa.is_empty());
    if sa != sb {
        at(
            r,
            Miss::State,
            "the state the call left differs".to_string(),
        );
    }
    false
}

/// The inputs of one call: every combination of the pools when there are at most `cap`, else a
/// sample of `cap` of them (each value of each pool against the first of the others, then
/// pseudo-random ones from `seed`).
fn combos(kinds: &[Kind], cap: usize, seed: u64) -> Vec<Vec<Arg>> {
    let pools: Vec<Vec<Arg>> = kinds
        .iter()
        .filter_map(|k| match k {
            Kind::Int => Some(DIFF_INTS.iter().map(|&i| Arg::Int(i)).collect()),
            Kind::Trips => Some(TRIPS.iter().map(|&i| Arg::Int(i)).collect()),
            Kind::Float => Some(DIFF_FLOATS.iter().map(|&f| Arg::Float(f)).collect()),
            Kind::F32 => Some(
                DIFF_F32
                    .iter()
                    .map(|&b| Arg::F32(f32::from_bits(b)))
                    .collect(),
            ),
            Kind::Narrow(ty) => Some(
                narrow_edges(*ty)
                    .into_iter()
                    .map(|v| narrow_arg(*ty, v))
                    .collect(),
            ),
            Kind::Bool => Some(vec![Arg::Bool(false), Arg::Bool(true)]),
            _ => None,
        })
        .collect();
    let total = pools
        .iter()
        .try_fold(1usize, |n, p| n.checked_mul(p.len()))
        .unwrap_or(usize::MAX);
    let pick = |mut n: usize| -> Vec<Arg> {
        pools
            .iter()
            .map(|p| {
                let a = p[n % p.len()].clone();
                n /= p.len();
                a
            })
            .collect()
    };
    if total <= cap {
        return (0..total).map(pick).collect();
    }
    // Each pool's every value once against the first value of the others, the pools in turn
    // (the first values of every pool, then the second ones, ...), then at random. When that
    // sweep is more than half of `cap` (the generated programs: 16 calls), only its first half
    // of `cap` is kept and the rest is random, so that every parameter varies: a sweep of the
    // first pool alone would fill `cap` and leave the others at their first value.
    let mut out: Vec<Vec<Arg>> = Vec::new();
    let longest = pools.iter().map(Vec::len).max().unwrap_or(0);
    for j in 0..longest {
        for (i, p) in pools.iter().enumerate() {
            // The corner of the first values once.
            if j == 0 && i > 0 {
                continue;
            }
            if let Some(v) = p.get(j) {
                let mut c: Vec<Arg> = pools.iter().map(|q| q[0].clone()).collect();
                c[i] = v.clone();
                out.push(c);
            }
        }
    }
    if out.len() > cap / 2 {
        out.truncate((cap / 2).max(1));
    }
    let mut z = seed;
    while out.len() < cap {
        z = mix(z);
        out.push(
            pools
                .iter()
                .map(|p| {
                    z = mix(z);
                    p[(z % p.len() as u64) as usize].clone()
                })
                .collect(),
        );
    }
    out.truncate(cap.max(1));
    out
}

/// Runs every root of `spec` in `h` over its inputs in each variant that applies to its
/// parameters.
pub(super) fn run_in(h: &mut Harness, spec: &Spec<'_>) -> Report {
    let mut r = Report::default();
    let name_of = |f: colibri_check::hir::FnId| h.program.fns[f.0 as usize].name.clone();
    r.inlined = h
        .compiled
        .inlined
        .iter()
        .map(|(a, b)| (name_of(*a), name_of(*b)))
        .collect();
    r.promoted = h
        .compiled
        .promoted
        .iter()
        .map(|(f, s)| (name_of(*f), *s))
        .collect();
    for name in spec.roots {
        // A root that gives a reference is compiled (a callee, a root of the object) but not called:
        // the harness compares what a call returns, and a reference is not a value of it.
        let ret = &h.program.fns[h.fn_id(name).0 as usize].sig.ret;
        if !matches!(ret, Ty::Unit | Ty::Int(_) | Ty::Float | Ty::F32 | Ty::Bool) {
            r.not_called.push(name.to_string());
            continue;
        }
        let kinds = kinds_of(h, name, spec.makers);
        let refs = kinds
            .iter()
            .filter(|k| matches!(k, Kind::Made(_) | Kind::Buf(_)))
            .count();
        let bufs = kinds.iter().any(|k| matches!(k, Kind::Buf(_)));
        let aliasable = kinds
            .iter()
            .enumerate()
            .any(|(i, k)| matches!(k, Kind::Made(_) | Kind::Buf(_)) && kinds[..i].contains(k));
        let mut variants = vec![Variant::Plain];
        if bufs {
            variants.push(Variant::Empty);
        }
        if aliasable {
            variants.push(Variant::Alias);
        }
        if refs > 0 && spec.activate.is_none() {
            variants.push(Variant::Frozen);
        }
        let (mut fa, mut ok) = (0, 0);
        for (vi, variant) in variants.iter().enumerate() {
            let seed = mix(spec.seed ^ (vi as u64) << 32 ^ name.len() as u64);
            let cap = if *variant == Variant::Plain {
                spec.cap
            } else {
                spec.cap / 4 + 1
            };
            let mut session = match new_session(h, spec, &kinds, *variant, seed) {
                Ok(s) => s,
                Err(e) => {
                    r.mismatch(format!("{name}: {e}"));
                    continue;
                }
            };
            let calls: Vec<Vec<Arg>> = combos(&kinds, cap, seed)
                .into_iter()
                .flat_map(|c| std::iter::repeat_n(c, spec.repeat.max(1)))
                .collect();
            for scalars in calls {
                let faulted = one_call(h, spec, name, &scalars, &kinds, &session, &mut r);
                if faulted {
                    fa += 1;
                    // The graph of a faulted call is not reused (8.3), and not compared (7.6).
                    session.finish(h, spec.loose);
                    session = match new_session(h, spec, &kinds, *variant, seed) {
                        Ok(s) => s,
                        Err(e) => {
                            r.mismatch(format!("{name}: {e}"));
                            break;
                        }
                    };
                } else {
                    ok += 1;
                }
            }
            // The state after `deactivate` is the interpreter's replay's (7.6).
            if !session.finish(h, spec.loose) {
                r.miss(
                    Miss::State,
                    format!("{name}: the state handed back by deactivate differs"),
                );
            }
        }
        r.per_fn.push((name.to_string(), fa, ok));
    }
    r
}

/// Compiles `src` with `spec.roots` and runs it (see [`run_in`]), with the host `setup` (its
/// compiler options are replaced by `spec.options`). A program that does not compile is a report
/// with one disagreement.
pub(super) fn run_program(src: &str, spec: &Spec<'_>, mut setup: Setup) -> Report {
    setup.options = spec.options.clone();
    match Harness::build(&setup, src, spec.roots) {
        Ok(mut h) => run_in(&mut h, spec),
        Err(e) => {
            let mut r = Report::default();
            r.mismatch(format!("the program does not compile: {e}"));
            r
        }
    }
}

// ---- generated programs ----

/// Runs a generated program (`diff_gen`): each function over a few edge inputs, in each variant of
/// its arguments. A panic of the harness (a program that does not check, or one with a fault the
/// harness has no code for) is a disagreement of the report, with its text.
pub(super) fn run_generated(g: &super::diff_gen::Generated, seed: u64) -> Report {
    let options = crate::aot::Options::default();
    let mut r = run_generated_with(g, seed, options.clone());
    // The same program with no call inlined, with every call inlined that the growth limit
    // allows, and with no promotion of fields: each is the interpreter's (the report's counts
    // are the first run's).
    for (what, inline, promote) in [
        ("without inlining", 0, true),
        ("inlining everything", u16::MAX, true),
        ("without promotion", crate::aot::INLINE_MAX, false),
        ("inlining everything, without promotion", u16::MAX, false),
    ] {
        let other = run_generated_with(
            g,
            seed,
            crate::aot::Options {
                inline,
                promote,
                ..options.clone()
            },
        );
        r.absorb(what, other);
    }
    r
}

/// [`run_generated`] with the compiler's options (the positive controls give a mutation).
pub(super) fn run_generated_with(
    g: &super::diff_gen::Generated,
    seed: u64,
    options: crate::aot::Options,
) -> Report {
    let roots: Vec<&str> = g.roots.iter().map(String::as_str).collect();
    let mut spec = Spec::new(&roots, &g.makers);
    spec.cap = 16;
    spec.seed = seed;
    spec.options = options;
    // A program that reads the const table runs on an activated graph.
    spec.activate = g.activate;
    // The bulk kernels: NaN against NaN, see the module documentation.
    spec.loose = g.loose;
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_program(&g.src, &spec, Setup::default())
    }))
    .unwrap_or_else(|e| {
        let why = e
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_string()))
            .unwrap_or_default();
        let mut r = Report::default();
        r.mismatch(format!("the harness panicked: {why}"));
        r
    })
}

/// The door of the `aot_diff` fuzz target (feature `aot-fuzz`): the bytes are the choices of the
/// program generator; the program runs compiled and in the interpreter, and any disagreement, or
/// a program the compiler refuses, is a panic that names the program.
#[cfg(feature = "aot-fuzz")]
pub fn fuzz_one(data: &[u8]) {
    let (g, _) = super::diff_gen::program(super::diff_gen::Rng::from_bytes(data));
    let seed = data.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    let r = run_generated(&g, seed);
    assert!(
        r.mismatch_count == 0,
        "compiled code and the interpreter differ ({} disagreements):\n{}\n--- program\n{}",
        r.mismatch_count,
        r.mismatches.join("\n"),
        g.src
    );
}

#[cfg(test)]
mod tests {
    use super::{Kind, combos};

    /// With the 16 calls of a generated program's function, every scalar parameter takes more
    /// than one value (a sweep of the first parameter's 24 values filled the 16 calls, and the
    /// others kept their first value: a float after an int was always `0.0`).
    #[test]
    fn a_small_sample_varies_every_parameter() {
        for kinds in [
            vec![Kind::Int, Kind::Float, Kind::Bool],
            vec![Kind::Float, Kind::Int],
            vec![Kind::Bool, Kind::Float, Kind::Float],
        ] {
            for cap in [5, 16] {
                let calls = combos(&kinds, cap, 7);
                assert_eq!(calls.len(), cap);
                for i in 0..kinds.len() {
                    let first = format!("{:?}", calls[0][i]);
                    assert!(
                        calls.iter().any(|c| format!("{:?}", c[i]) != first),
                        "{kinds:?} with {cap} calls: parameter {i} is always {first}"
                    );
                }
                assert!(calls.iter().all(|c| c.len() == kinds.len()));
            }
        }
    }
}
