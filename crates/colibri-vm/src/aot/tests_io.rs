//! Io classes in compiled code (core row 21): a host class declared `@io` in its interface is the
//! hidden `io` pointer in compiled code, its `@io(accessor)` methods are inline loads from the
//! `IoBlock` (an index is compared with its count first), and its other realtime methods are
//! shims with the receiver dropped. The interpreter runs the same program with a Rust
//! implementation of the class behind each method, and the two must agree.

use std::rc::Rc;

use colibri_core::buf::{BufObj, ElemKind};
use colibri_core::host::HostFault;
use colibri_core::hostheap::HostRef;
use colibri_core::value::Value as CoValue;
use colibri_rt_abi::{
    EventBlock, FAULT_BOUNDS, FAULT_NONE, IoBlock, RtShim, ShimTy, TransportBlock,
};

use super::harness::{Arg, Harness, Outcome, Setup, host_env};
use crate::host::HostImpl;

/// The interface: one method for each accessor (several for `event_id`), a shim with the receiver
/// dropped, a method that is neither, and a host class that is not an io class.
const BODY: &str = "\
@io @host class Io {}
impl Io {
    @io(frames) fn frames(self) -> int
    @io(in_channels) fn in_channels(self) -> int
    @io(out_channels) fn out_channels(self) -> int
    @io(side_channels) fn side_channels(self) -> int
    @io(event_count) fn count(self) -> int
    @io(input) fn input(self, c: int) -> Slice[f32]
    @io(sidechain) fn sidechain(self, c: int) -> Slice[f32]
    @io(output) fn output(self, c: int) -> SliceMut[f32]
    @io(is_constant) fn is_constant(self, c: int) -> bool
    @io(event_kind) fn kind(self, e: int) -> int
    @io(event_time) fn time(self, e: int) -> int
    @io(event_id) fn key(self, e: int) -> int
    @io(event_id) fn param_id(self, e: int) -> int
    @io(event_id) @realtime fn cc(self, e: int) -> int
    @io(event_chan) fn channel(self, e: int) -> int
    @io(event_value) fn value(self, e: int) -> float
    @io(transport_valid) fn transport_valid(self) -> int
    @io(sig_num) fn sig_num(self) -> int
    @io(sig_den) fn sig_den(self) -> int
    @io(tempo) fn tempo(self) -> float
    @io(beat_position) fn beat(self) -> float
    @io(bar_start) fn bar(self) -> float
    @realtime fn bump(self, k: int, x: float, up: bool) -> float
    @realtime fn note(self)
    fn slow(self) -> int
}
@io @host class Ev {}
impl Ev {
    @io(event_count) fn count(self) -> int
    @io(event_id) fn key(self, e: int) -> int
}
@host class Plain {}
impl Plain {
    @realtime fn n(self) -> int
}
@realtime fn take(io: Io, x: int) -> int
@host class Other {}
impl Other {
    @realtime fn peek(io: Io, k: int) -> int
}
fn make_io() -> Io
fn make_ev() -> Ev
";

const FRAMES: usize = 8;
const IN_CH: usize = 2;
const OUT_CH: usize = 3;
const SIDE_CH: usize = 1;
const EVENTS: usize = 3;

/// What the test host puts in the block, and what the interpreter's implementations read.
/// The vectors own the memory the pointer arrays of the block point into.
#[allow(dead_code)]
struct Data {
    inputs: Vec<Vec<f32>>,
    outputs: Vec<Vec<f32>>,
    side: Vec<Vec<f32>>,
    in_ptrs: Vec<*const f32>,
    out_ptrs: Vec<*mut f32>,
    side_ptrs: Vec<*const f32>,
    constant_in: u64,
    kind: [u8; EVENTS],
    time: [u32; EVENTS],
    id: [i32; EVENTS],
    chan: [i32; EVENTS],
    value: [f64; EVENTS],
    transport: TransportBlock,
    /// The same channels as the interpreter's buffers (what `input(c)` gives there).
    ibufs: Vec<Rc<BufObj>>,
    obufs: Vec<Rc<BufObj>>,
    sbufs: Vec<Rc<BufObj>>,
}

fn buf_of(v: &[f32]) -> Rc<BufObj> {
    let b = BufObj::zeroed(ElemKind::F32, v.len()).expect("a small buffer");
    for (i, x) in v.iter().enumerate() {
        b.set(i as i64, &CoValue::F32(*x)).expect("an f32");
    }
    b
}

impl Data {
    fn new() -> Rc<Data> {
        let chan = |n: usize, f: &dyn Fn(usize, usize) -> f32| -> Vec<Vec<f32>> {
            (0..n)
                .map(|c| (0..FRAMES).map(|i| f(c, i)).collect())
                .collect()
        };
        let inputs = chan(IN_CH, &|c, i| (c * 10 + i) as f32 * 0.25 - 1.0);
        let mut outputs = chan(OUT_CH, &|_, _| 0.0);
        let side = chan(SIDE_CH, &|_, i| 100.0 + i as f32);
        let in_ptrs = inputs.iter().map(|v| v.as_ptr()).collect();
        let out_ptrs = outputs.iter_mut().map(|v| v.as_mut_ptr()).collect();
        let side_ptrs = side.iter().map(|v| v.as_ptr()).collect();
        let (ibufs, obufs, sbufs) = (
            inputs.iter().map(|v| buf_of(v)).collect(),
            outputs.iter().map(|v| buf_of(v)).collect(),
            side.iter().map(|v| buf_of(v)).collect(),
        );
        Rc::new(Data {
            inputs,
            outputs,
            side,
            in_ptrs,
            out_ptrs,
            side_ptrs,
            constant_in: 0b10,
            kind: [1, 200, 255],
            time: [0, 5, u32::MAX],
            id: [60, -1, i32::MIN],
            chan: [0, 3, -7],
            value: [0.5, -2.0, 1.0e300],
            transport: TransportBlock {
                valid: 3,
                tempo: 123.5,
                beat_position: 4.25,
                bar_start: 4.0,
                sig_num: 3,
                sig_den: u32::MAX,
            },
            ibufs,
            obufs,
            sbufs,
        })
    }

