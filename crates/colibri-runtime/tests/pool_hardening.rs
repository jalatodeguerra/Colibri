//! The pool under load (phase 3 L21, ARCHITECTURE §36.3): the temporary threads it lends to tasks
//! that wait, the limit on them, a pool that is only busy not growing, and a task that is
//! cancelled while it runs inline.
//!
//! No test waits on a clock. Every program prints what does not depend on timing, and a program
//! that could hang runs under a minute's limit that only fails the test.

use std::io::Write;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use colibri_runtime as colibri;

#[derive(Clone, Default)]
struct Out(Arc<Mutex<Vec<u8>>>);

impl Out {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl Write for Out {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Runs `body` on a thread and gives up on it after a minute, so that a deadlock fails a test.
fn within_a_minute<R: Send + 'static>(body: impl FnOnce() -> R + Send + 'static) -> R {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || {
            let _ = tx.send(body());
        })
        .unwrap();
    rx.recv_timeout(Duration::from_secs(60))
        .expect("the program deadlocked")
}

/// Runs `source` on a pool of `workers` and says what it printed with how many threads the pool
/// started (the pool's own and the temporary ones), after the `Vm` is gone and every thread joined.
fn run_counting(
    workers: usize,
    cap: Option<usize>,
    source: &str,
) -> (String, usize, usize, usize, usize) {
    let source = source.to_string();
    within_a_minute(move || {
        let out = Out::default();
        let mut builder = colibri::Vm::builder()
            .worker_threads(workers)
            .stdout_shared(Box::new(out.clone()));
        if let Some(cap) = cap {
            builder = builder.worker_extra_cap(cap);
        }
        let mut vm = builder.build();
        vm.load_source("pool.colibri", &source).unwrap();
        vm.run_main().unwrap();
        vm.run_event_loop().unwrap();
        let stats = vm.worker_stats();
        drop(vm);
        (
            out.text(),
            stats.started.load(Ordering::SeqCst),
            stats.joined.load(Ordering::SeqCst),
            stats.alive.load(Ordering::SeqCst),
            stats.peak_extra.load(Ordering::SeqCst),
        )
    })
}

/// The task that waits holds the only thread; the one that feeds it is queued, and is joined first.
const FEEDER_BEHIND: &str = r#"
fn main() {
    let ch = Channel[int]()
    let a = task.run(fn() => ch.recv().expect("fed"))
    let b = task.run(fn() {
        ch.send(5)
        return 1
    })
    print("b {b.join().expect("b")}")
    print("a {a.join().expect("a")}")
}
"#;

#[test]
fn a_task_blocked_on_a_channel_while_its_feeder_is_queued_gets_a_temporary_thread() {
    for workers in [1, 3] {
        let (out, started, joined, alive, _) = run_counting(workers, None, FEEDER_BEHIND);
        assert_eq!(out, "b 1\na 5\n", "{workers} workers");
        assert!(
            started >= workers,
            "{started} threads for {workers} workers"
        );
        // Whatever the pool lent is joined with the pool.
        assert_eq!((joined, alive), (started, 0), "{workers} workers");
    }
    // On one thread the feeder has no thread but a lent one: it is always started.
    let (_, started, _, _, peak) = run_counting(1, None, FEEDER_BEHIND);
    assert!(started >= 2, "{started}");
    assert_eq!(peak, 1);
}

#[test]
fn the_main_thread_waiting_for_a_channel_also_gets_a_thread_for_the_task_that_feeds_it() {
    // The pool's only thread is held by a task that waits for main, and the feeder of main's
    // `recv` is queued behind it.
    let source = r#"
fn main() {
    let gate = Channel[int]()
    let ch = Channel[int]()
    let held = task.run(fn() => gate.recv().expect("opened"))
    let feeder = task.run(fn() { ch.send(11) })
    print("fed {ch.recv().expect("a value")}")
    gate.send(1)
    print("held {held.join().expect("held")}")
    feeder.join().expect("feeder")
}
"#;
    for workers in [1, 3] {
        let (out, _, joined, alive, _) = run_counting(workers, None, source);
        assert_eq!(out, "fed 11\nheld 1\n", "{workers} workers");
        assert_eq!(alive, 0);
        assert!(joined >= workers);
    }
}

