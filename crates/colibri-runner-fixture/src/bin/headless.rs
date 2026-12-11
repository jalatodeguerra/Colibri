//! A project runner whose one binding owns the main thread's event loop, with a headless stand-in
//! for the window system (a queue and a condvar: `colibri-runtime`'s `tests/support/headless.rs`).
//! The tests of the main-loop hook run programs in it with `run`, `run --watch` and, as a built
//! executable, `build --runner`.
//!
//! The script's side, `import headless`:
//!
//! - `run(stay_open, on_key)` takes the loop (the binding's `App.run`); `on_key` gets each key.
//! - `run_on_main(stay_open, on_key)` is `run` for a driver that must be on the process's main thread
//!   (macOS); `driver_thread()` and `thread_name()` say where the driver and the caller ran.
//! - `quit()` closes the "window"; `key_later(text, ms)` sends a key from another thread.
//! - `turns()`, `sleeps()`, `wakes()` count what the loop did.
//! - `hold()` blocks the calling thread (in a thread task) until `release()`.

use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Duration;

use colibri_lang::bindings::Binding;
use colibri_runtime as colibri;

#[path = "../../../colibri-runtime/tests/support/headless.rs"]
mod headless;

use headless::{Event, OsLoop};

fn os() -> &'static OsLoop {
    static LOOP: OnceLock<OsLoop> = OnceLock::new();
    LOOP.get_or_init(|| OsLoop::new().with_patience(Duration::from_secs(60)))
}

static DRIVER_THREAD: Mutex<String> = Mutex::new(String::new());

static RELEASED: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

/// The script's key handler. It is state of the `Vm`, not a capture of the driver, so that the
/// driver keeps working after `colibri run --watch` restarts the program (the old callback is
/// stale; the new `main` calls `run` again, which finds the loop running and replaces the handler).
struct Handler(colibri::Callback<(String,), ()>);

#[colibri::module]
fn headless(m: &mut colibri::Module<'_>) -> Result<(), colibri::Error> {
    m.register_fn(
        "run",
        |cx: &mut colibri::Ctx, stay_open: bool, on_key: colibri::Callback<(String,), ()>| {
            cx.insert_state(Handler(on_key));
            match cx.take_main_loop(move |ml| {
                os().run(ml, stay_open, |ml, key| {
                    let Some(handler) = ml.vm().state_mut::<Handler>().map(|h| h.0.clone()) else {
                        return Ok(());
                    };
                    handler.call(ml, (key,))
                })
            }) {
                // A restart under `--watch`: the driver is running, and the new handler is in.
                Ok(()) | Err(colibri::MainLoopError::Running) => {}
                Err(e) => cx.raise(e.to_string()),
            }
        },
    )?;
    m.register_fn(
        "run_on_main",
        |cx: &mut colibri::Ctx, stay_open: bool, on_key: colibri::Callback<(String,), ()>| {
            cx.insert_state(Handler(on_key));
            match cx.take_main_thread_loop(move |remote| {
                *DRIVER_THREAD.lock().unwrap() =
                    std::thread::current().name().unwrap_or("").to_string();
                os().run_remote(remote, stay_open, |remote, key| {
                    remote.try_with(move |ml| {
                        let Some(handler) = ml.vm().state_mut::<Handler>().map(|h| h.0.clone())
                        else {
                            return Ok(());
                        };
                        handler.call(ml, (key,))
                    })
                })
            }) {
                Ok(()) | Err(colibri::MainLoopError::Running) => {}
                Err(e) => cx.raise(e.to_string()),
            }
        },
    )?;
    m.register_fn("driver_thread", || DRIVER_THREAD.lock().unwrap().clone())?;
    m.register_fn("thread_name", || {
        std::thread::current().name().unwrap_or("").to_string()
    })?;
    m.register_fn("quit", || os().proxy().send(Event::Quit))?;
    m.register_fn("key_later", |text: String, ms: i64| {
        let proxy = os().proxy();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(ms.max(0) as u64));
            proxy.send(Event::Key(text));
        });
    })?;
    m.register_fn("turns", || os().turns() as i64)?;
    m.register_fn("sleeps", || os().sleeps() as i64)?;
    m.register_fn("wakes", || os().wakes() as i64)?;
    m.register_fn("hold", || -> i64 {
        let (lock, cvar) = &RELEASED;
        let mut released = lock.lock().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while !*released {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return -1;
            }
            released = cvar.wait_timeout(released, left).unwrap().0;
        }
        42
    })?;
    m.register_fn("release", || {
        let (lock, cvar) = &RELEASED;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    })?;
    Ok(())
}

static BINDINGS: &[Binding] = &[Binding {
    name: "headless",
    register: __colibri_binding::register,
}];

/// What `colibri build --runner` looks for: the hash of the manifest line
/// `headless = { binding = "colibri-headless", version = "0.1" }`. (The test
/// `the_headless_marker_is_the_one_of_its_package` says the value if it is out of date.)
#[used]
static BINDINGS_MARKER: [u8; 35] = *b"\x01colibri-bindings=9beeea645a7441a6\x02";

fn main() -> std::process::ExitCode {
    std::hint::black_box(&BINDINGS_MARKER);
    colibri_lang::runner_main(BINDINGS)
}