    /// The block the compiled calls get (the pointers are into `self`, which the closure keeps).
    fn fill(self: &Rc<Data>) -> Rc<dyn Fn(&mut IoBlock)> {
        let d = Rc::clone(self);
        Rc::new(move |io: &mut IoBlock| {
            io.frames = FRAMES as u32;
            io.in_channels = IN_CH as u32;
            io.out_channels = OUT_CH as u32;
            io.side_channels = SIDE_CH as u32;
            io.constant_in = d.constant_in;
            io.inputs = d.in_ptrs.as_ptr();
            io.outputs = d.out_ptrs.as_ptr();
            io.sidechain = d.side_ptrs.as_ptr();
            io.events = EventBlock {
                count: EVENTS as u32,
                kind: d.kind.as_ptr(),
                time: d.time.as_ptr(),
                id: d.id.as_ptr(),
                chan: d.chan.as_ptr(),
                value: d.value.as_ptr(),
            };
            io.transport = d.transport;
        })
    }
}

fn bounds(i: i64, n: usize) -> HostFault {
    HostFault::Panic(format!("index {i} is out of bounds (length {n})"))
}

fn fault_if_outside(i: i64, n: usize) -> Result<usize, HostFault> {
    if i < 0 || i as usize >= n {
        Err(bounds(i, n))
    } else {
        Ok(i as usize)
    }
}

/// A shim: it reads the block it is given, so a test sees that the receiver was dropped and the
/// block passed first.
extern "C" fn bump(io: *mut IoBlock, k: i64, x: f64, up: bool) -> f64 {
    // SAFETY: the compiled caller passes its own live block.
    let frames = unsafe { (*io).frames };
    let sign = if up { 1.0 } else { -1.0 };
    x + sign * (f64::from(frames) * k as f64)
}

extern "C" fn note(io: *mut IoBlock) {
    // SAFETY: as above; the shim leaves a mark in a field the test reads back.
    unsafe { (*io).out_events_mark() };
}

trait Mark {
    fn out_events_mark(&mut self);
}

impl Mark for IoBlock {
    /// The `budget` is the one word of the block that the tests do not use for anything else.
    fn out_events_mark(&mut self) {
        self.budget = 4242;
    }
}

fn shim(ptr: *const (), params: &'static [ShimTy], ret: ShimTy) -> RtShim {
    RtShim { ptr, params, ret }
}

/// The interpreter's side of the class: reads `d` as the block does.
fn setup(d: &Rc<Data>) -> Setup {
    let imp = |d: &Rc<Data>, f: fn(&Data, &[CoValue]) -> Result<CoValue, HostFault>| -> HostImpl {
        let d = Rc::clone(d);
        Rc::new(move |_m, _f, args| f(&d, args))
    };
    fn at(a: &[CoValue]) -> i64 {
        match a[1] {
            CoValue::Int(i) => i,
            _ => panic!("an index"),
        }
    }
    Setup {
        host: Some(host_env(BODY)),
        impls: vec![
            ("Io.frames", imp(d, |_, _| Ok(CoValue::Int(FRAMES as i64)))),
            (
                "Io.input",
                imp(d, |d, a| {
                    let c = fault_if_outside(at(a), IN_CH)?;
                    Ok(CoValue::Buf(Rc::clone(&d.ibufs[c])))
                }),
            ),
            (
                "Io.sidechain",
                imp(d, |d, a| {
                    let c = fault_if_outside(at(a), SIDE_CH)?;
                    Ok(CoValue::Buf(Rc::clone(&d.sbufs[c])))
                }),
            ),
            (
                "Io.output",
                imp(d, |d, a| {
                    let c = fault_if_outside(at(a), OUT_CH)?;
                    Ok(CoValue::Buf(Rc::clone(&d.obufs[c])))
                }),
            ),
            (
                "Io.in_channels",
                imp(d, |_, _| Ok(CoValue::Int(IN_CH as i64))),
            ),
            (
                "Io.out_channels",
                imp(d, |_, _| Ok(CoValue::Int(OUT_CH as i64))),
            ),
            (
                "Io.side_channels",
                imp(d, |_, _| Ok(CoValue::Int(SIDE_CH as i64))),
            ),
            ("Io.count", imp(d, |_, _| Ok(CoValue::Int(EVENTS as i64)))),
            (
                "Io.is_constant",
                imp(d, |d, a| {
                    let c = fault_if_outside(at(a), IN_CH)?;
                    Ok(CoValue::Bool(d.constant_in >> c & 1 == 1))
                }),
            ),
            (
                "Io.kind",
                imp(d, |d, a| {
                    Ok(CoValue::Int(i64::from(
                        d.kind[fault_if_outside(at(a), EVENTS)?],
                    )))
                }),
            ),
            (
                "Io.time",
                imp(d, |d, a| {
                    Ok(CoValue::Int(i64::from(
                        d.time[fault_if_outside(at(a), EVENTS)?],
                    )))
                }),
            ),
            (
                "Io.key",
                imp(d, |d, a| {
                    Ok(CoValue::Int(i64::from(
                        d.id[fault_if_outside(at(a), EVENTS)?],
                    )))
                }),
            ),
            (
                "Io.param_id",
                imp(d, |d, a| {
                    Ok(CoValue::Int(i64::from(
                        d.id[fault_if_outside(at(a), EVENTS)?],
                    )))
                }),
            ),
            (
                "Io.cc",
                imp(d, |d, a| {
                    Ok(CoValue::Int(i64::from(
                        d.id[fault_if_outside(at(a), EVENTS)?],
                    )))
                }),
            ),
            (
                "Io.channel",
                imp(d, |d, a| {
                    Ok(CoValue::Int(i64::from(
                        d.chan[fault_if_outside(at(a), EVENTS)?],
                    )))
                }),
            ),
            (
                "Io.value",
                imp(d, |d, a| {
                    Ok(CoValue::Float(d.value[fault_if_outside(at(a), EVENTS)?]))
                }),
            ),
            (
                "Io.transport_valid",
                imp(d, |d, _| Ok(CoValue::Int(i64::from(d.transport.valid)))),
            ),
            (
                "Io.sig_num",
                imp(d, |d, _| Ok(CoValue::Int(i64::from(d.transport.sig_num)))),
            ),
            (
                "Io.sig_den",
                imp(d, |d, _| Ok(CoValue::Int(i64::from(d.transport.sig_den)))),
            ),
            (
                "Io.tempo",
                imp(d, |d, _| Ok(CoValue::Float(d.transport.tempo))),
            ),
            (
                "Io.beat",
                imp(d, |d, _| Ok(CoValue::Float(d.transport.beat_position))),
            ),
            (
                "Io.bar",
                imp(d, |d, _| Ok(CoValue::Float(d.transport.bar_start))),
            ),
            (
                "Io.bump",
                imp(d, |_, a| match (&a[1], &a[2], &a[3]) {
                    (CoValue::Int(k), CoValue::Float(x), CoValue::Bool(up)) => {
                        let sign = if *up { 1.0 } else { -1.0 };
                        Ok(CoValue::Float(x + sign * (FRAMES as f64 * *k as f64)))
                    }
                    _ => unreachable!(),
                }),
            ),
            ("Io.note", imp(d, |_, _| Ok(CoValue::Unit))),
            ("Io.slow", imp(d, |_, _| Ok(CoValue::Int(1)))),
            ("Ev.count", imp(d, |_, _| Ok(CoValue::Int(EVENTS as i64)))),
            (
                "Ev.key",
                imp(d, |d, a| {
                    Ok(CoValue::Int(i64::from(
                        d.id[fault_if_outside(at(a), EVENTS)?],
                    )))
                }),
            ),
            ("Plain.n", imp(d, |_, _| Ok(CoValue::Int(2)))),
            ("take", imp(d, |_, _| Ok(CoValue::Int(3)))),
            ("Other.peek", imp(d, |_, _| Ok(CoValue::Int(4)))),
            (
                "make_io",
                imp(d, |_, _| {
                    Ok(CoValue::Host(Rc::new(HostRef {
                        ty: colibri_check::types::TypeId(0),
                        index: 0,
                        generation: 0,
                    })))
                }),
            ),
        ],
        shims: vec![
            (
                "bump",
                shim(
                    bump as *const (),
                    &[ShimTy::Int, ShimTy::Float, ShimTy::Bool],
                    ShimTy::Float,
                ),
            ),
            ("note", shim(note as *const (), &[], ShimTy::Unit)),
        ],
        ..Setup::default()
    }
}

