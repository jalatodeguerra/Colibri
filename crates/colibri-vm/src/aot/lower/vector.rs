//! The idiom vectorizer (real-time design 7.5, lever 2): a counted `for i in a..n` loop whose body
//! is element-wise float arithmetic over `Slice`/`SliceMut`/`Buffer` of `f32` and `float` is
//! emitted as a loop of four elements per step in Cranelift's 128-bit vectors (`f64x2`, `f32x4`),
//! in front of the scalar loop, which stays and finishes the loop.
//!
//! **What matches** (anything else compiles as before, scalar, never an error):
//! `JmpNotLtI i end` / body / `ForRangeNext i end` with the end register and every other
//! register the body reads unchanged in the loop; a body of `Step`s, element reads and writes
//! `b[i]` at the induction register itself, `+ - * /`, negation, `abs`, `sqrt`, `min`, `max`,
//! `f32` <-> `float` conversions, constants and copies. Every register the body writes is
//! written before it is read in the body (no value travels from one iteration to the next), and
//! at least one element is written. Integer arithmetic is not in it: it can fault (overflow),
//! which the hoisted check could not reproduce. Nor is `float(i)`: it cannot fault, but the SSE2
//! baseline has no `i64` to `f64` lane conversion (it would be done lane by lane); not taken yet.
//!
//! **Why it is the scalar loop's result, bit for bit.**
//! * The same IEEE operation on every lane (`addpd` is `addsd` four times over), `f32` widened
//!   and rounded back with the instructions of the scalar code; `min`/`max` are the language's
//!   (a `nan` operand is ignored, `-0.0 < +0.0`), built from compares and bit selects.
//! * Faults. The hoisted test is `start >= 0`, `end <= len` for every buffer the body touches and
//!   not frozen for every buffer it writes. When it fails the vector loop is skipped and the
//!   scalar loop runs from the start: it performs the stores of the iterations before the first
//!   failing index and faults there, with the function, line and `aux` of the scalar loop, so
//!   memory and the fault record are those of the scalar loop (design 7.4.3).
//! * Aliasing (3.3). Every access is at index `i`, so lane `j` reads and writes the same
//!   addresses in the same order as iteration `i + j` whenever two views are either the same
//!   memory (equal addresses, equal element widths: in-place `out == in`) or do not overlap in
//!   the byte ranges of the loop. The test checks it at run time for every pair of different
//!   registers of which one is written; a partial overlap runs the scalar loop. No load or store
//!   is `readonly` or in an alias region.
//! * The scalar loop always runs the last one to four iterations, so every register the body
//!   writes holds, after the loop, what the scalar loop leaves in it (and the loop needs no
//!   liveness analysis).
//! * The budget (7.4.4, row 9): a counted `for` is charged once, at its entry, for its trip
//!   count; a `while` is charged on every back edge. Row 9 emits the `for` charge in the guard's
//!   lowering, on the edge into the loop and ahead of the vector loop's test (`Em::emit`,
//!   `JmpNotLtI`), so that it covers the vector and the scalar loop alike; nothing of the budget
//!   may go on the vector loop's own back edge.
//!
//! **Decided not to do (for now):** `while` loops stay scalar (their per-back-edge charge, above,
//! would need the vector loop to charge four per step, and a `for` is the language's idiom for a
//! buffer loop); no integer arithmetic, not even wrapping operations that cannot fault; no
//! unrolling of the `f32` loop (two vectors per step), which would close part of the remaining
//! gap to rustc on `f32` (design 7.5 acceptance is met without it).

use std::collections::{BTreeMap, BTreeSet};

use colibri_check::hir::{Num, NumMethod};
use colibri_core::buf::ElemKind;
use colibri_core::value::Value as CoValue;
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::types::{F32X4, F64X2, I64, I64X2};
use cranelift_codegen::ir::{Endianness, InstBuilder, MemFlagsData, Value};

use super::super::host::{self, Conv, IntrinsicCall, Lowering, MathHost};
use super::super::kinds::{FnInfo, Kind, Reg, Slot};
use super::{Em, elem_flags};
use crate::bytecode::{BufKind, Op};

