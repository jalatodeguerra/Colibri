//! The budget hints of the entries (plan row 15; design 7.4.4): `base + per_frame * frames +
//! per_event * events`, derived from the loop structure of the entry's call graph. The tests
//! read the estimate off small programs with the safety multiple at 1 (the estimate itself), run
//! the compiled code with the budget the hint gives for a call and check that it is enough and
//! that one step less is not (frames and events are set in the block, and two host functions
//! read them), and show that a runaway loop still faults, whatever the hints.

use colibri_rt_abi::{BudgetHint, FAULT_BUDGET, FAULT_NONE, IoBlock, RtShim, ShimTy};

use super::harness::host_env;
use super::tests::{Arg, Harness, Outcome, Setup};
use super::{BudgetPolicy, Options, Scale};

const BODY: &str =
    "@realtime fn frames() -> int\n@realtime fn events() -> int\n@realtime fn other() -> int\n";

/// # Safety
/// `io` points to a live block (the compiled caller passes its own).
unsafe extern "C" fn frames(io: *mut IoBlock) -> i64 {
    // SAFETY: the caller's promise, above.
    i64::from(unsafe { (*io).frames })
}

/// # Safety
/// As [`frames`].
unsafe extern "C" fn events(io: *mut IoBlock) -> i64 {
    // SAFETY: the caller's promise, above.
    i64::from(unsafe { (*io).events.count })
}

extern "C" fn other(_io: *mut IoBlock) -> i64 {
    5
}

const SRC: &str = r#"
@realtime
fn per_frame() -> int {
    let n = frames()
    let mut s = 0
    for i in 0..n {
        s += 1
    }
    return s
}
@realtime
fn per_event() -> int {
    let mut e = 0
    let mut s = 0
    while e < events() {
        e += 1
        s += 1
    }
    return s
}
@realtime
fn channels() -> int {
    let n = frames()
    let mut s = 0
    for i in 0..n {
        for c in 0..2 {
            s += 1
        }
    }
    return s
}
@realtime
fn frames_and_events() -> int {
    let mut s = 0
    for i in 0..frames() {
        let mut e = 0
        while e < events() {
            e += 1
            s += 1
        }
    }
    return s
}
@realtime
fn fixed() -> int {
    let mut s = 0
    for i in 0..8 {
        s += 1
    }
    return s
}
@realtime
fn no_loops() -> int {
    return frames() + 1
}
@realtime
fn unknown_bound() -> int {
    let n = other()
    let mut s = 0
    for i in 0..n {
        s += 1
    }
    return s
}
@realtime
fn runaway() -> int {
    let mut i = 0
    while i >= 0 {
        i = (i + 1) % 7
    }
    return i
}
@realtime
fn spin_helper(n: int) -> int {
    let mut s = 0
    for i in 0..n {
        s += 1
    }
    return s
}
@realtime
fn calls_helper() -> int {
    return spin_helper(3)
}
@realtime
fn calls_in_a_frame_loop() -> int {
    let mut s = 0
    for i in 0..frames() {
        s += helper_two(i)
    }
    return s
}
@realtime
fn helper_two(x: int) -> int {
    let mut s = 0
    for k in 0..3 {
        s += x
    }
    return s
}
@realtime
fn a_branchy_loop(flag: bool) -> int {
    let mut s = 0
    for i in 0..frames() {
        if flag {
            for k in 0..2 { s += 1 }
        } else {
            for k in 0..4 { s += 1 }
        }
    }
    return s
}
"#;

const NAMES: [&str; 13] = [
    "per_frame",
    "per_event",
    "channels",
    "frames_and_events",
    "fixed",
    "no_loops",
    "unknown_bound",
    "runaway",
    "spin_helper",
    "calls_helper",
    "calls_in_a_frame_loop",
    "helper_two",
    "a_branchy_loop",
];

fn policy() -> BudgetPolicy {
    BudgetPolicy {
        safety: 1,
        frames_fns: vec!["host.frames".to_string()],
        events_fns: vec!["host.events".to_string()],
        ..BudgetPolicy::default()
    }
}