/// The program: a function for each accessor, taking the io value (and the index).
const SRC: &str = r#"
@realtime fn t_frames(io: Io) -> int => io.frames()
@realtime fn t_in(io: Io) -> int => io.in_channels()
@realtime fn t_out(io: Io) -> int => io.out_channels()
@realtime fn t_side(io: Io) -> int => io.side_channels()
@realtime fn t_count(io: Io) -> int => io.count()
@realtime fn t_const(io: Io, c: int) -> bool => io.is_constant(c)
@realtime fn t_kind(io: Io, e: int) -> int => io.kind(e)
@realtime fn t_time(io: Io, e: int) -> int => io.time(e)
@realtime fn t_key(io: Io, e: int) -> int => io.key(e)
@realtime fn t_param(io: Io, e: int) -> int => io.param_id(e)
@realtime fn t_cc(io: Io, e: int) -> int => io.cc(e)
@realtime fn t_chan(io: Io, e: int) -> int => io.channel(e)
@realtime fn t_value(io: Io, e: int) -> float => io.value(e)
@realtime fn t_valid(io: Io) -> int => io.transport_valid()
@realtime fn t_num(io: Io) -> int => io.sig_num()
@realtime fn t_den(io: Io) -> int => io.sig_den()
@realtime fn t_tempo(io: Io) -> float => io.tempo()
@realtime fn t_beat(io: Io) -> float => io.beat()
@realtime fn t_bar(io: Io) -> float => io.bar()
@realtime fn t_view_len(io: Io, c: int, which: int) -> int {
    if which == 0 { return io.input(c).len() }
    if which == 1 { return io.sidechain(c).len() }
    return io.output(c).len()
}
@realtime fn t_in_at(io: Io, c: int, i: int) -> float => float(io.input(c)[i])
@realtime fn t_side_at(io: Io, c: int, i: int) -> float => float(io.sidechain(c)[i])
@realtime fn t_set_out(io: Io, c: int, i: int, x: float) {
    let out = io.output(c)
    out[i] = f32(x)
}
@realtime fn t_gain(io: Io, g: float) {
    let inp = io.input(0)
    let out = io.output(1)
    for i in 0..io.frames() {
        out[i] = f32(float(inp[i]) * g)
    }
}
@realtime fn t_bump(io: Io, k: int, x: float, up: bool) -> float => io.bump(k, x, up)
@realtime fn t_note(io: Io) -> int {
    io.note()
    return io.frames()
}
@realtime fn t_two(a: Io, b: Io) -> int => a.frames() + b.in_channels()
@realtime fn inner(io: Io, e: int) -> int => io.key(e) + io.time(e)
@realtime fn t_pass(io: Io, e: int) -> int {
    let same = io
    return inner(same, e) + inner(io, e)
}
@realtime fn t_plain_after(io: Io) -> int => io.frames() + 1
class Proc { n: int = 5 }
impl Proc {
    @realtime fn process(self, io: Io, ev: Ev) -> int {
        let mut sum = self.n
        for e in 0..ev.count() {
            sum += ev.key(e)
        }
        return sum + io.frames()
    }
    @realtime fn reset(self, io: Io) { }
}
fn new_proc() -> Proc => Proc { n: 5 }
"#;

struct Rig {
    h: Harness,
    d: Rc<Data>,
    io: CoValue,
}

