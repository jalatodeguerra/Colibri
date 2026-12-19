//! The budget hints of an entry (real-time design 7.4.4; plan row 15): what the Rust layer puts in
//! `io.budget` for one call, `base + per_frame * frames + per_event * events`, never below
//! `base`, derived at build time from the loop structure of the entry's call graph.
//!
//! # What is charged, and what the estimate counts
//!
//! Compiled loops charge one step for every back edge of a `while`, a `loop`, a `for` that is not
//! a counted range, one step for every item of a `for x in list` (at the item, its back edge being
//! a plain jump), and the trip count of a counted `for` once, as it is entered (the lowering,
//! [`super::lower`]). Either way a loop pays one step for each iteration it runs. The estimate is
//! therefore the worst number of iterations a call can run, summed over every loop of the entry
//! and everything it calls, as a linear form in two scales: the frames of the call and its
//! events.
//!
//! # How a loop's trip count is classified
//!
//! A loop's count is `end - start` (plus one for `..=` and `<=`), read from two values that are
//! traced back to where they were made ([`Ctx::trace`]), in the function itself:
//!
//! * a literal (`0..4`, `while i < 8`, `let mut i = -50`) is a **constant**;
//! * the length of a module `const` list written as a literal (`for x in TABLE`, with
//!   `const TABLE = [0.5, 0.25]`; also a `const` that is another such `const`) is a **constant**:
//!   a `const` is never written and a literal has the length it shows;
//! * the result of a host function that the embedder named a source of frames or of events
//!   ([`BudgetPolicy::frames_fns`], [`BudgetPolicy::events_fns`]: `module.name`), or the length of
//!   a buffer when the policy says buffers are frame-long ([`BudgetPolicy::buffer_len`]), is that
//!   **scale**; so is such a value plus or minus a literal, and times a literal that is not
//!   negative, and the literal part is kept (`0..frames() + 2` runs twice when there are no
//!   frames);
//! * anything else (a parameter, a field, a `while true` with a `break`, a value that two paths
//!   made differently, an operation the tracer does not know, a `for x in list` whose list is
//!   not a module `const` written as a literal) is **unknown**, and an unknown loop runs
//!   [`BudgetPolicy::unknown_trip`] iterations in the estimate.
//!
//! The **start** must be known as well as the end: `for i in a..b` is charged `b - a`, which is
//! more than `b` when `a` is negative, so a start that is not a constant (or the same multiple of
//! the same scale as the end) makes the loop unknown. A counted `for` is charged once, at its
//! entry, so its two values are all there is to read. A `while` is charged once per back edge,
//! and its compare (`i < n` or `i <= n`) gives its count only when the compare runs on every
//! trip, the counter `i` only ever counts up in the loop (every write of it is `i += k` with a
//! literal `k >= 1`) and one such step runs on every trip, and the bound is not written by the
//! loop after it is read: a `continue` before the step, a step on one branch, a step back or a
//! bound the body raises all make the loop unknown.
//!
//! The tracer is deliberately small and conservative: it follows straight-line code backwards, and
//! gives up (unknown) at the first join that a forward jump reaches (the instruction it starts at
//! included), at an instruction it does not have a rule for, and where the loop body itself may
//! write the register. An unknown loop makes the hint large, never small: a bound the tracer
//! cannot read must not be mistaken for a small one.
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
//! `colibri.toml` in the host package), which replace the derived numbers.
//!
//! The guarantee of 7.4.4 does not change: the charge does not depend on the hints, and a finite
//! budget is spent by a runaway loop, which then faults. What the hints add is that the limit
//! follows the work the call is entitled to instead of one limit for all. The estimate alone can
//! be huge, though: every unknown loop multiplies by `unknown_trip` (times the safety multiple),
//! so two unknown loops one inside the other give some `2^42` steps, and four saturate. Every
//! hint is therefore **capped** ([`BudgetPolicy::max_budget`], [`BUDGET_MAX`] by default): no
//! number of it is above the cap, and no call is given more (`BudgetHint::max`), so a runaway
//! faults within the cap's time however the loops are nested. An entry whose estimate for its
//! largest call is over the cap is reported ([`CapNote`]: `colibri build-rt` warns, naming the
//! entry and the outermost loop of unknown count on its costliest path); such a plugin wants the
//! overrides.