/// Elements per step of the vector loop.
const LANES: i64 = 4;

/// The type of a value of the vector body: four elements, as two `f64x2` (`float`), or as one
/// `f32x4` that both halves of the pair name (`f32`: one 16-byte load or store; widened two lanes
/// at a time by `fvpromote_low`, the vector form of the scalar `fpromote`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ty {
    F64,
    F32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bin {
    Add,
    Sub,
    Mul,
    Div,
    Min,
    Max,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Un {
    Neg,
    Abs,
    Sqrt,
    Promote,
    Demote,
}

/// One operation of the vector body, on value numbers.
#[derive(Clone, Copy, Debug)]
enum VOp {
    Load {
        dst: usize,
        view: usize,
    },
    Store {
        view: usize,
        src: usize,
    },
    Bin {
        dst: usize,
        op: Bin,
        a: usize,
        b: usize,
    },
    Un {
        dst: usize,
        op: Un,
        a: usize,
    },
}

/// A value made before the loop: a loop-invariant `float` register spread over the lanes, or a
/// constant.
#[derive(Clone, Copy, Debug)]
enum Pre {
    Splat64 { dst: usize, reg: Reg },
    Const64 { dst: usize, c: f64 },
    Const32 { dst: usize, c: f32 },
}

/// A buffer register the loop touches.
#[derive(Clone, Copy, Debug)]
pub(super) struct ViewUse {
    pub reg: Reg,
    pub el: ElemKind,
    pub store: bool,
}

/// A loop that can be vectorized (see the module).
#[derive(Debug)]
pub(super) struct Plan {
    i: Reg,
    end: Reg,
    views: Vec<ViewUse>,
    pre: Vec<Pre>,
    body: Vec<VOp>,
    tys: Vec<Ty>,
}

fn width(el: ElemKind) -> i64 {
    match el {
        ElemKind::F32 => 4,
        _ => 8,
    }
}

/// The plan of the loop whose guard `JmpNotLtI` is at `h`, if it is one the vectorizer takes.
pub(super) fn plan(an: &FnInfo, h: usize) -> Option<Plan> {
    let Op::JmpNotLtI { a: i, b: end, off } = an.code[h] else {
        return None;
    };
    let exit = usize::try_from(h as i64 + 1 + i64::from(off)).ok()?;
    let l = exit.checked_sub(1)?;
    if l <= h + 1 {
        return None;
    }
    let Op::ForRangeNext {
        i: i2,
        end: e2,
        off: o2,
        ..
    } = *an.code.get(l)?
    else {
        return None;
    };
    // The back edge lands on the first instruction of the body, or after its `Step`.
    let back = usize::try_from(l as i64 + 1 + i64::from(o2)).ok()?;
    if (i, end) != (i2, e2) || !(back == h + 1 || back == h + 2) {
        return None;
    }
    // Only the guard and the back edge lead into the loop, and the body only falls through.
    for (p, eff) in an.effs.iter().enumerate() {
        let Some(eff) = eff else { continue };
        let inside = p > h && p < l;
        for &s in &eff.succs {
            if inside && s != p + 1 {
                return None;
            }
            if !inside && p != h && p != l && s > h && s <= l {
                return None;
            }
        }
    }
    let body_pcs = h + 1..l;
    if body_pcs.clone().any(|p| an.states[p].is_none()) || an.states[h].is_none() {
        return None;
    }
    let defs: BTreeSet<Reg> = body_pcs
        .clone()
        .flat_map(|p| an.effs[p].iter().flat_map(|e| e.defs.iter().map(|d| d.0)))
        .collect();
    if defs.contains(&i) || defs.contains(&end) {
        return None;
    }
    let mut b = Builder {
        an,
        i,
        defs,
        map: BTreeMap::new(),
        splats: BTreeMap::new(),
        views: Vec::new(),
        pre: Vec::new(),
        body: Vec::new(),
        tys: Vec::new(),
    };
    for pc in body_pcs {
        b.op(pc)?;
    }
    if !b.views.iter().any(|v| v.store) {
        return None;
    }
    Some(Plan {
        i,
        end,
        views: b.views,
        pre: b.pre,
        body: b.body,
        tys: b.tys,
    })
}

struct Builder<'a> {
    an: &'a FnInfo<'a>,
    i: Reg,
    defs: BTreeSet<Reg>,
    /// The value number of each register the body has written so far.
    map: BTreeMap<Reg, usize>,
    /// The value number of each invariant register that was spread.
    splats: BTreeMap<Reg, usize>,
    views: Vec<ViewUse>,
    pre: Vec<Pre>,
    body: Vec<VOp>,
    tys: Vec<Ty>,
}