fn rig(roots: &[&str]) -> Rig {
    let d = Data::new();
    let mut h = Harness::build(&setup(&d), SRC, roots).unwrap_or_else(|e| panic!("{e}"));
    h.io_fill = Some(d.fill());
    let ty = h
        .program
        .types
        .iter()
        .position(|t| t.name == "Io")
        .expect("the class");
    let io = CoValue::Host(Rc::new(HostRef {
        ty: colibri_check::types::TypeId(ty as u32),
        index: 0,
        generation: 0,
    }));
    Rig { h, d, io }
}

const ALL: &[&str] = &[
    "t_frames",
    "t_in",
    "t_out",
    "t_side",
    "t_count",
    "t_const",
    "t_kind",
    "t_time",
    "t_key",
    "t_param",
    "t_cc",
    "t_chan",
    "t_value",
    "t_valid",
    "t_num",
    "t_den",
    "t_tempo",
    "t_beat",
    "t_bar",
    "t_view_len",
    "t_in_at",
    "t_side_at",
    "t_set_out",
    "t_gain",
    "t_bump",
    "t_note",
    "t_two",
    "t_pass",
    "t_plain_after",
    "Proc.process",
    "Proc.reset",
];

#[test]
fn every_argument_free_accessor_loads_its_field() {
    let mut r = rig(ALL);
    let io = r.io.clone();
    for (name, want) in [
        ("t_frames", Outcome::Int(FRAMES as i64)),
        ("t_in", Outcome::Int(IN_CH as i64)),
        ("t_out", Outcome::Int(OUT_CH as i64)),
        ("t_side", Outcome::Int(SIDE_CH as i64)),
        ("t_count", Outcome::Int(EVENTS as i64)),
        ("t_valid", Outcome::Int(3)),
        ("t_num", Outcome::Int(3)),
        // A `u32` field is zero-extended: the top bit does not make it negative.
        ("t_den", Outcome::Int(i64::from(u32::MAX))),
        ("t_tempo", Outcome::Float(123.5f64.to_bits())),
        ("t_beat", Outcome::Float(4.25f64.to_bits())),
        ("t_bar", Outcome::Float(4.0f64.to_bits())),
    ] {
        // `check` runs the interpreter too and asserts that the two agree.
        let got = r.h.check(name, &[Arg::Io(io.clone())]);
        assert_eq!(got, want, "{name}");
    }
}

#[test]
fn every_indexed_accessor_loads_element_i_of_its_array() {
    let mut r = rig(ALL);
    let io = r.io.clone();
    let args = |i: i64| vec![Arg::Io(io.clone()), Arg::Int(i)];
    for c in 0..IN_CH as i64 {
        let want = Outcome::Bool(r.d.constant_in >> c & 1 == 1);
        assert_eq!(r.h.check("t_const", &args(c)), want, "is_constant({c})");
    }
    for e in 0..EVENTS {
        let i = e as i64;
        let d = Rc::clone(&r.d);
        for (name, want) in [
            ("t_kind", Outcome::Int(i64::from(d.kind[e]))),
            // Zero-extended: `u32::MAX` stays positive; `id` and `chan` are sign-extended.
            ("t_time", Outcome::Int(i64::from(d.time[e]))),
            ("t_key", Outcome::Int(i64::from(d.id[e]))),
            ("t_param", Outcome::Int(i64::from(d.id[e]))),
            ("t_cc", Outcome::Int(i64::from(d.id[e]))),
            ("t_chan", Outcome::Int(i64::from(d.chan[e]))),
            ("t_value", Outcome::Float(d.value[e].to_bits())),
        ] {
            assert_eq!(r.h.check(name, &args(i)), want, "{name}({e})");
        }
    }
    // The widths are real: the last event has the values that tell them apart.
    assert_eq!(
        r.h.run_compiled("t_kind", &args(2)).0,
        Outcome::Int(255),
        "a `u8` is zero-extended"
    );
    assert_eq!(
        r.h.run_compiled("t_time", &args(2)).0,
        Outcome::Int(i64::from(u32::MAX))
    );
    assert_eq!(
        r.h.run_compiled("t_key", &args(2)).0,
        Outcome::Int(i64::from(i32::MIN)),
        "an `i32` is sign-extended"
    );
    assert_eq!(r.h.run_compiled("t_chan", &args(1)).0, Outcome::Int(3));
    assert_eq!(r.h.run_compiled("t_chan", &args(2)).0, Outcome::Int(-7));
}

/// The `aux` of a bounds fault: the length in the high 32 bits, the index in the low 32 as an
/// `i32`, saturated.
fn aux_of(len: usize, index: i64) -> i64 {
    let ix = index.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    ((len as i64) << 32) | i64::from(ix as u32)
}

