//! Row 14, second half: ThreadSanitizer over compiled code (real-time design 7.6). Built only with
//! `-Z sanitizer=thread` (`cfg(colibri_tsan)`, set by `build.rs`); the first half of the row is
//! `tests_tsan`.
//!
//! **What runs.** The processor is an ordinary object graph built by the Vm (`make`), activated
//! (`activate`: the ownership walk, private frozen copies, the const table) and run by compiled
//! code, in hook mode, on an "audio" thread, while the Vm thread (the test's) keeps running
//! unrelated Colibri code (`churn`) with a `sleep(100us)` between its rounds, as the M0-d spike
//! did, and makes the accesses the design allows: the `ParamValues` and `Atomic` cells through
//! the embedding API's atomics (7.4.9), and iterating its own `const` list.
//!
//! **Five cases, one scenario.** They differ in the single access the Vm thread adds (and, for the
//! last, one option of the walk), nothing else: same binary, same hooks, same program, same loop.
//!
//! * `production`: nothing else. The graph is private, so TSan must report nothing. Every call
//!   also tries to write an element of the frozen `const` list (the graph's private copy): it is
//!   refused, after reading the list's guard word, and the Vm iterates its own `TABLE` every
//!   round. Were the list shared, that would be control (c): the production test is as sensitive
//!   to it as the control (`ActivateOptions::share_frozen_lists` in the production case: reported).
//! * `write`, positive control (a): the Vm reads a field that compiled code writes (`count`).
//! * `read`, positive control (b): the Vm writes a field that compiled code only reads (`gain`).
//!   The spike's hooks had no read hooks and could not see this.
//! * `leaf`, positive control (c): the walk shares the frozen `const` list instead of copying it
//!   (`ActivateOptions::share_frozen_lists`), the Vm iterates it (writing `Guard.iterations`)
//!   and compiled code reads the list's guard word (and tries to write an element).
//! * `vector`, positive control (d): the Vm writes an element of a `Buffer[f32]` that a vectorized
//!   loop of compiled code reads, the last element of a 16-byte access at an address 4 more than a
//!   multiple of 8. `__tsan_unaligned_read16` covers it; the aligned `__tsan_read16` rounds the
//!   address down and misses exactly that element, so this control fails if the table holds the
//!   aligned entry point.
//!
//! **The method.** TSan's reports go to the process's stderr and it can be told not to stop at
//! the first one, but a test cannot count them in process. Each case therefore runs as a *child
//! process of the same test binary* (`child`, an ignored test the parent starts by name with the
//! case in an environment variable), with `TSAN_OPTIONS=halt_on_error=0 exitcode=66`. The parent
//! reads the child's stderr and exit status: `production` must exit 0 with no `ThreadSanitizer`
//! line, and every control must print `WARNING: ThreadSanitizer: data race`, exit 66, and name an
//! address inside the memory the case raced on (which the child printed before it started).
//! A control that is not reported fails its test: that is how "the hooks are blind" shows up.
//! The parents run one child at a time (a mutex) so that the five cases do not share the cores.

use std::io::Write;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use colibri_core::value::Value as CoValue;
use colibri_rt_abi::IoBlock;
use colibri_rt_abi::rt::TsanHooks;

use super::Options;
use super::contract::Contract;
use super::lower::Mutation;
use super::tests::{Harness, Setup};
use crate::activate::{ActivateOptions, activate};

// The sanitizer's own functions: the table of this build's slots holds exactly what
// `-fsanitize=thread` would call.
unsafe extern "C" {
    fn __tsan_func_entry(ra: *const u8);
    fn __tsan_func_exit();
    fn __tsan_read1(a: *const u8);
    fn __tsan_read2(a: *const u8);
    fn __tsan_read4(a: *const u8);
    fn __tsan_read8(a: *const u8);
    fn __tsan_unaligned_read16(a: *const u8);
    fn __tsan_write1(a: *const u8);
    fn __tsan_write2(a: *const u8);
    fn __tsan_write4(a: *const u8);
    fn __tsan_write8(a: *const u8);
    fn __tsan_unaligned_write16(a: *const u8);
    fn __tsan_acquire(a: *const u8);
    fn __tsan_release(a: *const u8);
}

const SANITIZER: TsanHooks = TsanHooks {
    func_entry: __tsan_func_entry,
    func_exit: __tsan_func_exit,
    read: [
        __tsan_read1,
        __tsan_read2,
        __tsan_read4,
        __tsan_read8,
        __tsan_unaligned_read16,
    ],
    write: [
        __tsan_write1,
        __tsan_write2,
        __tsan_write4,
        __tsan_write8,
        __tsan_unaligned_write16,
    ],
    acquire: __tsan_acquire,
    release: __tsan_release,
};

