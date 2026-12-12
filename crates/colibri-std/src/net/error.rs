use std::io::{self, ErrorKind};

use colibri_runtime::TypedError;

use crate::errors::error_kind;
use crate::fs::reason;

use super::poll;

error_kind!(
    "net",
    /// Why a socket operation failed: what a script branches on (`net.Error.Refused`).
    Kind {
        /// Nothing is listening at the address.
        Refused,
        /// A read, a write or the wait of a read took longer than `set_timeout` allows (the
        /// connection stays usable for reading; for writing too, unless the write sent only
        /// part of its data), or a connect took longer than `connect_timeout` allows or than
        /// the system waits.
        Timeout,
        /// The peer reset the connection (or the network dropped it).
        Reset,
        /// Writing to a connection that cannot take more: its writing end is shut down
        /// (`close_write`), the peer is gone (reported the same way on every system, also where
        /// the system says "reset"), or an earlier write stopped part way and left the stream
        /// out of step. Reading is not affected.
        BrokenPipe,
        /// `listen` on an address that another socket already uses.
        AddrInUse,
        /// `listen` on an address that no interface of this machine has.
        AddrNotAvailable,
        /// The machine or network cannot be reached.
        Unreachable,
        /// The name did not resolve.
        Dns,
        /// An address that is not `host:port`.
        InvalidAddress,
        PermissionDenied,
        /// A `net.Listener` or `net.Conn` that was closed here.
        Closed,
        /// `read_exact` met the end of the stream before it had `n` bytes.
        UnexpectedEnd,
        /// `read_line` found no end of line in the first mebibyte.
        LineTooLong,
        /// `read_line` got a line that is not UTF-8 text (the line is gone from the stream, as
        /// with `fs.File`: a program that expects binary data reads it with `read`).
        InvalidData,
        /// TLS failed: the handshake (a certificate that is not valid for the name, expired, or
        /// from an authority that is not trusted; no common protocol; the peer's alert), a
        /// stream that ended without the TLS `close_notify` (it may have been cut short), or a
        /// certificate or key that cannot be used. The message says which.
        Tls,
        /// Anything else, with the system's own text (also: out of descriptors or memory, a
        /// thread that cannot be started for an operation or for a name lookup, a read or accept
        /// refused because it could never finish). The one variant whose text is not always
        /// Colibri's own.
        Other,
    }
);

/// The variant of `net.Error` a Windows socket error code is, for the codes `std` has no
/// `ErrorKind` for or maps differently. The numbers are the `WSAE*` constants of `winerror.h`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn kind_of_windows_code(code: i32) -> Option<Kind> {
    Some(match code {
        // WSAECONNREFUSED
        10061 => Kind::Refused,
        // WSAETIMEDOUT
        10060 => Kind::Timeout,
        // WSAECONNRESET, WSAECONNABORTED, WSAENETRESET, WSAENOTCONN
        10054 | 10053 | 10052 | 10057 => Kind::Reset,
        // WSAESHUTDOWN: a send after `close_write` (`shutdown(SD_SEND)`)
        10058 => Kind::BrokenPipe,
        // WSAEADDRINUSE
        10048 => Kind::AddrInUse,
        // WSAEADDRNOTAVAIL
        10049 => Kind::AddrNotAvailable,
        // WSAENETDOWN, WSAENETUNREACH, WSAEHOSTDOWN, WSAEHOSTUNREACH
        10050 | 10051 | 10064 | 10065 => Kind::Unreachable,
        // WSAEACCES
        10013 => Kind::PermissionDenied,
        _ => return None,
    })
}

/// The variant of `net.Error` a Windows socket error code is when it comes from `bind` (so from
/// `listen`), where it differs from `kind_of_windows_code`. `WSAEACCES` there means that the port
/// is not free for this socket: another socket holds it with `SO_EXCLUSIVEADDRUSE` (also when
/// that one is bound to the wildcard address and this one asks for a specific address of it),
/// or the system has reserved it (an excluded port range). It is not a lack of rights on the
/// user's part, as `EACCES` of a port below 1024 is on Unix, so it is `AddrInUse`, the variant
/// every system gives a second listener on a port. Never used for a connect, where `WSAEACCES`
/// is a real refusal (a broadcast address, a firewall).
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn kind_of_windows_bind_code(code: i32) -> Option<Kind> {
    match code {
        // WSAEACCES
        10013 => Some(Kind::AddrInUse),
        _ => kind_of_windows_code(code),
    }
}

