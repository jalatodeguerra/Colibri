//! The kind analysis and liveness that decide what native code holds in variables.
//!
//! A forward dataflow over the control-flow graph of the chunk, back edges included, gives for
//! every instruction the state of every register: either `Mem` (the frame's memory is the truth
//! and native code has no variable for it) or `Var(kind, dirty)` (a variable holds the value;
//! `dirty` means memory is behind it). Kinds are `Unit`, `Int`, `Float`, `Bool`. Reading a `Mem`
//! register as a kind loads it with a tag test (an exit when the tag is another), after which it
//! is `Var(kind, clean)`.
//!
//! The analysis models what the interpreter does to registers: `Move` leaves its source `Unit`,
//! a call leaves its window (`base` and above) and its result to memory, every exit hands
//! everything back. A register that is not live at a join is forgotten there (`Mem`) without
//! being written back: nothing reads it again, not even the interpreter after an exit (a
//! landing pad counts as a successor of every instruction it covers, and an instruction the
//! native code does not handle reads every register).
//!
//! Where a dirty register that is live meets another kind (or memory) at a join, the chunk is
//! declined: the interpreter runs it. That is conservative, and rare in code a compiler emits.

use crate::bytecode::{Chunk, Op, Site};
use crate::native::{FnSig, Kind, MAX_REGS};
use colibri_core::value::Value;

pub(crate) type Reg = u16;

/// A set of registers.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct Bits(Vec<u64>);

impl Bits {
    pub(crate) fn new() -> Bits {
        Bits(vec![0; MAX_REGS / 64])
    }

    pub(crate) fn all(n: usize) -> Bits {
        let mut b = Bits::new();
        for r in 0..n {
            b.set(r as Reg);
        }
        b
    }

    pub(crate) fn set(&mut self, r: Reg) {
        self.0[usize::from(r) / 64] |= 1 << (r % 64);
    }

    pub(crate) fn clear(&mut self, r: Reg) {
        self.0[usize::from(r) / 64] &= !(1 << (r % 64));
    }

    pub(crate) fn has(&self, r: Reg) -> bool {
        self.0[usize::from(r) / 64] >> (r % 64) & 1 != 0
    }

    fn or(&mut self, other: &Bits) -> bool {
        let mut changed = false;
        for (a, b) in self.0.iter_mut().zip(&other.0) {
            let n = *a | *b;
            changed |= n != *a;
            *a = n;
        }
        changed
    }
}

/// The state of one register.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Slot(u8);

impl Slot {
    pub(crate) const MEM: Slot = Slot(0);

    pub(crate) fn var(kind: Kind, dirty: bool) -> Slot {
        Slot(kind as u8 | if dirty { 0x80 } else { 0 })
    }

    pub(crate) fn kind(self) -> Option<Kind> {
        Kind::from_u32(u32::from(self.0 & 0x7f))
    }

    pub(crate) fn dirty(self) -> bool {
        self.0 & 0x80 != 0
    }
}

/// The states of all registers at a point.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct State(pub Vec<Slot>);

impl State {
    pub(crate) fn mem(n: usize) -> State {
        State(vec![Slot::MEM; n])
    }

    pub(crate) fn get(&self, r: Reg) -> Slot {
        self.0[usize::from(r)]
    }

    pub(crate) fn set(&mut self, r: Reg, s: Slot) {
        self.0[usize::from(r)] = s;
    }

    pub(crate) fn def(&mut self, r: Reg, k: Kind) {
        self.set(r, Slot::var(k, true));
    }
}

/// Why an instruction is an exit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Why {
    /// The native code has no lowering for the instruction.
    Unsupported,
    /// A register is not of the kind the instruction needs, statically.
    Kind,
}

/// What native code does at one instruction, from the state before it.
#[derive(Debug)]
pub(crate) struct Step {
    /// The instruction is an exit at its pc: nothing of it runs natively.
    pub exit: Option<Why>,
    /// The registers to load and tag-check before it.
    pub loads: Vec<(Reg, Kind)>,
    /// Where control goes next, with the state on the way.
    pub edges: Vec<(usize, State)>,
}