/// The processor: the shapes of the spike (a biquad in fields, a list, a buffer) plus what the
/// design's graph has that the spike's had not: a `const` list the walk copies, an `Atomic`, a
/// `ParamValues`, and two `f32` buffers for a vectorized loop. `process` reads `gain` and `table`
/// and writes `count`, `xs` and the filter state; `vec32` reads `fa` and writes `fo` in 16-byte
/// vectors; the functions from `churn` on are the Vm's.
const PROG: &str = r#"
class Biquad { b0: float, b1: float, b2: float, a1: float, a2: float, z1: float, z2: float }
class Proc {
    f: Biquad
    gain: float
    count: int
    xs: List[float]
    table: List[float]
    buf: Buffer[float]
    level: Atomic[float]
    params: ParamValues
    fa: Buffer[f32]
    fo: Buffer[f32]
}
const TABLE = [0.5, 0.25, 0.125, 0.0625]
fn make() -> Proc {
    return Proc {
        f: Biquad { b0: 0.2, b1: 0.3, b2: 0.2, a1: -0.4, a2: 0.1, z1: 0.0, z2: 0.0 },
        gain: 0.5,
        count: 0,
        xs: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        table: TABLE,
        buf: Buffer[float](64),
        level: Atomic[float](0.0),
        params: ParamValues(4),
        fa: Buffer[f32](32),
        fo: Buffer[f32](32),
    }
}
fn process(p: Proc, x: float) -> float {
    let f = p.f
    let y = f.b0 * x + f.z1
    f.z1 = f.b1 * x - f.a1 * y + f.z2
    f.z2 = f.b2 * x - f.a2 * y
    let mut acc = y * p.gain
    for i in 0..p.xs.len() { p.xs[i] = p.xs[i] * 0.5 + y }
    for i in 0..p.table.len() { acc += p.table[i] + TABLE[i] }
    p.count += 1
    p.level.store(acc)
    acc += p.params.get(0)
    p.params.set(1, acc)
    return acc
}
fn block(p: Proc, g: float) {
    let b = p.buf
    for i in 0..b.len() { b[i] = b[i] * g + 1.0 }
}
fn put_table(p: Proc, v: float) { p.table[0] = v }
fn vec32(p: Proc, lo: int) {
    let a = p.fa
    let o = p.fo
    let hi = lo + 16
    for i in lo..hi { o[i] = f32(float(a[i]) * 0.5) }
}

fn churn(n: int) -> float {
    let mut t = 0.0
    for r in 0..n {
        let xs: List[float] = []
        for i in 0..16 { xs.push(float(i) * 0.5) }
        let m = Map[int, float]()
        for i in 0..8 { m[i] = xs[i] }
        for x in xs { t += x }
        t += m[r % 8]
    }
    return t
}
fn iter_table() -> float {
    let mut s = 0.0
    for x in TABLE { s += x }
    return s
}
fn read_count(p: Proc) -> int { return p.count }
fn set_gain(p: Proc, v: float) { p.gain = v }
fn set_fa(p: Proc, i: int, v: float) { p.fa[i] = f32(v) }
"#;

/// The field numbers of `Proc`.
const F_GAIN: usize = 1;
const F_COUNT: usize = 2;
const F_TABLE: usize = 4;
const F_LEVEL: usize = 6;
const F_PARAMS: usize = 7;
const F_FA: usize = 8;

/// The rounds of the Vm thread. Each is a `churn(1)`, a sleep of 100 microseconds and the
/// accesses of the case: a few hundred are enough for TSan to see a race that the Vm makes every
/// round and the audio thread every call (measured in the notes of row 14: every control reported
/// in every one of 20 sequential and 24 parallel runs of the suite).
const ROUNDS: u64 = 400;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    Production,
    Write,
    Read,
    Leaf,
    Vector,
}

impl Case {
    const ALL: [Case; 5] = [
        Case::Production,
        Case::Write,
        Case::Read,
        Case::Leaf,
        Case::Vector,
    ];

    fn name(self) -> &'static str {
        match self {
            Case::Production => "production",
            Case::Write => "write",
            Case::Read => "read",
            Case::Leaf => "leaf",
            Case::Vector => "vector",
        }
    }

    fn parse(s: &str) -> Case {
        Case::ALL
            .into_iter()
            .find(|c| c.name() == s)
            .unwrap_or_else(|| panic!("no case {s}"))
    }
}

/// What crosses to the audio thread: raw addresses of code and memory the Vm thread leaves alone
/// until the join (compiled code, the activated graph, the const table behind `io`).
struct ToAudio {
    io: IoBlock,
    process: usize,
    block: usize,
    put_table: usize,
    vec32: usize,
    /// The first index of `vec32`'s loop (see `scenario`).
    lo: i64,
    root: usize,
}
// SAFETY: see above; the addresses are plain numbers and the block is copied to the audio thread.
unsafe impl Send for ToAudio {}

type CallF = extern "C" fn(*mut IoBlock, usize, f64) -> f64;
type CallU = extern "C" fn(*mut IoBlock, usize, f64);
type CallI = extern "C" fn(*mut IoBlock, usize, i64);

