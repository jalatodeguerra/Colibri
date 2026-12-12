//! What the TLS tests share: the certificates of `tests/tls` (made by `tests/tls/gen.sh`), and
//! helpers to make rustls clients and servers from them. A CA that the tests trust signs the
//! leaves; `rogue-ca.pem` is another one that they do not. None of the leaves expires before
//! 2120, and `expired.pem` always has.

use std::io::{BufRead, Read};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use rustls::crypto::ring::default_provider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ClientConfig, RootCertStore, ServerConfig};

pub const LIMIT: Duration = Duration::from_secs(30);

pub const CA: &str = include_str!("../tls/ca.pem");
pub const SERVER: &str = include_str!("../tls/server.pem");
pub const SERVER_KEY: &str = include_str!("../tls/server-key.pem");
pub const SERVER2: &str = include_str!("../tls/server2.pem");
pub const SERVER2_KEY: &str = include_str!("../tls/server2-key.pem");
pub const OTHER_NAME: &str = include_str!("../tls/other-name.pem");
pub const OTHER_NAME_KEY: &str = include_str!("../tls/other-name-key.pem");
pub const EXPIRED: &str = include_str!("../tls/expired.pem");
pub const EXPIRED_KEY: &str = include_str!("../tls/expired-key.pem");
pub const CHAIN: &str = include_str!("../tls/chain.pem");
pub const CHAIN_KEY: &str = include_str!("../tls/chain-key.pem");
pub const RSA: &str = include_str!("../tls/rsa.pem");
pub const RSA_KEY: &str = include_str!("../tls/rsa-key.pem");
pub const ROGUE: &str = include_str!("../tls/rogue.pem");
pub const ROGUE_KEY: &str = include_str!("../tls/rogue-key.pem");
pub const ROGUE_CA: &str = include_str!("../tls/rogue-ca.pem");

pub fn pem_named(name: &str) -> String {
    match name {
        "ca" => CA,
        "server" => SERVER,
        "server-key" => SERVER_KEY,
        "server2" => SERVER2,
        "server2-key" => SERVER2_KEY,
        "rogue-ca" => ROGUE_CA,
        "rsa" => RSA,
        "rsa-key" => RSA_KEY,
        other => panic!("the test has no PEM named {other}"),
    }
    .to_string()
}

pub fn certs(pem: &str) -> Vec<CertificateDer<'static>> {
    CertificateDer::pem_slice_iter(pem.as_bytes())
        .collect::<Result<_, _>>()
        .expect("certificates")
}

pub fn key(pem: &str) -> PrivateKeyDer<'static> {
    PrivateKeyDer::from_pem_slice(pem.as_bytes()).expect("a key")
}

pub fn server_config(cert: &str, key_pem: &str) -> Arc<ServerConfig> {
    Arc::new(
        ServerConfig::builder_with_provider(Arc::new(default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs(cert), key(key_pem))
            .unwrap(),
    )
}

pub fn client_config(roots: &[&str]) -> Arc<ClientConfig> {
    let mut store = RootCertStore::empty();
    for pem in roots {
        for cert in certs(pem) {
            store.add(cert).unwrap();
        }
    }
    let mut config = ClientConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(store)
        .with_no_client_auth();
    // Every connection makes a full handshake: a resumed session shows the certificate of the
    // session it resumes, whatever the server has now.
    config.resumption = rustls::client::Resumption::disabled();
    Arc::new(config)
}

pub fn with_timeouts(s: &TcpStream) {
    s.set_read_timeout(Some(LIMIT)).unwrap();
    s.set_write_timeout(Some(LIMIT)).unwrap();
}

/// Reads a line and strips its end.
pub fn line(s: &mut impl BufRead) -> String {
    let mut text = String::new();
    s.read_line(&mut text).expect("reads a line");
    text.trim_end().to_string()
}

pub fn read_to_close(mut s: TcpStream) {
    let mut sink = Vec::new();
    let _ = s.read_to_end(&mut sink);
}

pub fn leaf(pem: &str) -> Vec<u8> {
    certs(pem)[0].as_ref().to_vec()
}

/// A folder of its own for the files of one test, removed at the end.
pub struct Folder(std::path::PathBuf);

impl Folder {
    pub fn new(test: &str) -> Folder {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("colibri-tls-{}-{test}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Folder(dir)
    }
    pub fn cert(&self) -> String {
        self.0.join("cert.pem").to_string_lossy().into_owned()
    }
    pub fn key(&self) -> String {
        self.0.join("key.pem").to_string_lossy().into_owned()
    }
    pub fn put(&self, cert: &str, key: &str) {
        std::fs::write(self.cert(), cert).unwrap();
        std::fs::write(self.key(), key).unwrap();
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