fn setup(policy: BudgetPolicy, budget: bool) -> Setup {
    use crate::host::HostImpl;
    use colibri_core::value::Value;
    use std::rc::Rc;
    let imp = |v: i64| -> HostImpl { Rc::new(move |_m, _f, _a| Ok(Value::Int(v))) };
    Setup {
        host: Some(host_env(BODY)),
        impls: vec![("frames", imp(0)), ("events", imp(0)), ("other", imp(5))],
        shims: vec![
            (
                "frames",
                RtShim {
                    ptr: frames as *const (),
                    params: &[],
                    ret: ShimTy::Int,
                },
            ),
            (
                "events",
                RtShim {
                    ptr: events as *const (),
                    params: &[],
                    ret: ShimTy::Int,
                },
            ),
            (
                "other",
                RtShim {
                    ptr: other as *const (),
                    params: &[],
                    ret: ShimTy::Int,
                },
            ),
        ],
        options: Options {
            budget,
            budget_policy: policy,
            ..Options::default()
        },
        ..Setup::default()
    }
}

fn harness(policy: BudgetPolicy) -> Harness {
    Harness::build(&setup(policy, true), SRC, &NAMES).expect("compiles")
}

fn hint(h: &Harness, name: &str) -> BudgetHint {
    h.compiled.budget[&h.fn_id(name)]
}

/// Runs `name` with `frames` and `events` in the block and `budget` for the loops.
fn run(
    h: &Harness,
    name: &str,
    args: &[Arg],
    frames: u32,
    events: u32,
    budget: i64,
) -> (Outcome, IoBlock) {
    let call = h.prepare(name, args);
    let mut io = h.new_io();
    io.frames = frames;
    io.events.count = events;
    io.budget = budget;
    let out = h.run_prepared(&call, &mut io);
    (out, io)
}

fn faulted(io: &IoBlock) -> bool {
    io.fault.code == FAULT_BUDGET
}

/// A hint with the default cap.
fn h(base: u64, per_frame: u64, per_event: u64) -> BudgetHint {
    BudgetHint {
        base,
        per_frame,
        per_event,
        max: super::BUDGET_MAX,
    }
}

#[test]
fn the_estimate_follows_the_loops_by_what_bounds_them() {
    let x = harness(policy());
    let max_e = policy().max_events;
    assert_eq!(hint(&x, "per_frame"), h(0, 1, 0));
    assert_eq!(hint(&x, "per_event"), h(0, 0, 1));
    // The inner loop of two is part of each frame: 1 for the frame, 2 for the channels.
    assert_eq!(hint(&x, "channels"), h(0, 3, 0));
    // A product of the two scales is charged at the maximum of events.
    assert_eq!(hint(&x, "frames_and_events"), h(0, 1 + max_e, 0));
    assert_eq!(hint(&x, "fixed"), h(8, 0, 0));
    assert_eq!(hint(&x, "no_loops"), h(0, 0, 0));
    // A loop whose bound the tracer cannot read (a host function that is not a source, a
    // parameter, a `while` with no bound) is the policy's allowance.
    let unknown = policy().unknown_trip;
    assert_eq!(hint(&x, "unknown_bound"), h(unknown, 0, 0));
    assert_eq!(hint(&x, "runaway"), h(unknown, 0, 0));
    assert_eq!(hint(&x, "spin_helper"), h(unknown, 0, 0));
    assert_eq!(hint(&x, "calls_helper"), h(unknown, 0, 0));
    // A callee's cost counts once per iteration of the loop that calls it.
    assert_eq!(hint(&x, "helper_two"), h(3, 0, 0));
    assert_eq!(hint(&x, "calls_in_a_frame_loop"), h(0, 1 + 3, 0));
    // Both branches of an `if` are counted: 1 + 2 + 4 per frame.
    assert_eq!(hint(&x, "a_branchy_loop"), h(0, 7, 0));
}