/// The audio thread: calls compiled code until told to stop; gives the number of calls and of
/// faults.
fn audio_loop(a: ToAudio, stop: &AtomicBool, calls: &AtomicU64) -> (u64, u64) {
    let mut io = a.io;
    // SAFETY: the four addresses are the entries of `process`, `block`, `put_table` and `vec32`
    // compiled in this binary's harness, which outlives the thread; their signatures are
    // `(io, Proc, float) -> float`, `(io, Proc, float)`, `(io, Proc, float)` and `(io, Proc, int)`.
    let (process, block, put, vec32) = unsafe {
        (
            std::mem::transmute::<usize, CallF>(a.process),
            std::mem::transmute::<usize, CallU>(a.block),
            std::mem::transmute::<usize, CallU>(a.put_table),
            std::mem::transmute::<usize, CallI>(a.vec32),
        )
    };
    let (mut n, mut faults) = (0u64, 0u64);
    // `Relaxed`: the loop must not give the Vm thread an ordering the real host does not.
    while !stop.load(Ordering::Relaxed) {
        let x = (n % 17) as f64 * 0.01;
        process(&mut io, a.root, x);
        if n % 16 == 0 {
            block(&mut io, a.root, 0.99);
        }
        vec32(&mut io, a.root, a.lo);
        // Writes an element of the frozen list: reads its guard word (which says frozen: the
        // refusal of 7.4.2) and faults `FROZEN_WRITE`; the element is never written. In the
        // production case the list is the graph's private copy; in `leaf` it is the Vm's.
        put(&mut io, a.root, 1.0);
        if io.fault.code != 0 {
            faults += 1;
            io.fault.code = 0;
        }
        n += 1;
        if n % 64 == 0 {
            calls.store(n, Ordering::Relaxed);
        }
    }
    calls.store(n, Ordering::Relaxed);
    (n, faults)
}

