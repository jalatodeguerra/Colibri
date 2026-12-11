//! `http`: a small blocking HTTP/1.1 client behind the `net` capability, on `ureq` with
//! rustls and the bundled webpki roots (`https://` works with no system TLS library).
//!
//! * `http.get(url)`, `http.post(url, body)`, `http.post_as(url, body, content_type)` and the
//!   general `http.request(method, url, headers, body)` return `Result[Response]`.
//! * A response with any status is an `ok`: `404` is data (`response.status`), not an error.
//!   An `err` means no response arrived: a bad URL, a refused connection, a TLS failure, a
//!   timeout, a body over the size limit.
//! * `Response` is a struct: `status: int`, `headers: Map[str, str]` (names lowercased; a
//!   header sent several times is joined with `, `, except `set-cookie`, whose values are
//!   joined with `\n`: a cookie's `Expires` date holds a comma, so `, ` cannot be split
//!   apart again, and a header value never holds a newline) and `body: str`. A body that is not valid
//!   UTF-8 is decoded lossily (invalid sequences become U+FFFD). Parse JSON with
//!   `json.decode[T](response.body)`.
//! * For a body that is not text there is a second set of calls, with the body as `Bytes` in
//!   both directions (like `fs.read_bytes` and `fs.write_bytes`): `http.get_bytes(url)` and the
//!   general `http.request_bytes(method, url, headers, data)` return
//!   `Result[BytesResponse]`, a struct with the same `status` and `headers` and `body: Bytes`,
//!   exactly as it arrived; no text copy is made. `http.to_text(response)` turns a
//!   `BytesResponse` into a `Response` (lossy), for a text answer to an upload.
//! * Connections are kept and reused: every request goes through one `ureq::Agent`.
//! * Redirects are followed (up to 10). The proxy variables of the process (`HTTP_PROXY`,
//!   `HTTPS_PROXY`, `ALL_PROXY`, and `NO_PROXY` for the hosts that go direct: exact names,
//!   `*.suffix`, `.suffix` and `*`) are honoured, except that a request to the machine itself
//!   (`localhost`, an address in `127.0.0.0/8`, `::1`) never goes through a proxy (`curl` sends
//!   it through; Go's `ProxyFromEnvironment` does not). Such a request can reach the machine
//!   itself only: a redirect from it to any other host fails with an error that says so,
//!   instead of leaving without the proxy.
//! * Timeouts: 30 seconds for a whole request by default; `http.set_timeout(seconds)` changes
//!   it for the rest of the program (`0` means no timeout).
//! * `http.get_stream(url)` and `http.request_stream(method, url, headers, body)` return as soon as
//!   the status line and the headers are in, with a `StreamResponse`: `status`, `headers`, and
//!   `body`, a `Body` to read while the rest arrives (`read_line`, `read`, `read_exact`,
//!   `read_until`, `set_timeout`, `close`). It is for Server-Sent Events and other bodies that do not end soon.
//!   The timeout of the module covers connecting and the head only, never the body, which may go
//!   on for as long as the server likes (a read that waits is ended by `close` or by cancelling
//!   its coroutine). Chunked bodies are decoded, so a read sees the data and not the framing.
//!   The body is read by a thread of its own into a buffer that holds 256 KiB (the server is
//!   slowed down by the operating system while nobody reads; a read that needs more at once,
//!   such as a longer line, lets it grow to what it needs), and the coroutine that
//!   reads suspends until data is there, as for `net` and `process` pipes (see `feed`).
//!
//! A call runs the request on a background thread (`Ctx::run_async`, ARCHITECTURE §22). Inside
//! a coroutine only that coroutine waits: the others keep running and several requests
//! overlap. On the main fiber the call runs the event loop while it waits, so coroutines
//! started earlier keep running there too. Cancelling the waiting coroutine abandons the
//! request (the thread finishes on its own and its result is dropped).

use std::collections::BTreeMap;
use std::io::Read;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use colibri_runtime::{
    Bytes, Cap, Ctx, Cx, Error, HostType, IntoColibri, TypeBuilder, TypeDesc, TypeRegistry,
    TypedError, Value, Vm,
};

use crate::config::State;
use crate::errors::error_kind;
use crate::feed::{self, Cut, CutKind, Fail, Feed};
use crate::needs;
use crate::os::lookup;
use crate::values::value_struct;

error_kind!(
    "http",
    /// Why a request failed (`http.Error.Timeout`). A response with any status is not an
    /// error, so there is no variant for one.
    Kind {
        Timeout,
        Connect,
        Dns,
        Tls,
        InvalidUrl,
        TooLarge,
        /// A `Body` used after `close()` (or after the response was dropped and its body with it).
        Closed,
        /// `read_line` found no end of line in the first mebibyte (`set_line_limit` changes
        /// that), or `read_until` found no delimiter within its limit.
        LineTooLong,
        /// `read_line` got a line that is not UTF-8 text (the line is gone from the stream;
        /// read binary data with `read`).
        InvalidData,
        /// `read_exact` met the end of the body before it had `n` bytes, or the connection ended
        /// before the body did (it is cut short).
        UnexpectedEnd,
        Other,
    }
);

/// The variant of `http.Error` a failure of the request is.
fn classify(e: &ureq::Error) -> Kind {
    use std::io::ErrorKind;
    match e {
        ureq::Error::Timeout(_) => Kind::Timeout,
        ureq::Error::HostNotFound => Kind::Dns,
        ureq::Error::ConnectionFailed => Kind::Connect,
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) | ureq::Error::Pem(_) => Kind::Tls,
        ureq::Error::BadUri(_) | ureq::Error::Http(_) | ureq::Error::RequireHttpsOnly(_) => {
            Kind::InvalidUrl
        }
        ureq::Error::BodyExceedsLimit(_) | ureq::Error::LargeResponseHeader(..) => Kind::TooLarge,
        ureq::Error::Io(io) if is_tls(io) => Kind::Tls,
        ureq::Error::Io(io) if is_lookup_failure(io) => Kind::Dns,
        ureq::Error::Io(io) => match io.kind() {
            ErrorKind::TimedOut | ErrorKind::WouldBlock => Kind::Timeout,
            ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::NotConnected
            | ErrorKind::AddrNotAvailable
            | ErrorKind::HostUnreachable
            | ErrorKind::NetworkUnreachable
            | ErrorKind::BrokenPipe
            | ErrorKind::UnexpectedEof => Kind::Connect,
            _ => Kind::Other,
        },
        _ => Kind::Other,
    }
}

/// Whether an I/O error is a failed name lookup. ureq turns a failed `to_socket_addrs()` into
/// `Error::Io` (it only reports `HostNotFound` for a lookup that succeeds with no address), and
/// the standard library gives that error no kind of its own (`Uncategorized`): only its message
/// tells, and the message starts with this fixed text on the platforms that use `getaddrinfo`
/// ("failed to lookup address information: Name or service not known").
fn is_lookup_failure(e: &std::io::Error) -> bool {
    e.to_string()
        .starts_with("failed to lookup address information")
}

/// The variant of `http.Error` a failure to build the request is. Only a URL that does not parse
/// is `InvalidUrl`; a bad method, header name or header value is `Other`.
fn classify_build(e: &ureq::http::Error) -> Kind {
    use ureq::http::uri::{InvalidUri, InvalidUriParts};
    if e.is::<InvalidUri>() || e.is::<InvalidUriParts>() {
        Kind::InvalidUrl
    } else {
        Kind::Other
    }
}

/// Whether an I/O error is a TLS failure that the connection wrapped in it.
fn is_tls(e: &std::io::Error) -> bool {
    e.get_ref()
        .is_some_and(|inner| inner.downcast_ref::<rustls::Error>().is_some())
}

/// Reading the body fails with an `io::Error` that may wrap the `ureq::Error` behind it.
fn classify_io(e: &std::io::Error) -> Kind {
    match e
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<ureq::Error>())
    {
        Some(inner) => classify(inner),
        None if is_tls(e) => Kind::Tls,
        None => match e.kind() {
            std::io::ErrorKind::TimedOut => Kind::Timeout,
            std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::UnexpectedEof => Kind::Connect,
            _ => Kind::Other,
        },
    }
}

/// The default for a whole request, from connecting to the last byte of the body.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// The largest response body read, in bytes.
const MAX_BODY: u64 = 64 << 20;

/// The proxy environment variables read from a VM's [`State`], cached alongside its [`Agents`].
#[derive(Clone, PartialEq, Eq)]
struct ProxyEnv {
    all: Option<String>,
    all_lower: Option<String>,
    https: Option<String>,
    https_lower: Option<String>,
    http: Option<String>,
    http_lower: Option<String>,
    no_proxy: Option<String>,
    no_proxy_lower: Option<String>,
}

impl ProxyEnv {
    fn from_state(state: &State) -> ProxyEnv {
        ProxyEnv {
            all: lookup(state, "ALL_PROXY"),
            all_lower: lookup(state, "all_proxy"),
            https: lookup(state, "HTTPS_PROXY"),
            https_lower: lookup(state, "https_proxy"),
            http: lookup(state, "HTTP_PROXY"),
            http_lower: lookup(state, "http_proxy"),
            no_proxy: lookup(state, "NO_PROXY"),
            no_proxy_lower: lookup(state, "no_proxy"),
        }
    }