#[test]
fn the_safety_multiple_and_the_overrides_apply() {
    let p = BudgetPolicy {
        safety: 4,
        ..policy()
    };
    let x = harness(p.clone());
    assert_eq!(hint(&x, "channels"), h(0, 12, 0));
    assert_eq!(hint(&x, "fixed"), h(32, 0, 0));
    // An override replaces the derived number, whatever it was.
    let p = BudgetPolicy {
        overrides: [Some(100), None, Some(7)],
        ..p
    };
    let x = harness(p);
    assert_eq!(hint(&x, "channels"), h(100, 12, 7));
    assert_eq!(hint(&x, "no_loops"), h(100, 0, 7));
}

#[test]
fn a_buffer_length_is_a_scale_only_when_the_policy_says_so() {
    let src = r#"
@realtime
fn gain(b: SliceMut[float], g: float) {
    for i in 0..b.len() {
        b[i] = b[i] * g
    }
}
"#;
    let build = |len: Option<Scale>| {
        let setup = Setup {
            options: Options {
                budget_policy: BudgetPolicy {
                    safety: 1,
                    buffer_len: len,
                    ..BudgetPolicy::default()
                },
                ..Options::default()
            },
            ..Setup::default()
        };
        let h = Harness::build(&setup, src, &["gain"]).expect("compiles");
        h.compiled.budget[&h.fn_id("gain")]
    };
    assert_eq!(build(Some(Scale::Frames)), h(0, 1, 0));
    assert_eq!(build(Some(Scale::Events)), h(0, 0, 1));
    assert_eq!(build(None), h(BudgetPolicy::default().unknown_trip, 0, 0));
}

#[test]
fn the_budget_a_hint_gives_is_just_enough_for_the_call() {
    let x = harness(policy());
    for (frames, events) in [
        (0u32, 0u32),
        (1, 0),
        (64, 0),
        (4096, 0),
        (0, 1),
        (0, 1024),
        (8, 8),
    ] {
        // (name, the iterations a call makes)
        let cases: [(&str, u64); 4] = [
            ("per_frame", u64::from(frames)),
            ("per_event", u64::from(events)),
            ("channels", 3 * u64::from(frames)),
            (
                "frames_and_events",
                u64::from(frames) + u64::from(frames) * u64::from(events),
            ),
        ];
        for (name, steps) in cases {
            let budget = hint(&x, name).for_call(frames, events);
            let (out, io) = run(&x, name, &[], frames, events, budget);
            assert_eq!(io.fault.code, FAULT_NONE, "{name} {frames}/{events}");
            assert!(!matches!(out, Outcome::Fault(_)), "{name}");
            // What was left: the hint is an upper bound, and the loops paid exactly their steps.
            assert_eq!(
                budget - io.budget,
                i64::try_from(steps).unwrap(),
                "{name} {frames}/{events}: steps paid"
            );
            assert!(io.budget >= 0);
            // One step less than the call needs is the fault.
            if steps > 0 {
                let (_, io) = run(
                    &x,
                    name,
                    &[],
                    frames,
                    events,
                    i64::try_from(steps).unwrap() - 1,
                );
                assert!(faulted(&io), "{name} {frames}/{events}: one short");
            }
        }
    }
}

#[test]
fn an_event_only_part_gets_a_budget_for_its_events_and_not_zero() {
    // The mandatory test of 7.6: `frames == 0` with a full event list. A budget proportional to
    // frames alone would be zero and fault on the first back edge.
    let x = harness(policy());
    let hint = hint(&x, "per_event");
    assert_eq!(hint.per_frame, 0);
    let budget = hint.for_call(0, 1024);
    assert_eq!(budget, 1024);
    let (_, io) = run(&x, "per_event", &[], 0, 1024, budget);
    assert_eq!(io.fault.code, FAULT_NONE);
    // The same part with a budget that has only a frame term would fault.
    let frames_only = h(0, 1, 0).for_call(0, 1024);
    assert_eq!(frames_only, 0);
    let (_, io) = run(&x, "per_event", &[], 0, 1024, frames_only);
    assert!(faulted(&io));
}

