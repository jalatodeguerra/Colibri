//! Leaf closures: native loops for the list built-ins that take one.
//!
//! A *leaf* body has no captures, no calls, no allocation, no drops and no loops: it only reads
//! its parameters (scalars, or the scalar fields of a struct), computes with `int`, `float` and
//! `bool`, and returns. It cannot pause, release anything or observe the budget except through
//! its own `Step`s, so running it for each element of a list from native code is
//! unobservable, provided the run is abandoned and the generic path (the prelude's loop in
//! bytecode) takes over, from the start, on anything unusual: an overflow or a division by zero
//! in the body, an element of another shape than the body expects, a budget that would run out,
//! the call limit. Every panic, trace and budget failure is then the generic path's.
//!
//! [`Leaf::build`] runs once, when a chunk is compiled. It checks the instructions against the
//! leaf set, infers a scalar kind for every register (two registers a `Copy` joins share one),
//! and translates the body to [`Ins`], a small register program over raw 64-bit slots (floats as
//! their bits) with no value tags.

use std::rc::Rc;

use colibri_check::hir::Builtin;
use colibri_core::ctl::Ctl;
use colibri_core::heap::ListObj;
use colibri_core::prelude::*;
use colibri_core::value::{StructVal, Value};

use crate::bytecode::{Chunk, Op};
use crate::fiber::VmFiber;
use crate::machine::Machine;

/// Registers a leaf program may use.
const MAX_REGS: usize = 256;
/// Small stack register file size for typical leaf closures (128 bytes instead of 2 KiB).
const SMALL_REGS: usize = 16;

/// The scalar kinds of the typed form.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum K {
    Int,
    Float,
    Bool,
    /// A struct parameter whose scalar fields the body reads.
    Struct,
}

/// What a parameter must hold for the program to run, and how it is loaded.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Param {
    /// Not used by an operation: any value.
    Any,
    Int,
    Float,
    Bool,
    Struct,
}

/// What the program returns.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Ret {
    Int,
    Float,
    Bool,
    /// The parameter itself, unchanged.
    Param(u8),
    /// A field of the struct in a parameter, whatever its type, unchanged.
    Field {
        p: u8,
        idx: u16,
    },
}

/// One instruction of the typed form. Registers hold raw 64-bit slots.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Ins {
    Const {
        d: u8,
        v: i64,
    },
    Mov {
        d: u8,
        a: u8,
    },
    AddI {
        d: u8,
        a: u8,
        b: u8,
    },
    SubI {
        d: u8,
        a: u8,
        b: u8,
    },
    MulI {
        d: u8,
        a: u8,
        b: u8,
    },
    DivI {
        d: u8,
        a: u8,
        b: u8,
    },
    RemI {
        d: u8,
        a: u8,
        b: u8,
    },
    AddIK {
        d: u8,
        a: u8,
        k: i64,
    },
    MulIK {
        d: u8,
        a: u8,
        k: i64,
    },
    DivIK {
        d: u8,
        a: u8,
        k: i64,
    },
    RemIK {
        d: u8,
        a: u8,
        k: i64,
    },
    EqIK {
        d: u8,
        a: u8,
        k: i64,
    },
    NeIK {
        d: u8,
        a: u8,
        k: i64,
    },
    NegI {
        d: u8,
        a: u8,
    },
    LtI {
        d: u8,
        a: u8,
        b: u8,
    },
    LeI {
        d: u8,
        a: u8,
        b: u8,
    },
    EqI {
        d: u8,
        a: u8,
        b: u8,
    },
    NeI {
        d: u8,
        a: u8,
        b: u8,
    },
    AddF {
        d: u8,
        a: u8,
        b: u8,
    },
    SubF {
        d: u8,
        a: u8,
        b: u8,
    },
    MulF {
        d: u8,
        a: u8,
        b: u8,
    },
    DivF {
        d: u8,
        a: u8,
        b: u8,
    },
    NegF {
        d: u8,
        a: u8,
    },
    LtF {
        d: u8,
        a: u8,
        b: u8,
    },
    LeF {
        d: u8,
        a: u8,
        b: u8,
    },
    EqF {
        d: u8,
        a: u8,
        b: u8,
    },
    NeF {
        d: u8,
        a: u8,
        b: u8,
    },
    Not {
        d: u8,
        a: u8,
    },
    /// `d = field idx of the struct in parameter p`, as the kind the body uses it as.
    FieldI {
        d: u8,
        p: u8,
        idx: u16,
    },
    FieldF {
        d: u8,
        p: u8,
        idx: u16,
    },
    FieldB {
        d: u8,
        p: u8,
        idx: u16,
    },
    Jmp {
        to: u16,
    },
    JmpIf {
        r: u8,
        to: u16,
    },
    JmpIfNot {
        r: u8,
        to: u16,
    },
    JNotLtI {
        a: u8,
        b: u8,
        to: u16,
    },
    JNotLeI {
        a: u8,
        b: u8,
        to: u16,
    },
    JNotEqI {
        a: u8,
        b: u8,
        to: u16,
    },
    JNotNeI {
        a: u8,
        b: u8,
        to: u16,
    },
    JNotLtK {
        a: u8,
        k: i64,
        to: u16,
    },
    JNotLeK {
        a: u8,
        k: i64,
        to: u16,
    },
    JNotGtK {
        a: u8,
        k: i64,
        to: u16,
    },
    JNotGeK {
        a: u8,
        k: i64,
        to: u16,
    },
    JNotEqK {
        a: u8,
        k: i64,
        to: u16,
    },
    JNotNeK {
        a: u8,
        k: i64,
        to: u16,
    },
    /// A budget `Step` inside the body.
    Step {
        n: u32,
    },
    Ret {
        s: u8,
    },
}

/// The integer operations with a constant operand. `Add` and `Mul` abandon on overflow; `Div`
/// and `Rem` are only built for a constant that is neither 0 nor -1, so they never abandon.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum KOp {
    /// The register itself.
    Id,
    Add,
    Mul,
    Div,
    Rem,
}

impl KOp {
    #[inline(always)]
    fn apply(self, x: i64, k: i64) -> Option<i64> {
        match self {
            KOp::Id => Some(x),
            KOp::Add => x.checked_add(k),
            KOp::Mul => x.checked_mul(k),
            KOp::Div => Some(x.wrapping_div(k)),
            KOp::Rem => Some(x.wrapping_rem(k)),
        }
    }
}

/// The integer operations on two registers; all abandon on overflow or a zero divisor.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

/// A direct kernel: the whole body is one of the commonest shapes, run without the instruction
/// loop. Each computes exactly what the [`Ins`] it stands for compute, on the same registers, and
/// abandons where they abandon (`Leaf::build` recognises a shape only from the instructions).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kern {
    /// No kernel: the instruction loop runs.
    None,
    /// `a op b`, then return.
    Bin { op: BOp, a: u8, b: u8 },
    /// `a op k`, then return.
    BinK { op: KOp, a: u8, k: i64 },
    /// `(a op k) == k2`, or `!=` when `ne`, then return.
    CmpK {
        op: KOp,
        a: u8,
        k: i64,
        ne: bool,
        k2: i64,
    },
    /// The result is passed on from the arguments (`Ret::Param`, `Ret::Field`) and the raw slot
    /// is never read: nothing to compute.
    Pass,
}

impl Kern {
    /// The kernel for a body, `None` when it is not one of the shapes.
    fn of(code: &[Ins], ret: Ret) -> Kern {
        if matches!(ret, Ret::Param(_) | Ret::Field { .. }) {
            // The body at most clears a register that nothing reads.
            return match *code {
                [Ins::Ret { .. }] => Kern::Pass,
                [Ins::Const { d, .. } | Ins::Mov { d, .. }, Ins::Ret { s }] if s == d => Kern::Pass,
                _ => Kern::None,
            };
        }
        let bin = |op: BOp, d: u8, a: u8, b: u8, s: u8| {
            if s == d {
                Kern::Bin { op, a, b }
            } else {
                Kern::None
            }
        };
        let bink = |op: KOp, d: u8, a: u8, k: i64, s: u8| {
            if s == d {
                Kern::BinK { op, a, k }
            } else {
                Kern::None
            }
        };
        match *code {
            [Ins::AddI { d, a, b }, Ins::Ret { s }] => bin(BOp::Add, d, a, b, s),
            [Ins::SubI { d, a, b }, Ins::Ret { s }] => bin(BOp::Sub, d, a, b, s),
            [Ins::MulI { d, a, b }, Ins::Ret { s }] => bin(BOp::Mul, d, a, b, s),
            [Ins::DivI { d, a, b }, Ins::Ret { s }] => bin(BOp::Div, d, a, b, s),
            [Ins::RemI { d, a, b }, Ins::Ret { s }] => bin(BOp::Rem, d, a, b, s),
            [Ins::AddIK { d, a, k }, Ins::Ret { s }] => bink(KOp::Add, d, a, k, s),
            [Ins::MulIK { d, a, k }, Ins::Ret { s }] => bink(KOp::Mul, d, a, k, s),
            [Ins::DivIK { d, a, k }, Ins::Ret { s }] => bink(KOp::Div, d, a, k, s),
            [Ins::RemIK { d, a, k }, Ins::Ret { s }] => bink(KOp::Rem, d, a, k, s),
            [Ins::EqIK { d, a, k: k2 }, Ins::Ret { s }] if s == d => Kern::CmpK {
                op: KOp::Id,
                a,
                k: 0,
                ne: false,
                k2,
            },
            [Ins::NeIK { d, a, k: k2 }, Ins::Ret { s }] if s == d => Kern::CmpK {
                op: KOp::Id,
                a,
                k: 0,
                ne: true,
                k2,
            },
            [first, Ins::EqIK { d, a: t, k: k2 }, Ins::Ret { s }] if s == d => {
                Self::cmp_of(first, t, false, k2)
            }
            [first, Ins::NeIK { d, a: t, k: k2 }, Ins::Ret { s }] if s == d => {
                Self::cmp_of(first, t, true, k2)
            }
            _ => Kern::None,
        }
    }

