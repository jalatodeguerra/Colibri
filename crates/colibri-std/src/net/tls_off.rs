//! `net`'s TLS with the `tls` feature off: the same names, so that a script checks the same in
//! every build (the interface text of `net` does not depend on the features), and every way in
//! fails with one clear error. No object of these types can exist, so nothing below runs after
//! the error.

use std::io;
use std::net::TcpStream;

use colibri_runtime::TypedError;

use super::error::Kind;
use super::transport::Step;

fn off() -> TypedError {
    Kind::Other.error(
        "this build of Colibri has no TLS (its `colibri-std` was built without the `tls` feature, which `http` implies)",
    )
}

pub(super) struct Client;

impl Client {
    // Settings can be made (they are plain data); every use of them is the error.
    pub(super) fn new() -> Client {
        Client
    }
    pub(super) fn add_roots(&self, _pem: &str) -> Result<(), TypedError> {
        Err(off())
    }
    pub(super) fn set_insecure(&self, _on: bool) {}
    pub(super) fn session(&self, _name: &str) -> Result<Session, TypedError> {
        Err(off())
    }
}

pub(super) struct Server;

impl Server {
    pub(super) fn from_pem(_cert_pem: &str, _key_pem: &str) -> Result<Server, TypedError> {
        Err(off())
    }
    pub(super) fn from_files(_cert_path: &str, _key_path: &str) -> Result<Server, TypedError> {
        Err(off())
    }
    pub(super) fn reload(&self) -> Result<(), TypedError> {
        Err(off())
    }
    pub(super) fn reload_pem(&self, _cert_pem: &str, _key_pem: &str) -> Result<(), TypedError> {
        Err(off())
    }
    pub(super) fn session(&self) -> Result<Session, TypedError> {
        Err(off())
    }
}

/// Never made.
pub(super) enum Session {}

impl Session {
    pub(super) fn is_done(&self) -> bool {
        match *self {}
    }
    pub(super) fn step(&self, _stream: &TcpStream) -> io::Result<Step> {
        match *self {}
    }
    pub(super) fn read(&self, _stream: &TcpStream, _buf: &mut [u8]) -> io::Result<usize> {
        match *self {}
    }
    pub(super) fn write(&self, _stream: &TcpStream, _buf: &[u8]) -> io::Result<usize> {
        match *self {}
    }
    pub(super) fn flush(&self, _stream: &TcpStream) -> io::Result<()> {
        match *self {}
    }
    pub(super) fn close_write(&self) {
        match *self {}
    }
    pub(super) fn say_goodbye(&self, _stream: &TcpStream) {
        match *self {}
    }
}

pub(super) fn is_tls(_e: &io::Error) -> bool {
    false
}

pub(super) fn describe(e: &io::Error) -> String {
    crate::fs::reason(e)
}