    fn empty() -> ProxyEnv {
        ProxyEnv {
            all: None,
            all_lower: None,
            https: None,
            https_lower: None,
            http: None,
            http_lower: None,
            no_proxy: None,
            no_proxy_lower: None,
        }
    }

    fn to_proxy(&self) -> Option<ureq::Proxy> {
        let no_proxy = self.no_proxy.as_deref().or(self.no_proxy_lower.as_deref());
        for raw in [
            self.all.as_deref(),
            self.all_lower.as_deref(),
            self.https.as_deref(),
            self.https_lower.as_deref(),
            self.http.as_deref(),
            self.http_lower.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            let Ok(proxy) = ureq::Proxy::new(raw) else {
                continue;
            };
            let Some(np) = no_proxy.filter(|s| !s.is_empty()) else {
                return Some(proxy);
            };
            let mut builder = ureq::Proxy::builder(proxy.protocol())
                .host(proxy.host())
                .port(proxy.port())
                .resolve_target(proxy.resolve_target());
            if let Some(user) = proxy.username() {
                builder = builder.username(user);
                if let Some(pass) = proxy.password() {
                    builder = builder.password(pass);
                }
            }
            for entry in np.split(',') {
                let entry = entry.trim();
                if !entry.is_empty() {
                    builder = builder.no_proxy(entry);
                }
            }
            if let Ok(built) = builder.build() {
                return Some(built);
            }
        }
        None
    }
}

/// Per-VM `http` state: the request timeout and the connection-pooling agents built from this
/// VM's environment.
struct HttpState {
    timeout: Option<Duration>,
    agents: Option<(ProxyEnv, Agents)>,
}

/// What a request got back, before it is given a shape for the script.
struct Raw {
    status: i64,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

/// The answer to `http.get`, `http.post`, `http.post_as` and `http.request`.
#[derive(Clone)]
struct Response {
    status: i64,
    headers: BTreeMap<String, String>,
    body: String,
}

value_struct!(Response {
    status: i64,
    headers: BTreeMap<String, String>,
    body: String,
});

/// Per-request options for `Client.request` and `Client.request_stream`.
#[derive(Clone, Debug, Default)]
struct Options {
    headers: BTreeMap<String, String>,
    body: String,
    timeout: Option<f64>,
}

value_struct!(Options {
    headers: BTreeMap<String, String>,
    body: String,
    timeout: Option<f64>,
});

/// The answer to `http.get_bytes` and `http.request_bytes`: the body as it arrived.
#[derive(Clone)]
struct BytesResponse {
    status: i64,
    headers: BTreeMap<String, String>,
    body: Bytes,
}

value_struct!(BytesResponse {
    status: i64,
    headers: BTreeMap<String, String>,
    body: Bytes,
});

impl From<Raw> for Response {
    fn from(raw: Raw) -> Response {
        Response {
            status: raw.status,
            headers: raw.headers,
            body: String::from_utf8_lossy(&raw.body).into_owned(),
        }
    }
}

impl From<Raw> for BytesResponse {
    fn from(raw: Raw) -> BytesResponse {
        BytesResponse {
            status: raw.status,
            headers: raw.headers,
            body: Bytes(raw.body),
        }
    }
}

/// The agents requests go through, so connections to the same host are kept and reused.
/// None has a timeout of its own: each request sets it.
#[derive(Clone)]
struct Agents {
    /// Uses the proxy the environment names (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, and
    /// `NO_PROXY` for the hosts to go to directly), if any.
    proxied: ureq::Agent,
    /// Never uses a proxy: for the machine's own address.
    direct: ureq::Agent,
    /// Refuses loopback addresses (also after DNS resolution and redirects).
    no_loopback: ureq::Agent,
}

impl Agents {
    /// The agents for `proxy`: what the environment gave for `proxied` and `no_loopback`, none for
    /// `direct`. All follow redirects with ureq's own rules; `direct` can only reach the machine
    /// itself (see [`LoopbackOnly`]), and `no_loopback` refuses it (see [`NoLoopback`]).
    fn new(proxy: Option<ureq::Proxy>) -> Agents {
        Agents::with_roots(proxy, None)
    }

    /// Like `new`, trusting `roots` when it is given (and not the built-in list).
    fn with_roots(proxy: Option<ureq::Proxy>, roots: Option<ureq::tls::RootCerts>) -> Agents {
        let config = |proxy| {
            let mut builder = ureq::Agent::config_builder()
                .timeout_global(None)
                // A 404 is a response, not a failure.
                .http_status_as_error(false)
                .proxy(proxy);
            if let Some(roots) = &roots {
                builder = builder.tls_config(
                    ureq::tls::TlsConfig::builder()
                        .root_certs(roots.clone())
                        .build(),
                );
            }
            builder.build()
        };
        Agents {
            proxied: config(proxy.clone()).into(),
            direct: ureq::Agent::with_parts(
                config(None),
                ureq::unversioned::transport::DefaultConnector::default(),
                LoopbackOnly,
            ),
            no_loopback: ureq::Agent::with_parts(
                config(proxy),
                NoLoopbackConnector::default(),
                NoLoopback,
            ),
        }
    }

    /// The agent for a request to `uri`: when `allow_loopback` is false, refuses loopback;
    /// otherwise a request to the machine itself never goes through a proxy.
    fn for_uri(&self, uri: &ureq::http::Uri, allow_loopback: bool) -> &ureq::Agent {
        if !allow_loopback {
            &self.no_loopback
        } else if uri.host().is_some_and(is_loopback) {
            &self.direct
        } else {
            &self.proxied
        }
    }
}

fn strip_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

/// Parses an IPv4 address in canonical dotted-quad or legacy `inet_aton` forms (1-4 parts,
/// decimal, `0x` hex, or `0`-prefixed octal).
fn parse_ipv4_lenient(host: &str) -> Option<std::net::Ipv4Addr> {
    if host.is_empty() {
        return None;
    }
    let parts: Vec<&str> = host.split('.').collect();
    if !(1..=4).contains(&parts.len()) {
        return None;
    }
    let mut vals = [0u64; 4];
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            return None;
        }
        let val = if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
            if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            u64::from_str_radix(hex, 16).ok()?
        } else if part.len() > 1 && part.starts_with('0') {
            if !part.bytes().all(|b| matches!(b, b'0'..=b'7')) {
                return None;
            }
            u64::from_str_radix(part, 8).ok()?
        } else {
            if !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            part.parse::<u64>().ok()?
        };
        vals[i] = val;
    }
    let addr = match parts.len() {
        1 => {
            if vals[0] > u64::from(u32::MAX) {
                return None;
            }
            vals[0] as u32
        }
        2 => {
            if vals[0] > 0xff || vals[1] > 0x00ff_ffff {
                return None;
            }
            ((vals[0] as u32) << 24) | (vals[1] as u32)
        }
        3 => {
            if vals[0] > 0xff || vals[1] > 0xff || vals[2] > 0xffff {
                return None;
            }
            ((vals[0] as u32) << 24) | ((vals[1] as u32) << 16) | (vals[2] as u32)
        }
        4 => {
            if vals.iter().any(|&v| v > 0xff) {
                return None;
            }
            ((vals[0] as u32) << 24)
                | ((vals[1] as u32) << 16)
                | ((vals[2] as u32) << 8)
                | (vals[3] as u32)
        }
        _ => return None,
    };
    Some(std::net::Ipv4Addr::from(addr))
}

/// Whether a host of a URL (`Uri::host`: an IPv6 address keeps its brackets) is the machine
/// itself: `localhost` and its subdomains, an IPv4 address in `127.0.0.0/8` (including legacy
/// forms) and `::1`.
fn is_loopback(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    let bare = strip_brackets(host);
    if let Ok(ip) = bare.parse::<std::net::IpAddr>() {
        return ip.to_canonical().is_loopback();
    }
    if let Some(ip) = parse_ipv4_lenient(bare) {
        return ip.is_loopback();
    }
    let host = host.to_ascii_lowercase();
    host == "localhost" || host.ends_with(".localhost")
}

/// Whether a host of a URL is an unspecified address (`0.0.0.0`, `[::]`, `[::ffff:0.0.0.0]`, etc.).
fn is_unspecified(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    let bare = strip_brackets(host);
    if let Ok(ip) = bare.parse::<std::net::IpAddr>() {
        return ip.to_canonical().is_unspecified();
    }
    if let Some(ip) = parse_ipv4_lenient(bare) {
        return ip.is_unspecified();
    }
    false
}

/// Whether a host literal must be blocked when `allow_loopback` is false (both loopback and
/// unspecified addresses).
fn is_blocked_host(host: &str) -> bool {
    is_loopback(host) || is_unspecified(host)
}

/// Whether a resolved IP address must be blocked when `allow_loopback` is false.
fn is_blocked_ip(ip: std::net::IpAddr) -> bool {
    let canonical = ip.to_canonical();
    canonical.is_loopback() || canonical.is_unspecified()
}

fn refuse_loopback(host: &str) -> ureq::Error {
    ureq::Error::Io(std::io::Error::other(format!(
        "requests to loopback address `{host}` are not allowed"
    )))
}

/// The resolver of the agent that never uses a proxy: it gives the addresses of the machine
/// itself and nothing else. A redirect from such a request to another host cannot connect,
/// because it would reach that host without the proxy the environment names for it; the error
/// says so.
#[derive(Debug)]
struct LoopbackOnly;