use std::collections::{BTreeMap, BTreeSet};

use colibri_check::hir::{FnId, GlobalId, IoAccessor, Program};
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
    /// The most steps any call of an entry is given ([`BUDGET_MAX`] by default): the hint's
    /// `max`, and the bound of its other numbers. Below `i64::MAX` (a larger one counts as
    /// `i64::MAX - 1`), so a build with the budget never records "no limit".
    pub max_budget: u64,
}

/// The default cap of a call's budget, `2^32` steps.
///
/// A step is one iteration of a compiled loop. The cheapest iteration there is (a counter and the
/// charge) takes 0.4 ns on a 2.3 GHz x86-64 server core (measured with
/// `tests_hints::the_default_cap_is_seconds_of_the_tightest_loop`), so `2^32` (4.3e9) steps take
/// at least 1.7 s, and a loop with a body takes longer per step. The longest call a host makes in
/// real time is its largest block at its lowest rate, and even 8192 frames at 8 kHz is about one
/// second: a call that does more steps than the cap misses any deadline it has, at any rate, so
/// the cap never refuses a call that could have been on time. A runaway loop meets it in about
/// two seconds at the fastest, and in a time proportional to its body otherwise, where an
/// uncapped hint of nested unknown loops (`2^44` steps and up, or `i64::MAX`) is hours, or never.
pub const BUDGET_MAX: u64 = 1 << 32;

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
            max_budget: BUDGET_MAX,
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
        h.update(&self.max_budget.to_le_bytes());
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

    /// The larger of each of the three: what a call that may run either of two functions costs
    /// at most.
    fn max(self, o: Cost) -> Cost {
        Cost {
            c: self.c.max(o.c),
            f: self.f.max(o.f),
            e: self.e.max(o.e),
        }
    }

    /// The iterations of a call with the policy's largest counts: what the loops are compared by.
    fn at_max(self, p: &BudgetPolicy) -> u64 {
        self.c
            .saturating_add(self.f.saturating_mul(p.max_frames))
            .saturating_add(self.e.saturating_mul(p.max_events))
    }
}

/// A loop that the build names in a warning: where it is, and whether its count was read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoopNote {
    /// The function it is in.
    pub function: String,
    /// Its source line (0: none known).
    pub line: u32,
    /// The build could not read its count, so it is taken to run
    /// [`BudgetPolicy::unknown_trip`] times.
    pub unknown: bool,
}

/// Why the budget of a function is at the cap ([`BudgetPolicy::max_budget`]): what the build
/// warns about for an entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapNote {
    /// What the hint would give a call of the policy's largest counts (`max_frames` frames and
    /// `max_events` events) without the cap, saturated.
    pub wanted: u64,
    /// The cap.
    pub cap: u64,
    /// The loop of the call graph that makes most of it: the outermost loop whose count is not
    /// known on the costliest path, or the outermost loop of that path if every count is known.
    /// `None` when there is no loop (the numbers are overrides).
    pub largest: Option<LoopNote>,
}

/// What [`estimate`] finds: the hint of every function and why some are at the cap.
pub(super) struct Estimate {
    pub hints: BTreeMap<FnId, BudgetHint>,
    pub capped: BTreeMap<FnId, CapNote>,
}

/// How many times a loop runs at most: `c`, plus `m` times a scale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Trip {
    c: u64,
    scaled: Option<(Scale, u64)>,
}

impl Trip {
    fn constant(c: u64) -> Trip {
        Trip { c, scaled: None }
    }

    /// The most iterations of a loop that counts up by at least one from `start` while it is
    /// below `end` (at most `end` with `incl`): `end - start (+ 1)`, never below zero, or `None`
    /// when the two values do not give a number (a start that is not known: it may be as low as
    /// it likes).
    fn between(start: Val, end: Val, incl: bool) -> Option<Trip> {
        let excess = |hi: i64, lo: i64| {
            let d = i128::from(hi) - i128::from(lo) + i128::from(incl);
            u64::try_from(d.max(0)).unwrap_or(u64::MAX)
        };
        match (start, end) {
            (Val::Const(s), Val::Const(e)) => Some(Trip::constant(excess(e, s))),
            // `m * scale + c - s`, and the scale is never negative.
            (Val::Const(s), Val::Scaled(scale, m, c)) => Some(Trip {
                c: excess(c, s),
                scaled: Some((scale, m)),
            }),
            // The same multiple of the same scale on both sides: the scale cancels.
            (Val::Scaled(s1, m1, c1), Val::Scaled(s2, m2, c2)) if (s1, m1) == (s2, m2) => {
                Some(Trip::constant(excess(c2, c1)))
            }
            _ => None,
        }
    }