    /// `first` computes register `t`, which an `==`/`!=` against `k2` then tests.
    fn cmp_of(first: Ins, t: u8, ne: bool, k2: i64) -> Kern {
        let (op, d, a, k) = match first {
            Ins::AddIK { d, a, k } => (KOp::Add, d, a, k),
            Ins::MulIK { d, a, k } => (KOp::Mul, d, a, k),
            Ins::DivIK { d, a, k } => (KOp::Div, d, a, k),
            Ins::RemIK { d, a, k } => (KOp::Rem, d, a, k),
            _ => return Kern::None,
        };
        if d != t {
            return Kern::None;
        }
        Kern::CmpK { op, a, k, ne, k2 }
    }

    /// The result of the body, `None` when it abandons.
    #[inline(always)]
    fn eval<const N: usize>(self, r: &[i64; N]) -> Option<i64> {
        match self {
            Kern::None => None,
            Kern::Bin { op, a, b } => {
                let (x, y) = (r[ix::<N>(a)], r[ix::<N>(b)]);
                match op {
                    BOp::Add => x.checked_add(y),
                    BOp::Sub => x.checked_sub(y),
                    BOp::Mul => x.checked_mul(y),
                    BOp::Div => x.checked_div(y),
                    BOp::Rem => x.checked_rem(y),
                }
            }
            Kern::BinK { op, a, k } => op.apply(r[ix::<N>(a)], k),
            Kern::CmpK { op, a, k, ne, k2 } => {
                let x = op.apply(r[ix::<N>(a)], k)?;
                Some(i64::from((x == k2) != ne))
            }
            Kern::Pass => Some(0),
        }
    }
}

/// Calls `$body` with `$f`, the function of one `int` that a one-parameter body with a direct
/// kernel stands for, so that the loop around it is compiled for that function alone and the
/// element loop has nothing to dispatch on. `None` when the body has no such kernel.
macro_rules! int_kernel {
    ($leaf:expr, $f:ident, $body:expr) => {
        match $leaf.kern {
            Kern::BinK {
                op: KOp::Add,
                a: 0,
                k,
            } if $leaf.nparams == 1 => {
                let $f = move |x: i64| x.checked_add(k);
                Some($body)
            }
            Kern::BinK {
                op: KOp::Mul,
                a: 0,
                k,
            } if $leaf.nparams == 1 => {
                let $f = move |x: i64| x.checked_mul(k);
                Some($body)
            }
            Kern::BinK {
                op: KOp::Div,
                a: 0,
                k,
            } if $leaf.nparams == 1 => {
                let $f = move |x: i64| Some(x.wrapping_div(k));
                Some($body)
            }
            Kern::BinK {
                op: KOp::Rem,
                a: 0,
                k,
            } if $leaf.nparams == 1 => {
                let $f = move |x: i64| Some(x.wrapping_rem(k));
                Some($body)
            }
            Kern::CmpK {
                op: KOp::Id,
                a: 0,
                ne,
                k2,
                ..
            } if $leaf.nparams == 1 => {
                let $f = move |x: i64| Some(i64::from((x == k2) != ne));
                Some($body)
            }
            Kern::CmpK {
                op: KOp::Add,
                a: 0,
                k,
                ne,
                k2,
            } if $leaf.nparams == 1 => {
                let $f = move |x: i64| Some(i64::from((x.checked_add(k)? == k2) != ne));
                Some($body)
            }
            Kern::CmpK {
                op: KOp::Mul,
                a: 0,
                k,
                ne,
                k2,
            } if $leaf.nparams == 1 => {
                let $f = move |x: i64| Some(i64::from((x.checked_mul(k)? == k2) != ne));
                Some($body)
            }
            Kern::CmpK {
                op: KOp::Div,
                a: 0,
                k,
                ne,
                k2,
            } if $leaf.nparams == 1 => {
                let $f = move |x: i64| Some(i64::from((x.wrapping_div(k) == k2) != ne));
                Some($body)
            }
            Kern::CmpK {
                op: KOp::Rem,
                a: 0,
                k,
                ne,
                k2,
            } if $leaf.nparams == 1 => {
                let $f = move |x: i64| Some(i64::from((x.wrapping_rem(k) == k2) != ne));
                Some($body)
            }
            _ => None,
        }
    };
}

/// `map` over a list of ints with `f`; `None` when an element is not an `int` or `f` abandons.
#[inline(always)]
fn map_ints(items: &[Value], f: impl Fn(i64) -> Option<i64>) -> Option<Vec<Value>> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Value::Int(x) = item else {
            return None;
        };
        out.push(Value::Int(f(*x)?));
    }
    Some(out)
}

/// `filter` over a list of ints by `f`, whose result is the truth of the predicate.
#[inline(always)]
fn filter_ints(items: &[Value], f: impl Fn(i64) -> Option<i64>) -> Option<Vec<Value>> {
    let mut out = Vec::new();
    for item in items {
        let Value::Int(x) = item else {
            return None;
        };
        if f(*x)? != 0 {
            out.push(Value::Int(*x));
        }
    }
    Some(out)
}

/// The typed form of a leaf body.
#[derive(Debug)]
pub(crate) struct Leaf {
    code: Box<[Ins]>,
    /// The native tier's loops for this leaf, made once the leaf is hot (`native/leaf_lower.rs`).
    #[cfg(native_tier)]
    pub(crate) jit: crate::native::leaf_lower::LeafJit,
    kern: Kern,
    nregs: u16,
    nparams: u8,
    params: [Param; 2],
    ret: Ret,
    /// What each call charges before the body runs: the call, and the body's opening `Step`.
    steps: u32,
    /// The most the `Step`s inside the body charge on any path.
    max_body_steps: u32,
}

/// A register's index in a file of `N` slots. `Leaf::build` checked that every register of the
/// program is below `nregs`, and the loops pick `N >= nregs`, so the mask changes no index: it
/// only lets the compiler see that the access is in bounds. `N` is a power of two, at most 256.
#[inline(always)]
fn ix<const N: usize>(i: u8) -> usize {
    const { assert!(N.is_power_of_two() && N <= MAX_REGS) };
    usize::from(i) & (N - 1)
}

#[inline(always)]
fn fl(x: i64) -> f64 {
    f64::from_bits(x as u64)
}

#[inline(always)]
fn bits(x: f64) -> i64 {
    x.to_bits() as i64
}

/// Registers that must hold the same kind, with the kind once known.
struct Kinds {
    parent: Vec<usize>,
    kind: Vec<Option<K>>,
}

impl Kinds {
    fn new(n: usize) -> Kinds {
        Kinds {
            parent: (0..n).collect(),
            kind: vec![None; n],
        }
    }

    fn find(&mut self, mut r: usize) -> usize {
        while self.parent[r] != r {
            self.parent[r] = self.parent[self.parent[r]];
            r = self.parent[r];
        }
        r
    }

    /// Joins two registers; `false` when their kinds disagree.
    fn union(&mut self, a: usize, b: usize) -> bool {
        let (a, b) = (self.find(a), self.find(b));
        if a == b {
            return true;
        }
        match (self.kind[a], self.kind[b]) {
            (Some(x), Some(y)) if x != y => return false,
            (None, Some(y)) => self.kind[a] = Some(y),
            _ => {}
        }
        self.parent[b] = a;
        true
    }

    /// The register holds `k`; `false` when it holds another.
    fn set(&mut self, r: usize, k: K) -> bool {
        let r = self.find(r);
        match self.kind[r] {
            Some(x) => x == k,
            None => {
                self.kind[r] = Some(k);
                true
            }
        }
    }

    fn get(&mut self, r: usize) -> Option<K> {
        let r = self.find(r);
        self.kind[r]
    }
}

impl Leaf {
    /// A leaf that only says what it takes and returns, with a program that returns its first
    /// register: for tests whose "machine code" is Rust (no compiled body to load).
    #[cfg(all(test, native_tier))]
    pub(crate) fn stub(nparams: u8, params: [Param; 2], ret: Ret) -> Leaf {
        let code = vec![Ins::Ret { s: 0 }];
        Leaf {
            jit: Default::default(),
            kern: Kern::None,
            code: code.into_boxed_slice(),
            nregs: 2,
            nparams,
            params,
            ret,
            steps: 1,
            max_body_steps: 0,
        }
    }

    /// The program, for the native lowering.
    #[cfg(native_tier)]
    pub(crate) fn code(&self) -> &[Ins] {
        &self.code
    }

    /// How many registers the program uses.
    #[cfg(native_tier)]
    pub(crate) fn nregs(&self) -> usize {
        usize::from(self.nregs)
    }