#[test]
fn a_runaway_loop_still_faults_under_the_hints_and_a_loop_the_hints_let_through_is_bounded() {
    let x = harness(BudgetPolicy {
        safety: 4,
        ..policy()
    });
    // The unknown loop is given the policy's allowance, times the safety multiple, and then the
    // budget is spent: the call ends with the fault instead of never.
    let unknown = BudgetPolicy::default().unknown_trip;
    let hint = hint(&x, "runaway");
    assert_eq!(hint.base, unknown * 4);
    let (_, io) = run(&x, "runaway", &[], 100, 100, hint.for_call(100, 100));
    assert!(faulted(&io), "the runaway loop spent its budget");
    assert!(io.budget < 4, "the whole budget was spent: {}", io.budget);
    // A loop that is bounded by frames gets no more than frames' worth: a call that makes more
    // iterations than the hint allows (the same program run with more frames than were
    // announced) faults.
    let hint = self::hint(&x, "per_frame");
    let (_, io) = run(&x, "per_frame", &[], 10_000, 0, hint.for_call(100, 0));
    assert!(faulted(&io), "10000 iterations on a budget for 100 frames");
}

#[test]
fn the_budget_switched_off_gives_no_limit_and_no_charge() {
    let x = Harness::build(&setup(policy(), false), SRC, &NAMES).expect("compiles");
    for n in NAMES {
        assert_eq!(hint(&x, n), BudgetHint::UNLIMITED, "{n}");
    }
    let (out, io) = run(&x, "per_frame", &[], 100, 0, 5);
    assert_eq!(io.fault.code, FAULT_NONE, "no loop charges the block");
    assert_eq!(io.budget, 5);
    assert!(matches!(out, Outcome::Int(100)));
}

#[test]
fn the_object_record_holds_the_hint_of_each_entry_and_the_policy_is_in_the_hash() {
    use super::tests_obj::blob_of;
    use super::{EntrySpec, ObjectSpec, Target, emit_object};
    use colibri_rt_abi::object::ObjectView;
    let x = harness(BudgetPolicy {
        safety: 3,
        ..policy()
    });
    let entries: Vec<EntrySpec> = ["per_frame", "per_event", "channels", "fixed"]
        .iter()
        .enumerate()
        .map(|(i, n)| EntrySpec {
            key: 7,
            role: i as u32,
            root: x.fn_id(n),
        })
        .collect();
    let options = Options {
        budget_policy: BudgetPolicy {
            safety: 3,
            ..policy()
        },
        ..Options::default()
    };
    for target in Target::ALL {
        let mut spec = ObjectSpec::new(target, b"pack", &entries);
        spec.version = "1.0.0";
        spec.options = options.clone();
        let e = emit_object(&x.program, &spec, &|s| {
            super::harness::line_in(&x.sources, s)
        })
        .expect("emits");
        let file = object::File::parse(&*e.bytes).unwrap();
        let blob = blob_of(&file);
        let v = ObjectView::parse(&blob).unwrap();
        for (i, name) in ["per_frame", "per_event", "channels", "fixed"]
            .iter()
            .enumerate()
        {
            let got = v.entry(7, i as u32).expect("entry").budget;
            assert_eq!(got, e.compiled.budget[&x.fn_id(name)], "{name}");
        }
        assert_eq!(v.entry(7, 2).unwrap().budget, h(0, 9, 0));
        assert_eq!(v.options(), Some(options.build_options()));
    }
    // Every number of the policy changes the options and so the hash of the program.
    let base = options.program_hash(b"pack", "1.0.0", &[0; 4]).unwrap();
    let with = |f: &dyn Fn(&mut BudgetPolicy)| {
        let mut o = options.clone();
        f(&mut o.budget_policy);
        o.program_hash(b"pack", "1.0.0", &[0; 4]).unwrap()
    };
    let changed = [
        with(&|p| p.safety += 1),
        with(&|p| p.unknown_trip += 1),
        with(&|p| p.max_frames += 1),
        with(&|p| p.max_events += 1),
        with(&|p| p.frames_fns.push("x.y".into())),
        with(&|p| p.events_fns.push("x.y".into())),
        with(&|p| p.buffer_len = Some(Scale::Events)),
        with(&|p| p.overrides[1] = Some(0)),
        with(&|p| p.overrides[1] = Some(1)),
        with(&|p| p.max_budget -= 1),
    ];
    for (i, c) in changed.iter().enumerate() {
        assert_ne!(*c, base, "policy change {i}");
    }
    let mut sorted = changed.to_vec();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), changed.len(), "no two changes collide");
    // The order of the names does not matter.
    let a = with(&|p| p.frames_fns = vec!["a.b".into(), "c.d".into()]);
    let b = with(&|p| p.frames_fns = vec!["c.d".into(), "a.b".into()]);
    assert_eq!(a, b);
}

