//! A headless stand-in for a window system's event loop, for the tests of the main-loop hook
//! (`Ctx::take_main_loop`): a thread-safe queue of events and a condvar. The loop sleeps on the
//! condvar until an event arrives or the time `MainLoop::step` gave it passes, which is what
//! winit's `ControlFlow::WaitUntil` does; the waker pushes an event, as `EventLoopProxy::send_event`
//! does. Shared by the runtime, std and runner-fixture tests (`#[path]`), and the guide's example.
//!
//! It counts how many times it woke up, so a test can tell a loop that sleeps from one that polls.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use colibri_runtime as colibri;

/// What the "window system" delivers to the driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The runtime's waker: something may be due.
    Wake,
    /// A key press, or any other event the program handles in a callback.
    Key(String),
    /// The window was closed.
    Quit,
}

#[derive(Default)]
struct Queue {
    events: Mutex<VecDeque<Event>>,
    ready: Condvar,
}

/// The way into the loop from any thread (`EventLoopProxy`).
#[derive(Clone)]
pub struct Proxy {
    queue: Arc<Queue>,
    wakes: Arc<AtomicUsize>,
}

impl Proxy {
    pub fn send(&self, event: Event) {
        if event == Event::Wake {
            self.wakes.fetch_add(1, Ordering::SeqCst);
        }
        self.queue.events.lock().unwrap().push_back(event);
        self.queue.ready.notify_one();
    }
}

/// How long the loop sleeps at most when nothing was due and nothing arrives: a loop that was not
/// woken fails the test with an error instead of hanging it.
pub const PATIENCE: Duration = Duration::from_secs(30);

/// How long a loop may run in all: a program that never ends (a mutated runtime that does not tick)
/// fails the test with an error instead of hanging it.
pub const RUN_LIMIT: Duration = Duration::from_secs(40);

/// The loop. Clone it to read the counters from outside.
#[derive(Clone)]
pub struct OsLoop {
    queue: Arc<Queue>,
    turns: Arc<AtomicUsize>,
    steps: Arc<AtomicUsize>,
    wakes: Arc<AtomicUsize>,
    sleeping: Arc<AtomicUsize>,
    patience: Duration,
}

impl OsLoop {
    pub fn new() -> OsLoop {
        OsLoop {
            queue: Arc::default(),
            turns: Arc::default(),
            steps: Arc::default(),
            wakes: Arc::default(),
            sleeping: Arc::default(),
            patience: PATIENCE,
        }
    }

    pub fn with_patience(mut self, patience: Duration) -> OsLoop {
        self.patience = patience;
        self
    }

    pub fn proxy(&self) -> Proxy {
        Proxy {
            queue: Arc::clone(&self.queue),
            wakes: Arc::clone(&self.wakes),
        }
    }

    /// How many times the loop woke up and stepped.
    pub fn turns(&self) -> usize {
        self.turns.load(Ordering::SeqCst)
    }

    /// How many times the driver asked the runtime for a step.
    pub fn steps(&self) -> usize {
        self.steps.load(Ordering::SeqCst)
    }

    /// How many times the loop went to sleep (waiting with nothing queued).
    pub fn sleeps(&self) -> usize {
        self.sleeping.load(Ordering::SeqCst)
    }

    /// How many times the runtime's waker was called.
    pub fn wakes(&self) -> usize {
        self.wakes.load(Ordering::SeqCst)
    }

    /// Sleeps until an event arrives or `timeout` passes (`None`: for as long as the patience),
    /// and takes what is queued. `None` when the patience ran out.
    fn wait(&self, timeout: Option<Duration>) -> Option<Vec<Event>> {
        let limit = timeout.map_or(self.patience, |t| t.min(self.patience));
        let deadline = Instant::now() + limit;
        let mut events = self.queue.events.lock().unwrap();
        if events.is_empty() {
            self.sleeping.fetch_add(1, Ordering::SeqCst);
        }
        while events.is_empty() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            events = self.queue.ready.wait_timeout(events, left).unwrap().0;
        }
        if events.is_empty() && timeout.is_none_or(|t| t >= self.patience) {
            return None;
        }
        Some(events.drain(..).collect())
    }

    /// The driver: what a binding writes around its window system. Steps the program, sleeps in
    /// the loop for what `step` says, and hands each key to `on_key` (which may call back into the
    /// script with the `MainLoop` as its caller). `stay_open` is a window that stays until
    /// `Event::Quit`; without it the loop ends when the program has nothing left, as `colibri run`
    /// does.
    pub fn run(
        &self,
        main_loop: &mut colibri::MainLoop<'_>,
        stay_open: bool,
        mut on_key: impl FnMut(&mut colibri::MainLoop<'_>, String) -> Result<(), colibri::Error>,
    ) -> Result<(), colibri::Error> {
        let proxy = self.proxy();
        main_loop.set_waker(colibri::LoopWaker::new(move || proxy.send(Event::Wake)));
        let began = Instant::now();
        loop {
            if began.elapsed() > RUN_LIMIT {
                return Err(colibri::Error::Internal(
                    "the loop ran for too long: the program did not end".to_string(),
                ));
            }
            self.steps.fetch_add(1, Ordering::SeqCst);
            let timeout = match main_loop.step()? {
                colibri::Step::Done(_) if !stay_open => return Ok(()),
                // The window stays open: until an event, or until the time `step` gave.
                colibri::Step::Done(timeout) | colibri::Step::Wait(timeout) => timeout,
            };
            let Some(events) = self.wait(timeout) else {
                return Err(colibri::Error::Internal(
                    "the loop slept through work: nobody woke it".to_string(),
                ));
            };
            self.turns.fetch_add(1, Ordering::SeqCst);
            for event in events {
                match event {
                    Event::Wake => {}
                    Event::Key(key) => on_key(main_loop, key)?,
                    Event::Quit => return Ok(()),
                }
            }
        }
    }

    /// [`OsLoop::run`] for a driver on the process's main thread (`Ctx::take_main_thread_loop`):
    /// the program is on another thread, and each step and each key handler is a request to it.
    pub fn run_remote(
        &self,
        remote: &colibri::RemoteLoop,
        stay_open: bool,
        mut on_key: impl FnMut(&colibri::RemoteLoop, String) -> Result<(), colibri::Failed>,
    ) -> Result<(), colibri::Error> {
        let proxy = self.proxy();
        remote.set_waker(colibri::LoopWaker::new(move || proxy.send(Event::Wake)))?;
        let began = Instant::now();
        loop {
            assert!(
                began.elapsed() <= RUN_LIMIT,
                "the loop ran for too long: the program did not end"
            );
            self.steps.fetch_add(1, Ordering::SeqCst);
            let timeout = match remote.step()? {
                colibri::Step::Done(_) if !stay_open => return Ok(()),
                colibri::Step::Done(timeout) | colibri::Step::Wait(timeout) => timeout,
            };
            let Some(events) = self.wait(timeout) else {
                panic!("the loop slept through work: nobody woke it");
            };
            self.turns.fetch_add(1, Ordering::SeqCst);
            for event in events {
                match event {
                    Event::Wake => {}
                    Event::Key(key) => on_key(remote, key)?,
                    Event::Quit => return Ok(()),
                }
            }
        }
    }
}
