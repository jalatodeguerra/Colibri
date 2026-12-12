//! TLS for `net`, with rustls (the `tls` feature): the settings a script builds (`Client`,
//! `Server`), the session on one connection (`Session`), and the words for what goes wrong.
//!
//! A `Session` never waits. Its calls (`step`, `read`, `write`, `flush`) move what the socket
//! gives and takes right now, and answer `WouldBlock` when the socket has to be waited for;
//! `Conn` waits on the poller, the same wait as for a plain socket, and asks again. Nothing is
//! held across a wait: the rustls connection sits behind a mutex that each call takes for its
//! own length only.

use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use rustls::client::ClientConfig;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::crypto::ring::default_provider;
use rustls::pki_types::pem::{Error as PemError, PemObject};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::{ClientHello, ResolvesServerCert, ServerConfig};
use rustls::sign::CertifiedKey;
use rustls::{
    AlertDescription, CertificateError, ClientConnection, Connection, DigitallySignedStruct,
    Error as TlsError, RootCertStore, ServerConnection, SignatureScheme,
};

use colibri_runtime::TypedError;

use super::error::Kind;
use super::transport::Step;

/// The most plaintext one `write` call hands to rustls: it is flushed to the socket before the
/// next call takes more, so a connection never holds more than this unsent.
const WRITE_CHUNK: usize = 64 * 1024;

/// The most TLS bytes `read` takes in a row that hold no data for the program (session tickets,
/// key updates: a peer can send them without end) before it answers `Interrupted`, so that the
/// caller lets the other coroutines run, and sees a cancel or its deadline, before it reads on.
#[cfg(not(test))]
const QUIET_LIMIT: usize = 64 * 1024;
/// The unit test's peer is a rustls server, which sends its tickets as one flight; a rustls
/// client takes no more than 64 KiB of a flight, so the test feeds 13 KB and the limit is lower.
#[cfg(test)]
const QUIET_LIMIT: usize = 4 * 1024;

fn provider() -> Arc<CryptoProvider> {
    Arc::new(default_provider())
}

fn tls_error(message: impl Into<String>) -> TypedError {
    Kind::Tls.error(message)
}

// ---- what a script builds ----

/// What a client trusts: the webpki roots, the roots a script added, or nothing at all (insecure).
pub(super) struct Client {
    settings: Mutex<ClientSettings>,
}

struct ClientSettings {
    extra: Vec<CertificateDer<'static>>,
    insecure: bool,
    built: Option<Arc<ClientConfig>>,
}

impl Client {
    pub(super) fn new() -> Client {
        Client {
            settings: Mutex::new(ClientSettings {
                extra: Vec::new(),
                insecure: false,
                built: None,
            }),
        }
    }

    /// Adds the certificates of `pem` (a root, or several) to what this client trusts. Nothing
    /// changes when one of them is not a usable trust anchor.
    pub(super) fn add_roots(&self, pem: &str) -> Result<(), TypedError> {
        let certs = certificates(pem.as_bytes())?;
        let mut check = RootCertStore::empty();
        for cert in &certs {
            check.add(cert.clone()).map_err(|e| {
                tls_error(format!(
                    "net.TlsClient.add_roots: a certificate cannot be a trust anchor: {e}"
                ))
            })?;
        }
        let mut s = lock(&self.settings);
        s.extra.extend(certs);
        s.built = None;
        Ok(())
    }

    pub(super) fn set_insecure(&self, on: bool) {
        let mut s = lock(&self.settings);
        s.insecure = on;
        s.built = None;
    }

    /// A session for a connection to `name` (a host name or an IP address), which is what the
    /// certificate is checked against and what is sent as the server name.
    pub(super) fn session(&self, name: &str) -> Result<Session, TypedError> {
        let server_name = ServerName::try_from(name.to_string()).map_err(|_| {
            tls_error(format!(
                "`{name}` is not a server name TLS can check a certificate for (use a host name, or an IP address)"
            ))
        })?;
        let config = self.config()?;
        let conn = ClientConnection::new(config, server_name)
            .map_err(|e| tls_error(format!("cannot start TLS: {e}")))?;
        Ok(Session::new(Connection::Client(conn)))
    }

