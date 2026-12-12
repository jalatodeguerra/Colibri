//! `net`: TCP sockets behind the `net` capability (DESIGN §13.1).
//!
//! `net.listen(addr)` gives a `net.Listener`, `net.connect(addr)` (or `net.connect_timeout`) a
//! `net.Conn`, and `listener.accept()` another one: the two ends of a connection are the same
//! type. Every address is `"host:port"` (`"127.0.0.1:8080"`, `"[::1]:0"`, `"localhost:9000"`);
//! port `0` asks the system for a free port, and `addr()` says which one it picked.
//!
//! # TLS
//!
//! `net.connect_tls(addr, config)` and `net.listen_tls(addr, config)` give the same `Conn` with
//! TLS (rustls) between it and the socket; `Conn.start_tls` and `Conn.accept_tls` upgrade a plain
//! one (STARTTLS). A `TlsClient` (`net.tls_client()`) trusts the roots `http` trusts plus those
//! `add_roots` is given, and `set_insecure` turns the checks off; a `TlsServer` (`tls_server`,
//! `tls_server_files`) holds the certificate and key, and `reload` swaps them for the connections
//! made afterwards. TLS adds no thread and no new kind of wait: the session is a state machine
//! (`tls.rs`) that never touches the socket by itself, `transport.rs` feeds it from the same
//! non-blocking socket, and a handshake, a read, a write or a close that needs the socket to be
//! readable or writable waits for it with the poller like a plain call. The handshake of a
//! connection is driven by one coroutine at a time (the `hs` turn queue of the `Conn`), the first
//! to read or write on an accepted connection, so a silent client cannot hold up `accept`. A
//! write returns after rustls has handed all its bytes to the socket; `close_write` sends the TLS
//! `close_notify` before shutting the writing end. Without the `tls` feature the same names
//! exist (`tls_off.rs`) and fail with "this build of Colibri has no TLS", so the interface does
//! not depend on the build.
//!
//! # How waiting works (the same on Linux, macOS and Windows)
//!
//! Every socket (listener, accepted and connected streams) is non-blocking.
//!
//! *Everything that waits* runs on the interpreter thread, in the coroutine that calls it: reads
//! and writes of a connection, `accept` of a listener, and `connect`. A call makes its system
//! call at once; only when the socket would block does it wait: it registers a wait cell with
//! the `Vm`'s poller (one thread per `Vm`, started by the first wait that needs it and joined
//! when the `Vm` is dropped; it waits for the readiness of every such socket with `epoll`,
//! `kqueue` or the Windows AFD driver, and for deadlines, and sleeps for as long as nothing is
//! due) and suspends the coroutine. The poller only says that a socket is ready (or that the
//! deadline came, or that the object was closed); the coroutine makes its system call itself when
//! it resumes and waits again if the socket would still block. So an idle connection or listener
//! costs no thread and no wake-up, a cancelled call has taken nothing (what a read had read is in
//! the connection's buffer for the next read, what it had not read is still in the kernel, and a
//! connection that was ready for an accept is still in the listener's backlog), and the
//! interpreter thread holds no lock and no reference to the socket while a coroutine is suspended
//! or has given the thread away. (A read that waits holds no room for reading either: it reads
//! into uninitialised spare capacity, so no byte is written but the ones that arrive, and it lets
//! the buffer go before it suspends when the buffer holds nothing; one that holds a half line
//! keeps the half line.) An `accept` makes its system call and returns the connection without
//! suspending in between, so a cancel can neither lose a connection nor leak one.
//!
//! *Connect* looks the host up first when it is a name (a helper thread, because the system's
//! resolver cannot be interrupted; it answers by resolving the wait cell of the call, and the
//! call suspends with the deadline of the whole call), then, for each address, starts a
//! non-blocking connect and waits for the socket to become writable with the attempt's share of
//! the time left. The wait is at most a second long. Whenever it ends, `SO_ERROR` is read first
//! (a failed connect is not reported as an event by every system), then whether the socket is
//! connected at all (a wake proves nothing: the one-second recheck is a timer and no event, and
//! on Windows `getpeername` succeeds on a socket whose connect is still under way, so a connect
//! that is going to be refused looked connected at the recheck); a connect that is neither failed nor
//! done waits again, after a pause of 50 ms when the wake said "ready", so that no system can
//! turn that into a spin. The socket belongs to the call: a cancel ends the wait, and the socket
//! is closed when the call is left, which withdraws a connect that was under way. `listen` (its lookup and its bind never wait for a
//! peer) is the one call that still runs on a helper thread of the runtime.
//!
//! A call that does not have to wait does not suspend; so that a coroutine in a loop of reads and
//! writes (or accepts) against a peer that is always ready cannot keep the others from running,
//! a connection counts what its calls do without any of them suspending and, when
//! `MAX_BURST_CALLS` calls are used up, the next call gives the thread to the other coroutines
//! once; when `MAX_BURST` bytes are used up, the call that used them up does (after it released
//! its reference to the socket). The budget is per connection (and per listener, for accepts, of
//! calls only), so a loop over N connections that are all ready yields every 64 x N calls, not
//! every 64.
//!
//! Timeouts (`set_timeout`, `connect_timeout`) are deadlines that start when the script calls
//! the method, on the interpreter thread.
//!
//! # Cancelling never loses data
//!
//! A read takes bytes out of the buffer only when it returns, and reads the socket only while its
//! coroutine runs, so a coroutine that is cancelled while it waits has taken nothing: the bytes
//! stay for the next read. An accept makes its system call where the coroutine runs, so one that
//! is cancelled while it waits has accepted nothing: the connection stays in the backlog of the
//! listener for the next `accept` (and is reset when the listener is closed, as the system does
//! for every connection that was never accepted).
//!
//! # `close()` never suspends and never fails
//!
//! It sets the closed flag, takes the object's reference to the socket, shuts the socket down,
//! ends the waits that the object has armed with the poller (they resume with `Closed`, and the
//! poller's hold on the socket is gone when `close` returns), wakes everything that waits for a
//! turn, and returns. The socket is reference counted: every operation holds a reference while it
//! makes one system call and lets it go before it suspends, and the descriptor is released when
//! the last one is gone, so a wait never sees a closed or reused descriptor and `close` waits
//! for nobody. The same holds for a listener: its descriptor is released, and its port free,
//! when `close` returns.
//!
//! A `Conn` is full duplex. Reads wait for one turn queue, writes (and `close_write`, which
//! must not cut a write that is still queued) for another, and `close` takes neither: two
//! operations of one kind are never interleaved, and they are served in the order they were
//! called. A read or write that waits for its turn is parked in its queue without a thread until
//! the turn comes, the object is closed, its coroutine is cancelled or its deadline passes: it
//! does not tick. Accepts of a listener are served the same way.
//!
//! # Where nothing else can run
//!
//! A call made from a `Drop` hook, a callback of a host function, or a `Show`, `Eq`, `Ord`, `Hash`,
//! `Clone` or `next` that a built-in operation calls, cannot suspend: it blocks the
//! interpreter thread (`Ctx::can_suspend` is `false`), and the poller wakes it (a `connect`
//! from such a place waits for its lookup and its attempts the same way, and may block as long
//! as they take). A read (or accept) holds its turn until its coroutine has taken the result,
//! and a write is sent by the coroutine that called it, so a read called there while an earlier
//! read of the same connection is outstanding in another coroutine, an accept behind an accept
//! of the same listener, or a write behind a write of the same connection, would wait for a
//! coroutine that can never resume. It returns a `net.Error.Other` at once instead: that is the
//! one case the module can see. `close_write` is the exception, because it has nothing to wait for: behind another
//! coroutine's unfinished write it takes a place in the write order (a ticket and a parked cell
//! whose callback shuts the writing end, run by the drop of the ticket ahead on the interpreter
//! thread), returns `Ok` at once, and the write ahead is never cut. `Ok` from such a place means
//! "scheduled": a shutdown that then fails has nobody to tell, a connection that is closed
//! before its turn skips it, and a write called after it fails as a write after `close_write`
//! does. A write that finds no other write outstanding can still wait in a hook for room that
//! only another coroutine of the same program would make (the one that reads what is written),
//! and that coroutine cannot run while the hook waits. A program must not do that: from a
//! such place, write only what the peer takes without help from this program (as
//! `fs` has the same limit with a pipe that this program reads itself).
//!
//! # A write that stops part way breaks the write side
//!
//! A write that is cancelled, times out or fails after it sent some of its data but not all
//! leaves the stream out of step. Every later write on that connection fails with `BrokenPipe`
//! at once (reads keep working); a write that sent nothing changes nothing. A write to a peer
//! that is gone is `BrokenPipe` on every system (Windows says "reset" for it).
//!
//! What a read gets from the socket is kept in a buffer inside the `Conn`; `read_line` and
//! `read_exact` consume from it only when they can return, so a timeout in the middle of a line
//! leaves everything for the next call. A read that finds what it needs in the buffer does not
//! leave the coroutine at all.