    /// How many parameters the body has (1 or 2).
    #[cfg(native_tier)]
    pub(crate) fn nparams(&self) -> usize {
        usize::from(self.nparams)
    }

    /// What each parameter must hold.
    #[cfg(native_tier)]
    pub(crate) fn params(&self) -> [Param; 2] {
        self.params
    }

    /// What the body returns.
    #[cfg(native_tier)]
    pub(crate) fn ret(&self) -> Ret {
        self.ret
    }

    /// The typed form of the body of `chunk`, when it is a leaf.
    pub(crate) fn build(chunk: &Chunk) -> Option<Leaf> {
        let nparams = usize::from(chunk.nparams);
        if chunk.hidden
            || !chunk.body.captures.is_empty()
            || !(1..=2).contains(&nparams)
            || usize::from(chunk.nregs) > MAX_REGS
            || !chunk.unwind.is_empty()
        {
            return None;
        }
        let code: Vec<Op> = chunk.real_code().iter().map(std::cell::Cell::get).collect();
        let (steps, start) = match code.first() {
            Some(Op::Step { n }) => (1 + *n, 1),
            _ => (1, 0),
        };
        let body = &code[start..];
        if body.len() > 4096 {
            return None;
        }
        let reach = reachable(body)?;
        let mut kinds = Kinds::new(MAX_REGS);
        let mut used_regs = nparams;
        let mut reg = |r: u16| -> Option<usize> {
            let r = usize::from(r);
            if r < MAX_REGS {
                used_regs = used_regs.max(r + 1);
                Some(r)
            } else {
                None
            }
        };
        // Pass 1: the kinds. Every operation says what it needs of its operands and gives.
        let mut returns = Vec::new();
        for (j, op) in body.iter().enumerate() {
            if !reach[j] {
                continue;
            }
            let ok = match *op {
                Op::LoadBool { d, .. } => kinds.set(reg(d)?, K::Bool),
                Op::LoadInt { d, .. } => kinds.set(reg(d)?, K::Int),
                Op::LoadK { d, k } => {
                    let kind = match chunk.consts.get(k as usize)? {
                        Value::Int(_) => K::Int,
                        Value::Float(_) => K::Float,
                        Value::Bool(_) => K::Bool,
                        _ => return None,
                    };
                    kinds.set(reg(d)?, kind)
                }
                Op::Copy { d, s } | Op::Move { d, s } => kinds.union(reg(d)?, reg(s)?),
                Op::AddI { d, a, b }
                | Op::SubI { d, a, b }
                | Op::MulI { d, a, b }
                | Op::DivI { d, a, b }
                | Op::RemI { d, a, b } => {
                    kinds.set(reg(d)?, K::Int)
                        && kinds.set(reg(a)?, K::Int)
                        && kinds.set(reg(b)?, K::Int)
                }
                Op::AddIK { d, a, .. }
                | Op::MulIK { d, a, .. }
                | Op::DivIK { d, a, .. }
                | Op::RemIK { d, a, .. }
                | Op::NegI { d, a } => kinds.set(reg(d)?, K::Int) && kinds.set(reg(a)?, K::Int),
                Op::EqIK { d, a, .. } | Op::NeIK { d, a, .. } => {
                    kinds.set(reg(d)?, K::Bool) && kinds.set(reg(a)?, K::Int)
                }
                Op::LtI { d, a, b }
                | Op::LeI { d, a, b }
                | Op::EqI { d, a, b }
                | Op::NeI { d, a, b } => {
                    kinds.set(reg(d)?, K::Bool)
                        && kinds.set(reg(a)?, K::Int)
                        && kinds.set(reg(b)?, K::Int)
                }
                Op::AddF { d, a, b }
                | Op::SubF { d, a, b }
                | Op::MulF { d, a, b }
                | Op::DivF { d, a, b } => {
                    kinds.set(reg(d)?, K::Float)
                        && kinds.set(reg(a)?, K::Float)
                        && kinds.set(reg(b)?, K::Float)
                }
                Op::NegF { d, a } => kinds.set(reg(d)?, K::Float) && kinds.set(reg(a)?, K::Float),
                Op::LtF { d, a, b }
                | Op::LeF { d, a, b }
                | Op::EqF { d, a, b }
                | Op::NeF { d, a, b } => {
                    kinds.set(reg(d)?, K::Bool)
                        && kinds.set(reg(a)?, K::Float)
                        && kinds.set(reg(b)?, K::Float)
                }
                Op::Not { d, a } => kinds.set(reg(d)?, K::Bool) && kinds.set(reg(a)?, K::Bool),
                Op::GetField { d, s, .. } => {
                    reg(d)?;
                    kinds.set(reg(s)?, K::Struct)
                }
                Op::Jmp { off } => forward(j, i64::from(off), body.len()).is_some(),
                Op::JmpIf { r, off } | Op::JmpIfNot { r, off } => {
                    kinds.set(reg(r)?, K::Bool) && forward(j, i64::from(off), body.len()).is_some()
                }
                Op::JmpNotLtI { a, b, off }
                | Op::JmpNotLeI { a, b, off }
                | Op::JmpNotEqI { a, b, off }
                | Op::JmpNotNeI { a, b, off } => {
                    kinds.set(reg(a)?, K::Int)
                        && kinds.set(reg(b)?, K::Int)
                        && forward(j, i64::from(off), body.len()).is_some()
                }
                Op::JmpNotLtIK { a, off, .. }
                | Op::JmpNotLeIK { a, off, .. }
                | Op::JmpNotGtIK { a, off, .. }
                | Op::JmpNotGeIK { a, off, .. }
                | Op::JmpNotEqIK { a, off, .. }
                | Op::JmpNotNeIK { a, off, .. } => {
                    kinds.set(reg(a)?, K::Int) && forward(j, i64::from(off), body.len()).is_some()
                }
                Op::Step { .. } => true,
                Op::Return { s } => {
                    returns.push(reg(s)?);
                    true
                }
                _ => false,
            };
            if !ok {
                return None;
            }
        }
        let first = *returns.first()?;
        for &r in &returns[1..] {
            if !kinds.union(first, r) {
                return None;
            }
        }
        // The parameters: the kind the body needs of each, none when it only passes it on.
        let mut params = [Param::Any; 2];
        for (p, slot) in params.iter_mut().enumerate().take(nparams) {
            *slot = match kinds.get(p) {
                None => Param::Any,
                Some(K::Int) => Param::Int,
                Some(K::Float) => Param::Float,
                Some(K::Bool) => Param::Bool,
                Some(K::Struct) => Param::Struct,
            };
        }
        // The parameter that a struct register stands for.
        let struct_param = |kinds: &mut Kinds, r: usize| -> Option<u8> {
            let root = kinds.find(r);
            let mut found = None;
            for p in 0..nparams {
                if kinds.find(p) == root {
                    if found.is_some() {
                        return None;
                    }
                    found = Some(p as u8);
                }
            }
            found
        };
        // What is returned: a computed scalar, or the one parameter the returned register stands
        // for.
        let ret = match kinds.get(first) {
            Some(K::Int) => Ret::Int,
            Some(K::Float) => Ret::Float,
            Some(K::Bool) => Ret::Bool,
            Some(K::Struct) => return None,
            None => {
                let root = kinds.find(first);
                let mut found = None;
                for p in 0..nparams {
                    if kinds.find(p) == root {
                        if found.is_some() {
                            return None;
                        }
                        found = Some(p as u8);
                    }
                }
                // Or a field that is only passed on: the one `GetField` that fills the register.
                let mut field = None;
                for (j, op) in body.iter().enumerate() {
                    if let Op::GetField { d, s, idx } = *op
                        && reach[j]
                        && kinds.find(usize::from(d)) == root
                    {
                        let at = (struct_param(&mut kinds, usize::from(s))?, idx);
                        if field.is_some_and(|f| f != at) {
                            return None;
                        }
                        field = Some(at);
                    }
                }
                match (found, field) {
                    (Some(p), None) => Ret::Param(p),
                    (None, Some((p, idx))) => Ret::Field { p, idx },
                    _ => return None,
                }
            }
        };
        // Pass 2: the typed form.
        let mut code = Vec::with_capacity(body.len());
        let r8 = |r: u16| r as u8;
        for (j, op) in body.iter().enumerate() {
            let to = |off: i64| forward(j, off, body.len()).map(|t| t as u16);
            if !reach[j] {
                // Never run (the `ReturnUnit` that ends a body whose paths all return).
                code.push(Ins::Ret { s: 0 });
                continue;
            }
            let ins = match *op {
                Op::LoadBool { d, b } => Ins::Const {
                    d: r8(d),
                    v: i64::from(b),
                },
                Op::LoadInt { d, i } => Ins::Const {
                    d: r8(d),
                    v: i64::from(i),
                },
                Op::LoadK { d, k } => Ins::Const {
                    d: r8(d),
                    v: match chunk.consts.get(k as usize)? {
                        Value::Int(i) => *i,
                        Value::Float(f) => bits(*f),
                        Value::Bool(b) => i64::from(*b),
                        _ => return None,
                    },
                },
                Op::Copy { d, s } | Op::Move { d, s } => Ins::Mov { d: r8(d), a: r8(s) },
                Op::AddI { d, a, b } => Ins::AddI {
                    d: r8(d),
                    a: r8(a),
                    b: r8(b),
                },
                Op::SubI { d, a, b } => Ins::SubI {
                    d: r8(d),
                    a: r8(a),
                    b: r8(b),
                },
                Op::MulI { d, a, b } => Ins::MulI {
                    d: r8(d),
                    a: r8(a),
                    b: r8(b),
                },
                Op::DivI { d, a, b } => Ins::DivI {
                    d: r8(d),
                    a: r8(a),
                    b: r8(b),
                },
                Op::RemI { d, a, b } => Ins::RemI {
                    d: r8(d),
                    a: r8(a),
                    b: r8(b),
                },
                Op::AddIK { d, a, i } => Ins::AddIK {
                    d: r8(d),
                    a: r8(a),
                    k: i64::from(i),
                },
                Op::MulIK { d, a, i } => Ins::MulIK {
                    d: r8(d),
                    a: r8(a),
                    k: i64::from(i),
                },
                // The compiler emits these only for a constant that is neither 0 nor -1.
                Op::DivIK { d, a, i } if i != 0 && i != -1 => Ins::DivIK {
                    d: r8(d),
                    a: r8(a),
                    k: i64::from(i),
                },
                Op::RemIK { d, a, i } if i != 0 && i != -1 => Ins::RemIK {
                    d: r8(d),
                    a: r8(a),
                    k: i64::from(i),
                },
                Op::EqIK { d, a, i } => Ins::EqIK {
                    d: r8(d),
                    a: r8(a),
                    k: i64::from(i),
                },
                Op::NeIK { d, a, i } => Ins::NeIK {
                    d: r8(d),
                    a: r8(a),
                    k: i64::from(i),
                },
                Op::NegI { d, a } => Ins::NegI { d: r8(d), a: r8(a) },
                Op::LtI { d, a, b } => Ins::LtI {
                    d: r8(d),
                    a: r8(a),
                    b: r8(b),
                },
                Op::LeI { d, a, b } => Ins::LeI {
                    d: r8(d),
                    a: r8(a),
                    b: r8(b),
                },
                Op::EqI { d, a, b } => Ins::EqI {
                    d: r8(d),
                    a: r8(a),
                    b: r8(b),
                },
                Op::NeI { d, a, b } => Ins::NeI {
                    d: r8(d),
                    a: r8(a),
                    b: r8(b),
                },
                Op::AddF { d, a, b } => Ins::AddF {
                    d: r8(d),
                    a: r8(a),
                    b: r8(b),
                },
                Op::SubF { d, a, b } => Ins::SubF {
                    d: r8(d),
                    a: r8(a),
                    b: r8(b),
                },
                Op::MulF { d, a, b } => Ins::MulF {
                    d: r8(d),
                    a: r8(a),
                    b: r8(b),
                },
                Op::DivF { d, a, b } => Ins::DivF {
                    d: r8(d),
                    a: r8(a),
                    b: r8(b),
                },
                Op::NegF { d, a } => Ins::NegF { d: r8(d), a: r8(a) },
                Op::LtF { d, a, b } => Ins::LtF {
                    d: r8(d),
                    a: r8(a),
                    b: r8(b),
                },
                Op::LeF { d, a, b } => Ins::LeF {
                    d: r8(d),
                    a: r8(a),
                    b: r8(b),
                },
                Op::EqF { d, a, b } => Ins::EqF {
                    d: r8(d),
                    a: r8(a),
                    b: r8(b),
                },
                Op::NeF { d, a, b } => Ins::NeF {
                    d: r8(d),
                    a: r8(a),
                    b: r8(b),
                },
                Op::Not { d, a } => Ins::Not { d: r8(d), a: r8(a) },
                Op::GetField { d, s, idx } => {
                    let p = struct_param(&mut kinds, usize::from(s))?;
                    match kinds.get(usize::from(d)) {
                        Some(K::Int) => Ins::FieldI { d: r8(d), p, idx },
                        Some(K::Float) => Ins::FieldF { d: r8(d), p, idx },
                        Some(K::Bool) => Ins::FieldB { d: r8(d), p, idx },
                        Some(K::Struct) => return None,
                        // Only passed on to the result (`Ret::Field`): nothing to load.
                        None => Ins::Const { d: r8(d), v: 0 },
                    }
                }
                Op::Jmp { off } => Ins::Jmp {
                    to: to(i64::from(off))?,
                },
                Op::JmpIf { r, off } => Ins::JmpIf {
                    r: r8(r),
                    to: to(i64::from(off))?,
                },
                Op::JmpIfNot { r, off } => Ins::JmpIfNot {
                    r: r8(r),
                    to: to(i64::from(off))?,
                },
                Op::JmpNotLtI { a, b, off } => Ins::JNotLtI {
                    a: r8(a),
                    b: r8(b),
                    to: to(i64::from(off))?,
                },
                Op::JmpNotLeI { a, b, off } => Ins::JNotLeI {
                    a: r8(a),
                    b: r8(b),
                    to: to(i64::from(off))?,
                },
                Op::JmpNotEqI { a, b, off } => Ins::JNotEqI {
                    a: r8(a),
                    b: r8(b),
                    to: to(i64::from(off))?,
                },
                Op::JmpNotNeI { a, b, off } => Ins::JNotNeI {
                    a: r8(a),
                    b: r8(b),
                    to: to(i64::from(off))?,
                },
                Op::JmpNotLtIK { a, k, off } => Ins::JNotLtK {
                    a: r8(a),
                    k: i64::from(k),
                    to: to(i64::from(off))?,
                },
                Op::JmpNotLeIK { a, k, off } => Ins::JNotLeK {
                    a: r8(a),
                    k: i64::from(k),
                    to: to(i64::from(off))?,
                },
                Op::JmpNotGtIK { a, k, off } => Ins::JNotGtK {
                    a: r8(a),
                    k: i64::from(k),
                    to: to(i64::from(off))?,
                },
                Op::JmpNotGeIK { a, k, off } => Ins::JNotGeK {
                    a: r8(a),
                    k: i64::from(k),
                    to: to(i64::from(off))?,
                },
                Op::JmpNotEqIK { a, k, off } => Ins::JNotEqK {
                    a: r8(a),
                    k: i64::from(k),
                    to: to(i64::from(off))?,
                },
                Op::JmpNotNeIK { a, k, off } => Ins::JNotNeK {
                    a: r8(a),
                    k: i64::from(k),
                    to: to(i64::from(off))?,
                },
                Op::Step { n } => Ins::Step { n },
                Op::Return { s } => Ins::Ret { s: r8(s) },
                _ => return None,
            };
            code.push(ins);
        }
        // The most the body's own steps can charge: the heaviest path of a forward-only program.
        let mut heaviest = vec![0u32; code.len() + 1];
        for j in (0..code.len()).rev() {
            let here = match code[j] {
                Ins::Step { n } => n,
                _ => 0,
            };
            let onward = match code[j] {
                Ins::Ret { .. } => 0,
                Ins::Jmp { to } => heaviest[usize::from(to)],
                Ins::JmpIf { to, .. }
                | Ins::JmpIfNot { to, .. }
                | Ins::JNotLtI { to, .. }
                | Ins::JNotLeI { to, .. }
                | Ins::JNotEqI { to, .. }
                | Ins::JNotNeI { to, .. }
                | Ins::JNotLtK { to, .. }
                | Ins::JNotLeK { to, .. }
                | Ins::JNotGtK { to, .. }
                | Ins::JNotGeK { to, .. }
                | Ins::JNotEqK { to, .. }
                | Ins::JNotNeK { to, .. } => heaviest[usize::from(to)].max(heaviest[j + 1]),
                _ => heaviest[j + 1],
            };
            heaviest[j] = here.checked_add(onward)?;
        }
        Some(Leaf {
            #[cfg(native_tier)]
            jit: Default::default(),
            kern: Kern::of(&code, ret),
            code: code.into_boxed_slice(),
            nregs: used_regs as u16,
            nparams: nparams as u8,
            params,
            ret,
            steps,
            max_body_steps: heaviest[0],
        })
    }