/// Loops whose bound alone does not give their count: a start below zero, a constant beyond a
/// scaled bound, a counter that is not stepped on every trip, a bound the body moves. Each call
/// below is legitimate (it ends), so the budget its hint gives must pay for it: an estimate that
/// read only the bound would refuse every one of them with `BUDGET`.
const UNDER: &str = r#"
@realtime
fn from_below() -> int {
    let mut s = 0
    for i in -1000..4 {
        s += 1
    }
    return s
}
@realtime
fn from_below_incl() -> int {
    let mut s = 0
    for i in -10..=frames() {
        s += 1
    }
    return s
}
@realtime
fn while_from_below() -> int {
    let mut i = -50
    let mut s = 0
    while i < 4 {
        i += 1
        s += 1
    }
    return s
}
@realtime
fn past_the_frames() -> int {
    let mut s = 0
    for i in 0..frames() + 2 {
        s += 1
    }
    return s
}
@realtime
fn while_past_the_events() -> int {
    let mut e = 0
    let mut s = 0
    while e < events() + 3 {
        e += 1
        s += 1
    }
    return s
}
@realtime
fn skips_its_step() -> int {
    let mut i = 0
    let mut s = 0
    while i < 4 {
        s += 1
        if s % 3 != 0 {
            continue
        }
        i += 1
    }
    return s
}
@realtime
fn steps_on_one_branch() -> int {
    let mut i = 0
    let mut s = 0
    while i < 4 {
        s += 1
        if s % 5 == 0 {
            i += 1
        }
    }
    return s
}
@realtime
fn moves_its_bound() -> int {
    let mut n = 4
    let mut i = 0
    while i < n {
        if i < 10 {
            n += 1
        }
        i += 1
    }
    return i
}
@realtime
fn steps_back() -> int {
    let mut i = 0
    let mut s = 0
    while i < 4 {
        s += 1
        i += 1
        if s < 20 {
            i -= 1
        }
    }
    return s
}
"#;

const UNDER_NAMES: [&str; 9] = [
    "from_below",
    "from_below_incl",
    "while_from_below",
    "past_the_frames",
    "while_past_the_events",
    "skips_its_step",
    "steps_on_one_branch",
    "moves_its_bound",
    "steps_back",
];

#[test]
fn a_loop_whose_bound_is_not_its_count_is_never_given_too_little() {
    let x = Harness::build(&setup(policy(), true), UNDER, &UNDER_NAMES).expect("compiles");
    let mut short = Vec::new();
    for name in UNDER_NAMES {
        for (frames, events) in [(0u32, 0u32), (0, 7), (5, 0), (64, 16)] {
            let budget = hint(&x, name).for_call(frames, events);
            let (out, io) = run(&x, name, &[], frames, events, budget);
            if io.fault.code != FAULT_NONE || matches!(out, Outcome::Fault(_)) {
                short.push(format!(
                    "{name} {frames}/{events}: the hint {:?} gave {budget} (fault {})",
                    hint(&x, name),
                    io.fault.code
                ));
            }
        }
    }
    assert!(short.is_empty(), "too little budget:\n{}", short.join("\n"));
    // Where the count is known exactly, the estimate is that count, not the policy's allowance.
    assert_eq!(hint(&x, "from_below"), h(1004, 0, 0));
    assert_eq!(hint(&x, "from_below_incl"), h(11, 1, 0));
    assert_eq!(hint(&x, "while_from_below"), h(54, 0, 0));
    assert_eq!(hint(&x, "past_the_frames"), h(2, 1, 0));
    assert_eq!(hint(&x, "while_past_the_events"), h(3, 0, 1));
    // A counter that is not stepped on every trip, or a bound the body moves, gives no count.
    let unknown = policy().unknown_trip;
    for name in [
        "skips_its_step",
        "steps_on_one_branch",
        "moves_its_bound",
        "steps_back",
    ] {
        assert_eq!(hint(&x, name), h(unknown, 0, 0), "{name}");
    }
}