/// One run of a case, in this process (the child's work).
fn scenario(case: Case) {
    let setup = Setup {
        options: Options {
            tsan: true,
            ..Options::default()
        },
        tsan_hooks: Some(SANITIZER),
        ..Setup::default()
    };
    let mut h = Harness::build(&setup, PROG, &["process", "block", "put_table", "vec32"])
        .expect("the hook-mode build");
    // `vec32`'s loop is the vector loop (control (d) is about its 16-byte accesses).
    let vec_fn = h.fn_id("vec32").0;
    assert!(
        h.compiled.vectorized.iter().any(|(f, _)| *f == vec_fn),
        "vec32 is vectorized: {:?}",
        h.compiled.vectorized
    );
    let make = h.fn_id("make");
    let root = h
        .machine
        .call(&mut h.fiber, make, Vec::new())
        .expect("make runs");
    // The Vm's own handles to the words the two sides may share (8.4), taken before the hand-over
    // and kept as `Arc`s: the embedding API's atomics.
    let CoValue::Obj(o) = &root else {
        panic!("the processor is an object")
    };
    let cell = match o.field(F_LEVEL) {
        Some(CoValue::Sync(s)) => s.cell_arc().expect("an Atomic"),
        other => panic!("{other:?}"),
    };
    let params = match o.field(F_PARAMS) {
        Some(CoValue::Sync(s)) => s.array_arc().expect("a ParamValues"),
        other => panic!("{other:?}"),
    };
    let opts = ActivateOptions {
        const_globals: h.compiled.consts.clone(),
        share_frozen_lists: case == Case::Leaf,
        ..Default::default()
    };
    let act = activate(&mut h.machine, &mut h.fiber, &h.program, root, opts)
        .unwrap_or_else(|e| panic!("activate refused the graph: {e:?}"));
    h.consts = act.const_entries().as_ptr();
    let root_addr = act.root_addr().expect("a live graph");
    let root_val = act.root().expect("live").clone();
    // The memory each control races on, printed for the parent to find in a report.
    let c = Contract::running().unwrap();
    let word = |at: usize| -> usize {
        // SAFETY: inside the graph's objects, which the activation holds.
        unsafe { std::ptr::read(at as *const usize) }
    };
    let field_at = |i: usize| -> usize {
        word(root_addr + c.class_fields as usize) + i * c.value_size as usize
    };
    // `vec32` runs `lo..lo + 16`: vector steps at `lo`, `lo + 4`, `lo + 8` (the scalar loop does
    // the last four). `lo` is chosen so that the last vector access, `fa[lo + 8 .. lo + 12]`, is
    // at an address 4 more than a multiple of 8: the aligned `__tsan_read16` would name
    // `fa[lo + 7 .. lo + 11]` and miss `fa[lo + 11]`, which nothing else of compiled code reads.
    let fa_data = {
        let obj = word(field_at(F_FA) + c.value_word as usize) + c.rc_data as usize;
        word(obj + c.buf_ptr as usize)
    };
    let lo: usize = if fa_data.is_multiple_of(8) { 1 } else { 0 };
    assert_eq!((fa_data + 4 * (lo + 8)) % 8, 4, "fa at {fa_data:#x}");
    let racy = lo + 11;
    let target = match case {
        Case::Production => (0, 0),
        Case::Write => (field_at(F_COUNT), field_at(F_COUNT) + c.value_size as usize),
        Case::Read => (field_at(F_GAIN), field_at(F_GAIN) + c.value_size as usize),
        Case::Leaf => {
            let list = word(field_at(F_TABLE) + c.value_word as usize) + c.rc_data as usize;
            let it = word(list + c.list_guard as usize) + (c.rc_data + c.guard_iterations) as usize;
            (it, it + 8)
        }
        Case::Vector => (fa_data + 4 * racy, fa_data + 4 * racy + 4),
    };
    println!("TARGET {} {:#x} {:#x}", case.name(), target.0, target.1);
    std::io::stdout().flush().unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicU64::new(0));
    let to = ToAudio {
        io: h.new_io(),
        process: h.code_of("process") as usize,
        block: h.code_of("block") as usize,
        put_table: h.code_of("put_table") as usize,
        vec32: h.code_of("vec32") as usize,
        lo: lo as i64,
        root: root_addr,
    };
    let audio = {
        let (stop, calls) = (Arc::clone(&stop), Arc::clone(&calls));
        std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || audio_loop(to, &stop, &calls))
            .unwrap()
    };

    let churn = h.fn_id("churn");
    let iter_table = h.fn_id("iter_table");
    let read_count = h.fn_id("read_count");
    let set_gain = h.fn_id("set_gain");
    let set_fa = h.fn_id("set_fa");
    let mut rounds = 0u64;
    while rounds < ROUNDS {
        // Unrelated Colibri code, then the 100 microseconds of the spike's shape.
        h.machine
            .call(&mut h.fiber, churn, vec![CoValue::Int(1)])
            .expect("churn");
        std::thread::sleep(Duration::from_micros(100));
        // The allowed shared accesses (7.4.9): the cells, through atomics only.
        params.set(0, rounds as f64);
        let _ = params.get(1);
        cell.bits.fetch_add(1, Ordering::AcqRel);
        let _ = cell.bits.load(Ordering::Acquire);
        // The Vm's own const list: iterating it writes its guard's `iterations`.
        h.machine
            .call(&mut h.fiber, iter_table, Vec::new())
            .expect("iter_table");
        match case {
            Case::Write => {
                h.machine
                    .call(&mut h.fiber, read_count, vec![root_val.clone()])
                    .expect("read_count");
            }
            Case::Read => {
                h.machine
                    .call(
                        &mut h.fiber,
                        set_gain,
                        vec![
                            root_val.clone(),
                            CoValue::Float(0.25 + rounds as f64 * 1e-3),
                        ],
                    )
                    .expect("set_gain");
            }
            Case::Vector => {
                h.machine
                    .call(
                        &mut h.fiber,
                        set_fa,
                        vec![
                            root_val.clone(),
                            CoValue::Int(racy as i64),
                            CoValue::Float(rounds as f64),
                        ],
                    )
                    .expect("set_fa");
            }
            Case::Production | Case::Leaf => {}
        }
        rounds += 1;
    }
    stop.store(true, Ordering::Release);
    let (n, faults) = audio.join().expect("the audio thread ran");
    // The graph is the Vm's again: the compiled code counted every call.
    drop(root_val);
    let counted = match h
        .machine
        .call(&mut h.fiber, read_count, vec![act.root().unwrap().clone()])
    {
        Ok(CoValue::Int(n)) => n,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        counted as u64, n,
        "every call of `process` incremented `count` once"
    );
    assert_eq!(
        faults, n,
        "every `put_table` is refused: the list is frozen"
    );
    println!(
        "STATS {} calls={n} rounds={rounds} faults={faults}",
        case.name()
    );
    // The Vm takes the graph back.
    h.consts = std::ptr::null();
    act.deactivate(&mut h.machine);
}

/// The child process of a case: not run by itself (ignored), started by `Case`'s parent test.
#[test]
#[ignore = "run in a child process by the tests of this module, with COLIBRI_TSAN_CASE set"]
fn child() {
    let case = std::env::var("COLIBRI_TSAN_CASE").expect("COLIBRI_TSAN_CASE");
    match case.as_str() {
        RING_CLEAN => ring_scenario(Mutation::None),
        RING_NO_RELEASE => ring_scenario(Mutation::RingNoRelease),
        SLOT_CLEAN => slot_scenario(Mutation::None),
        SLOT_NO_ACQUIRE => slot_scenario(Mutation::SlotNoAcquire),
        SLOT_NO_RELEASE => slot_scenario(Mutation::SlotNoRelease),
        _ => scenario(Case::parse(&case)),
    }
}

/// What the children run with. `halt_on_error=0` and `exitcode=66`: the child runs to its end and
/// exits 66 if TSan reported (the parent reads the reports). **`history_size=7`** (the largest, 4M
/// accesses per thread; the default holds 32K): TSan v3 finds the earlier access of a race in its
/// shadow memory and then needs the other thread's *history* to print its stack, and drops the
/// report silently when that history has been overwritten. Compiled code in hook mode makes one
/// access event per hook, millions a second, so with the default history a control was reported in
/// 10 of 10 runs (`write`), 7 of 10 (`read`) and 4 of 10 (`leaf`); with 7, 10 of 10 each, and
/// 30 of 30 on a second measurement (see the notes of row 14). It is a setting of the checker, not
/// of the test: the production case runs with it too.
const TSAN_OPTIONS: &str = "halt_on_error=0 exitcode=66 history_size=7 report_signal_unsafe=0";

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// What a child printed and how it ended.
struct Ran {
    status: Option<i32>,
    stdout: String,
    stderr: String,
}

