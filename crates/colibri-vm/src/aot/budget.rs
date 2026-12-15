//! The budget hints of an entry (real-time design 7.4.4; plan row 15): what the Rust layer puts in
//! `io.budget` for one call, `base + per_frame * frames + per_event * events`, never below
//! `base`, derived at build time from the loop structure of the entry's call graph.
//!
//! # What is charged, and what the estimate counts
//!
//! Compiled loops charge one step for every back edge of a `while`, a `loop`, a `for` that is not
//! a counted range, and the trip count of a counted `for` once, as it is entered (the lowering,
//! [`super::lower`]). Either way a loop pays one step for each iteration it runs. The estimate is
//! therefore the worst number of iterations a call can run, summed over every loop of the entry
//! and everything it calls, as a linear form in two scales: the frames of the call and its
//! events.
//!
//! # How a loop's trip count is classified
//!
//! Each loop's bound is traced back to where it was made ([`trace`]), in the function itself:
//!
//! * a literal (`0..4`, `while i < 8`) is a **constant**;
//! * the result of a host function that the embedder named a source of frames or of events
//!   ([`BudgetPolicy::frames_fns`], [`BudgetPolicy::events_fns`]: `module.name`), or the length of
//!   a buffer when the policy says buffers are frame-long ([`BudgetPolicy::buffer_len`]), is that
//!   **scale**; so is such a value plus or minus a literal, and times a literal;
//! * anything else (a parameter, a field, a `while true` with a `break`, a bound that two paths
//!   made differently, an operation the tracer does not know) is **unknown**, and an unknown loop
//!   runs [`BudgetPolicy::unknown_trip`] iterations in the estimate.
//!
//! The tracer is deliberately small and conservative: it follows straight-line code backwards, and
//! gives up (unknown) at the first join that a forward jump reaches, at an instruction it does not
//! have a rule for, and where the loop body itself may write the register. An unknown loop makes
//! the hint large, never small: a bound the tracer cannot read must not be mistaken for a small
//! one. A start value is assumed not to be negative (`for i in a..b` runs at most `b` times).
//!
//! # From loops to the three numbers
//!
//! A loop costs `trip * (1 + what its body costs)`: its own step, the loops inside it, and the
//! callees called from it (their costs are the same estimate, computed first). The two branches of
//! an `if` are both counted. A product of two scales is not linear: a loop over the frames that
//! contains an event loop is charged as frames times the **maximum** number of events
//! ([`BudgetPolicy::max_events`]), and the other way round with [`BudgetPolicy::max_frames`], so
//! that the number stays an upper bound for every call within those maxima. The total is then
//! multiplied by the safety multiple ([`BudgetPolicy::safety`], 4 by default: the estimate counts
//! iterations, and a code change that adds a loop level or a conditional second pass must not
//! start faulting a plugin that ran).
//!
//! **What it does not do.** Parameters are not followed across calls: a helper that loops over
//! its parameter `n` is an unknown loop wherever it is called from (an unknown loop is
//! `unknown_trip`, a million iterations by default). The embedder that wants a tighter number for
//! such a plugin passes the three overrides ([`BudgetPolicy::overrides`], `[realtime]` of
//! `colibri.toml` in the `clap` package), which replace the derived numbers.
//!
//! The guarantee of 7.4.4 does not change: every number is finite, so a runaway loop spends the
//! budget and faults. What the hints add is that the limit follows the work the call is entitled
//! to instead of one limit for all.

use std::collections::{BTreeMap, BTreeSet};

use colibri_check::hir::{FnId, Program};
use colibri_rt_abi::BudgetHint;
use colibri_rt_abi::hash::Sha256;

use super::kinds::FnInfo;
use crate::bytecode::{BufKind, Op, Site};

/// What a bound is proportional to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scale {
    /// The frames of the call (`IoBlock.frames`).
    Frames,
    /// The events of the call (`IoBlock.events.count`).
    Events,
}