/// Four loops whose counts the build cannot read, one in the other, the innermost a runaway; and
/// the same nest whose innermost loop ends.
const NEST: &str = r#"
@realtime
fn nest4(n: int) -> int {
    let mut s = 0
    for a in 0..n {
        for b in 0..n {
            for c in 0..n {
                let mut i = 0
                while i >= 0 {
                    i += 1
                    s += 1
                }
            }
        }
    }
    return s
}
@realtime
fn nest4_ends(n: int) -> int {
    let mut s = 0
    for a in 0..n {
        for b in 0..n {
            for c in 0..n {
                for d in 0..n {
                    s += 1
                }
            }
        }
    }
    return s
}
@realtime
fn tight() -> int {
    let mut i = 0
    while i >= 0 {
        i += 1
    }
    return i
}
"#;

fn nest_harness(policy: BudgetPolicy) -> Harness {
    Harness::build(
        &setup(policy, true),
        NEST,
        &["nest4", "nest4_ends", "tight"],
    )
    .expect("compiles")
}

/// The 1-based line of `NEST` that holds `text`.
fn line_of(text: &str) -> u32 {
    1 + NEST
        .lines()
        .position(|l| l.contains(text))
        .expect("in NEST") as u32
}

/// Four nested loops of unknown count ask for `unknown_trip^4` steps, which saturates: without
/// a cap the hint would be "no limit" and a runaway would never fault. The cap bounds every
/// number of the hint and every call's budget, the build is told which loop is to blame, and a
/// runaway still faults while a nest that ends runs.
#[test]
fn a_nest_of_unknown_loops_is_capped_and_a_runaway_in_it_still_faults() {
    use super::{BUDGET_MAX, CapNote, LoopNote};
    let x = nest_harness(policy());
    let nest = x.fn_id("nest4");
    let hint = x.compiled.budget[&nest];
    assert_eq!(hint, h(BUDGET_MAX, 0, 0), "the default cap");
    assert_eq!(hint.for_call(u32::MAX, u32::MAX), BUDGET_MAX as i64);
    let outer = LoopNote {
        function: "nest4".to_string(),
        line: line_of("for a in 0..n"),
        unknown: true,
    };
    assert_eq!(
        x.compiled.budget_capped.get(&nest),
        Some(&CapNote {
            wanted: u64::MAX,
            cap: BUDGET_MAX,
            largest: Some(outer.clone()),
        })
    );
    // A function whose estimate is under the cap is not noted.
    assert!(!x.compiled.budget_capped.contains_key(&x.fn_id("tight")));
    assert_eq!(hint_of(&x, "tight"), h(policy().unknown_trip, 0, 0));

    // A cap small enough to run into: the runaway faults with it, the nest that ends does not.
    let cap = 1 << 16;
    let x = nest_harness(BudgetPolicy {
        max_budget: cap,
        ..policy()
    });
    let hint = x.compiled.budget[&x.fn_id("nest4")];
    assert_eq!(
        hint,
        BudgetHint {
            base: cap,
            per_frame: 0,
            per_event: 0,
            max: cap,
        }
    );
    let (_, io) = run(&x, "nest4", &[Arg::Int(3)], 0, 0, hint.for_call(0, 0));
    assert!(faulted(&io), "the runaway faults: {:?}", io.fault);
    let ends = x.compiled.budget[&x.fn_id("nest4_ends")];
    let (out, io) = run(&x, "nest4_ends", &[Arg::Int(3)], 0, 0, ends.for_call(0, 0));
    assert_eq!(io.fault.code, FAULT_NONE);
    assert!(matches!(out, Outcome::Int(81)), "{out:?}");

    // An override over the cap is cut to it too, and said.
    let x = nest_harness(BudgetPolicy {
        overrides: [Some(u64::MAX), Some(u64::MAX), None],
        ..policy()
    });
    let tight = x.fn_id("tight");
    assert_eq!(x.compiled.budget[&tight], h(BUDGET_MAX, BUDGET_MAX, 0));
    assert_eq!(
        x.compiled.budget_capped[&tight].largest,
        Some(LoopNote {
            function: "tight".to_string(),
            // `fn tight`, `let mut i = 0`, then the loop.
            line: line_of("fn tight") + 2,
            unknown: true,
        })
    );
}