impl ureq::unversioned::resolver::Resolver for LoopbackOnly {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let host = uri.host().unwrap_or_default();
        let refuse = || {
            ureq::Error::Io(std::io::Error::other(format!(
                "a redirect from a loopback address to `{host}` is not followed without the proxy"
            )))
        };
        if !is_loopback(host) {
            return Err(refuse());
        }
        let found = ureq::unversioned::resolver::DefaultResolver::default()
            .resolve(uri, config, timeout)?;
        let mut only = self.empty();
        for addr in found.iter().filter(|a| a.ip().to_canonical().is_loopback()) {
            only.push(*addr);
        }
        if only.is_empty() {
            Err(refuse())
        } else {
            Ok(only)
        }
    }
}

/// The resolver used when `Client.set_allow_loopback(false)` is active: refuses loopback or
/// unspecified hosts and any name that resolves to a loopback or unspecified address (including
/// via redirects).
#[derive(Debug)]
struct NoLoopback;

impl ureq::unversioned::resolver::Resolver for NoLoopback {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let host = uri.host().unwrap_or_default();
        if is_blocked_host(host) {
            return Err(refuse_loopback(host));
        }
        let found = ureq::unversioned::resolver::DefaultResolver::default()
            .resolve(uri, config, timeout)?;
        let mut only = self.empty();
        for addr in found.iter() {
            if is_blocked_ip(addr.ip()) {
                return Err(refuse_loopback(host));
            }
            only.push(*addr);
        }
        if only.is_empty() {
            Err(refuse_loopback(host))
        } else {
            Ok(only)
        }
    }
}

/// The connector used when `Client.set_allow_loopback(false)` is active: enforces the
/// loopback/unspecified check on every target hop even when an HTTP/HTTPS proxy is configured
/// (where ureq skips calling `Resolver::resolve` on the target URI), while still allowing
/// connections to a local proxy (e.g. `127.0.0.1`) itself.
#[derive(Debug, Default)]
struct NoLoopbackConnector {
    inner: Arc<ureq::unversioned::transport::DefaultConnector>,
    default_resolver: ureq::unversioned::resolver::DefaultResolver,
}

impl NoLoopbackConnector {
    fn check_target_uri(
        &self,
        uri: &ureq::http::Uri,
        resolve_dns: bool,
    ) -> Result<(), ureq::Error> {
        let host = uri.host().unwrap_or_default();
        if is_blocked_host(host) {
            return Err(refuse_loopback(host));
        }
        if resolve_dns {
            let port = uri.port_u16().unwrap_or_else(|| {
                if uri
                    .scheme_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("https"))
                {
                    443
                } else {
                    80
                }
            });
            let bare = strip_brackets(host.trim_end_matches('.'));
            if let Ok(addrs) = std::net::ToSocketAddrs::to_socket_addrs(&(bare, port)) {
                for addr in addrs {
                    if is_blocked_ip(addr.ip()) {
                        return Err(refuse_loopback(host));
                    }
                }
            }
        }
        Ok(())
    }
}

impl ureq::unversioned::transport::Connector<()> for NoLoopbackConnector {
    type Out = Box<dyn ureq::unversioned::transport::Transport>;

    fn connect(
        &self,
        details: &ureq::unversioned::transport::ConnectionDetails,
        chained: Option<()>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        let via_proxy = details
            .config
            .proxy()
            .is_some_and(|p| !p.is_no_proxy(details.uri));
        if via_proxy {
            self.check_target_uri(details.uri, true)?;
            type ConnectorFn = Arc<
                dyn Fn(
                        &ureq::unversioned::transport::ConnectionDetails,
                    )
                        -> Result<Box<dyn ureq::unversioned::transport::Transport>, ureq::Error>
                    + Send
                    + Sync,
            >;
            let inner = Arc::clone(&self.inner);
            let run_connector: ConnectorFn =
                Arc::new(move |d| inner.connect(d, None)?.ok_or(ureq::Error::ConnectionFailed));
            let proxied_details = ureq::unversioned::transport::ConnectionDetails {
                uri: details.uri,
                addrs: details.addrs.clone(),
                config: details.config,
                request_level: details.request_level,
                resolver: &self.default_resolver,
                now: details.now,
                timeout: details.timeout,
                current_time: details.current_time.clone(),
                run_connector,
                register_shutdown: details.register_shutdown.clone(),
            };
            self.inner.connect(&proxied_details, chained)
        } else {
            self.check_target_uri(details.uri, false)?;
            for addr in details.addrs.iter() {
                if is_blocked_ip(addr.ip()) {
                    return Err(refuse_loopback(details.uri.host().unwrap_or_default()));
                }
            }
            self.inner.connect(details, chained)
        }
    }
}

/// Whether `authority` looks like `user:non_port_password` (contains a `:` outside IPv6
/// brackets whose suffix is not a valid port number `0..=65535`), indicating unencoded `/`, `?`,
/// or `#` inside a password before `@`.
fn looks_like_userinfo_colon(before_sep: &str) -> bool {
    if before_sep.starts_with('[') {
        return false;
    }
    let Some((_, suffix)) = before_sep.split_once(':') else {
        return false;
    };
    if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    suffix.parse::<u16>().is_err()
}

/// Strips `userinfo@` from a URL before placing it in an error message so credentials are never
/// leaked in logs or error strings. Handles `scheme://...`, protocol-relative `//...`, and
/// passwords containing unencoded `/`, `?`, or `#`.
fn redact_url(url: &str) -> String {
    let auth_start = if url.starts_with("//") {
        2
    } else if let Some(scheme_end) = url.find("://") {
        let scheme = &url[..scheme_end];
        if scheme.is_empty() || scheme.contains(['/', '?', '#', '@']) {
            return url.to_string();
        }
        scheme_end + 3
    } else {
        return url.to_string();
    };
    let rest = &url[auth_start..];
    let sep_rel = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..sep_rel];
    let at_rel = if let Some(at) = authority.rfind('@') {
        at
    } else if looks_like_userinfo_colon(authority)
        && let Some(at) = rest.find('@')
    {
        at
    } else {
        return url.to_string();
    };
    let mut out = String::with_capacity(url.len() - (at_rel + 1));
    out.push_str(&url[..auth_start]);
    out.push_str(&rest[at_rel + 1..]);
    out
}

/// Redacts credentials in any URLs embedded within an error message string.
fn redact_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let token = &rest[..end];
        if token.contains("://") || token.starts_with("//") {
            out.push_str(&redact_url(token));
        } else {
            out.push_str(token);
        }
        rest = &rest[end..];
        let ws_end = rest
            .find(|c: char| !c.is_whitespace())
            .unwrap_or(rest.len());
        out.push_str(&rest[..ws_end]);
        rest = &rest[ws_end..];
    }
    out
}

fn format_ureq_error(e: &ureq::Error) -> String {
    match e {
        ureq::Error::BadUri(v) => format!("bad uri: {}", redact_text(v)),
        ureq::Error::RequireHttpsOnly(v) => {
            format!("require https only: {}", redact_url(v))
        }
        other => redact_text(&other.to_string()),
    }
}

/// The headers of a response as the script sees them: names lowercased, a header sent several
/// times joined.
fn header_map(response: &ureq::http::Response<ureq::Body>) -> BTreeMap<String, String> {
    let mut out_headers: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in response.headers() {
        let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
        let name = name.as_str().to_ascii_lowercase();
        // Joining with a comma is how HTTP says "the same header several times", except for
        // `Set-Cookie`, which is not a list: its values have commas of their own.
        let separator = if name == "set-cookie" { "\n" } else { ", " };
        out_headers
            .entry(name)
            .and_modify(|old| {
                old.push_str(separator);
                old.push_str(&value);
            })
            .or_insert(value);
    }
    out_headers
}

/// How much of a streamed body is kept unread before the thread that reads the connection
/// waits for the script.
const STREAM_BUFFER: usize = 256 << 10;

/// A response whose head has arrived and whose body is still coming.
struct Opened {
    status: i64,
    headers: BTreeMap<String, String>,
    body: ureq::Body,
    /// The agent that made the request, for this stream alone (see [`Body`]).
    agent: ureq::Agent,
}

/// Per-request configuration applied on top of an [`Agents`] pool.
#[derive(Clone, Copy)]
struct RequestCfg {
    timeout: Option<Duration>,
    max_redirects: u32,
    max_bytes: u64,
    allow_loopback: bool,
}

impl RequestCfg {
    fn with_timeout(timeout: Option<Duration>) -> Self {
        RequestCfg {
            timeout,
            max_redirects: 10,
            max_bytes: MAX_BODY,
            allow_loopback: true,
        }
    }
}