#[test]
fn the_main_thread_blocked_in_native_code_gets_a_thread_for_the_task_that_feeds_it() {
    // As above, but the `recv` is in the callback of `map`: native code cannot run other tasks
    // meanwhile, so the thread blocks and only a lent thread can run the queued feeder.
    let source = r#"
fn main() {
    let gate = Channel[int]()
    let ch = Channel[int]()
    let ready = Channel[int]()
    let held = task.run(fn() {
        ready.send(1)
        return gate.recv().expect("opened")
    })
    // The pool's thread is about to block on `gate`, and the feeder is queued only after that: the
    // blocked thread cannot ask for room for it, so the waiting thread must.
    ready.recv().expect("ready")
    let feeder = task.run(fn() { ch.send(11) })
    let got = [1].map(fn(x) => ch.recv().expect("a value") + x)
    print("got {got}")
    gate.send(1)
    print("held {held.join().expect("held")}")
    feeder.join().expect("feeder")
}
"#;
    for workers in [1, 3] {
        let (out, _, joined, alive, _) = run_counting(workers, None, source);
        assert_eq!(out, "got [12]\nheld 1\n", "{workers} workers");
        assert_eq!(alive, 0);
        assert!(joined >= workers);
    }
}

#[test]
fn a_pool_that_is_only_busy_does_not_grow() {
    // Sixty tasks that compute, joined in order by the main thread, which asks the pool for room at
    // every wait: no thread of the pool is waiting, so none is lent.
    let source = r#"
fn spin(n: int) -> int {
    let mut acc = 0
    for i in 0..n {
        acc += i % 7
    }
    return acc
}

fn main() {
    let mut tasks: List[Task[int]] = []
    for i in 0..60 {
        tasks.push(task.run(fn() => spin(30000 + i)))
    }
    let mut total = 0
    for t in tasks {
        total += t.join().expect("a task")
    }
    print("total {total}")
}
"#;
    for workers in [1, 3] {
        let (out, started, joined, alive, _) = run_counting(workers, None, source);
        assert!(out.starts_with("total "), "{out}");
        assert_eq!(started, workers, "a busy pool lent threads");
        assert_eq!((joined, alive), (started, 0));
    }
}

#[test]
fn more_nested_waits_than_the_limit_on_temporary_threads_panic_and_name_it() {
    // Every level keeps a coroutine alive, so each level's join waits for a thread of its own. The
    // pool of one lends at most 3, so the fifth level cannot be run, and the wait that needs it
    // says why instead of waiting for ever.
    let source = r#"
fn hold(gate: Channel[int]) {
    gate.recv()
}

fn level(n: int) -> Result[int] {
    if n == 0 {
        return ok(0)
    }
    let gate = Channel[int]()
    let held = go hold(gate)
    let inner = task.run(fn() => level(n - 1)).join()
    gate.close()
    held.join()
    match inner {
        ok(r) => return ok(r?.clone() + 1)
        err(e) => return err(e)
    }
}

fn main() {
    let top = task.run(fn() => level(8)).join().expect("the top task")
    match top {
        ok(_) => print("no limit was reached")
        err(e) => print("stopped: {e.message().contains("limit of 3 temporary threads")}")
    }
}
"#;
    let (out, started, joined, alive, peak) = run_counting(1, Some(3), source);
    assert_eq!(out, "stopped: true\n");
    // The limit bounds the temporary threads alive at one time. How many were started in all is
    // not fixed: a temporary thread that finds the queue empty (its job was taken by another
    // thread) ends, and a later wait may start another one.
    eprintln!("nested waits: {started} threads started, at most {peak} temporary ones at once");
    assert_eq!(peak, 3, "the pool lent its limit and no more");
    assert!(
        started >= 4,
        "the pool's thread and the 3 it lent: {started}"
    );
    assert_eq!((joined, alive), (started, 0));
}

#[test]
fn a_deep_chain_of_failed_tasks_is_one_headline_with_a_count() {
    // Each level panics because the task below it did. The wrapper of a task is not written out
    // at every level: the message says how many there are, once, and keeps the innermost cause.
    let source = r#"
fn hold(gate: Channel[int]) {
    gate.recv()
}

fn level(n: int) -> int {
    if n == 0 {
        return 0
    }
    let gate = Channel[int]()
    let held = go hold(gate)
    let inner = task.run(fn() => level(n - 1)).join()
    gate.close()
    held.join()
    match inner {
        ok(r) => return r + 1
        err(e) => panic("level: {e.message()}")
    }
}

fn main() {
    match task.run(fn() => level(30)).join() {
        ok(_) => print("no limit was reached")
        err(e) => print(e.message())
    }
}
"#;
    let (out, _, _, _, _) = run_counting(1, Some(12), source);
    assert!(out.contains("nested levels]"), "{out}");
    assert!(out.contains("limit of 12 temporary threads"), "{out}");
    assert!(out.len() < 1500, "{} bytes: {out}", out.len());
}