/// The variant of `net.Error` a failed `bind` is (see `kind_of_windows_bind_code`).
pub(super) fn kind_of_bind(e: &io::Error) -> Kind {
    #[cfg(windows)]
    if let Some(kind) = e.raw_os_error().and_then(kind_of_windows_bind_code) {
        return kind;
    }
    kind_of(e)
}

/// The variant of `net.Error` a Unix `errno` is, where `ErrorKind` has none.
#[cfg(unix)]
fn kind_of_unix_code(code: i32) -> Option<Kind> {
    match code {
        // The socket was shut down for writing. macOS answers a send on a shut-down socket
        // with `EPROTOTYPE` at times.
        libc::ESHUTDOWN => Some(Kind::BrokenPipe),
        #[cfg(target_vendor = "apple")]
        libc::EPROTOTYPE => Some(Kind::BrokenPipe),
        libc::ENETDOWN | libc::EHOSTDOWN => Some(Kind::Unreachable),
        libc::ENETRESET => Some(Kind::Reset),
        _ => None,
    }
}

/// The variant of `net.Error` an I/O error is.
pub(crate) fn kind_of(e: &io::Error) -> Kind {
    if super::tls::is_tls(e) {
        return Kind::Tls;
    }
    if let Some(code) = e.raw_os_error() {
        #[cfg(windows)]
        if let Some(kind) = kind_of_windows_code(code) {
            return kind;
        }
        #[cfg(unix)]
        if let Some(kind) = kind_of_unix_code(code) {
            return kind;
        }
        #[cfg(not(any(unix, windows)))]
        let _ = code;
    }
    match e.kind() {
        ErrorKind::ConnectionRefused => Kind::Refused,
        ErrorKind::TimedOut | ErrorKind::WouldBlock => Kind::Timeout,
        ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::NotConnected => {
            Kind::Reset
        }
        ErrorKind::BrokenPipe => Kind::BrokenPipe,
        ErrorKind::AddrInUse => Kind::AddrInUse,
        ErrorKind::AddrNotAvailable => Kind::AddrNotAvailable,
        ErrorKind::PermissionDenied => Kind::PermissionDenied,
        ErrorKind::HostUnreachable | ErrorKind::NetworkUnreachable => Kind::Unreachable,
        ErrorKind::UnexpectedEof => Kind::UnexpectedEnd,
        ErrorKind::InvalidData => Kind::InvalidData,
        _ => Kind::Other,
    }
}

/// Whether the system ran out of descriptors (the process limit or the machine's).
fn out_of_descriptors(e: &io::Error) -> bool {
    match e.raw_os_error() {
        #[cfg(unix)]
        Some(code) => code == libc::EMFILE || code == libc::ENFILE,
        // WSAEMFILE
        #[cfg(windows)]
        Some(code) => code == 10024,
        _ => false,
    }
}

/// What went wrong, in Colibri's own words for every kind that has a variant (so the text is
/// the same on every system), and in the system's for `Other`.
fn describe(kind: Kind, e: &io::Error, listening: bool) -> String {
    let (text, hint) = match kind {
        Kind::Refused => ("connection refused", " (nothing is listening there)"),
        Kind::Timeout => ("timed out", " (the other side did not answer in time)"),
        Kind::Reset => ("connection reset by the peer", ""),
        Kind::BrokenPipe => (
            "broken pipe",
            " (the writing end is shut down, or the peer is gone)",
        ),
        Kind::AddrInUse if listening => (
            "address already in use",
            " (another socket has or reserves that port: stop it, or listen on port 0 for a free one)",
        ),
        // From a connect (Windows says this when it has no free local port left): advice about
        // listening would be wrong.
        Kind::AddrInUse => (
            "address already in use",
            " (no local port is free for the connection: close the ones that are not needed)",
        ),
        Kind::AddrNotAvailable if listening => (
            "address not available",
            " (the address is not one of this machine's: use `0.0.0.0` for all of them)",
        ),
        Kind::AddrNotAvailable => (
            "address not available",
            " (this machine cannot use that address: check it, and that the network is set up for it)",
        ),
        Kind::Unreachable => (
            "network or host unreachable",
            " (check the address and the network)",
        ),
        Kind::PermissionDenied => (
            "permission denied",
            " (ports below 1024 may need more rights: use a higher port)",
        ),
        Kind::Tls => return super::tls::describe(e),
        Kind::UnexpectedEnd => ("unexpected end of stream", ""),
        Kind::InvalidData => ("invalid data", ""),
        _ if out_of_descriptors(e) => {
            return "too many open files (this program has no descriptor left: close the connections it does not need)".to_string();
        }
        _ => return reason(e),
    };
    format!("{text}{hint}")
}

