//! A fake clock and host objects that own threads: `wait` jumps the fake clock whenever the
//! program is not waiting on external work, whether or not such an object is alive.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use colibri::{Ctx, HostType, TypeBuilder};
use colibri_runtime as colibri;

/// A clock that moves only when it is told to sleep.
struct Fake(Rc<Cell<f64>>);

impl colibri::Clock for Fake {
    fn now(&mut self) -> f64 {
        self.0.get()
    }
    fn sleep(&mut self, s: f64) {
        self.0.set(self.0.get() + s);
    }
}

/// Owns a thread that runs until the object is dropped, as a task runner does.
struct Runner {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Runner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl HostType for Runner {
    const NAME: &'static str = "Runner";
    fn describe(d: &mut TypeBuilder<'_, Self>) {
        d.static_fn("start", [], || {
            let stop = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&stop);
            let thread = std::thread::spawn(move || {
                while !flag.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
            Runner {
                stop,
                thread: Some(thread),
            }
        });
        // Waits for an event from the thread that nothing in the test ever sends: a wait that
        // is not work of the program (a poller registration).
        d.method("next_event", [], |cx: &mut Ctx, this: &Runner| {
            let stop = Arc::clone(&this.stop);
            cx.run_async_background(move || {
                while !stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            })
        });
    }
}

fn run(source: &str) -> (f64, Duration, String) {
    let time = Rc::new(Cell::new(0.0));
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(out.clone()))
        .clock(Fake(Rc::clone(&time)))
        .build();
    vm.register_type::<Runner>().unwrap();
    vm.load_source("a.colibri", source).unwrap();
    let began = Instant::now();
    vm.run_main().unwrap();
    let real = began.elapsed();
    drop(vm);
    (time.get(), real, out.contents())
}

/// The case of the issue: a host object that owns a thread exists, nothing waits on it.
#[test]
fn a_live_host_object_with_a_thread_does_not_make_wait_take_real_time() {
    let (fake, real, _) = run("fn main() {\n    let r = Runner.start()\n    wait(5.0)\n}\n");
    assert!((fake - 5.0).abs() < 1e-6, "fake time {fake}");
    assert!(real < Duration::from_secs(2), "took {real:?}");
}

/// A coroutine parked on the object's background wait (the thread's event that never comes) is
/// not work the program waits for, so the fake clock still jumps.
#[test]
fn a_background_wait_on_a_host_object_does_not_make_wait_take_real_time() {
    let (fake, real, out) = run(
        "fn watch(r: Runner) {\n    r.next_event()\n}\nfn main() {\n    let r = Runner.start()\n    let w = go watch(r)\n    wait(5.0)\n    print(\"waited\")\n    w.cancel()\n}\n",
    );
    assert_eq!(out, "waited\n");
    assert!((fake - 5.0).abs() < 1e-6, "fake time {fake}");
    assert!(real < Duration::from_secs(2), "took {real:?}");
}
