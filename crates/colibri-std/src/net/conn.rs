use std::io::{self, ErrorKind, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

#[cfg(target_vendor = "apple")]
use socket2::SockRef;
use socket2::{Domain, Protocol, SockAddr, Socket, Type};

use colibri_runtime::{Bytes, Ctx, HostType, Ref, TypeBuilder, TypedError};

use super::addr::loopback_for;
use super::error::{Kind, fail, sent_note, write_failure};
use super::poll;
use super::reader::{
    MAX_DELIM, MAX_EXACT, MAX_LINE, Probe, Reader, bad_count, count_of_bytes, delim_probe,
    line_probe, take_line, take_until,
};
use super::tls;
use super::tls_api::{TlsClient, TlsServer};
use super::transport::{Step, Transport};
use super::turn::{
    Burst, Ended, Handle, Limit, Slots, Stop, Ticket, Turns, Wait, Waits, give_way, lock_slots,
};
use super::{ConnectSite, connect_timed_out, lookup};

/// The most one `send` is given, so that a deadline is noticed between sends. (A cancel is seen
/// only where the call suspends, a give-way included: a send that makes progress does not.)
pub(super) const SEND_CHUNK: usize = 256 * 1024;

// ---- sockets ----

/// Makes a socket from `listen` or `accept` ready for use: non-blocking (a socket accepted
/// from a non-blocking listener inherits that on some systems and not on others, so it is set
/// explicitly), small writes sent at once, and no SIGPIPE on Apple systems (Linux sends with
/// `MSG_NOSIGNAL` inside `std`).
pub(super) fn prepare(stream: &TcpStream) -> io::Result<()> {
    stream.set_nonblocking(true)?;
    // Small writes (a line, a header) go out at once instead of waiting for the ack of the one
    // before. A peer that has reset the connection already makes this fail on some systems,
    // and the first read or write reports the reset, which is what the script should see.
    let _ = stream.set_nodelay(true);
    #[cfg(target_vendor = "apple")]
    let _ = SockRef::from(stream).set_nosigpipe(true);
    Ok(())
}

/// A connect attempt that ended without a connection.
pub(super) enum Attempt {
    Io(io::Error),
    /// The deadline of the attempt came.
    TimedOut,
    /// The wait for the connection ended for another reason (the caller was cancelled, the
    /// poller stopped): the error to give.
    Failed(TypedError),
}

fn in_progress(e: &io::Error) -> bool {
    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) {
        return true;
    }
    match e.raw_os_error() {
        #[cfg(unix)]
        Some(code) => code == libc::EINPROGRESS,
        // WSAEINPROGRESS (a non-blocking connect that is under way is WSAEWOULDBLOCK, which
        // is `WouldBlock` above)
        #[cfg(windows)]
        Some(code) => code == 10036,
        _ => false,
    }
}

/// How a connect attempt started.
pub(super) enum Started {
    Connected(TcpStream),
    /// Under way: the socket is to be waited for (writable), and `SO_ERROR` read.
    Pending(Socket),
}

/// Starts a connect to one address without blocking: looks at the deadline, makes the socket and
/// calls `connect`. Nothing is waited for here.
pub(super) fn start_connect(
    addr: SocketAddr,
    deadline: Option<Instant>,
) -> Result<Started, Attempt> {
    // `listen("0.0.0.0:0")` followed by `connect(listener.addr())` is natural, and must work
    // everywhere: Windows refuses to connect to an unspecified address.
    let addr = loopback_for(addr);
    // Looked at before the socket exists: a call that is late does nothing.
    if deadline.is_some_and(|d| Instant::now() >= d) {
        return Err(Attempt::TimedOut);
    }
    let sock = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))
        .map_err(Attempt::Io)?;
    sock.set_nonblocking(true).map_err(Attempt::Io)?;
    #[cfg(target_vendor = "apple")]
    let _ = sock.set_nosigpipe(true);
    let _ = sock.set_tcp_nodelay(true);
    match sock.connect(&SockAddr::from(addr)) {
        // Done at once, by what `connect` says; the same check as after a wait confirms it.
        Ok(()) => match is_connected(&sock) {
            Ok(true) => finished_connect(sock).map(Started::Connected),
            Ok(false) => Ok(Started::Pending(sock)),
            Err(e) => Err(Attempt::Io(e)),
        },
        Err(e) if in_progress(&e) => Ok(Started::Pending(sock)),
        Err(e) => Err(Attempt::Io(e)),
    }
}

/// How long a connect that is waited for may go without looking at `SO_ERROR`: some systems do
/// not report a failed connect as an event (old Windows, and a refusal that is still in progress
/// on macOS may not), so a wait is at most this long. One wake a second for a connect in flight,
/// never for an idle connection.
const CONNECT_RECHECK: Duration = Duration::from_secs(1);

/// Whether the connect of `sock` has completed, which is not the same as the socket being
/// readable or writable, and not to be read from `SO_ERROR` alone (it is 0 while the connect is
/// still under way). On Unix a socket that is not connected has no peer (`getpeername` fails
/// with `ENOTCONN`), and one that is connected has.
#[cfg(unix)]
fn is_connected(sock: &Socket) -> io::Result<bool> {
    match sock.peer_addr() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotConnected => Ok(false),
        Err(e) => Err(e),
    }
}

/// Windows differs: `getpeername` succeeds on a socket whose non-blocking connect is still under
/// way (it gives back the address that was passed to `connect`), so a peer address proves
/// nothing, and a connect that is going to be refused stays in that state for about two seconds
/// while the SYN is sent again. `SO_CONNECT_TIME` is what says: the seconds the socket has been
/// connected, or `0xFFFFFFFF` while it is not. Microsoft documents it for connection-oriented
/// sockets; that it answers for a plain non-blocking `connect` is what the Windows CI of this
/// project confirmed on the refused-connect tests. A socket that is not connected may also make
/// the call fail with `WSAENOTCONN`, which means "not yet" as well, and is no error of the connect.
#[cfg(windows)]
#[allow(unsafe_code)] // `getsockopt`
fn is_connected(sock: &Socket) -> io::Result<bool> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        SO_CONNECT_TIME, SOCKET_ERROR, SOL_SOCKET, WSAGetLastError, getsockopt,
    };
    let mut seconds: u32 = 0;
    let mut len = size_of::<u32>() as i32;
    // SAFETY: `seconds` is a valid `u32` for the call to write, `len` is its size and a valid
    // `i32` to read and write, and the socket is open.
    let r = unsafe {
        getsockopt(
            sock.as_raw_socket() as usize,
            SOL_SOCKET,
            SO_CONNECT_TIME,
            std::ptr::from_mut(&mut seconds).cast::<u8>(),
            &mut len,
        )
    };
    if r == SOCKET_ERROR {
        // SAFETY: a plain call that reads the thread's last Winsock error.
        let code = unsafe { WSAGetLastError() };
        // WSAENOTCONN: not connected (yet), not a failure of the connect.
        return if code == 10057 {
            Ok(false)
        } else {
            Err(io::Error::from_raw_os_error(code))
        };
    }
    Ok(seconds != u32::MAX)
}

