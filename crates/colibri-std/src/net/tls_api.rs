//! The TLS settings a script builds: `net.TlsClient` (what to trust), `net.TlsServer` (the
//! certificate to present), and the functions that make them. They are the same in a build with
//! TLS and in one without (see `tls_off.rs`), so the interface of `net` does not depend on the
//! features.

use std::sync::Arc;

use colibri_runtime::{HostType, TypeBuilder, TypedError};

use super::tls;

/// What a TLS client trusts and checks. `net.tls_client()` makes one that trusts the same roots
/// as `http` (the Mozilla list); `add_roots` trusts more; `set_insecure` trusts anything.
pub(crate) struct TlsClient {
    inner: Arc<tls::Client>,
}

impl TlsClient {
    pub(super) fn new() -> TlsClient {
        TlsClient {
            inner: Arc::new(tls::Client::new()),
        }
    }

    /// The settings, for a call that goes on after the script's object is let go of.
    pub(super) fn client(&self) -> Arc<tls::Client> {
        Arc::clone(&self.inner)
    }
}

impl HostType for TlsClient {
    const NAME: &'static str = "TlsClient";

    fn describe(d: &mut TypeBuilder<Self>) {
        d.show(|_| "<TlsClient>".to_string());
        // Trusts the certificates of `pem` too, which is text with one or more
        // `-----BEGIN CERTIFICATE-----` blocks.
        d.method("add_roots", ["pem"], |this: &TlsClient, pem: String| {
            this.inner.add_roots(&pem)
        });
        // Turns the checking of the server's certificate off, for connections made with these
        // settings from now on: any certificate, for any name, from any issuer, expired or not,
        // is accepted. Nothing then says the peer is who it claims to be.
        d.method("set_insecure", ["on"], |this: &TlsClient, on: bool| {
            this.inner.set_insecure(on);
        });
    }
}

/// The certificate chain and private key a TLS server presents. A server that was made from
/// files can read them again with `reload`; connections made after it get the new certificate.
pub(crate) struct TlsServer {
    inner: Arc<tls::Server>,
}

impl TlsServer {
    pub(super) fn from_pem(cert_pem: &str, key_pem: &str) -> Result<TlsServer, TypedError> {
        Ok(TlsServer {
            inner: Arc::new(tls::Server::from_pem(cert_pem, key_pem)?),
        })
    }

    pub(super) fn from_files(cert_path: &str, key_path: &str) -> Result<TlsServer, TypedError> {
        Ok(TlsServer {
            inner: Arc::new(tls::Server::from_files(cert_path, key_path)?),
        })
    }

    pub(super) fn server(&self) -> Arc<tls::Server> {
        Arc::clone(&self.inner)
    }
}

impl HostType for TlsServer {
    const NAME: &'static str = "TlsServer";

    fn describe(d: &mut TypeBuilder<Self>) {
        d.show(|_| "<TlsServer>".to_string());
        // Reads the certificate and key files again. A pair that cannot be used (a missing
        // file, a key that does not match) leaves the certificate in use as it is.
        d.method("reload", [], |this: &TlsServer| this.inner.reload());
        // Replaces the certificate and key with these PEM texts, with the same care.
        d.method(
            "reload_pem",
            ["cert_pem", "key_pem"],
            |this: &TlsServer, cert_pem: String, key_pem: String| {
                this.inner.reload_pem(&cert_pem, &key_pem)
            },
        );
    }
}
