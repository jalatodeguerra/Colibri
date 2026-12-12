use std::io::{self, ErrorKind};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use socket2::{Domain, Protocol, SockAddr, SockRef, Socket, Type};

use colibri_runtime::{Ctx, HostType, TypeBuilder, TypedError};

use super::addr::resolve;
use super::conn::{Conn, prepare};
use super::error::{Kind, closed_error, fail, failure_as, kind_of_bind, no_thread};
use super::poll;
use super::tls;
use super::turn::{Burst, Ended, Handle, Limit, Slots, Ticket, Turns, Waits, give_way, lock_slots};

/// What `listen` asks the system for: connections that wait to be accepted.
const BACKLOG: i32 = 1024;

/// Windows only: `SO_EXCLUSIVEADDRUSE`, so that no other socket can bind a port this one has,
/// not even by naming one specific address (`127.0.0.1:P` while `0.0.0.0:P` is held) and not
/// with `SO_REUSEADDR`. `socket2` has no call for it.
#[cfg(windows)]
#[allow(unsafe_code)] // `setsockopt`
fn set_exclusive_addr_use(sock: &Socket) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        SO_EXCLUSIVEADDRUSE, SOCKET_ERROR, SOL_SOCKET, WSAGetLastError, setsockopt,
    };
    let on: i32 = 1;
    // SAFETY: `on` is a valid `i32` that lives through the call, the length is its size, and
    // the socket is open.
    let r = unsafe {
        setsockopt(
            sock.as_raw_socket() as usize,
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            std::ptr::from_ref(&on).cast::<u8>(),
            size_of::<i32>() as i32,
        )
    };
    if r == SOCKET_ERROR {
        // SAFETY: a plain call that reads the thread's last Winsock error.
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    Ok(())
}

/// A new listening socket, non-blocking, with a deep backlog.
///
/// What it sets decides what a second `listen` on a port in use gets, and it is chosen so that
/// it is `AddrInUse` everywhere:
///
/// - Unix: `SO_REUSEADDR`, so that a restart does not wait for the old connections of the port
///   to time out (`TIME_WAIT`). On Linux that still refuses a second listener on the same
///   address, and also `127.0.0.1:P` while `0.0.0.0:P` is held. On macOS (BSD rules) it does
///   not refuse the second case: `SO_REUSEADDR` there lets a socket bind a specific address
///   when another is bound to the wildcard on the same port (Stevens, UNP section 7.5). That
///   one difference is documented and accepted, because without `SO_REUSEADDR` a server could
///   not be restarted for a minute on either system.
/// - Windows: `SO_EXCLUSIVEADDRUSE` and never `SO_REUSEADDR` (which there lets another program
///   take over the port). A second bind of any overlapping address is `AddrInUse`.
/// - `[::]` is dual-stack on every system (`IPV6_V6ONLY` off: Windows defaults to on), so that
///   it accepts IPv4 connections as well, as on Linux.
pub(super) fn bind(addr: SocketAddr) -> io::Result<TcpListener> {
    let sock = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    #[cfg(unix)]
    sock.set_reuse_address(true)?;
    #[cfg(windows)]
    set_exclusive_addr_use(&sock)?;
    if let SocketAddr::V6(v6) = addr
        && v6.ip().is_unspecified()
    {
        sock.set_only_v6(false)?;
    }
    sock.bind(&SockAddr::from(addr))?;
    sock.listen(BACKLOG)?;
    sock.set_nonblocking(true)?;
    #[cfg(target_vendor = "apple")]
    let _ = sock.set_nosigpipe(true);
    Ok(sock.into())
}

// ---- listeners ----

pub(super) struct ListenShared {
    pub(super) sock: Handle<TcpListener>,
    closed: AtomicBool,
    pub(super) accepts: Arc<Turns>,
    /// The wait cell that the accept armed with the poller is stored in (the read slot), so that
    /// `close` can resolve it.
    slots: Arc<Mutex<Slots>>,
    /// What the listener has accepted without any call having suspended: a loop of accepts that
    /// find a connection every time (a full backlog) gives the thread away like a loop of reads.
    burst: Burst,
    addr: String,
    /// The certificate of a listener from `listen_tls`: its accepted connections run TLS.
    tls: Option<Arc<tls::Server>>,
}