    fn config(&self) -> Result<Arc<ClientConfig>, TypedError> {
        let mut s = lock(&self.settings);
        if let Some(built) = &s.built {
            return Ok(Arc::clone(built));
        }
        let provider = provider();
        let builder = ClientConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .map_err(|e| tls_error(format!("cannot set up TLS: {e}")))?;
        let config = if s.insecure {
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(AcceptAnything { provider }))
                .with_no_client_auth()
        } else {
            let mut roots = RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            for cert in &s.extra {
                roots
                    .add(cert.clone())
                    .map_err(|e| tls_error(format!("a root certificate is not usable: {e}")))?;
            }
            builder.with_root_certificates(roots).with_no_client_auth()
        };
        let config = Arc::new(config);
        s.built = Some(Arc::clone(&config));
        Ok(config)
    }
}

/// The verifier of `set_insecure(true)`: believes every certificate and every signature.
#[derive(Debug)]
struct AcceptAnything {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for AcceptAnything {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// The certificate and key a server presents. One rustls config serves every connection; the
/// certificate it hands out is looked up at each handshake, so `reload` is seen by the next one.
pub(super) struct Server {
    config: Arc<ServerConfig>,
    current: Arc<Current>,
    /// Where `reload` reads from: the two files, or nowhere (the settings came as text).
    files: Option<(String, String)>,
}

#[derive(Debug)]
struct Current(RwLock<Arc<CertifiedKey>>);

impl ResolvesServerCert for Current {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(Arc::clone(
            &self.0.read().unwrap_or_else(PoisonError::into_inner),
        ))
    }
}

impl Server {
    pub(super) fn from_pem(cert_pem: &str, key_pem: &str) -> Result<Server, TypedError> {
        Server::make(load_key(cert_pem.as_bytes(), key_pem.as_bytes())?, None)
    }

    pub(super) fn from_files(cert_path: &str, key_path: &str) -> Result<Server, TypedError> {
        let (cert, key) = read_pair(cert_path, key_path)?;
        Server::make(
            load_key(&cert, &key)?,
            Some((cert_path.to_string(), key_path.to_string())),
        )
    }

    fn make(key: CertifiedKey, files: Option<(String, String)>) -> Result<Server, TypedError> {
        let current = Arc::new(Current(RwLock::new(Arc::new(key))));
        let config = ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .map_err(|e| tls_error(format!("cannot set up TLS: {e}")))?
            .with_no_client_auth()
            .with_cert_resolver(Arc::clone(&current) as Arc<dyn ResolvesServerCert>);
        Ok(Server {
            config: Arc::new(config),
            current,
            files,
        })
    }

    /// Reads the files again and, when they hold a usable certificate and a key that matches
    /// it, serves them from the next handshake on. Anything else leaves what is served as it is.
    pub(super) fn reload(&self) -> Result<(), TypedError> {
        let Some((cert_path, key_path)) = &self.files else {
            return Err(tls_error(
                "net.TlsServer.reload: this server's certificate came as text, not from files (use `reload_pem`, or build it with `net.tls_server_files`)",
            ));
        };
        let (cert, key) = read_pair(cert_path, key_path)?;
        self.swap(load_key(&cert, &key)?);
        Ok(())
    }

    pub(super) fn reload_pem(&self, cert_pem: &str, key_pem: &str) -> Result<(), TypedError> {
        self.swap(load_key(cert_pem.as_bytes(), key_pem.as_bytes())?);
        Ok(())
    }

    fn swap(&self, key: CertifiedKey) {
        *self
            .current
            .0
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Arc::new(key);
    }