mod addr;
mod conn;
mod error;
mod listener;
// The poller and its wait cells, which every wait of this module is made with.
mod poll;
mod reader;
// TLS: the real one with the `tls` feature, and the same names failing without it.
#[cfg(feature = "tls")]
mod tls;
#[cfg(not(feature = "tls"))]
#[path = "tls_off.rs"]
mod tls;
mod tls_api;
mod transport;
mod turn;
// WebSocket: the module `websocket`, and the frame rules it keeps (no socket in `ws_frame`).
mod ws;
mod ws_frame;
#[cfg(feature = "fuzz-hooks")]
mod ws_frame_fuzz;
#[cfg(feature = "fuzz-hooks")]
pub use ws_frame_fuzz::ws_frames;

#[cfg(test)]
mod tests;

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use colibri_runtime::{Cap, Ctx, Error, Ref, TypedError, Vm};

use crate::fs::reason;
use crate::{needs, plain};

#[cfg(test)]
use addr::lookup_probe;
use addr::{Lookup, cannot_be_a_name, dns_error, no_address, resolve_name, split_addr};
#[cfg(test)]
use turn::arm_probe;
use turn::{Burst, Ended, Slots, Waits, poller_of, suspend};

pub(crate) use conn::Conn;
pub(crate) use error::Kind;
pub(crate) use listener::Listener;
pub(crate) use tls_api::{TlsClient, TlsServer};
pub(crate) use ws::register as register_websocket;