/// How long a connect that is waited for pauses after a wake that said "ready" but found it
/// neither failed nor connected (a state that the systems do not seem to have; if one had it,
/// a one-shot wait that is ready at once would otherwise spin): a timer, never the socket, so
/// that such a connect costs twenty wakes a second at most, and the deadline ends it.
pub(super) const CONNECT_PAUSE: Duration = Duration::from_millis(50);

/// The socket of a connect that has ended, as a stream, or the error it ended with.
fn finished_connect(sock: Socket) -> Result<TcpStream, Attempt> {
    if let Some(e) = sock.take_error().map_err(Attempt::Io)? {
        return Err(Attempt::Io(e));
    }
    Ok(sock.into())
}

/// Waits (suspended) for a connect that `start_connect` left under way: until the socket is
/// writable, a failure shows in `SO_ERROR`, or `deadline` (the attempt's) comes. The wait ends at
/// least every `CONNECT_RECHECK`, and what the socket says is looked at before the deadline is,
/// whatever woke the call. The socket is the call's own: a cancel ends the wait, the poller lets
/// go of it, and it is closed when this call is left, which withdraws a connect that was under
/// way. Nothing connects in the background.
pub(super) fn finish_connect(
    cx: &mut Ctx,
    site: &ConnectSite,
    sock: Arc<Socket>,
    deadline: Option<Instant>,
) -> Result<TcpStream, Attempt> {
    loop {
        let recheck = Instant::now() + CONNECT_RECHECK;
        let limit = Limit {
            deadline: Some(deadline.map_or(recheck, |d| d.min(recheck))),
            timeout: Duration::ZERO,
        };
        let woke = match site.wait_ready(
            cx,
            Arc::clone(&sock),
            poll::Dir::Write,
            limit,
            "connect to",
            None,
        ) {
            Ok(woke @ (Ended::Ready | Ended::TimedOut)) => woke,
            Ok(Ended::Closed) => {
                return Err(Attempt::Failed(Kind::Other.error(format!(
                    "cannot connect to `{}`: the wait was stopped",
                    site.name
                ))));
            }
            Err(e) => return Err(Attempt::Failed(e)),
        };
        // What a wake proves: nothing by itself (the recheck is a timer, a "ready" is "try
        // again"). What the socket says does: a failure shows in `SO_ERROR` (read first), and a
        // connect that has completed is told by `is_connected`, not by the wake. Anything else
        // is a connect still under way, and the wait is armed again.
        if let Some(e) = sock.take_error().map_err(Attempt::Io)? {
            return Err(Attempt::Io(e));
        }
        if is_connected(&sock).map_err(Attempt::Io)? {
            break;
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(Attempt::TimedOut);
        }
        if matches!(woke, Ended::Ready) {
            // "Ready" with the connect neither failed nor done: not to be spun on.
            let until = Instant::now() + CONNECT_PAUSE;
            site.pause(cx, deadline.map_or(until, |d| d.min(until)))
                .map_err(Attempt::Failed)?;
        }
    }
    // The poller's reference went with the resolved cell, before this call resumed.
    let sock = match Arc::try_unwrap(sock) {
        Ok(sock) => sock,
        // Never so by what is said above; if it were, the socket is duplicated, and a system
        // that cannot (out of descriptors) is an error of the connect and not a panic.
        Err(shared) => shared.try_clone().map_err(Attempt::Io)?,
    };
    Ok(sock.into())
}

// ---- connections ----

pub(super) struct Shared {
    pub(super) sock: Handle<Transport>,
    closed: AtomicBool,
    /// A write stopped with some of its data sent and some not: the stream is out of step, and
    /// every later write fails (`BrokenPipe`). Reads are not affected.
    write_broken: AtomicBool,
    /// Set when a shutdown of the writing end was scheduled behind a write (see
    /// `schedule_shutdown`): a write that a hook makes after that must fail as one after
    /// `close_write` does, and cannot wait behind the shutdown for the write ahead of it.
    shutdown_scheduled: AtomicBool,
    /// Test builds: how many sends the write loop has begun (a test that closes from another
    /// thread asks whether the writer was in a send).
    #[cfg(test)]
    pub(super) send_attempts: AtomicUsize,
    /// Nanoseconds; 0 means no timeout.
    pub(super) timeout_ns: AtomicU64,
    /// The longest line `read_line` takes (`set_line_limit`), read at each look of a call.
    line_limit: AtomicUsize,
    pub(super) reader: Mutex<Reader>,
    pub(super) reads: Arc<Turns>,
    pub(super) writes: Arc<Turns>,
    /// The gate of the TLS handshake: one call at a time drives it (see `ensure_handshake`).
    hs: Arc<Turns>,
    /// The waits that are armed with the poller for this connection, so that `close` can end them.
    slots: Arc<Mutex<Slots>>,
    /// How much the connection has done on the interpreter thread since a call on it suspended.
    pub(super) burst: Burst,
    pub(super) local: String,
    pub(super) peer: String,
}

impl Drop for Shared {
    /// The parked cells of the queues (a shutdown scheduled by `close_write` owns a ticket, which
    /// owns its queue) are let go of when the connection goes away, so that nothing keeps a
    /// queue alive in a cycle with itself.
    fn drop(&mut self) {
        self.reads.wake();
        self.writes.wake();
        self.hs.wake();
    }
}

/// A connection, from `net.connect` or `listener.accept()`. When the last reference to it goes
/// away the socket is closed.
pub(crate) struct Conn {
    pub(super) sh: Arc<Shared>,
}