impl Builder<'_> {
    fn fresh(&mut self, ty: Ty) -> usize {
        self.tys.push(ty);
        self.tys.len() - 1
    }

    /// The value of register `r` read by the body, of type `ty`.
    fn read(&mut self, r: Reg, st: &[Slot], ty: Ty) -> Option<usize> {
        if let Some(&v) = self.map.get(&r) {
            return (self.tys[v] == ty).then_some(v);
        }
        // Written in the body but not yet: a value from the previous iteration.
        if self.defs.contains(&r) || r == self.i {
            return None;
        }
        if ty != Ty::F64 || st.get(usize::from(r))?.kind() != Some(&Kind::Float) {
            return None;
        }
        if let Some(&v) = self.splats.get(&r) {
            return Some(v);
        }
        let v = self.fresh(Ty::F64);
        self.pre.push(Pre::Splat64 { dst: v, reg: r });
        self.splats.insert(r, v);
        Some(v)
    }

    fn view(&mut self, reg: Reg, st: &[Slot], store: bool) -> Option<(usize, ElemKind)> {
        if self.defs.contains(&reg) {
            return None;
        }
        let Some(Kind::Buf(el)) = st.get(usize::from(reg))?.kind() else {
            return None;
        };
        let el = *el;
        if !matches!(el, ElemKind::F32 | ElemKind::F64) {
            return None;
        }
        if let Some(k) = self.views.iter().position(|v| v.reg == reg) {
            self.views[k].store |= store;
            return Some((k, el));
        }
        self.views.push(ViewUse { reg, el, store });
        Some((self.views.len() - 1, el))
    }

    fn put(&mut self, d: Reg, v: usize) {
        self.map.insert(d, v);
    }

    fn bin(&mut self, d: Reg, op: Bin, a: Reg, b: Reg, st: &[Slot]) -> Option<()> {
        let x = self.read(a, st, Ty::F64)?;
        let y = self.read(b, st, Ty::F64)?;
        let dst = self.fresh(Ty::F64);
        self.body.push(VOp::Bin {
            dst,
            op,
            a: x,
            b: y,
        });
        self.put(d, dst);
        Some(())
    }

    fn un(&mut self, d: Reg, op: Un, a: Reg, st: &[Slot]) -> Option<()> {
        let (from, to) = match op {
            Un::Promote => (Ty::F32, Ty::F64),
            Un::Demote => (Ty::F64, Ty::F32),
            _ => (Ty::F64, Ty::F64),
        };
        let x = self.read(a, st, from)?;
        let dst = self.fresh(to);
        self.body.push(VOp::Un { dst, op, a: x });
        self.put(d, dst);
        Some(())
    }

    /// An `f32` value is only ever in a register the body wrote.
    fn read_f32(&mut self, r: Reg) -> Option<usize> {
        let &v = self.map.get(&r)?;
        (self.tys[v] == Ty::F32).then_some(v)
    }

    fn op(&mut self, pc: usize) -> Option<()> {
        let an = self.an;
        let st = an.states[pc].as_deref()?;
        match an.code[pc] {
            Op::Step { .. } => {}
            Op::LoadK { d, k } => {
                let v = match an.chunk.consts.get(k as usize)? {
                    CoValue::Float(c) => {
                        let v = self.fresh(Ty::F64);
                        self.pre.push(Pre::Const64 { dst: v, c: *c });
                        v
                    }
                    CoValue::F32(c) => {
                        let v = self.fresh(Ty::F32);
                        self.pre.push(Pre::Const32 { dst: v, c: *c });
                        v
                    }
                    _ => return None,
                };
                self.put(d, v);
            }
            Op::Copy { d, s } | Op::Move { d, s } | Op::StoreLocal { l: d, s } => {
                let v = match st.get(usize::from(s))?.kind()? {
                    Kind::Float => self.read(s, st, Ty::F64)?,
                    Kind::F32 => self.read_f32(s)?,
                    _ => return None,
                };
                if !matches!(an.code[pc], Op::Copy { .. }) {
                    self.map.remove(&s);
                }
                self.put(d, v);
            }
            Op::AddF { d, a, b } => self.bin(d, Bin::Add, a, b, st)?,
            Op::SubF { d, a, b } => self.bin(d, Bin::Sub, a, b, st)?,
            Op::MulF { d, a, b } => self.bin(d, Bin::Mul, a, b, st)?,
            Op::DivF { d, a, b } => self.bin(d, Bin::Div, a, b, st)?,
            Op::NegF { d, a } => self.un(d, Un::Neg, a, st)?,
            Op::Coerce { d, s, .. } => {
                let x = self.read_f32(s)?;
                let dst = self.fresh(Ty::F64);
                self.body.push(VOp::Un {
                    dst,
                    op: Un::Promote,
                    a: x,
                });
                self.put(d, dst);
            }
            Op::CallHost { d, base, site } => {
                let call = host::host_call(an.prog, &an.chunk, site).ok()?;
                match call.lowering {
                    Lowering::Math(MathHost::Sqrt) => self.un(d, Un::Sqrt, base, st)?,
                    _ => return None,
                }
            }
            Op::Intrinsic { d, base, site } => {
                match host::intrinsic_call(&an.chunk, site).ok()? {
                    IntrinsicCall::Num(n) if n.num == Num::Float => {
                        let r = match n.m {
                            NumMethod::Abs => self.un(d, Un::Abs, base, st),
                            NumMethod::Sqrt => self.un(d, Un::Sqrt, base, st),
                            NumMethod::Min => self.bin(d, Bin::Min, base, base + 1, st),
                            NumMethod::Max => self.bin(d, Bin::Max, base, base + 1, st),
                            _ => None,
                        };
                        r?;
                        // The intrinsic consumes its arguments (the result may reuse one).
                        let keep = self.map.get(&d).copied();
                        for k in 0..n.params.len() as Reg {
                            self.map.remove(&(base + k));
                        }
                        if let Some(v) = keep {
                            self.map.insert(d, v);
                        }
                    }
                    IntrinsicCall::Convert(c) => {
                        let r = match c.how {
                            Conv::F32ToFloat => {
                                let x = self.read_f32(base)?;
                                let dst = self.fresh(Ty::F64);
                                self.body.push(VOp::Un {
                                    dst,
                                    op: Un::Promote,
                                    a: x,
                                });
                                Some(dst)
                            }
                            Conv::FloatToF32 => {
                                let x = self.read(base, st, Ty::F64)?;
                                let dst = self.fresh(Ty::F32);
                                self.body.push(VOp::Un {
                                    dst,
                                    op: Un::Demote,
                                    a: x,
                                });
                                Some(dst)
                            }
                            Conv::Same => match st.get(usize::from(base))?.kind()? {
                                Kind::Float => self.read(base, st, Ty::F64),
                                Kind::F32 => self.read_f32(base),
                                _ => None,
                            },
                            _ => None,
                        }?;
                        self.map.remove(&base);
                        self.put(d, r);
                    }
                    // A fault in the body: the scalar loop's.
                    IntrinsicCall::Num(_) | IntrinsicCall::Panic | IntrinsicCall::Assert => {
                        return None;
                    }
                }
            }
            Op::Buf { kind, x, b, i } => {
                if i != self.i {
                    return None;
                }
                match kind {
                    BufKind::BufGet | BufKind::BufGetW => {
                        let (view, el) = self.view(b, st, false)?;
                        let ty = if el == ElemKind::F64 {
                            Ty::F64
                        } else {
                            Ty::F32
                        };
                        let dst = self.fresh(ty);
                        self.body.push(VOp::Load { dst, view });
                        let dst = if kind == BufKind::BufGetW {
                            if el != ElemKind::F32 {
                                return None;
                            }
                            let w = self.fresh(Ty::F64);
                            self.body.push(VOp::Un {
                                dst: w,
                                op: Un::Promote,
                                a: dst,
                            });
                            w
                        } else {
                            dst
                        };
                        self.put(x, dst);
                    }
                    BufKind::BufSet | BufKind::BufSetN => {
                        let (view, el) = self.view(b, st, true)?;
                        let (ty, narrow) = match (kind, el) {
                            (BufKind::BufSet, ElemKind::F64) => (Ty::F64, false),
                            (BufKind::BufSet, ElemKind::F32) => (Ty::F32, false),
                            (BufKind::BufSetN, ElemKind::F32) => (Ty::F64, true),
                            _ => return None,
                        };
                        let v = if ty == Ty::F32 {
                            self.read_f32(x)?
                        } else {
                            self.read(x, st, Ty::F64)?
                        };
                        let src = if narrow {
                            let dst = self.fresh(Ty::F32);
                            self.body.push(VOp::Un {
                                dst,
                                op: Un::Demote,
                                a: v,
                            });
                            dst
                        } else {
                            v
                        };
                        self.body.push(VOp::Store { view, src });
                        // The store consumes its register.
                        self.map.remove(&x);
                    }
                    BufKind::BufLen => return None,
                }
            }
            _ => return None,
        }
        Some(())
    }
}

