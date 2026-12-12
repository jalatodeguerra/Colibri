//! What a connection reads and writes: a TCP stream, and, once TLS is started on it, the TLS
//! session that sits between the program and the stream.
//!
//! The poller waits for the readiness of the *socket*, so the `Transport` is the poller's
//! source (it gives the descriptor of the stream) and the object every call holds a reference
//! to. A plain connection reads and writes the stream directly. A TLS connection goes through
//! its [`tls::Session`]: the same non-blocking calls, which answer `WouldBlock` when the socket
//! has to be waited for, so the waiting code of `Conn` is the same for both. TLS is switched
//! on once, by a `OnceLock`, so that `start_tls` on a connection that is open changes nothing
//! the poller holds (the `Arc<Transport>` is the same one).

use std::io::{self, Write};
use std::mem::MaybeUninit;
use std::net::{Shutdown, TcpStream};
use std::ops::Deref;
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
#[cfg(windows)]
use std::os::windows::io::{AsRawSocket, AsSocket, BorrowedSocket, RawSocket};
use std::sync::OnceLock;

use super::reader::Recv;
use super::tls;

/// The most plaintext one TLS read call hands to the reader: one TLS record.
const RECORD: usize = 16 * 1024;

/// What a handshake needs next, as the session says it.
pub(super) enum Step {
    Done,
    #[cfg_attr(
        not(feature = "tls"),
        expect(dead_code, reason = "only a TLS session asks to wait")
    )]
    NeedRead,
    #[cfg_attr(
        not(feature = "tls"),
        expect(dead_code, reason = "only a TLS session asks to wait")
    )]
    NeedWrite,
}

pub(super) struct Transport {
    stream: TcpStream,
    tls: OnceLock<tls::Session>,
}

impl Transport {
    pub(super) fn plain(stream: TcpStream) -> Transport {
        Transport {
            stream,
            tls: OnceLock::new(),
        }
    }

    /// The TLS session of this connection, once one was started.
    pub(super) fn tls(&self) -> Option<&tls::Session> {
        self.tls.get()
    }

    /// Starts TLS on this connection. `false` when it already has it.
    pub(super) fn start_tls(&self, session: tls::Session) -> bool {
        self.tls.set(session).is_ok()
    }

    /// Whether the handshake is over (a plain connection has none).
    pub(super) fn handshake_done(&self) -> bool {
        self.tls().is_none_or(tls::Session::is_done)
    }

    /// Moves the handshake along as far as the socket allows.
    pub(super) fn handshake_step(&self) -> io::Result<Step> {
        match self.tls() {
            Some(session) => session.step(&self.stream),
            None => Ok(Step::Done),
        }
    }

    /// Queues the `close_notify` of a TLS connection: its writing end is over. Nothing for a
    /// plain one.
    pub(super) fn begin_close_write(&self) {
        if let Some(session) = self.tls() {
            session.close_write();
        }
    }

    /// Ends one or both directions at the TCP level (a TLS connection should have sent its
    /// `close_notify` before).
    pub(super) fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.stream.shutdown(how)
    }

    /// Sends what the TLS layer still holds for the socket; nothing to do for a plain one.
    /// `WouldBlock` means the socket must be waited for (writable).
    pub(super) fn flush_out(&self) -> io::Result<()> {
        match self.tls() {
            Some(session) => session.flush(&self.stream),
            None => Ok(()),
        }
    }

    /// What `close` does before the descriptor goes: a TLS connection says goodbye
    /// (`close_notify`, once, without waiting), then both directions are shut down.
    pub(super) fn close(&self) {
        if let Some(session) = self.tls() {
            session.say_goodbye(&self.stream);
        }
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

/// Everything of the stream that is not read or write (`peek`, `set_nodelay`, ...), for the
/// code that looks at the socket itself.
impl Deref for Transport {
    type Target = TcpStream;
    fn deref(&self) -> &TcpStream {
        &self.stream
    }
}

#[cfg(unix)]
impl AsFd for Transport {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

#[cfg(unix)]
impl AsRawFd for Transport {
    fn as_raw_fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }
}

#[cfg(windows)]
impl AsSocket for Transport {
    fn as_socket(&self) -> BorrowedSocket<'_> {
        self.stream.as_socket()
    }
}

#[cfg(windows)]
impl AsRawSocket for Transport {
    fn as_raw_socket(&self) -> RawSocket {
        self.stream.as_raw_socket()
    }
}

// SAFETY: a plain connection delegates to the `Recv` of the stream, which writes the bytes it
// returns the count of; a TLS one copies the `n` bytes it returns the count of into the start
// of `buf` (each through `MaybeUninit::write`). Its `n` comes from a safe `Read` of at most
// `room <= buf.len()` bytes; one above that is not written in full and is refused by the panic
// of `read_from`, as the trait allows.
#[allow(unsafe_code)]
unsafe impl Recv for &Transport {
    fn recv(&mut self, buf: &mut [MaybeUninit<u8>]) -> io::Result<usize> {
        let Some(session) = self.tls() else {
            return (&self.stream).recv(buf);
        };
        let mut record = [0u8; RECORD];
        let room = buf.len().min(RECORD);
        let n = session.read(&self.stream, &mut record[..room])?;
        for (to, from) in buf.iter_mut().zip(&record[..n]) {
            to.write(*from);
        }
        Ok(n)
    }
}

impl Write for &Transport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.tls() {
            Some(session) => session.write(&self.stream, buf),
            None => (&self.stream).write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_out()
    }
}