/// A listening socket, from `net.listen`.
pub(crate) struct Listener {
    sh: Arc<ListenShared>,
}

impl Waits for ListenShared {
    fn flag(&self) -> &AtomicBool {
        &self.closed
    }
    fn label(&self) -> &str {
        &self.addr
    }
    fn slot_table(&self) -> &Arc<Mutex<Slots>> {
        &self.slots
    }
    fn budget(&self) -> &Burst {
        &self.burst
    }
}

impl ListenShared {
    #[cfg(test)]
    pub(super) fn new(sock: TcpListener, addr: String) -> Arc<ListenShared> {
        ListenShared::with_tls(sock, addr, None)
    }

    fn with_tls(
        sock: TcpListener,
        addr: String,
        tls: Option<Arc<tls::Server>>,
    ) -> Arc<ListenShared> {
        Arc::new(ListenShared {
            sock: Handle::new(sock),
            closed: AtomicBool::new(false),
            accepts: Turns::new(),
            slots: Arc::new(Mutex::new(Slots::default())),
            burst: Burst::default(),
            addr,
            tls,
        })
    }

    /// A call on this listener begins: after a burst of accepts that did not wait it gives the
    /// thread to the other coroutines once, before it takes its place (nothing is held then, so
    /// a cancel there loses nothing).
    fn begin_call(&self, cx: &mut Ctx) {
        if self.burst.begin_call() {
            give_way(cx);
        }
    }

    /// Accepts the next connection on the interpreter thread, behind the accepts called before
    /// it: the system call is made at once, and only when no connection is waiting does the call
    /// arm the listener with the poller and suspend. Nothing is held across a suspension (no
    /// reference to the listener), and between the system call that returns a connection and the
    /// return of this function nothing suspends, so a cancel can neither lose nor leak one.
    pub(super) fn accept_call(
        self: &Arc<Self>,
        cx: &mut Ctx,
        ticket: Ticket,
    ) -> Result<TcpStream, TypedError> {
        let action = "accept on";
        self.wait_of(Limit::NONE).check_open(action)?;
        self.await_turn(cx, &ticket, Limit::NONE, action)?;
        loop {
            if self.closed.load(Ordering::SeqCst) {
                return Err(closed_error(&self.addr, action));
            }
            let Some(listener) = self.sock.get() else {
                return Err(closed_error(&self.addr, action));
            };
            match listener.accept() {
                Ok((stream, _)) => {
                    drop(listener);
                    if let Err(e) = prepare(&stream) {
                        // The connection cannot be handed over (it would be a blocking socket
                        // that stalls the interpreter thread), so it is closed here,
                        // explicitly, and this accept reports why. The peer sees the end of
                        // the stream at once; the connection is not left half open.
                        let _ = stream.shutdown(Shutdown::Both);
                        drop(stream);
                        return Err(fail(action, &self.addr, &e));
                    }
                    return Ok(stream);
                }
                Err(e) => match e.kind() {
                    ErrorKind::WouldBlock => {
                        match self.wait_ready(
                            cx,
                            listener,
                            poll::Dir::Read,
                            Limit::NONE,
                            action,
                            None,
                        )? {
                            // "Try again": the listener says it may have a connection.
                            Ended::Ready | Ended::TimedOut => {}
                            Ended::Closed => return Err(closed_error(&self.addr, action)),
                        }
                    }
                    // A connection that was reset before it was accepted: the next one.
                    ErrorKind::Interrupted
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::ConnectionReset => {}
                    _ => {
                        // Closing shuts the listener down first, which can make `accept` fail.
                        self.wait_of(Limit::NONE).check_open(action)?;
                        return Err(fail(action, &self.addr, &e));
                    }
                },
            }
        }
    }

    /// Stops listening: marks the listener closed, ends the accept that waits (its cell is
    /// resolved with `Closed`, and the poller's hold on the socket goes under its lock before
    /// this returns), and lets go of the socket. Never suspends, never fails. No operation holds
    /// a reference to the socket while it is suspended, so the descriptor is released, and the
    /// port free, when this returns (but for the instant of a system call that another thread
    /// is making: none, on the interpreter thread).
    pub(super) fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let listener = self.sock.take();
        if let Some(listener) = &listener {
            // Ends the listening at once where the system lets a shutdown do that (Linux).
            let _ = SockRef::from(&**listener).shutdown(Shutdown::Read);
        }
        let cell = lock_slots(&self.slots).read.take();
        let panic = cell.and_then(|cell| poll::fire_all(vec![(cell, poll::Why::Closed)]));
        self.accepts.wake();
        drop(listener);
        if let Some(panic) = panic {
            std::panic::resume_unwind(panic);
        }
    }
}