impl Conn {
    /// Wraps a socket that `prepare` or `start_connect` / `finish_connect` has made ready.
    pub(super) fn new(stream: TcpStream) -> Conn {
        // The peer may be gone already; the address is then only for messages.
        let peer = stream
            .peer_addr()
            .map_or_else(|_| "unknown".to_string(), |a| a.to_string());
        let local = stream
            .local_addr()
            .map_or_else(|_| "unknown".to_string(), |a| a.to_string());
        Conn {
            sh: Arc::new(Shared {
                sock: Handle::new(Transport::plain(stream)),
                closed: AtomicBool::new(false),
                write_broken: AtomicBool::new(false),
                shutdown_scheduled: AtomicBool::new(false),
                #[cfg(test)]
                send_attempts: AtomicUsize::new(0),
                timeout_ns: AtomicU64::new(0),
                line_limit: AtomicUsize::new(MAX_LINE),
                reader: Mutex::new(Reader::new()),
                reads: Turns::new(),
                writes: Turns::new(),
                hs: Turns::new(),
                slots: Arc::new(Mutex::new(Slots::default())),
                burst: Burst::default(),
                local,
                peer,
            }),
        }
    }
}

impl Conn {
    /// A connection that runs TLS from the first byte, as the server (an accepted socket). The
    /// handshake is not driven here: the first read, write or `handshake` call does it, in the
    /// coroutine of the connection.
    pub(super) fn with_tls(stream: TcpStream, session: tls::Session) -> Conn {
        let conn = Conn::new(stream);
        if let Some(sock) = conn.sh.sock.get() {
            let started = sock.start_tls(session);
            debug_assert!(started, "a new connection runs no TLS yet");
        }
        conn
    }
}

impl Waits for Shared {
    fn flag(&self) -> &AtomicBool {
        &self.closed
    }
    fn label(&self) -> &str {
        &self.peer
    }
    fn slot_table(&self) -> &Arc<Mutex<Slots>> {
        &self.slots
    }
    fn budget(&self) -> &Burst {
        &self.burst
    }
}

impl Shared {
    /// The deadline a call made now has. Taken on the interpreter thread, when the method is
    /// called, so waiting for earlier calls counts against it.
    pub(super) fn limit(&self) -> Limit {
        let ns = self.timeout_ns.load(Ordering::SeqCst);
        let timeout = Duration::from_nanos(ns);
        Limit {
            deadline: (ns > 0)
                .then(|| Instant::now().checked_add(timeout))
                .flatten(),
            timeout,
        }
    }