/// Registers an instruction reads and writes, for liveness; `None` for an instruction that native
/// code does not handle (it may read anything).
pub(crate) struct Ud {
    pub uses: [Option<Reg>; 3],
    pub defs: [Option<Reg>; 2],
    /// Reads every register from here up (a call's arguments).
    pub uses_from: Option<Reg>,
    /// Writes every register from here up.
    pub defs_from: Option<Reg>,
    /// Further registers read (a call's arguments, once the callee's arity is known).
    pub uses_extra: Vec<Reg>,
}

impl Ud {
    fn new(uses: &[Reg], defs: &[Reg]) -> Ud {
        let mut u = Ud {
            uses: [None; 3],
            defs: [None; 2],
            uses_from: None,
            defs_from: None,
            uses_extra: Vec::new(),
        };
        for (i, &r) in uses.iter().enumerate() {
            u.uses[i] = Some(r);
        }
        for (i, &r) in defs.iter().enumerate() {
            u.defs[i] = Some(r);
        }
        u
    }
}

pub(crate) fn ud(op: &Op) -> Option<Ud> {
    Some(match *op {
        Op::Step { .. } | Op::CheckHooks | Op::Jmp { .. } | Op::Loop { .. } | Op::ReturnUnit => {
            Ud::new(&[], &[])
        }
        Op::LoadUnit { d }
        | Op::LoadBool { d, .. }
        | Op::LoadInt { d, .. }
        | Op::LoadK { d, .. } => Ud::new(&[], &[d]),
        Op::Copy { d, s } | Op::Move { d, s } => {
            if matches!(op, Op::Move { .. }) && d != s {
                Ud::new(&[s], &[d, s])
            } else {
                Ud::new(&[s], &[d])
            }
        }
        Op::Drop { r } | Op::DropCheck { r } => Ud::new(&[r], &[r]),
        Op::DropN { r, n } => {
            let mut u = Ud::new(&[], &[]);
            // Registers `r..r+n` are all read and written; liveness only has room for two
            // registers explicitly, so a longer run reads and writes from `r` up.
            if n == 1 {
                u = Ud::new(&[r], &[r]);
            } else if n == 2 {
                u = Ud::new(&[r, r + 1], &[r, r + 1]);
            } else {
                u.uses_from = Some(r);
            }
            u
        }
        Op::AddI { d, a, b }
        | Op::SubI { d, a, b }
        | Op::MulI { d, a, b }
        | Op::DivI { d, a, b }
        | Op::RemI { d, a, b }
        | Op::LtI { d, a, b }
        | Op::LeI { d, a, b }
        | Op::EqI { d, a, b }
        | Op::NeI { d, a, b }
        | Op::AddF { d, a, b }
        | Op::SubF { d, a, b }
        | Op::MulF { d, a, b }
        | Op::DivF { d, a, b }
        | Op::LtF { d, a, b }
        | Op::LeF { d, a, b }
        | Op::EqF { d, a, b }
        | Op::NeF { d, a, b } => Ud::new(&[a, b], &[d]),
        Op::AddIK { d, a, .. }
        | Op::MulIK { d, a, .. }
        | Op::DivIK { d, a, .. }
        | Op::RemIK { d, a, .. }
        | Op::EqIK { d, a, .. }
        | Op::NeIK { d, a, .. }
        | Op::NegI { d, a }
        | Op::NegF { d, a }
        | Op::Not { d, a } => Ud::new(&[a], &[d]),
        Op::JmpIf { r, .. } | Op::JmpIfNot { r, .. } => Ud::new(&[r], &[]),
        Op::JmpNotLtI { a, b, .. }
        | Op::JmpNotLeI { a, b, .. }
        | Op::JmpNotEqI { a, b, .. }
        | Op::JmpNotNeI { a, b, .. } => Ud::new(&[a, b], &[]),
        Op::JmpNotLtIK { a, .. }
        | Op::JmpNotLeIK { a, .. }
        | Op::JmpNotGtIK { a, .. }
        | Op::JmpNotGeIK { a, .. }
        | Op::JmpNotEqIK { a, .. }
        | Op::JmpNotNeIK { a, .. } => Ud::new(&[a], &[]),
        Op::ForRangeNext { i, end, .. } | Op::ForRangeNextIncl { i, end, .. } => {
            Ud::new(&[i, end], &[i])
        }
        Op::Call { d, base, .. } => {
            let mut u = Ud::new(&[], &[d]);
            u.uses_from = Some(base);
            u.defs_from = Some(base);
            u
        }
        Op::Return { s } | Op::ReturnCopy { s } => Ud::new(&[s], &[]),
        _ => return None,
    })
}