/// How the hints are derived: everything that changes them, so everything the object's build
/// options digest covers ([`BudgetPolicy::digest`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetPolicy {
    /// The multiple applied to the estimate.
    pub safety: u64,
    /// The iterations an unknown loop is taken to run.
    pub unknown_trip: u64,
    /// The most frames a call has, for the product of a frame loop and an event loop.
    pub max_frames: u64,
    /// The most events a call has.
    pub max_events: u64,
    /// The host functions (`module.name`) whose result is the number of frames.
    pub frames_fns: Vec<String>,
    /// The host functions whose result is the number of events.
    pub events_fns: Vec<String>,
    /// What the length of a buffer is proportional to, if anything.
    pub buffer_len: Option<Scale>,
    /// Numbers that replace the derived `base`, `per_frame` and `per_event`.
    pub overrides: [Option<u64>; 3],
}

impl Default for BudgetPolicy {
    fn default() -> BudgetPolicy {
        BudgetPolicy {
            safety: 4,
            unknown_trip: 1 << 20,
            max_frames: 8192,
            max_events: 1024,
            frames_fns: Vec::new(),
            events_fns: Vec::new(),
            buffer_len: None,
            overrides: [None; 3],
        }
    }
}

impl BudgetPolicy {
    /// A digest of the policy, which the build options carry (and so the program hash): sorted
    /// names, each number in a fixed width, so the same policy always has the same digest.
    pub fn digest(&self) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(b"colibri-budget-policy\0");
        for n in [
            self.safety,
            self.unknown_trip,
            self.max_frames,
            self.max_events,
        ] {
            h.update(&n.to_le_bytes());
        }
        for names in [&self.frames_fns, &self.events_fns] {
            let sorted: BTreeSet<&String> = names.iter().collect();
            h.update(&(sorted.len() as u64).to_le_bytes());
            for n in sorted {
                h.update(&(n.len() as u64).to_le_bytes());
                h.update(n.as_bytes());
            }
        }
        h.update(&[match self.buffer_len {
            None => 0,
            Some(Scale::Frames) => 1,
            Some(Scale::Events) => 2,
        }]);
        for o in self.overrides {
            h.update(&[u8::from(o.is_some())]);
            h.update(&o.unwrap_or(0).to_le_bytes());
        }
        h.finish()
    }
}

/// The estimate of a function: iterations as `c + f * frames + e * events`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Cost {
    c: u64,
    f: u64,
    e: u64,
}

impl Cost {
    fn add(self, o: Cost) -> Cost {
        Cost {
            c: self.c.saturating_add(o.c),
            f: self.f.saturating_add(o.f),
            e: self.e.saturating_add(o.e),
        }
    }
}

/// How many times a loop runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trip {
    Const(u64),
    /// `mult` times the scale.
    Scaled(Scale, u64),
}

impl Trip {
    /// `self` times `body`, a linear form again: a product of two scales is bounded by the
    /// maximum of one of them.
    fn times(self, body: Cost, p: &BudgetPolicy) -> Cost {
        match self {
            Trip::Const(n) => Cost {
                c: body.c.saturating_mul(n),
                f: body.f.saturating_mul(n),
                e: body.e.saturating_mul(n),
            },
            Trip::Scaled(Scale::Frames, m) => Cost {
                c: 0,
                f: m.saturating_mul(
                    body.c
                        .saturating_add(body.f.saturating_mul(p.max_frames))
                        .saturating_add(body.e.saturating_mul(p.max_events)),
                ),
                e: 0,
            },
            Trip::Scaled(Scale::Events, m) => Cost {
                c: 0,
                f: 0,
                e: m.saturating_mul(
                    body.c
                        .saturating_add(body.e.saturating_mul(p.max_events))
                        .saturating_add(body.f.saturating_mul(p.max_frames)),
                ),
            },
        }
    }
}

/// What the tracer finds a register to hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Val {
    Const(i64),
    Scaled(Scale, u64),
    Unknown,
}