/// What a `connect` suspends on: it belongs to no connection or listener, so nothing closes it
/// (the closed flag stays false) and the slot only holds the cell of its wait.
struct ConnectSite {
    name: String,
    never_closed: AtomicBool,
    slots: Arc<Mutex<Slots>>,
    burst: Burst,
}

impl ConnectSite {
    fn new(addr: &str) -> ConnectSite {
        ConnectSite {
            name: addr.to_string(),
            never_closed: AtomicBool::new(false),
            slots: Arc::new(Mutex::new(Slots::default())),
            burst: Burst::default(),
        }
    }
}

impl ConnectSite {
    /// Suspends until `until`, on a timer of the poller and nothing else.
    fn pause(&self, cx: &mut Ctx, until: Instant) -> Result<(), TypedError> {
        let action = "connect to";
        let poller = poller_of(cx, action, &self.name, "")?;
        let end = suspend(cx, move |cell| poller.timer(until, cell));
        self.ended(end, action, None).map(|_| ())
    }
}

impl Waits for ConnectSite {
    fn flag(&self) -> &AtomicBool {
        &self.never_closed
    }
    fn label(&self) -> &str {
        &self.name
    }
    fn slot_table(&self) -> &Arc<Mutex<Slots>> {
        &self.slots
    }
    fn budget(&self) -> &Burst {
        &self.burst
    }
}

/// The error of a connect that ran out of its time.
fn connect_timed_out(addr: &str, timeout: Option<Duration>) -> TypedError {
    Kind::Timeout.error(format!(
        "cannot connect to `{addr}`: no connection within {} seconds (see `net.connect_timeout`)",
        timeout.map_or(0.0, |t| t.as_secs_f64())
    ))
}

/// Resolves the host of `addr` for `connect`: an IP address needs no resolver; a name goes to a
/// helper thread (the system's resolver cannot be interrupted) that stores its answer and
/// resolves the wait cell of this call, which suspends meanwhile with the deadline of the whole
/// call as a timer. A cancel or the deadline ends the wait at once; the helper thread ends when
/// the resolver does and owns nothing the program needs.
fn lookup(
    cx: &mut Ctx,
    site: &ConnectSite,
    addr: &str,
    deadline: Option<Instant>,
    timeout: Option<Duration>,
) -> Result<Vec<SocketAddr>, TypedError> {
    let action = "connect to";
    let (host, port) = split_addr(addr)?;
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    if cannot_be_a_name(host) {
        return Err(dns_error(host));
    }
    let poller = poller_of(cx, action, addr, "")?;
    let slot: Arc<Mutex<Option<Lookup>>> = Arc::new(Mutex::new(None));
    let name = host.to_string();
    let end = suspend(cx, {
        let slot = Arc::clone(&slot);
        move |cell| {
            if let Some(deadline) = deadline {
                poller.timer(deadline, cell)?;
            }
            let (answer, helper_cell) = (Arc::clone(&slot), Arc::clone(cell));
            let spawned = std::thread::Builder::new()
                .name("colibri-net-resolve".into())
                .spawn(move || {
                    let found = resolve_name(&name, port);
                    *answer.lock().unwrap_or_else(PoisonError::into_inner) = Some(match found {
                        Ok(found) => Lookup::Found(found),
                        Err(_) => Lookup::Failed,
                    });
                    helper_cell.fire(poll::Why::Ready);
                    #[cfg(test)]
                    lookup_probe::finished(&name);
                });
            if let Err(e) = spawned {
                *slot.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(Lookup::NoThread(reason(&e)));
                cell.fire(poll::Why::Ready);
            }
            #[cfg(test)]
            arm_probe::armed(cell);
            Ok(())
        }
    });
    match site.ended(end, action, None)? {
        Ended::Ready => {}
        Ended::TimedOut => return Err(connect_timed_out(addr, timeout)),
        Ended::Closed => {
            return Err(
                Kind::Other.error(format!("cannot {action} `{addr}`: the lookup was stopped"))
            );
        }
    }
    let answer = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
    match answer {
        Some(Lookup::Found(found)) if !found.is_empty() => Ok(found),
        Some(Lookup::Found(_)) | None => Err(no_address(host)),
        Some(Lookup::Failed) => Err(dns_error(host)),
        Some(Lookup::NoThread(why)) => Err(Kind::Other.error(format!(
            "cannot connect to `{addr}`: cannot start a thread to look up `{host}`: {why}"
        ))),
    }
}