/// The control-flow successors of an instruction as far as liveness cares (jump targets
/// resolved, back edges landing where the interpreter lands them), for any instruction.
pub(crate) fn landing(ops: &[Op], pc: usize, op: &Op) -> Option<(usize, i64)> {
    let (off, steps) = match *op {
        Op::Loop { off, steps } => (i64::from(off), steps),
        Op::ForRangeNext { off, steps, .. } | Op::ForRangeNextIncl { off, steps, .. } => {
            (i64::from(off), steps)
        }
        _ => return None,
    };
    let t = usize::try_from(pc as i64 + 1 + off).ok()?;
    if steps != 0 {
        Some((t, i64::from(steps)))
    } else if let Some(Op::Step { n }) = ops.get(t) {
        Some((t + 1, 1 + i64::from(*n)))
    } else {
        Some((t, 1))
    }
}

/// The successors of an instruction for liveness. Not a statement about what native code runs:
/// an unsupported instruction reads everything anyway.
fn live_succs(ops: &[Op], pc: usize, op: &Op, out: &mut Vec<usize>) {
    if let Some((t, _)) = landing(ops, pc, op) {
        out.push(t);
        if matches!(op, Op::ForRangeNext { .. } | Op::ForRangeNextIncl { .. }) {
            out.push(pc + 1);
        }
        return;
    }
    match op {
        Op::Return { .. }
        | Op::ReturnCopy { .. }
        | Op::ReturnUnit
        | Op::Resume
        | Op::Trap
        | Op::Unsupported { .. } => {}
        Op::Jmp { off } => out.push((pc as i64 + 1 + i64::from(*off)) as usize),
        _ => {
            out.push(pc + 1);
            if let Some(off) = op.jump_offset() {
                out.push((pc as i64 + 1 + off) as usize);
            }
        }
    }
}

/// What the analysis found.
pub(crate) struct Analysis<'a> {
    pub chunk: &'a Chunk,
    pub ops: Vec<Op>,
    pub nregs: usize,
    pub live_in: Vec<Bits>,
    /// The state before each instruction native code reaches, `None` for the others.
    pub pre: Vec<Option<State>>,
    /// The signatures of the functions of the program, by function number.
    pub sigs: &'a [FnSig],
}

