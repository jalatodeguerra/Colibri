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
    world_with(source, stay_open, |_, _| {})
}

/// [`world`], with `extra` to register more before the program is loaded.
fn world_with(
    source: &str,
    stay_open: bool,
    extra: impl FnOnce(&mut colibri::Vm, &OsLoop),
) -> (colibri::Vm, World) {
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
    extra(&mut vm, &os);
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
    // And slept, not polled: a few turns (the timer's three, and the start), not thousands.
    assert!((3..20).contains(&w.os.turns()), "{} turns", w.os.turns());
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
    assert_eq!(w.os.steps(), 0);
    assert_eq!(w.out.text(), "main goes on after open_window\n");
    vm.run_event_loop().unwrap();
    assert!(!vm.main_loop_taken());
    // The driver ran, in place of the loop.
    assert!(w.os.steps() >= 1);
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
    let cancel = vm.cancel_handle();
    let watcher = std::thread::spawn(move || {
        // Counted from the moment the driver has gone to sleep.
        let began = Instant::now();
        while os.sleeps() == 0 {
            if began.elapsed() > PATIENCE {
                // The driver never ran (the normal loop has the hour-long timer to sleep
                // through): end the run, so that the test fails instead of hanging.
                while !cancel.cancel() {
                    std::thread::yield_now();
                }
                return None;
            }
            std::thread::yield_now();
        }
        let before = os.turns();
        std::thread::sleep(Duration::from_millis(400));
        let after = os.turns();
        proxy.send(Event::Quit);
        Some((before, after))
    });
    // The run ends with the window; the operation nobody released is given up with the `Vm`.
    let ran = run(&mut vm);
    let counted = watcher.join().unwrap();
    ran.unwrap();
    let (before, after) = counted.expect("the driver slept");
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
fn a_cancel_ends_a_window_that_stays_open_with_nothing_to_run() {
    // No coroutine is alive, so `step` says `Done` and the window stays open. The cancel wakes it,
    // and the `step` that follows must end the run instead of saying `Done` again.
    let (mut vm, w) = world("fn main() {\n    open_window(fn(k: str) {})\n}\n", true);
    let handle = vm.cancel_handle();
    let os = w.os.clone();
    let canceller = std::thread::spawn(move || {
        let began = Instant::now();
        while os.sleeps() == 0 {
            assert!(began.elapsed() < PATIENCE, "the driver never slept");
            std::thread::yield_now();
        }
        while !handle.cancel() {
            std::thread::yield_now();
        }
    });
    let began = Instant::now();
    let err = run(&mut vm).unwrap_err();
    canceller.join().unwrap();
    assert!(matches!(err, colibri::Error::Cancelled { .. }), "{err}");
    assert!(began.elapsed() < Duration::from_secs(15));
}

#[test]
fn under_watch_a_window_with_nothing_to_run_still_looks_at_the_files() {
    // A program that only reacts to its window has no coroutine: `step` says `Done`. Under
    // `--watch` the files are looked at in `step` (the hook), so a window that stays open must
    // step again within the watch interval, not sleep until its next event: an edit would wait for
    // the user to touch the window. The hook closes the window at its fifth look; a driver that
    // slept until an event would give up after its patience instead.
    let (mut vm, w) = world("fn main() {\n    open_window(fn(k: str) {})\n}\n", true);
    vm.run_main().unwrap();
    let proxy = w.os.proxy();
    let mut looks = 0;
    vm.run_event_loop_watching(0.001, 0.01, |_| {
        looks += 1;
        if looks == 5 {
            proxy.send(Event::Quit);
        }
        Ok(())
    })
    .unwrap();
    assert!(looks >= 5, "{looks} looks");
}

#[test]
fn a_driver_that_panics_leaves_the_loop_free_for_the_host_that_goes_on() {
    // A bug in a binding: its driver panics. A host that catches the panic and goes on with the
    // `Vm` can have the loop taken again (it is not left `Running`).
    let mut vm = colibri::Vm::builder().build();
    let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
    vm.register_fn("take", move |cx: &mut colibri::Ctx| -> String {
        let panics = first.swap(false, std::sync::atomic::Ordering::SeqCst);
        match cx.take_main_loop(move |_| {
            assert!(!panics, "the binding's driver failed");
            Ok(())
        }) {
            Ok(()) => "taken".to_string(),
            Err(e) => e.to_string(),
        }
    })
    .unwrap();
    vm.load_source(
        "app.colibri",
        "fn main() {\n    take()\n}\n\nfn again() -> str {\n    return take()\n}\n",
    )
    .unwrap();
    vm.run_main().unwrap();
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| vm.run_event_loop()));
    assert!(caught.is_err(), "the driver panicked");
    let again = vm.get_fn::<(), String>("again").unwrap();
    assert_eq!(again.call(&mut vm, ()).unwrap(), "taken");
    vm.run_event_loop().unwrap();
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
            // The same for a driver of the process's main thread: an isolate says that it is
            // one, whether or not its host told it which thread is the main one.
            vm.register_fn("try_take_on_main", |cx: &mut colibri::Ctx| -> String {
                match cx.take_main_thread_loop(|_| Ok(())) {
                    Ok(()) => "taken".to_string(),
                    Err(e) => e.to_string(),
                }
            })
            .unwrap();
        })
        .build();
    vm.register_fn("try_take", || -> String { "main".to_string() })
        .unwrap();
    vm.register_fn("try_take_on_main", || -> String { "main".to_string() })
        .unwrap();
    vm.load_source(
        "app.colibri",
        "fn main() {\n    print(task.run(fn() => try_take()).join().expect(\"joins\"))\n    print(task.run(fn() => try_take_on_main()).join().expect(\"joins\"))\n}\n",
    )
    .unwrap();
    run(&mut vm).unwrap();
    let refused = "the main loop belongs to the main thread, not to a thread task's isolate\n";
    assert_eq!(out.text(), refused.repeat(2));
}