/// An I/O error as a `(variant, message)` that says what was attempted and what to do about it.
pub(super) fn failure(action: &str, what: &str, e: &io::Error) -> (Kind, String) {
    failure_as(kind_of(e), action, what, e)
}

pub(super) fn failure_as(kind: Kind, action: &str, what: &str, e: &io::Error) -> (Kind, String) {
    (
        kind,
        format!(
            "cannot {action} `{what}`: {}",
            describe(kind, e, action.starts_with("listen"))
        ),
    )
}

/// A failure of a write. Windows says "reset" or "aborted" where Linux and macOS say "broken
/// pipe" for a send to a peer that is gone; here both are `BrokenPipe` on every system (nothing
/// more can be sent). The read path keeps `Reset`.
pub(super) fn write_kind(e: &io::Error) -> Kind {
    match kind_of(e) {
        Kind::Reset => Kind::BrokenPipe,
        kind => kind,
    }
}

pub(super) fn write_failure(action: &str, what: &str, e: &io::Error) -> (Kind, String) {
    let kind = write_kind(e);
    (
        kind,
        format!("cannot {action} `{what}`: {}", describe(kind, e, false)),
    )
}

/// An I/O error as a `net.Error`.
pub(crate) fn fail(action: &str, what: &str, e: &io::Error) -> TypedError {
    let (kind, message) = failure(action, what, e);
    kind.error(message)
}

/// The note a write adds to its error when some of its data is out already.
pub(super) fn sent_note(sent: Option<(usize, usize)>) -> String {
    match sent {
        // Only TLS stops with everything taken: its session took the bytes, and sending them
        // to the socket did not finish.
        Some((done, total)) if done > 0 && done >= total => format!(
            " (TLS took the {total} bytes and not all of them were sent, so the stream is out of step: close the connection)"
        ),
        Some((done, total)) if done > 0 => format!(
            " ({done} of {total} bytes were sent, so the stream is out of step: close the connection)"
        ),
        _ => String::new(),
    }
}

/// The pool could not start a thread for an operation: `reason` is the system's.
pub(super) fn no_thread(action: &str, name: &str, reason: &str) -> TypedError {
    Kind::Other.error(format!("cannot {action} `{name}`: {reason}"))
}

/// The error of a wait that needed the poller and could not get one. A poller that the system
/// would not make is an error of the system (out of descriptors gets the text that `describe`
/// gives it); a thread that cannot be started is `Other`, as for the helper threads.
/// `note` is what a write adds when some of its data is out already (see `sent_note`).
pub(super) fn poller_error(
    action: &str,
    name: &str,
    e: &poll::StartError,
    note: &str,
) -> TypedError {
    match e {
        poll::StartError::System(e) => {
            let (kind, message) = failure(action, name, e);
            kind.error(format!("{message}{note}"))
        }
        poll::StartError::Thread(e) => no_thread(
            action,
            name,
            &format!(
                "cannot start the thread that waits for sockets: {}{note}",
                reason(e)
            ),
        ),
    }
}

pub(super) fn closed_error(name: &str, action: &str) -> TypedError {
    Kind::Closed.error(format!(
        "cannot {action} `{name}`: it was closed (do not use a connection or listener after `close()`)"
    ))
}
