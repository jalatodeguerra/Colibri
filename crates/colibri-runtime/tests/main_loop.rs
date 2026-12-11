//! A host that owns the main thread's event loop (`Ctx::take_main_loop`, `Vm::run_main_loop`):
//! the program's coroutines, timers and background operations keep running while the driver sleeps
//! in its own loop, the runtime wakes that loop when work becomes due early, and an idle driver
//! does not poll. The "window system" is the headless stand-in of `support/headless.rs`.
//!
//! No test relies on a sleep to get a result: a loop that is not woken gives up after its
//! patience and fails with an error that says so.

#[path = "support/headless.rs"]
mod headless;

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use colibri_runtime as colibri;
use headless::{Event, OsLoop};

/// How long a loop sleeps without being woken before it says so.
const PATIENCE: Duration = Duration::from_secs(20);

/// A writer that threads share, and the test reads.
#[derive(Clone, Default)]
struct Out(Arc<Mutex<Vec<u8>>>);

impl Out {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl std::io::Write for Out {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What the program of a test may call: the window (`open_window`, `close_window`), a key sent
/// from another thread, a background operation held by a gate, and the loop's counters.
struct World {
    os: OsLoop,
    out: Out,
    gate: Arc<Mutex<Option<mpsc::Sender<()>>>>,
}

fn world(source: &str, stay_open: bool) -> (colibri::Vm, World) {
    let os = OsLoop::new().with_patience(PATIENCE);
    let out = Out::default();
    let mut vm = colibri::Vm::builder()
        .stdout_shared(Box::new(out.clone()))
        .worker_threads(1)
        .build();
    let gate: Arc<Mutex<Option<mpsc::Sender<()>>>> = Arc::default();
    // `open_window(on_key)`: the binding's `App.run`, taking the loop.
    {
        let os = os.clone();
        vm.register_fn(
            "open_window",
            move |cx: &mut colibri::Ctx, on_key: colibri::Callback<(String,), ()>| {
                let os = os.clone();
                cx.take_main_loop(move |main_loop| {
                    os.run(main_loop, stay_open, |ml, key| on_key.call(ml, (key,)))
                })
                .map_err(|e| e.to_string())
            },
        )
        .unwrap();
    }
    // `close_window()`: the user closed it.
    {
        let proxy = os.proxy();
        vm.register_fn("close_window", move || proxy.send(Event::Quit))
            .unwrap();
    }
    // `key_later(text)`: an event that comes from the window system's own thread.
    {
        let proxy = os.proxy();
        vm.register_fn("key_later", move |text: String| {
            let proxy = proxy.clone();
            std::thread::spawn(move || proxy.send(Event::Key(text)));
        })
        .unwrap();
    }
    // `held() -> int`: a background operation that ends when `release()` is called.
    {
        let gate = Arc::clone(&gate);
        vm.register_fn("held", move |cx: &mut colibri::Ctx| -> i64 {
            let (tx, rx) = mpsc::channel::<()>();
            *gate.lock().unwrap() = Some(tx);
            cx.run_async(move || rx.recv_timeout(Duration::from_secs(60)).map_or(-1, |()| 7))
        })
        .unwrap();
    }
    {
        let gate = Arc::clone(&gate);
        vm.register_fn("release", move || {
            if let Some(tx) = gate.lock().unwrap().take() {
                let _ = tx.send(());
            }
        })
        .unwrap();
    }
    {
        let os = os.clone();
        vm.register_fn("loop_turns", move || os.turns() as i64)
            .unwrap();
    }
    vm.load_source("app.colibri", source).unwrap();
    (vm, World { os, out, gate })
}

fn run(vm: &mut colibri::Vm) -> Result<(), colibri::Error> {
    vm.run_main()?;
    vm.run_event_loop()
}

#[test]
fn a_ticker_keeps_printing_while_the_driver_owns_the_loop() {
    let (mut vm, w) = world(
        r#"
fn ticker() {
    for i in 1..=3 {
        wait(0.5)
        print("tick {i}")
    }
    close_window()
}

fn main() {
    go ticker()
    open_window(fn(k: str) {})
    print("main is over")
}
"#,
        true,
    );
    let began = Instant::now();
    run(&mut vm).unwrap();
    assert_eq!(w.out.text(), "main is over\ntick 1\ntick 2\ntick 3\n");
    // The ticker's three half-seconds were real time, slept by the driver.
    assert!(began.elapsed() >= Duration::from_millis(1400));
    // And slept, not polled: a handful of turns, not thousands.
    assert!(w.os.turns() < 20, "{} turns", w.os.turns());
}

#[test]
fn the_driver_runs_where_the_event_loop_would_and_not_before() {
    let (mut vm, w) = world(
        r#"
fn main() {
    open_window(fn(k: str) {})
    print("main goes on after open_window")
}
"#,
        false,
    );
    vm.run_main().unwrap();
    // `main` returned and the driver has not started.
    assert!(vm.main_loop_taken());
    assert_eq!(w.os.turns(), 0);
    assert_eq!(w.out.text(), "main goes on after open_window\n");
    vm.run_event_loop().unwrap();
    assert!(!vm.main_loop_taken());
}

#[test]
fn a_second_take_is_refused_and_a_taken_loop_runs_once() {
    let (mut vm, w) = world(
        r#"
fn main() {
    print(open_window(fn(k: str) {}))
    print(open_window(fn(k: str) {}))
}
"#,
        false,
    );
    vm.run_main().unwrap();
    vm.run_event_loop().unwrap();
    assert_eq!(
        w.out.text(),
        "ok(())\nerr(the main loop was taken already)\n"
    );
}

#[test]
fn a_background_operation_wakes_a_sleeping_driver() {
    let (mut vm, w) = world(
        r#"
fn waiter() {
    print("waiting")
    let n = held()
    print("held gave {n}")
    close_window()
}

fn main() {
    go waiter()
    open_window(fn(k: str) {
        if k == "go" {
            release()
        }
    })
    key_later("go")
}
"#,
        true,
    );
    run(&mut vm).unwrap();
    assert_eq!(w.out.text(), "waiting\nheld gave 7\n");
    // Woken by the operation, not by a timer: the waker was called.
    assert!(w.os.wakes() >= 1);
}

#[test]
fn a_thread_task_result_wakes_a_sleeping_driver() {
    let os = OsLoop::new().with_patience(PATIENCE);
    let out = Out::default();
    let (gate_tx, gate_rx) = mpsc::channel::<()>();
    let gate_rx = Arc::new(Mutex::new(gate_rx));
    let setup_rx = Arc::clone(&gate_rx);
    let mut vm = colibri::Vm::builder()
        .stdout_shared(Box::new(out.clone()))
        .worker_threads(1)
        .worker_setup(move |vm| {
            let rx = Arc::clone(&setup_rx);
            vm.register_fn("gate_wait", move || -> i64 {
                rx.lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(60))
                    .map_or(-1, |()| 42)
            })
            .unwrap();
        })
        .build();
    vm.register_fn("gate_wait", || -> i64 { -1 }).unwrap();
    {
        let os = os.clone();
        vm.register_fn(
            "open_window",
            move |cx: &mut colibri::Ctx, on_key: colibri::Callback<(String,), ()>| {
                let os = os.clone();
                cx.take_main_loop(move |ml| os.run(ml, true, |ml, key| on_key.call(ml, (key,))))
                    .map_err(|e| e.to_string())
            },
        )
        .unwrap();
    }
    let gate_tx = Mutex::new(Some(gate_tx));
    vm.register_fn("gate_open", move || {
        if let Some(tx) = gate_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
    })
    .unwrap();
    {
        let proxy = os.proxy();
        vm.register_fn("close_window", move || proxy.send(Event::Quit))
            .unwrap();
    }
    {
        let proxy = os.proxy();
        vm.register_fn("key_later", move |text: String| {
            let proxy = proxy.clone();
            std::thread::spawn(move || proxy.send(Event::Key(text)));
        })
        .unwrap();
    }
    vm.load_source(
        "app.colibri",
        r#"
fn worker() {
    let t = task.run(fn() => gate_wait())
    print("task started")
    print("task gave {t.join().expect("the task ends")}")
    close_window()
}

fn main() {
    go worker()
    open_window(fn(k: str) {
        gate_open()
    })
    key_later("go")
}
"#,
    )
    .unwrap();
    run(&mut vm).unwrap();
    assert_eq!(out.text(), "task started\ntask gave 42\n");
    assert!(os.wakes() >= 1);
}

#[test]
fn an_idle_driver_does_not_spin_over_an_interval() {
    // The window stays open. One coroutine waits for a background operation that nothing releases
    // and another for a timer an hour away; a polling loop would turn thousands of times in the
    // interval (the scheduler's own polling interval is a millisecond).
    let (mut vm, w) = world(
        r#"
fn waiter() {
    let n = held()
    print("held gave {n}")
}

fn far() {
    wait(3600.0)
}

fn main() {
    go waiter()
    go far()
    open_window(fn(k: str) {})
}
"#,
        true,
    );
    let os = w.os.clone();
    let proxy = os.proxy();
    let watcher = std::thread::spawn(move || {
        // Counted from the moment the driver has gone to sleep.
        let began = Instant::now();
        while os.sleeps() == 0 {
            assert!(began.elapsed() < PATIENCE, "the driver never slept");
            std::thread::yield_now();
        }
        let before = os.turns();
        std::thread::sleep(Duration::from_millis(400));
        let after = os.turns();
        proxy.send(Event::Quit);
        (before, after)
    });
    // The run ends with the window; the operation nobody released is given up with the `Vm`.
    run(&mut vm).unwrap();
    let (before, after) = watcher.join().unwrap();
    let turns = after - before;
    assert!(turns <= 2, "{turns} turns in 400 ms");
    drop(w.gate);
}

#[test]
fn a_timer_set_by_a_callback_is_seen_at_the_next_step() {
    let (mut vm, w) = world(
        r#"
fn quick() {
    wait(0.01)
    print("quick ran")
    close_window()
}

fn main() {
    open_window(fn(k: str) {
        go quick()
    })
    key_later("start")
}
"#,
        true,
    );
    run(&mut vm).unwrap();
    assert_eq!(w.out.text(), "quick ran\n");
}

#[test]
fn a_cancel_from_another_thread_ends_the_driver_and_the_run() {
    let (mut vm, w) = world(
        r#"
fn ticker() {
    while true {
        wait(0.01)
    }
}

fn main() {
    go ticker()
    open_window(fn(k: str) {})
    key_later("hello")
}
"#,
        true,
    );
    let handle = vm.cancel_handle();
    let canceller = std::thread::spawn(move || {
        // The run is in progress once the driver has started: cancel until it takes.
        let began = Instant::now();
        while !handle.cancel() {
            assert!(began.elapsed() < PATIENCE, "the run never began");
            std::thread::yield_now();
        }
    });
    let err = run(&mut vm).unwrap_err();
    canceller.join().unwrap();
    assert!(matches!(err, colibri::Error::Cancelled { .. }), "{err}");
    drop(w);
}

#[test]
fn a_cancel_wakes_a_driver_that_waits_for_nothing_else() {
    let (mut vm, w) = world(
        r#"
fn waiter() {
    held()
}

fn main() {
    go waiter()
    open_window(fn(k: str) {})
}
"#,
        true,
    );
    let handle = vm.cancel_handle();
    let os = w.os.clone();
    let canceller = std::thread::spawn(move || {
        // Wait until the driver has stepped and gone to sleep, then cancel.
        let began = Instant::now();
        while os.sleeps() == 0 {
            assert!(began.elapsed() < PATIENCE);
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(50));
        while !handle.cancel() {
            std::thread::yield_now();
        }
    });
    let began = Instant::now();
    let err = run(&mut vm).unwrap_err();
    canceller.join().unwrap();
    assert!(matches!(err, colibri::Error::Cancelled { .. }), "{err}");
    // The driver's patience is 20 s: a cancel that did not wake it would have waited for that.
    assert!(began.elapsed() < Duration::from_secs(15));
}

#[test]
fn a_panic_in_a_coroutine_is_the_error_of_the_run() {
    let (mut vm, w) = world(
        r#"
fn boom() {
    wait(0.01)
    let xs = [1]
    print(xs[3])
}

fn main() {
    go boom()
    open_window(fn(k: str) {})
}
"#,
        true,
    );
    let err = run(&mut vm).unwrap_err();
    assert!(
        matches!(&err, colibri::Error::Panic { message, .. } if message.contains("out of bounds")),
        "{err}"
    );
    drop(w);
}

#[test]
fn a_panic_in_a_callback_ends_the_driver_with_that_error() {
    let (mut vm, w) = world(
        r#"
fn main() {
    open_window(fn(k: str) {
        let xs = [1]
        print(xs[5])
    })
    key_later("x")
}
"#,
        true,
    );
    let err = run(&mut vm).unwrap_err();
    assert!(matches!(err, colibri::Error::Panic { .. }), "{err}");
    drop(w);
}

#[test]
fn an_exhausted_budget_is_the_error_of_the_run() {
    let os = OsLoop::new().with_patience(PATIENCE);
    let mut vm = colibri::Vm::builder()
        .instruction_budget(2_000_000)
        .stdout_shared(Box::new(Out::default()))
        .build();
    vm.load_source(
        "app.colibri",
        r#"
fn spin() {
    wait(0.01)
    let mut n = 0
    while true {
        n = n + 1
    }
}

fn main() {
    go spin()
}
"#,
    )
    .unwrap();
    vm.run_main().unwrap();
    let err = vm
        .run_main_loop(|ml| os.run(ml, true, |_, _| Ok(())))
        .unwrap_err();
    assert!(
        matches!(err, colibri::Error::BudgetExhausted { .. }),
        "{err}"
    );
}

#[test]
fn the_driver_that_ends_the_program_ends_it_as_the_event_loop_would() {
    // No coroutine is left after the ticker: `step` says `Done` and the headless driver returns.
    let (mut vm, w) = world(
        r#"
fn ticker() {
    for i in 1..=2 {
        wait(0.01)
        print("tick {i}")
    }
}

fn main() {
    go ticker()
    open_window(fn(k: str) {})
}
"#,
        false,
    );
    run(&mut vm).unwrap();
    assert_eq!(w.out.text(), "tick 1\ntick 2\n");
    assert_eq!(vm.coroutine_count(), 0);
}

#[test]
fn an_embedder_hands_the_thread_to_a_driver_without_a_binding() {
    let os = OsLoop::new().with_patience(PATIENCE);
    let out = Out::default();
    let mut vm = colibri::Vm::builder()
        .stdout_shared(Box::new(out.clone()))
        .build();
    vm.load_source(
        "app.colibri",
        r#"
fn ticker() {
    wait(0.02)
    print("ticked")
}

fn main() {
    go ticker()
}
"#,
    )
    .unwrap();
    vm.run_main().unwrap();
    // The driver also keeps a count of its own with the pieces `step` is made of.
    vm.run_main_loop(|ml| {
        assert_eq!(ml.coroutine_count(), 1);
        os.run(ml, false, |_, _| Ok(()))
    })
    .unwrap();
    assert_eq!(out.text(), "ticked\n");
}

#[test]
fn tick_and_next_wake_drive_the_scheduler_by_hand() {
    let out = Out::default();
    let mut vm = colibri::Vm::builder()
        .stdout_shared(Box::new(out.clone()))
        .build();
    vm.load_source(
        "app.colibri",
        r#"
fn ticker() {
    wait(1.0)
    print("one")
    wait(2.0)
    print("three")
}

fn main() {
    go ticker()
}
"#,
    )
    .unwrap();
    vm.run_main().unwrap();
    vm.run_main_loop(|ml| {
        // Time is the driver's: a frame of 0.5 s moves a `wait(1.0)` after two of them.
        ml.tick(0.5)?;
        assert_eq!(ml.next_wake(0.001).map(|d| (d * 10.0).round()), Some(5.0));
        ml.tick(0.5)?;
        assert_eq!(ml.coroutine_count(), 1);
        ml.tick(2.0)?;
        assert_eq!(ml.coroutine_count(), 0);
        assert_eq!(ml.next_wake(0.001), None);
        Ok(())
    })
    .unwrap();
    assert_eq!(out.text(), "one\nthree\n");
}

#[test]
fn a_thread_task_isolate_cannot_take_the_loop() {
    let out = Out::default();
    let mut vm = colibri::Vm::builder()
        .stdout_shared(Box::new(out.clone()))
        .worker_threads(1)
        .worker_setup(|vm| {
            vm.register_fn("try_take", |cx: &mut colibri::Ctx| -> String {
                match cx.take_main_loop(|_| Ok(())) {
                    Ok(()) => "taken".to_string(),
                    Err(e) => e.to_string(),
                }
            })
            .unwrap();
        })
        .build();
    vm.register_fn("try_take", || -> String { "main".to_string() })
        .unwrap();
    vm.load_source(
        "app.colibri",
        "fn main() {\n    print(task.run(fn() => try_take()).join().expect(\"joins\"))\n}\n",
    )
    .unwrap();
    run(&mut vm).unwrap();
    assert!(
        out.text().contains("not to a thread task"),
        "{}",
        out.text()
    );
}