/// Sends the request and reads the head of the answer. The timeout covers resolving,
/// connecting, sending and waiting for the head, and never the body.
fn open_with(
    agents: &Agents,
    cfg: RequestCfg,
    method: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    body: Option<Vec<u8>>,
) -> Result<Opened, TypedError> {
    let safe_url = redact_url(url);
    let fail = |kind: Kind, e: &dyn std::fmt::Display| {
        kind.error(format!("http: {method} {safe_url} failed: {e}"))
    };
    let mut builder = ureq::http::Request::builder().method(method).uri(url);
    for (name, value) in headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    let request = builder
        .body(body.unwrap_or_default())
        .map_err(|e| fail(classify_build(&e), &redact_text(&e.to_string())))?;
    if !cfg.allow_loopback && request.uri().host().is_some_and(is_blocked_host) {
        return Err(fail(
            Kind::Other,
            &format!(
                "requests to loopback address `{}` are not allowed",
                request.uri().host().unwrap_or_default()
            ),
        ));
    }
    let agent = agents.for_uri(request.uri(), cfg.allow_loopback);
    let request = agent
        .configure_request(request)
        .timeout_global(None)
        .timeout_resolve(cfg.timeout)
        .timeout_connect(cfg.timeout)
        .timeout_send_request(cfg.timeout)
        .timeout_send_body(cfg.timeout)
        .timeout_recv_response(cfg.timeout)
        .timeout_recv_body(None)
        .max_redirects(cfg.max_redirects)
        .build();
    let response = agent
        .run(request)
        .map_err(|e| fail(classify(&e), &format_ureq_error(&e)))?;
    Ok(Opened {
        status: i64::from(response.status().as_u16()),
        headers: header_map(&response),
        body: response.into_body(),
        agent: agent.clone(),
    })
}

/// What kind of cut an error that ended a body is.
fn cut_kind(e: &std::io::Error) -> CutKind {
    // ureq wraps what the connection said in its own error; the truncation is the `io::Error`
    // inside it.
    let inner = e
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<ureq::Error>());
    let eof = e.kind() == std::io::ErrorKind::UnexpectedEof
        || matches!(inner, Some(ureq::Error::Io(io)) if io.kind() == std::io::ErrorKind::UnexpectedEof);
    if eof {
        return CutKind::UnexpectedEnd;
    }
    match classify_io(e) {
        Kind::Timeout => CutKind::Timeout,
        Kind::Tls => CutKind::Tls,
        Kind::Connect => CutKind::Connect,
        _ => CutKind::Other,
    }
}

/// Reads the body on a thread of its own, into `feed`, until it ends, fails, or nobody reads
/// any more. Dropping the reader closes the connection.
fn pump(body: ureq::Body, feed: &Feed) {
    let mut reader = body.into_reader();
    let mut chunk = vec![0u8; 16 << 10];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => return feed.end(None),
            Ok(n) => {
                feed.push(&chunk[..n]);
                if feed.is_detached() {
                    return;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                return feed.end(Some(Cut {
                    kind: cut_kind(&e),
                    why: e.to_string(),
                }));
            }
        }
    }
}

fn perform_with(
    agents: &Agents,
    cfg: RequestCfg,
    body_cap: Option<usize>,
    method: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    body: Option<Vec<u8>>,
) -> Result<Raw, TypedError> {
    let safe_url = redact_url(url);
    let fail = |kind: Kind, e: &dyn std::fmt::Display| {
        kind.error(format!("http: {method} {safe_url} failed: {e}"))
    };
    let mut builder = ureq::http::Request::builder().method(method).uri(url);
    for (name, value) in headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    let request = builder
        .body(body.unwrap_or_default())
        .map_err(|e| fail(classify_build(&e), &redact_text(&e.to_string())))?;
    if !cfg.allow_loopback && request.uri().host().is_some_and(is_blocked_host) {
        return Err(fail(
            Kind::Other,
            &format!(
                "requests to loopback address `{}` are not allowed",
                request.uri().host().unwrap_or_default()
            ),
        ));
    }
    // The timeout is the request's own, so one agent serves every setting.
    let agent = agents.for_uri(request.uri(), cfg.allow_loopback);
    let request = agent
        .configure_request(request)
        .timeout_global(cfg.timeout)
        .max_redirects(cfg.max_redirects)
        .build();
    let mut response = agent
        .run(request)
        .map_err(|e| fail(classify(&e), &format_ureq_error(&e)))?;
    let status = i64::from(response.status().as_u16());
    let out_headers = header_map(&response);
    let hard_limit = cfg.max_bytes.saturating_add(1);
    let take_limit = match body_cap {
        Some(c) if (c as u64) <= cfg.max_bytes => c as u64,
        _ => hard_limit,
    };
    let mut bytes = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(take_limit)
        .read_to_end(&mut bytes)
        .map_err(|e| fail(classify_io(&e), &e))?;
    if bytes.len() as u64 > cfg.max_bytes {
        let msg = if cfg.max_bytes == MAX_BODY {
            format!("the response body is over {} MiB", MAX_BODY >> 20)
        } else {
            format!("the response body is over {} bytes", cfg.max_bytes)
        };
        return Err(fail(Kind::TooLarge, &msg));
    }
    Ok(Raw {
        status,
        headers: out_headers,
        body: bytes,
    })
}

fn run_with_agents(
    cx: &mut Ctx,
    agents: Agents,
    cfg: RequestCfg,
    method: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    body: Option<Vec<u8>>,
) -> Result<Raw, TypedError> {
    let mem_cap = cx.memory_headroom().map(|h| (h / 2).saturating_add(1));
    let (method, url, headers) = (method.to_string(), url.to_string(), headers.clone());
    // On a background thread: inside a coroutine only this coroutine waits.
    let raw =
        cx.run_async(move || perform_with(&agents, cfg, mem_cap, &method, &url, &headers, body))?;
    // The body was read on another thread, outside the `Vm`'s account; it is about to be copied
    // into a Colibri value. If it hit `mem_cap` (clamped by VM headroom), always trigger the
    // memory limit even if headroom grew slightly during `run_async`.
    if mem_cap.is_some_and(|c| raw.body.len() >= c) {
        cx.reserve_memory(usize::MAX);
    }
    cx.reserve_memory(raw.body.len().saturating_mul(2));
    Ok(raw)
}

fn run(
    cx: &mut Ctx,
    method: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    body: Option<Vec<u8>>,
) -> Result<Raw, TypedError> {
    let proxy_env = cx
        .state_mut::<State>()
        .map_or_else(ProxyEnv::empty, |s| ProxyEnv::from_state(s));
    let (timeout, agents) = match cx.state_mut::<HttpState>() {
        Some(state) => {
            let agents = match &state.agents {
                Some((cached_env, agents)) if *cached_env == proxy_env => agents.clone(),
                _ => {
                    let built = Agents::new(proxy_env.to_proxy());
                    state.agents = Some((proxy_env, built.clone()));
                    built
                }
            };
            (state.timeout, agents)
        }
        None => (Some(DEFAULT_TIMEOUT), Agents::new(proxy_env.to_proxy())),
    };
    run_with_agents(
        cx,
        agents,
        RequestCfg::with_timeout(timeout),
        method,
        url,
        headers,
        body,
    )
}

/// The answer to `http.get_stream` and `http.request_stream`: the head, and the body to read.
struct StreamResponse {
    status: i64,
    headers: BTreeMap<String, String>,
    body: Body,
}

// By hand: the body is a host object, which only goes into a struct, never out of one.
impl IntoColibri for StreamResponse {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        let fields = vec![
            ("status", <i64 as IntoColibri>::ty(reg)),
            (
                "headers",
                <BTreeMap<String, String> as IntoColibri>::ty(reg),
            ),
            ("body", <Body as IntoColibri>::ty(reg)),
        ];
        reg.define_struct("StreamResponse", fields)
    }
    fn into_colibri(self, cx: &mut Cx<'_>) -> Value {
        let fields = vec![
            self.status.into_colibri(cx),
            self.headers.into_colibri(cx),
            self.body.into_colibri(cx),
        ];
        cx.new_struct("StreamResponse", fields)
    }
}

/// The body of a streamed response: `StreamResponse.body`.
pub(crate) struct Body {
    request: String,
    feed: Arc<Feed>,
    /// The agent of this stream alone, which holds its connection: shutting it down wakes the
    /// thread that waits for the server, so the connection is let go at once, idle or not.
    agent: Mutex<Option<ureq::Agent>>,
}

impl Body {
    /// Gives up the rest of the body and lets the connection go now.
    fn release(&self) {
        self.feed.close();
        let agent = self
            .agent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(agent) = agent {
            agent.shutdown();
        }
    }
}

impl Drop for Body {
    fn drop(&mut self) {
        // The last reference is gone: nobody reads any more.
        self.release();
    }
}

impl Body {
    fn error(&self, action: &str, fail: Fail) -> TypedError {
        let what = format!("the body of {}", self.request);
        match fail {
            Fail::Closed => Kind::Closed.error(format!(
                "cannot {action} {what}: it was closed (do not use a body after `close()`)"
            )),
            Fail::TooLong(limit) => Kind::LineTooLong.error(format!(
                "cannot {action} {what}: no end within {limit} bytes (see `set_line_limit`)"
            )),
            Fail::NotText => Kind::InvalidData.error(format!(
                "cannot {action} {what}: the line is not UTF-8 text (read binary data with `read`)"
            )),
            Fail::Short { want, have } => Kind::UnexpectedEnd.error(format!(
                "cannot {action} {what}: wanted {want} bytes, the body ended after {have} (they stay readable with `read`)"
            )),
            Fail::Broken(Cut { kind, why }) => {
                let kind = match kind {
                    CutKind::UnexpectedEnd => Kind::UnexpectedEnd,
                    CutKind::Timeout => Kind::Timeout,
                    CutKind::Tls => Kind::Tls,
                    CutKind::Connect => Kind::Connect,
                    CutKind::Other => Kind::Other,
                };
                kind.error(format!("cannot {action} {what}: it was cut short: {why}"))
            }
            Fail::TimedOut(limit) => Kind::Timeout.error(format!(
                "cannot {action} {what}: did not finish within {} seconds (see `set_timeout`; the body is still usable)",
                limit.as_secs_f64()
            )),
            Fail::Wait(why) => Kind::Other.error(format!("cannot {action} {what}: {why}")),
        }
    }