    /// Runs the body on the loaded registers. `None` when something is unusual: an overflow, a
    /// division by zero. `extra` counts the body's own steps.
    #[inline(always)]
    fn run<const N: usize>(
        &self,
        r: &mut [i64; N],
        st: [Option<&StructVal>; 2],
        extra: &mut u64,
    ) -> Option<i64> {
        match self.kern {
            Kern::None => self.interpret(r, st, extra),
            kern => kern.eval(r),
        }
    }

    /// The instruction loop of [`Leaf::run`].
    #[inline(always)]
    fn interpret<const N: usize>(
        &self,
        r: &mut [i64; N],
        st: [Option<&StructVal>; 2],
        extra: &mut u64,
    ) -> Option<i64> {
        let code = &*self.code;
        let mut pc = 0usize;
        loop {
            let ins = *code.get(pc)?;
            pc += 1;
            match ins {
                Ins::Const { d, v } => r[ix::<N>(d)] = v,
                Ins::Mov { d, a } => r[ix::<N>(d)] = r[ix::<N>(a)],
                Ins::AddI { d, a, b } => {
                    r[ix::<N>(d)] = r[ix::<N>(a)].checked_add(r[ix::<N>(b)])?;
                }
                Ins::SubI { d, a, b } => {
                    r[ix::<N>(d)] = r[ix::<N>(a)].checked_sub(r[ix::<N>(b)])?;
                }
                Ins::MulI { d, a, b } => {
                    r[ix::<N>(d)] = r[ix::<N>(a)].checked_mul(r[ix::<N>(b)])?;
                }
                Ins::DivI { d, a, b } => {
                    r[ix::<N>(d)] = r[ix::<N>(a)].checked_div(r[ix::<N>(b)])?;
                }
                Ins::RemI { d, a, b } => {
                    r[ix::<N>(d)] = r[ix::<N>(a)].checked_rem(r[ix::<N>(b)])?;
                }
                Ins::AddIK { d, a, k } => r[ix::<N>(d)] = r[ix::<N>(a)].checked_add(k)?,
                Ins::MulIK { d, a, k } => r[ix::<N>(d)] = r[ix::<N>(a)].checked_mul(k)?,
                Ins::DivIK { d, a, k } => r[ix::<N>(d)] = r[ix::<N>(a)].wrapping_div(k),
                Ins::RemIK { d, a, k } => r[ix::<N>(d)] = r[ix::<N>(a)].wrapping_rem(k),
                Ins::EqIK { d, a, k } => r[ix::<N>(d)] = i64::from(r[ix::<N>(a)] == k),
                Ins::NeIK { d, a, k } => r[ix::<N>(d)] = i64::from(r[ix::<N>(a)] != k),
                Ins::NegI { d, a } => r[ix::<N>(d)] = r[ix::<N>(a)].checked_neg()?,
                Ins::LtI { d, a, b } => {
                    r[ix::<N>(d)] = i64::from(r[ix::<N>(a)] < r[ix::<N>(b)]);
                }
                Ins::LeI { d, a, b } => {
                    r[ix::<N>(d)] = i64::from(r[ix::<N>(a)] <= r[ix::<N>(b)]);
                }
                Ins::EqI { d, a, b } => {
                    r[ix::<N>(d)] = i64::from(r[ix::<N>(a)] == r[ix::<N>(b)]);
                }
                Ins::NeI { d, a, b } => {
                    r[ix::<N>(d)] = i64::from(r[ix::<N>(a)] != r[ix::<N>(b)]);
                }
                Ins::AddF { d, a, b } => {
                    r[ix::<N>(d)] = bits(fl(r[ix::<N>(a)]) + fl(r[ix::<N>(b)]));
                }
                Ins::SubF { d, a, b } => {
                    r[ix::<N>(d)] = bits(fl(r[ix::<N>(a)]) - fl(r[ix::<N>(b)]));
                }
                Ins::MulF { d, a, b } => {
                    r[ix::<N>(d)] = bits(fl(r[ix::<N>(a)]) * fl(r[ix::<N>(b)]));
                }
                Ins::DivF { d, a, b } => {
                    r[ix::<N>(d)] = bits(fl(r[ix::<N>(a)]) / fl(r[ix::<N>(b)]));
                }
                Ins::NegF { d, a } => r[ix::<N>(d)] = bits(-fl(r[ix::<N>(a)])),
                Ins::LtF { d, a, b } => {
                    r[ix::<N>(d)] = i64::from(fl(r[ix::<N>(a)]) < fl(r[ix::<N>(b)]));
                }
                Ins::LeF { d, a, b } => {
                    r[ix::<N>(d)] = i64::from(fl(r[ix::<N>(a)]) <= fl(r[ix::<N>(b)]));
                }
                Ins::EqF { d, a, b } => {
                    r[ix::<N>(d)] = i64::from(fl(r[ix::<N>(a)]) == fl(r[ix::<N>(b)]));
                }
                Ins::NeF { d, a, b } => {
                    r[ix::<N>(d)] = i64::from(fl(r[ix::<N>(a)]) != fl(r[ix::<N>(b)]));
                }
                Ins::Not { d, a } => r[ix::<N>(d)] = r[ix::<N>(a)] ^ 1,
                Ins::FieldI { d, p, idx } => {
                    let Some(Value::Int(x)) = st[usize::from(p & 1)]?.fields.get(usize::from(idx))
                    else {
                        return None;
                    };
                    r[ix::<N>(d)] = *x;
                }
                Ins::FieldF { d, p, idx } => {
                    let Some(Value::Float(x)) =
                        st[usize::from(p & 1)]?.fields.get(usize::from(idx))
                    else {
                        return None;
                    };
                    r[ix::<N>(d)] = bits(*x);
                }
                Ins::FieldB { d, p, idx } => {
                    let Some(Value::Bool(x)) = st[usize::from(p & 1)]?.fields.get(usize::from(idx))
                    else {
                        return None;
                    };
                    r[ix::<N>(d)] = i64::from(*x);
                }
                Ins::Jmp { to } => pc = usize::from(to),
                Ins::JmpIf { r: c, to } => {
                    if r[ix::<N>(c)] != 0 {
                        pc = usize::from(to);
                    }
                }
                Ins::JmpIfNot { r: c, to } => {
                    if r[ix::<N>(c)] == 0 {
                        pc = usize::from(to);
                    }
                }
                Ins::JNotLtI { a, b, to } => {
                    if r[ix::<N>(a)] >= r[ix::<N>(b)] {
                        pc = usize::from(to);
                    }
                }
                Ins::JNotLeI { a, b, to } => {
                    if r[ix::<N>(a)] > r[ix::<N>(b)] {
                        pc = usize::from(to);
                    }
                }
                Ins::JNotEqI { a, b, to } => {
                    if r[ix::<N>(a)] != r[ix::<N>(b)] {
                        pc = usize::from(to);
                    }
                }
                Ins::JNotNeI { a, b, to } => {
                    if r[ix::<N>(a)] == r[ix::<N>(b)] {
                        pc = usize::from(to);
                    }
                }
                Ins::JNotLtK { a, k, to } => {
                    if r[ix::<N>(a)] >= k {
                        pc = usize::from(to);
                    }
                }
                Ins::JNotLeK { a, k, to } => {
                    if r[ix::<N>(a)] > k {
                        pc = usize::from(to);
                    }
                }
                Ins::JNotGtK { a, k, to } => {
                    if r[ix::<N>(a)] <= k {
                        pc = usize::from(to);
                    }
                }
                Ins::JNotGeK { a, k, to } => {
                    if r[ix::<N>(a)] < k {
                        pc = usize::from(to);
                    }
                }
                Ins::JNotEqK { a, k, to } => {
                    if r[ix::<N>(a)] != k {
                        pc = usize::from(to);
                    }
                }
                Ins::JNotNeK { a, k, to } => {
                    if r[ix::<N>(a)] == k {
                        pc = usize::from(to);
                    }
                }
                Ins::Step { n } => *extra += u64::from(n),
                Ins::Ret { s } => return Some(r[ix::<N>(s)]),
            }
        }
    }