    /// `self` times `body`, a linear form again: a product of two scales is bounded by the
    /// maximum of one of them.
    fn times(self, body: Cost, p: &BudgetPolicy) -> Cost {
        let n = self.c;
        let fixed = Cost {
            c: body.c.saturating_mul(n),
            f: body.f.saturating_mul(n),
            e: body.e.saturating_mul(n),
        };
        let scaled = match self.scaled {
            None => Cost::default(),
            Some((Scale::Frames, m)) => Cost {
                c: 0,
                f: m.saturating_mul(
                    body.c
                        .saturating_add(body.f.saturating_mul(p.max_frames))
                        .saturating_add(body.e.saturating_mul(p.max_events)),
                ),
                e: 0,
            },
            Some((Scale::Events, m)) => Cost {
                c: 0,
                f: 0,
                e: m.saturating_mul(
                    body.c
                        .saturating_add(body.e.saturating_mul(p.max_events))
                        .saturating_add(body.f.saturating_mul(p.max_frames)),
                ),
            },
        };
        fixed.add(scaled)
    }
}

/// What the tracer finds a register to hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Val {
    Const(i64),
    /// `m` times the scale, plus `c`.
    Scaled(Scale, u64, i64),
    Unknown,
}

/// The hints of every function of the call graph (`ans` is acyclic: the compiler refused
/// recursion), each capped at [`BudgetPolicy::max_budget`].
pub(super) fn estimate(
    ans: &BTreeMap<FnId, FnInfo<'_>>,
    prog: &Program,
    policy: &BudgetPolicy,
) -> Estimate {
    let mut costs: BTreeMap<FnId, (Cost, Option<LoopNote>)> = BTreeMap::new();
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
    let cap = policy.max_budget.min(i64::MAX as u64 - 1);
    let mut out = Estimate {
        hints: BTreeMap::new(),
        capped: BTreeMap::new(),
    };
    for f in ans.keys() {
        let (c, largest) = &costs[f];
        let k = policy.safety.max(1);
        let derive = |n: u64| n.saturating_mul(k);
        let wanted = Cost {
            c: policy.overrides[0].unwrap_or(derive(c.c)),
            f: policy.overrides[1].unwrap_or(derive(c.f)),
            e: policy.overrides[2].unwrap_or(derive(c.e)),
        };
        // No number above the cap reaches the record, and no call is given more than it
        // (`BudgetHint::for_call`): a runaway loop faults in bounded time, however many loops
        // whose counts are unknown are nested in the call graph.
        out.hints.insert(
            *f,
            BudgetHint {
                base: wanted.c.min(cap),
                per_frame: wanted.f.min(cap),
                per_event: wanted.e.min(cap),
                max: cap,
            },
        );
        let at_max = wanted.at_max(policy);
        if at_max > cap {
            out.capped.insert(
                *f,
                CapNote {
                    wanted: at_max,
                    cap,
                    largest: largest.clone(),
                },
            );
        }
    }
    out
}

/// One loop of a function.
struct Loop {
    /// The first pc of the loop (the target of its back edge) and the pc of the back edge.
    head: usize,
    back: usize,
    /// `None`: the count is not known, and the loop runs `unknown_trip` times.
    trip: Option<Trip>,
}