    fn wait(&self, limit: Limit) -> Wait<'_> {
        Wait {
            closed: &self.closed,
            limit,
            name: &self.peer,
        }
    }

    fn lock_reader(&self) -> MutexGuard<'_, Reader> {
        self.reader.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A call on this connection begins. When the connection has done a burst without any call
    /// suspending (`MAX_BURST` bytes, `MAX_BURST_CALLS` calls), this one first gives the thread to
    /// the other coroutines once.
    fn begin_call(&self, cx: &mut Ctx) {
        if self.burst.begin_call() {
            give_way(cx);
        }
    }

    /// A write that cannot suspend (a `Drop` hook, a callback) blocks the interpreter thread, and
    /// a write that another coroutine has begun is sent by that coroutine when it runs again: it
    /// would wait for something that cannot happen while the thread is blocked. It is refused at
    /// once instead, as a read is. (`close_write` is not refused: it is scheduled.)
    fn refuse_behind_a_write(&self, cx: &mut Ctx, action: &str) -> Result<(), TypedError> {
        if !cx.can_suspend()
            && !self.closed.load(Ordering::SeqCst)
            && self.shutdown_scheduled.load(Ordering::SeqCst)
        {
            // Behind a scheduled shutdown the write would fail anyway: it fails now, with the
            // error of a write after `close_write`.
            let (kind, message) =
                write_failure(action, &self.peer, &io::Error::from(ErrorKind::BrokenPipe));
            return Err(kind.error(message));
        }
        if !cx.can_suspend() && !self.closed.load(Ordering::SeqCst) && self.writes.busy() {
            return Err(Kind::Other.error(format!(
                "cannot {action} `{}`: a write of this connection is already waiting in another coroutine, and it cannot finish while a `Drop` hook, a callback, or a `Show`, `Eq`, `Ord`, `Hash`, `Clone` or `next` that a built-in operation calls, waits (write in the coroutine, or before that write starts)",
                self.peer
            )));
        }
        Ok(())
    }

    /// The error of a timeout, for a call that had sent `sent` (`(done, total)`) if it is a write.
    pub(super) fn timeout_error(
        &self,
        limit: Limit,
        action: &str,
        sent: Option<(usize, usize)>,
    ) -> TypedError {
        self.wait(limit).stop_error(Stop::Timeout, action, sent)
    }

    fn closed_error(&self, action: &str, sent: Option<(usize, usize)>) -> TypedError {
        self.wait(Limit::NONE)
            .stop_error(Stop::Closed, action, sent)
    }

    /// Waits for the turn of `ticket`, then reads on the interpreter thread until `probe` says
    /// the buffer has what the call needs, and `take`s it. The socket is read where the call runs,
    /// so a coroutine that is cancelled while it waits has taken nothing: what has arrived stays
    /// in the buffer (and in the kernel) for the next read. `reader` and a reference to the
    /// socket are never held across a suspension, and the buffer that the socket is read into is
    /// let go on every way out, an unwinding cancel included.
    pub(super) fn read_call<R>(
        &self,
        cx: &mut Ctx,
        ticket: Ticket,
        limit: Limit,
        probe: impl Fn(&mut Reader) -> Probe,
        take: impl Fn(&mut Reader) -> Result<R, TypedError>,
    ) -> Result<R, TypedError> {
        let action = "read from";
        let _end = EndCall(self);
        self.await_turn(cx, &ticket, limit, action)?;
        // A read that has what it needs buffered returns at once and never gets here; one that
        // goes to the socket first sees to it that a TLS handshake is over.
        let mut tried = false;
        // After the deadline came one more try is made (data that arrived at the last moment is
        // not a timeout), and only then does the call time out.
        let mut final_try = false;
        // A wake that said "ready" is owed its try, whatever the clock says by the time this
        // coroutine runs again (the thread may have been busy past the deadline meanwhile).
        let mut owed = false;
        loop {
            // Closed first: what is buffered of a connection that was closed is not for anyone.
            if self.closed.load(Ordering::SeqCst) {
                return Err(self.closed_error(action, None));
            }
            let want = {
                let mut r = self.lock_reader();
                match probe(&mut r) {
                    Probe::Ready => return take(&mut r),
                    Probe::Failed(e) => return Err(e),
                    Probe::Pending(want) => want,
                }
            };
            if tried && !final_try && !owed && limit.late() {
                return Err(self.timeout_error(limit, action, None));
            }
            owed = false;
            self.ensure_handshake(cx, limit)?;
            let Some(sock) = self.sock.get() else {
                return Err(self.closed_error(action, None));
            };
            let growth = {
                let r = self.lock_reader();
                r.room_growth(want)
            };
            if growth > 0 {
                cx.reserve_memory(growth);
            }
            let read = {
                let mut r = self.lock_reader();
                let read = r.read_from(&mut &*sock, want);
                if let Ok(Ok(0)) = read {
                    r.eof = true;
                }
                read
            };
            tried = true;
            match read {
                Err(asked) => {
                    return Err(Kind::Other.error(format!(
                        "cannot {action} `{}`: not enough memory for {asked} more bytes",
                        self.peer
                    )));
                }
                Ok(Ok(n)) => {
                    final_try = false;
                    if self.burst.spend(n) {
                        // No reference to the socket while the coroutine is away: a close that
                        // runs meanwhile must release the descriptor.
                        drop(sock);
                        give_way(cx);
                    }
                }
                // Also what a TLS session says after many records with no data in them (a
                // peer can send session tickets without end): the thread goes to the others
                // once, and the deadline and a cancel are seen, before the next try.
                Ok(Err(e)) if e.kind() == ErrorKind::Interrupted => {
                    drop(sock);
                    give_way(cx);
                }
                Ok(Err(e)) if e.kind() == ErrorKind::WouldBlock => {
                    if final_try || limit.late() {
                        return Err(self.timeout_error(limit, action, None));
                    }
                    // A waiting read holds no room for reading (see `Reader::release`).
                    self.lock_reader().release();
                    match self.wait_ready(cx, sock, poll::Dir::Read, limit, action, None)? {
                        Ended::Ready => owed = true,
                        Ended::TimedOut => final_try = true,
                        Ended::Closed => return Err(self.closed_error(action, None)),
                    }
                }
                Ok(Err(e)) => {
                    // A closed connection reports the shutdown as an error of the socket.
                    if self.closed.load(Ordering::SeqCst) {
                        return Err(self.closed_error(action, None));
                    }
                    return Err(fail(action, &self.peer, &e));
                }
            }
        }
    }

    /// Sends `data`, behind the writes called before it. A write that stops with some of its
    /// data sent and some not (cancelled, out of time, failed) leaves the stream out of step,
    /// so it marks the write side broken: later writes fail with `BrokenPipe` and say why. A
    /// write that stopped before it sent anything changes nothing. The mark is made by a guard,
    /// so a cancel that unwinds the call makes it too.
    pub(super) fn write_call(
        &self,
        cx: &mut Ctx,
        ticket: Ticket,
        limit: Limit,
        data: &[u8],
    ) -> Result<(), TypedError> {
        let mut sent = SentGuard {
            broken: &self.write_broken,
            done: 0,
            total: data.len(),
            tls: self.is_tls(),
            ok: false,
        };
        let result = self.send_all(cx, &ticket, limit, data, &mut sent.done);
        sent.ok = result.is_ok();
        result
    }

    fn send_all(
        &self,
        cx: &mut Ctx,
        ticket: &Ticket,
        limit: Limit,
        data: &[u8],
        done: &mut usize,
    ) -> Result<(), TypedError> {
        let action = "write to";
        let total = data.len();
        self.wait(limit).check_open(action)?;
        self.await_turn(cx, ticket, limit, action)?;
        self.ensure_handshake(cx, limit)?;
        if self.write_broken.load(Ordering::SeqCst) {
            return Err(Kind::BrokenPipe.error(format!(
                "cannot write to `{}`: an earlier write stopped part way, so the stream is out of step (close the connection; reading still works)",
                self.peer
            )));
        }
        let mut tried = false;
        let mut final_try = false;
        // As in `read_call`: a wake that said "ready" is owed its try.
        let mut owed = false;
        while *done < total {
            if self.closed.load(Ordering::SeqCst) {
                return Err(self.closed_error(action, Some((*done, total))));
            }
            // Between every two sends, so a deadline does not wait for the end of a big write.
            // The first send is tried whatever the deadline says.
            if tried && !final_try && !owed && limit.late() {
                return Err(self.timeout_error(limit, action, Some((*done, total))));
            }
            owed = false;
            tried = true;
            let Some(sock) = self.sock.get() else {
                return Err(self.closed_error(action, Some((*done, total))));
            };
            let end = total.min(*done + SEND_CHUNK);
            let failed = |e: &io::Error| {
                let (kind, message) = write_failure(action, &self.peer, e);
                kind.error(format!("{message}{}", sent_note(Some((*done, total)))))
            };
            #[cfg(test)]
            self.send_attempts.fetch_add(1, Ordering::SeqCst);
            match (&*sock).write(&data[*done..end]) {
                Ok(0) => {
                    return Err(Kind::BrokenPipe.error(format!(
                        "cannot write to `{}`: the connection accepts no more data{}",
                        self.peer,
                        sent_note(Some((*done, total)))
                    )));
                }
                Ok(n) => {
                    *done += n;
                    final_try = false;
                    if self.burst.spend(n) {
                        drop(sock);
                        give_way(cx);
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if final_try || limit.late() {
                        return Err(self.timeout_error(limit, action, Some((*done, total))));
                    }
                    // No room at all: the wait ends when the socket says "try again", which is
                    // not a promise of room for the rest (a short send is followed by another
                    // send, not by a wait).
                    match self.wait_ready(
                        cx,
                        sock,
                        poll::Dir::Write,
                        limit,
                        action,
                        Some((*done, total)),
                    )? {
                        Ended::Ready => owed = true,
                        Ended::TimedOut => final_try = true,
                        Ended::Closed => {
                            return Err(self.closed_error(action, Some((*done, total))));
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => {
                    if self.closed.load(Ordering::SeqCst) {
                        return Err(self.closed_error(action, Some((*done, total))));
                    }
                    return Err(failed(&e));
                }
            }
        }
        // A TLS connection has taken the data into its session: it is sent, not just taken,
        // before this call returns, because nothing else would send it while the program waits
        // to read. A stop here leaves the stream out of step (see `SentGuard`), and says so.
        self.flush_wait(cx, limit, action, Some((*done, total)))
    }

    /// A call of `close_write` that has its turn: a TLS connection first sends what it holds
    /// and its `close_notify`, and only then is the writing end shut.
    pub(super) fn end_writing(&self, cx: &mut Ctx) -> Result<(), TypedError> {
        if self.is_tls() {
            let (action, limit) = ("close the writing end of", self.limit());
            self.ensure_handshake(cx, limit)?;
            if let Some(sock) = self.sock.get() {
                sock.begin_close_write();
            }
            self.flush_wait(cx, limit, action, None)?;
        }
        self.shut_write()
    }

    /// Whether the connection runs TLS.
    fn is_tls(&self) -> bool {
        self.sock.get().is_some_and(|sock| sock.tls().is_some())
    }

    /// Sends what the TLS session still holds for the socket, waiting for the socket to be
    /// writable as long as it takes (or until the deadline, the close, a cancel). Nothing to do
    /// for a plain connection, and no suspension when the socket takes it all.
    fn flush_wait(
        &self,
        cx: &mut Ctx,
        limit: Limit,
        action: &str,
        sent: Option<(usize, usize)>,
    ) -> Result<(), TypedError> {
        let mut final_try = false;
        loop {
            let Some(sock) = self.sock.get() else {
                return Err(self.closed_error(action, sent));
            };
            match sock.flush_out() {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if final_try {
                        return Err(self.timeout_error(limit, action, sent));
                    }
                    match self.wait_ready(cx, sock, poll::Dir::Write, limit, action, sent)? {
                        Ended::Ready => {}
                        Ended::TimedOut => final_try = true,
                        Ended::Closed => return Err(self.closed_error(action, sent)),
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => {
                    if self.closed.load(Ordering::SeqCst) {
                        return Err(self.closed_error(action, sent));
                    }
                    let (kind, message) = write_failure(action, &self.peer, &e);
                    return Err(kind.error(format!("{message}{}", sent_note(sent))));
                }
            }
        }
    }

    /// Sees to it that the TLS handshake of this connection is over before a read or write goes
    /// on, driving it itself when no other call does. Only one call drives it at a time (the
    /// others wait at the gate `hs`): the handshake waits for the socket in both directions,
    /// and the poller takes one wait for each direction of a socket, so two calls that both
    /// waited for "readable" would collide. A plain connection, and one whose handshake is done,
    /// pass at once.
    pub(super) fn ensure_handshake(&self, cx: &mut Ctx, limit: Limit) -> Result<(), TypedError> {
        let action = "complete the TLS handshake with";
        match self.sock.get() {
            Some(sock) if !sock.handshake_done() => {}
            _ => return Ok(()),
        }
        let ticket = self.hs.ticket();
        self.await_turn(cx, &ticket, limit, action)?;
        self.drive_handshake(cx, limit)
    }

    /// Drives the handshake until it is over. The caller holds the gate.
    fn drive_handshake(&self, cx: &mut Ctx, limit: Limit) -> Result<(), TypedError> {
        let action = "complete the TLS handshake with";
        let mut final_try = false;
        loop {
            if self.closed.load(Ordering::SeqCst) {
                return Err(self.closed_error(action, None));
            }
            let Some(sock) = self.sock.get() else {
                return Err(self.closed_error(action, None));
            };
            let dir = match sock.handshake_step() {
                Ok(Step::Done) => return Ok(()),
                Ok(Step::NeedRead) => poll::Dir::Read,
                Ok(Step::NeedWrite) => poll::Dir::Write,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    if self.closed.load(Ordering::SeqCst) {
                        return Err(self.closed_error(action, None));
                    }
                    return Err(fail(action, &self.peer, &e));
                }
            };
            if final_try {
                return Err(self.timeout_error(limit, action, None));
            }
            match self.wait_ready(cx, sock, dir, limit, action, None)? {
                Ended::Ready => {}
                Ended::TimedOut => final_try = true,
                Ended::Closed => return Err(self.closed_error(action, None)),
            }
        }
    }

    /// Starts TLS on this connection and, when `wait`, completes the handshake. Only a
    /// connection that is quiet can take it: no unread bytes (they would be plaintext of the
    /// old protocol, or bytes of the handshake), no read or write in flight, not TLS already.
    pub(super) fn start_tls(
        &self,
        cx: &mut Ctx,
        session: tls::Session,
        wait: bool,
    ) -> Result<(), TypedError> {
        let action = "start TLS on";
        self.wait(Limit::NONE).check_open(action)?;
        {
            let (Some(_reading), Some(_writing)) =
                (self.reads.immediate(), self.writes.immediate())
            else {
                return Err(Kind::Other.error(format!(
                    "cannot {action} `{}`: a read or a write of this connection is still waiting (start TLS between two requests, when nothing else uses the connection)",
                    self.peer
                )));
            };
            if !self.lock_reader().available().is_empty() {
                return Err(Kind::Other.error(format!(
                    "cannot {action} `{}`: bytes were read from it and not taken yet (read the whole answer to the command that starts TLS first)",
                    self.peer
                )));
            }
            let Some(sock) = self.sock.get() else {
                return Err(self.closed_error(action, None));
            };
            if !sock.start_tls(session) {
                return Err(Kind::Other.error(format!(
                    "cannot {action} `{}`: it runs TLS already",
                    self.peer
                )));
            }
        }
        if wait {
            let limit = self.limit();
            self.ensure_handshake(cx, limit)?;
        }
        Ok(())
    }

    /// Takes a place in the write order for the shutdown of the writing end, and returns: the
    /// shutdown is made when the turn comes, by whoever passes the turn on (the drop of the
    /// ticket ahead, on the interpreter thread), and a closed connection skips it. This is what
    /// `close_write` does where it cannot wait for the writes ahead; a shutdown that fails then
    /// has nobody to tell (`NotConnected` is ignored anyway). The queue is the one thing the
    /// parked cell keeps alive; the connection is only reached through a weak reference, so a
    /// connection that goes away with the shutdown still scheduled is not kept alive by it.
    pub(super) fn schedule_shutdown(self: &Arc<Self>) {
        self.shutdown_scheduled.store(true, Ordering::SeqCst);
        let ticket = self.writes.ticket();
        let (turns, id) = (Arc::clone(&self.writes), ticket.id);
        let sh = Arc::downgrade(self);
        let cell = poll::Cell::new(move |why| {
            // Dropped at the end: the turn goes on to the next write, after the shutdown.
            let _ticket = ticket;
            if why == poll::Why::Turn
                && let Some(sh) = sh.upgrade()
                && !sh.closed.load(Ordering::SeqCst)
            {
                let _ = sh.shut_write();
            }
        });
        turns.park_at(id, &cell);
    }

    /// Shuts the writing end down, whoever is ahead of it in the queue having finished.
    fn shut_write(&self) -> Result<(), TypedError> {
        let action = "close the writing end of";
        self.wait(Limit::NONE).check_open(action)?;
        if let Some(sock) = self.sock.get() {
            // TLS: `close_notify` first, and one try to send it (`close_write` waits for it).
            sock.begin_close_write();
            let _ = sock.flush_out();
            match sock.shutdown(Shutdown::Write) {
                Ok(()) => {}
                // The peer is gone already: there is nothing left to tell it.
                Err(e) if e.kind() == ErrorKind::NotConnected => {}
                Err(e) => return Err(fail(action, &self.peer, &e)),
            }
        }
        Ok(())
    }

    /// Closes the connection: marks it closed, shuts the socket down, lets go of the socket,
    /// ends the waits that are armed with the poller (their cells are resolved with `Closed`, and
    /// the poller's hold on the socket goes under its lock before this returns) and wakes everything
    /// that waits for a turn. It returns at once and never fails. The descriptor is released by the
    /// time it returns, because no operation holds a reference to the socket while it is
    /// suspended.
    pub(super) fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some(sock) = self.sock.take() {
            sock.close();
        }
        let cells = {
            let mut slots = lock_slots(&self.slots);
            [slots.read.take(), slots.write.take()]
        };
        let cells = cells
            .into_iter()
            .flatten()
            .map(|cell| (cell, poll::Why::Closed))
            .collect();
        let panic = poll::fire_all(cells);
        self.reads.wake();
        self.writes.wake();
        self.hs.wake();
        if let Some(panic) = panic {
            std::panic::resume_unwind(panic);
        }
    }
}

/// Lets go of the buffer the socket is read into, when a read call is over, however it is over
/// (the buffer is for the length of one call: a connection that is idle holds none, 1,000 of them
/// would hold 64 MB, and one call over a trickle of single bytes still zero-fills it only once).
struct EndCall<'a>(&'a Shared);

impl Drop for EndCall<'_> {
    fn drop(&mut self) {
        self.0.lock_reader().end_call();
    }
}