#[test]
fn an_index_at_the_count_or_beyond_it_is_a_bounds_fault_for_every_indexed_accessor() {
    let mut r = rig(ALL);
    let io = r.io.clone();
    // (function, the count its index is bounded by, extra arguments after the index)
    let cases: &[(&str, usize, &[Arg])] = &[
        ("t_const", IN_CH, &[]),
        ("t_kind", EVENTS, &[]),
        ("t_time", EVENTS, &[]),
        ("t_key", EVENTS, &[]),
        ("t_param", EVENTS, &[]),
        ("t_cc", EVENTS, &[]),
        ("t_chan", EVENTS, &[]),
        ("t_value", EVENTS, &[]),
        ("t_view_len", IN_CH, &[Arg::Int(0)]),
        ("t_view_len", SIDE_CH, &[Arg::Int(1)]),
        ("t_view_len", OUT_CH, &[Arg::Int(2)]),
    ];
    for (name, count, rest) in cases {
        let which = match rest.first() {
            Some(Arg::Int(w)) => *w,
            _ => -1,
        };
        for index in [
            *count as i64,
            *count as i64 + 1,
            1000,
            i64::from(i32::MAX),
            i64::from(i32::MAX) + 5,
            1 << 40,
            i64::MAX,
            -1,
            i64::from(i32::MIN),
            i64::MIN,
        ] {
            let mut args = vec![Arg::Io(io.clone()), Arg::Int(index)];
            args.extend(rest.iter().cloned());
            // The interpreter's implementation panics out of bounds too: the same fault, in the
            // same function, on the same line.
            let got = r.h.check(name, &args);
            let Outcome::Fault(seen) = got else {
                panic!("{name}({index}) did not fault: {got:?}");
            };
            assert_eq!(seen.code, FAULT_BOUNDS);
            assert_eq!(seen.function, *name);
            let (_, io_block) = r.h.run_compiled(name, &args);
            assert_eq!(io_block.fault.code, FAULT_BOUNDS, "{name}({index})");
            assert_eq!(
                io_block.fault.fn_id,
                r.h.fn_id(name).0,
                "{name}({index}) {which}"
            );
            assert_eq!(io_block.fault.line, seen.line, "{name}({index})");
            assert!(io_block.fault.line > 0, "{name}({index}): a line");
            assert_eq!(
                io_block.fault.aux,
                aux_of(*count, index),
                "{name}({index}): length high, index low"
            );
        }
        // The last index in range does not fault.
        let mut args = vec![Arg::Io(io.clone()), Arg::Int(*count as i64 - 1)];
        args.extend(rest.iter().cloned());
        let (out, blk) = r.h.run_compiled(name, &args);
        assert!(!matches!(out, Outcome::Fault(_)), "{name}: {out:?}");
        assert_eq!(blk.fault.code, FAULT_NONE, "{name}");
    }
}

#[test]
fn the_views_are_the_channel_pointer_and_the_frames() {
    let mut r = rig(ALL);
    let io = r.io.clone();
    // The lengths are `frames`, whatever the channel.
    for (which, count) in [(0, IN_CH), (1, SIDE_CH), (2, OUT_CH)] {
        for c in 0..count as i64 {
            let got = r.h.run_compiled(
                "t_view_len",
                &[Arg::Io(io.clone()), Arg::Int(c), Arg::Int(which)],
            );
            assert_eq!(got.0, Outcome::Int(FRAMES as i64), "view {which} of {c}");
        }
    }
    // Element reads go through the channel's own pointer: input 0 and 1 differ, the sidechain is
    // its own array.
    for c in 0..IN_CH {
        for i in 0..FRAMES {
            let got = r.h.run_compiled(
                "t_in_at",
                &[Arg::Io(io.clone()), Arg::Int(c as i64), Arg::Int(i as i64)],
            );
            assert_eq!(
                got.0,
                Outcome::Float(f64::from(r.d.inputs[c][i]).to_bits()),
                "input {c}[{i}]"
            );
        }
    }
    for i in 0..FRAMES {
        let got = r.h.run_compiled(
            "t_side_at",
            &[Arg::Io(io.clone()), Arg::Int(0), Arg::Int(i as i64)],
        );
        assert_eq!(
            got.0,
            Outcome::Float(f64::from(100.0f32 + i as f32).to_bits())
        );
    }
    // A write through `output(c)` lands in the host's channel `c` (and in no other one).
    let mut out = vec![vec![0.0f32; FRAMES]; OUT_CH];
    let ptrs: Vec<*mut f32> = out.iter_mut().map(|v| v.as_mut_ptr()).collect();
    let (d, ptrs_ptr) = (Rc::clone(&r.d), ptrs.as_ptr());
    r.h.io_fill = Some(Rc::new({
        let base = d.fill();
        move |io: &mut IoBlock| {
            base(io);
            io.outputs = ptrs_ptr;
        }
    }));
    for c in 0..OUT_CH {
        let got = r.h.run_compiled(
            "t_set_out",
            &[
                Arg::Io(io.clone()),
                Arg::Int(c as i64),
                Arg::Int(c as i64 + 1),
                Arg::Float(c as f64 + 0.5),
            ],
        );
        assert_eq!(got.0, Outcome::Unit);
    }
    for (c, ch) in out.iter().enumerate() {
        for (i, x) in ch.iter().enumerate() {
            let want = if i == c + 1 { c as f32 + 0.5 } else { 0.0 };
            assert_eq!(*x, want, "output {c}[{i}]");
        }
    }
    // Out of range: a store index past the frames is the view's own bounds fault.
    let got = r.h.run_compiled(
        "t_set_out",
        &[
            Arg::Io(io.clone()),
            Arg::Int(0),
            Arg::Int(FRAMES as i64),
            Arg::Float(1.0),
        ],
    );
    assert!(matches!(got.0, Outcome::Fault(_)), "{:?}", got.0);
    assert_eq!(got.1.fault.aux, aux_of(FRAMES, FRAMES as i64));
}

#[test]
fn a_gain_loop_over_the_views_scales_the_input_into_the_output() {
    let mut r = rig(ALL);
    let io = r.io.clone();
    let g = 0.3f64;
    // Compiled: the block's `outputs[1]` is the host's memory.
    let mut out = vec![vec![7.0f32; FRAMES]; OUT_CH];
    let ptrs: Vec<*mut f32> = out.iter_mut().map(|v| v.as_mut_ptr()).collect();
    let (d, ptrs_ptr) = (Rc::clone(&r.d), ptrs.as_ptr());
    r.h.io_fill = Some(Rc::new({
        let base = d.fill();
        move |io: &mut IoBlock| {
            base(io);
            io.outputs = ptrs_ptr;
        }
    }));
    // The interpreter's implementation of the class writes the same loop into its own buffer.
    assert_eq!(
        r.h.interpret("t_gain", &[Arg::Io(io.clone()), Arg::Float(g)]),
        Outcome::Unit
    );
    let got = r.h.run_compiled("t_gain", &[Arg::Io(io), Arg::Float(g)]);
    assert_eq!(got.0, Outcome::Unit);
    assert_eq!(got.1.fault.code, FAULT_NONE);
    for i in 0..FRAMES {
        let want = (f64::from(r.d.inputs[0][i]) * g) as f32;
        assert_eq!(out[1][i].to_bits(), want.to_bits(), "frame {i}");
        let CoValue::F32(interpreted) = r.d.obufs[1].get(i as i64).unwrap() else {
            panic!("an f32 element");
        };
        assert_eq!(
            interpreted.to_bits(),
            want.to_bits(),
            "the interpreter, frame {i}"
        );
        // The other channels are untouched.
        assert_eq!(out[0][i], 7.0);
        assert_eq!(out[2][i], 7.0);
    }
}