fn hint_of(x: &Harness, name: &str) -> BudgetHint {
    x.compiled.budget[&x.fn_id(name)]
}

/// The rate the default cap is reasoned from ([`super::BUDGET_MAX`]): the tightest loop there is
/// (a counter and the charge) run until a budget of `2^28` steps is spent, timed. Not run by
/// default (a timing): `cargo test -p colibri-vm --features aot --lib -- --ignored
/// the_default_cap_is_seconds_of_the_tightest_loop --nocapture`.
#[test]
#[ignore = "a measurement"]
fn the_default_cap_is_seconds_of_the_tightest_loop() {
    let x = nest_harness(policy());
    let steps: i64 = 1 << 28;
    let start = std::time::Instant::now();
    let (_, io) = run(&x, "tight", &[], 0, 0, steps);
    let took = start.elapsed();
    assert!(faulted(&io));
    let per_step = took.as_secs_f64() / steps as f64;
    println!(
        "{:.3} ns a step; the default cap of {} steps is {:.2} s of it",
        per_step * 1e9,
        super::BUDGET_MAX,
        per_step * super::BUDGET_MAX as f64
    );
}

/// An io class's `frames` and `event_count` accessors are sources of the two scales with no name
/// in the policy's lists: `for i in 0..io.frames()` gets the per-frame hint, like `frames()`.
#[test]
fn the_io_accessors_frames_and_event_count_are_the_scales_without_a_name_list() {
    const IO_BODY: &str = "@io @host class Io {}\nimpl Io {\n    @io(frames) fn frames(self) -> int\n    @io(event_count) fn count(self) -> int\n    @io(in_channels) fn in_channels(self) -> int\n}\n";
    const IO_SRC: &str = r#"
@realtime
fn io_per_frame(io: Io) -> int {
    let mut s = 0
    for i in 0..io.frames() {
        s += 1
    }
    return s
}
@realtime
fn io_per_event(io: Io) -> int {
    let mut s = 0
    for e in 0..io.count() {
        s += 1
    }
    return s
}
@realtime
fn io_channels(io: Io) -> int {
    let mut s = 0
    for i in 0..io.frames() {
        for c in 0..2 {
            s += 1
        }
    }
    return s
}
@realtime
fn io_other(io: Io) -> int {
    let mut s = 0
    for i in 0..io.in_channels() {
        s += 1
    }
    return s
}
"#;
    let roots = ["io_per_frame", "io_per_event", "io_channels", "io_other"];
    let build = |policy: BudgetPolicy| {
        let setup = Setup {
            host: Some(host_env(IO_BODY)),
            options: Options {
                budget: true,
                budget_policy: policy,
                ..Options::default()
            },
            ..Setup::default()
        };
        Harness::build(&setup, IO_SRC, &roots).expect("compiles")
    };
    // The name lists are empty (`policy()` would name `host.frames` and `host.events`).
    let x = build(BudgetPolicy {
        safety: 1,
        ..BudgetPolicy::default()
    });
    // The same hints the named functions get in `the_estimate_follows_the_loops_by_what_bounds_them`.
    assert_eq!(hint(&x, "io_per_frame"), h(0, 1, 0));
    assert_eq!(hint(&x, "io_per_event"), h(0, 0, 1));
    assert_eq!(hint(&x, "io_channels"), h(0, 3, 0));
    // Another accessor is no scale: its loop is the policy's allowance.
    let unknown = BudgetPolicy::default().unknown_trip;
    assert_eq!(hint(&x, "io_other"), h(unknown, 0, 0));
}