    fn count(&self, n: i64) -> Result<usize, TypedError> {
        usize::try_from(n).map_err(|_| {
            Kind::Other.error(format!(
                "cannot read from the body of {}: {n} is not a number of bytes",
                self.request
            ))
        })
    }
}

impl HostType for Body {
    const NAME: &'static str = "Body";

    fn describe(d: &mut TypeBuilder<Self>) {
        d.show(|b| format!("<Body of {}>", b.request));
        // The next line without its `\n` or `\r\n`, or `none` at the end of the body.
        d.method("read_line", [], |cx: &mut Ctx, this: &Body| {
            let res = feed::read_line(cx, &this.feed, &|f| this.error("read from", f));
            if let Ok(Some(ref line)) = res {
                cx.reserve_memory(line.len());
            }
            res
        });
        // Up to `n` bytes as soon as at least one is there; empty bytes at the end of the body
        // (as `net.Conn.read`).
        d.method(
            "read",
            ["n"],
            |cx: &mut Ctx, this: &Body, n: i64| -> Result<Bytes, TypedError> {
                let n = this.count(n)?;
                let bytes = feed::read_some(cx, &this.feed, n, &|f| this.error("read from", f))?
                    .unwrap_or_default();
                cx.reserve_memory(bytes.len());
                Ok(Bytes(bytes))
            },
        );
        // Exactly `n` bytes, or `UnexpectedEnd` when the body ends first.
        d.method("read_exact", ["n"], |cx: &mut Ctx, this: &Body, n: i64| {
            let n = this.count(n)?;
            if n > feed::MAX_EXACT {
                return Err(Kind::Other.error(format!(
                    "cannot read from the body of {}: {n} bytes at once is too many (read in pieces of at most {})",
                    this.request,
                    feed::MAX_EXACT
                )));
            }
            let bytes = feed::read_exact(cx, &this.feed, n, &|f| this.error("read from", f))?;
            cx.reserve_memory(bytes.len());
            Ok(Bytes(bytes))
        });
        // The bytes before the next `delim`, which is taken off the body with them; `none` at
        // the end of the body with nothing pending.
        d.method(
            "read_until",
            ["delim", "max"],
            |cx: &mut Ctx, this: &Body, delim: Bytes, max: i64| {
                if delim.0.is_empty() || delim.0.len() > feed::MAX_DELIM {
                    return Err(Kind::Other.error(format!(
                        "cannot read from the body of {}: the delimiter has {} bytes (use 1 to {})",
                        this.request,
                        delim.0.len(),
                        feed::MAX_DELIM
                    )));
                }
                let max = match usize::try_from(max) {
                    Ok(m) if m <= feed::MAX_EXACT => m,
                    _ => {
                        return Err(Kind::Other.error(format!(
                            "cannot read from the body of {}: {max} is not a limit for the bytes before the delimiter (use 0 to {})",
                            this.request,
                            feed::MAX_EXACT
                        )));
                    }
                };
                let res = feed::read_until(cx, &this.feed, &delim.0, max, &|f| {
                    this.error("read from", f)
                })?;
                if let Some(ref bytes) = res {
                    cx.reserve_memory(bytes.len());
                }
                Ok(res.map(Bytes))
            },
        );
        // The most bytes `read_line` takes before its end of line.
        d.method(
            "set_line_limit",
            ["bytes"],
            |cx: &mut Ctx, this: &Body, bytes: i64| match usize::try_from(bytes) {
                Ok(n) if (1..=feed::MAX_EXACT).contains(&n) => {
                    this.feed
                        .line_limit
                        .store(n, std::sync::atomic::Ordering::SeqCst);
                }
                _ => cx.raise(format!(
                    "http.Body.set_line_limit: {bytes} is not a line limit (use 1 to {} bytes)",
                    feed::MAX_EXACT
                )),
            },
        );
        // Seconds each later read may take altogether, counted from the call; `0` for no limit.
        // A read that runs out ends with `Timeout` and takes nothing; the body stays usable.
        d.method(
            "set_timeout",
            ["seconds"],
            |cx: &mut Ctx, this: &Body, seconds: f64| {
                if let Err(why) = this.feed.set_timeout(seconds) {
                    cx.raise(format!("http.Body.set_timeout: {why}"));
                }
            },
        );
        // Gives up the rest of the body: what is unread is dropped, reads that wait end with
        // `Closed`, and the connection is shut down at once, even while the server is silent.
        // Never waits; closing twice is fine.
        d.method("close", [], |this: &Body| this.release());
    }
}

/// Sends the request on a background thread and returns when the head is in; the body is then
/// read by a thread of its own.
fn run_stream_with_cfg(
    cx: &mut Ctx,
    proxy_env: ProxyEnv,
    roots: Option<ureq::tls::RootCerts>,
    cfg: RequestCfg,
    method: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    body: Option<Vec<u8>>,
) -> Result<StreamResponse, TypedError> {
    let safe_url = redact_url(url);
    let request = format!("{method} {safe_url}");
    let request_err = request.clone();
    let (m, u, h) = (method.to_string(), url.to_string(), headers.clone());
    // An agent of its own: shutting it down on `close` or drop is what lets the connection go
    // while the server is silent.
    let opened = cx.run_async(move || {
        let own = Agents::with_roots(proxy_env.to_proxy(), roots);
        open_with(&own, cfg, &m, &u, &h, body)
    })?;
    let headroom = cx.memory_headroom();
    let stream_cap = headroom.map_or(STREAM_BUFFER, |h| STREAM_BUFFER.min(h));
    let feed = Feed::new_with_mem_cap(Some(stream_cap), headroom);
    let reader = Arc::clone(&feed);
    // The thread starts here and not in the job: a coroutine cancelled while it waited for the
    // head drops the `Opened` unread, which closes the connection, and nothing is left running.
    std::thread::Builder::new()
        .name("colibri-http-body".into())
        .spawn(move || pump(opened.body, &reader))
        .map_err(|e| {
            Kind::Other.error(format!(
                "http: {request_err} failed: cannot start the thread that reads the body: {e}"
            ))
        })?;
    Ok(StreamResponse {
        status: opened.status,
        headers: opened.headers,
        body: Body {
            request,
            feed,
            agent: Mutex::new(Some(opened.agent)),
        },
    })
}

fn run_stream(
    cx: &mut Ctx,
    method: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    body: Option<Vec<u8>>,
) -> Result<StreamResponse, TypedError> {
    let proxy_env = cx
        .state_mut::<State>()
        .map_or_else(ProxyEnv::empty, |s| ProxyEnv::from_state(s));
    let timeout = cx
        .state_mut::<HttpState>()
        .map_or(Some(DEFAULT_TIMEOUT), |s| s.timeout);
    run_stream_with_cfg(
        cx,
        proxy_env,
        None,
        RequestCfg::with_timeout(timeout),
        method,
        url,
        headers,
        body,
    )
}

fn check_timeout(cx: &mut Ctx, site: &str, seconds: f64) -> Option<Duration> {
    if !seconds.is_finite() || seconds < 0.0 {
        cx.raise(format!(
            "{site}: {seconds} is not a number of seconds (it must be finite and not negative; 0 means no timeout)"
        ));
    }
    (seconds > 0.0).then(|| Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX))
}

fn resolve_url(base: Option<&str>, path_or_url: &str) -> String {
    if path_or_url
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || path_or_url
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        return path_or_url.to_string();
    }
    match base {
        Some(base) => {
            if path_or_url.is_empty() {
                base.to_string()
            } else if path_or_url.starts_with(['?', '#']) {
                format!("{base}{path_or_url}")
            } else {
                format!(
                    "{}/{}",
                    base.trim_end_matches('/'),
                    path_or_url.trim_start_matches('/')
                )
            }
        }
        None => path_or_url.to_string(),
    }
}