#[test]
fn a_task_that_runs_inline_in_a_join_is_cancelled_when_the_vm_is_dropped() {
    // On a pool of one the joined task is queued, so the joiner runs it on its own thread. The pool
    // stops it at a safepoint, which unwinds as an exhausted budget; the join that ran it reports a
    // cancellation, as it does for a task that has a thread of its own. The joiner gets the
    // outcome before it is stopped itself (a join that finds its task done does not look at the
    // flag first), so it prints what it saw.
    let out = within_a_minute(|| {
        let out = Out::default();
        let mut vm = colibri::Vm::builder()
            .worker_threads(1)
            .stdout_shared(Box::new(out.clone()))
            .build();
        vm.load_source(
            "pool.colibri",
            r#"
fn spin() -> int {
    let mut n = 0
    while true {
        n += 1
    }
    return n
}

fn main() {
    let ready = Channel[int]()
    let outer = task.run(fn() {
        let inner = task.run(fn() -> int {
            ready.send(1)
            return spin()
        })
        match inner.join() {
            ok(_) => print("the inner task finished")
            err(e) => print("inner: {e.message()}")
        }
    })
    ready.recv()
    print("started")
}
"#,
        )
        .unwrap();
        vm.run_main().unwrap();
        drop(vm);
        out.text()
    });
    assert!(out.starts_with("started\n"), "{out}");
    assert!(out.contains("was cancelled"), "{out}");
}

/// A background operation that holds its thread until another task opens the gate: `bg_wait()`
/// waits (1 when opened, -1 after half a minute), `bg_open()` opens it for good.
#[derive(Clone, Default)]
struct BgGate(Arc<(Mutex<bool>, std::sync::Condvar)>);

impl BgGate {
    fn register(&self, vm: &mut colibri::Vm) {
        let gate = self.clone();
        vm.register_fn("bg_wait", move |cx: &mut colibri::Ctx| -> i64 {
            let gate = gate.clone();
            cx.run_async(move || {
                let guard = (gate.0).0.lock().unwrap();
                let (guard, _) = (gate.0)
                    .1
                    .wait_timeout_while(guard, Duration::from_secs(30), |open| !*open)
                    .unwrap();
                if *guard { 1 } else { -1 }
            })
        })
        .unwrap();
        let gate = self.clone();
        vm.register_fn("bg_opened", move || *(gate.0).0.lock().unwrap())
            .unwrap();
        let gate = self.clone();
        vm.register_fn("bg_open", move || {
            *(gate.0).0.lock().unwrap() = true;
            (gate.0).1.notify_all();
        })
        .unwrap();
    }
}

#[test]
fn a_task_waiting_on_a_background_operation_gets_a_thread_for_the_task_that_ends_it() {
    // The pool's only thread is held by task `a`, which waits for a background operation that
    // only task `b` ends; `b` is queued, and `main` joins `a` first. The thread of `a` must
    // count as waiting, so that the pool lends one to `b`.
    let out = within_a_minute(|| {
        let out = Out::default();
        let gate = BgGate::default();
        let setup = gate.clone();
        let mut vm = colibri::Vm::builder()
            .worker_threads(1)
            .stdout_shared(Box::new(out.clone()))
            .worker_setup(move |vm| setup.register(vm))
            .build();
        gate.register(&mut vm);
        vm.load_source(
            "bg.colibri",
            r#"
fn main() {
    let a = task.run(fn() => bg_wait())
    let b = task.run(fn() {
        bg_open()
        return 2
    })
    print("a {a.join().expect("a")}")
    print("b {b.join().expect("b")}")
}
"#,
        )
        .unwrap();
        vm.run_main().unwrap();
        vm.run_event_loop().unwrap();
        out.text()
    });
    assert_eq!(out, "a 1\nb 2\n");
}

/// Runs `source` on a pool of `workers` with the gate registered; what it printed.
fn run_with_gate(workers: usize, cap: Option<usize>, source: &'static str) -> String {
    within_a_minute(move || {
        let out = Out::default();
        let gate = BgGate::default();
        let setup = gate.clone();
        let mut builder = colibri::Vm::builder()
            .worker_threads(workers)
            .stdout_shared(Box::new(out.clone()))
            .worker_setup(move |vm| setup.register(vm));
        if let Some(cap) = cap {
            builder = builder.worker_extra_cap(cap);
        }
        let mut vm = builder.build();
        gate.register(&mut vm);
        vm.load_source("bg.colibri", source).unwrap();
        vm.run_main().unwrap();
        vm.run_event_loop().unwrap();
        out.text()
    })
}