#[test]
fn a_shim_method_of_an_io_class_gets_the_block_and_its_arguments_without_the_receiver() {
    let mut r = rig(ALL);
    let io = r.io.clone();
    let names: Vec<&str> = r.h.compiled.shims.iter().map(|s| s.name.as_str()).collect();
    assert!(
        names
            .iter()
            .all(|n| n.ends_with("Io.bump") || n.ends_with("Io.note")),
        "{names:?}"
    );
    let bump =
        r.h.compiled
            .shims
            .iter()
            .find(|s| s.name.ends_with("Io.bump"))
            .expect("recorded");
    // The receiver is not a parameter of the shim.
    assert_eq!(bump.params, [ShimTy::Int, ShimTy::Float, ShimTy::Bool]);
    assert_eq!(bump.ret, ShimTy::Float);
    let note =
        r.h.compiled
            .shims
            .iter()
            .find(|s| s.name.ends_with("Io.note"))
            .unwrap();
    assert_eq!((note.params.len(), note.ret), (0, ShimTy::Unit));
    for (k, x, up) in [(2, 1.5, true), (-3, 0.25, false), (0, 9.0, true)] {
        let args = [
            Arg::Io(io.clone()),
            Arg::Int(k),
            Arg::Float(x),
            Arg::Bool(up),
        ];
        // The shim reads `frames` of the block it was handed: 8 here, 0 in an empty block.
        let want = x + if up { 1.0 } else { -1.0 } * (FRAMES as f64 * k as f64);
        assert_eq!(r.h.check("t_bump", &args), Outcome::Float(want.to_bits()));
    }
    // A shim of no result and no argument runs, with the block, and the code goes on.
    let (out, blk) = r.h.run_compiled("t_note", &[Arg::Io(io)]);
    assert_eq!(out, Outcome::Int(FRAMES as i64));
    assert_eq!(blk.budget, 4242, "the shim was given this call's block");
}

#[test]
fn io_values_are_passed_down_and_copied_without_taking_a_slot() {
    let mut r = rig(ALL);
    let io = r.io.clone();
    // Two io parameters, and a call that passes its own on.
    let want = Outcome::Int(FRAMES as i64 + IN_CH as i64);
    assert_eq!(
        r.h.check("t_two", &[Arg::Io(io.clone()), Arg::Io(io.clone())]),
        want
    );
    for e in 0..EVENTS as i64 {
        let args = [Arg::Io(io.clone()), Arg::Int(e)];
        let got = r.h.check("t_pass", &args);
        let one = i64::from(r.d.id[e as usize]) + i64::from(r.d.time[e as usize]);
        assert_eq!(got, Outcome::Int(2 * one));
    }
}

/// The compiled symbol of `name` takes `n` machine parameters (the block included).
fn machine_params(r: &Rig, name: &str, n: usize) {
    use cranelift_module::Module;
    let id = r.h.fn_id(name);
    let l =
        r.h.compiled
            .functions
            .iter()
            .find(|l| l.fn_id == id)
            .expect("compiled");
    let sig =
        &r.h.module_ref()
            .declarations()
            .get_function_decl(l.func)
            .signature;
    assert_eq!(sig.params.len(), n, "{name}: {:?}", sig.params);
}

#[test]
fn an_io_parameter_has_no_machine_parameter() {
    let r = rig(ALL);
    machine_params(&r, "t_frames", 1);
    machine_params(&r, "t_key", 2);
    machine_params(&r, "t_two", 1);
    machine_params(&r, "inner", 2);
    machine_params(&r, "t_bump", 1 + 3);
    machine_params(&r, "t_gain", 1 + 1);
}

// ---- a root with io parameters ----

#[test]
fn a_root_with_io_parameters_is_compiled_to_the_block_and_self() {
    let mut r = rig(ALL);
    let proc = r.h.make("new_proc");
    let io = r.io.clone();
    // `process(self, io: Io, ev: Ev) -> int` is `extern "C" fn(io, self) -> i64`: the object is
    // the one argument after the block, and the two io values are not arguments at all.
    machine_params(&r, "Proc.process", 2);
    machine_params(&r, "Proc.reset", 2);
    let ids: i64 = r.d.id.iter().map(|i| i64::from(*i)).sum();
    let want = Outcome::Int(5 + ids + FRAMES as i64);
    let args = [
        Arg::Ref(proc.clone()),
        Arg::Io(io.clone()),
        Arg::Io(io.clone()),
    ];
    assert_eq!(r.h.check("Proc.process", &args), want);
    // Called the way a runner calls a root: the C signature, by hand.
    let (code, mut block) = (r.h.code_of("Proc.process"), r.h.new_io());
    let CoValue::Obj(o) = &proc else {
        panic!("an object")
    };
    let addr = Rc::as_ptr(o) as usize;
    // SAFETY: the code is `Proc.process`, whose signature is the block and the object's address,
    // returning an `int`; both are live.
    let got = unsafe {
        std::mem::transmute::<*const u8, extern "C" fn(*mut IoBlock, usize) -> i64>(code)(
            &mut block, addr,
        )
    };
    assert_eq!(got, 5 + ids + FRAMES as i64);
    assert_eq!(block.fault.code, FAULT_NONE);
}