fn merge_headers(
    defaults: &BTreeMap<String, String>,
    overrides: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut merged = BTreeMap::new();
    for (k, v) in defaults {
        if !overrides.keys().any(|ok| ok.eq_ignore_ascii_case(k)) {
            merged.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in overrides {
        merged.insert(k.clone(), v.clone());
    }
    merged
}

struct ClientConfig {
    base_url: Option<String>,
    headers: BTreeMap<String, String>,
    timeout: Option<Duration>,
    max_redirects: u32,
    max_bytes: u64,
    allow_loopback: bool,
    /// The roots `https` is checked against instead of the built-in list (`set_roots`).
    roots: Option<ureq::tls::RootCerts>,
    agents: Option<(ProxyEnv, Agents)>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        ClientConfig {
            base_url: None,
            headers: BTreeMap::new(),
            timeout: Some(DEFAULT_TIMEOUT),
            max_redirects: 10,
            max_bytes: MAX_BODY,
            allow_loopback: true,
            roots: None,
            agents: None,
        }
    }
}

/// A reusable HTTP client with its own connection pool, base URL, default headers and limits.
pub(crate) struct Client {
    inner: Mutex<ClientConfig>,
}

impl Client {
    fn new() -> Self {
        Client {
            inner: Mutex::new(ClientConfig::default()),
        }
    }

    /// The roots of `set_roots`, for a request that makes its own agent.
    fn roots(&self) -> Option<ureq::tls::RootCerts> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .roots
            .clone()
    }

    /// Trusts only the certificates of `pem` for `https`, or the built-in list again when `pem`
    /// has none (and says nothing but whitespace).
    fn set_roots(&self, pem: &str) -> Result<(), TypedError> {
        let mut certs = Vec::new();
        for item in ureq::tls::parse_pem(pem.as_bytes()) {
            match item {
                Ok(ureq::tls::PemItem::Certificate(cert)) => certs.push(cert),
                Ok(_) => {}
                Err(e) => {
                    return Err(Kind::Tls.error(format!(
                        "http.Client.set_roots: the PEM text is not valid: {e}"
                    )));
                }
            }
        }
        if certs.is_empty() && !pem.trim().is_empty() {
            return Err(Kind::Tls.error(
                "http.Client.set_roots: the PEM text has no certificate (expected `-----BEGIN CERTIFICATE-----`)",
            ));
        }
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.roots = (!certs.is_empty()).then(|| ureq::tls::RootCerts::new_with_certs(&certs));
        // The pool holds connections that were checked against the old roots.
        inner.agents = None;
        Ok(())
    }

    fn snapshot_for_request(
        &self,
        cx: &mut Ctx,
        path_or_url: &str,
        extra_headers: &BTreeMap<String, String>,
        override_timeout: Option<f64>,
        with_agents: bool,
    ) -> (
        ProxyEnv,
        Option<Agents>,
        RequestCfg,
        String,
        BTreeMap<String, String>,
    ) {
        let override_timeout =
            override_timeout.map(|s| check_timeout(cx, "http.Options.timeout", s));
        let proxy_env = cx
            .state_mut::<State>()
            .map_or_else(ProxyEnv::empty, |s| ProxyEnv::from_state(s));
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let agents = if with_agents {
            let built = match &inner.agents {
                Some((cached_env, agents)) if *cached_env == proxy_env => agents.clone(),
                _ => {
                    let built = Agents::with_roots(proxy_env.to_proxy(), inner.roots.clone());
                    inner.agents = Some((proxy_env.clone(), built.clone()));
                    built
                }
            };
            Some(built)
        } else {
            None
        };
        let url = resolve_url(inner.base_url.as_deref(), path_or_url);
        let headers = merge_headers(&inner.headers, extra_headers);
        let cfg = RequestCfg {
            timeout: override_timeout.unwrap_or(inner.timeout),
            max_redirects: inner.max_redirects,
            max_bytes: inner.max_bytes,
            allow_loopback: inner.allow_loopback,
        };
        drop(inner);
        (proxy_env, agents, cfg, url, headers)
    }

    fn run_request(
        &self,
        cx: &mut Ctx,
        method: &str,
        path_or_url: &str,
        opts: &Options,
    ) -> Result<Raw, TypedError> {
        let (_, agents, cfg, url, headers) =
            self.snapshot_for_request(cx, path_or_url, &opts.headers, opts.timeout, true);
        let body = (!opts.body.is_empty()).then(|| opts.body.as_bytes().to_vec());
        run_with_agents(
            cx,
            agents.expect("requested agents"),
            cfg,
            method,
            &url,
            &headers,
            body,
        )
    }

    fn run_post(&self, cx: &mut Ctx, path_or_url: &str, body: String) -> Result<Raw, TypedError> {
        let mut extra = BTreeMap::new();
        {
            let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if !inner
                .headers
                .keys()
                .any(|k| k.eq_ignore_ascii_case("content-type"))
            {
                extra = content_type("text/plain; charset=utf-8");
            }
        }
        let (_, agents, cfg, url, headers) =
            self.snapshot_for_request(cx, path_or_url, &extra, None, true);
        run_with_agents(
            cx,
            agents.expect("requested agents"),
            cfg,
            "POST",
            &url,
            &headers,
            Some(body.into_bytes()),
        )
    }

    fn run_stream_request(
        &self,
        cx: &mut Ctx,
        method: &str,
        path_or_url: &str,
        opts: &Options,
    ) -> Result<StreamResponse, TypedError> {
        let (proxy_env, _, cfg, url, headers) =
            self.snapshot_for_request(cx, path_or_url, &opts.headers, opts.timeout, false);
        let roots = self.roots();
        let body = (!opts.body.is_empty()).then(|| opts.body.as_bytes().to_vec());
        run_stream_with_cfg(cx, proxy_env, roots, cfg, method, &url, &headers, body)
    }
}

impl HostType for Client {
    const NAME: &'static str = "Client";

    fn describe(d: &mut TypeBuilder<Self>) {
        d.show(|c| {
            let inner = c.inner.lock().unwrap_or_else(PoisonError::into_inner);
            match &inner.base_url {
                Some(base) => format!("<Client {}>", redact_url(base)),
                None => "<Client>".to_string(),
            }
        });
        d.method("set_base_url", ["url"], |this: &Client, url: String| {
            let mut inner = this.inner.lock().unwrap_or_else(PoisonError::into_inner);
            inner.base_url = (!url.is_empty()).then_some(url);
        })
        .no_await();
        d.method(
            "set_header",
            ["name", "value"],
            |this: &Client, name: String, value: String| {
                let mut inner = this.inner.lock().unwrap_or_else(PoisonError::into_inner);
                inner.headers.retain(|k, _| !k.eq_ignore_ascii_case(&name));
                inner.headers.insert(name, value);
            },
        )
        .no_await();
        d.method("remove_header", ["name"], |this: &Client, name: String| {
            let mut inner = this.inner.lock().unwrap_or_else(PoisonError::into_inner);
            inner.headers.retain(|k, _| !k.eq_ignore_ascii_case(&name));
        })
        .no_await();
        d.method(
            "set_timeout",
            ["seconds"],
            |cx: &mut Ctx, this: &Client, seconds: f64| {
                let timeout = check_timeout(cx, "http.Client.set_timeout", seconds);
                let mut inner = this.inner.lock().unwrap_or_else(PoisonError::into_inner);
                inner.timeout = timeout;
            },
        )
        .no_await();
        d.method(
            "set_max_redirects",
            ["n"],
            |cx: &mut Ctx, this: &Client, n: i64| {
                let Ok(n) = u32::try_from(n) else {
                    cx.raise(format!(
                        "http.Client.set_max_redirects: {n} is not a redirect limit (use 0 or more)"
                    ));
                };
                let mut inner = this.inner.lock().unwrap_or_else(PoisonError::into_inner);
                inner.max_redirects = n;
            },
        )
        .no_await();
        d.method(
            "set_max_bytes",
            ["n"],
            |cx: &mut Ctx, this: &Client, n: i64| {
                let Ok(n) = u64::try_from(n) else {
                    cx.raise(format!(
                        "http.Client.set_max_bytes: {n} is not a byte limit (use 0 or more)"
                    ));
                };
                let mut inner = this.inner.lock().unwrap_or_else(PoisonError::into_inner);
                inner.max_bytes = n;
            },
        )
        .no_await();
        // Trusts only the certificates of `pem` for `https`, in place of the built-in list: for a
        // server whose certificate is from a private authority. Whitespace gives the built-in
        // list back.
        d.method("set_roots", ["pem"], |this: &Client, pem: String| {
            this.set_roots(&pem)
        });
        d.method("set_allow_loopback", ["on"], |this: &Client, on: bool| {
            let mut inner = this.inner.lock().unwrap_or_else(PoisonError::into_inner);
            inner.allow_loopback = on;
        })
        .no_await();
        d.method(
            "get",
            ["path_or_url"],
            |cx: &mut Ctx, this: &Client, path_or_url: String| {
                this.run_request(cx, "GET", &path_or_url, &Options::default())
                    .map(Response::from)
            },
        );
        d.method(
            "post",
            ["path_or_url", "body"],
            |cx: &mut Ctx, this: &Client, path_or_url: String, body: String| {
                this.run_post(cx, &path_or_url, body).map(Response::from)
            },
        );
        d.method(
            "request",
            ["method", "path_or_url", "opts"],
            |cx: &mut Ctx, this: &Client, method: String, path_or_url: String, opts: Options| {
                let method = check_method(&method)?;
                this.run_request(cx, &method, &path_or_url, &opts)
                    .map(Response::from)
            },
        );
        d.method(
            "get_stream",
            ["path_or_url"],
            |cx: &mut Ctx, this: &Client, path_or_url: String| {
                this.run_stream_request(cx, "GET", &path_or_url, &Options::default())
            },
        );
        d.method(
            "request_stream",
            ["method", "path_or_url", "opts"],
            |cx: &mut Ctx, this: &Client, method: String, path_or_url: String, opts: Options| {
                let method = check_method(&method)?;
                this.run_stream_request(cx, &method, &path_or_url, &opts)
            },
        );
    }
}