fn run_child(case: Case) -> Ran {
    run_child_named(case.name())
}

fn run_child_named(case: &str) -> Ran {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let exe = std::env::current_exe().expect("the test binary");
    let out = std::process::Command::new(exe)
        .args([
            "--ignored",
            "--exact",
            "aot::tests_tsan_run::child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("COLIBRI_TSAN_CASE", case)
        .env("TSAN_OPTIONS", TSAN_OPTIONS)
        .output()
        .expect("the child starts");
    Ran {
        status: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// The numbers after `key` on the line of the child's output that starts with `prefix`.
fn stat(out: &str, prefix: &str, key: &str) -> u64 {
    let line = out
        .lines()
        .find(|l| l.starts_with(prefix))
        .unwrap_or_else(|| panic!("no `{prefix}` line in:\n{out}"));
    let at = line
        .find(key)
        .unwrap_or_else(|| panic!("no `{key}` in {line}"))
        + key.len();
    line[at..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .expect("a number")
}

fn target(out: &str) -> (usize, usize) {
    // The line may start after the harness's own `test ... ` prefix.
    let line = out
        .lines()
        .find_map(|l| l.find("TARGET ").map(|at| &l[at..]))
        .unwrap_or_else(|| panic!("no TARGET line in:\n{out}"));
    let hex =
        |s: &str| usize::from_str_radix(s.trim_start_matches("0x"), 16).expect("a hex number");
    let parts: Vec<&str> = line.split_whitespace().collect();
    (hex(parts[2]), hex(parts[3]))
}

/// How many data races TSan reported on `stderr`, and whether one of them names an address in
/// `range` (as the address of an access: `Write of size 8 at 0x... by thread T1`).
fn reports(stderr: &str, range: (usize, usize)) -> (usize, bool) {
    let n = stderr
        .matches("WARNING: ThreadSanitizer: data race")
        .count();
    let mut hit = false;
    for line in stderr.lines() {
        let l = line.trim_start();
        if !(l.starts_with("Write of size")
            || l.starts_with("Read of size")
            || l.starts_with("Previous write of size")
            || l.starts_with("Previous read of size"))
        {
            continue;
        }
        if let Some(at) = l.find(" at 0x") {
            let digits: String = l[at + 6..]
                .chars()
                .take_while(char::is_ascii_hexdigit)
                .collect();
            if let Ok(a) = usize::from_str_radix(&digits, 16)
                && range.0 <= a
                && a < range.1
            {
                hit = true;
            }
        }
    }
    (n, hit)
}

fn explain(case: Case, r: &Ran) -> String {
    format!(
        "case {}: exit {:?}\n--- stdout\n{}\n--- stderr (first 6000 bytes)\n{}",
        case.name(),
        r.status,
        r.stdout,
        r.stderr.chars().take(6000).collect::<String>()
    )
}

#[test]
fn the_production_configuration_is_clean_under_threadsanitizer() {
    let r = run_child(Case::Production);
    let why = explain(Case::Production, &r);
    assert!(
        !r.stderr.contains("ThreadSanitizer"),
        "TSan reported:\n{why}"
    );
    assert_eq!(r.status, Some(0), "{why}");
    // It ran what it says: compiled code on the audio thread kept calling while the Vm worked.
    let calls = stat(&r.stdout, "STATS production", "calls=");
    let rounds = stat(&r.stdout, "STATS production", "rounds=");
    assert_eq!(rounds, ROUNDS, "{why}");
    assert!(
        calls >= 100,
        "the audio thread made only {calls} calls\n{why}"
    );
}

fn control(case: Case) {
    let r = run_child(case);
    let why = explain(case, &r);
    let range = target(&r.stdout);
    let (n, hit) = reports(&r.stderr, range);
    assert!(
        n > 0,
        "TSan did not report the race of the `{}` control: the hooks are blind to it\n{why}",
        case.name()
    );
    assert!(
        hit,
        "TSan reported races, but none on the memory of the `{}` control ({:#x}..{:#x})\n{why}",
        case.name(),
        range.0,
        range.1
    );
    assert_eq!(r.status, Some(66), "TSan's exit code\n{why}");
    // The control ran the same scenario to the end.
    assert_eq!(stat(&r.stdout, "STATS", "rounds="), ROUNDS, "{why}");
}

#[test]
fn control_a_a_field_that_compiled_code_writes_is_reported_when_the_vm_reads_it() {
    control(Case::Write);
}

#[test]
fn control_b_a_field_that_compiled_code_only_reads_is_reported_when_the_vm_writes_it() {
    control(Case::Read);
}

#[test]
fn control_c_a_shared_frozen_list_is_reported_when_the_vm_iterates_it() {
    control(Case::Leaf);
}

#[test]
fn control_d_an_f32_element_that_a_vector_loop_reads_unaligned_is_reported_when_the_vm_writes_it() {
    control(Case::Vector);
}

// ---- Ring[T]: the release/acquire edges of the indices (real-time design 8.4, 7.6) ----

const RING_CLEAN: &str = "ring";
const RING_NO_RELEASE: &str = "ring_no_release";

/// Two rings of ints, both ways at once. Compiled code on the audio thread pushes a counting
/// sequence into `a` and pops `b`; the Vm's thread pops `a` and pushes the sequence into `b`,
/// through the embedding API's checked ends of the same queues. The indices are accessed
/// atomically by compiled code (invisible to TSan: that is what the annotations are for) and the
/// slot words with plain, hooked loads and stores.
const RING_PROG: &str = r#"
fn push(a: Ring[int], x: int) -> int {
    if a.try_push_from(x) { return 1 }
    return 0
}
fn pop(b: Ring[int]) -> int { return b.try_pop_or(-1) }
"#;

const RING_N: i64 = 4_000;

type RingCall = extern "C" fn(*mut IoBlock, *const colibri_core::sync::SyncHandle, i64) -> i64;

/// One run of the ring case, in this process (the child's work). `mutation` is `None` for the
/// clean run and `RingNoRelease` for the control, which is the same run with the annotations
/// of the release edges left out of the compiled code.
fn ring_scenario(mutation: Mutation) {
    use colibri_core::sync::{KIND_INT, RingBuf, RingShape, SyncHandle};
    let setup = Setup {
        options: Options {
            tsan: true,
            mutation,
            ..Options::default()
        },
        tsan_hooks: Some(SANITIZER),
        ..Setup::default()
    };
    let h = Harness::build(&setup, RING_PROG, &["push", "pop"]).expect("the hook-mode build");
    let shape = RingShape::scalar(KIND_INT).unwrap();
    let a = RingBuf::new(8, shape.clone()).unwrap();
    let b = RingBuf::new(8, shape).unwrap();
    let c = Contract::running().unwrap();
    // The slot words of `a`, where compiled code writes and the Vm's thread reads.
    let slots_a = {
        let at = Arc::as_ptr(&a) as usize + c.ring_slots as usize;
        // SAFETY: the `slots` word of a live ring (its offset is the contract's).
        unsafe { std::ptr::read(at as *const usize) }
    };
    println!("TARGET {RING_CLEAN} {:#x} {:#x}", slots_a, slots_a + 8 * 8);
    std::io::stdout().flush().unwrap();

    let (push, pop) = (h.code_of("push") as usize, h.code_of("pop") as usize);
    struct SendIo(IoBlock);
    // SAFETY: the block is copied to the audio thread and used there only; its pointers are to
    // the harness's table and code, which outlive the thread.
    unsafe impl Send for SendIo {}
    let io0 = SendIo(h.new_io());
    let stop = Arc::new(AtomicBool::new(false));
    let audio = {
        let (a, b, stop) = (Arc::clone(&a), Arc::clone(&b), Arc::clone(&stop));
        std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || {
                // Capture the whole wrapper, not its field.
                let io0 = io0;
                let mut io = io0.0;
                io.budget = i64::MAX;
                // The handles are made on this thread: they are `Rc`s.
                let (ha, hb) = (SyncHandle::ring(a), SyncHandle::ring(b));
                // SAFETY: `push` is `(io, Ring[int], int) -> int` and `pop` is
                // `(io, Ring[int]) -> int`; both are called with the arguments of those
                // signatures below, and the harness that owns the code outlives this thread (the
                // parent joins it).
                let (push, pop) = unsafe {
                    (
                        std::mem::transmute::<usize, RingCall>(push),
                        std::mem::transmute::<
                            usize,
                            extern "C" fn(*mut IoBlock, *const SyncHandle) -> i64,
                        >(pop),
                    )
                };
                let (mut next, mut expect, mut bad, mut popped) = (0i64, 0i64, 0u64, 0u64);
                while !stop.load(Ordering::Relaxed) {
                    if push(&mut io, Rc::as_ptr(&ha), next) == 1 {
                        next += 1;
                    }
                    let v = pop(&mut io, Rc::as_ptr(&hb));
                    if v >= 0 {
                        bad += u64::from(v != expect);
                        expect += 1;
                        popped += 1;
                    }
                }
                (bad, popped, io.fault.code)
            })
            .unwrap()
    };
    let (mut got, mut sent) = (0i64, 0i64);
    let mut w = [0u64; 1];
    let mut spins = 0u64;
    // A bound on the wait (far beyond what a run takes): a ring that loses an element fails the
    // child instead of hanging it.
    let until = std::time::Instant::now() + Duration::from_secs(120);
    while got < RING_N || sent < RING_N {
        if std::time::Instant::now() > until {
            stop.store(true, Ordering::Release);
            let _ = audio.join();
            panic!("no progress for two minutes: got {got} of `a`, sent {sent} into `b`");
        }
        let mut moved = false;
        if got < RING_N && a.try_pop(&mut w).unwrap() {
            assert_eq!(w[0] as i64, got, "an element of `a` arrived out of order");
            got += 1;
            moved = true;
        }
        if sent < RING_N && b.try_push(&[sent as u64]).unwrap() {
            sent += 1;
            moved = true;
        }
        if !moved {
            spins += 1;
            std::hint::spin_loop();
        }
    }
    stop.store(true, Ordering::Release);
    let (bad, popped, fault) = audio.join().expect("the audio thread ran");
    assert_eq!(fault, 0, "no fault");
    assert_eq!(bad, 0, "an element of `b` arrived out of order");
    println!("STATS ring got={got} sent={sent} popped={popped} spins={spins} rounds={ROUNDS}");
}

#[test]
fn a_ring_between_compiled_code_and_the_vm_is_clean_under_threadsanitizer() {
    let r = run_child_named(RING_CLEAN);
    let why = format!(
        "exit {:?}\n--- stdout\n{}\n--- stderr (first 6000 bytes)\n{}",
        r.status,
        r.stdout,
        r.stderr.chars().take(6000).collect::<String>()
    );
    assert!(
        !r.stderr.contains("ThreadSanitizer"),
        "TSan reported:\n{why}"
    );
    assert_eq!(r.status, Some(0), "{why}");
    assert_eq!(
        stat(&r.stdout, "STATS ring", "got="),
        RING_N as u64,
        "{why}"
    );
    assert_eq!(
        stat(&r.stdout, "STATS ring", "sent="),
        RING_N as u64,
        "{why}"
    );
}

#[test]
fn control_e_a_ring_whose_release_edge_is_left_out_is_reported() {
    let r = run_child_named(RING_NO_RELEASE);
    let why = format!(
        "exit {:?}\n--- stdout\n{}\n--- stderr (first 6000 bytes)\n{}",
        r.status,
        r.stdout,
        r.stderr.chars().take(6000).collect::<String>()
    );
    let range = target(&r.stdout);
    let (n, hit) = reports(&r.stderr, range);
    assert!(
        n > 0,
        "TSan did not report the race of the ring control: the indices are blind to it\n{why}"
    );
    assert!(
        hit,
        "TSan reported races, but none on the slots of the ring ({:#x}..{:#x})\n{why}",
        range.0, range.1
    );
    assert_eq!(r.status, Some(66), "TSan's exit code\n{why}");
    assert_eq!(
        stat(&r.stdout, "STATS ring", "got="),
        RING_N as u64,
        "{why}"
    );
}

// ---- BufferSlot[T]: the acquire of the pending buffer and the release of the give-back ----

const SLOT_CLEAN: &str = "slot";
const SLOT_NO_ACQUIRE: &str = "slot_no_acquire";
const SLOT_NO_RELEASE: &str = "slot_no_release";

/// Compiled code on the audio thread latches and reads every buffer it gets (four equal words,
/// the elements are hooked reads); the Vm's thread publishes `[k, k, k, k]` for `k = 1..=N` and
/// collects what the audio side gave back, through the embedding API's checked side of the same
/// slot. Two things have to be ordered, and compiled code's atomics are invisible to TSan, so
/// each has an annotation: the main side's writes of a buffer before the audio side's reads (the
/// acquire after the exchange of `pending`), and the audio side's reads of a buffer before the
/// main side's free of it (the release before the store of `ret_tail`).
const SLOT_PROG: &str = r#"
fn watch(s: BufferSlot[int], last: int, stop: Atomic[bool]) -> int {
    let mut seen = 0
    let mut bad = 0
    while seen < last && !stop.load() {
        if s.latch() {
            let c = s.current()
            let k = c[0]
            if c[1] != k || c[2] != k || c[3] != k { bad += 1 }
            seen = k
        }
    }
    return bad
}
"#;

const SLOT_N: i64 = 3_000;

type SlotCall = extern "C" fn(
    *mut IoBlock,
    *const colibri_core::sync::SyncHandle,
    i64,
    *const colibri_core::sync::SyncHandle,
) -> i64;

/// One run of the slot case, in this process (the child's work). `mutation` is `None` for the
/// clean run, `SlotNoAcquire` and `SlotNoRelease` for the two controls: the same run with one of
/// the annotations left out of the compiled code.
fn slot_scenario(mutation: Mutation) {
    use colibri_core::buf::ElemKind;
    use colibri_core::sync::{AtomicCell, KIND_BOOL, Published, SlotBuf, SlotError, SyncHandle};
    let setup = Setup {
        options: Options {
            tsan: true,
            mutation,
            ..Options::default()
        },
        tsan_hooks: Some(SANITIZER),
        ..Setup::default()
    };
    let h = Harness::build(&setup, SLOT_PROG, &["watch"]).expect("the hook-mode build");
    let slot = SlotBuf::new(ElemKind::I64);
    let stop_cell = AtomicCell::new(0);
    let watch = h.code_of("watch") as usize;
    struct SendIo(IoBlock);
    // SAFETY: the block is copied to the audio thread and used there only; its pointers are to
    // the harness's table and code, which outlive the thread.
    unsafe impl Send for SendIo {}
    let io0 = SendIo(h.new_io());
    let audio = {
        let (slot, stop_cell) = (Arc::clone(&slot), Arc::clone(&stop_cell));
        std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || {
                let io0 = io0;
                let mut io = io0.0;
                io.budget = i64::MAX;
                // The handles are made on this thread: they are `Rc`s.
                let (hs, hstop) = (
                    SyncHandle::slot(slot),
                    SyncHandle::atomic(KIND_BOOL, stop_cell).unwrap(),
                );
                // SAFETY: `watch` is `(io, BufferSlot[int], int, Atomic[bool]) -> int`, called
                // with the arguments of that signature; the harness that owns the code outlives
                // this thread (the parent joins it).
                let call = unsafe { std::mem::transmute::<usize, SlotCall>(watch) };
                let bad = call(&mut io, Rc::as_ptr(&hs), SLOT_N, Rc::as_ptr(&hstop));
                (bad, io.fault.code)
            })
            .unwrap()
    };
    let until = std::time::Instant::now() + Duration::from_secs(120);
    let (mut lo, mut hi) = (usize::MAX, 0usize);
    let (mut k, mut spins, mut collected) = (1i64, 0u64, 0usize);
    while k <= SLOT_N {
        collected += slot.collect().unwrap();
        let bytes: Vec<u8> = (0..4).flat_map(|_| k.to_le_bytes()).collect();
        let p = Published::from_bytes(ElemKind::I64, &bytes).unwrap();
        let at = p.as_ptr() as usize;
        match slot.publish(p) {
            Ok(_) => {
                (lo, hi) = (lo.min(at), hi.max(at + 32));
                k += 1;
            }
            Err(SlotError::Full) => {
                spins += 1;
                if std::time::Instant::now() > until {
                    break;
                }
                std::hint::spin_loop();
            }
            Err(e) => panic!("{e:?}"),
        }
    }
    // The audio side has until the deadline to see the last buffer.
    while !audio.is_finished() && std::time::Instant::now() < until {
        std::hint::spin_loop();
    }
    stop_cell.bits.store(1, Ordering::Release);
    let (bad, fault) = audio.join().expect("the audio thread ran");
    collected += slot.collect().unwrap();
    assert_eq!(fault, 0, "no fault");
    assert!(k > SLOT_N, "the publishes did not finish (stuck at {k})");
    // The buffers are heap blocks that came and went: the range spans them (the elements of
    // every buffer are inside it).
    println!("TARGET {SLOT_CLEAN} {lo:#x} {hi:#x}");
    // A race on memory that is not a buffer would be in the clean run's report too: the clean run
    // has none, so any report in a control is the one annotation that was left out.
    println!(
        "STATS slot published={} collected={collected} bad={bad} spins={spins} rounds={ROUNDS}",
        k - 1
    );
    assert_eq!(bad, 0, "a buffer arrived torn");
}

fn slot_report(r: &Ran) -> String {
    format!(
        "exit {:?}\n--- stdout\n{}\n--- stderr (first 6000 bytes)\n{}",
        r.status,
        r.stdout,
        r.stderr.chars().take(6000).collect::<String>()
    )
}

#[test]
fn a_slot_between_compiled_code_and_the_vm_is_clean_under_threadsanitizer() {
    let r = run_child_named(SLOT_CLEAN);
    let why = slot_report(&r);
    assert!(
        !r.stderr.contains("ThreadSanitizer"),
        "TSan reported:\n{why}"
    );
    assert_eq!(r.status, Some(0), "{why}");
    assert_eq!(
        stat(&r.stdout, "STATS slot", "published="),
        SLOT_N as u64,
        "{why}"
    );
    assert_eq!(stat(&r.stdout, "STATS slot", "bad="), 0, "{why}");
}

fn slot_control(case: &str, what: &str) {
    let r = run_child_named(case);
    let why = slot_report(&r);
    let range = target(&r.stdout);
    let (n, hit) = reports(&r.stderr, range);
    assert!(
        n > 0,
        "TSan did not report the race of the slot control ({what}): the annotations are blind to it\n{why}"
    );
    assert!(
        hit,
        "TSan reported races, but none on the buffers of the slot ({:#x}..{:#x})\n{why}",
        range.0, range.1
    );
    assert_eq!(r.status, Some(66), "TSan's exit code\n{why}");
    assert_eq!(
        stat(&r.stdout, "STATS slot", "published="),
        SLOT_N as u64,
        "{why}"
    );
}

#[test]
fn control_f_a_slot_whose_acquire_of_the_pending_buffer_is_left_out_is_reported() {
    slot_control(
        SLOT_NO_ACQUIRE,
        "no acquire after the exchange of `pending`",
    );
}

#[test]
fn control_g_a_slot_whose_release_of_the_give_back_is_left_out_is_reported() {
    slot_control(SLOT_NO_RELEASE, "no release before the store of `ret_tail`");
}