#[test]
fn the_activation_plan_and_the_record_say_that_an_io_parameter_has_no_value() {
    use super::tests_obj::{PACK, blob_of};
    use super::{EntrySpec, ObjectSpec, Target, emit_object};
    use crate::activate::{Expect, Plan, check_handle_param};
    use colibri_rt_abi::object::ObjectView;
    let r = rig(ALL);
    let (process, reset) = (r.h.fn_id("Proc.process"), r.h.fn_id("Proc.reset"));
    let proc_ty = match &r.h.program.fns[process.0 as usize].sig.params[0] {
        colibri_check::types::Ty::Adt(id, _) => *id,
        other => panic!("the receiver is {other:?}"),
    };
    // From the program ...
    let plan = Plan::from_program(&r.h.program, &[]).with_entries(&r.h.program, &[process, reset]);
    let params = &plan.entries[&process.0];
    assert_eq!(params.len(), 3);
    assert_eq!(params[0].expect, Ok(Expect::Class(proc_ty)));
    assert_eq!(params[1].expect, Ok(Expect::Io));
    assert_eq!(params[2].expect, Ok(Expect::Io));
    assert_eq!(plan.entries[&reset.0][1].expect, Ok(Expect::Io));
    // ... through the bytes ...
    let decoded = Plan::decode(&plan.encode()).expect("the plan decodes");
    assert_eq!(decoded, plan);
    // ... and out of a built object: a runner with no compiler reads the same.
    for target in Target::ALL {
        let entries = [EntrySpec {
            key: 0x1000,
            role: 1,
            root: process,
        }];
        let spec = ObjectSpec::new(target, PACK, &entries);
        let e = emit_object(&r.h.program, &spec, &|s| {
            super::tests::line_in(&r.h.sources, s)
        })
        .unwrap_or_else(|e| panic!("{}: {e}", target.triple()));
        let blob = blob_of(&object::File::parse(&*e.bytes).unwrap());
        let view = ObjectView::parse(&blob).unwrap();
        let from_object = Plan::decode(view.plan()).expect("the record's plan decodes");
        assert_eq!(
            from_object.entries[&process.0][1].expect,
            Ok(Expect::Io),
            "{target:?}"
        );
        assert_eq!(from_object.entries[&process.0][2].expect, Ok(Expect::Io));
        // No value, no handle check: whatever is passed in its place is fine.
        for index in [1, 2] {
            check_handle_param(&from_object, process.0, index, &CoValue::Unit)
                .expect("an io parameter has nothing to check");
        }
        // The object parameter is still checked as before.
        assert!(check_handle_param(&from_object, process.0, 0, &CoValue::Unit).is_err());
    }
}

#[test]
fn an_io_value_is_no_field_no_module_value_and_no_list_element_of_the_plan() {
    use crate::activate::{Expect, Plan, expectation, field_expectation};
    let src = format!("{SRC}\nclass Holder {{ io: Io }}\nlet mut keep: List[Io] = []\n");
    let d = Data::new();
    let (program, _) = crate::source::check_source_with_host(&src, &host_env(BODY))
        .unwrap_or_else(|e| panic!("{e}"));
    let _ = d;
    let io_ty = colibri_check::types::Ty::Adt(
        colibri_check::types::TypeId(
            program.types.iter().position(|t| t.name == "Io").unwrap() as u32
        ),
        vec![],
    );
    assert_eq!(expectation(&program, &io_ty), Ok(Expect::Io));
    // A list of them is refused, and so is the field of a class.
    let list = colibri_check::types::Ty::List(Box::new(io_ty));
    assert!(expectation(&program, &list).is_err());
    let holder = program.types.iter().find(|t| t.name == "Holder").unwrap();
    let colibri_check::hir::TypeDefKind::Class { fields } = &holder.kind else {
        panic!("a class");
    };
    let refusal = field_expectation(&program, &fields[0]).unwrap_err();
    assert!(refusal.to_string().contains("@io"), "{refusal}");
    let plan = Plan::from_program(&program, &[]);
    let class = plan
        .classes
        .values()
        .find(|c| c.fields.iter().any(|f| f.name == "io"))
        .unwrap();
    assert!(class.fields[0].expect.is_err());
}

#[test]
fn a_plan_with_a_list_of_io_values_is_not_decoded() {
    use crate::activate::{Expect, Plan};
    let r = rig(ALL);
    let process = r.h.fn_id("Proc.process");
    let plan = Plan::from_program(&r.h.program, &[]).with_entries(&r.h.program, &[process]);
    let mut bytes = plan.encode();
    // The last parameter's promise is the tag of `Io` (18): make it a list of one (10, 18).
    let at = bytes.len() - 1;
    assert_eq!(bytes[at], 18);
    bytes.insert(at, 10);
    let err = Plan::decode(&bytes).unwrap_err();
    assert!(err.to_string().contains("list of io values"), "{err}");
    let _ = Expect::Io;
}

// ---- what compiled code refuses ----

/// The refusal of the compiler for `src` (which the checker accepted) with the roots `roots`.
fn refused(src: &str, roots: &[&str]) -> String {
    let d = Data::new();
    match Harness::build(&setup(&d), src, roots) {
        Err(e) => e.to_string(),
        Ok(_) => panic!("compiled: {src}"),
    }
}

#[test]
fn an_io_value_is_never_stored_in_compiled_code() {
    // A field of a class (a function the checker's `@realtime` pass does not look at, so that the
    // compiler's own check is the one that answers).
    let m = refused(
        "class H { io: Io }\nfn f(h: H) -> int => h.io.frames()\n",
        &["f"],
    );
    assert!(
        m.contains("the field `io`") && m.contains("the call's `IoBlock`"),
        "{m}"
    );
    // A result, from a function and from a method.
    let m = refused("fn f(io: Io) -> Io => io\n", &["f"]);
    assert!(
        m.contains("as a result") && m.contains("the call's `IoBlock`"),
        "{m}"
    );
    // A list of them.
    let m = refused("fn f(xs: List[Io]) -> int => xs.len()\n", &["f"]);
    assert!(
        m.contains("a list of `@io` values") && m.contains("the call's `IoBlock`"),
        "{m}"
    );
    // (A list literal of them has no compiled form at all.)
    let m = refused(
        "fn f(io: Io) -> int {\n    let xs = [io]\n    return xs.len()\n}\n",
        &["f"],
    );
    assert!(m.contains("no compiled form"), "{m}");
    // A module value (made by a host function that gives one).
    let m = refused("let g = make_io()\nfn f() -> int => g.frames()\n", &["f"]);
    assert!(
        m.contains("the module value `g`") && m.contains("the call's `IoBlock`"),
        "{m}"
    );
}