pub(crate) fn register(vm: &mut Vm) -> Result<(), Error> {
    Kind::declare(vm)?;
    vm.insert_state(HttpState {
        timeout: Some(DEFAULT_TIMEOUT),
        agents: None,
    });
    let mut m = vm.std_module("http");
    // The text calls: the body goes in as text and comes back as lossy text.
    needs(
        Cap::Net,
        m.register_fn_named("get", ["url"], |cx: &mut Ctx, url: String| {
            run(cx, "GET", &url, &BTreeMap::new(), None).map(Response::from)
        }),
    )?;
    needs(
        Cap::Net,
        m.register_fn_named(
            "post",
            ["url", "body"],
            |cx: &mut Ctx, url: String, body: String| {
                let headers = content_type("text/plain; charset=utf-8");
                run(cx, "POST", &url, &headers, Some(body.into_bytes())).map(Response::from)
            },
        ),
    )?;
    needs(
        Cap::Net,
        m.register_fn_named(
            "post_as",
            ["url", "body", "content_type"],
            |cx: &mut Ctx, url: String, body: String, kind: String| {
                run(
                    cx,
                    "POST",
                    &url,
                    &content_type(&kind),
                    Some(body.into_bytes()),
                )
                .map(Response::from)
            },
        ),
    )?;
    needs(
        Cap::Net,
        m.register_fn_named(
            "request",
            ["method", "url", "headers", "body"],
            |cx: &mut Ctx,
             method: String,
             url: String,
             headers: BTreeMap<String, String>,
             body: String| {
                let method = check_method(&method)?;
                let body = if body.is_empty() {
                    None
                } else {
                    Some(body.into_bytes())
                };
                run(cx, &method, &url, &headers, body).map(Response::from)
            },
        ),
    )?;
    // The `Bytes` calls: the body goes in and comes back as it is, and no text copy is made.
    needs(
        Cap::Net,
        m.register_fn_named("get_bytes", ["url"], |cx: &mut Ctx, url: String| {
            run(cx, "GET", &url, &BTreeMap::new(), None).map(BytesResponse::from)
        }),
    )?;
    // Like `request`, with a body that is not text (an empty `Bytes` sends no body).
    needs(
        Cap::Net,
        m.register_fn_named(
            "request_bytes",
            ["method", "url", "headers", "data"],
            |cx: &mut Ctx,
             method: String,
             url: String,
             headers: BTreeMap<String, String>,
             data: Bytes| {
                let method = check_method(&method)?;
                let body = if data.is_empty() { None } else { Some(data.0) };
                run(cx, &method, &url, &headers, body).map(BytesResponse::from)
            },
        ),
    )?;
    // The streaming calls: they return when the head is in, and the body is read as it comes.
    m.register_type::<Body>()?;
    needs(
        Cap::Net,
        m.register_fn_named("get_stream", ["url"], |cx: &mut Ctx, url: String| {
            run_stream(cx, "GET", &url, &BTreeMap::new(), None)
        }),
    )?;
    needs(
        Cap::Net,
        m.register_fn_named(
            "request_stream",
            ["method", "url", "headers", "body"],
            |cx: &mut Ctx,
             method: String,
             url: String,
             headers: BTreeMap<String, String>,
             body: String| {
                let method = check_method(&method)?;
                let body = if body.is_empty() {
                    None
                } else {
                    Some(body.into_bytes())
                };
                run_stream(cx, &method, &url, &headers, body)
            },
        ),
    )?;
    // A `BytesResponse` as a `Response`: the body decoded as text, lossily.
    needs(
        Cap::Net,
        m.register_fn_named(
            "to_text",
            ["response"],
            |cx: &mut Ctx, response: BytesResponse| {
                cx.reserve_memory(response.body.len().saturating_mul(2));
                Response {
                    status: response.status,
                    headers: response.headers,
                    body: String::from_utf8_lossy(&response.body).into_owned(),
                }
            },
        ),
    )?;
    // A reusable client with its own connection pool, base URL, headers and limits.
    m.register_type::<Client>()?;
    needs(Cap::Net, m.register_fn_named("client", [], Client::new))?;
    needs(
        Cap::Net,
        m.register_fn_named("options", [], Options::default),
    )?;
    // Gated like the rest of the module, so `import http` never needs a second look.
    needs(
        Cap::Net,
        m.register_fn_named("set_timeout", ["seconds"], |cx: &mut Ctx, seconds: f64| {
            let timeout = check_timeout(cx, "http.set_timeout", seconds);
            if let Some(state) = cx.state_mut::<HttpState>() {
                state.timeout = timeout;
            }
        }),
    )?;
    Ok(())
}

/// The method in upper case, or an error when it is not a method name.
fn check_method(method: &str) -> Result<String, TypedError> {
    if method.is_empty() || !method.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(Kind::Other.error(format!("http: `{method}` is not an HTTP method")));
    }
    Ok(method.to_ascii_uppercase())
}