    pub(super) fn session(&self) -> Result<Session, TypedError> {
        let conn = ServerConnection::new(Arc::clone(&self.config))
            .map_err(|e| tls_error(format!("cannot start TLS: {e}")))?;
        Ok(Session::new(Connection::Server(conn)))
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The certificates of a PEM text, at least one.
fn certificates(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, TypedError> {
    let certs = CertificateDer::pem_slice_iter(pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| {
            tls_error(format!(
                "the certificate PEM is not valid: {}",
                pem_fault(&e)
            ))
        })?;
    if certs.is_empty() {
        return Err(tls_error(
            "the PEM text has no certificate (expected `-----BEGIN CERTIFICATE-----`)",
        ));
    }
    Ok(certs)
}

fn pem_fault(e: &PemError) -> String {
    match e {
        PemError::NoItemsFound => "nothing between BEGIN and END lines was found".to_string(),
        other => other.to_string(),
    }
}

/// A certificate chain and its private key (PKCS#8, PKCS#1 or SEC1), checked to belong together.
fn load_key(cert_pem: &[u8], key_pem: &[u8]) -> Result<CertifiedKey, TypedError> {
    let chain = certificates(cert_pem)?;
    let key = PrivateKeyDer::from_pem_slice(key_pem).map_err(|e| match e {
        PemError::NoItemsFound => tls_error(
            "the PEM text has no private key (expected `-----BEGIN PRIVATE KEY-----`, `BEGIN RSA PRIVATE KEY` or `BEGIN EC PRIVATE KEY`)",
        ),
        other => tls_error(format!("the private key PEM is not valid: {other}")),
    })?;
    let signing = provider()
        .key_provider
        .load_private_key(key)
        .map_err(|e| tls_error(format!("the private key cannot be used: {e}")))?;
    let key = CertifiedKey::new(chain, signing);
    key.keys_match().map_err(|e| {
        tls_error(format!(
            "the private key does not belong to the certificate: {e}"
        ))
    })?;
    Ok(key)
}

/// The most a certificate or key file may hold. A chain is a few KB; a path that names
/// something without end (`/dev/zero`, a log by mistake) is not read on and on into memory.
const MAX_PEM_FILE: u64 = 1024 * 1024;

fn read_pair(cert_path: &str, key_path: &str) -> Result<(Vec<u8>, Vec<u8>), TypedError> {
    let read = |path: &str| {
        let failed = |e: io::Error| {
            Kind::Other.error(format!("cannot read `{path}`: {}", crate::fs::reason(&e)))
        };
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .and_then(|f| f.take(MAX_PEM_FILE + 1).read_to_end(&mut bytes))
            .map_err(failed)?;
        if bytes.len() as u64 > MAX_PEM_FILE {
            return Err(tls_error(format!(
                "`{path}` holds more than 1 MiB, which is not a certificate or key file"
            )));
        }
        Ok(bytes)
    };
    Ok((read(cert_path)?, read(key_path)?))
}

// ---- the session of one connection ----

pub(super) struct Session {
    state: Mutex<State>,
    /// The handshake has finished and what it queued has been sent.
    done: AtomicBool,
}

struct State {
    conn: Connection,
    /// `close_notify` was queued: nothing more is written.
    write_closed: bool,
    /// The error that ended the connection, given to every later call.
    failure: Option<TlsError>,
    /// TLS bytes `read` took since it last gave the program data or said `Interrupted`.
    quiet: usize,
}

/// A fault of ours, which no rustls error says: the text goes to the script as it is.
#[derive(Debug)]
struct Fault(&'static str);

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Fault {}

fn fault(kind: ErrorKind, text: &'static str) -> io::Error {
    io::Error::new(kind, Fault(text))
}

fn rustls_io(e: TlsError) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, e)
}

/// Sends what rustls has queued for the socket. `WouldBlock` leaves the rest queued.
fn flush_out(conn: &mut Connection, stream: &TcpStream) -> io::Result<()> {
    while conn.wants_write() {
        match conn.write_tls(&mut &*stream) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl Session {
    fn new(conn: Connection) -> Session {
        Session {
            state: Mutex::new(State {
                conn,
                write_closed: false,
                failure: None,
                quiet: 0,
            }),
            done: AtomicBool::new(false),
        }
    }

    pub(super) fn is_done(&self) -> bool {
        self.done.load(Ordering::SeqCst)
    }

    fn st(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Records a fatal error: the alert rustls queued for it is sent if the socket takes it
    /// now, and the error is what every later call returns.
    fn fail(st: &mut State, stream: &TcpStream, e: TlsError) -> io::Error {
        let _ = flush_out(&mut st.conn, stream);
        st.failure = Some(e.clone());
        rustls_io(e)
    }

    /// Moves the handshake along as far as the socket allows.
    pub(super) fn step(&self, stream: &TcpStream) -> io::Result<Step> {
        let mut st = self.st();
        if let Some(e) = &st.failure {
            return Err(rustls_io(e.clone()));
        }
        loop {
            match flush_out(&mut st.conn, stream) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(Step::NeedWrite),
                Err(e) => return Err(e),
            }
            if !st.conn.is_handshaking() {
                self.done.store(true, Ordering::SeqCst);
                return Ok(Step::Done);
            }
            if !st.conn.wants_read() {
                return Err(fault(
                    ErrorKind::Other,
                    "the TLS handshake cannot go on (the peer and this program are out of step)",
                ));
            }
            match st.conn.read_tls(&mut &*stream) {
                Ok(0) => {
                    return Err(fault(
                        ErrorKind::UnexpectedEof,
                        "the peer closed the connection during the TLS handshake",
                    ));
                }
                Ok(_) => {
                    if let Err(e) = st.conn.process_new_packets() {
                        return Err(Session::fail(&mut st, stream, e));
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(Step::NeedRead),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// Plaintext into `buf`: `Ok(0)` is the end of the stream (the peer sent `close_notify`),
    /// `WouldBlock` means to wait for the socket to be readable, and `Interrupted` that records
    /// with no data in them came for a while (`QUIET_LIMIT`): read again after a turn.
    pub(super) fn read(&self, stream: &TcpStream, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut st = self.st();
        if let Some(e) = &st.failure {
            return Err(rustls_io(e.clone()));
        }
        loop {
            match st.conn.reader().read(buf) {
                Ok(n) => {
                    st.quiet = 0;
                    // What reading queued (a key update's answer) goes out when it can.
                    if st.conn.wants_write() {
                        let _ = flush_out(&mut st.conn, stream);
                    }
                    return Ok(n);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
                    return Err(fault(
                        ErrorKind::UnexpectedEof,
                        "the connection ended without a TLS close_notify, so the data may have been cut short",
                    ));
                }
                Err(e) => return Err(e),
            }
            if st.quiet >= QUIET_LIMIT {
                st.quiet = 0;
                return Err(io::Error::from(ErrorKind::Interrupted));
            }
            // Out of plaintext: what rustls queued goes out first (it may be what the peer waits
            // for), then more records are read.
            let _ = flush_out(&mut st.conn, stream);
            if !st.conn.wants_read() {
                return Err(fault(
                    ErrorKind::Other,
                    "the TLS connection can neither be read nor written (out of step)",
                ));
            }
            match st.conn.read_tls(&mut &*stream) {
                // The end of the TCP stream: the reader says whether a `close_notify` came first.
                Ok(0) => {}
                Ok(n) => {
                    st.quiet = st.quiet.saturating_add(n);
                    if let Err(e) = st.conn.process_new_packets() {
                        return Err(Session::fail(&mut st, stream, e));
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// Takes up to `WRITE_CHUNK` bytes of `buf` into rustls and sends what it can. What is left
    /// queued is sent by the next call or by `flush`. `WouldBlock` (nothing taken) means to wait
    /// for the socket to be writable.
    pub(super) fn write(&self, stream: &TcpStream, buf: &[u8]) -> io::Result<usize> {
        let mut st = self.st();
        if let Some(e) = &st.failure {
            return Err(rustls_io(e.clone()));
        }
        if st.write_closed {
            return Err(io::Error::from(ErrorKind::BrokenPipe));
        }
        flush_out(&mut st.conn, stream)?;
        let n = st.conn.writer().write(&buf[..buf.len().min(WRITE_CHUNK)])?;
        match flush_out(&mut st.conn, stream) {
            Ok(()) => Ok(n),
            Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(n),
            Err(e) => Err(e),
        }
    }

    /// Sends everything rustls has queued. `WouldBlock`: wait for the socket to be writable.
    pub(super) fn flush(&self, stream: &TcpStream) -> io::Result<()> {
        let mut st = self.st();
        flush_out(&mut st.conn, stream)
    }

    /// Queues `close_notify`: the writing end of this connection is over (reads go on).
    pub(super) fn close_write(&self) {
        let mut st = self.st();
        if !st.write_closed {
            st.write_closed = true;
            st.conn.send_close_notify();
        }
    }

    /// What `close` does: `close_notify` and one try to send it, without waiting.
    pub(super) fn say_goodbye(&self, stream: &TcpStream) {
        let mut st = match self.state.try_lock() {
            Ok(st) => st,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            // A call is using the session right now (another thread): it will not be said.
            Err(std::sync::TryLockError::WouldBlock) => return,
        };
        if !st.write_closed {
            st.write_closed = true;
            st.conn.send_close_notify();
        }
        let _ = flush_out(&mut st.conn, stream);
    }
}

// ---- words ----

/// Whether `e` is a TLS error (one of rustls's, or a fault of ours), so that `net.Error.Tls` is
/// its variant.
pub(super) fn is_tls(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| {
        inner.downcast_ref::<TlsError>().is_some() || inner.downcast_ref::<Fault>().is_some()
    })
}

/// What a TLS error says, in words for a script's author.
pub(super) fn describe(e: &io::Error) -> String {
    let Some(inner) = e.get_ref() else {
        return crate::fs::reason(e);
    };
    if let Some(fault) = inner.downcast_ref::<Fault>() {
        return fault.0.to_string();
    }
    match inner.downcast_ref::<TlsError>() {
        Some(err) => describe_rustls(err),
        None => crate::fs::reason(e),
    }
}

fn describe_rustls(err: &TlsError) -> String {
    match err {
        TlsError::InvalidCertificate(c) => match c {
            CertificateError::NotValidForName => {
                "the certificate is not valid for the name that was asked for (a name mismatch)"
                    .to_string()
            }
            CertificateError::NotValidForNameContext {
                expected,
                presented,
            } => format!(
                "the certificate is not valid for `{}` (a name mismatch: it is valid for {})",
                expected.to_str(),
                if presented.is_empty() {
                    "no name".to_string()
                } else {
                    presented
                        .iter()
                        .map(|n| format!("`{n}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            ),
            CertificateError::UnknownIssuer => "the certificate was issued by an authority that is not trusted (unknown CA; trust its root with `TlsClient.add_roots`)".to_string(),
            CertificateError::Expired | CertificateError::ExpiredContext { .. } => {
                "the certificate has expired".to_string()
            }
            CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => {
                "the certificate is not valid yet (check the clock of this machine and of the server)"
                    .to_string()
            }
            CertificateError::BadSignature => {
                "the certificate's signature is not valid".to_string()
            }
            CertificateError::Revoked => "the certificate was revoked".to_string(),
            CertificateError::BadEncoding => "the certificate is not well formed".to_string(),
            other => format!("the certificate is not acceptable: {other:?}"),
        },
        TlsError::AlertReceived(alert) => format!(
            "the peer ended the handshake or the connection with the TLS alert `{alert:?}`{}",
            alert_hint(alert)
        ),
        TlsError::NoCertificatesPresented => "the peer sent no certificate".to_string(),
        TlsError::PeerIncompatible(why) => format!(
            "the peer and this program have no TLS version or cipher in common ({why:?})"
        ),
        TlsError::PeerMisbehaved(why) => format!("the peer broke the TLS protocol ({why:?})"),
        TlsError::InvalidMessage(why) => format!("the peer sent a TLS message that is not valid ({why:?}); it may not be speaking TLS"),
        other => format!("TLS failed: {other}"),
    }
}

fn alert_hint(alert: &AlertDescription) -> &'static str {
    match alert {
        AlertDescription::UnknownCA => {
            " (the peer does not trust the certificate that was presented)"
        }
        AlertDescription::BadCertificate
        | AlertDescription::CertificateExpired
        | AlertDescription::CertificateUnknown
        | AlertDescription::UnsupportedCertificate => {
            " (the peer did not accept the certificate that was presented)"
        }
        AlertDescription::HandshakeFailure | AlertDescription::ProtocolVersion => {
            " (the peer and this program could not agree on the connection's parameters)"
        }
        _ => "",
    }
}