    /// `map` over `items` when the body is one `int` kernel of an `int`: the outer `None` when it
    /// is not, the inner `None` when the run is abandoned.
    #[inline(always)]
    fn map_ints_fast(&self, items: &[Value]) -> Option<Option<Vec<Value>>> {
        if self.ret != Ret::Int {
            return None;
        }
        int_kernel!(self, f, map_ints(items, f))
    }

    /// `filter` over `items`, as [`Leaf::map_ints_fast`], for a predicate.
    #[inline(always)]
    fn filter_ints_fast(&self, items: &[Value]) -> Option<Option<Vec<Value>>> {
        if self.ret != Ret::Bool {
            return None;
        }
        int_kernel!(self, f, filter_ints(items, f))
    }

    /// Loads parameter `p` from the element: `None` when the element is not what the body reads.
    #[inline(always)]
    fn load<'a, const N: usize>(
        &self,
        p: usize,
        v: &'a Value,
        r: &mut [i64; N],
    ) -> Option<Option<&'a StructVal>> {
        match (self.params[p & 1], v) {
            (Param::Any, _) => {}
            (Param::Int, Value::Int(x)) => r[p & 1] = *x,
            (Param::Float, Value::Float(x)) => r[p & 1] = bits(*x),
            (Param::Bool, Value::Bool(x)) => r[p & 1] = i64::from(*x),
            (Param::Struct, Value::Struct(s)) => return Some(Some(s)),
            _ => return None,
        }
        Some(None)
    }

    /// The result as a value.
    #[inline(always)]
    fn boxed(&self, raw: i64, args: [&Value; 2], st: [Option<&StructVal>; 2]) -> Option<Value> {
        Some(match self.ret {
            Ret::Int => Value::Int(raw),
            Ret::Float => Value::Float(fl(raw)),
            Ret::Bool => Value::Bool(raw != 0),
            Ret::Param(p) => args[usize::from(p)].dup(),
            Ret::Field { p, idx } => st[usize::from(p)]?.fields.get(usize::from(idx))?.dup(),
        })
    }

    /// The truth of a predicate's result.
    #[inline(always)]
    fn truth(&self, raw: i64, arg: &Value, st: [Option<&StructVal>; 2]) -> Option<bool> {
        match self.ret {
            Ret::Bool => Some(raw != 0),
            Ret::Param(0) => match arg {
                Value::Bool(b) => Some(*b),
                _ => None,
            },
            Ret::Field { p: 0, idx } => match st[0]?.fields.get(usize::from(idx))? {
                Value::Bool(b) => Some(*b),
                _ => None,
            },
            _ => None,
        }
    }
}