pub(crate) fn register(vm: &mut Vm) -> Result<(), Error> {
    Kind::declare(vm)?;
    // The poller thread is made by the first wait that needs it, not here.
    vm.insert_state(poll::NetState::default());
    let mut m = vm.std_module("net");
    m.register_type::<Conn>()?;
    m.register_type::<Listener>()?;
    m.register_type::<TlsClient>()?;
    m.register_type::<TlsServer>()?;
    // Starts listening on `addr` (`"127.0.0.1:8080"`; port 0 picks a free port).
    needs(
        Cap::Net,
        m.register_fn_named("listen", ["addr"], |cx: &mut Ctx, addr: String| {
            listener::listen(cx, addr)
        }),
    )?;
    // Opens a connection to `addr`, trying every address the name resolves to. It has no
    // timeout of its own (the system's applies) and can be cancelled.
    needs(
        Cap::Net,
        m.register_fn_named("connect", ["addr"], |cx: &mut Ctx, addr: String| {
            conn::connect(cx, addr, None)
        }),
    )?;
    // `connect` that gives up after `seconds`, counted from the call.
    needs(
        Cap::Net,
        m.register_fn_named(
            "connect_timeout",
            ["addr", "seconds"],
            |cx: &mut Ctx, addr: String, seconds: f64| {
                if !seconds.is_finite() || seconds <= 0.0 {
                    cx.raise(format!(
                        "net.connect_timeout: {seconds} is not a number of seconds (it must be finite and more than 0; use `net.connect` for no timeout of its own)"
                    ));
                }
                let timeout = Duration::try_from_secs_f64(seconds)
                    .unwrap_or(Duration::from_secs(u64::from(u32::MAX)));
                conn::connect(cx, addr, Some(timeout))
            },
        ),
    )?;
    // TLS (see `tls_api`): settings are plain data (the file form reads files, so it needs `Fs`);
    // the functions that open a socket need `Net`, as `listen` and `connect` do.
    //
    // Settings that trust the same roots as `http`; `add_roots` and `set_insecure` change them.
    plain(m.register_fn_named("tls_client", [], TlsClient::new))?;
    // The certificate chain and the private key of a TLS server, as PEM text.
    plain(m.register_fn_named(
        "tls_server",
        ["cert_pem", "key_pem"],
        |cert_pem: String, key_pem: String| TlsServer::from_pem(&cert_pem, &key_pem),
    ))?;
    // The same, from two files that `reload` can read again.
    needs(
        Cap::Fs,
        m.register_fn_named(
            "tls_server_files",
            ["cert_path", "key_path"],
            |cert_path: String, key_path: String| TlsServer::from_files(&cert_path, &key_path),
        ),
    )?;
    // `connect`, then TLS as the client of the host of `addr`.
    needs(
        Cap::Net,
        m.register_fn_named(
            "connect_tls",
            ["addr", "config"],
            |cx: &mut Ctx, addr: String, config: Ref<TlsClient>| {
                let client = config.client();
                drop(config);
                conn::connect_tls(cx, addr, &client, None)
            },
        ),
    )?;
    // `listen`, where every accepted connection runs TLS with the certificate of `config`.
    needs(
        Cap::Net,
        m.register_fn_named(
            "listen_tls",
            ["addr", "config"],
            |cx: &mut Ctx, addr: String, config: Ref<TlsServer>| {
                let server = config.server();
                drop(config);
                listener::listen_tls(cx, addr, server)
            },
        ),
    )?;
    Ok(())
}
