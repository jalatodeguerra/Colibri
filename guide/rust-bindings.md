# Rust bindings: building and running

A package can call Rust crates. It names them in `[rust-dependencies]` of its `colibri.toml`, one
key for each crate:

```toml
[rust-dependencies]
native = { path = "native/" }
```

## Writing a binding crate

A binding is a Rust crate that depends on `colibri-runtime` (and builds on its own, once cargo knows
where that is: see [Building the crate on its own](#building-the-crate-on-its-own)). It marks the Rust functions
and types it offers with `#[colibri::export]` and gathers them in one `#[colibri::module]`
function at the crate root. (The same attributes expose Rust to a program that [embeds
Colibri](embedding.md#exporting-rust-types) itself; this page is about the package side.)

```toml
[package]
name = "native"
edition = "2024"

[dependencies]
colibri-runtime = { version = "0.1", default-features = false }
```

```rust
use colibri_runtime as colibri;

/// How many characters the text has. (A real binding would call a crate here.)
#[colibri::export]
pub fn display_width(text: &str) -> i64 {
    text.chars().count() as i64
}

/// Text padded on the right; wider text is an error, which the script sees as an `err`.
#[colibri::export]
pub fn pad(text: &str, width: i64) -> Result<String, String> {
    let have = text.chars().count() as i64;
    if have > width {
        return Err(format!("`{text}` is wider than {width}"));
    }
    Ok(format!("{text}{}", " ".repeat((width - have) as usize)))
}

/// A class: the script holds a reference, and the Rust value stays on the Rust side.
#[colibri::export]
pub struct Table {
    rows: Vec<String>,
}

#[colibri::export]
impl Table {
    pub fn new() -> Table {
        Table { rows: Vec::new() }
    }

    pub fn add(&mut self, row: String) -> i64 {
        self.rows.push(row);
        self.rows.len() as i64
    }
}

#[colibri::module]
fn native(m: &mut colibri::Module<'_>) -> Result<(), colibri::Error> {
    m.add_class::<Table>()?;
    m.add_fn(display_width::export)?;
    m.add_fn(pad::export)?;
    Ok(())
}

// (This `main` only lets the page's sample compile as a program; a binding crate has none.)
fn main() {}
```

The package names the crate under `[rust-dependencies]` (`native = { path = "native/" }` as above);
the key is what `import` uses, and `colibri bindings` writes its interface to `native.cbi`. Then
the script uses it like any module (this sample is not run by the guide's tests, since the module
comes from the Rust crate):

```text
import native

fn main() {
    let t = native.Table.new()
    t.add("first")
    print(native.display_width("héllo")) // 5
    print(native.pad("ab", 4) or "too wide")
}
```

Parameters and results are the types that cross into Colibri: numbers, `bool`, `String` and `&str`,
`Vec<T>` (a list), `Option<T>`, `Result<T, E>` for any `E` that can be displayed (an `err` in
Colibri), tuples, and exported types. A Rust function that panics gives the script a Colibri panic that names it, not a crash. A struct marked `#[colibri::export(value)]` crosses by value and becomes a
Colibri `struct`. [`examples/bindings`](../examples/bindings) is a complete package, with a Rust
crate wrapping two others.

A function that a package's `@realtime` code may call is marked `#[colibri::export(realtime)]`, and a
method of a class `#[colibri(realtime)]`; `colibri bindings` then writes `@realtime` in the
interface, and a function whose parameters or result `@realtime` code could not pass or take (a
`String`, a `Vec`, an `Option`, a fresh object) does not compile. See [Rust functions for
`@realtime` code](embedding.md#rust-functions-for-realtime-code).

Such a package needs a project runner: the `colibri` you installed plus your binding crates,
built by cargo once and kept in a cache. You do not call the runner yourself. A runner has no
[native tier](tools.md#the-native-tier---native): the package runs in the interpreter, with
`colibri run` as in the program `colibri build` makes.

## Crates that bring a window or a dialog

A binding that opens windows or dialogs depends on a GUI stack, and two of them can ask for the same
native library. For a window made with `tao` 0.38 and a folder dialog from `rfd`, use `rfd` 0.18 or
later: 0.15 to 0.17 with the `gtk3` feature clash with the GTK that `tao` 0.38 uses (both declare
`links = "gtk-3"`, which cargo allows once). Cargo says so when it resolves the crate, so it shows
at `cargo check` and not only in the runner.

## Waiting without blocking other coroutines

A host function that waits for something (the next event of a window, a message from a socket, a
subprocess) must not just block: the whole program, every other coroutine included, would stand
still. Give the waiting to `Ctx::run_async`. It runs a closure on a background thread and returns
what the closure returns; meanwhile the calling coroutine is suspended, and the others (and the
event loop, when the caller is `main`) keep running. It is also better than polling, because the
program sleeps until the thread has the answer.

A function takes `cx: &mut colibri::Ctx` (after the receiver, for a method) to get it. The closure
must be `Send + 'static` and must not touch a Colibri value or the `Vm`, so move into it what it
needs (a clone of an `Arc`, a channel) and not a borrow of `self`. Take `&self`, not `&mut self`,
in a method that waits: other coroutines may call methods of the same object while this one waits,
and a `&mut self` borrow held for the whole wait would make those calls fail. This binding offers a
queue of events: `next` waits for the following one and `send` puts one in.

```rust
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use colibri_runtime as colibri;

#[colibri::export]
pub struct Events {
    tx: Sender<String>,
    rx: Arc<Mutex<Receiver<String>>>,
}

#[colibri::export]
impl Events {
    pub fn new() -> Events {
        let (tx, rx) = channel();
        Events { tx, rx: Arc::new(Mutex::new(rx)) }
    }

    pub fn send(&self, event: String) {
        let _ = self.tx.send(event);
    }

    /// Waits for the next event; `none` if the queue can never deliver one again.
    pub fn next(&self, cx: &mut colibri::Ctx) -> Option<String> {
        let rx = Arc::clone(&self.rx);
        cx.run_async(move || rx.lock().ok()?.recv().ok())
    }
}

#[colibri::module]
fn events(m: &mut colibri::Module<'_>) -> Result<(), colibri::Error> {
    m.add_class::<Events>()?;
    Ok(())
}

// What the guide's tests do to show it: register the module the way the project runner does and
// run a script. The script's `main` goes on while the coroutine waits.
fn main() -> Result<(), colibri::Error> {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    __colibri_binding::register(&mut vm, "events")?;
    vm.load_source(
        "main.colibri",
        r#"
import events

fn waiter(e: events.Events) {
    print("waiting")
    print(e.next())
}

fn main() {
    let e = events.Events.new()
    go waiter(e)
    print("main goes on")
    e.send("hello")
}
"#,
    )?;
    vm.run_main()?;
    vm.run_event_loop()?;
    assert_eq!(out.contents(), "waiting\nmain goes on\nsome(\"hello\")\n");
    Ok(())
}
```

`Ctx::run_async_cancellable` is the same for work that can stop early: the closure is given a
token that is cancelled when the waiting coroutine is, so a thread that holds a child process or a
socket can end it instead of waiting for nothing. The call blocks the thread, as a plain wait
would, where nothing else could run anyway (inside a `Drop` hook or a callback; `cx.can_suspend()`
says which). A panic in the closure becomes a Colibri panic of the caller.

A coroutine that waits in `run_async` is a coroutine that has not finished, so after `main` returns
the run lasts until the work does, as it does for any other wait. A program that wants to end
meanwhile `cancel()`s the coroutine (or ends with `os.exit`): the coroutine ends at once, its
Rust frames unwind, and the result of the work is discarded. A plain `run_async` cannot stop the
thread, which finishes in the background without holding up the program or the `Vm`; use
`run_async_cancellable` when the work can notice the token and stop (kill the child, close the
socket). A thread task that blocks in a host function is waited for at the end of the program
([tasks](tasks.md)), so put a wait of that kind in a coroutine. At most 1,024 such
operations run at once by default.

Some waits are not work the program needs: a native folder dialog that the user may never close, a
connection that waits for the next event. `Ctx::run_async_background` is `run_async` for those. A
coroutine blocked in it does not keep the program alive: when `main` has returned and every other
coroutine has finished (or waits like this one), the run ends, the coroutine is cancelled (its
Rust frames unwind) and the thread of the closure is abandoned, as for a cancelled `run_async`. In
every other way it is `run_async`: the other coroutines run meanwhile, a cancel works the same, and a
`main` that joins the coroutine, or waits in the call itself, still waits for the work, since the run
is not over while `main` runs. Once `main` has returned, a coroutine that joins it does not keep the
program alive either: when nothing else is left, both are cancelled, and the code after the `join`
does not run. It is opt-in; a plain `run_async` is waited for
as described above. It does not help a thread task, which is waited for at the end of the program
either way. A wait whose result arrives on its own can use the other way instead: a `StrChannel`
that the host feeds (a thread sends into it) and a Colibri coroutine that receives from it. A
coroutine that only receives from such a channel does not keep the program alive either, and
nothing needs to be cancelled or abandoned.

## A window system that owns the main thread

Some Rust crates must run their event loop on the main thread, and sleep in it: a window system
(`winit` and `tao` refuse any other thread on macOS), a game loop, an audio host. `Ctx::run_async`
cannot help (it moves the work to another thread), and a function that simply blocks in that loop
would freeze every coroutine, timer, thread task and socket of the program. So the binding takes
the loop over, and `colibri` runs the program from inside it. A host function calls
`Ctx::take_main_loop` with a *driver*, and returns at once:

- When the program would sleep in its event loop (`colibri run` after `main` and the top-level
  statements, `colibri run --watch`, a program made by `colibri build`, an embedder's
  `Vm::run_event_loop`), the `Vm` calls the driver on the same thread instead, with a `MainLoop`.
- The driver runs the window system's loop. On every turn of it (an event, a timeout, a wake) it
  calls `main_loop.step()`, which does what a turn of the normal event loop does: it ends with the
  error of a cancel, reloads the program under `--watch`, ticks the scheduler with the time that
  has passed, and returns `Step::Wait(timeout)`: how long the window system may sleep (`None`:
  until it is woken). `Step::Done(timeout)` says that no coroutine has anything left to do; a
  headless driver returns, and a window that stays open goes on and sleeps for at most `timeout`
  (`None` except under `--watch`, where `step` is also where an edit is seen).
- The driver gives the `MainLoop` a `LoopWaker` with `set_waker`. The runtime calls it, from
  whichever thread has news, whenever work becomes due before the timeout it gave: a background
  operation ended (`run_async`), a socket became ready, a thread task sent on a channel or
  finished, a signal arrived, a cancel was requested. It is a closure that wakes the window
  system's loop (for winit, `EventLoopProxy::send_event`), so that the loop sleeps until
  something happens and is never polled. A wake is only a reason to look: it may come when there
  is nothing to do, and while the loop is awake, so the loop keeps it pending (an event queue
  does) and calls `step` when it gets to it. It may run on any thread, the driver's own included
  (inside a `step`), so it must not block, panic or take a lock the driver holds while it steps.
- A window event that must reach the script calls a `Callback` with the `MainLoop` as its caller:
  `on_key.call(main_loop, (key,))`. Call `step` again after it, since the script may have started
  a coroutine or a timer.
- What ends the run is an `Err` that the driver returns (`?` on `step` and on the callbacks): a
  panic of a coroutine or of a callback (`os.exit` too), an exhausted budget, a cancel. The `Vm`
  reports it as for the normal loop, with the same exit code. When the driver returns `Ok` the run
  is over: the coroutines still alive are cancelled at the shutdown, as when the loop ends with
  coroutines that wait for something nobody will send.

This is a binding with a stand-in for the window system, a queue of events and a condvar to sleep
on, which is all a test needs (the real thing is the same shape: `winit`'s `about_to_wait` calls
`step`, its `user_event` is the wake, and `set_control_flow(WaitUntil(..))` is the sleep). The
script's `ticker` keeps printing while the "window" is open, and `window.close()` is the user
closing it:

```rust
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use colibri_runtime as colibri;

enum Event {
    Wake,
    Key(String),
    Close,
}

/// The window system: events from any thread, and a loop that sleeps until one arrives.
#[derive(Clone, Default)]
struct Os(Arc<(Mutex<VecDeque<Event>>, Condvar)>);

impl Os {
    fn send(&self, event: Event) {
        self.0.0.lock().unwrap().push_back(event);
        self.0.1.notify_one();
    }

    /// Sleeps for at most `timeout` (`None`: until an event), and takes what has come.
    fn wait(&self, timeout: Option<Duration>) -> Vec<Event> {
        let limit = Instant::now() + timeout.unwrap_or(Duration::from_secs(60));
        let mut queue = self.0.0.lock().unwrap();
        while queue.is_empty() {
            let left = limit.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            queue = self.0.1.wait_timeout(queue, left).unwrap().0;
        }
        queue.drain(..).collect()
    }
}

/// The driver: the window system's loop, with the program's scheduler stepped from it.
fn drive(
    os: Os,
    on_key: colibri::Callback<(String,), ()>,
    main_loop: &mut colibri::MainLoop<'_>,
) -> Result<(), colibri::Error> {
    let waker = os.clone();
    main_loop.set_waker(colibri::LoopWaker::new(move || waker.send(Event::Wake)));
    loop {
        let timeout = match main_loop.step()? {
            colibri::Step::Wait(timeout) => timeout,
            // The window stays open with nothing to run: sleep until an event (or, under
            // `--watch`, until it is time to look at the files again).
            colibri::Step::Done(timeout) => timeout,
        };
        for event in os.wait(timeout) {
            match event {
                Event::Wake => {}
                Event::Key(key) => on_key.call(main_loop, (key,))?,
                Event::Close => return Ok(()),
            }
        }
    }
}

#[colibri::module]
fn window(m: &mut colibri::Module<'_>) -> Result<(), colibri::Error> {
    let os = Os::default();
    // `window.run(on_key)`: the window's loop starts when the program would sleep.
    let taking = os.clone();
    m.register_fn(
        "run",
        move |cx: &mut colibri::Ctx, on_key: colibri::Callback<(String,), ()>| {
            let os = taking.clone();
            cx.take_main_loop(move |main_loop| drive(os, on_key, main_loop))
                .map_err(|e| e.to_string())
        },
    )?;
    let pressing = os.clone();
    m.register_fn("press", move |key: String| pressing.send(Event::Key(key)))?;
    m.register_fn("close", move || os.send(Event::Close))?;
    Ok(())
}

fn main() -> Result<(), colibri::Error> {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    __colibri_binding::register(&mut vm, "window")?;
    vm.load_source(
        "main.colibri",
        r#"
import window

fn ticker() {
    for i in 1..=3 {
        wait(0.1)
        print("tick {i}")
        if i == 1 {
            window.press("a")
        }
    }
    window.close()
}

fn main() {
    go ticker()
    window.run(fn(key: str) { print("key {key}") })
    print("main is over")
}
"#,
    )?;
    vm.run_main()?;
    // `colibri run` does this after `main`: the program's loop is the window's.
    vm.run_event_loop()?;
    assert_eq!(out.contents(), "main is over\ntick 1\nkey a\ntick 2\ntick 3\n");
    Ok(())
}
```

`window.run` returns when it has taken the loop; the loop starts when `main` has returned, so
code after `run` in `main` runs before the window opens. A binding that wants code to run when the
window closes takes a second callback and calls it from the driver before it returns. A second
`run` while a driver waits to start is an error (`MainLoopError::Taken`), and a thread task has no
main thread to give (`NotMain`).

Under `colibri run --watch` the driver stays when the program is reloaded: a patch changes the
function bodies the driver calls into, and a restart runs `main` again, whose `window.run` finds
the loop running (`MainLoopError::Running`). The binding then replaces what the old program gave
it. A `Callback` is only good for the program that made it, so a binding that keeps one for a driver
that may outlive a restart puts it in the `Vm`'s state (`cx.insert_state`) and has the driver
read it from there (`main_loop.vm().state_mut::<..>()`) on each event. The reload itself happens
in `step`, between two ticks, as in the normal loop.

An embedder without a binding hands the thread over with `vm.run_main_loop(|main_loop| ..)`. A
driver that keeps its own time (a fixed frame rate) uses `main_loop.tick(dt)`,
`main_loop.next_wake(poll)` and `main_loop.coroutine_count()` instead of `step`, the pieces `step`
is made of (use one or the other: `step` measures the time since its own last call). The loop
ticks on the `Vm`'s clock, so a driver does not drive a `Vm` whose clock is a fake one: its
sleeps would be real. A coroutine that waits for a condition (`wait_until`) is looked at every
millisecond, as in the normal loop, so a program that has one wakes the window system a thousand
times a second; use `wait` or a signal where the program can.

### When the window system insists on the process's main thread

`colibri run` and a built program run the program on a thread of their own, with a big stack,
and keep the process's main thread free. A driver made with `take_main_loop` runs on the program's
thread. That is enough where a window system may run on any thread (Windows and Linux, where
`winit` asks for it with `with_any_thread(true)`), and not on macOS, where AppKit must be driven
from the main thread. For that, a host function calls `Ctx::take_main_thread_loop` with a
driver that is `Send`: it runs on the process's main thread, and gets a `RemoteLoop` instead of a
`MainLoop`. The `Vm` stays on its thread and answers the driver's requests: `remote.step()`
(one `step`), `remote.set_waker(..)`, and `remote.try_with(|main_loop| ..)` or
`remote.with(|main_loop| ..)` for anything else that needs the program, such as calling a script
callback. A closure of `with` runs on the program's thread, so it is `Send`; a `Callback` is not,
so a binding keeps it in the `Vm`'s state (`cx.insert_state`) and takes it out there
(`main_loop.vm().state_mut::<..>()`). An error that the program ends with (a panic, a cancel, a
budget) stays on the program's side and is the run's error as before; the driver sees `Failed` and
leaves its loop (`?` turns it into an `Error`, and the run reports the program's). The driver's
own error, such as a window system that cannot start, is the run's error too. A driver that panics
is an error of the run, not a crash of the process.

While the driver waits for a `RemoteLoop` call, the main thread runs nothing else, not even the
window system's own queue of work. So code on the program's thread, such as a host function that a
callback calls, must not wait for the main thread: the two would wait for each other. On macOS,
`winit`'s and `tao`'s window methods do exactly that when they are called from another thread
(they run on the main thread and wait). A binding therefore does not call a window from a host
function. It sends what the script asked for (`window.set_title(..)`) to its event loop's proxy,
and the driver does it on the main thread.

Everything else is as for `take_main_loop`: the loop starts where `run_event_loop` would, `--watch`
reloads at the tick, a built program does the same. The error `MainLoopError::NoMainThread` says
that the host did not name its main thread (`Vm::set_main_thread`): the command line tool does, and
an embedder makes the handle with `colibri::main_thread()`, gives it to the `Vm` and serves it on
the thread that must be the main one.

## Building the crate on its own

The crate names `colibri-runtime = "0.1"`, and that crate is not on crates.io (Colibri is not
published there). Written like this, and never as a `path` or `git` dependency (`colibri` refuses
those, since they would build a second runtime beside the runner's), `cargo build` in the crate's
folder cannot find it. The project runner solves it with a `[patch.crates-io]` that points the name
at the Colibri source; `colibri bindings` writes the same patch for you, in
`.cargo/config.toml` next to each binding crate of your project:

```toml
[patch.crates-io]
colibri-runtime = { path = "/home/me/src/colibri/crates/colibri-runtime" }
```

A binding that embeds the engine (a `Vm` of its own inside the crate) needs more than the runtime:
the standard library to install into it, the parser to split a console's entries. It names those
crates the same way, `"0.1"` and nothing else:

```toml
[dependencies]
colibri-runtime = { version = "0.1", default-features = false }
colibri-std = "0.1"
colibri-syntax = "0.1"
colibri-lsp = "0.1"
```

The crates a binding may depend on are the ones an embedder uses: `colibri-runtime` (the
embedding API), `colibri-std` (the standard library), `colibri-syntax` (source map, diagnostics
and parser), `colibri-check` (the checker), `colibri-bind` (the export macros, which
`colibri-runtime` re-exports as `colibri::export`), `colibri-pack` (the pack format) and
`colibri-lsp` (the language server's library API, `colibri_lsp::Analysis`). The runner patches each of them to the same Colibri source as `colibri-runtime`. The other crates of
the engine are internal to it (`colibri-core`, `colibri-vm`, and `colibri-ffi`, which a binding
reaches through the runtime's `ffi` feature): `colibri` refuses a binding crate that names one of
them, however it names it. The supported crates all have the version of the Colibri workspace (`0.1.x`), so
`"0.1"` matches, and the binding, the runner and `colibri` build one copy of each. (Naming them by a
`path` to a checkout, even the same checkout, is how two copies of one crate end up in the lock
when the two paths reach the tree in different ways, through a symlink for one: cargo does not
canonicalise them and fails with "package collision in the lockfile".) `colibri` refuses a `path`
or `git` dependency on any of them, as for `colibri-runtime`, and a lock with two copies of one.
The `.cargo/config.toml` of a crate patches `colibri-runtime` and the engine crates that crate
(or a crate it depends on by path) names, so `colibri bindings` writes for the example above:

```toml
[patch.crates-io]
colibri-runtime = { path = "/home/me/src/colibri/crates/colibri-runtime" }
colibri-std = { path = "/home/me/src/colibri/crates/colibri-std" }
colibri-syntax = { path = "/home/me/src/colibri/crates/colibri-syntax" }
```

With that file `cargo build`, `cargo test`, `cargo check`, `cargo clippy` and rust-analyzer work in
the crate (start them in the crate's folder: cargo reads `.cargo/` from where it starts, so a
workspace root above the crate does not see it). The source is the one the runner is built from:
`COLIBRI_SOURCE`, else the tree your `colibri` was built from, else a commit of Colibri's
repository, and the file follows it each time you run `colibri bindings` (run it again after
you update Colibri or move the checkout).

- The path is absolute and belongs to your machine, so keep `.cargo/config.toml` out of git
  (`.cargo/config.toml` in `.gitignore`). With a commit instead of a folder the text is the same on
  every machine and may be committed.
- A `.cargo/config.toml` (or `.cargo/config`) that you wrote yourself is never changed. If it has a
  patch for each of those crates already, nothing happens; if it misses some, `colibri bindings`
  prints a note with the lines to add.
- The crates that are `path =` crates get the file: those of your own project and those of a
  package you depend on by path (`vendor/sqlite`), but not crates inside a git dependency, and
  `colibri bindings --check` writes nothing. For a package of your own that you keep in git, keep
  the file out of it too. `colibri bindings` says so when it writes one for a path engine.
- The runner does not read these files, and neither a `.cargo` folder nor the `Cargo.lock` that
  cargo writes in the crate counts as an edit of it: the runner is not rebuilt for them.
- A binding crate writes `default-features = false` for `colibri-runtime`, as the manifest above
  does. That leaves out the C FFI (`extern` blocks in scripts), which brings in `libffi`, a C
  library with its own build: with it, `cargo check --target x86_64-pc-windows-msvc` from Linux
  stops in `libffi-sys`, and without it the crate (a binding never needs the FFI; it is the
  scripts that do) checks for any target your Rust has. The program does not lose anything: the
  runner is built with `colibri`'s own features, where the FFI is on, and cargo takes the union
  of the features, so a script of the project can still use `extern` blocks. Cargo, not
  `colibri`, decides this, so the same holds for a crate that leaves the line as `"0.1"`: it
  runs the same, it only keeps `libffi` in its own build.
- A repository that has several binding crates and a fixed place for Colibri can commit a
  relative path instead (`examples/bindings/native/.cargo/config.toml` does).

## An example you can depend on: `sqlite`

[`packages/sqlite`](../packages/sqlite) is a package of this kind that is meant to be used: SQLite
with the engine compiled in (the `rusqlite` crate with its bundled SQLite), behind a Colibri API of
`open`, `query` and `execute` with parameters, typed rows, prepared statements and transactions.
It is not part of the standard library; a project that wants it copies the folder (a submodule is
fine) and names it in `[dependencies]`:

```toml
[dependencies]
sqlite = { path = "vendor/sqlite" }
```

The package keeps its binding under the key `sqlite_native` and shows the usual shape: a thin Rust
crate that does the work, and a Colibri file that turns the Rust failures into a `DbError` with a
code and a message. Its README has the API, and its tests (`colibri test packages/sqlite`) and
`example/` show it in use. A binding key can be imported only by the package that declares it, so
the project imports `sqlite`, not `sqlite_native`.

## Commands that build Rust

`colibri bindings` builds the runner and writes the interface files (`native.cbi`, one for each
key) next to the manifest, and the `.cargo/config.toml` of each binding crate
([above](#building-the-crate-on-its-own), where it says which to keep out of git). Commit the
`.cbi` files. `colibri bindings --check` fails if one is out of date. It
builds the runner to ask it for the interfaces, so it needs Rust (a CI job that runs it needs the
toolchain, unlike `colibri check`).

`colibri run`, `test` and `repl` (with `--leaks` and `--profile` as well) do the same when the
package declares bindings: they find the runner of the project, build it if it is missing or out
of date, and hand the command over to it, with the same arguments, standard input, output and
exit code as if `colibri` had run the program itself. The first time prints

```console
building the Rust bindings of this project (once, then cached)
```

and compiles Colibri's engine, which takes minutes. After that only a changed binding is rebuilt,
and an unchanged project does not call cargo at all: handing over costs a few milliseconds. You
need Rust (https://rustup.rs). `--offline` and `--locked` are passed on to cargo; the versions it
resolved are kept in `colibri.rust.lock`, which you commit like `colibri.lock`.

A script that has no `colibri.toml`, and a package without `[rust-dependencies]` (and without
dependencies that have them), is run by `colibri` itself and never touches the cache.

When a run had to build the runner, it also brings the interface files up to date: a `.cbi` whose
text differs from what the new runner says is rewritten (one line names it), and then `colibri
check` sees the new signatures. Files in a git dependency are never written. When the runner was
already there and a committed `.cbi` differs from what it says, the run goes on and prints one
warning that names `colibri bindings`, which brings the files up to date.

Two builds at once on one machine take turns: the second says "waiting for another Colibri build"
and goes on when the first is done.

## Watching

`colibri run --watch` works in a package with Rust bindings too. `colibri` stays in front and keeps
the project runner running; what you edit decides what happens.

- A Colibri edit is reloaded inside the running program exactly as without bindings: a change to
  function bodies is patched in place and the program's state is kept, other changes restart it
  (`save_state` and `restore_state` carry state).
- A Rust edit (a file of a binding crate, or of a crate it names with `path =`, or a change to
  `[rust-dependencies]`) builds the runner again. When the build works, the program is stopped and
  started again in the new runner, which prints "Rust code changed: rebuilt the runner and
  restarted" (state is not carried over a Rust change). When it fails, cargo's errors are printed
  and the old runner keeps running until the next edit.
- The command ends with the program's exit code. Ctrl-C ends the program and the command. If
  `colibri` itself is killed, the runner ends too.

## Shipping with `colibri build`

`colibri build` of a package with `[rust-dependencies]` writes one executable: the release runner
of the project (the one `colibri bindings --release` builds, once, then cached) with the program
after it. It runs like `colibri run` does, needs no Rust, no cargo and no cache where it runs, and
says how big the runner is. If a committed `.cbi` of your package or its path dependencies differs
from the runner's own interface, a build with a cached runner stops and names `colibri bindings`,
since the program would be checked against the wrong interface:

```text
building the Rust bindings of this project (once, then cached)
  runner /home/me/.colibri/runners/.../runner-9f2c (SIZE bytes, with the Rust bindings of `native`)
built app (3 source files, SIZE bytes)
```

For another platform, build the runner on that platform with `colibri bindings --release -o FILE`
and name it: `colibri build --target windows-x86_64 --runner FILE`. The runner must be of the same
`colibri` version and hold exactly the bindings of the package; a plain `colibri`, or the runner of
another project, is refused; the check reads the crates and versions, not the code, so a runner
built from edited sources at the same crate version passes it and may still fail when the program
starts (build the runner from the sources the package builds from). A built program is not a
runner either (`--runner` of `run`, `test` and `repl` refuses it). With `--runner`, the interface
files are not compared with the runner, so it is no way around a stale `.cbi`. Nothing is
cross-compiled. `colibri build --web` refuses a package with Rust bindings (they cannot run in a
page yet).

A stale `.cbi` of your package or its path dependencies stops `colibri build` with a cached runner: run `colibri bindings` and build again.
A stale `.cbi` of a git dependency only warns: it is the author's file, so the build checks the
program against the interface the runner itself has, and says which file differs. Ask the author to
regenerate it, `colibri update` to a revision that has, or depend on a local copy with `path =` and
run `colibri bindings` there.

## Commands that never call cargo

`colibri check`, `fmt`, `doc`, `new`, `update` (git dependencies only) and the language server
read the committed `.cbi` files, so an editor and a CI check need no Rust toolchain.

## Debugging

`colibri debug` of a package with `[rust-dependencies]` runs the program in the project runner, so
a breakpoint in a script that calls a binding stops as usual, and a host object shows as its class
(`<fixture.Counter #0>`). The adapter reads the editor's requests up to `launch`, builds the runner
if it is missing (what the build prints reaches the editor as `output` events, since standard output
is the protocol), starts it, and passes the requests and answers through. A launch configuration
may name a runner with `"runner": "PATH"`, checked as `run --runner` is. A package without Rust
bindings is served as it always was.

## A runner built elsewhere

`colibri bindings -o FILE` copies the runner it built to FILE. On a machine without Rust (a CI
job that only runs programs), give it to `run`, `test` or `repl`:

```console
$ colibri run --runner ./app-runner main.colibri
```

`--runner` goes before the script (the folder of the script is the package): what follows the
script belongs to the program. `colibri` checks the file first. It must be a `colibri` of the same
version, and hold exactly the bindings the package declares (same keys, crates, versions,
features). A plain `colibri`, or a runner of other bindings, is refused with a message that names
the bindings it lacks.

## When the runner is rebuilt

`colibri` notices edits to your binding crates and the crates they name with `path =`, and to the
Colibri source it was built from. It does not notice what a build script reads elsewhere,
`RUSTFLAGS`, or an edit that leaves a file's size and time unchanged. To force a rebuild, delete
the project's folder under `runners/` in the cache (the cache is the one git dependencies use,
`COLIBRI_HOME` or the system cache; everything in it is safe to delete).

The runner is built into a cargo target folder of its own inside that cache
(`runners/target-<version>` under `COLIBRI_HOME`), and `CARGO_TARGET_DIR` is not used for it: the
folder you name is never created. Plan for the size and the first build. The folder takes a few
hundred megabytes for the runner that `colibri run` and `colibri test` use (765 MB measured), and a
release runner made by `colibri build` adds a second build of several minutes to the same folder.
The first `colibri run` of a project compiles Colibri's engine and takes about 2.5 minutes on 8
cores, which is the time to expect from a clean CI machine; after that an unchanged project
reuses it. Set `COLIBRI_HOME` to the same folder in every shell (and in CI, where it is the folder
to cache), because a run without it builds a second runner under the system cache.