/// The hints of every function of the call graph (`ans` is acyclic: the compiler refused
/// recursion).
pub(super) fn estimate(
    ans: &BTreeMap<FnId, FnInfo<'_>>,
    prog: &Program,
    policy: &BudgetPolicy,
) -> BTreeMap<FnId, BudgetHint> {
    let mut costs: BTreeMap<FnId, Cost> = BTreeMap::new();
    // Callees first.
    fn post_order(
        ans: &BTreeMap<FnId, FnInfo<'_>>,
        f: FnId,
        seen: &mut BTreeSet<FnId>,
        out: &mut Vec<FnId>,
    ) {
        if !seen.insert(f) {
            return;
        }
        for g in &ans[&f].calls {
            if ans.contains_key(g) {
                post_order(ans, *g, seen, out);
            }
        }
        out.push(f);
    }
    let (mut order, mut seen) = (Vec::new(), BTreeSet::new());
    for root in ans.keys() {
        post_order(ans, *root, &mut seen, &mut order);
    }
    for f in order {
        let cost = function_cost(&ans[&f], prog, policy, &costs);
        costs.insert(f, cost);
    }
    ans.keys()
        .map(|f| {
            let c = costs[f];
            let k = policy.safety.max(1);
            let derive = |n: u64| n.saturating_mul(k);
            let hint = BudgetHint {
                base: policy.overrides[0].unwrap_or(derive(c.c)),
                per_frame: policy.overrides[1].unwrap_or(derive(c.f)),
                per_event: policy.overrides[2].unwrap_or(derive(c.e)),
            };
            (*f, hint)
        })
        .collect()
}

/// One loop of a function.
struct Loop {
    /// The first pc of the loop (the target of its back edge) and the pc of the back edge.
    head: usize,
    back: usize,
    trip: Trip,
}

fn function_cost(
    an: &FnInfo<'_>,
    prog: &Program,
    policy: &BudgetPolicy,
    callee_costs: &BTreeMap<FnId, Cost>,
) -> Cost {
    let n = an.code.len();
    let live = |pc: usize| an.states[pc].is_some();
    // Every jump: from where to where.
    let mut jumps: Vec<(usize, usize)> = Vec::new();
    for (pc, &code) in an.code.iter().enumerate() {
        if !live(pc) {
            continue;
        }
        let mut op = code;
        if let Some(slot) = op.jump_slot() {
            let off = match slot {
                crate::bytecode::JumpSlot::Wide(o) => i64::from(*o),
                crate::bytecode::JumpSlot::Narrow(o) => i64::from(*o),
            };
            if let Ok(to) = usize::try_from(pc as i64 + 1 + off) {
                jumps.push((pc, to));
            }
        }
    }
    let ctx = Ctx {
        an,
        prog,
        policy,
        jumps: &jumps,
    };
    // The loops: every backward jump.
    let mut loops: Vec<Loop> = Vec::new();
    for &(from, to) in &jumps {
        if to <= from {
            loops.push(Loop {
                head: to,
                back: from,
                trip: ctx.loop_trip(to, from),
            });
        }
    }
    // Outer loops first: the larger interval.
    loops.sort_by_key(|l| (l.head, std::cmp::Reverse(l.back)));
    let mut loop_cost: Vec<Option<Cost>> = vec![None; loops.len()];
    // Innermost first, so the children have a cost.
    for i in (0..loops.len()).rev() {
        let (head, back) = (loops[i].head, loops[i].back);
        let body = ctx.region_cost(head, back + 1, &loops, &loop_cost, Some(i), callee_costs);
        let own = Cost { c: 1, f: 0, e: 0 };
        loop_cost[i] = Some(loops[i].trip.times(own.add(body), policy));
    }
    ctx.region_cost(0, n, &loops, &loop_cost, None, callee_costs)
}

struct Ctx<'a, 'b> {
    an: &'a FnInfo<'b>,
    prog: &'a Program,
    policy: &'a BudgetPolicy,
    jumps: &'a [(usize, usize)],
}

