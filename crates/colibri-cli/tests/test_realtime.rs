//! End-to-end tests of `colibri test --realtime` (real-time design 6.4): the real binary, on
//! scripts in a folder of the test's own. The failures of an allocating function need a host that
//! lies about `@realtime` (the checker refuses every allocating form), so those are in
//! `realtime_audit.rs`; here is what the command prints and returns. The audit needs the counting
//! allocator, which is the `rtaudit` feature (and `aot`, which has it): a `colibri` without it
//! says so and exits with 2.

use std::path::PathBuf;
use std::process::Output;

fn colibri(args: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_colibri"))
        .args(args)
        .output()
        .expect("the colibri binary runs")
}

fn script(name: &str, source: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("colibri-test-rt-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("t.colibri");
    std::fs::write(&file, source).unwrap();
    file
}

fn run(name: &str, source: &str, extra: &[&str]) -> Output {
    let file = script(name, source);
    let mut args = vec!["test", file.to_str().unwrap()];
    args.extend_from_slice(extra);
    colibri(&args)
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[cfg(not(feature = "rtaudit"))]
#[test]
fn without_the_counter_the_flag_is_refused_and_nothing_runs() {
    let o = run(
        "refused-build",
        "test \"t\" { assert(true) }\n",
        &["--realtime"],
    );
    assert_eq!(o.status.code(), Some(2), "{}", err(&o));
    assert!(err(&o).contains("--features rtaudit"), "{}", err(&o));
    assert!(!out(&o).contains("running"), "{}", out(&o));
    // And the run without the flag is as it was.
    let o = run("plain-build", "test \"t\" { assert(true) }\n", &[]);
    assert_eq!(o.status.code(), Some(0), "{}", err(&o));
}

#[cfg(feature = "rtaudit")]
mod audited {
    use super::*;

    const UNAVAILABLE: &str = "realtime: the comparison with compiled code is unavailable";

    const PASSING: &str = "
    @realtime
    fn scale(b: Buffer[float], k: float) -> float {
        let mut s = 0.0
        for i in 0..b.len() {
            b[i] = b[i] * k
            s += b[i]
        }
        return s
    }

    @realtime
    fn half(x: float) -> float => x * 0.5

    test \"a buffer call\" {
        let b = Buffer[float](4)
        for i in 0..4 { b[i] = 1.0 }
        assert_eq(scale(b, 2.0), 8.0)
        assert_eq(half(3.0), 1.5)
    }

    test \"not a realtime call\" {
        assert(1 + 1 == 2)
    }
    ";

    #[test]
    fn a_test_that_calls_realtime_functions_passes_and_exits_zero() {
        let o = run("pass", PASSING, &["--realtime"]);
        assert_eq!(o.status.code(), Some(0), "{}\n{}", out(&o), err(&o));
        let text = out(&o);
        assert!(text.contains("test t::a buffer call ... ok"), "{text}");
        assert!(text.contains("2 passed, 0 failed"), "{text}");
        let said = err(&o);
        if cfg!(feature = "aot") {
            assert!(
                said.contains("`scale` compared with compiled code (1 call)"),
                "{said}"
            );
            assert!(
                said.contains("`half` compared with compiled code (1 call)"),
                "{said}"
            );
            assert!(!said.contains(UNAVAILABLE), "{said}");
        } else {
            // One line, and the counting still ran.
            assert_eq!(said.matches(UNAVAILABLE).count(), 1, "{said}");
        }
    }

    #[test]
    fn the_output_is_the_output_of_a_run_without_the_flag() {
        let plain = run("plain", PASSING, &[]);
        let audited = run("audited", PASSING, &["--realtime"]);
        assert_eq!(plain.status.code(), audited.status.code());
        // The names of the temp folders differ only in the folder part, which the output does not
        // print; the timings are not in the text mode.
        assert_eq!(out(&plain), out(&audited));
        assert!(!err(&plain).contains("realtime:"), "{}", err(&plain));
    }

    #[test]
    fn json_stays_valid_and_has_the_shape_of_a_run_without_the_flag() {
        let o = run("json", PASSING, &["--realtime", "--json"]);
        assert_eq!(o.status.code(), Some(0), "{}", err(&o));
        let v: serde_json::Value =
            serde_json::from_str(&out(&o)).expect("stdout is one JSON value");
        assert_eq!(v["summary"]["passed"], 2);
        assert_eq!(v["summary"]["failed"], 0);
        assert_eq!(v["tests"][0]["status"], "ok");
    }

    #[test]
    fn a_fault_in_a_realtime_function_fails_the_test_with_its_own_message() {
        let source = "
    @realtime
    fn inverse(n: int) -> int => 100 / n

    test \"fine\" {
        assert_eq(inverse(4), 25)
    }

    test \"divides by zero\" {
        let zero = 0
        assert_eq(inverse(zero), 0)
    }
    ";
        let o = run("fault", source, &["--realtime"]);
        assert_eq!(o.status.code(), Some(1));
        let text = out(&o);
        assert!(text.contains("test t::fine ... ok"), "{text}");
        assert!(
            text.contains("test t::divides by zero ... FAILED"),
            "{text}"
        );
        assert!(text.contains("division by zero"), "{text}");
        assert!(!text.contains("differs between"), "{text}");
        assert!(text.contains("1 passed, 1 failed"), "{text}");
    }

    #[test]
    fn an_allocating_realtime_function_is_refused_by_the_check_before_any_test_runs() {
        let source = "
    @realtime
    fn bad(n: int) -> int {
        let xs = [1, 2, 3]
        return xs[0] + n
    }

    test \"calls it\" {
        assert_eq(bad(1), 2)
    }
    ";
        let o = run("refused-form", source, &["--realtime"]);
        assert_eq!(o.status.code(), Some(1));
        assert!(err(&o).contains("a list literal is refused"), "{}", err(&o));
        assert!(!out(&o).contains("running"), "{}", out(&o));
    }

    #[test]
    fn it_does_not_combine_with_the_leak_check_or_the_profilers() {
        for other in [&["--leaks"][..], &["--profile"][..], &["--profile-rc"][..]] {
            let mut extra = vec!["--realtime"];
            extra.extend_from_slice(other);
            let o = run("conflict", PASSING, &extra);
            assert_eq!(o.status.code(), Some(2), "{other:?}: {}", err(&o));
            assert!(err(&o).contains("cannot be used with"), "{}", err(&o));
        }
    }

    #[test]
    fn a_filter_and_the_list_mode_still_work() {
        let o = run(
            "filter",
            PASSING,
            &["--realtime", "--filter", "not a realtime"],
        );
        assert_eq!(o.status.code(), Some(0));
        assert!(
            out(&o).contains("1 passed, 0 failed (1 filtered out)"),
            "{}",
            out(&o)
        );
        let o = run("list", PASSING, &["--realtime", "--list"]);
        assert_eq!(o.status.code(), Some(0));
        assert!(out(&o).contains("t::a buffer call"), "{}", out(&o));
    }

    #[test]
    fn calls_the_runtime_makes_for_the_test_are_audited_too() {
        // `==` of two objects runs the `Eq` impl from the runtime, and `go f(x)` starts a
        // coroutine in `f`: neither is a call instruction of the test, and both are audited.
        let source = "
    class P { x: int }
    impl Eq for P {
        @realtime
        fn eq(self, o: P) -> bool => self.x == o.x
    }

    @realtime
    fn twice(x: int) -> int => x * 2

    test \"through the runtime\" {
        assert(P { x: 1 } == P { x: 1 })
        let co = go twice(3)
        assert_eq(co.join(), 6)
    }
    ";
        let o = run("core", source, &["--realtime"]);
        assert_eq!(o.status.code(), Some(0), "{}\n{}", out(&o), err(&o));
        let said = err(&o);
        if cfg!(feature = "aot") {
            assert!(said.contains("`P.eq` interpreter only: "), "{said}");
            assert!(
                said.contains("`twice` compared with compiled code (1 call)"),
                "{said}"
            );
        } else {
            assert!(said.contains("`P.eq` audited for allocations"), "{said}");
            assert!(said.contains("`twice` audited for allocations"), "{said}");
        }
    }

    #[test]
    fn a_buffer_given_as_input_and_output_is_compared_in_place() {
        // The guide's `gain(b, b, 2.0)`: the compiled run gets one copy for both parameters.
        let source = "
    @realtime
    fn gain(inp: Slice[float], out: SliceMut[float], g: float) {
        for i in 0..inp.len() { out[i] = inp[i] * g }
    }

    test \"in place\" {
        let b = Buffer[float](4)
        for i in 0..4 { b[i] = float(i) }
        gain(b, b, 2.0)
        assert_eq(b[3], 6.0)
    }
    ";
        let o = run("inplace", source, &["--realtime"]);
        assert_eq!(o.status.code(), Some(0), "{}\n{}", out(&o), err(&o));
        if cfg!(feature = "aot") {
            assert!(
                err(&o).contains("`gain` compared with compiled code (1 call)"),
                "{}",
                err(&o)
            );
        }
    }

    #[test]
    fn the_test_running_out_of_its_budget_in_a_call_is_that_and_not_a_difference() {
        let source = "
    @realtime
    fn spin(n: int) -> int {
        let mut s = 0
        let mut i = 0
        while i < n {
            s += i % 7
            i += 1
        }
        return s
    }

    test \"long\" {
        assert(spin(1000000) > 0)
    }
    ";
        let o = run("budget", source, &["--realtime", "--budget", "1000"]);
        assert_eq!(o.status.code(), Some(1), "{}\n{}", out(&o), err(&o));
        let text = out(&o);
        assert!(
            text.contains("the instruction budget is exhausted"),
            "{text}"
        );
        assert!(text.contains("--budget"), "{text}");
        assert!(!text.contains("realtime audit"), "{text}");
    }

    #[cfg(feature = "aot")]
    #[test]
    fn what_cannot_be_compared_is_reported_as_interpreter_only_and_does_not_fail() {
        let source = "
    class Gain { k: float }

    @realtime
    fn through(g: Gain, x: float) -> float => g.k * x

    test \"an object argument\" {
        assert_eq(through(Gain { k: 2.0 }, 4.0), 8.0)
    }
    ";
        let o = run("only", source, &["--realtime"]);
        assert_eq!(o.status.code(), Some(0), "{}\n{}", out(&o), err(&o));
        assert!(
            err(&o).contains("`through` interpreter only: "),
            "{}",
            err(&o)
        );
    }

    #[test]
    fn calls_that_push_and_pop_a_ring_are_audited_and_allocate_nothing() {
        // The ring is made by the test (outside the audited calls); the calls copy into and out
        // of its slots. The comparison with compiled code needs the handles of an activation,
        // so under `aot` the functions are interpreter only.
        let source = "
    class Ev { id: int, gain: float }

    @realtime
    fn send(q: Ring[Ev], e: Ev, id: int) -> bool {
        e.id = id
        return q.try_push_from(e)
    }

    @realtime
    fn take(q: Ring[Ev], e: Ev) -> int {
        if q.try_pop_into(e) { return e.id }
        return -1
    }

    @realtime
    fn level(q: Ring[float]) -> float => q.try_pop_or(0.0)

    test \"rings\" {
        let q = Ring[Ev](capacity: 2)
        let e = Ev { id: 0, gain: 0.5 }
        assert(send(q, e, 1))
        assert(send(q, e, 2))
        assert(!send(q, e, 3))
        assert_eq(take(q, e), 1)
        assert_eq(take(q, e), 2)
        assert_eq(take(q, e), -1)
        let f = Ring[float](capacity: 4)
        assert(f.try_push_from(0.25))
        assert_eq(level(f), 0.25)
        assert_eq(level(f), 0.0)
    }
    ";
        let o = run("ring", source, &["--realtime"]);
        assert_eq!(o.status.code(), Some(0), "{}\n{}", out(&o), err(&o));
        assert!(out(&o).contains("1 passed, 0 failed"), "{}", out(&o));
        if cfg!(feature = "aot") {
            for f in ["send", "take", "level"] {
                assert!(
                    err(&o).contains(&format!("`{f}` interpreter only: ")),
                    "{}",
                    err(&o)
                );
            }
        }
    }

    #[test]
    fn calls_that_read_a_buffer_slot_are_audited_and_allocate_and_free_nothing() {
        // The slot is made, and its buffers published, latched and collected, by the test (the
        // main side and the host, outside the audited calls); the audited calls read. The old
        // buffer of a latch is freed by the test's `collect`, never by the next audited read.
        // The comparison with compiled code needs the handles of an activation, so under `aot`
        // the functions are interpreter only.
        let source = "
    @realtime
    fn step(s: BufferSlot[float], i: int) -> float {
        let c = s.current()
        if c.len() == 0 { return -1.0 }
        return c[i % c.len()]
    }

    @realtime
    fn fresh(s: BufferSlot[float]) -> bool => s.swapped()

    test \"slots\" {
        let s = BufferSlot[float]()
        assert_eq(step(s, 0), -1.0)
        assert(!fresh(s))
        let b = Buffer[float](2)
        b[0] = 0.5
        b[1] = 1.5
        s.publish(b)
        s.latch()
        assert_eq(step(s, 1), 1.5)
        assert(fresh(s))
        s.latch()
        assert(!fresh(s))
        assert_eq(step(s, 2), 0.5)
        let c = Buffer[float](1)
        c[0] = 9.0
        s.publish(c)
        s.latch()
        assert_eq(s.collect(), 1)
        assert_eq(step(s, 5), 9.0)
        assert(fresh(s))
    }
    ";
        let o = run("slot", source, &["--realtime"]);
        assert_eq!(o.status.code(), Some(0), "{}\n{}", out(&o), err(&o));
        assert!(out(&o).contains("1 passed, 0 failed"), "{}", out(&o));
        if cfg!(feature = "aot") {
            for f in ["step", "fresh"] {
                assert!(
                    err(&o).contains(&format!("`{f}` interpreter only: ")),
                    "{}",
                    err(&o)
                );
            }
        }
    }

    #[cfg(feature = "aot")]
    #[test]
    fn a_function_that_reads_a_module_value_is_interpreter_only() {
        // A module value is read through the const table, which needs the activation of design 8.3.
        let source = "
    let GAIN = 3

    @realtime
    fn amp(x: int) -> int => x * GAIN

    test \"a module value\" {
        assert_eq(amp(2), 6)
    }
    ";
        let o = run("const", source, &["--realtime"]);
        assert_eq!(o.status.code(), Some(0), "{}\n{}", out(&o), err(&o));
        assert!(err(&o).contains("`amp` interpreter only: "), "{}", err(&o));
    }
}
