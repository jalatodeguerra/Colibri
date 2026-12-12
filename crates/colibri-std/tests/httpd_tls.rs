//! `httpd` over https: a Colibri server in a `Vm` on a thread of its own, served to a rustls
//! client written in the test (a hand-written HTTP/1.1 client over `rustls::StreamOwned`) and to
//! Colibri's own `http` client. The certificates are the ones of `tests/tls`.
//!
//! No fixed ports, no sleeps that a result has to beat: every wait is for something that has to
//! happen, with a generous limit (a timeout test uses a small option and a large ceiling). A
//! test that ends a connection reads what the peer sent first (Windows resets a connection
//! that is closed with unread data).
#![cfg(feature = "tls")]

use std::io::{BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use colibri_runtime as colibri;
use rustls::pki_types::ServerName;
use rustls::{ClientConnection, StreamOwned};

#[path = "support/tls.rs"]
#[allow(dead_code)]
mod support;

use support::*;

/// The server of every test: `@SETUP@` makes `cfg` (a `net.TlsServer`, or nothing for a plain
/// server), `@OPTIONS@` is the options of `listen`.
const PROGRAM: &str = r#"import httpd
import net
import str

fn big() -> Bytes {
    let one = str.repeat("0123456789abcdef", 65536).to_bytes()
    let all = BytesBuilder()
    for i in 0..4 {
        all.push_bytes(one)
    }
    return all.to_bytes()
}

fn main() -> Result[()] {
@SETUP@
    let server = httpd.listen("127.0.0.1:0", @OPTIONS@)?
    publish(server.addr())
    let handler = fn(r: httpd.Request) -> Result[httpd.Response] {
        if r.path == "/__stop" {
            server.stop(1.0)
            return ok(httpd.text(200, "stopping\n"))
        }
        if r.path == "/__reload" {
            return match server.reload_tls() {
                ok(_) => ok(httpd.text(200, "reloaded\n"))
                err(e) => ok(httpd.text(500, "{e.message()}\n"))
            }
        }
        if r.path == "/" {
            return ok(httpd.text(200, "hello\n"))
        }
        if r.path == "/big" {
            return ok(httpd.bytes(200, big()))
        }
        if r.path == "/echo" {
            let b = r.body()?
            return ok(httpd.bytes(200, b))
        }
        return ok(httpd.text(404, "no such thing\n"))
    }
    server.serve(handler)?
    return ok(())
}
"#;

const TLS_FROM_TEXT: &str = r#"    let cfg = net.tls_server(pem("server"), pem("server-key"))?"#;
const TLS_FROM_FILES: &str = r#"    let cfg = net.tls_server_files(cert_path(), key_path())?"#;
const WITH_TLS: &str = "httpd.Options { tls: some(cfg) }";

struct Server {
    addr: String,
    done: mpsc::Receiver<Result<String, String>>,
}

impl Server {
    fn start(setup: &str, options: &str) -> Server {
        Server::start_with(setup, options, |_| {})
    }

    /// `start`, with a chance to register more host functions before the program runs.
    fn start_with(
        setup: &str,
        options: &str,
        more: impl FnOnce(&mut colibri::Vm) + Send + 'static,
    ) -> Server {
        let source = PROGRAM
            .replace("@SETUP@", setup)
            .replace("@OPTIONS@", options);
        let (addr_tx, addr_rx) = mpsc::channel::<String>();
        let (done_tx, done) = mpsc::channel();
        thread::spawn(move || {
            let out = colibri::SharedBuffer::new();
            let mut vm = colibri::Vm::builder()
                .stdout(Box::new(out.clone()))
                .allow(colibri::Cap::Net)
                .allow(colibri::Cap::Os)
                .allow(colibri::Cap::Fs)
                .build();
            colibri_std::install(&mut vm).expect("installs");
            colibri_std::set_stderr(&mut vm, Box::new(std::io::sink()));
            vm.register_fn("pem", |name: String| pem_named(&name))
                .unwrap();
            vm.register_fn("publish", move |addr: String| {
                let _ = addr_tx.send(addr);
            })
            .unwrap();
            more(&mut vm);
            let result = vm
                .load_source("app/main.colibri", &source)
                .and_then(|()| vm.run_main())
                .and_then(|()| vm.run_event_loop())
                .map(|()| out.contents())
                .map_err(|e| e.render(false));
            let _ = done_tx.send(result);
        });
        let addr = match addr_rx.recv_timeout(LIMIT) {
            Ok(addr) => addr,
            Err(_) => match done.try_recv() {
                Ok(Err(e)) => panic!("the server script failed to start:\n{e}"),
                _ => panic!("the server did not publish its address"),
            },
        };
        Server { addr, done }
    }

    /// Stops the server and returns what it printed.
    fn stop(self) -> String {
        let mut s = https(&self.addr, &[CA]);
        let r = s.get("/__stop");
        assert_eq!(r.status, 200);
        s.finish();
        self.done
            .recv_timeout(LIMIT)
            .expect("the server ends")
            .expect("the server ends well")
    }
}

type Stream = StreamOwned<ClientConnection, TcpStream>;

/// A rustls client of `addr`, speaking HTTP/1.1 by hand.
struct Https {
    reader: BufReader<Stream>,
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn https(addr: &str, roots: &[&str]) -> Https {
    let tcp = TcpStream::connect(addr).expect("connects");
    with_timeouts(&tcp);
    let name = ServerName::try_from("localhost".to_string()).unwrap();
    Https {
        reader: BufReader::new(StreamOwned::new(
            ClientConnection::new(client_config(roots), name).unwrap(),
            tcp,
        )),
    }
}

impl Https {
    fn get(&mut self, path: &str) -> Reply {
        self.send(&format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n"));
        self.reply()
    }

    fn send(&mut self, text: &str) {
        let s = self.reader.get_mut();
        s.write_all(text.as_bytes()).unwrap();
        s.flush().unwrap();
    }

    fn reply(&mut self) -> Reply {
        let status_line = line(&mut self.reader);
        let status = status_line
            .split(' ')
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("a status line, got `{status_line}`"));
        let mut headers = Vec::new();
        loop {
            let l = line(&mut self.reader);
            if l.is_empty() {
                break;
            }
            let (k, v) = l.split_once(':').expect("a header");
            headers.push((k.to_string(), v.trim().to_string()));
        }
        let length = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .map_or(0, |(_, v)| v.parse().unwrap());
        let mut body = vec![0u8; length];
        self.reader.read_exact(&mut body).unwrap();
        Reply {
            status,
            headers,
            body,
        }
    }

    /// The leaf certificate the server presented.
    fn leaf(&self) -> Vec<u8> {
        self.reader.get_ref().conn.peer_certificates().unwrap()[0]
            .as_ref()
            .to_vec()
    }

    /// Ends the connection in order: our `close_notify`, then everything the server says until it
    /// closes.
    fn finish(mut self) {
        let s = self.reader.get_mut();
        s.conn.send_close_notify();
        let _ = s.flush();
        read_to_close(s.sock.try_clone().unwrap());
    }
}

#[test]
fn https_serves_requests_on_one_connection_and_ends_with_close_notify() {
    let server = Server::start(TLS_FROM_TEXT, WITH_TLS);
    let mut c = https(&server.addr, &[CA]);
    let first = c.get("/");
    assert_eq!(first.status, 200);
    assert_eq!(first.body, b"hello\n");
    // The same connection, the same TLS session.
    let second = c.get("/missing");
    assert_eq!(second.status, 404);
    assert_eq!(second.body, b"no such thing\n");
    assert_eq!(c.leaf(), leaf(SERVER));
    // `Connection: close`: the response, then the server's `close_notify` and its end of the
    // stream: `read_to_end` of rustls is `Ok` only after a close_notify.
    c.send("GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    let last = c.reply();
    assert_eq!(last.status, 200);
    assert_eq!(last.header("connection"), Some("close"));
    let mut rest = Vec::new();
    c.reader
        .read_to_end(&mut rest)
        .expect("the server ends with close_notify");
    assert!(rest.is_empty());
    let printed = server.stop();
    assert_eq!(printed, "");
}

#[test]
fn big_bodies_cross_tls_in_both_directions() {
    let server = Server::start(TLS_FROM_TEXT, WITH_TLS);
    let mut c = https(&server.addr, &[CA]);
    let big = c.get("/big");
    assert_eq!(big.status, 200);
    assert_eq!(big.body.len(), 4 * 65536 * 16);
    assert!(big.body.chunks(16).all(|c| c == b"0123456789abcdef"));
    // A request body of 3 MB, echoed back.
    let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    let head = format!(
        "POST /echo HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
        data.len()
    );
    // The reply is read while the body is still being written: one thread writes, this one
    // reads, over two halves of the TCP stream, so the test does not depend on buffer sizes.
    // rustls cannot be split between threads, so the body goes in pieces and each piece is
    // followed by nothing: the server reads the whole body before it answers.
    c.send(&head);
    for piece in data.chunks(32 * 1024) {
        let s = c.reader.get_mut();
        s.write_all(piece).unwrap();
    }
    c.reader.get_mut().flush().unwrap();
    let echoed = c.reply();
    assert_eq!(echoed.status, 200);
    assert!(
        echoed.body == data,
        "the echo differs from the request body"
    );
    c.finish();
    server.stop();
}

#[test]
fn plain_http_on_an_https_port_is_refused_and_the_server_goes_on() {
    let server = Server::start(TLS_FROM_TEXT, WITH_TLS);
    let mut plain = TcpStream::connect(&server.addr).unwrap();
    with_timeouts(&plain);
    plain
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    // The server does not answer in http: it ends the connection (a TLS alert may come first).
    let mut said = Vec::new();
    let _ = plain.read_to_end(&mut said);
    assert!(
        !said.windows(8).any(|w| w == b"HTTP/1.1"),
        "an https server answered plain http: {said:?}"
    );
    let mut c = https(&server.addr, &[CA]);
    assert_eq!(c.get("/").body, b"hello\n");
    c.finish();
    server.stop();
}

#[test]
fn a_connection_that_never_starts_the_handshake_is_closed_and_others_are_served() {
    let server = Server::start(
        TLS_FROM_TEXT,
        "httpd.Options { tls: some(cfg), header_timeout: 0.5 }",
    );
    let mut silent = TcpStream::connect(&server.addr).unwrap();
    let started = Instant::now();
    silent.set_read_timeout(Some(LIMIT)).unwrap();
    // Served while the silent one is open.
    let mut c = https(&server.addr, &[CA]);
    assert_eq!(c.get("/").body, b"hello\n");
    c.finish();
    // The silent one is ended by the server, not before `header_timeout`.
    let mut buf = [0u8; 16];
    let n = silent.read(&mut buf);
    assert!(
        matches!(n, Ok(0) | Err(_)) || buf[0] == 21,
        "expected the end of the stream or an alert, got {n:?}"
    );
    assert!(started.elapsed() >= Duration::from_millis(500));
    server.stop();
}

#[test]
fn a_certificate_from_files_is_reloaded_for_new_connections_only() {
    let folder = Arc::new(Folder::new("httpd-reload"));
    folder.put(SERVER, SERVER_KEY);
    let (cert_path, key_path) = (folder.cert(), folder.key());
    let f = Arc::clone(&folder);
    let server = Server::start_with(TLS_FROM_FILES, WITH_TLS, move |vm| {
        vm.register_fn("cert_path", move || cert_path.clone())
            .unwrap();
        vm.register_fn("key_path", move || key_path.clone())
            .unwrap();
    });
    let mut first = https(&server.addr, &[CA]);
    assert_eq!(first.get("/").status, 200);
    assert_eq!(first.leaf(), leaf(SERVER));

    // A pair that does not match: the reload is refused (the route says why) and nothing
    // changes for the next connection.
    f.put(SERVER, SERVER2_KEY);
    let bad = first.get("/__reload");
    assert_eq!(bad.status, 500);
    let why = String::from_utf8(bad.body).unwrap();
    assert!(why.contains("does not belong to the certificate"), "{why}");
    let mut during = https(&server.addr, &[CA]);
    assert_eq!(during.get("/").status, 200);
    assert_eq!(during.leaf(), leaf(SERVER));

    // The second certificate: new connections get it, the open ones go on with theirs.
    f.put(SERVER2, SERVER2_KEY);
    let ok = first.get("/__reload");
    assert_eq!(ok.status, 200);
    assert_eq!(ok.body, b"reloaded\n");
    let mut after = https(&server.addr, &[CA]);
    assert_eq!(after.get("/").status, 200);
    assert_eq!(after.leaf(), leaf(SERVER2));
    assert_eq!(first.get("/").status, 200);
    assert_eq!(first.leaf(), leaf(SERVER));
    assert_eq!(during.get("/").status, 200);
    for c in [first, during, after] {
        c.finish();
    }
    server.stop();
}

#[test]
fn a_server_without_tls_cannot_reload_it_and_serves_plain_http() {
    let server = Server::start("", "httpd.Options {}");
    let mut plain = TcpStream::connect(&server.addr).unwrap();
    with_timeouts(&plain);
    plain
        .write_all(b"GET /__reload HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut said = String::new();
    plain.read_to_string(&mut said).unwrap();
    assert!(said.starts_with("HTTP/1.1 500"), "{said}");
    assert!(said.contains("does not serve https"), "{said}");
    // An https client cannot talk to it.
    let tcp = TcpStream::connect(&server.addr).unwrap();
    with_timeouts(&tcp);
    let name = ServerName::try_from("localhost".to_string()).unwrap();
    let mut s = StreamOwned::new(
        ClientConnection::new(client_config(&[CA]), name).unwrap(),
        tcp,
    );
    let mut b = [0u8; 1];
    assert!(s.read(&mut b).is_err() || s.write_all(b"x").is_err());
    let _ = s.sock.shutdown(Shutdown::Both);
    // Stopped by a plain request.
    let mut stop = TcpStream::connect(&server.addr).unwrap();
    with_timeouts(&stop);
    stop.write_all(b"GET /__stop HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut bye = String::new();
    stop.read_to_string(&mut bye).unwrap();
    assert!(bye.starts_with("HTTP/1.1 200"), "{bye}");
    server.done.recv_timeout(LIMIT).unwrap().expect("ends well");
}

#[test]
fn stopping_ends_an_idle_tls_connection_with_close_notify() {
    let server = Server::start(TLS_FROM_TEXT, WITH_TLS);
    let mut idle = https(&server.addr, &[CA]);
    assert_eq!(idle.get("/").status, 200);
    let mut other = https(&server.addr, &[CA]);
    let stopped = other.get("/__stop");
    assert_eq!(stopped.status, 200);
    // The idle connection is closed by the server: a clean end, not a cut.
    let mut rest = Vec::new();
    idle.reader
        .read_to_end(&mut rest)
        .expect("the idle connection ends with close_notify");
    assert!(rest.is_empty());
    other.finish();
    idle.finish();
    server.done.recv_timeout(LIMIT).unwrap().expect("ends well");
}

#[test]
fn a_hundred_https_clients_at_once() {
    let server = Server::start(TLS_FROM_TEXT, WITH_TLS);
    let config = client_config(&[CA]);
    let results = Arc::new(Mutex::new(Vec::new()));
    let threads: Vec<_> = (0..100)
        .map(|_| {
            let (addr, config, results) = (
                server.addr.clone(),
                Arc::clone(&config),
                Arc::clone(&results),
            );
            thread::spawn(move || {
                let tcp = TcpStream::connect(&addr).unwrap();
                with_timeouts(&tcp);
                let name = ServerName::try_from("localhost".to_string()).unwrap();
                let mut c = Https {
                    reader: BufReader::new(StreamOwned::new(
                        ClientConnection::new(config, name).unwrap(),
                        tcp,
                    )),
                };
                let a = c.get("/");
                let b = c.get("/");
                results
                    .lock()
                    .unwrap()
                    .push((a.status, a.body, b.status, b.body));
                c.finish();
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let results = results.lock().unwrap();
    assert_eq!(results.len(), 100);
    assert!(results.iter().all(|(s1, b1, s2, b2)| {
        *s1 == 200 && *s2 == 200 && b1 == b"hello\n" && b2 == b"hello\n"
    }));
    drop(results);
    server.stop();
}