/// Which instructions of a forward-only body can run, from the first. `None` when a jump goes
/// back or out, or when the last reachable instruction falls off the end.
fn reachable(body: &[Op]) -> Option<Vec<bool>> {
    let mut reach = vec![false; body.len() + 1];
    reach[0] = true;
    for (j, op) in body.iter().enumerate() {
        if !reach[j] {
            continue;
        }
        let jump = |off: i64| forward(j, off, body.len());
        match *op {
            Op::Return { .. } | Op::ReturnUnit => {}
            Op::Jmp { off } => reach[jump(i64::from(off))?] = true,
            Op::JmpIf { off, .. } | Op::JmpIfNot { off, .. } => {
                reach[jump(i64::from(off))?] = true;
                reach[j + 1] = true;
            }
            Op::JmpNotLtI { off, .. }
            | Op::JmpNotLeI { off, .. }
            | Op::JmpNotEqI { off, .. }
            | Op::JmpNotNeI { off, .. }
            | Op::JmpNotLtIK { off, .. }
            | Op::JmpNotLeIK { off, .. }
            | Op::JmpNotGtIK { off, .. }
            | Op::JmpNotGeIK { off, .. }
            | Op::JmpNotEqIK { off, .. }
            | Op::JmpNotNeIK { off, .. } => {
                reach[jump(i64::from(off))?] = true;
                reach[j + 1] = true;
            }
            _ => reach[j + 1] = true,
        }
    }
    // Falling off the end, or a `ReturnUnit` that can run, is no leaf (the closure returns `()`).
    let unit = body
        .iter()
        .zip(&reach)
        .any(|(op, &r)| r && matches!(op, Op::ReturnUnit));
    (!reach[body.len()] && !unit).then_some(reach)
}

/// The index, in a body of `len` instructions, that a jump at `j` by `off` reaches, when it
/// goes forward and stays inside.
fn forward(j: usize, off: i64, len: usize) -> Option<usize> {
    let to = j as i64 + 1 + off;
    (off >= 0 && to >= 0 && (to as usize) < len).then_some(to as usize)
}

impl Machine {
    /// The closure built-ins of lists, run by a native loop when the closure is a leaf. `true`
    /// when the result is in register `d`; `false` leaves everything as it was (nothing is
    /// charged, nothing is held), and the caller runs the prelude's function, which makes every
    /// failure what it has always been. Called after the built-in's own charge.
    #[inline(never)]
    pub(crate) fn leaf_hof(
        &mut self,
        fiber: &mut VmFiber,
        base: usize,
        a: u16,
        d: u16,
        which: Builtin,
    ) -> Result<bool, Ctl> {
        if self.leaf_off {
            return Ok(false);
        }
        // A Drop hook that panicked earlier in this expression is folded in at the first closure
        // call of the generic path; the loop here would run past it.
        if !self.core.hook_panics.is_empty() {
            return Ok(false);
        }
        let at = base + usize::from(a);
        let fold = which == Builtin::ListFold;
        let (Some(Value::List(list)), Some(Value::Closure(c))) = (
            fiber.regs.get(at),
            fiber.regs.get(at + 1 + usize::from(fold)),
        ) else {
            return Ok(false);
        };
        // The body the generic path would call for this closure (a closure made before a hot
        // reload gets the replacement's, a body that does not compile is its failure).
        let Ok(chunk) = self.closure_chunk(c) else {
            return Ok(false);
        };
        let Some(leaf) = chunk.leaf.as_ref() else {
            return Ok(false);
        };
        if usize::from(leaf.nparams) != 1 + usize::from(fold) {
            return Ok(false);
        }
        // The closure's frame would be one deeper than the call: the generic path refuses it.
        if fiber.visible_depth() >= self.max_depth || fiber.frames.len() >= 2 * self.max_depth + 64
        {
            return Ok(false);
        }
        let n = list.len() as u64;
        let per = u64::from(leaf.steps) + u64::from(leaf.max_body_steps);
        let left = u64::try_from(self.core.budget.real_left()).unwrap_or(0);
        if n.checked_mul(per).is_none_or(|need| left < need) {
            return Ok(false);
        }
        let list = Rc::clone(list);
        let init = if fold {
            fiber.regs.get(at + 1).cloned()
        } else {
            None
        };
        // Hot leaves run in a loop of machine code (`native/leaf_lower.rs`), which abandons
        // exactly where the loop below does; `None` there means "not applicable", and the loop
        // below runs.
        #[cfg(native_tier)]
        let native = self.leaf_native(leaf, which, &list, init.as_ref());
        #[cfg(not(native_tier))]
        let native = None;
        let ran = match native {
            Some(ran) => ran,
            None => Self::leaf_loop(&list, leaf, which, init),
        };
        let Some((result, calls, extra)) = ran else {
            return Ok(false);
        };
        let charged = calls
            .saturating_mul(u64::from(leaf.steps))
            .saturating_add(extra);
        self.core.budget.left -= i64::try_from(charged).unwrap_or(i64::MAX);
        self.leaf_runs += 1;
        let value = match result {
            LeafResult::Value(v) => v,
            LeafResult::Option(v) => self.core.option(v),
        };
        // The loop charged its steps at once: when that ended the window, the safepoint runs
        // here, with the caller's frame on top, and not inside the next function it calls.
        // (The pre-check above made sure the budget itself covers the charge.) It runs before
        // the result is stored: a consumer that fails ends the call like a panic, and the
        // register must not hold a value the landing pads do not know about.
        if self.core.budget.left < 0
            && self.core.slice_ended()
            && let Err(ctl) = self.safepoint(fiber)
        {
            self.release_all(vec![value]);
            return Err(ctl);
        }
        Self::put_reg(fiber, base + usize::from(d), value);
        Ok(true)
    }

    /// Runs `leaf` over the elements of `list` for `which`: the result, how many calls it made,
    /// and what the bodies' own steps charged. `None` when anything is unusual.
    pub(crate) fn leaf_loop(
        list: &Rc<ListObj>,
        leaf: &Leaf,
        which: Builtin,
        init: Option<Value>,
    ) -> Option<(LeafResult, u64, u64)> {
        if usize::from(leaf.nregs) <= SMALL_REGS {
            let mut r = [0i64; SMALL_REGS];
            Self::leaf_loop_with(list, leaf, which, init, &mut r)
        } else {
            Self::leaf_loop_large(list, leaf, which, init)
        }
    }

    #[cold]
    #[inline(never)]
    fn leaf_loop_large(
        list: &Rc<ListObj>,
        leaf: &Leaf,
        which: Builtin,
        init: Option<Value>,
    ) -> Option<(LeafResult, u64, u64)> {
        let mut r = [0i64; MAX_REGS];
        Self::leaf_loop_with(list, leaf, which, init, &mut r)
    }

    #[inline(always)]
    fn leaf_loop_with<const N: usize>(
        list: &Rc<ListObj>,
        leaf: &Leaf,
        which: Builtin,
        init: Option<Value>,
        r: &mut [i64; N],
    ) -> Option<(LeafResult, u64, u64)> {
        // The registers the program uses fit the file (`Leaf::build` verified each below `nregs`).
        if usize::from(leaf.nregs) > N {
            return None;
        }
        // The loop holds the list as the prelude's `for` does.
        let _hold = list.iter_hold();
        let mut extra = 0u64;
        list.with(|items| {
            let mut calls = 0u64;
            let result = match which {
                Builtin::ListMap => {
                    if let Some(done) = leaf.map_ints_fast(items) {
                        calls = items.len() as u64;
                        return Some((
                            LeafResult::Value(Value::List(ListObj::new(done?))),
                            calls,
                            extra,
                        ));
                    }
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        let st = leaf.load(0, item, r)?;
                        let raw = leaf.run(r, [st, None], &mut extra)?;
                        out.push(leaf.boxed(raw, [item, item], [st, None])?);
                    }
                    calls = items.len() as u64;
                    LeafResult::Value(Value::List(ListObj::new(out)))
                }
                Builtin::ListFilter => {
                    if let Some(done) = leaf.filter_ints_fast(items) {
                        calls = items.len() as u64;
                        return Some((
                            LeafResult::Value(Value::List(ListObj::new(done?))),
                            calls,
                            extra,
                        ));
                    }
                    let mut out = Vec::new();
                    for item in items {
                        let st = leaf.load(0, item, r)?;
                        let raw = leaf.run(r, [st, None], &mut extra)?;
                        if leaf.truth(raw, item, [st, None])? {
                            out.push(item.dup());
                        }
                    }
                    calls = items.len() as u64;
                    LeafResult::Value(Value::List(ListObj::new(out)))
                }
                Builtin::ListAny | Builtin::ListAll => {
                    let any = which == Builtin::ListAny;
                    let mut found = !any;
                    for item in items {
                        let st = leaf.load(0, item, r)?;
                        let raw = leaf.run(r, [st, None], &mut extra)?;
                        calls += 1;
                        if leaf.truth(raw, item, [st, None])? == any {
                            found = any;
                            break;
                        }
                    }
                    LeafResult::Value(Value::Bool(found))
                }
                Builtin::ListFind | Builtin::ListFindIndex => {
                    let mut hit = None;
                    for (i, item) in items.iter().enumerate() {
                        let st = leaf.load(0, item, r)?;
                        let raw = leaf.run(r, [st, None], &mut extra)?;
                        calls += 1;
                        if leaf.truth(raw, item, [st, None])? {
                            hit = Some(if which == Builtin::ListFind {
                                item.dup()
                            } else {
                                Value::Int(i as i64)
                            });
                            break;
                        }
                    }
                    LeafResult::Option(hit)
                }
                Builtin::ListFold => {
                    // The accumulator is a raw slot of the kind the body returns.
                    let init = init?;
                    let mut acc = match (leaf.ret, &init) {
                        (Ret::Int, Value::Int(x)) => *x,
                        (Ret::Float, Value::Float(x)) => bits(*x),
                        (Ret::Bool, Value::Bool(x)) => i64::from(*x),
                        _ => return None,
                    };
                    if !matches!(
                        (leaf.params[0], leaf.ret),
                        (Param::Any, _)
                            | (Param::Int, Ret::Int)
                            | (Param::Float, Ret::Float)
                            | (Param::Bool, Ret::Bool)
                    ) {
                        return None;
                    }
                    for item in items {
                        r[0] = acc;
                        let st = leaf.load(1, item, r)?;
                        acc = leaf.run(r, [None, st], &mut extra)?;
                    }
                    calls = items.len() as u64;
                    LeafResult::Value(match leaf.ret {
                        Ret::Int => Value::Int(acc),
                        Ret::Float => Value::Float(fl(acc)),
                        _ => Value::Bool(acc != 0),
                    })
                }
                _ => return None,
            };
            Some((result, calls, extra))
        })
    }
}

