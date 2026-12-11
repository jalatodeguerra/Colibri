//! The process's main thread, as a place the `Vm` can send a job to: for a driver of the main
//! loop ([`Ctx::take_main_thread_loop`](crate::Ctx::take_main_thread_loop)) that a system insists
//! on running there (macOS: AppKit, so `winit` and `tao`).
//!
//! `colibri` runs a program on a thread of its own with a big stack, and its main thread waits for
//! it. That thread serves jobs while it waits: the host makes a [`MainThread`] and a
//! [`MainThreadWork`] with [`main_thread`], gives the `Vm` the handle ([`crate::Vm::set_main_thread`])
//! and calls [`MainThreadWork::serve`] on the thread that is the process's main one.

use std::sync::mpsc;

type Job = Box<dyn FnOnce() + Send>;

enum Msg {
    Job(Job),
    Stop,
}

/// The way to the main thread, from any thread. Clone it freely.
#[derive(Clone)]
pub struct MainThread(mpsc::Sender<Msg>);

/// The receiving end: the main thread calls [`MainThreadWork::serve`] on it.
pub struct MainThreadWork(mpsc::Receiver<Msg>);

/// A handle to the main thread and the work it serves, made together.
pub fn main_thread() -> (MainThread, MainThreadWork) {
    let (tx, rx) = mpsc::channel();
    (MainThread(tx), MainThreadWork(rx))
}

impl MainThread {
    /// Runs `job` on the main thread, after the jobs before it. `false` when nobody serves any
    /// more (the job is dropped).
    pub fn run(&self, job: impl FnOnce() + Send + 'static) -> bool {
        self.0.send(Msg::Job(Box::new(job))).is_ok()
    }

    /// Ends [`MainThreadWork::serve`] once the jobs already sent have run.
    pub fn stop(&self) {
        let _ = self.0.send(Msg::Stop);
    }
}

impl std::fmt::Debug for MainThread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MainThread")
    }
}

impl MainThreadWork {
    /// Runs the jobs that arrive, in order, until [`MainThread::stop`] (or every handle is gone).
    /// A job that panics ends the serving with its panic, as it would anywhere.
    pub fn serve(self) {
        while let Ok(Msg::Job(job)) = self.0.recv() {
            job();
        }
    }
}