/// The script's key handler, kept in the `Vm`'s state: the driver on another thread reaches it
/// through a request to the `Vm`'s thread.
struct Handler(colibri::Callback<(String,), ()>);

/// A thread that stands for the process's main thread: it serves the jobs the `Vm` sends it.
fn pretend_main(vm: &mut colibri::Vm) -> (colibri::MainThread, std::thread::JoinHandle<()>) {
    let (handle, work) = colibri::main_thread();
    vm.set_main_thread(handle.clone());
    let thread = std::thread::Builder::new()
        .name("pretend-main".to_string())
        .spawn(move || work.serve())
        .unwrap();
    (handle, thread)
}

/// `open_window_on_main(on_key)`: `take_main_thread_loop`, with the thread the driver ran on noted.
fn register_main_thread_window(
    vm: &mut colibri::Vm,
    os: &OsLoop,
    stay_open: bool,
    ran_on: &Arc<Mutex<Option<String>>>,
) {
    let os = os.clone();
    let ran_on = Arc::clone(ran_on);
    vm.register_fn(
        "open_window_on_main",
        move |cx: &mut colibri::Ctx, on_key: colibri::Callback<(String,), ()>| {
            cx.insert_state(Handler(on_key));
            let os = os.clone();
            let ran_on = Arc::clone(&ran_on);
            cx.take_main_thread_loop(move |remote| {
                *ran_on.lock().unwrap() =
                    Some(std::thread::current().name().unwrap_or("").to_string());
                os.run_remote(remote, stay_open, |remote, key| {
                    remote.try_with(move |ml| {
                        let handler = ml
                            .vm()
                            .state_mut::<Handler>()
                            .map(|h| h.0.clone())
                            .expect("the handler was kept");
                        handler.call(ml, (key,))
                    })
                })
            })
            .map_err(|e| e.to_string())
        },
    )
    .unwrap();
}

const MAIN_THREAD_PROGRAM: &str = r#"
fn ticker() {
    for i in 1..=3 {
        wait(0.05)
        print("tick {i}")
        if i == 1 {
            key_later("a")
        }
    }
    close_window()
}

fn main() {
    go ticker()
    open_window_on_main(fn(k: str) { print("key {k}") })
    print("main is over")
}
"#;

#[test]
fn a_driver_for_the_main_thread_runs_there_while_the_program_runs_on_its_own() {
    let ran_on = Arc::new(Mutex::new(None));
    let (mut vm, w) = world_with(MAIN_THREAD_PROGRAM, true, |vm, os| {
        register_main_thread_window(vm, os, true, &ran_on);
    });
    let (handle, thread) = pretend_main(&mut vm);
    run(&mut vm).unwrap();
    handle.stop();
    thread.join().unwrap();
    // The driver ran on the thread that serves the main thread's jobs, not on the `Vm`'s.
    assert_eq!(ran_on.lock().unwrap().as_deref(), Some("pretend-main"));
    // And the program's coroutines, timers and callbacks went on, in the order of their events.
    assert_eq!(
        w.out.text(),
        "main is over\ntick 1\nkey a\ntick 2\ntick 3\n"
    );
    assert!(w.os.turns() < 30, "{} turns", w.os.turns());
}

#[test]
fn a_driver_for_the_main_thread_needs_a_main_thread() {
    let (mut vm, w) = world_with(
        "fn main() {\n    print(open_window_on_main(fn(k: str) {}))\n}\n",
        true,
        |vm, os| register_main_thread_window(vm, os, true, &Arc::default()),
    );
    // (No `set_main_thread`: an embedder that did not say.)
    run(&mut vm).unwrap();
    assert!(
        w.out
            .text()
            .contains("does not know which thread is the process's main one"),
        "{}",
        w.out.text()
    );
}