#[test]
fn an_io_value_goes_to_the_methods_of_its_class_and_to_no_other_function() {
    let m = refused("@realtime\nfn f(io: Io) -> int => take(io, 1)\n", &["f"]);
    assert!(
        m.contains("`host.take`") && m.contains("only the methods of an `@io` class take one"),
        "{m}"
    );
}

#[test]
fn a_static_method_of_another_host_class_is_not_a_receiver_of_an_io_value() {
    // `Other.peek(io, 3)`: the name has a `.`, but there is no `self`: the shim would drop `io`
    // and record `fn(io, int)` for `fn(int)`.
    let m = refused(
        "@realtime\nfn f(io: Io) -> int => Other.peek(io, 3)\n",
        &["f"],
    );
    assert!(
        m.contains("`host.Other.peek`")
            && m.contains("only the methods of an `@io` class take one"),
        "{m}"
    );
}

#[test]
fn only_the_first_64_channels_can_be_constant() {
    let mut r = rig(ALL);
    let d = Rc::clone(&r.d);
    // 65 input channels (all the same data), only channel 0 marked constant.
    let ptrs: Rc<Vec<*const f32>> = Rc::new((0..65).map(|_| d.in_ptrs[0]).collect());
    r.h.io_fill = Some(Rc::new(move |io: &mut IoBlock| {
        d.fill()(io);
        io.in_channels = 65;
        io.constant_in = 1;
        io.inputs = ptrs.as_ptr();
    }));
    let io = r.io.clone();
    let run = |c: i64| {
        r.h.run_compiled("t_const", &[Arg::Io(io.clone()), Arg::Int(c)])
            .0
    };
    assert_eq!(run(0), Outcome::Bool(true));
    assert_eq!(run(1), Outcome::Bool(false));
    // Bit `64 % 64` is set, but there is no bit 64.
    assert_eq!(run(64), Outcome::Bool(false));
}

#[test]
fn another_host_class_is_still_refused_and_the_message_points_at_io() {
    let m = refused("@realtime\nfn f(p: Plain) -> int => p.n()\n", &["f"]);
    assert!(m.contains("a `Value::Host` is never"), "{m}");
    assert!(m.contains("`@io`"), "{m}");
    assert!(!m.contains("AudioIO") && !m.contains("Transport"), "{m}");
}

// ---- the layout contract ----

#[test]
fn the_io_offsets_are_in_the_layout_contract_and_a_changed_one_is_refused() {
    use std::mem::offset_of;
    let c = super::Contract::running().unwrap();
    let f = c.io_in;
    assert_eq!(f.frames as usize, offset_of!(IoBlock, frames));
    assert_eq!(f.in_channels as usize, offset_of!(IoBlock, in_channels));
    assert_eq!(f.out_channels as usize, offset_of!(IoBlock, out_channels));
    assert_eq!(f.side_channels as usize, offset_of!(IoBlock, side_channels));
    assert_eq!(f.constant_in as usize, offset_of!(IoBlock, constant_in));
    assert_eq!(f.inputs as usize, offset_of!(IoBlock, inputs));
    assert_eq!(f.outputs as usize, offset_of!(IoBlock, outputs));
    assert_eq!(f.sidechain as usize, offset_of!(IoBlock, sidechain));
    let ev = offset_of!(IoBlock, events);
    assert_eq!(f.event_count as usize, ev + offset_of!(EventBlock, count));
    assert_eq!(f.event_kind as usize, ev + offset_of!(EventBlock, kind));
    assert_eq!(f.event_time as usize, ev + offset_of!(EventBlock, time));
    assert_eq!(f.event_id as usize, ev + offset_of!(EventBlock, id));
    assert_eq!(f.event_chan as usize, ev + offset_of!(EventBlock, chan));
    assert_eq!(f.event_value as usize, ev + offset_of!(EventBlock, value));
    let tr = offset_of!(IoBlock, transport);
    assert_eq!(
        f.transport_valid as usize,
        tr + offset_of!(TransportBlock, valid)
    );
    assert_eq!(f.tempo as usize, tr + offset_of!(TransportBlock, tempo));
    assert_eq!(
        f.beat_position as usize,
        tr + offset_of!(TransportBlock, beat_position)
    );
    assert_eq!(
        f.bar_start as usize,
        tr + offset_of!(TransportBlock, bar_start)
    );
    assert_eq!(f.sig_num as usize, tr + offset_of!(TransportBlock, sig_num));
    assert_eq!(f.sig_den as usize, tr + offset_of!(TransportBlock, sig_den));
    // An object built for a block whose `events.id` is somewhere else is refused at activate: the
    // layout hash differs, and the mismatch names the entry.
    let running = super::contract_layout().unwrap();
    let mut other = colibri_core::layout::Layout::running().unwrap().clone();
    for (name, value) in colibri_rt_abi::layout_numbers() {
        let value = if name == "events.id" {
            value + 8
        } else {
            value
        };
        other.push(format!("io.{name}"), value).unwrap();
    }
    let err = super::Contract::from_layout(&other).unwrap_err();
    assert!(err.contains("io.events.id"), "{err}");
    let err = running.compare(&other).unwrap_err().to_string();
    assert!(err.contains("io.events.id"), "{err}");
    assert_ne!(running.hash(), other.hash());
    let bytes = other.to_bytes();
    let reason = crate::activate::check_layout(colibri_rt_abi::IOBLOCK_ABI, &bytes, other.hash())
        .unwrap_err();
    assert!(reason.to_string().contains("io.events.id"), "{reason}");
}