impl Ctx<'_, '_> {
    /// The cost of the pcs `lo..hi`, outside every loop but those that are not inside `parent`
    /// (the loops directly in it are added by their own cost; the calls directly in it by their
    /// callee's).
    fn region_cost(
        &self,
        lo: usize,
        hi: usize,
        loops: &[Loop],
        loop_cost: &[Option<Cost>],
        parent: Option<usize>,
        callee_costs: &BTreeMap<FnId, Cost>,
    ) -> Cost {
        let mut total = Cost::default();
        // The loops directly in the region: inside it, and not inside another loop that is
        // inside it (and is not the parent itself).
        let inside = |k: usize| loops[k].head >= lo && loops[k].back < hi && Some(k) != parent;
        let direct: Vec<usize> = (0..loops.len())
            .filter(|&k| {
                inside(k)
                    && !(0..loops.len()).any(|m| {
                        m != k
                            && inside(m)
                            && Some(m) != parent
                            && loops[m].head <= loops[k].head
                            && loops[k].back <= loops[m].back
                            && (loops[m].head, loops[m].back) != (loops[k].head, loops[k].back)
                    })
            })
            .collect();
        for &k in &direct {
            total = total.add(loop_cost[k].unwrap_or_default());
        }
        for pc in lo..hi.min(self.an.code.len()) {
            if self.an.states[pc].is_none() {
                continue;
            }
            // A call inside one of the direct loops is that loop's.
            if direct
                .iter()
                .any(|&k| loops[k].head <= pc && pc <= loops[k].back)
            {
                continue;
            }
            if let Op::Call { site, .. } = self.an.code[pc]
                && let Ok(g) = self.an.call_site(site)
            {
                total = total.add(callee_costs.get(&g).copied().unwrap_or_default());
            }
        }
        total
    }

    /// The trip count of the loop whose back edge at `back` goes to `head`.
    fn loop_trip(&self, head: usize, back: usize) -> Trip {
        let unknown = Trip::Const(self.policy.unknown_trip);
        let as_trip = |v: Val| match v {
            Val::Const(c) => Trip::Const(c.max(0) as u64),
            Val::Scaled(s, m) => Trip::Scaled(s, m),
            Val::Unknown => unknown,
        };
        match self.an.code[back] {
            Op::ForRangeNext { end, .. } | Op::ForRangeNextIncl { end, .. } => {
                // The guard is the one or two instructions before the head.
                let Some(h) = [head.wrapping_sub(1), head.wrapping_sub(2)]
                    .into_iter()
                    .find(|&h| h < self.an.code.len() && self.an.counted_for(h).is_some())
                else {
                    return unknown;
                };
                let incl = u64::from(matches!(self.an.code[back], Op::ForRangeNextIncl { .. }));
                match as_trip(self.trace(end, h, 0)) {
                    Trip::Const(c) => Trip::Const(c.saturating_add(incl)),
                    Trip::Scaled(s, m) => Trip::Scaled(s, m),
                }
            }
            Op::Loop { .. } => {
                // A `while`: the first fused compare in the loop that leaves it.
                for pc in head..back {
                    if self.an.states[pc].is_none() {
                        continue;
                    }
                    // Where the loop is left: past its back edge, or by the one `Jmp` that the
                    // bytecode compiler puts after the `Step` of the exit path.
                    let exits = |op_off: i64| {
                        let Ok(mut t) = usize::try_from(pc as i64 + 1 + op_off) else {
                            return false;
                        };
                        while t < self.an.code.len() && matches!(self.an.code[t], Op::Step { .. }) {
                            t += 1;
                        }
                        if t > back {
                            return true;
                        }
                        let Some(Op::Jmp { off }) = self.an.code.get(t).copied() else {
                            return false;
                        };
                        usize::try_from(t as i64 + 1 + i64::from(off)).is_ok_and(|to| to > back)
                    };
                    match self.an.code[pc] {
                        Op::JmpNotLtI { b, off, .. } | Op::JmpNotLeI { b, off, .. }
                            if exits(i64::from(off)) =>
                        {
                            return as_trip(self.trace(b, pc, 0));
                        }
                        Op::JmpNotLtIK { k, off, .. } | Op::JmpNotLeIK { k, off, .. }
                            if exits(i64::from(off)) =>
                        {
                            return Trip::Const(i64::from(k).max(0) as u64);
                        }
                        _ => {}
                    }
                }
                unknown
            }
            _ => unknown,
        }
    }