/// A local that is bound once, straight from an accessor, is the scale too: `let n = io.frames()`
/// then `for i in 0..n`, and `let count = io.count()` then `while e < count`; and a `while` over
/// the accessor itself. A `let mut` that is assigned again is not: it is as unknown as any value.
#[test]
fn a_local_bound_to_an_accessor_and_a_while_over_one_are_the_scales_too() {
    const IO_BODY: &str = "@io @host class Io {}\nimpl Io {\n    @io(frames) fn frames(self) -> int\n    @io(event_count) fn count(self) -> int\n}\n";
    const IO_SRC: &str = r#"
@realtime
fn let_frames(io: Io) -> int {
    let n = io.frames()
    let mut s = 0
    for i in 0..n {
        s += 1
    }
    return s
}
@realtime
fn let_count_while(io: Io) -> int {
    let count = io.count()
    let mut e = 0
    let mut s = 0
    while e < count {
        e += 1
        s += 1
    }
    return s
}
@realtime
fn while_over_accessor(io: Io) -> int {
    let mut e = 0
    let mut s = 0
    while e < io.count() {
        e += 1
        s += 1
    }
    return s
}
@realtime
fn let_mut_reassigned(io: Io, k: int) -> int {
    let mut n = io.frames()
    if k > 0 {
        n = k
    }
    let mut s = 0
    for i in 0..n {
        s += 1
    }
    return s
}
@realtime
fn let_mut_never_written(io: Io) -> int {
    let mut n = io.frames()
    let mut s = 0
    for i in 0..n {
        s += 1
    }
    return s
}
"#;
    let roots = [
        "let_frames",
        "let_count_while",
        "while_over_accessor",
        "let_mut_reassigned",
        "let_mut_never_written",
    ];
    let setup = Setup {
        host: Some(host_env(IO_BODY)),
        options: Options {
            budget: true,
            budget_policy: BudgetPolicy {
                safety: 1,
                ..BudgetPolicy::default()
            },
            ..Options::default()
        },
        ..Setup::default()
    };
    let x = Harness::build(&setup, IO_SRC, &roots).expect("compiles");
    let unknown = BudgetPolicy::default().unknown_trip;
    assert_eq!(hint(&x, "let_frames"), h(0, 1, 0));
    assert_eq!(hint(&x, "let_count_while"), h(0, 0, 1));
    assert_eq!(hint(&x, "while_over_accessor"), h(0, 0, 1));
    // A reassigned `let mut` is unknown; one nobody writes again is as good as a `let`.
    assert_eq!(hint(&x, "let_mut_reassigned"), h(unknown, 0, 0));
    assert_eq!(hint(&x, "let_mut_never_written"), h(0, 1, 0));

    // The scales are enough: each call at the largest frames and events runs to the end under
    // exactly the budget its hint gives, and one step less faults.
    let max_e = u32::try_from(BudgetPolicy::default().max_events).unwrap();
    for (frames, events) in [(0u32, 0u32), (4096, 0), (0, max_e), (64, 8), (4096, max_e)] {
        for (name, steps) in [
            ("let_frames", u64::from(frames)),
            ("let_count_while", u64::from(events)),
            ("while_over_accessor", u64::from(events)),
            ("let_mut_never_written", u64::from(frames)),
        ] {
            let budget = hint(&x, name).for_call(frames, events);
            let call = x.prepare(name, &[Arg::Io(colibri_core::value::Value::Int(0))]);
            let mut io = x.new_io();
            io.frames = frames;
            io.events.count = events;
            io.budget = budget;
            let out = x.run_prepared(&call, &mut io);
            assert_eq!(io.fault.code, FAULT_NONE, "{name} {frames}/{events}");
            assert!(!matches!(out, Outcome::Fault(_)), "{name}");
            assert_eq!(out, Outcome::Int(i64::try_from(steps).unwrap()), "{name}");
            assert!(io.budget >= 0, "{name} {frames}/{events}");
            if steps > 0 {
                let mut io = x.new_io();
                io.frames = frames;
                io.events.count = events;
                io.budget = i64::try_from(steps).unwrap() - 1;
                x.run_prepared(&call, &mut io);
                assert!(faulted(&io), "{name} {frames}/{events}: one short");
            }
        }
    }
}
