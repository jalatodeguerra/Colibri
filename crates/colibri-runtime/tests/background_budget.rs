//! The program's budget of background operations (`VmBuilder::max_background_operations`,
//! ARCHITECTURE §22): one budget for the main `Vm` and every task isolate, an operation past it
//! refused at once with a panic that names the limit, and a slot that comes back when the
//! operation ends.
//!
//! No test waits on a clock. The operations that are held back block on a gate the program opens
//! (a wait nobody answers ends after half a minute and fails the test), and the program polls
//! `bg_started()` for the moment its operations hold their slots.

use std::io::Write;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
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

/// A gate that background operations wait at until the program opens it.
#[derive(Clone, Default)]
struct Gate {
    open: Arc<(Mutex<bool>, Condvar)>,
    started: Arc<AtomicI64>,
}

impl Gate {
    /// `bg_wait()`: a background operation that holds its slot until the gate opens (1), or
    /// gives up after half a minute (-1). `bg_started()`: how many have begun to wait.
    /// `bg_open()`, on the main `Vm` only: opens the gate for good.
    fn register(&self, vm: &mut colibri::Vm, main: bool) {
        let gate = self.clone();
        vm.register_fn("bg_wait", move |cx: &mut colibri::Ctx| -> i64 {
            let gate = gate.clone();
            cx.run_async(move || {
                gate.started.fetch_add(1, Ordering::SeqCst);
                let (lock, cv) = &*gate.open;
                let guard = lock.lock().unwrap();
                let (guard, _) = cv
                    .wait_timeout_while(guard, Duration::from_secs(30), |open| !*open)
                    .unwrap();
                if *guard { 1 } else { -1 }
            })
        })
        .unwrap();
        let gate = self.clone();
        vm.register_fn("bg_started", move || gate.started.load(Ordering::SeqCst))
            .unwrap();
        if main {
            let gate = self.clone();
            vm.register_fn("bg_open", move || {
                let (lock, cv) = &*gate.open;
                *lock.lock().unwrap() = true;
                cv.notify_all();
            })
            .unwrap();
        }
    }
}

/// Runs `source` with a budget of `limit` operations and `workers` task threads.
fn run(limit: usize, workers: usize, source: &str) -> String {
    let source = source.to_string();
    within_a_minute(move || {
        let out = Out::default();
        let gate = Gate::default();
        let setup = gate.clone();
        let mut vm = colibri::Vm::builder()
            .worker_threads(workers)
            .max_background_operations(limit)
            .stdout_shared(Box::new(out.clone()))
            .worker_setup(move |vm| setup.register(vm, false))
            .build();
        gate.register(&mut vm, true);
        vm.load_source("budget.colibri", &source).unwrap();
        vm.run_main().unwrap();
        vm.run_event_loop().unwrap();
        out.text()
    })
}

#[test]
fn the_limit_on_background_operations_is_a_panic_that_names_it() {
    let text = run(
        3,
        1,
        r#"
fn hold() -> int => bg_wait()
fn probe() -> int => bg_wait()
fn main() {
    let a = go hold()
    let b = go hold()
    let c = go hold()
    while bg_started() < 3 {
        wait(0.001)
    }
    let d = go probe()
    match d.join_result() {
        ok(_) => print("not refused"),
        err(e) => print("refused: {e.message()}"),
    }
    bg_open()
    print("held {a.join() + b.join() + c.join()}")
    print("later {bg_wait()}")
}
"#,
    );
    let mut lines = text.lines();
    let refused = lines.next().unwrap_or("");
    assert!(
        refused.starts_with("refused: ") && refused.contains("3 background operations"),
        "{text}"
    );
    assert_eq!(lines.collect::<Vec<_>>(), ["held 3", "later 1"], "{text}");
}

#[test]
fn task_isolates_share_the_limit() {
    let text = run(
        2,
        2,
        r#"
fn probe() -> int => bg_wait()
fn main() {
    let a = task.run(fn() => bg_wait())
    let b = task.run(fn() => bg_wait())
    while bg_started() < 2 {
        wait(0.001)
    }
    let p = go probe()
    match p.join_result() {
        ok(_) => print("not refused"),
        err(e) => print("main refused: {e.message()}"),
    }
    bg_open()
    print("tasks {a.join().expect("a") + b.join().expect("b")}")
}
"#,
    );
    let mut lines = text.lines();
    let refused = lines.next().unwrap_or("");
    assert!(
        refused.starts_with("main refused: ") && refused.contains("2 background operations"),
        "{text}"
    );
    assert_eq!(lines.collect::<Vec<_>>(), ["tasks 2"], "{text}");
}