fn content_type(kind: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("content-type".to_string(), kind.to_string())])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_name_lookup_is_dns() {
        // What ureq returns when `to_socket_addrs()` fails (no real lookup in a test).
        let lookup = ureq::Error::Io(std::io::Error::other(
            "failed to lookup address information: Name or service not known",
        ));
        assert_eq!(classify(&lookup), Kind::Dns);
        assert_eq!(classify(&ureq::Error::HostNotFound), Kind::Dns);
        // Other I/O failures keep their kinds.
        let refused = ureq::Error::Io(std::io::ErrorKind::ConnectionRefused.into());
        assert_eq!(classify(&refused), Kind::Connect);
        let other = ureq::Error::Io(std::io::Error::other("something else"));
        assert_eq!(classify(&other), Kind::Other);
    }

    #[test]
    fn only_a_bad_url_is_an_invalid_url() {
        let build = |name: &str, value: &str, uri: &str| {
            ureq::http::Request::builder()
                .uri(uri)
                .header(name, value)
                .body(())
                .unwrap_err()
        };
        assert_eq!(
            classify_build(&build("x-ok", "1", "http://exa mple.com/")),
            Kind::InvalidUrl
        );
        assert_eq!(
            classify_build(&build("bad name", "1", "http://example.com/")),
            Kind::Other
        );
        assert_eq!(
            classify_build(&build("x-ok", "line\nbreak", "http://example.com/")),
            Kind::Other
        );
        let method = ureq::http::Request::builder()
            .method("BAD METHOD")
            .uri("http://example.com/")
            .body(())
            .unwrap_err();
        assert_eq!(classify_build(&method), Kind::Other);
    }

    /// A listener on a free port, and its address as a URL host and port.
    fn listener() -> (std::net::TcpListener, u16) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        (l, port)
    }

    /// Serves one request on `l`: answers `200` with `who` as the body, and gives the first
    /// line of the request.
    fn serve_one(l: std::net::TcpListener, who: &'static str) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            use std::io::{BufRead, BufReader, Write};
            let (mut conn, _) = l.accept().unwrap();
            let mut reader = BufReader::new(conn.try_clone().unwrap());
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            // The rest of the head, up to the blank line.
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
            }
            let _ = write!(
                conn,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{who}",
                who.len()
            );
            first.trim().to_string()
        })
    }

    fn get_through(agents: &Agents, url: &str) -> Result<Raw, TypedError> {
        perform_with(
            agents,
            RequestCfg::with_timeout(Some(Duration::from_secs(20))),
            None,
            "GET",
            url,
            &BTreeMap::new(),
            None,
        )
    }

    #[test]
    fn the_machine_itself_is_loopback() {
        for host in [
            "localhost",
            "LocalHost",
            "localhost.",
            "app.localhost",
            "127.0.0.1",
            "127.1.2.3",
            "[::1]",
            "[0:0:0:0:0:0:0:1]",
            "[::ffff:127.0.0.1]",
            "[::ffff:127.1.2.3]",
        ] {
            assert!(is_loopback(host), "{host}");
        }
        for host in [
            "example.com",
            "localhost.example.com",
            "mylocalhost",
            "128.0.0.1",
            "10.0.0.1",
            "[::2]",
            "[fe80::1]",
            "127.0.0.1.example.com",
            "",
        ] {
            assert!(!is_loopback(host), "{host}");
        }
    }

    /// A request to 127.0.0.1, to `localhost` and to `[::1]` goes straight to the server even
    /// though a proxy is set; a request to any other name goes to the proxy. All on the
    /// machine itself: the "proxy" is a listener of the test, and nothing leaves the machine.
    #[test]
    fn a_proxy_is_not_used_for_the_machine_itself() {
        let (proxy_listener, proxy_port) = listener();
        let proxy = ureq::Proxy::new(&format!("http://127.0.0.1:{proxy_port}")).unwrap();
        let agents = Agents::new(Some(proxy));

        // Straight to the server, by address.
        let (server, port) = listener();
        let served = serve_one(server, "server");
        let raw = get_through(&agents, &format!("http://127.0.0.1:{port}/a")).unwrap();
        assert_eq!(raw.body, b"server");
        assert_eq!(served.join().unwrap(), "GET /a HTTP/1.1");

        // By name: `localhost` may resolve to the IPv6 address first, where nothing listens,
        // and the connection then goes on to the IPv4 one.
        let (server, port) = listener();
        let served = serve_one(server, "named");
        let raw = get_through(&agents, &format!("http://localhost:{port}/b")).unwrap();
        assert_eq!(raw.body, b"named");
        assert_eq!(served.join().unwrap(), "GET /b HTTP/1.1");

        // Nothing came to the proxy.
        proxy_listener.set_nonblocking(true).unwrap();
        assert!(proxy_listener.accept().is_err(), "the proxy was used");
        proxy_listener.set_nonblocking(false).unwrap();

        // Any other host goes through it: the proxy is asked to open a tunnel to the host (the
        // proxy closes it, so the request itself fails, which is not what is looked at).
        let tunnel = std::thread::spawn(move || {
            use std::io::{BufRead, BufReader, Write};
            let (mut conn, _) = proxy_listener.accept().unwrap();
            let mut first = String::new();
            BufReader::new(conn.try_clone().unwrap())
                .read_line(&mut first)
                .unwrap();
            let _ = conn.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n");
            first.trim().to_string()
        });
        let _ = get_through(&agents, "http://app.test:8080/c");
        assert_eq!(tunnel.join().unwrap(), "CONNECT app.test:8080 HTTP/1.1");
    }

    /// A request to the machine itself follows a redirect to the machine itself, `127.0.0.2`
    /// included, with ureq's own rules; one to any other host fails and says why, and nothing
    /// reaches the proxy.
    #[test]
    fn a_redirect_from_the_machine_itself_stays_on_it() {
        let (proxy_listener, proxy_port) = listener();
        let proxy = ureq::Proxy::new(&format!("http://127.0.0.1:{proxy_port}")).unwrap();
        let agents = Agents::new(Some(proxy));

        // To another loopback address, by 127.0.0.1 then 127.0.0.2. macOS gives the loopback
        // interface 127.0.0.1 alone, so 127.0.0.2 cannot be bound there.
        let targets: &[&str] = if cfg!(target_os = "macos") {
            &["127.0.0.1"]
        } else {
            &["127.0.0.1", "127.0.0.2"]
        };
        for &target in targets {
            let (last, last_port) = std::net::TcpListener::bind(format!("{target}:0"))
                .map(|l| {
                    let p = l.local_addr().unwrap().port();
                    (l, p)
                })
                .unwrap_or_else(|_| panic!("{target} is not available"));
            let (first, first_port) = listener();
            let hop = redirect_once(first, format!("http://{target}:{last_port}/end"));
            let served = serve_one(last, "end");
            let raw =
                get_through(&agents, &format!("http://127.0.0.1:{first_port}/start")).unwrap();
            assert_eq!(raw.body, b"end", "{target}");
            assert_eq!(hop.join().unwrap(), "GET /start HTTP/1.1");
            assert_eq!(served.join().unwrap(), "GET /end HTTP/1.1");
        }

        // To a name that is not the machine itself.
        let (first, first_port) = listener();
        let hop = redirect_once(first, "http://app.test:8080/out".to_string());
        let e = get_through(&agents, &format!("http://127.0.0.1:{first_port}/start"))
            .err()
            .expect("the redirect is refused");
        assert!(
            e.message().contains(
                "a redirect from a loopback address to `app.test` is not followed without the proxy"
            ),
            "{}",
            e.message()
        );
        assert_eq!(hop.join().unwrap(), "GET /start HTTP/1.1");

        // To an address that is not loopback. A connection to 0.0.0.0 reaches this machine on
        // Linux, so without the refusal the redirect would be served by `unused` (never
        // joined: it waits for a request that must not come).
        let (unused, unused_port) = listener();
        let _waiting = serve_one(unused, "end");
        let (first, first_port) = listener();
        let hop = redirect_once(first, format!("http://0.0.0.0:{unused_port}/out"));
        let e = get_through(&agents, &format!("http://127.0.0.1:{first_port}/start"))
            .err()
            .expect("the redirect to 0.0.0.0 is refused");
        assert!(
            e.message().contains(
                "a redirect from a loopback address to `0.0.0.0` is not followed without the proxy"
            ),
            "{}",
            e.message()
        );
        assert_eq!(hop.join().unwrap(), "GET /start HTTP/1.1");
        proxy_listener.set_nonblocking(true).unwrap();
        assert!(proxy_listener.accept().is_err(), "the proxy was used");
    }

    /// A server of the test that answers a request with a redirect to `to`.
    fn redirect_once(l: std::net::TcpListener, to: String) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            use std::io::{BufRead, BufReader, Write};
            let (mut conn, _) = l.accept().unwrap();
            let mut reader = BufReader::new(conn.try_clone().unwrap());
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            let _ = write!(
                conn,
                "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            first.trim().to_string()
        })
    }

    #[test]
    fn url_credentials_are_redacted_in_errors() {
        assert_eq!(
            redact_url("http://user:secret@example.com/path?q=1"),
            "http://example.com/path?q=1"
        );
        assert_eq!(
            redact_url("https://token@api.example.com:8443/v1"),
            "https://api.example.com:8443/v1"
        );
        assert_eq!(
            redact_url("//user:secret@example.com/path?q=1"),
            "//example.com/path?q=1"
        );
        assert_eq!(
            redact_url("http://user:p/ass@example.com/path?email=a@b"),
            "http://example.com/path?email=a@b"
        );
        assert_eq!(
            redact_url("http://user:p?a=1@example.com/path"),
            "http://example.com/path"
        );
        assert_eq!(
            redact_url("http://user:p#frag@example.com/path"),
            "http://example.com/path"
        );
        assert_eq!(
            redact_url("http://example.com:8080/@alice/posts"),
            "http://example.com:8080/@alice/posts"
        );
        assert_eq!(
            redact_url("http://example.com/user@host?email=a@b"),
            "http://example.com/user@host?email=a@b"
        );
        assert_eq!(redact_url("not a url"), "not a url");

        let bad_uri =
            ureq::Error::BadUri("//alice:hunter2@example.com/path is missing scheme".into());
        let formatted = format_ureq_error(&bad_uri);
        assert!(!formatted.contains("alice"), "{formatted}");
        assert!(!formatted.contains("hunter2"), "{formatted}");
        assert!(formatted.contains("//example.com/path"), "{formatted}");

        let agents = Agents::new(None);
        let err = get_through(&agents, "http://alice:hunter2@127.0.0.1:1/secret")
            .err()
            .expect("connection refused");
        let msg = err.message();
        assert!(!msg.contains("alice"), "{msg}");
        assert!(!msg.contains("hunter2"), "{msg}");
        assert!(msg.contains("http://127.0.0.1:1/secret"), "{msg}");
    }

    #[test]
    fn client_show_redacts_base_url_credentials() {
        let out = colibri_runtime::SharedBuffer::new();
        let mut vm = Vm::builder()
            .stdout(Box::new(out.clone()))
            .allow(Cap::Net)
            .build();
        crate::install(&mut vm).unwrap();
        vm.load_source(
            "app/main.colibri",
            r#"import http
fn main() {
    let c = http.client()
    print(c)
    c.set_base_url("https://alice:hunter2@api.example.com/v1")
    print(c)
}
"#,
        )
        .unwrap();
        vm.run_main().unwrap();
        let rendered = out.contents();
        assert!(!rendered.contains("alice"), "{rendered}");
        assert!(!rendered.contains("hunter2"), "{rendered}");
        assert_eq!(rendered, "<Client>\n<Client https://api.example.com/v1>\n");
    }

    #[test]
    fn legacy_ipv4_and_unspecified_hosts_are_blocked() {
        for host in [
            "127.1",
            "127.0.1",
            "2130706433",
            "0x7f000001",
            "0177.0.0.1",
            "017700000001",
            "0.0.0.0",
            "0",
            "0.0",
            "[::]",
            "[0:0:0:0:0:0:0:0]",
            "[::ffff:0.0.0.0]",
            "[::ffff:127.0.0.1]",
        ] {
            assert!(is_blocked_host(host), "{host}");
        }
        assert!(is_loopback("127.1"));
        assert!(is_loopback("2130706433"));
        assert!(is_loopback("0x7f000001"));
        assert!(!is_loopback("0.0.0.0"));
        assert!(!is_loopback("[::]"));
        assert!(is_unspecified("0.0.0.0"));
        assert!(is_unspecified("[::]"));
        assert!(is_unspecified("[::ffff:0.0.0.0]"));
        assert!(!is_blocked_host("example.com"));
        assert!(!is_blocked_host("1.2.3.4"));
    }

    #[test]
    fn client_resolves_base_url_and_merges_headers() {
        assert_eq!(
            resolve_url(Some("https://api.example.com/v1/"), "/items"),
            "https://api.example.com/v1/items"
        );
        assert_eq!(
            resolve_url(Some("https://api.example.com/v1"), "items"),
            "https://api.example.com/v1/items"
        );
        assert_eq!(
            resolve_url(Some("https://api.example.com/items"), "?page=2"),
            "https://api.example.com/items?page=2"
        );
        assert_eq!(
            resolve_url(Some("https://api.example.com/v1"), "http://other.test/a"),
            "http://other.test/a"
        );
        assert_eq!(
            resolve_url(None, "https://example.com/x"),
            "https://example.com/x"
        );

        let defaults = BTreeMap::from([
            ("Authorization".to_string(), "Bearer old".to_string()),
            ("X-Default".to_string(), "1".to_string()),
        ]);
        let overrides = BTreeMap::from([
            ("authorization".to_string(), "Bearer new".to_string()),
            ("X-Req".to_string(), "2".to_string()),
        ]);
        let merged = merge_headers(&defaults, &overrides);
        assert_eq!(merged.get("X-Default").map(String::as_str), Some("1"));
        assert_eq!(
            merged.get("authorization").map(String::as_str),
            Some("Bearer new")
        );
        assert!(!merged.contains_key("Authorization"));
        assert_eq!(merged.get("X-Req").map(String::as_str), Some("2"));
    }
}