/// The cost of a function, and the loop that makes most of it.
fn function_cost(
    an: &FnInfo<'_>,
    prog: &Program,
    policy: &BudgetPolicy,
    callee_costs: &BTreeMap<FnId, (Cost, Option<LoopNote>)>,
) -> (Cost, Option<LoopNote>) {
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
    let mut notes: Vec<Option<LoopNote>> = vec![None; loops.len()];
    // Innermost first, so the children have a cost.
    for i in (0..loops.len()).rev() {
        let (head, back) = (loops[i].head, loops[i].back);
        let (body, inner) = ctx.region_cost(
            head,
            back + 1,
            &loops,
            &loop_cost,
            &notes,
            Some(i),
            callee_costs,
        );
        let own = Cost { c: 1, f: 0, e: 0 };
        let trip = loops[i].trip.unwrap_or(Trip::constant(policy.unknown_trip));
        loop_cost[i] = Some(trip.times(own.add(body), policy));
        // The outermost loop whose count is unknown on the costliest path names the nest; a
        // loop whose count is known names itself unless such a loop is inside it.
        let this = LoopNote {
            function: an.name.clone(),
            line: an
                .lines
                .get(back)
                .copied()
                .filter(|l| *l != 0)
                .or_else(|| an.lines.get(head).copied())
                .unwrap_or(0),
            unknown: loops[i].trip.is_none(),
        };
        notes[i] = Some(match inner {
            Some(n) if n.unknown && !this.unknown => n,
            _ => this,
        });
    }
    ctx.region_cost(0, n, &loops, &loop_cost, &notes, None, callee_costs)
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
    /// callee's), and the note of the costliest of those loops and calls.
    #[allow(clippy::too_many_arguments)]
    fn region_cost(
        &self,
        lo: usize,
        hi: usize,
        loops: &[Loop],
        loop_cost: &[Option<Cost>],
        notes: &[Option<LoopNote>],
        parent: Option<usize>,
        callee_costs: &BTreeMap<FnId, (Cost, Option<LoopNote>)>,
    ) -> (Cost, Option<LoopNote>) {
        let mut total = Cost::default();
        let mut largest: Option<(u64, LoopNote)> = None;
        let mut consider = |cost: Cost, note: &Option<LoopNote>| {
            let w = cost.at_max(self.policy);
            if let Some(note) = note
                && largest.as_ref().is_none_or(|(best, _)| w > *best)
            {
                largest = Some((w, note.clone()));
            }
        };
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
            let cost = loop_cost[k].unwrap_or_default();
            total = total.add(cost);
            consider(cost, &notes[k]);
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
                && let Some((cost, note)) = callee_costs.get(&g)
            {
                total = total.add(*cost);
                consider(*cost, note);
            }
            // A call through an interface runs one implementation: at most the costliest
            // (each of the three numbers at its largest), with the note of the costliest one.
            if let Op::CallDyn { site, .. } | Op::CallBound { site, .. } = self.an.code[pc]
                && let Ok((iface, method, _)) = self.an.iface_site(site)
                && let Ok(targets) = super::kinds::dyn_targets(self.an.prog, iface, method)
            {
                let mut worst = Cost::default();
                let mut note: Option<(u64, LoopNote)> = None;
                for (_, g) in targets {
                    if let Some((cost, n)) = callee_costs.get(&g) {
                        worst = worst.max(*cost);
                        let w = cost.at_max(self.policy);
                        if let Some(n) = n
                            && note.as_ref().is_none_or(|(best, _)| w > *best)
                        {
                            note = Some((w, n.clone()));
                        }
                    }
                }
                total = total.add(worst);
                consider(worst, &note.map(|(_, n)| n));
            }
        }
        (total, largest.map(|(_, n)| n))
    }

    /// The trip count of the loop whose back edge at `back` goes to `head`: what the loop is
    /// charged, at most. A counted `for` is charged `end - start` once, so both must be read; a
    /// `while` is charged one per back edge, so it needs a counter that only counts up, by at
    /// least one on every trip, from a start that is known, to a bound the body does not move,
    /// and a test of the two that every trip makes.
    fn loop_trip(&self, head: usize, back: usize) -> Option<Trip> {
        match self.an.code[back] {
            Op::ForRangeNext { .. } | Op::ForRangeNextIncl { .. } => {
                // The guard is the one or two instructions before the head.
                let h = [head.wrapping_sub(1), head.wrapping_sub(2)]
                    .into_iter()
                    .find(|&h| h < self.an.code.len() && self.an.counted_for(h).is_some())?;
                let (i, end, incl) = match self.an.code[h] {
                    Op::JmpNotLtI { a, b, .. } => (a, b, false),
                    Op::JmpNotLeI { a, b, .. } => (a, b, true),
                    _ => return None,
                };
                Trip::between(self.trace(i, h, 0), self.trace(end, h, 0), incl)
            }
            Op::Loop { .. } => {
                // A `while`: a fused compare in the loop that leaves it.
                for pc in head..back {
                    if self.an.states[pc].is_none() {
                        continue;
                    }
                    // Where the loop is left: past its back edge, or by the one `Jmp` that the
                    // bytecode compiler puts after the `Step` (and hook check) of the exit path.
                    let exits = |op_off: i64| {
                        let Ok(mut t) = usize::try_from(pc as i64 + 1 + op_off) else {
                            return false;
                        };
                        while t < self.an.code.len()
                            && matches!(self.an.code[t], Op::Step { .. } | Op::CheckHooks)
                        {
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
                    let (a, bound, incl) = match self.an.code[pc] {
                        Op::JmpNotLtI { a, b, off } if exits(i64::from(off)) => {
                            (a, self.trace(b, pc, 0), false)
                        }
                        Op::JmpNotLeI { a, b, off } if exits(i64::from(off)) => {
                            (a, self.trace(b, pc, 0), true)
                        }
                        Op::JmpNotLtIK { a, k, off } if exits(i64::from(off)) => {
                            (a, Val::Const(i64::from(k)), false)
                        }
                        Op::JmpNotLeIK { a, k, off } if exits(i64::from(off)) => {
                            (a, Val::Const(i64::from(k)), true)
                        }
                        // The compare was not fused into the jump: a bound that is a call with
                        // arguments (`e < io.count()`) is dropped between the two.
                        Op::JmpIfNot { r, off } if exits(i64::from(off)) => {
                            match self.unfused_compare(r, pc, head) {
                                Some((a, b, at, incl)) => (a, self.trace(b, at, 0), incl),
                                None => continue,
                            }
                        }
                        _ => continue,
                    };
                    if !self.runs_every_trip(pc, head, back) || !self.counts_up(a, head, back) {
                        continue;
                    }
                    let start = self.trace_entry(a, head, back);
                    if let Some(trip) = Trip::between(start, bound, incl) {
                        return Some(trip);
                    }
                }
                None
            }
            // A `for x in list`: one step per item, so the count is the length, known when the
            // list is a module `const` written as a literal. The compiler makes the list in a
            // register of its own, holds it (`HoldIter`) and nothing writes it until the loop is
            // left, so the three instructions before the head are the whole story: a straight
            // line that nothing jumps into.
            Op::Jmp { .. } => {
                let Op::ForListNext { a, .. } = *self.an.code.get(head)? else {
                    return None;
                };
                let pre = head.checked_sub(3)?;
                let (Op::GetGlobal { d, g }, Op::LoadInt { d: pos, .. }, Op::HoldIter { r }) = (
                    self.an.code[pre],
                    self.an.code[pre + 1],
                    self.an.code[pre + 2],
                ) else {
                    return None;
                };
                if d != a || r != a || pos != a + 1 {
                    return None;
                }
                if self.jumps.iter().any(|&(_, to)| to > pre && to < head) {
                    return None;
                }
                super::fold::list_len(self.prog, GlobalId(g)).map(Trip::constant)
            }
            _ => None,
        }
    }

    /// The compare `LtI`/`LeI` that made the flag `r` tested by the `JmpIfNot` at `pc`, when it is
    /// the straight line before it: the compare, then only drops of other registers and hook
    /// checks, with nothing jumping in between. Gives the two operand registers, where the compare
    /// is, and whether it is `<=`.
    fn unfused_compare(&self, r: u16, pc: usize, head: usize) -> Option<(u16, u16, usize, bool)> {
        let mut q = pc;
        while q > head {
            q -= 1;
            if self.an.states[q].is_none() {
                return None;
            }
            let (a, b, incl) = match self.an.code[q] {
                Op::LtI { d, a, b } if d == r => (a, b, false),
                Op::LeI { d, a, b } if d == r => (a, b, true),
                Op::CheckHooks => continue,
                Op::Drop { r: d } | Op::DropInert { r: d } | Op::DropCheck { r: d } if d != r => {
                    continue;
                }
                _ => return None,
            };
            // The drops must not be of the operands (the compare's values are read before them,
            // but a dropped operand is not one that the trace can follow), and nothing jumps
            // between the compare and the test.
            if (q + 1..=pc).any(|k| match self.an.code[k] {
                Op::Drop { r: d } | Op::DropInert { r: d } | Op::DropCheck { r: d } => {
                    d == a || d == b
                }
                _ => false,
            }) || self.jumps.iter().any(|&(_, to)| to > q && to <= pc)
            {
                return None;
            }
            return Some((a, b, q, incl));
        }
        None
    }

    /// Whether every trip of the loop `head..=back` runs instruction `p`: no path from the head
    /// to the back edge inside the loop goes around it (a path that leaves the loop ends the
    /// trip, and is no trip).
    fn runs_every_trip(&self, p: usize, head: usize, back: usize) -> bool {
        if p == head {
            return true;
        }
        let mut seen = vec![false; back + 1 - head];
        let mut stack = vec![head];
        while let Some(pc) = stack.pop() {
            if pc == p || pc < head || pc > back || seen[pc - head] {
                continue;
            }
            if pc == back {
                return false;
            }
            seen[pc - head] = true;
            if self.an.states[pc].is_none() {
                continue;
            }
            let mut op = self.an.code[pc];
            if let Some(slot) = op.jump_slot() {
                let off = match slot {
                    crate::bytecode::JumpSlot::Wide(o) => i64::from(*o),
                    crate::bytecode::JumpSlot::Narrow(o) => i64::from(*o),
                };
                if let Ok(to) = usize::try_from(pc as i64 + 1 + off) {
                    stack.push(to);
                }
            }
            if !matches!(
                op,
                Op::Jmp { .. }
                    | Op::Loop { .. }
                    | Op::Return { .. }
                    | Op::ReturnCopy { .. }
                    | Op::ReturnUnit
            ) {
                stack.push(pc + 1);
            }
        }
        true
    }

    /// Whether register `a` only counts up in the loop `head..=back` (every write of it is
    /// `a += k` with a literal `k >= 1`) and one of those writes runs on every trip.
    fn counts_up(&self, a: u16, head: usize, back: usize) -> bool {
        let mut every_trip = false;
        for pc in head..=back {
            if self.an.states[pc].is_none() {
                continue;
            }
            let op = self.an.code[pc];
            match self.writes(&op, a) {
                Writes::No => {}
                Writes::Yes => match op {
                    Op::AddIK { d, a: s, i } if d == a && s == a && i >= 1 => {
                        every_trip |= self.runs_every_trip(pc, head, back);
                    }
                    _ => return false,
                },
                Writes::Unknown => return false,
            }
        }
        every_trip
    }

    /// The `@io(accessor)` of the host function that `site` calls, if it is one.
    fn io_accessor(&self, site: u16) -> Option<IoAccessor> {
        let Some(Site::Host(id, ..)) = self.an.chunk.sites.get(usize::from(site)) else {
            return None;
        };
        self.prog.host_fns.get(id.0 as usize)?.io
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
        self.trace_from(r, p, depth, None)
    }

    /// What register `r` holds when the loop `head..=back` is entered: [`Ctx::trace`] from the
    /// head, past the loop's own back edge.
    fn trace_entry(&self, r: u16, head: usize, back: usize) -> Val {
        self.trace_from(r, head, 0, Some((head, back)))
    }

    /// [`Ctx::trace`]; the jumps into `p` from `skip` (a loop that starts at `p`) are not joins.
    fn trace_from(&self, r: u16, p: usize, depth: u8, skip: Option<(usize, usize)>) -> Val {
        if depth > 8 {
            return Val::Unknown;
        }
        let mut q = p;
        loop {
            // Leaving instruction `q` upwards crosses the label at `q`, if anything jumps there
            // (`p`'s own label too: a value read at a join may come from either path).
            for &(from, to) in self.jumps {
                if to != q || (q == p && skip.is_some_and(|(lo, hi)| lo <= from && from <= hi)) {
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
            if q == 0 {
                return Val::Unknown;
            }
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
        }
    }

    fn value_of(&self, op: &Op, at: usize, depth: u8) -> Val {
        // `v * mul`, for a literal `mul`; a scale times a negative number is not one.
        let times = |v: Val, mul: i64| match v {
            Val::Const(c) => c.checked_mul(mul).map_or(Val::Unknown, Val::Const),
            Val::Scaled(s, m, c) if mul >= 0 => c.checked_mul(mul).map_or(Val::Unknown, |c| {
                Val::Scaled(s, m.saturating_mul(mul as u64), c)
            }),
            _ => Val::Unknown,
        };
        // `v + k`.
        let plus = |v: Val, k: i64| match v {
            Val::Const(c) => c.checked_add(k).map_or(Val::Unknown, Val::Const),
            Val::Scaled(s, m, c) => c
                .checked_add(k)
                .map_or(Val::Unknown, |c| Val::Scaled(s, m, c)),
            Val::Unknown => Val::Unknown,
        };
        match *op {
            Op::LoadInt { i, .. } => Val::Const(i64::from(i)),
            Op::LoadK { k: idx, .. } => match self.an.chunk.consts.get(idx as usize) {
                Some(colibri_core::value::Value::Int(i)) => Val::Const(*i),
                _ => Val::Unknown,
            },
            Op::Copy { s, .. } | Op::Move { s, .. } => self.trace(s, at, depth + 1),
            Op::AddIK { a, i, .. } => plus(self.trace(a, at, depth + 1), i64::from(i)),
            Op::MulIK { a, i, .. } => times(self.trace(a, at, depth + 1), i64::from(i)),
            Op::AddI { a, b, .. } => {
                match (self.trace(a, at, depth + 1), self.trace(b, at, depth + 1)) {
                    (v, Val::Const(k)) | (Val::Const(k), v) => plus(v, k),
                    (Val::Scaled(s, m, c), Val::Scaled(t, n, d)) if s == t => c
                        .checked_add(d)
                        .map_or(Val::Unknown, |c| Val::Scaled(s, m.saturating_add(n), c)),
                    _ => Val::Unknown,
                }
            }
            Op::SubI { a, b, .. } => {
                match (self.trace(a, at, depth + 1), self.trace(b, at, depth + 1)) {
                    (v, Val::Const(k)) => k.checked_neg().map_or(Val::Unknown, |k| plus(v, k)),
                    _ => Val::Unknown,
                }
            }
            Op::MulI { a, b, .. } => {
                match (self.trace(a, at, depth + 1), self.trace(b, at, depth + 1)) {
                    (v, Val::Const(k)) | (Val::Const(k), v) => times(v, k),
                    _ => Val::Unknown,
                }
            }
            Op::CallHost { site, .. } => match self.host_name(site) {
                // The accessors of an io class say it themselves: no name list needed.
                _ if self.io_accessor(site) == Some(IoAccessor::Frames) => {
                    Val::Scaled(Scale::Frames, 1, 0)
                }
                _ if self.io_accessor(site) == Some(IoAccessor::EventCount) => {
                    Val::Scaled(Scale::Events, 1, 0)
                }
                Some(name) if self.policy.frames_fns.contains(&name) => {
                    Val::Scaled(Scale::Frames, 1, 0)
                }
                Some(name) if self.policy.events_fns.contains(&name) => {
                    Val::Scaled(Scale::Events, 1, 0)
                }
                _ => Val::Unknown,
            },
            Op::Buf {
                kind: BufKind::BufLen,
                ..
            } => self
                .policy
                .buffer_len
                .map_or(Val::Unknown, |s| Val::Scaled(s, 1, 0)),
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
            | Op::CallDyn { d, .. }
            | Op::CallBound { d, .. }
            | Op::Call { d, .. } => {
                // A call's argument window is clobbered too: every register from its base up.
                if let Op::CallHost { base, .. }
                | Op::Call { base, .. }
                | Op::CallDyn { base, .. }
                | Op::CallBound { base, .. } = *op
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
            | Op::CheckHooks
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
            Op::Drop { r: d } | Op::DropInert { r: d } | Op::DropCheck { r: d } => one(d),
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