/// A value of the vector body: two vectors (see [`Ty`]).
type Pair = (Value, Value);

impl Em<'_, '_> {
    /// The plan of the loop whose guard is at `pc`, when vectorizing is on.
    pub(super) fn vector_plan(&self, pc: usize) -> Option<Plan> {
        if !self.vectorize {
            return None;
        }
        plan(self.an, pc)
    }

    /// Emits, in the current block (the one the guard goes to when the loop has an iteration), the
    /// test and the vector loop, which leave through a jump to `scalar`, the first instruction of
    /// the scalar loop, with the induction register advanced.
    pub(super) fn emit_vector(
        &mut self,
        pc: usize,
        st: &[Slot],
        p: &Plan,
        scalar: cranelift_codegen::ir::Block,
    ) {
        let i0 = self.get(st, p.i);
        let end = self.get(st, p.end);
        let views: Vec<_> = p.views.iter().map(|v| self.view(st, v.reg)).collect();
        // ---- the test ----
        let zero = self.b.ins().iconst(I64, 0);
        let mut ok = self.b.ins().icmp(IntCC::SignedGreaterThanOrEqual, i0, zero);
        for (u, v) in p.views.iter().zip(&views) {
            let fits = self
                .b
                .ins()
                .icmp(IntCC::UnsignedLessThanOrEqual, end, v.len);
            ok = self.b.ins().band(ok, fits);
            if u.store {
                let live = self.b.ins().icmp_imm_s(IntCC::Equal, v.frozen, 0);
                ok = self.b.ins().band(ok, live);
            }
        }
        for a in 0..p.views.len() {
            for b in a + 1..p.views.len() {
                if !(p.views[a].store || p.views[b].store) {
                    continue;
                }
                let (wa, wb) = (width(p.views[a].el), width(p.views[b].el));
                // The bytes the loop touches: from the first to past the last element.
                let range = |em: &mut Self, v: &super::View, w: i64| {
                    let lo = em.b.ins().imul_imm_s(i0, w);
                    let lo = em.b.ins().iadd(v.ptr, lo);
                    let hi = em.b.ins().imul_imm_s(end, w);
                    let hi = em.b.ins().iadd(v.ptr, hi);
                    (lo, hi)
                };
                let (alo, ahi) = range(self, &views[a], wa);
                let (blo, bhi) = range(self, &views[b], wb);
                let d1 = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, ahi, blo);
                let d2 = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, bhi, alo);
                let mut fine = self.b.ins().bor(d1, d2);
                if wa == wb {
                    let same = self.b.ins().icmp(IntCC::Equal, views[a].ptr, views[b].ptr);
                    fine = self.b.ins().bor(fine, same);
                }
                ok = self.b.ins().band(ok, fine);
            }
        }
        // ---- the values made once ----
        let mut vals: Vec<Option<Pair>> = vec![None; p.tys.len()];
        for pre in &p.pre {
            match *pre {
                Pre::Splat64 { dst, reg } => {
                    let x = self.get(st, reg);
                    let s = self.b.ins().splat(F64X2, x);
                    vals[dst] = Some((s, s));
                }
                Pre::Const64 { dst, c } => {
                    let x = self.b.ins().f64const(c);
                    let s = self.b.ins().splat(F64X2, x);
                    vals[dst] = Some((s, s));
                }
                Pre::Const32 { dst, c } => {
                    let x = self.b.ins().f32const(c);
                    let s = self.b.ins().splat(F32X4, x);
                    vals[dst] = Some((s, s));
                }
            }
        }
        let limit = self.b.ins().iadd_imm_s(end, -LANES);
        let (head, run) = (self.b.create_block(), self.b.create_block());
        self.b.ins().brif(ok, head, &[], scalar, &[]);
        // ---- the loop: while `i + 4 < end`, so that the scalar loop runs at least once ----
        self.b.switch_to_block(head);
        let i = self.get(st, p.i);
        let more = self.b.ins().icmp(IntCC::SignedLessThan, i, limit);
        self.b.ins().brif(more, run, &[], scalar, &[]);
        self.b.switch_to_block(run);
        for op in &p.body {
            self.vector_op(op, p, &views, i, &mut vals);
        }
        #[cfg(test)]
        if let Some(addr) = self.vector_probe {
            let a = self.b.ins().iconst(I64, addr as i64);
            let n = self.b.ins().load(I64, MemFlagsData::trusted(), a, 0);
            let n = self.b.ins().iadd_imm_s(n, 1);
            self.b.ins().store(MemFlagsData::trusted(), n, a, 0);
        }
        let next = self.b.ins().iadd_imm_s(i, LANES);
        self.set(p.i, &Kind::Int, next);
        self.b.ins().jump(head, &[]);
        self.vectorized.push(self.an.lines[pc]);
    }

    fn vector_op(
        &mut self,
        op: &VOp,
        p: &Plan,
        views: &[super::View],
        i: Value,
        vals: &mut [Option<Pair>],
    ) {
        let fl = elem_flags();
        let get = |vals: &[Option<Pair>], n: usize| vals[n].expect("a value made before its use");
        match *op {
            VOp::Load { dst, view } => {
                let u = p.views[view];
                let off = self.b.ins().imul_imm_s(i, width(u.el));
                let addr = self.b.ins().iadd(views[view].ptr, off);
                vals[dst] = Some(if u.el == ElemKind::F64 {
                    (
                        self.b.ins().load(F64X2, fl, addr, 0),
                        self.b.ins().load(F64X2, fl, addr, 16),
                    )
                } else {
                    // Four `f32`: one vector, which both halves of the pair name.
                    let v = self.b.ins().load(F32X4, fl, addr, 0);
                    (v, v)
                });
            }
            VOp::Store { view, src } => {
                let u = p.views[view];
                let off = self.b.ins().imul_imm_s(i, width(u.el));
                let addr = self.b.ins().iadd(views[view].ptr, off);
                let (lo, hi) = get(vals, src);
                if u.el == ElemKind::F64 {
                    self.b.ins().store(fl, lo, addr, 0);
                    self.b.ins().store(fl, hi, addr, 16);
                } else {
                    self.b.ins().store(fl, lo, addr, 0);
                }
            }
            VOp::Bin { dst, op, a, b } => {
                let (x, y) = (get(vals, a), get(vals, b));
                let r = |em: &mut Self, x: Value, y: Value| match op {
                    Bin::Add => em.b.ins().fadd(x, y),
                    Bin::Sub => em.b.ins().fsub(x, y),
                    Bin::Mul => em.b.ins().fmul(x, y),
                    Bin::Div => em.b.ins().fdiv(x, y),
                    Bin::Min => em.vmin_max(x, y, true),
                    Bin::Max => em.vmin_max(x, y, false),
                };
                vals[dst] = Some((r(self, x.0, y.0), r(self, x.1, y.1)));
            }
            VOp::Un { dst, op, a } => {
                let (lo, hi) = get(vals, a);
                vals[dst] = Some(match op {
                    // Four `f32` in one `f32x4`: the low two and the high two, each widened.
                    Un::Promote => {
                        let high = self.high_to_low(lo);
                        (
                            self.b.ins().fvpromote_low(lo),
                            self.b.ins().fvpromote_low(high),
                        )
                    }
                    // Two `f64x2` narrowed to two `f32x4` (low two lanes) and joined.
                    Un::Demote => {
                        let d0 = self.b.ins().fvdemote(lo);
                        let d1 = self.b.ins().fvdemote(hi);
                        let v = self.join_low(d0, d1);
                        (v, v)
                    }
                    _ => {
                        let r = |em: &mut Self, x: Value| match op {
                            Un::Neg => em.b.ins().fneg(x),
                            Un::Abs => em.b.ins().fabs(x),
                            _ => em.b.ins().sqrt(x),
                        };
                        (r(self, lo), r(self, hi))
                    }
                });
            }
        }
    }

    fn lanes(&mut self, a: Value, b: Value, mask: [u8; 16]) -> Value {
        use cranelift_codegen::ir::types::I8X16;
        let little = MemFlagsData::new().with_endianness(Endianness::Little);
        let imm = self
            .b
            .func
            .dfg
            .immediates
            .push(cranelift_codegen::ir::ConstantData::from(&mask[..]));
        let (a, b) = (
            self.b.ins().bitcast(I8X16, little, a),
            self.b.ins().bitcast(I8X16, little, b),
        );
        let r = self.b.ins().shuffle(a, b, imm);
        self.b.ins().bitcast(F32X4, little, r)
    }

    /// The high two lanes of `v` moved to the low two.
    fn high_to_low(&mut self, v: Value) -> Value {
        let m = [8, 9, 10, 11, 12, 13, 14, 15, 8, 9, 10, 11, 12, 13, 14, 15];
        self.lanes(v, v, m)
    }

    /// The low two lanes of `a`, then the low two lanes of `b`.
    fn join_low(&mut self, a: Value, b: Value) -> Value {
        let m = [0, 1, 2, 3, 4, 5, 6, 7, 16, 17, 18, 19, 20, 21, 22, 23];
        self.lanes(a, b, m)
    }

    /// The language's `x.min(y)` (`rt_fmin`) or `x.max(y)` (`rt_fmax`) on two `f64x2`: a `nan`
    /// operand is ignored (`nan` only when both are, then the second), and for equal values (the
    /// two zeros are the only ones that differ in their bits) the bits of `x | y` for `min` (so
    /// `-0.0` when either is) and `x & y` for `max` (`+0.0` when either is).
    fn vmin_max(&mut self, x: Value, y: Value, min: bool) -> Value {
        let xn = self.b.ins().fcmp(FloatCC::Unordered, x, x);
        let yn = self.b.ins().fcmp(FloatCC::Unordered, y, y);
        let lt = self.b.ins().fcmp(FloatCC::LessThan, x, y);
        let gt = self.b.ins().fcmp(FloatCC::GreaterThan, x, y);
        let none = MemFlagsData::new();
        let xi = self.b.ins().bitcast(I64X2, none, x);
        let yi = self.b.ins().bitcast(I64X2, none, y);
        let (eq, take_y, take_x) = if min {
            (self.b.ins().bor(xi, yi), gt, lt)
        } else {
            (self.b.ins().band(xi, yi), lt, gt)
        };
        let take_x = self.b.ins().bor(take_x, yn);
        let r = self.b.ins().bitselect(take_y, yi, eq);
        let r = self.b.ins().bitselect(take_x, xi, r);
        let r = self.b.ins().bitselect(xn, yi, r);
        self.b.ins().bitcast(F64X2, none, r)
    }
}