/// Marks the write side broken when a write ends with some of its data sent and some not,
/// whether it returned an error or was unwound by a cancel.
struct SentGuard<'a> {
    broken: &'a AtomicBool,
    done: usize,
    total: usize,
    /// A TLS connection counts as done what its session took, and sends it at the end of the
    /// call: one that stops after taking it all (the last send ran out of time, was cancelled)
    /// has sent part of it, and the rest goes out ahead of the next write.
    tls: bool,
    ok: bool,
}

impl Drop for SentGuard<'_> {
    fn drop(&mut self) {
        if !self.ok && self.done > 0 && (self.done < self.total || self.tls) {
            self.broken.store(true, Ordering::SeqCst);
        }
    }
}

/// Runs a read of `this` on the interpreter thread: at once when the buffer has what it needs
/// and no earlier read waits; otherwise behind the reads called before it, suspending whenever
/// the socket has nothing to read. `probe` says whether the buffer is enough, `take` takes the
/// result out of it.
pub(super) fn on_read<R>(
    cx: &mut Ctx,
    this: &Conn,
    probe: impl Fn(&mut Reader) -> Probe,
    take: impl Fn(&mut Reader) -> Result<R, TypedError>,
) -> Result<R, TypedError> {
    on_read_with(cx, this, None, probe, take)
}

