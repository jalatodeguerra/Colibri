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
//!
//! A call runs the request on a background thread (`Ctx::run_async`, ARCHITECTURE §22). Inside
//! a coroutine only that coroutine waits: the others keep running and several requests
//! overlap. On the main fiber the call runs the event loop while it waits, so coroutines
//! started earlier keep running there too. Cancelling the waiting coroutine abandons the
//! request (the thread finishes on its own and its result is dropped).

use std::collections::BTreeMap;
use std::io::Read;
use std::time::Duration;

use colibri_runtime::{Bytes, Cap, Ctx, Error, TypedError, Vm};

use crate::config::State;
use crate::errors::error_kind;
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

/// The two agents requests go through, so connections to the same host are kept and reused.
/// Neither has a timeout of its own: each request sets it.
#[derive(Clone)]
struct Agents {
    /// Uses the proxy the environment names (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, and
    /// `NO_PROXY` for the hosts to go to directly), if any.
    proxied: ureq::Agent,
    /// Never uses a proxy: for the machine's own address.
    direct: ureq::Agent,
}

impl Agents {
    /// The agents for `proxy`: what the environment gave for the first, none for the second.
    /// Both follow redirects with ureq's own rules; the second can only reach the machine
    /// itself (see [`LoopbackOnly`]).
    fn new(proxy: Option<ureq::Proxy>) -> Agents {
        let config = |proxy| {
            ureq::Agent::config_builder()
                .timeout_global(None)
                // A 404 is a response, not a failure.
                .http_status_as_error(false)
                .proxy(proxy)
                .build()
        };
        Agents {
            proxied: config(proxy).into(),
            direct: ureq::Agent::with_parts(
                config(None),
                ureq::unversioned::transport::DefaultConnector::default(),
                LoopbackOnly,
            ),
        }
    }

    /// The agent for a request to `uri`: a request to the machine itself never goes through a
    /// proxy: it could not reach it, and the request has no business with it.
    fn for_uri(&self, uri: &ureq::http::Uri) -> &ureq::Agent {
        if uri.host().is_some_and(is_loopback) {
            &self.direct
        } else {
            &self.proxied
        }
    }
}

/// Whether a host of a URL (`Uri::host`: an IPv6 address keeps its brackets) is the machine
/// itself: `localhost` and its subdomains, an IPv4 address in `127.0.0.0/8` and `::1`.
fn is_loopback(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = bare.parse::<std::net::IpAddr>() {
        return ip.to_canonical().is_loopback();
    }
    let host = host.to_ascii_lowercase();
    host == "localhost" || host.ends_with(".localhost")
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

/// Strips `userinfo@` from a URL before placing it in an error message so credentials are never
/// leaked in logs or error strings.
fn redact_url(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let auth_start = scheme_end + 3;
    let rest = &url[auth_start..];
    let auth_end = auth_start + rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &url[auth_start..auth_end];
    let Some(at_rel) = authority.rfind('@') else {
        return url.to_string();
    };
    let mut out = String::with_capacity(url.len() - (at_rel + 1));
    out.push_str(&url[..auth_start]);
    out.push_str(&url[auth_start + at_rel + 1..]);
    out
}

fn can_reserve(cx: &mut Ctx, bytes: usize) -> bool {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        cx.reserve_memory(bytes);
    }))
    .is_ok()
}

fn reserve_headroom(cx: &mut Ctx, max_cap: usize) -> Option<usize> {
    if can_reserve(cx, max_cap) {
        return None;
    }
    let mut lo = 0usize;
    let mut hi = max_cap;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if can_reserve(cx, mid) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    Some(lo)
}

fn perform_with(
    agents: &Agents,
    timeout: Option<Duration>,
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
        .map_err(|e| fail(classify_build(&e), &e))?;
    // The timeout is the request's own, so one agent serves every setting.
    let agent = agents.for_uri(request.uri());
    let request = agent
        .configure_request(request)
        .timeout_global(timeout)
        .build();
    let mut response = agent.run(request).map_err(|e| fail(classify(&e), &e))?;
    let status = i64::from(response.status().as_u16());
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
    let take_limit = match body_cap {
        Some(c) if (c as u64) <= MAX_BODY => c as u64,
        _ => MAX_BODY + 1,
    };
    let mut bytes = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(take_limit)
        .read_to_end(&mut bytes)
        .map_err(|e| fail(classify_io(&e), &e))?;
    if bytes.len() as u64 > MAX_BODY {
        return Err(fail(
            Kind::TooLarge,
            &format!("the response body is over {} MiB", MAX_BODY >> 20),
        ));
    }
    Ok(Raw {
        status,
        headers: out_headers,
        body: bytes,
    })
}

fn run(
    cx: &mut Ctx,
    method: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    body: Option<Vec<u8>>,
) -> Result<Raw, TypedError> {
    let mem_cap = reserve_headroom(cx, (MAX_BODY as usize).saturating_mul(2))
        .map(|h| (h / 2).saturating_add(1));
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
    let (method, url, headers) = (method.to_string(), url.to_string(), headers.clone());
    // On a background thread: inside a coroutine only this coroutine waits.
    let raw = cx.run_async(move || {
        perform_with(&agents, timeout, mem_cap, &method, &url, &headers, body)
    })?;
    // The body was read on another thread, outside the `Vm`'s account; it is about to be copied
    // into a Colibri value.
    cx.reserve_memory(raw.body.len().saturating_mul(2));
    Ok(raw)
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
    // A `BytesResponse` as a `Response`: the body decoded as text, lossily.
    needs(
        Cap::Net,
        m.register_fn_named("to_text", ["response"], |cx: &mut Ctx, response: BytesResponse| {
            cx.reserve_memory(response.body.len().saturating_mul(2));
            Response {
                status: response.status,
                headers: response.headers,
                body: String::from_utf8_lossy(&response.body).into_owned(),
            }
        }),
    )?;
    // Gated like the rest of the module, so `import http` never needs a second look.
    needs(
        Cap::Net,
        m.register_fn_named("set_timeout", ["seconds"], |cx: &mut Ctx, seconds: f64| {
            if !seconds.is_finite() || seconds < 0.0 {
                cx.raise(format!(
                    "http.set_timeout: {seconds} is not a number of seconds (it must be finite and not negative; 0 means no timeout)"
                ));
            }
            let timeout = (seconds > 0.0)
                .then(|| Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX));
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
            Some(Duration::from_secs(20)),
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
            redact_url("http://example.com/user@host?email=a@b"),
            "http://example.com/user@host?email=a@b"
        );
        assert_eq!(redact_url("not a url"), "not a url");

        let agents = Agents::new(None);
        let err = get_through(&agents, "http://alice:hunter2@127.0.0.1:1/secret")
            .err()
            .expect("connection refused");
        let msg = err.message();
        assert!(!msg.contains("alice"), "{msg}");
        assert!(!msg.contains("hunter2"), "{msg}");
        assert!(msg.contains("http://127.0.0.1:1/secret"), "{msg}");
    }
}