#[derive(Debug)]
pub(crate) enum LeafResult {
    Value(Value),
    Option(Option<Value>),
}

/// The leaf of the one closure in `main` of a program whose `main` is `body` (for tests).
#[cfg(test)]
pub(crate) fn leaf_of_body(body: &str) -> Option<Leaf> {
    use colibri_check::hir::FnId;
    let src = format!(
        "struct P {{ x: float, n: int, on: bool, name: str }}\nfn main() {{\n    let xs = [1, 2]\n    let ps = [P {{ x: 1.0, n: 2, on: true, name: \"a\" }}]\n    print({body})\n}}"
    );
    let (program, _) = crate::source::check_source(&src).expect("the program checks");
    let env = crate::CompileEnv::for_program(&program);
    let mut found = None;
    for (i, f) in program.fns.iter().enumerate() {
        if f.name.contains("closure in main") {
            let chunk = crate::compile_body(&f.body, Some(FnId(i as u32)), &env).expect("compiles");
            assert!(found.is_none(), "one closure in {body}");
            found = Some(chunk.leaf);
        }
    }
    found.expect("a closure")
}

#[cfg(test)]
mod tests {
    use super::*;
    use colibri_check::types::TypeId;

    fn leaf_of(body: &str) -> Option<Leaf> {
        super::leaf_of_body(body)
    }

    fn kern_of(body: &str) -> Kern {
        leaf_of(body).expect("a leaf").kern
    }

    #[test]
    fn the_commonest_bodies_have_a_kernel() {
        let k = |b| kern_of(b);
        assert_eq!(
            k("xs.map(fn(x) => x * 2)"),
            Kern::BinK {
                op: KOp::Mul,
                a: 0,
                k: 2
            }
        );
        assert!(matches!(
            k("xs.map(fn(x) => x + 7)"),
            Kern::BinK {
                op: KOp::Add,
                k: 7,
                ..
            }
        ));
        assert!(matches!(
            k("xs.map(fn(x) => x / 7)"),
            Kern::BinK {
                op: KOp::Div,
                k: 7,
                ..
            }
        ));
        assert!(matches!(
            k("xs.map(fn(x) => x % 7)"),
            Kern::BinK {
                op: KOp::Rem,
                k: 7,
                ..
            }
        ));
        assert_eq!(
            k("xs.filter(fn(x) => x % 3 == 0)"),
            Kern::CmpK {
                op: KOp::Rem,
                a: 0,
                k: 3,
                ne: false,
                k2: 0
            }
        );
        assert!(matches!(
            k("xs.filter(fn(x) => x % 3 != 1)"),
            Kern::CmpK {
                op: KOp::Rem,
                k: 3,
                ne: true,
                k2: 1,
                ..
            }
        ));
        assert!(matches!(
            k("xs.any(fn(x) => x == 9)"),
            Kern::CmpK {
                op: KOp::Id,
                ne: false,
                k2: 9,
                ..
            }
        ));
        assert!(matches!(
            k("xs.any(fn(x) => x != 9)"),
            Kern::CmpK {
                op: KOp::Id,
                ne: true,
                k2: 9,
                ..
            }
        ));
        assert!(matches!(
            k("xs.fold(0, fn(a, x) => a + x)"),
            Kern::Bin {
                op: BOp::Add,
                a: 0,
                b: 1
            }
        ));
        assert!(matches!(
            k("xs.fold(0, fn(a, x) => a - x)"),
            Kern::Bin { op: BOp::Sub, .. }
        ));
        assert!(matches!(
            k("xs.fold(1, fn(a, x) => a * x)"),
            Kern::Bin { op: BOp::Mul, .. }
        ));
        assert!(matches!(
            k("xs.fold(1, fn(a, x) => a / x)"),
            Kern::Bin { op: BOp::Div, .. }
        ));
        assert!(matches!(
            k("xs.fold(1, fn(a, x) => a % x)"),
            Kern::Bin { op: BOp::Rem, .. }
        ));
        // A result passed on from the arguments needs no computing.
        assert_eq!(k("xs.map(fn(x) => x)"), Kern::Pass);
        assert_eq!(k("ps.map(fn(p) => p.n)"), Kern::Pass);
        assert_eq!(k("ps.filter(fn(p) => p.on)"), Kern::Pass);
        assert_eq!(k("ps.map(fn(p) => p)"), Kern::Pass);
        // Longer bodies keep the instruction loop.
        assert_eq!(k("xs.map(fn(x) => x * 2 + 1)"), Kern::None);
        assert_eq!(
            k("xs.map(fn(x) => if x > 3 { x } else { 0 - x })"),
            Kern::None
        );
    }

    /// The registers a closure of one or two int parameters starts with.
    fn run_both(leaf: &Leaf, args: &[i64], st: Option<&StructVal>) -> (Option<i64>, Option<i64>) {
        let mut r = [0i64; SMALL_REGS];
        r[..args.len()].copy_from_slice(args);
        let stp = [st, None];
        let mut extra = 0;
        let kernel = leaf.run(&mut r, stp, &mut extra);
        let mut r = [0i64; SMALL_REGS];
        r[..args.len()].copy_from_slice(args);
        let mut extra2 = 0;
        let looped = leaf.interpret(&mut r, stp, &mut extra2);
        assert_eq!(extra, extra2);
        (kernel, looped)
    }

    const EDGES: [i64; 11] = [
        i64::MIN,
        i64::MIN + 1,
        -4_611_686_018_427_387_904,
        -3,
        -1,
        0,
        1,
        2,
        3,
        4_611_686_018_427_387_904,
        i64::MAX,
    ];

    #[test]
    fn a_kernel_computes_what_the_instruction_loop_computes_and_abandons_where_it_does() {
        for body in [
            "xs.map(fn(x) => x * 2)",
            "xs.map(fn(x) => x * 3)",
            "xs.map(fn(x) => x + 1)",
            "xs.map(fn(x) => x + -1)",
            "xs.map(fn(x) => x / 7)",
            "xs.map(fn(x) => x / -7)",
            "xs.map(fn(x) => x % 7)",
            "xs.filter(fn(x) => x % 3 == 0)",
            "xs.filter(fn(x) => x % 3 != 0)",
            "xs.filter(fn(x) => x * 2 == 4)",
            "xs.filter(fn(x) => x * 2 != 4)",
            "xs.filter(fn(x) => x + 2 == 4)",
            "xs.filter(fn(x) => x / 2 != -1)",
            "xs.any(fn(x) => x == 2)",
            "xs.any(fn(x) => x != 2)",
        ] {
            let leaf = leaf_of(body).expect("a leaf");
            assert_ne!(leaf.kern, Kern::None, "{body}");
            for x in EDGES {
                let (kernel, looped) = run_both(&leaf, &[x], None);
                assert_eq!(kernel, looped, "{body} on {x}");
            }
        }
        for body in [
            "xs.fold(0, fn(a, x) => a + x)",
            "xs.fold(0, fn(a, x) => a - x)",
            "xs.fold(0, fn(a, x) => a * x)",
            "xs.fold(0, fn(a, x) => a / x)",
            "xs.fold(0, fn(a, x) => a % x)",
        ] {
            let leaf = leaf_of(body).expect("a leaf");
            assert_ne!(leaf.kern, Kern::None, "{body}");
            for a in EDGES {
                for x in EDGES {
                    let (kernel, looped) = run_both(&leaf, &[a, x], None);
                    assert_eq!(kernel, looped, "{body} on {a}, {x}");
                }
            }
        }
    }