/// `on_read` with the deadline given by the caller (`None`: the connection's timeout, counted
/// from now). A caller that reads several times for one call of its own (a receive that steps
/// over pings) gives the same `Limit` to each, so the call as a whole has one deadline.
pub(super) fn on_read_with<R>(
    cx: &mut Ctx,
    this: &Conn,
    limit: Option<Limit>,
    probe: impl Fn(&mut Reader) -> Probe,
    take: impl Fn(&mut Reader) -> Result<R, TypedError>,
) -> Result<R, TypedError> {
    let sh = Arc::clone(&this.sh);
    sh.begin_call(cx);
    if !sh.closed.load(Ordering::SeqCst)
        && let Some(_turn) = sh.reads.immediate()
    {
        let mut r = sh.lock_reader();
        match probe(&mut r) {
            Probe::Ready => return take(&mut r),
            Probe::Failed(e) => return Err(e),
            Probe::Pending(_) => {}
        }
    }
    // A read that cannot suspend (a `Drop` hook, a callback) blocks the interpreter thread, so a
    // coroutine that waits ahead of it can never resume and give up its turn: the two would wait
    // for each other for ever. It is refused instead.
    if !cx.can_suspend() && !sh.closed.load(Ordering::SeqCst) && sh.reads.busy() {
        return Err(Kind::Other.error(format!(
            "cannot read from `{}`: a read of this connection is already waiting in another coroutine, and it cannot finish while a `Drop` hook, a callback, or a `Show`, `Eq`, `Ord`, `Hash`, `Clone` or `next` that a built-in operation calls, waits (read in the coroutine, or before that read starts)",
            sh.peer
        )));
    }
    let ticket = sh.reads.ticket();
    let limit = limit.unwrap_or_else(|| sh.limit());
    sh.read_call(cx, ticket, limit, probe, take)
}

/// Runs a write of `this` on the interpreter thread, behind the writes called before it,
/// suspending whenever the socket takes no more.
pub(super) fn on_write(cx: &mut Ctx, this: &Conn, data: Bytes) -> Result<(), TypedError> {
    on_write_with(cx, this, None, data)
}

/// `on_write` with the deadline given by the caller (`None`: the connection's timeout, counted
/// from now): a pong that a receive sends has the receive's deadline, a close frame the close
/// timeout.
pub(super) fn on_write_with(
    cx: &mut Ctx,
    this: &Conn,
    limit: Option<Limit>,
    data: Bytes,
) -> Result<(), TypedError> {
    let sh = Arc::clone(&this.sh);
    sh.begin_call(cx);
    sh.refuse_behind_a_write(cx, "write to")?;
    let ticket = sh.writes.ticket();
    let limit = limit.unwrap_or_else(|| sh.limit());
    sh.write_call(cx, ticket, limit, &data)
}

impl HostType for Conn {
    const NAME: &'static str = "Conn";