impl HostType for Listener {
    const NAME: &'static str = "Listener";

    fn describe(d: &mut TypeBuilder<Self>) {
        d.show(|l| format!("<Listener {}>", l.sh.addr));
        // The address it listens on, with the port the system picked for port 0.
        d.method("addr", [], |this: &Listener| this.sh.addr.clone());
        // Waits for the next connection. Closing the listener ends the wait with `Closed`. A
        // connection that arrives for a coroutine that is cancelled meanwhile is kept for
        // the next `accept`.
        d.method("accept", [], |cx: &mut Ctx, this: &Listener| {
            let sh = Arc::clone(&this.sh);
            sh.begin_call(cx);
            // As for a read: an accept that blocks the interpreter thread cannot wait for a
            // coroutine that holds its turn until it resumes.
            if !cx.can_suspend() && !sh.closed.load(Ordering::SeqCst) && sh.accepts.busy() {
                return Err(Kind::Other.error(format!(
                    "cannot accept on `{}`: an accept on this listener is already waiting in another coroutine, and it cannot finish while a `Drop` hook, a callback, or a `Show`, `Eq`, `Ord`, `Hash`, `Clone` or `next` that a built-in operation calls, waits (accept in the coroutine, or before that accept starts)",
                    sh.addr
                )));
            }
            let ticket = sh.accepts.ticket();
            let stream = sh.accept_call(cx, ticket)?;
            // A TLS listener's connection starts its session here and nothing more: the
            // handshake is done by the connection's own first call, so a client that connects
            // and says nothing cannot hold up the accepts.
            match &sh.tls {
                Some(server) => match server.session() {
                    Ok(session) => Ok(Conn::with_tls(stream, session)),
                    Err(e) => Err(e),
                },
                None => Ok(Conn::new(stream)),
            }
        });
        // Stops listening: the port is free again, and an `accept` that waits ends with
        // `Closed`. Connections already accepted are not touched; connections that still wait
        // in the system's backlog (nobody accepted them) are reset or see the end of the stream,
        // as the system does when a listening socket is closed. Closing twice is fine.
        d.method("close", [], |this: &Listener| this.sh.close());
    }
}

// ---- functions ----

/// `listen`, where every accepted connection runs TLS with the certificate of `server`.
pub(super) fn listen_tls(
    cx: &mut Ctx,
    addr: String,
    server: Arc<tls::Server>,
) -> Result<Listener, TypedError> {
    listen_with(cx, addr, Some(server))
}

pub(super) fn listen(cx: &mut Ctx, addr: String) -> Result<Listener, TypedError> {
    listen_with(cx, addr, None)
}

fn listen_with(
    cx: &mut Ctx,
    addr: String,
    tls: Option<Arc<tls::Server>>,
) -> Result<Listener, TypedError> {
    let what = addr.clone();
    cx.try_run_async_cancellable(move |_| {
        let mut addrs = resolve(&addr)?;
        // IPv4 first: `localhost` gives both, and IPv4 is what a client that asks for
        // `localhost` tries as well.
        addrs.sort_by_key(SocketAddr::is_ipv6);
        let mut first = None;
        for a in &addrs {
            let bound = bind(*a).and_then(|l| {
                let shown = l.local_addr()?.to_string();
                Ok((l, shown))
            });
            match bound {
                Ok((l, shown)) => {
                    return Ok(Listener {
                        sh: ListenShared::with_tls(l, shown, tls),
                    });
                }
                Err(e) => first = first.or(Some(e)),
            }
        }
        let e = first.expect("an address list is never empty");
        // The kind of a failed bind: a port that is not free is `AddrInUse` on every system.
        let (kind, message) = failure_as(kind_of_bind(&e), "listen on", &addr, &e);
        Err(kind.error(message))
    })
    .map_err(|why| no_thread("listen on", &what, &why))?
}