#[test]
fn every_waiting_task_counts_as_waiting_when_the_pool_has_two_threads() {
    // Both threads wait for the gate, and the task that opens it is queued: neither waiter
    // alone makes the pool look stuck, the two together do (needs `waiting_scope`).
    let out = run_with_gate(
        2,
        None,
        r#"
fn main() {
    let a = task.run(fn() => bg_wait())
    let c = task.run(fn() => bg_wait())
    let b = task.run(fn() {
        bg_open()
        return 2
    })
    print("a {a.join().expect("a")}")
    print("c {c.join().expect("c")}")
    print("b {b.join().expect("b")}")
}
"#,
    );
    assert_eq!(out, "a 1\nc 1\nb 2\n");
}

#[test]
fn a_waiting_task_asks_for_a_thread_while_main_spins_without_joining() {
    // Nothing joins: main only spins, so no other thread asks the pool for room, and the
    // waiter must ask for itself (needs the waiter's own `make_room`).
    let out = run_with_gate(
        1,
        None,
        r#"
fn main() {
    let a = task.run(fn() => bg_wait())
    let b = task.run(fn() {
        bg_open()
        return 2
    })
    while !bg_opened() {
    }
    print("a {a.join().expect("a")}")
    print("b {b.join().expect("b")}")
}
"#,
    );
    assert_eq!(out, "a 1\nb 2\n");
}

#[test]
fn many_short_background_waits_neither_fail_nor_multiply_the_pool() {
    // 40 tasks that each wait 100 ms in a background operation, on 2 threads with room for 4
    // more: they all finish, and never more than the 2 threads run an operation at once (a wait
    // that short is not counted as waiting, so the pool lends nothing).
    let running = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (r, p) = (Arc::clone(&running), Arc::clone(&peak));
    let (out, started) = within_a_minute(move || {
        let out = Out::default();
        let register = move |vm: &mut colibri::Vm| {
            let (running, peak) = (Arc::clone(&r), Arc::clone(&p));
            vm.register_fn("bg_sleep", move |cx: &mut colibri::Ctx, ms: i64| -> i64 {
                let (running, peak) = (Arc::clone(&running), Arc::clone(&peak));
                cx.run_async(move || {
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(ms as u64));
                    running.fetch_sub(1, Ordering::SeqCst);
                    1
                })
            })
            .unwrap();
        };
        let setup = register.clone();
        let mut vm = colibri::Vm::builder()
            .worker_threads(2)
            .worker_extra_cap(4)
            .stdout_shared(Box::new(out.clone()))
            .worker_setup(move |vm| setup(vm))
            .build();
        register(&mut vm);
        vm.load_source(
            "short.colibri",
            r#"
fn main() {
    let mut ts: List[Task[int]] = []
    for _ in 0..40 {
        ts.push(task.run(fn() => bg_sleep(100)))
    }
    let mut n = 0
    for t in ts {
        n += t.join().expect("a task")
    }
    print("done {n}")
}
"#,
        )
        .unwrap();
        vm.run_main().unwrap();
        vm.run_event_loop().unwrap();
        let started = vm.worker_stats().started.load(Ordering::SeqCst);
        (out.text(), started)
    });
    assert_eq!(out, "done 40\n");
    assert_eq!(started, 2, "the pool lent no thread");
    assert!(peak.load(Ordering::SeqCst) <= 2);
}

#[test]
fn a_refusal_to_lend_a_thread_to_a_long_background_wait_does_not_fail_it() {
    // One thread and room for one more: four tasks wait 1.5 s each in a background operation.
    // Past the grace period the waiters ask for threads and the pool refuses the later ones; the
    // operations end by themselves, so every task must still finish.
    let out = within_a_minute(|| {
        let out = Out::default();
        let register = |vm: &mut colibri::Vm| {
            vm.register_fn("bg_sleep", |cx: &mut colibri::Ctx, ms: i64| -> i64 {
                cx.run_async(move || {
                    std::thread::sleep(Duration::from_millis(ms as u64));
                    1
                })
            })
            .unwrap();
        };
        let mut vm = colibri::Vm::builder()
            .worker_threads(1)
            .worker_extra_cap(1)
            .stdout_shared(Box::new(out.clone()))
            .worker_setup(move |vm| register(vm))
            .build();
        register(&mut vm);
        vm.load_source(
            "long.colibri",
            r#"
fn main() {
    let mut ts: List[Task[int]] = []
    for _ in 0..4 {
        ts.push(task.run(fn() => bg_sleep(1500)))
    }
    let mut n = 0
    for t in ts {
        n += t.join().expect("a task")
    }
    print("done {n}")
}
"#,
        )
        .unwrap();
        vm.run_main().unwrap();
        vm.run_event_loop().unwrap();
        out.text()
    });
    assert_eq!(out, "done 4\n");
}