    fn describe(d: &mut TypeBuilder<Self>) {
        d.show(|c| format!("<Conn {} -> {}>", c.sh.local, c.sh.peer));
        // Up to `n` bytes: waits until at least one is there, and gives empty bytes at the end
        // of the stream.
        d.method("read", ["n"], |cx: &mut Ctx, this: &Conn, n: i64| {
            let Ok(n) = usize::try_from(n) else {
                return Err(bad_count(&this.sh.peer, "read from", n));
            };
            on_read(
                cx,
                this,
                move |r| {
                    if n == 0 || r.eof || !r.available().is_empty() {
                        Probe::Ready
                    } else {
                        Probe::Pending(0)
                    }
                },
                move |r| {
                    let have = r.available().len().min(n);
                    Ok(Bytes(if have == 0 { Vec::new() } else { r.take(have) }))
                },
            )
        });
        // Exactly `n` bytes, or `UnexpectedEnd` when the stream ends first.
        d.method("read_exact", ["n"], |cx: &mut Ctx, this: &Conn, n: i64| {
            let Ok(n) = usize::try_from(n) else {
                return Err(bad_count(&this.sh.peer, "read from", n));
            };
            if n > MAX_EXACT {
                return Err(Kind::Other.error(format!(
                    "cannot read from `{}`: {n} bytes at once is too many (read in pieces of at most {MAX_EXACT})",
                    this.sh.peer
                )));
            }
            let peer = this.sh.peer.clone();
            on_read(
                cx,
                this,
                move |r| {
                    let have = r.available().len();
                    if have >= n {
                        Probe::Ready
                    } else if r.eof {
                        Probe::Failed(Kind::UnexpectedEnd.error(format!(
                            "cannot read {} from `{peer}`: the stream ended after {have} ({})",
                            count_of_bytes(n),
                            match have {
                                0 => "nothing is left to read".to_string(),
                                1 => "the 1 byte stays readable with `read`".to_string(),
                                _ => format!("the {have} bytes stay readable with `read`"),
                            }
                        )))
                    } else {
                        Probe::Pending(n - have)
                    }
                },
                move |r| Ok(Bytes(r.take(n))),
            )
        });
        // The next line without its `\n` or `\r\n`, or `none` at the end of the stream.
        d.method("read_line", [], |cx: &mut Ctx, this: &Conn| {
            // The limit is read at each look, so a `set_line_limit` made while this call waits
            // applies from its next look.
            let (a, b) = (Arc::clone(&this.sh), Arc::clone(&this.sh));
            let res = on_read(
                cx,
                this,
                move |r| line_probe(r, &a.peer, a.line_limit.load(Ordering::SeqCst)),
                move |r| take_line(r, &b.peer, b.line_limit.load(Ordering::SeqCst)),
            );
            if let Ok(Some(ref line)) = res {
                cx.reserve_memory(line.len());
            }
            res
        });
        // The bytes before the next `delim`, which is taken off the stream with them; `none`
        // at the end of the stream with nothing pending; `LineTooLong` when `max` bytes
        // (counted before the delimiter) are passed without it.
        d.method(
            "read_until",
            ["delim", "max"],
            |cx: &mut Ctx, this: &Conn, delim: Bytes, max: i64| {
                if delim.0.is_empty() {
                    return Err(Kind::Other.error(format!(
                        "cannot read from `{}`: the delimiter is empty (give at least one byte)",
                        this.sh.peer
                    )));
                }
                if delim.0.len() > MAX_DELIM {
                    return Err(Kind::Other.error(format!(
                        "cannot read from `{}`: the delimiter has {} bytes, and at most {MAX_DELIM} are allowed",
                        this.sh.peer,
                        delim.0.len()
                    )));
                }
                let max = match usize::try_from(max) {
                    Ok(m) if m <= MAX_EXACT => m,
                    _ => {
                        return Err(Kind::Other.error(format!(
                            "cannot read from `{}`: {max} is not a limit for the bytes before the delimiter (use 0 to {MAX_EXACT})",
                            this.sh.peer
                        )));
                    }
                };
                let a = Arc::new(delim.0);
                let (p1, p2) = (this.sh.peer.clone(), this.sh.peer.clone());
                let a2 = Arc::clone(&a);
                on_read(
                    cx,
                    this,
                    move |r| delim_probe(r, &a, max, &p1),
                    move |r| take_until(r, &a2, max, &p2),
                )
            },
        );
        // Writes all of `text`, or fails (a failure may leave part of it written).
        d.method(
            "write",
            ["text"],
            |cx: &mut Ctx, this: &Conn, text: String| on_write(cx, this, Bytes(text.into_bytes())),
        );
        d.method(
            "write_bytes",
            ["data"],
            |cx: &mut Ctx, this: &Conn, data: Bytes| on_write(cx, this, data),
        );
        // Closes both directions and releases the socket. Anything waiting on this
        // connection ends with `Closed`. Closing twice is fine. Never waits for anything and
        // never fails.
        d.method("close", [], |this: &Conn| this.sh.close());
        // Tells the peer that nothing more comes (it reads the end of the stream) and keeps
        // reading possible. It takes its turn behind the writes called before it, so a write
        // that is still on its way is sent whole first; with none queued it is done at once. From
        // a hook or callback behind another coroutine's write it is scheduled and returns `Ok` at
        // once ("scheduled": a shutdown error then has nowhere to go).
        d.method("close_write", [], |cx: &mut Ctx, this: &Conn| {
            let sh = Arc::clone(&this.sh);
            let action = "close the writing end of";
            sh.begin_call(cx);
            sh.wait(Limit::NONE).check_open(action)?;
            if let Some(_turn) = sh.writes.immediate() {
                return sh.end_writing(cx);
            }
            if !cx.can_suspend() {
                // A hook or callback cannot wait for the writes ahead (they are sent by the
                // coroutines that began them): the shutdown takes its place in the order and
                // happens when its turn comes.
                sh.schedule_shutdown();
                return Ok(());
            }
            let ticket = sh.writes.ticket();
            let limit = sh.limit();
            sh.await_turn(cx, &ticket, limit, action)?;
            // Whether the writes before it were sent whole, cut short or failed, the writing end
            // is shut: it is the one way left to tell the peer that no more comes (a cut write
            // left a half message, which the peer should not wait on).
            sh.end_writing(cx)
        });
        // The same call for a TLS connection: starts TLS on a connection that is open and
        // quiet (STARTTLS), as the client of `server_name`. It returns when the handshake is
        // over, within the connection's timeout.
        d.method(
            "start_tls",
            ["server_name", "config"],
            |cx: &mut Ctx, this: &Conn, server_name: String, config: Ref<TlsClient>| {
                let client = config.client();
                drop(config);
                let session = client.session(&server_name)?;
                this.sh.start_tls(cx, session, true)
            },
        );
        // STARTTLS as the server: TLS with the certificate of `config`.
        d.method(
            "accept_tls",
            ["config"],
            |cx: &mut Ctx, this: &Conn, config: Ref<TlsServer>| {
                let server = config.server();
                drop(config);
                let session = server.session()?;
                this.sh.start_tls(cx, session, true)
            },
        );
        // Waits until the TLS handshake is over: a connection from `listen_tls` does it with
        // its first read or write otherwise.
        d.method("handshake", [], |cx: &mut Ctx, this: &Conn| {
            let sh = Arc::clone(&this.sh);
            let action = "complete the TLS handshake with";
            sh.wait(Limit::NONE).check_open(action)?;
            if !sh.is_tls() {
                return Err(Kind::Other.error(format!(
                    "cannot {action} `{}`: the connection does not run TLS (see `net.connect_tls` and `start_tls`)",
                    sh.peer
                )));
            }
            let limit = sh.limit();
            sh.ensure_handshake(cx, limit)
        });
        // Whether the connection runs TLS (a handshake that is not over yet counts).
        d.method("is_tls", [], |this: &Conn| this.sh.is_tls());
        // The most bytes `read_line` takes before its end of line; read at each look of a call.
        d.method("set_line_limit", ["bytes"], |cx: &mut Ctx, this: &Conn, bytes: i64| {
            match usize::try_from(bytes) {
                Ok(n) if (1..=MAX_EXACT).contains(&n) => {
                    this.sh.line_limit.store(n, Ordering::SeqCst);
                }
                _ => cx.raise(format!(
                    "net.Conn.set_line_limit: {bytes} is not a line limit (use 1 to {MAX_EXACT} bytes)"
                )),
            }
        });
        d.method("local_addr", [], |this: &Conn| this.sh.local.clone());
        d.method("peer_addr", [], |this: &Conn| this.sh.peer.clone());
        // Seconds each later read or write may take altogether, counted from the call; `0`
        // for no limit. A read or write that runs out ends with `Timeout`; the connection
        // stays usable, except after a write that had sent only part of its data.
        d.method("set_timeout", ["seconds"], |cx: &mut Ctx, this: &Conn, seconds: f64| {
            if !seconds.is_finite() || seconds < 0.0 {
                cx.raise(format!(
                    "net.Conn.set_timeout: {seconds} is not a number of seconds (it must be finite and not negative; 0 means no timeout)"
                ));
            }
            let ns = Duration::try_from_secs_f64(seconds)
                .map_or(u64::MAX, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
            // A timeout too small to measure would turn the limit off: round up.
            let ns = if seconds > 0.0 { ns.max(1) } else { 0 };
            this.sh.timeout_ns.store(ns, Ordering::SeqCst);
        });
    }
}

/// When the attempt at the next address must end: its share of the time left until `deadline`,
/// which is all of it for the last address. `remaining` counts the addresses not tried yet,
/// this one included.
pub(super) fn attempt_deadline(
    now: Instant,
    deadline: Option<Instant>,
    remaining: usize,
) -> Option<Instant> {
    let deadline = deadline?;
    let share = u32::try_from(remaining.max(1)).unwrap_or(u32::MAX);
    Some(now + deadline.saturating_duration_since(now) / share)
}

/// Opens a connection to `addr`, trying every address it resolves to. `timeout` limits the
/// whole call (the lookup and every attempt); without one the system's own limit applies. It
/// runs on the interpreter thread: the lookup and each attempt suspend the coroutine, and where
/// nothing can suspend (a `Drop` hook, a callback) the call blocks the thread on the same
/// completions.
pub(super) fn connect(
    cx: &mut Ctx,
    addr: String,
    timeout: Option<Duration>,
) -> Result<Conn, TypedError> {
    // Counted from the call.
    let deadline = timeout.and_then(|t| Instant::now().checked_add(t));
    let site = ConnectSite::new(&addr);
    let addrs = lookup(cx, &site, &addr, deadline, timeout)?;
    let mut first = None;
    let count = addrs.len();
    for (i, a) in addrs.into_iter().enumerate() {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(connect_timed_out(&addr, timeout));
        }
        // Each address gets a fair share of what is left, so that one that does not answer
        // cannot use the whole budget while the next one would have connected at once.
        let attempt = attempt_deadline(Instant::now(), deadline, count - i);
        let result = match start_connect(a, attempt) {
            Ok(Started::Connected(stream)) => Ok(stream),
            Ok(Started::Pending(sock)) => finish_connect(cx, &site, Arc::new(sock), attempt),
            Err(e) => Err(e),
        };
        match result {
            Ok(stream) => return Ok(Conn::new(stream)),
            Err(Attempt::TimedOut) => {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    return Err(connect_timed_out(&addr, timeout));
                }
                first = first.or(Some(io::Error::from(ErrorKind::TimedOut)));
            }
            Err(Attempt::Failed(e)) => return Err(e),
            Err(Attempt::Io(e)) => first = first.or(Some(e)),
        }
    }
    let e = first.expect("an address list is never empty");
    Err(fail("connect to", &addr, &e))
}