    fn host_name(&self, site: u16) -> Option<String> {
        let Some(Site::Host(id, ..)) = self.an.chunk.sites.get(usize::from(site)) else {
            return None;
        };
        let hf = self.prog.host_fns.get(id.0 as usize)?;
        Some(format!("{}.{}", hf.module, hf.name))
    }

    /// What register `r` holds just before instruction `p` runs, from the straight-line code
    /// before it (see the module documentation for what it gives up on).
    fn trace(&self, r: u16, p: usize, depth: u8) -> Val {
        if depth > 8 {
            return Val::Unknown;
        }
        let mut q = p;
        while q > 0 {
            q -= 1;
            if self.an.states[q].is_none() {
                continue;
            }
            let op = self.an.code[q];
            match self.writes(&op, r) {
                Writes::No => {}
                Writes::Unknown => return Val::Unknown,
                Writes::Yes => return self.value_of(&op, q, depth),
            }
            // Leaving instruction `q` upwards crosses the label at `q`, if anything jumps there.
            for &(from, to) in self.jumps {
                if to != q {
                    continue;
                }
                if from < q {
                    // A join of a forward jump: another path may have made `r` differently.
                    return Val::Unknown;
                }
                // A loop head: `r` holds the same on re-entry if the body leaves it alone.
                if (q..=from).any(|pc| {
                    self.an.states[pc].is_some() && self.writes(&self.an.code[pc], r) != Writes::No
                }) {
                    return Val::Unknown;
                }
            }
        }
        Val::Unknown
    }

    fn value_of(&self, op: &Op, at: usize, depth: u8) -> Val {
        let k = |v: Val, mul: i64| match v {
            Val::Const(c) => c.checked_mul(mul).map_or(Val::Unknown, Val::Const),
            Val::Scaled(s, m) if mul >= 0 => Val::Scaled(s, m.saturating_mul(mul as u64)),
            _ => Val::Unknown,
        };
        match *op {
            Op::LoadInt { i, .. } => Val::Const(i64::from(i)),
            Op::LoadK { k: idx, .. } => match self.an.chunk.consts.get(idx as usize) {
                Some(colibri_core::value::Value::Int(i)) => Val::Const(*i),
                _ => Val::Unknown,
            },
            Op::Copy { s, .. } | Op::Move { s, .. } => self.trace(s, at, depth + 1),
            Op::AddIK { a, i, .. } => match self.trace(a, at, depth + 1) {
                Val::Const(c) => c.checked_add(i64::from(i)).map_or(Val::Unknown, Val::Const),
                v => v,
            },
            Op::MulIK { a, i, .. } => k(self.trace(a, at, depth + 1), i64::from(i)),
            Op::AddI { a, b, .. } => {
                match (self.trace(a, at, depth + 1), self.trace(b, at, depth + 1)) {
                    (Val::Const(x), Val::Const(y)) => {
                        x.checked_add(y).map_or(Val::Unknown, Val::Const)
                    }
                    (Val::Scaled(s, m), Val::Const(_)) | (Val::Const(_), Val::Scaled(s, m)) => {
                        Val::Scaled(s, m)
                    }
                    (Val::Scaled(s, m), Val::Scaled(t, n)) if s == t => {
                        Val::Scaled(s, m.saturating_add(n))
                    }
                    _ => Val::Unknown,
                }
            }
            Op::SubI { a, b, .. } => {
                match (self.trace(a, at, depth + 1), self.trace(b, at, depth + 1)) {
                    (Val::Const(x), Val::Const(y)) => {
                        x.checked_sub(y).map_or(Val::Unknown, Val::Const)
                    }
                    (Val::Scaled(s, m), Val::Const(_)) => Val::Scaled(s, m),
                    _ => Val::Unknown,
                }
            }
            Op::MulI { a, b, .. } => {
                match (self.trace(a, at, depth + 1), self.trace(b, at, depth + 1)) {
                    (Val::Const(x), Val::Const(y)) => {
                        x.checked_mul(y).map_or(Val::Unknown, Val::Const)
                    }
                    (v @ Val::Scaled(..), Val::Const(c)) | (Val::Const(c), v @ Val::Scaled(..)) => {
                        k(v, c)
                    }
                    _ => Val::Unknown,
                }
            }
            Op::CallHost { site, .. } => match self.host_name(site) {
                Some(name) if self.policy.frames_fns.contains(&name) => {
                    Val::Scaled(Scale::Frames, 1)
                }
                Some(name) if self.policy.events_fns.contains(&name) => {
                    Val::Scaled(Scale::Events, 1)
                }
                _ => Val::Unknown,
            },
            Op::Buf {
                kind: BufKind::BufLen,
                ..
            } => self
                .policy
                .buffer_len
                .map_or(Val::Unknown, |s| Val::Scaled(s, 1)),
            _ => Val::Unknown,
        }
    }