#[test]
fn a_panic_the_program_has_ends_the_run_with_that_error_under_a_main_thread_driver() {
    let (mut vm, w) = world_with(
        r#"
fn boom() {
    wait(0.02)
    let xs = [1]
    print(xs[3])
}

fn main() {
    go boom()
    open_window_on_main(fn(k: str) {})
}
"#,
        true,
        |vm, os| register_main_thread_window(vm, os, true, &Arc::default()),
    );
    let (handle, thread) = pretend_main(&mut vm);
    let err = run(&mut vm).unwrap_err();
    handle.stop();
    thread.join().unwrap();
    assert!(
        matches!(&err, colibri::Error::Panic { message, .. } if message.contains("out of bounds")),
        "{err}"
    );
    drop(w);
}

#[test]
fn a_callback_that_panics_ends_the_run_with_its_error_under_a_main_thread_driver() {
    let (mut vm, w) = world_with(
        r#"
fn main() {
    open_window_on_main(fn(k: str) {
        let xs = [1]
        print(xs[8])
    })
    key_later("x")
}
"#,
        true,
        |vm, os| register_main_thread_window(vm, os, true, &Arc::default()),
    );
    let (handle, thread) = pretend_main(&mut vm);
    let err = run(&mut vm).unwrap_err();
    handle.stop();
    thread.join().unwrap();
    assert!(matches!(err, colibri::Error::Panic { .. }), "{err}");
    drop(w);
}

#[test]
fn a_cancel_ends_a_main_thread_driver_and_the_run() {
    let (mut vm, w) = world_with(
        r#"
fn waiter() {
    held()
}

fn main() {
    go waiter()
    open_window_on_main(fn(k: str) {})
}
"#,
        true,
        |vm, os| register_main_thread_window(vm, os, true, &Arc::default()),
    );
    let (handle, thread) = pretend_main(&mut vm);
    let cancel = vm.cancel_handle();
    let os = w.os.clone();
    let canceller = std::thread::spawn(move || {
        let began = Instant::now();
        while os.sleeps() == 0 {
            assert!(began.elapsed() < PATIENCE);
            std::thread::yield_now();
        }
        while !cancel.cancel() {
            std::thread::yield_now();
        }
    });
    let began = Instant::now();
    let err = run(&mut vm).unwrap_err();
    canceller.join().unwrap();
    handle.stop();
    thread.join().unwrap();
    assert!(matches!(err, colibri::Error::Cancelled { .. }), "{err}");
    assert!(began.elapsed() < Duration::from_secs(15));
}

#[test]
fn a_main_thread_driver_that_panics_is_an_error_of_the_run() {
    let (mut vm, _w) = world_with("fn main() {\n    boom_window()\n}\n", true, |vm, _| {
        vm.register_fn("boom_window", |cx: &mut colibri::Ctx| {
            cx.take_main_thread_loop(|_| panic!("the window system failed"))
                .map_err(|e| e.to_string())
        })
        .unwrap();
    });
    let (handle, thread) = pretend_main(&mut vm);
    let err = run(&mut vm).unwrap_err();
    handle.stop();
    thread.join().unwrap();
    assert!(
        err.to_string().contains("the window system failed"),
        "{err}"
    );
}

#[test]
fn the_error_of_a_main_thread_driver_is_the_error_of_the_run() {
    // A window system that cannot start: the driver says why, and the run ends with that.
    let (mut vm, _w) = world_with("fn main() {\n    no_display()\n}\n", true, |vm, _| {
        vm.register_fn("no_display", |cx: &mut colibri::Ctx| {
            cx.take_main_thread_loop(|_| {
                Err(colibri::Error::Internal(
                    "cannot open a display".to_string(),
                ))
            })
            .map_err(|e| e.to_string())
        })
        .unwrap();
    });
    let (handle, thread) = pretend_main(&mut vm);
    let err = run(&mut vm).unwrap_err();
    handle.stop();
    thread.join().unwrap();
    assert!(err.to_string().contains("cannot open a display"), "{err}");
}

#[test]
fn the_waker_is_gone_when_the_driver_returns() {
    let out = Out::default();
    let mut vm = colibri::Vm::builder()
        .stdout_shared(Box::new(out.clone()))
        .build();
    vm.register_fn("slow", |cx: &mut colibri::Ctx| -> i64 {
        cx.run_async(|| 5)
    })
    .unwrap();
    vm.load_source("app.colibri", "fn main() {\n    print(slow())\n}\n")
        .unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    vm.run_main_loop(move |ml| {
        ml.set_waker(colibri::LoopWaker::new(move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        Ok(())
    })
    .unwrap();
    // The driver is over. What the program does now, on the normal loop, wakes nobody.
    vm.run_main().unwrap();
    vm.run_event_loop().unwrap();
    assert_eq!(out.text(), "5\n");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}