/// Why a chunk is declined.
#[derive(Debug)]
pub(crate) struct Declined(pub &'static str);

impl<'a> Analysis<'a> {
    /// `sigs[f].arity` is the parameter count of function `f`: a `Call` reads only that many
    /// registers from its base (the registers above hold whatever an earlier call left there).
    /// `sigs[f].ret` is the kind its result is expected to have, which the result of a call is
    /// taken to have (the lowering checks it where the result does not arrive in a register).
    pub(crate) fn new(chunk: &'a Chunk, sigs: &'a [FnSig]) -> Analysis<'a> {
        let ops: Vec<Op> = chunk.real_code().iter().map(std::cell::Cell::get).collect();
        let nregs = usize::from(chunk.nregs);
        let mut a = Analysis {
            chunk,
            live_in: Vec::new(),
            pre: vec![None; ops.len()],
            ops,
            nregs,
            sigs,
        };
        a.liveness();
        a
    }

    /// Backward liveness over every instruction.
    fn liveness(&mut self) {
        let arities: Vec<u16> = self.sigs.iter().map(|s| s.arity).collect();
        let n = self.ops.len();
        let all = Bits::all(self.nregs);
        let mut live: Vec<Bits> = vec![Bits::new(); n + 1];
        // The pad that covers each instruction, if any.
        let pad_of = |pc: usize| -> Option<usize> {
            self.chunk
                .unwind
                .iter()
                .find(|e| (e.start as usize..e.end as usize).contains(&pc))
                .map(|e| e.pad as usize)
        };
        let succs: Vec<Vec<usize>> = (0..n)
            .map(|pc| {
                let mut v = Vec::new();
                live_succs(&self.ops, pc, &self.ops[pc], &mut v);
                if let Some(p) = pad_of(pc) {
                    v.push(p);
                }
                v.retain(|&s| s < n);
                v
            })
            .collect();
        let mut changed = true;
        while changed {
            changed = false;
            for pc in (0..n).rev() {
                let mut ud_pc = ud(&self.ops[pc]);
                if let (Some(u), Op::Call { base, site, .. }) = (ud_pc.as_mut(), self.ops[pc])
                    && let Some(Site::Call(f)) = self.chunk.sites.get(usize::from(site))
                    && let Some(&n) = arities.get(f.0 as usize)
                {
                    u.uses_from = None;
                    for r in usize::from(base)..(usize::from(base) + usize::from(n)).min(self.nregs)
                    {
                        u.uses_extra.push(r as Reg);
                    }
                }
                let new = match ud_pc {
                    None => all.clone(),
                    Some(u) => {
                        let mut out = Bits::new();
                        for &s in &succs[pc] {
                            out.or(&live[s]);
                        }
                        for d in u.defs.iter().flatten() {
                            out.clear(*d);
                        }
                        if let Some(from) = u.defs_from {
                            for r in usize::from(from)..self.nregs {
                                out.clear(r as Reg);
                            }
                        }
                        for r in u.uses.iter().flatten() {
                            out.set(*r);
                        }
                        if let Some(from) = u.uses_from {
                            for r in usize::from(from)..self.nregs {
                                out.set(r as Reg);
                            }
                        }
                        for r in &u.uses_extra {
                            out.set(*r);
                        }
                        out
                    }
                };
                if new != live[pc] {
                    live[pc] = new;
                    changed = true;
                }
            }
        }
        live.truncate(n);
        self.live_in = live;
    }

    /// Reads register `r` as `k` from state `st`: `Some(true)` it is a variable of that kind,
    /// `Some(false)` it must be loaded first (and is a clean variable afterwards), `None` it is
    /// a variable of another kind.
    fn read(st: &mut State, loads: &mut Vec<(Reg, Kind)>, r: Reg, k: Kind) -> bool {
        let s = st.get(r);
        match s.kind() {
            Some(k2) => k2 == k,
            None => {
                if !loads.iter().any(|&(x, _)| x == r) {
                    loads.push((r, k));
                }
                st.set(r, Slot::var(k, false));
                true
            }
        }
    }

    /// What the instruction at `pc` does from state `pre`.
    pub(crate) fn step(&self, pc: usize, pre: &State) -> Step {
        let op = self.ops[pc];
        let mut st = pre.clone();
        let mut loads = Vec::new();
        let exit = |why| Step {
            exit: Some(why),
            loads: Vec::new(),
            edges: Vec::new(),
        };
        let n = self.nregs;
        let ok = |r: Reg| usize::from(r) < n;
        macro_rules! rd {
            ($r:expr, $k:expr) => {
                if !ok($r) || !Self::read(&mut st, &mut loads, $r, $k) {
                    return exit(Why::Kind);
                }
            };
        }
        macro_rules! done {
            () => {
                return Step {
                    exit: None,
                    loads,
                    edges: vec![(pc + 1, st)],
                }
            };
        }
        // A conditional jump on integers: the loads happen on both edges.
        macro_rules! branch {
            ($off:expr) => {{
                let target = (pc as i64 + 1 + i64::from($off)) as usize;
                return Step {
                    exit: None,
                    loads,
                    edges: vec![(pc + 1, st.clone()), (target, st)],
                };
            }};
        }
        match op {
            Op::Step { .. } | Op::CheckHooks => done!(),
            Op::LoadUnit { d } if ok(d) => {
                st.def(d, Kind::Unit);
                done!()
            }
            Op::LoadBool { d, .. } if ok(d) => {
                st.def(d, Kind::Bool);
                done!()
            }
            Op::LoadInt { d, .. } if ok(d) => {
                st.def(d, Kind::Int);
                done!()
            }
            Op::LoadK { d, k } if ok(d) => {
                let kind = match self.chunk.consts.get(k as usize) {
                    Some(Value::Int(_)) => Kind::Int,
                    Some(Value::Float(_)) => Kind::Float,
                    Some(Value::Bool(_)) => Kind::Bool,
                    Some(Value::Unit) => Kind::Unit,
                    _ => return exit(Why::Unsupported),
                };
                st.def(d, kind);
                done!()
            }
            Op::Copy { d, s } | Op::Move { d, s } if ok(d) && ok(s) => {
                let Some(kind) = st.get(s).kind() else {
                    return exit(Why::Unsupported);
                };
                if d != s {
                    st.def(d, kind);
                    if matches!(op, Op::Move { .. }) {
                        st.def(s, Kind::Unit);
                    }
                }
                done!()
            }
            Op::Drop { r } | Op::DropCheck { r } if ok(r) => {
                if st.get(r).kind().is_some() {
                    st.def(r, Kind::Unit);
                }
                done!()
            }
            Op::DropN { r, n: cnt } if usize::from(r) + usize::from(cnt) <= n => {
                for i in (0..cnt).rev() {
                    if st.get(r + i).kind().is_some() {
                        st.def(r + i, Kind::Unit);
                    }
                }
                done!()
            }
            Op::AddI { d, a, b }
            | Op::SubI { d, a, b }
            | Op::MulI { d, a, b }
            | Op::DivI { d, a, b }
            | Op::RemI { d, a, b }
                if ok(d) =>
            {
                rd!(a, Kind::Int);
                rd!(b, Kind::Int);
                st.def(d, Kind::Int);
                done!()
            }
            Op::AddIK { d, a, .. }
            | Op::MulIK { d, a, .. }
            | Op::DivIK { d, a, .. }
            | Op::RemIK { d, a, .. }
            | Op::NegI { d, a }
                if ok(d) =>
            {
                rd!(a, Kind::Int);
                st.def(d, Kind::Int);
                done!()
            }
            Op::EqIK { d, a, .. } | Op::NeIK { d, a, .. } if ok(d) => {
                rd!(a, Kind::Int);
                st.def(d, Kind::Bool);
                done!()
            }
            Op::LtI { d, a, b }
            | Op::LeI { d, a, b }
            | Op::EqI { d, a, b }
            | Op::NeI { d, a, b }
                if ok(d) =>
            {
                rd!(a, Kind::Int);
                rd!(b, Kind::Int);
                st.def(d, Kind::Bool);
                done!()
            }
            Op::AddF { d, a, b }
            | Op::SubF { d, a, b }
            | Op::MulF { d, a, b }
            | Op::DivF { d, a, b }
                if ok(d) =>
            {
                rd!(a, Kind::Float);
                rd!(b, Kind::Float);
                st.def(d, Kind::Float);
                done!()
            }
            Op::NegF { d, a } if ok(d) => {
                rd!(a, Kind::Float);
                st.def(d, Kind::Float);
                done!()
            }
            Op::LtF { d, a, b }
            | Op::LeF { d, a, b }
            | Op::EqF { d, a, b }
            | Op::NeF { d, a, b }
                if ok(d) =>
            {
                rd!(a, Kind::Float);
                rd!(b, Kind::Float);
                st.def(d, Kind::Bool);
                done!()
            }
            Op::Not { d, a } if ok(d) => {
                rd!(a, Kind::Bool);
                st.def(d, Kind::Bool);
                done!()
            }
            Op::Jmp { off } => {
                let target = (pc as i64 + 1 + i64::from(off)) as usize;
                Step {
                    exit: None,
                    loads,
                    edges: vec![(target, st)],
                }
            }
            Op::JmpIf { r, off } | Op::JmpIfNot { r, off } => {
                rd!(r, Kind::Bool);
                branch!(off)
            }
            Op::JmpNotLtI { a, b, off }
            | Op::JmpNotLeI { a, b, off }
            | Op::JmpNotEqI { a, b, off }
            | Op::JmpNotNeI { a, b, off } => {
                rd!(a, Kind::Int);
                rd!(b, Kind::Int);
                branch!(off)
            }
            Op::JmpNotLtIK { a, off, .. }
            | Op::JmpNotLeIK { a, off, .. }
            | Op::JmpNotGtIK { a, off, .. }
            | Op::JmpNotGeIK { a, off, .. }
            | Op::JmpNotEqIK { a, off, .. }
            | Op::JmpNotNeIK { a, off, .. } => {
                rd!(a, Kind::Int);
                branch!(off)
            }
            Op::Loop { .. } => {
                let Some((t, _)) = landing(&self.ops, pc, &op) else {
                    return exit(Why::Unsupported);
                };
                Step {
                    exit: None,
                    loads,
                    edges: vec![(t, st)],
                }
            }
            Op::ForRangeNext { i, end, .. } | Op::ForRangeNextIncl { i, end, .. } => {
                rd!(i, Kind::Int);
                rd!(end, Kind::Int);
                let Some((t, _)) = landing(&self.ops, pc, &op) else {
                    return exit(Why::Unsupported);
                };
                // `ForRangeNext` writes `i` on both ways out; the inclusive form only on the way
                // back.
                let mut back = st.clone();
                back.def(i, Kind::Int);
                let mut out = st;
                if matches!(op, Op::ForRangeNext { .. }) {
                    out.def(i, Kind::Int);
                }
                Step {
                    exit: None,
                    loads,
                    edges: vec![(pc + 1, out), (t, back)],
                }
            }
            Op::Call { d, base, site } => {
                let Some(Site::Call(f)) = self.chunk.sites.get(usize::from(site)) else {
                    return exit(Why::Unsupported);
                };
                if !ok(d) || usize::from(base) > n {
                    return exit(Why::Unsupported);
                }
                for r in usize::from(base)..n {
                    st.set(r as Reg, Slot::MEM);
                }
                st.set(d, Slot::MEM);
                // A result of a kind native code holds is in a variable after the call, whichever
                // way the call was made (when it came back through the register file, the lowering
                // loads it and leaves the chunk if the tag is another). Dead, it is forgotten at
                // the join.
                if let Some(k) = self.sigs.get(f.0 as usize).and_then(|s| s.ret) {
                    st.def(d, k);
                }
                // The state on the edge is the one after the call returned.
                Step {
                    exit: None,
                    loads,
                    edges: vec![(pc + 1, st)],
                }
            }
            Op::Return { s } | Op::ReturnCopy { s } => {
                if !ok(s) {
                    return exit(Why::Unsupported);
                }
                // A register in memory is returned by the helper, whatever it holds.
                Step {
                    exit: None,
                    loads,
                    edges: Vec::new(),
                }
            }
            Op::ReturnUnit => Step {
                exit: None,
                loads,
                edges: Vec::new(),
            },
            _ => exit(Why::Unsupported),
        }
    }

    /// The state at an entry: the registers that are live there and were of a kind native code
    /// holds when the entry was compiled are loaded; everything else is memory.
    pub(crate) fn entry_state(
        &self,
        pc: usize,
        kinds: &[Option<Kind>],
    ) -> (State, Vec<(Reg, Kind)>) {
        let mut st = State::mem(self.nregs);
        let mut preload = Vec::new();
        for r in 0..self.nregs {
            if self.live_in[pc].has(r as Reg)
                && let Some(Some(k)) = kinds.get(r)
            {
                st.set(r as Reg, Slot::var(*k, false));
                preload.push((r as Reg, *k));
            }
        }
        (st, preload)
    }

    /// The state at the scalar entry of a function whose parameters have the kinds `params`: they
    /// are in variables, and memory is behind them (the caller wrote nothing to the frame).
    pub(crate) fn fast_entry_state(&self, pc: usize, params: &[Kind]) -> State {
        let mut st = State::mem(self.nregs);
        for (r, k) in params.iter().enumerate() {
            if r < self.nregs && self.live_in[pc].has(r as Reg) {
                st.set(r as Reg, Slot::var(*k, true));
            }
        }
        st
    }

    /// The state that crosses an edge into `target`: registers dead there are forgotten.
    fn across(&self, target: usize, mut st: State) -> State {
        for r in 0..self.nregs {
            if !self.live_in[target].has(r as Reg) {
                st.set(r as Reg, Slot::MEM);
            }
        }
        st
    }

    /// Joins `new` into the state before `target`. `Ok(true)` when it changed.
    fn join(&mut self, target: usize, new: State) -> Result<bool, Declined> {
        let new = self.across(target, new);
        let Some(old) = &mut self.pre[target] else {
            self.pre[target] = Some(new);
            return Ok(true);
        };
        let mut changed = false;
        for r in 0..old.0.len() {
            let (a, b) = (old.0[r], new.0[r]);
            if a == b {
                continue;
            }
            let joined = match (a.kind(), b.kind()) {
                (Some(ka), Some(kb)) if ka == kb => Slot::var(ka, a.dirty() || b.dirty()),
                (Some(_), None) if !a.dirty() => Slot::MEM,
                (None, Some(_)) if !b.dirty() => Slot::MEM,
                (Some(_), Some(_)) if !a.dirty() && !b.dirty() => Slot::MEM,
                _ => {
                    return Err(Declined(
                        "a live register is written back where its kind is not the same",
                    ));
                }
            };
            if joined != a {
                old.0[r] = joined;
                changed = true;
            }
        }
        Ok(changed)
    }

    /// Runs the forward dataflow from the entries to a fixed point.
    pub(crate) fn run(&mut self, entries: &[(usize, State)]) -> Result<(), Declined> {
        let mut work: Vec<usize> = Vec::new();
        for (pc, st) in entries {
            if *pc >= self.ops.len() {
                return Err(Declined("an entry past the code"));
            }
            if self.join(*pc, st.clone())? {
                work.push(*pc);
            }
        }
        while let Some(pc) = work.pop() {
            let pre = self.pre[pc].clone().expect("a state");
            let step = self.step(pc, &pre);
            for (t, st) in step.edges {
                if t >= self.ops.len() {
                    return Err(Declined("a jump past the code"));
                }
                if self.join(t, st)? {
                    work.push(t);
                }
            }
        }
        // A state that came from an instruction whose own state grew afterwards (so that it no
        // longer goes on, because it is an exit now) is stale: nothing reaches that code. Lowering
        // needs "has a state" to mean "control gets here", so what the final states do not reach
        // loses its state.
        let mut reached = vec![false; self.ops.len()];
        let mut stack: Vec<usize> = entries.iter().map(|e| e.0).collect();
        while let Some(pc) = stack.pop() {
            if std::mem::replace(&mut reached[pc], true) {
                continue;
            }
            let pre = self.pre[pc].clone().expect("a state");
            stack.extend(self.step(pc, &pre).edges.into_iter().map(|(t, _)| t));
        }
        for (pc, reached) in reached.into_iter().enumerate() {
            if !reached {
                self.pre[pc] = None;
            }
        }
        Ok(())
    }
}