    /// Whether `op` writes register `r`.
    fn writes(&self, op: &Op, r: u16) -> Writes {
        let one = |d: u16| {
            if d == r { Writes::Yes } else { Writes::No }
        };
        match *op {
            Op::LoadUnit { d }
            | Op::LoadBool { d, .. }
            | Op::LoadInt { d, .. }
            | Op::LoadK { d, .. }
            | Op::Copy { d, .. }
            | Op::AddI { d, .. }
            | Op::SubI { d, .. }
            | Op::MulI { d, .. }
            | Op::DivI { d, .. }
            | Op::RemI { d, .. }
            | Op::AddIK { d, .. }
            | Op::MulIK { d, .. }
            | Op::DivIK { d, .. }
            | Op::RemIK { d, .. }
            | Op::AddF { d, .. }
            | Op::SubF { d, .. }
            | Op::MulF { d, .. }
            | Op::DivF { d, .. }
            | Op::LtI { d, .. }
            | Op::LeI { d, .. }
            | Op::EqI { d, .. }
            | Op::NeI { d, .. }
            | Op::Math { d, .. }
            | Op::CallHost { d, .. }
            | Op::Call { d, .. } => {
                // A call's argument window is clobbered too: every register from its base up.
                if let Op::CallHost { base, .. } | Op::Call { base, .. } = *op
                    && r >= base
                    && r != d
                {
                    return Writes::Unknown;
                }
                one(d)
            }
            Op::Move { d, s } => {
                if s == r && d != r {
                    Writes::Unknown
                } else {
                    one(d)
                }
            }
            Op::Buf { kind, x, .. } => match kind {
                BufKind::BufSet | BufKind::BufSetN => Writes::No,
                _ => one(x),
            },
            Op::ForRangeNext { i, .. } | Op::ForRangeNextIncl { i, .. } => one(i),
            Op::Step { .. }
            | Op::Mark
            | Op::Jmp { .. }
            | Op::JmpIf { .. }
            | Op::JmpIfNot { .. }
            | Op::Loop { .. }
            | Op::JmpNotLtI { .. }
            | Op::JmpNotLeI { .. }
            | Op::JmpNotEqI { .. }
            | Op::JmpNotNeI { .. }
            | Op::JmpNotLtIK { .. }
            | Op::JmpNotLeIK { .. }
            | Op::JmpNotGtIK { .. }
            | Op::JmpNotGeIK { .. }
            | Op::JmpNotEqIK { .. }
            | Op::JmpNotNeIK { .. }
            | Op::Site { .. } => Writes::No,
            Op::Drop { r: d } | Op::DropInert { r: d } => one(d),
            _ => Writes::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Writes {
    Yes,
    No,
    Unknown,
}