/// `connect` and then the TLS handshake as the client of the host in `addr` (an IP address is
/// checked against the certificate's IP names). `timeout` limits the connect and the handshake
/// together; without one only the system's limit on the connect applies (set one with
/// `connect_timeout`, `set_timeout` and `start_tls` for the script's own call). A handshake that
/// fails closes the connection.
pub(super) fn connect_tls(
    cx: &mut Ctx,
    addr: String,
    client: &tls::Client,
    timeout: Option<Duration>,
) -> Result<Conn, TypedError> {
    let (host, _) = super::addr::split_addr(&addr)?;
    let session = client.session(host)?;
    let deadline = timeout.and_then(|t| Instant::now().checked_add(t));
    let conn = connect(cx, addr, timeout)?;
    if let Some(deadline) = deadline {
        let left = deadline.saturating_duration_since(Instant::now());
        let ns = u64::try_from(left.as_nanos()).unwrap_or(u64::MAX).max(1);
        conn.sh.timeout_ns.store(ns, Ordering::SeqCst);
    }
    let started = conn.sh.start_tls(cx, session, true);
    conn.sh.timeout_ns.store(0, Ordering::SeqCst);
    if let Err(e) = started {
        conn.sh.close();
        return Err(e);
    }
    Ok(conn)
}
