use std::io;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};

use colibri_runtime::TypedError;

use super::error::Kind;

// ---- addresses ----

/// Splits `host:port` and checks both. IPv6 hosts are written in brackets.
pub(super) fn split_addr(addr: &str) -> Result<(&str, u16), TypedError> {
    let invalid =
        |why: String| Kind::InvalidAddress.error(format!("`{addr}` is not an address: {why}"));
    let Some((host, port)) = addr.rsplit_once(':') else {
        return Err(invalid(
            "it needs a port (write `host:port`, like `127.0.0.1:8080` or `[::1]:8080`)".into(),
        ));
    };
    let host = match host.strip_prefix('[') {
        Some(inner) => inner.strip_suffix(']').ok_or_else(|| {
            invalid("an IPv6 host in brackets must end with `]` before the port".into())
        })?,
        None if host.contains(':') => {
            return Err(invalid(
                "an IPv6 host goes in brackets (write `[::1]:8080`)".into(),
            ));
        }
        None => host,
    };
    if host.is_empty() {
        return Err(invalid(
            "the host is missing (write `127.0.0.1:8080` for this machine only, `0.0.0.0:8080` for every interface)"
                .into(),
        ));
    }
    if host
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '/')
    {
        return Err(invalid(
            "the host has a space or another character a host cannot have".into(),
        ));
    }
    let port: u16 = port.parse().map_err(|_| {
        invalid(format!(
            "`{port}` is not a port (use a number from 0 to 65535)"
        ))
    })?;
    Ok((host, port))
}

/// The name did not resolve. The text is fixed: what the system's resolver says differs on
/// every system (and is translated on Windows), so it is not shown.
pub(super) fn dns_error(host: &str) -> TypedError {
    Kind::Dns.error(format!(
        "cannot find the address of `{host}` (check the spelling, or use an IP address)"
    ))
}

/// Whether `host` cannot be a name in the DNS, whatever the resolver says: a label of more than
/// 63 bytes, or a name of more than 253 (a trailing dot, the root, is not counted). The lookup is
/// not made for such a name, so it costs no round trip to a resolver, and the answer is the
/// same on every system. Only for an ASCII host: the length of a Unicode label in UTF-8 is not
/// its length in the DNS (a label of 32 letters `ü` is 64 bytes and about 37 characters as
/// punycode), and a system that converts such names itself must be left to do it.
pub(super) fn cannot_be_a_name(host: &str) -> bool {
    if !host.is_ascii() {
        return false;
    }
    let name = host.strip_suffix('.').unwrap_or(host);
    name.len() > 253 || name.split('.').any(|label| label.len() > 63)
}

pub(super) fn no_address(host: &str) -> TypedError {
    Kind::Dns.error(format!("cannot find the address of `{host}`: it has none"))
}

/// Splits `host:port` and resolves the host, waiting for the resolver (it cannot be
/// interrupted: `connect` asks a helper thread, see [`lookup`](super::lookup)).
pub(super) fn resolve(addr: &str) -> Result<Vec<SocketAddr>, TypedError> {
    let (host, port) = split_addr(addr)?;
    if cannot_be_a_name(host) {
        return Err(dns_error(host));
    }
    let found: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|_| dns_error(host))?
        .collect();
    if found.is_empty() {
        return Err(no_address(host));
    }
    Ok(found)
}

/// The answer of the helper thread of a lookup (see [`lookup`](super::lookup)).
pub(super) enum Lookup {
    Found(Vec<SocketAddr>),
    Failed,
    /// The helper thread could not be started: the system's reason.
    NoThread(String),
}

/// The system's answer for a name (what the helper thread of a lookup asks).
pub(super) fn resolve_name(name: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    #[cfg(test)]
    if let Some(answer) = lookup_probe::answer(name, port) {
        return answer;
    }
    (name, port)
        .to_socket_addrs()
        .map(Iterator::collect::<Vec<SocketAddr>>)
}

/// What the unit tests see of the lookup helper: a name can be held (the helper waits until the
/// The address to connect to for a listener or a peer at `addr`: an unspecified address
/// (`0.0.0.0`, `[::]`) means "this machine" and is a valid destination on Linux and macOS but
/// not on Windows, so on every system it is replaced by the loopback address of its family.
pub(super) fn loopback_for(addr: SocketAddr) -> SocketAddr {
    if addr.ip().is_unspecified() {
        let ip = match addr {
            SocketAddr::V4(_) => IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            SocketAddr::V6(_) => IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        };
        return SocketAddr::new(ip, addr.port());
    }
    addr
}

/// Hooks for testing a blocked name lookup without touching the network: a named lookup waits
/// until the test lets it go, then answers with an address the test chose, no resolver asked),
/// and the end of the helper's work is reported.
#[cfg(test)]
pub(super) mod lookup_probe {
    use std::collections::HashMap;
    use std::io;
    use std::net::SocketAddr;
    use std::sync::mpsc::{Receiver, Sender};
    use std::sync::{Mutex, PoisonError};

    struct Held {
        go: Receiver<()>,
        answer: SocketAddr,
        done: Sender<()>,
    }

    static HELD: Mutex<Option<HashMap<String, Held>>> = Mutex::new(None);

    /// Holds the lookup of `name` until `go` is sent on; `done` gets a message when the helper
    /// has finished with its answer.
    pub(in crate::net) fn hold(
        name: &str,
        go: Receiver<()>,
        answer: SocketAddr,
        done: Sender<()>,
    ) {
        HELD.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_with(HashMap::new)
            .insert(name.to_string(), Held { go, answer, done });
    }

    pub(in crate::net) fn answer(name: &str, _port: u16) -> Option<io::Result<Vec<SocketAddr>>> {
        let held = HELD
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()?
            .remove(name)?;
        let _ = held.go.recv();
        let answer = held.answer;
        // Kept for `finished`.
        FINISHED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_with(HashMap::new)
            .insert(name.to_string(), held.done);
        Some(Ok(vec![answer]))
    }

    static FINISHED: Mutex<Option<HashMap<String, Sender<()>>>> = Mutex::new(None);

    pub(in crate::net) fn finished(name: &str) {
        if let Some(done) = FINISHED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .and_then(|m| m.remove(name))
        {
            let _ = done.send(());
        }
    }
}