    #[test]
    fn a_kernel_abandons_on_overflow_and_a_zero_divisor() {
        let run = |body: &str, args: &[i64]| run_both(&leaf_of(body).unwrap(), args, None).0;
        assert_eq!(run("xs.map(fn(x) => x * 2)", &[4]), Some(8));
        assert_eq!(run("xs.map(fn(x) => x * 2)", &[i64::MAX]), None);
        assert_eq!(run("xs.map(fn(x) => x + 1)", &[i64::MAX]), None);
        assert_eq!(
            run("xs.map(fn(x) => x + 1)", &[i64::MAX - 1]),
            Some(i64::MAX)
        );
        assert_eq!(run("xs.filter(fn(x) => x * 2 == 4)", &[i64::MAX]), None);
        assert_eq!(run("xs.filter(fn(x) => x * 2 == 4)", &[2]), Some(1));
        assert_eq!(run("xs.filter(fn(x) => x * 2 != 4)", &[2]), Some(0));
        assert_eq!(run("xs.fold(0, fn(a, x) => a + x)", &[i64::MAX, 1]), None);
        assert_eq!(run("xs.fold(0, fn(a, x) => a - x)", &[i64::MIN, 1]), None);
        assert_eq!(run("xs.fold(0, fn(a, x) => a * x)", &[i64::MIN, -1]), None);
        assert_eq!(run("xs.fold(0, fn(a, x) => a / x)", &[5, 0]), None);
        assert_eq!(run("xs.fold(0, fn(a, x) => a / x)", &[i64::MIN, -1]), None);
        assert_eq!(run("xs.fold(0, fn(a, x) => a % x)", &[5, 0]), None);
        assert_eq!(run("xs.fold(0, fn(a, x) => a % x)", &[7, 3]), Some(1));
        assert_eq!(run("xs.fold(0, fn(a, x) => a / x)", &[7, 3]), Some(2));
        assert_eq!(run("xs.fold(0, fn(a, x) => a - x)", &[7, 3]), Some(4));
    }

    /// The field reads of the instruction loop abandon on a field of another kind, or none.
    #[test]
    fn a_field_read_abandons_on_a_field_of_another_kind_or_none() {
        let ty = TypeId(0);
        let st = |fields: Vec<Value>| match Value::strukt(ty, fields) {
            Value::Struct(s) => s,
            _ => unreachable!(),
        };
        let good = st(vec![
            Value::Float(1.5),
            Value::Int(7),
            Value::Bool(true),
            Value::Int(0),
        ]);
        let run = |body: &str, s: Option<&StructVal>| run_both(&leaf_of(body).unwrap(), &[0], s);
        let (n, x, on) = (
            "ps.map(fn(p) => p.n + 1)",
            "ps.map(fn(p) => p.x * 2.0)",
            "ps.filter(fn(p) => p.on && p.n > 2)",
        );
        assert_eq!(run(n, Some(&good)), (Some(8), Some(8)));
        assert_eq!(run(x, Some(&good)), (Some(bits(3.0)), Some(bits(3.0))));
        assert_eq!(run(on, Some(&good)), (Some(1), Some(1)));
        // Each field read as another kind, or past the fields: abandon.
        let wrong = st(vec![Value::Int(1), Value::Bool(false), Value::Float(2.0)]);
        for body in [n, x, on] {
            assert_eq!(run(body, Some(&wrong)), (None, None), "{body}");
        }
        let short = st(vec![Value::Float(1.0)]);
        assert_eq!(run(n, Some(&short)), (None, None));
        // No struct at all in the parameter: abandon.
        assert_eq!(run(n, None), (None, None));
    }

    /// A program whose registers do not fit the file is no leaf, and a file too small for the
    /// program is refused by the loop, which is what makes the masked indexing sound.
    #[test]
    fn the_register_file_always_holds_the_program() {
        let leaf = leaf_of("xs.map(fn(x) => x * 2)").unwrap();
        assert!(usize::from(leaf.nregs) <= SMALL_REGS);
        // A wide body (more than 16 registers) is built, and takes the large file.
        let mut body = String::from("xs.map(fn(x) { let a0 = x\n");
        for i in 1..20 {
            body.push_str(&format!("let a{i} = a{} + {i}\n", i - 1));
        }
        body.push_str("return a19 })");
        let wide = leaf_of(&body).expect("a leaf with many registers");
        assert!(usize::from(wide.nregs) > SMALL_REGS, "{}", wide.nregs);
        assert!(usize::from(wide.nregs) <= MAX_REGS);
        let list = ListObj::new(vec![Value::Int(1), Value::Int(2)]);
        // Too small a file for the program: the loop declines before it runs anything.
        let mut r = [0i64; SMALL_REGS];
        assert!(Machine::leaf_loop_with(&list, &wide, Builtin::ListMap, None, &mut r).is_none());
    }

    /// The hoisted `int` loops abandon on an element of another shape, and on the first overflow.
    #[test]
    fn the_int_loops_abandon_on_another_element_or_an_overflow() {
        let ints = [Value::Int(1), Value::Int(i64::MAX), Value::Int(3)];
        let mixed = [Value::Int(1), Value::Float(2.0), Value::Int(3)];
        let leaf = |b| leaf_of(b).expect("a leaf");
        let map = leaf("xs.map(fn(x) => x * 2)");
        assert_eq!(map.map_ints_fast(&ints[..1]).unwrap().unwrap().len(), 1);
        assert!(map.map_ints_fast(&ints).unwrap().is_none(), "overflow");
        assert!(map.map_ints_fast(&mixed).unwrap().is_none(), "a float");
        let flt = leaf("xs.filter(fn(x) => x % 3 == 0)");
        assert!(flt.filter_ints_fast(&ints).unwrap().is_some());
        assert!(flt.filter_ints_fast(&mixed).unwrap().is_none(), "a float");
        let flt = leaf("xs.filter(fn(x) => x + 1 == 4)");
        assert!(flt.filter_ints_fast(&ints).unwrap().is_none(), "overflow");
        // Another shape of body, or a result of another kind: no hoisted loop.
        assert!(
            leaf("xs.map(fn(x) => x * 2 + 1)")
                .map_ints_fast(&ints)
                .is_none()
        );
        assert!(
            leaf("xs.map(fn(x) => x % 3 == 0)")
                .map_ints_fast(&ints)
                .is_none()
        );
        assert!(map.filter_ints_fast(&ints).is_none());
        let kept = leaf("xs.filter(fn(x) => x != 1)")
            .filter_ints_fast(&ints)
            .unwrap()
            .unwrap();
        assert_eq!(kept.len(), 2);
    }

    /// Each hoisted `int` loop computes, element by element, what the instruction loop computes,
    /// and abandons the walk exactly when the instruction loop abandons on one of its elements
    /// (truncating `/` and `%`, the sign of the remainder, negative constants, overflow).
    #[test]
    fn the_int_loops_compute_what_the_instruction_loop_computes() {
        let mut xs = EDGES.to_vec();
        xs.extend([-9, -7, -5, 5, 7, 9]);
        let ints = |xs: &[i64]| xs.iter().map(|&x| Value::Int(x)).collect::<Vec<_>>();
        let unboxed = |vs: Vec<Value>| {
            vs.into_iter()
                .map(|v| match v {
                    Value::Int(x) => x,
                    other => panic!("not an int: {other:?}"),
                })
                .collect::<Vec<_>>()
        };
        for (body, map) in [
            ("xs.map(fn(x) => x + 7)", true),
            ("xs.map(fn(x) => x + -2)", true),
            ("xs.map(fn(x) => x * 3)", true),
            ("xs.map(fn(x) => x * -2)", true),
            ("xs.map(fn(x) => x / 4)", true),
            ("xs.map(fn(x) => x / -3)", true),
            ("xs.map(fn(x) => x % 4)", true),
            ("xs.map(fn(x) => x % -3)", true),
            ("xs.filter(fn(x) => x == 5)", false),
            ("xs.filter(fn(x) => x != 5)", false),
            ("xs.filter(fn(x) => x + 1 == -4)", false),
            ("xs.filter(fn(x) => x + 1 != -4)", false),
            ("xs.filter(fn(x) => x * 2 == -14)", false),
            ("xs.filter(fn(x) => x * 2 != -14)", false),
            ("xs.filter(fn(x) => x / 2 == -2)", false),
            ("xs.filter(fn(x) => x / -2 != 2)", false),
            ("xs.filter(fn(x) => x % 4 == -1)", false),
            ("xs.filter(fn(x) => x % -4 != 1)", false),
        ] {
            let leaf = leaf_of(body).expect("a leaf");
            let hoisted = |items: &[Value]| {
                if map {
                    leaf.map_ints_fast(items)
                } else {
                    leaf.filter_ints_fast(items)
                }
                .unwrap_or_else(|| panic!("{body} has a hoisted loop"))
                .map(unboxed)
            };
            // The instruction loop on each element alone: what it puts in the result, if it runs.
            let mut expected = Some(Vec::new());
            for &x in &xs {
                let mut r = [0i64; SMALL_REGS];
                r[0] = x;
                let one = leaf.interpret(&mut r, [None, None], &mut 0).map(|raw| {
                    if map {
                        vec![raw]
                    } else if raw != 0 {
                        vec![x]
                    } else {
                        vec![]
                    }
                });
                assert_eq!(hoisted(&ints(&[x])), one, "{body} on {x}");
                expected = expected.zip(one).map(|(mut all, one)| {
                    all.extend(one);
                    all
                });
            }
            assert_eq!(hoisted(&ints(&xs)), expected, "{body} on all");
        }
    }
}
