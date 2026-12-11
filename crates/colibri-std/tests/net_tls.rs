//! TLS in `net` against peers that are not Colibri: a rustls client and server written in the
//! test, over loopback. Colibri is the client of a rustls server (`connect_tls`, `start_tls`) and
//! the server of a rustls client (`listen_tls`, `accept_tls`, `reload`). The certificates are the
//! ones of `tests/tls` (made by `tests/tls/gen.sh`: a CA the tests trust, leaves of it for the
//! names and cases below, and a second CA they do not trust), so there is no network and no
//! clock to depend on: none of them expires before 2120, and `expired.pem` always has.
//!
//! No fixed ports, no sleeps that a result has to beat: every wait is for something that has to
//! happen, with a generous limit. A test that ends a connection reads what the peer sent first
//! (Windows resets a connection that is closed with unread data, and the reset can discard what
//! the peer had not read yet).
#![cfg(feature = "tls")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use colibri_runtime as colibri;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection};
use rustls::{StreamOwned, crypto::ring::default_provider};

const LIMIT: Duration = Duration::from_secs(30);

const CA: &str = include_str!("tls/ca.pem");
const SERVER: &str = include_str!("tls/server.pem");
const SERVER_KEY: &str = include_str!("tls/server-key.pem");
const SERVER2: &str = include_str!("tls/server2.pem");
const SERVER2_KEY: &str = include_str!("tls/server2-key.pem");
const OTHER_NAME: &str = include_str!("tls/other-name.pem");
const OTHER_NAME_KEY: &str = include_str!("tls/other-name-key.pem");
const EXPIRED: &str = include_str!("tls/expired.pem");
const EXPIRED_KEY: &str = include_str!("tls/expired-key.pem");
const CHAIN: &str = include_str!("tls/chain.pem");
const CHAIN_KEY: &str = include_str!("tls/chain-key.pem");
const RSA: &str = include_str!("tls/rsa.pem");
const RSA_KEY: &str = include_str!("tls/rsa-key.pem");
const ROGUE: &str = include_str!("tls/rogue.pem");
const ROGUE_KEY: &str = include_str!("tls/rogue-key.pem");
const ROGUE_CA: &str = include_str!("tls/rogue-ca.pem");

// ---- the Colibri side ----

fn pem_named(name: &str) -> String {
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

fn vm_with(caps: &[colibri::Cap]) -> (colibri::Vm, colibri::SharedBuffer) {
    let out = colibri::SharedBuffer::new();
    let mut builder = colibri::Vm::builder().stdout(Box::new(out.clone()));
    for cap in caps {
        builder = builder.allow(*cap);
    }
    let mut vm = builder.build();
    colibri_std::install(&mut vm).expect("installs");
    vm.register_fn("pem", |name: String| pem_named(&name))
        .unwrap();
    (vm, out)
}

fn vm() -> (colibri::Vm, colibri::SharedBuffer) {
    vm_with(&[colibri::Cap::Net])
}

fn run(vm: &mut colibri::Vm, source: &str) -> Result<(), colibri::Error> {
    vm.load_source("app/main.colibri", source)?;
    vm.run_main()
}

/// What every script starts with: `describe` says which `net.Error` an error is and what it says.
const PRELUDE: &str = r#"import net

fn describe(e: Error) -> str {
    if let some(ne) = e.as[net.Error]() {
        let kind = match ne {
            Tls => "Tls"
            Timeout => "Timeout"
            Reset => "Reset"
            Closed => "Closed"
            BrokenPipe => "BrokenPipe"
            UnexpectedEnd => "UnexpectedEnd"
            Other => "Other"
            _ => "other"
        }
        return "{kind}: {e.message()}"
    }
    return "not a net.Error: {e.message()}"
}

"#;

/// Runs `source` after the prelude with `@ADDR@` replaced, and returns what it printed.
fn script(addr: &str, source: &str) -> String {
    let (mut vm, out) = vm();
    run(
        &mut vm,
        &format!("{PRELUDE}{}", source.replace("@ADDR@", addr)),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    out.contents()
}

// ---- the rustls side ----

fn certs(pem: &str) -> Vec<CertificateDer<'static>> {
    CertificateDer::pem_slice_iter(pem.as_bytes())
        .collect::<Result<_, _>>()
        .expect("certificates")
}

fn key(pem: &str) -> PrivateKeyDer<'static> {
    PrivateKeyDer::from_pem_slice(pem.as_bytes()).expect("a key")
}

fn server_config(cert: &str, key_pem: &str) -> Arc<ServerConfig> {
    Arc::new(
        ServerConfig::builder_with_provider(Arc::new(default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs(cert), key(key_pem))
            .unwrap(),
    )
}

fn client_config(roots: &[&str]) -> Arc<ClientConfig> {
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

fn with_timeouts(s: &TcpStream) {
    s.set_read_timeout(Some(LIMIT)).unwrap();
    s.set_write_timeout(Some(LIMIT)).unwrap();
}

type ServerStream = StreamOwned<ServerConnection, TcpStream>;
type ClientStream = StreamOwned<ClientConnection, TcpStream>;

/// A rustls server on a free loopback port that serves one connection with `f`.
fn tls_server<R: Send + 'static>(
    config: Arc<ServerConfig>,
    f: impl FnOnce(ServerStream) -> R + Send + 'static,
) -> (String, JoinHandle<R>) {
    let l = TcpListener::bind("127.0.0.1:0").expect("binds");
    let addr = l.local_addr().unwrap().to_string();
    let handle = thread::spawn(move || {
        let (tcp, _) = l.accept().expect("accepts");
        with_timeouts(&tcp);
        f(StreamOwned::new(
            ServerConnection::new(config).unwrap(),
            tcp,
        ))
    });
    (addr, handle)
}

/// A rustls client that connects to `addr` as `name`.
fn tls_client(config: Arc<ClientConfig>, addr: &str, name: &str) -> ClientStream {
    let tcp = TcpStream::connect(addr).expect("connects");
    with_timeouts(&tcp);
    let name = ServerName::try_from(name.to_string()).unwrap();
    StreamOwned::new(ClientConnection::new(config, name).unwrap(), tcp)
}

/// Reads a line and strips its end.
fn line(s: &mut impl BufRead) -> String {
    let mut text = String::new();
    s.read_line(&mut text).expect("reads a line");
    text.trim_end().to_string()
}

fn read_to_close(mut s: TcpStream) {
    let mut sink = Vec::new();
    let _ = s.read_to_end(&mut sink);
}

// ---- Colibri as a client ----

/// The script that connects, writes a line and prints the echo.
const ECHO_CLIENT: &str = r#"
fn main() -> Result[()] {
    let cfg = net.tls_client()
    cfg.add_roots(pem("ca"))?
    let c = net.connect_tls("@ADDR@", cfg)?
    print(c.is_tls())
    c.write("hello\n")?
    print(c.read_line()?)
    c.close()
    return ok(())
}
"#;

#[test]
fn a_colibri_client_completes_a_handshake_and_exchanges_data() {
    let (addr, server) = tls_server(server_config(SERVER, SERVER_KEY), |mut s| {
        let mut reader = BufReader::new(&mut s);
        let got = line(&mut reader);
        let (version, sni) = {
            let c = &reader.get_ref().conn;
            (c.protocol_version(), c.server_name().map(str::to_string))
        };
        s.write_all(format!("echo {got}\n").as_bytes()).unwrap();
        s.flush().unwrap();
        s.conn.send_close_notify();
        s.flush().unwrap();
        (got, version, sni)
    });
    assert_eq!(script(&addr, ECHO_CLIENT), "true\nsome(\"echo hello\")\n");
    let (got, version, sni) = server.join().unwrap();
    assert_eq!(got, "hello");
    assert_eq!(version, Some(rustls::ProtocolVersion::TLSv1_3));
    // An address has no server name to send.
    assert_eq!(sni, None);
}

/// Connects to a rustls server that presents `cert` and prints what `connect_tls` says.
fn refused_with(cert: &str, key_pem: &str, setup: &str) -> String {
    let (addr, server) = tls_server(server_config(cert, key_pem), |mut s| {
        // The handshake fails on the client's side; the server only learns that it did.
        let mut b = [0u8; 1];
        let _ = s.read(&mut b);
        read_to_close(s.sock);
    });
    let out = script(
        &addr,
        &format!(
            r#"
fn main() -> Result[()] {{
    let cfg = net.tls_client()
    {setup}
    match net.connect_tls("@ADDR@", cfg) {{
        ok(c) => print("connected")
        err(e) => print(describe(e))
    }}
    return ok(())
}}
"#
        ),
    );
    server.join().unwrap();
    out
}

#[test]
fn a_certificate_for_another_name_is_refused() {
    let out = refused_with(OTHER_NAME, OTHER_NAME_KEY, r#"cfg.add_roots(pem("ca"))?"#);
    assert!(
        out.starts_with("Tls: cannot complete the TLS handshake with"),
        "{out}"
    );
    assert!(out.contains("not valid for `127.0.0.1`"), "{out}");
    assert!(out.contains("other.example"), "{out}");
}

#[test]
fn a_certificate_from_an_unknown_authority_is_refused() {
    let out = refused_with(ROGUE, ROGUE_KEY, r#"cfg.add_roots(pem("ca"))?"#);
    assert!(out.starts_with("Tls: "), "{out}");
    assert!(out.contains("unknown CA"), "{out}");
    assert!(out.contains("add_roots"), "{out}");
}

#[test]
fn without_add_roots_the_test_authority_is_not_trusted() {
    let out = refused_with(SERVER, SERVER_KEY, "");
    assert!(out.starts_with("Tls: "), "{out}");
    assert!(out.contains("unknown CA"), "{out}");
}

#[test]
fn an_expired_certificate_is_refused() {
    let out = refused_with(EXPIRED, EXPIRED_KEY, r#"cfg.add_roots(pem("ca"))?"#);
    assert!(out.starts_with("Tls: "), "{out}");
    assert!(out.contains("expired"), "{out}");
}

#[test]
fn the_roots_of_another_authority_do_not_vouch_for_the_server() {
    let out = refused_with(SERVER, SERVER_KEY, r#"cfg.add_roots(pem("rogue-ca"))?"#);
    assert!(out.contains("unknown CA"), "{out}");
}

#[test]
fn a_certificate_chain_with_an_intermediate_is_accepted() {
    let (addr, server) = tls_server(server_config(CHAIN, CHAIN_KEY), |mut s| {
        let mut reader = BufReader::new(&mut s);
        let got = line(&mut reader);
        s.write_all(format!("echo {got}\n").as_bytes()).unwrap();
        s.conn.send_close_notify();
        s.flush().unwrap();
    });
    assert_eq!(script(&addr, ECHO_CLIENT), "true\nsome(\"echo hello\")\n");
    server.join().unwrap();
}

#[test]
fn a_server_with_an_rsa_key_is_accepted() {
    let (addr, server) = tls_server(server_config(RSA, RSA_KEY), |mut s| {
        let mut reader = BufReader::new(&mut s);
        let got = line(&mut reader);
        s.write_all(format!("echo {got}\n").as_bytes()).unwrap();
        s.conn.send_close_notify();
        s.flush().unwrap();
    });
    assert_eq!(script(&addr, ECHO_CLIENT), "true\nsome(\"echo hello\")\n");
    server.join().unwrap();
}

#[test]
fn insecure_accepts_what_verification_refuses_and_is_a_switch() {
    // The same config: refused with verification on, accepted with it off, refused again.
    let (addr, server) = tls_server(server_config(ROGUE, ROGUE_KEY), |mut s| {
        let mut reader = BufReader::new(&mut s);
        let got = line(&mut reader);
        s.write_all(format!("echo {got}\n").as_bytes()).unwrap();
        s.conn.send_close_notify();
        s.flush().unwrap();
    });
    // The server serves one connection: the refused attempts connect to a listener that
    // accepts and drops.
    let sink = TcpListener::bind("127.0.0.1:0").unwrap();
    let sink_addr = sink.local_addr().unwrap().to_string();
    let drain = thread::spawn(move || {
        // Two refused attempts: each answers the ClientHello with a certificate that fails.
        for _ in 0..2 {
            let (tcp, _) = sink.accept().unwrap();
            with_timeouts(&tcp);
            let mut s = StreamOwned::new(
                ServerConnection::new(server_config(ROGUE, ROGUE_KEY)).unwrap(),
                tcp,
            );
            let mut b = [0u8; 1];
            let _ = s.read(&mut b);
            read_to_close(s.sock);
        }
    });
    let out = script(
        &addr,
        &r#"
fn main() -> Result[()] {
    let cfg = net.tls_client()
    cfg.add_roots(pem("ca"))?
    if let err(e) = net.connect_tls("@SINK@", cfg) {
        print("refused: {e.message().contains("unknown CA")}")
    }
    cfg.set_insecure(true)
    let c = net.connect_tls("@ADDR@", cfg)?
    c.write("hello\n")?
    print(c.read_line()?)
    c.close()
    cfg.set_insecure(false)
    if let err(e) = net.connect_tls("@SINK@", cfg) {
        print("refused again: {e.message().contains("unknown CA")}")
    }
    return ok(())
}
"#
        .replace("@SINK@", &sink_addr),
    );
    assert_eq!(
        out,
        "refused: true\nsome(\"echo hello\")\nrefused again: true\n"
    );
    server.join().unwrap();
    drain.join().unwrap();
}

#[test]
fn starttls_upgrades_a_plain_connection_and_names_the_server() {
    // A tiny protocol: the server greets in the clear, the client asks for TLS, the server
    // agrees, and both switch.
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let server = thread::spawn(move || {
        let (tcp, _) = l.accept().unwrap();
        with_timeouts(&tcp);
        let mut plain = BufReader::new(tcp.try_clone().unwrap());
        (&tcp).write_all(b"READY\n").unwrap();
        assert_eq!(line(&mut plain), "STARTTLS");
        (&tcp).write_all(b"GO\n").unwrap();
        // Nothing may be buffered on the plain side past the command.
        assert!(plain.buffer().is_empty());
        let mut s = StreamOwned::new(
            ServerConnection::new(server_config(SERVER, SERVER_KEY)).unwrap(),
            tcp,
        );
        let mut reader = BufReader::new(&mut s);
        let got = line(&mut reader);
        let sni = reader.get_ref().conn.server_name().map(str::to_string);
        s.write_all(format!("secure {got}\n").as_bytes()).unwrap();
        s.conn.send_close_notify();
        s.flush().unwrap();
        sni
    });
    let out = script(
        &addr,
        r#"
fn main() -> Result[()] {
    let cfg = net.tls_client()
    cfg.add_roots(pem("ca"))?
    let c = net.connect("@ADDR@")?
    print(c.read_line()?)
    print(c.is_tls())
    c.write("STARTTLS\n")?
    print(c.read_line()?)
    c.start_tls("localhost", cfg)?
    print(c.is_tls())
    c.write("ping\n")?
    print(c.read_line()?)
    // A second start is refused.
    if let err(e) = c.start_tls("localhost", cfg) {
        print(describe(e))
    }
    c.close()
    return ok(())
}
"#,
    );
    assert_eq!(
        out,
        "some(\"READY\")\nfalse\nsome(\"GO\")\ntrue\nsome(\"secure ping\")\nOther: cannot start TLS on `@ADDR@`: it runs TLS already\n"
            .replace("@ADDR@", &addr)
    );
    assert_eq!(server.join().unwrap().as_deref(), Some("localhost"));
}

#[test]
fn starttls_is_refused_while_bytes_are_unread() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let server = thread::spawn(move || {
        let (mut tcp, _) = l.accept().unwrap();
        with_timeouts(&tcp);
        // The line and the start of what follows, in one segment: the client's first read
        // takes both into its buffer.
        tcp.write_all(b"GO\nleftover").unwrap();
        // The client closes when it is done.
        read_to_close(tcp);
    });
    let out = script(
        &addr,
        r#"
fn main() -> Result[()] {
    let cfg = net.tls_client()
    let c = net.connect("@ADDR@")?
    print(c.read_line()?)
    match c.start_tls("localhost", cfg) {
        ok(_) => print("started")
        err(e) => print(describe(e))
    }
    print(c.is_tls())
    // What was buffered is still there.
    print(c.read(100)?.len())
    c.close()
    return ok(())
}
"#,
    );
    assert!(
        out.starts_with("some(\"GO\")\nOther: cannot start TLS on")
            && out.contains("not taken yet")
            && out.ends_with("false\n8\n"),
        "{out}"
    );
    server.join().unwrap();
}

#[test]
fn close_notify_ends_the_stream_cleanly_and_a_cut_connection_is_an_error() {
    // Two servers: one says `close_notify`, the other just closes the socket.
    let (clean, a) = tls_server(server_config(SERVER, SERVER_KEY), |mut s| {
        s.write_all(b"data\n").unwrap();
        s.conn.send_close_notify();
        s.flush().unwrap();
        // Reads the client's close, so that nothing is reset.
        read_to_close(s.sock);
    });
    let (cut, b) = tls_server(server_config(SERVER, SERVER_KEY), |mut s| {
        s.write_all(b"data\n").unwrap();
        s.flush().unwrap();
        // No `close_notify`: it waits for the client to end the TCP stream (`close_write`
        // does: it sends the client's own `close_notify` and shuts the writing end), and
        // then closes the socket without saying anything.
        let mut sink = Vec::new();
        let _ = s.sock.read_to_end(&mut sink);
    });
    let source = r#"
fn main() -> Result[()] {
    let cfg = net.tls_client()
    cfg.add_roots(pem("ca"))?
    let c = net.connect_tls("@ADDR@", cfg)?
    print(c.read_line()?)
    MAYBE_CLOSE_WRITE
    match c.read(10) {
        ok(b) => print("end: {b.len()}")
        err(e) => print(describe(e))
    }
    // The end is stable.
    match c.read(10) {
        ok(b) => print("end: {b.len()}")
        err(e) => print(describe(e))
    }
    c.close()
    return ok(())
}
"#;
    assert_eq!(
        script(&clean, &source.replace("MAYBE_CLOSE_WRITE", "")),
        "some(\"data\")\nend: 0\nend: 0\n"
    );
    a.join().unwrap();
    let out = script(
        &cut,
        &source.replace("MAYBE_CLOSE_WRITE", "c.close_write()?"),
    );
    assert!(
        out.starts_with("some(\"data\")\nTls: cannot read from"),
        "{out}"
    );
    assert!(out.contains("without a TLS close_notify"), "{out}");
    b.join().unwrap();
}

#[test]
fn close_write_is_a_half_close_and_reading_goes_on() {
    let (addr, server) = tls_server(server_config(SERVER, SERVER_KEY), |mut s| {
        // Reads until the client's close_notify, then answers, then closes in order.
        let mut all = Vec::new();
        s.read_to_end(&mut all).expect("a clean end: close_notify");
        s.write_all(format!("you sent {} bytes\n", all.len()).as_bytes())
            .unwrap();
        s.conn.send_close_notify();
        s.flush().unwrap();
        all
    });
    let out = script(
        &addr,
        r#"
fn main() -> Result[()] {
    let cfg = net.tls_client()
    cfg.add_roots(pem("ca"))?
    let c = net.connect_tls("@ADDR@", cfg)?
    c.write("one two three")?
    c.close_write()?
    print(c.read_line()?)
    print(c.read(10)?.len())
    // A write after `close_write` fails.
    match c.write("more") {
        ok(_) => print("written")
        err(e) => print(describe(e).starts_with("BrokenPipe"))
    }
    c.close()
    return ok(())
}
"#,
    );
    assert_eq!(out, "some(\"you sent 13 bytes\")\n0\ntrue\n");
    assert_eq!(server.join().unwrap(), b"one two three");
}

#[test]
fn a_silent_server_times_out_the_handshake() {
    // The server accepts and says nothing until the script is done.
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let (tx, rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (tcp, _) = l.accept().unwrap();
        let _ = rx.recv_timeout(LIMIT);
        drop(tcp);
    });
    let (mut vm, out) = vm();
    vm.register_fn("done", move || tx.send(()).unwrap())
        .unwrap();
    run(
        &mut vm,
        &format!(
            "{PRELUDE}{}",
            r#"
fn main() -> Result[()] {
    let cfg = net.tls_client()
    let c = net.connect("@ADDR@")?
    c.set_timeout(0.3)
    match c.start_tls("localhost", cfg) {
        ok(_) => print("started")
        err(e) => print(describe(e))
    }
    c.close()
    done()
    return ok(())
}
"#
            .replace("@ADDR@", &addr)
        ),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let out = out.contents();
    assert!(
        out.starts_with("Timeout: cannot complete the TLS handshake with"),
        "{out}"
    );
    server.join().unwrap();
}

#[test]
fn a_server_that_does_not_speak_tls_is_an_error_not_a_hang() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let server = thread::spawn(move || {
        let (mut tcp, _) = l.accept().unwrap();
        with_timeouts(&tcp);
        tcp.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
        read_to_close(tcp);
    });
    let out = script(
        &addr,
        r#"
fn main() -> Result[()] {
    let cfg = net.tls_client()
    match net.connect_tls("@ADDR@", cfg) {
        ok(_) => print("connected")
        err(e) => print(describe(e))
    }
    return ok(())
}
"#,
    );
    assert!(
        out.starts_with("Tls: cannot complete the TLS handshake with"),
        "{out}"
    );
    server.join().unwrap();
}

#[test]
fn a_server_that_hangs_up_during_the_handshake_is_an_error() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let server = thread::spawn(move || {
        let (tcp, _) = l.accept().unwrap();
        with_timeouts(&tcp);
        // Takes the first byte of the ClientHello, then ends in order without answering.
        let mut hello = [0u8; 1];
        (&tcp).read_exact(&mut hello).unwrap();
        tcp.shutdown(Shutdown::Both).unwrap();
        read_to_close(tcp);
    });
    let out = script(
        &addr,
        r#"
fn main() -> Result[()] {
    let cfg = net.tls_client()
    match net.connect_tls("@ADDR@", cfg) {
        ok(_) => print("connected")
        err(e) => print(describe(e))
    }
    return ok(())
}
"#,
    );
    assert!(out.starts_with("Tls: "), "{out}");
    assert!(out.contains("during the TLS handshake"), "{out}");
    server.join().unwrap();
}

#[test]
fn a_name_that_cannot_be_checked_is_refused_before_anything_is_sent() {
    let out = script(
        "",
        r#"
fn main() -> Result[()] {
    let cfg = net.tls_client()
    let plain = net.listen("127.0.0.1:0")?
    let p = net.connect(plain.addr())?
    match p.start_tls("bad name!", cfg) {
        ok(_) => print("started")
        err(e) => print(describe(e))
    }
    print(p.is_tls())
    match net.connect_tls("not a name:9", cfg) {
        ok(_) => print("connected")
        err(e) => print(describe(e))
    }
    return ok(())
}
"#,
    );
    assert!(
        out.starts_with("Tls: `bad name!` is not a server name"),
        "{out}"
    );
    assert!(out.contains("\nfalse\n"), "{out}");
}

// ---- transfers ----

/// `lines(first, count)`: the text of `count` lines `line N`, from `first`.
const LINES: &str = r#"
fn lines(first: int, count: int) -> str {
    let mut text = ""
    for i in first..(first + count) {
        text = text + "line {i}\n"
    }
    return text
}
"#;

#[test]
fn several_megabytes_to_a_slow_reader_arrive_in_order() {
    // Colibri writes much more than the buffers hold; the rustls client reads in small steps
    // and pauses now and then, so that writes wait for room.
    let (addr_tx, addr_rx) = mpsc::channel::<String>();
    let client = thread::spawn(move || {
        let addr = addr_rx.recv_timeout(LIMIT).unwrap();
        let mut s = tls_client(client_config(&[CA]), &addr, "localhost");
        let mut reader = BufReader::with_capacity(4096, &mut s);
        let mut n = 0u64;
        loop {
            let mut text = String::new();
            if reader.read_line(&mut text).unwrap() == 0 {
                break;
            }
            assert_eq!(text, format!("line {n}\n"));
            n += 1;
            if n % 50_000 == 0 {
                thread::sleep(Duration::from_millis(5));
            }
        }
        drop(reader);
        // Ends the connection in order, and waits for the server's end.
        s.conn.send_close_notify();
        s.flush().unwrap();
        read_to_close(s.sock);
        n
    });
    let (mut vm, out) = vm();
    vm.register_fn("publish", move |a: String| addr_tx.send(a).unwrap())
        .unwrap();
    run(
        &mut vm,
        &format!(
            "{PRELUDE}{LINES}{}",
            r#"
fn main() -> Result[()] {
    let cfg = net.tls_server(pem("server"), pem("server-key"))?
    let l = net.listen_tls("127.0.0.1:0", cfg)?
    publish(l.addr())
    let c = l.accept()?
    let mut next = 0
    // 500 pieces of 1000 lines of about 11 bytes: 5 MB, far more than the buffers.
    for p in 0..500 {
        c.write(lines(next, 1000))?
        next += 1000
    }
    c.close_write()?
    // The client ends the connection after it has read everything.
    print(c.read(1)?.len())
    c.close()
    l.close()
    print(next)
    return ok(())
}
"#
        ),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(out.contents(), "0\n500000\n");
    assert_eq!(client.join().unwrap(), 500_000);
}

#[test]
fn a_fast_writer_to_colibri_arrives_in_order() {
    let (addr, server) = tls_server(server_config(SERVER, SERVER_KEY), |mut s| {
        let mut text = String::new();
        for i in 0..400_000u64 {
            text.push_str(&format!("line {i}\n"));
            if text.len() > 60_000 {
                s.write_all(text.as_bytes()).unwrap();
                text.clear();
            }
        }
        s.write_all(text.as_bytes()).unwrap();
        s.conn.send_close_notify();
        s.flush().unwrap();
        read_to_close(s.sock);
    });
    let out = script(
        &addr,
        r#"
fn main() -> Result[()] {
    let cfg = net.tls_client()
    cfg.add_roots(pem("ca"))?
    let c = net.connect_tls("@ADDR@", cfg)?
    let mut n = 0
    let mut bad = 0
    while true {
        match c.read_line()? {
            none => break
            some(text) => {
                if text != "line {n}" {
                    bad += 1
                }
                n += 1
            }
        }
    }
    print("{n} lines, {bad} out of order")
    c.close()
    return ok(())
}
"#,
    );
    assert_eq!(out, "400000 lines, 0 out of order\n");
    server.join().unwrap();
}

// ---- Colibri as a server ----

/// A `ServerName` for the test certificates (`localhost` is one of their names).
const LOCALHOST: &str = "localhost";

fn leaf(pem: &str) -> Vec<u8> {
    certs(pem)[0].as_ref().to_vec()
}

/// What a rustls client sees of the server it talked to: the leaf certificate and the version.
struct Seen {
    leaf: Vec<u8>,
    version: rustls::ProtocolVersion,
}

fn seen(s: &ClientStream) -> Seen {
    Seen {
        leaf: s.conn.peer_certificates().expect("a certificate")[0]
            .as_ref()
            .to_vec(),
        version: s.conn.protocol_version().expect("a version"),
    }
}

/// One exchange: `text` and a line back.
fn exchange(s: &mut ClientStream, text: &str) -> String {
    s.write_all(format!("{text}\n").as_bytes()).unwrap();
    s.flush().unwrap();
    let mut reader = BufReader::new(&mut *s);
    line(&mut reader)
}

/// The script of a Colibri TLS server that answers `count` connections, one after the other,
/// with `echo <line>`.
fn echo_server(count: usize) -> String {
    format!(
        r#"
fn main() -> Result[()] {{
    let cfg = net.tls_server(pem("server"), pem("server-key"))?
    let l = net.listen_tls("127.0.0.1:0", cfg)?
    publish(l.addr())
    for i in 0..{count} {{
        let c = l.accept()?
        match c.read_line()? {{
            some(text) => c.write("echo {{text}}\n")?
            none => print("no line")
        }}
        c.close_write()?
        // The client closes after it has read the answer.
        print(c.read(1)?.len())
        c.close()
    }}
    l.close()
    return ok(())
}}
"#
    )
}

/// Runs `server` (a script that calls `publish(addr)`) in the test thread while `client` runs in
/// a thread of its own with the address.
fn with_client<R: Send + 'static>(
    server: &str,
    caps: &[colibri::Cap],
    client: impl FnOnce(String) -> R + Send + 'static,
) -> (String, R) {
    let (mut vm, out) = vm_with(caps);
    let (tx, rx) = mpsc::channel::<String>();
    vm.register_fn("publish", move |a: String| tx.send(a).unwrap())
        .unwrap();
    let handle = thread::spawn(move || client(rx.recv_timeout(LIMIT).expect("the address")));
    run(&mut vm, &format!("{PRELUDE}{server}")).unwrap_or_else(|e| panic!("{e}"));
    (out.contents(), handle.join().unwrap())
}

#[test]
fn rustls_clients_talk_to_a_colibri_server_over_tls_1_3_and_1_2() {
    let (out, (one, two)) = with_client(&echo_server(2), &[colibri::Cap::Net], |addr| {
        let mut a = tls_client(client_config(&[CA]), &addr, LOCALHOST);
        let first = exchange(&mut a, "one");
        let seen_a = seen(&a);
        a.conn.send_close_notify();
        a.flush().unwrap();
        read_to_close(a.sock);

        let v12 = Arc::new(
            ClientConfig::builder_with_provider(Arc::new(default_provider()))
                .with_protocol_versions(&[&rustls::version::TLS12])
                .unwrap()
                .with_root_certificates({
                    let mut roots = RootCertStore::empty();
                    roots.add(certs(CA).remove(0)).unwrap();
                    roots
                })
                .with_no_client_auth(),
        );
        let mut b = tls_client(v12, &addr, LOCALHOST);
        let second = exchange(&mut b, "two");
        let seen_b = seen(&b);
        b.conn.send_close_notify();
        b.flush().unwrap();
        read_to_close(b.sock);
        ((first, seen_a), (second, seen_b))
    });
    assert_eq!(out, "0\n0\n");
    assert_eq!(one.0, "echo one");
    assert_eq!(one.1.leaf, leaf(SERVER));
    assert_eq!(one.1.version, rustls::ProtocolVersion::TLSv1_3);
    assert_eq!(two.0, "echo two");
    assert_eq!(two.1.leaf, leaf(SERVER));
    assert_eq!(two.1.version, rustls::ProtocolVersion::TLSv1_2);
}

#[test]
fn a_client_that_does_not_trust_the_certificate_gives_the_server_the_alert() {
    let server = r#"
fn main() -> Result[()] {
    let cfg = net.tls_server(pem("server"), pem("server-key"))?
    let l = net.listen_tls("127.0.0.1:0", cfg)?
    publish(l.addr())
    let c = l.accept()?
    match c.read_line() {
        ok(_) => print("read a line")
        err(e) => print(describe(e))
    }
    // The same error again, and not a hang.
    match c.read_line() {
        ok(_) => print("read a line")
        err(e) => print(describe(e).starts_with("Tls"))
    }
    c.close()
    l.close()
    return ok(())
}
"#;
    let (out, ()) = with_client(server, &[colibri::Cap::Net], |addr| {
        // Trusts another authority only: the server's certificate is refused.
        let mut s = tls_client(client_config(&[ROGUE_CA]), &addr, LOCALHOST);
        let mut b = [0u8; 1];
        let e = s.read(&mut b).expect_err("the certificate is refused");
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
        // Reads what is left, so that closing sends no reset.
        read_to_close(s.sock);
    });
    assert!(
        out.starts_with("Tls: cannot complete the TLS handshake with"),
        "{out}"
    );
    assert!(out.contains("UnknownCA"), "{out}");
    assert!(out.ends_with("true\n"), "{out}");
}

#[test]
fn a_client_that_says_nothing_does_not_hold_up_the_accepts() {
    // The handshake is done by the connection's first call, in its own coroutine, so that an
    // accept loop is not stuck behind a client that never speaks.
    let server = r#"
fn main() -> Result[()] {
    let cfg = net.tls_server(pem("server"), pem("server-key"))?
    let l = net.listen_tls("127.0.0.1:0", cfg)?
    publish(l.addr())
    let silent = l.accept()?
    let c = l.accept()?
    print("accepted both")
    match c.read_line()? {
        some(text) => c.write("echo {text}\n")?
        none => print("no line")
    }
    print(c.read(1)?.len())
    c.close()
    silent.close()
    l.close()
    return ok(())
}
"#;
    let (out, got) = with_client(server, &[colibri::Cap::Net], move |addr| {
        // Connects first (the connect is complete when it returns) and stays silent.
        let silent = TcpStream::connect(&addr).unwrap();
        let mut s = tls_client(client_config(&[CA]), &addr, LOCALHOST);
        let got = exchange(&mut s, "hi");
        s.conn.send_close_notify();
        s.flush().unwrap();
        read_to_close(s.sock);
        read_to_close(silent);
        got
    });
    assert_eq!(out, "accepted both\n0\n");
    assert_eq!(got, "echo hi");
}

#[test]
fn a_hundred_clients_at_once() {
    let server = r#"
fn echo(c: net.Conn) {
    defer c.close()
    let line = c.read_line() or |e| { return }
    match line {
        some(text) => { c.write("echo {text}\n") or |e| { return } }
        none => return
    }
    // The client closes when it has its answer.
    let _ = c.read(1)
}

fn main() -> Result[()] {
    let cfg = net.tls_server(pem("server"), pem("server-key"))?
    let l = net.listen_tls("127.0.0.1:0", cfg)?
    publish(l.addr())
    let mut served: List[Coroutine[()]] = []
    for i in 0..100 {
        let c = l.accept()?
        served.push(go echo(c))
    }
    for s in served {
        s.join()
    }
    l.close()
    print("served 100")
    return ok(())
}
"#;
    let (out, answers) = with_client(server, &[colibri::Cap::Net], |addr| {
        let config = client_config(&[CA]);
        let threads: Vec<_> = (0..100)
            .map(|i| {
                let (config, addr) = (Arc::clone(&config), addr.clone());
                thread::spawn(move || {
                    let mut s = tls_client(config, &addr, LOCALHOST);
                    let answer = exchange(&mut s, &format!("n{i}"));
                    s.conn.send_close_notify();
                    s.flush().unwrap();
                    read_to_close(s.sock);
                    answer
                })
            })
            .collect();
        threads
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(out, "served 100\n");
    for (i, answer) in answers.iter().enumerate() {
        assert_eq!(answer, &format!("echo n{i}"));
    }
}

#[test]
fn starttls_as_the_server_upgrades_an_accepted_connection() {
    let server = r#"
fn main() -> Result[()] {
    let cfg = net.tls_server(pem("server"), pem("server-key"))?
    let l = net.listen("127.0.0.1:0")?
    publish(l.addr())
    let c = l.accept()?
    c.write("READY\n")?
    print(c.read_line()?)
    c.write("GO\n")?
    c.accept_tls(cfg)?
    print(c.is_tls())
    match c.read_line()? {
        some(text) => c.write("secure {text}\n")?
        none => print("no line")
    }
    print(c.read(1)?.len())
    c.close()
    l.close()
    return ok(())
}
"#;
    let (out, answer) = with_client(server, &[colibri::Cap::Net], |addr| {
        let tcp = TcpStream::connect(&addr).unwrap();
        with_timeouts(&tcp);
        let mut plain = BufReader::new(tcp.try_clone().unwrap());
        assert_eq!(line(&mut plain), "READY");
        (&tcp).write_all(b"STARTTLS\n").unwrap();
        assert_eq!(line(&mut plain), "GO");
        assert!(plain.buffer().is_empty());
        let name = ServerName::try_from(LOCALHOST.to_string()).unwrap();
        let mut s = StreamOwned::new(
            ClientConnection::new(client_config(&[CA]), name).unwrap(),
            tcp,
        );
        let answer = exchange(&mut s, "ping");
        s.conn.send_close_notify();
        s.flush().unwrap();
        read_to_close(s.sock);
        answer
    });
    assert_eq!(out, "some(\"STARTTLS\")\ntrue\n0\n");
    assert_eq!(answer, "secure ping");
}

#[test]
fn rsa_and_ec_keys_in_every_pem_form_are_accepted_and_bad_input_is_explained() {
    // The RSA key is in the traditional `RSA PRIVATE KEY` form, the EC ones are PKCS#8.
    let server = r#"
fn main() -> Result[()] {
    let cfg = net.tls_server(pem("rsa"), pem("rsa-key"))?
    let l = net.listen_tls("127.0.0.1:0", cfg)?
    publish(l.addr())
    let c = l.accept()?
    match c.read_line()? {
        some(text) => c.write("echo {text}\n")?
        none => print("no line")
    }
    print(c.read(1)?.len())
    c.close()
    l.close()

    // What a bad pair says.
    for pair in [
        ["", pem("server-key")],
        [pem("server"), ""],
        [pem("server"), pem("server")],
        [pem("server-key"), pem("server-key")],
        [pem("server"), pem("server2-key")],
        ["-----BEGIN CERTIFICATE-----\n!!!\n-----END CERTIFICATE-----\n", pem("server-key")],
        [pem("server"), "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n"],
    ] {
        match net.tls_server(pair[0], pair[1]) {
            ok(_) => print("accepted")
            err(e) => print(describe(e))
        }
    }
    return ok(())
}
"#;
    let (out, (answer, version)) = with_client(server, &[colibri::Cap::Net], |addr| {
        let mut s = tls_client(client_config(&[CA]), &addr, LOCALHOST);
        let answer = exchange(&mut s, "rsa");
        let seen = seen(&s);
        assert_eq!(seen.leaf, leaf(RSA));
        s.conn.send_close_notify();
        s.flush().unwrap();
        read_to_close(s.sock);
        (answer, seen.version)
    });
    assert_eq!(answer, "echo rsa");
    assert_eq!(version, rustls::ProtocolVersion::TLSv1_3);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines[0], "0", "{out}");
    let wants = [
        "no certificate",
        "no private key",
        "no private key",
        "no certificate",
        "does not belong to the certificate",
        "certificate PEM is not valid",
        "private key cannot be used",
    ];
    assert_eq!(lines.len(), 1 + wants.len(), "{out}");
    for (got, want) in lines[1..].iter().zip(wants) {
        assert!(
            got.starts_with("Tls: ") && got.contains(want),
            "{got} / {want}"
        );
    }
}

// ---- reloading ----

/// A folder of its own for the files of one test, removed at the end.
struct Folder(std::path::PathBuf);

impl Folder {
    fn new(test: &str) -> Folder {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("colibri-tls-{}-{test}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Folder(dir)
    }
    fn cert(&self) -> String {
        self.0.join("cert.pem").to_string_lossy().into_owned()
    }
    fn key(&self) -> String {
        self.0.join("key.pem").to_string_lossy().into_owned()
    }
    fn put(&self, cert: &str, key: &str) {
        std::fs::write(self.cert(), cert).unwrap();
        std::fs::write(self.key(), key).unwrap();
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn reload_gives_new_connections_the_new_certificate_and_a_bad_file_changes_nothing() {
    let folder = Arc::new(Folder::new("reload"));
    folder.put(SERVER, SERVER_KEY);
    let (mut vm, out) = vm_with(&[colibri::Cap::Net, colibri::Cap::Fs]);
    let (addr_tx, addr_rx) = mpsc::channel::<String>();
    let (step_tx, step_rx) = mpsc::channel::<&'static str>();
    vm.register_fn("publish", move |a: String| addr_tx.send(a).unwrap())
        .unwrap();
    let (cert_path, key_path) = (folder.cert(), folder.key());
    vm.register_fn("cert_path", move || cert_path.clone())
        .unwrap();
    vm.register_fn("key_path", move || key_path.clone())
        .unwrap();
    let f = Arc::clone(&folder);
    vm.register_fn("use_second", move || f.put(SERVER2, SERVER2_KEY))
        .unwrap();
    let f = Arc::clone(&folder);
    // A certificate with the key of another one.
    vm.register_fn("break_files", move || f.put(SERVER, SERVER2_KEY))
        .unwrap();
    let f = Arc::clone(&folder);
    vm.register_fn("remove_files", move || {
        std::fs::remove_file(f.cert()).unwrap();
    })
    .unwrap();
    vm.register_fn("step", move |name: String| {
        step_tx
            .send(match name.as_str() {
                "reloaded" => "reloaded",
                "broken" => "broken",
                "removed" => "removed",
                other => panic!("no step {other}"),
            })
            .unwrap();
    })
    .unwrap();
    let client = thread::spawn(move || {
        let addr = addr_rx.recv_timeout(LIMIT).unwrap();
        let config = client_config(&[CA]);
        let mut seen_leaves = Vec::new();
        // The first connection stays open across the reloads.
        let mut first = tls_client(Arc::clone(&config), &addr, LOCALHOST);
        assert_eq!(exchange(&mut first, "one"), "echo one");
        seen_leaves.push(seen(&first).leaf);
        let mut open = vec![first];
        for (i, step) in ["reloaded", "broken", "removed"].into_iter().enumerate() {
            assert_eq!(step_rx.recv_timeout(LIMIT).unwrap(), step);
            let mut s = tls_client(Arc::clone(&config), &addr, LOCALHOST);
            assert_eq!(exchange(&mut s, &format!("n{i}")), format!("echo n{i}"));
            seen_leaves.push(seen(&s).leaf);
            open.push(s);
        }
        // Every connection made before is still served.
        for (i, s) in open.iter_mut().enumerate() {
            assert_eq!(exchange(s, &format!("again{i}")), format!("echo again{i}"));
        }
        for mut s in open {
            s.conn.send_close_notify();
            s.flush().unwrap();
            read_to_close(s.sock);
        }
        seen_leaves
    });
    run(
        &mut vm,
        &format!(
            "{PRELUDE}{}",
            r#"
fn serve(c: net.Conn) {
    defer c.close()
    while true {
        let line = c.read_line() or |e| { return }
        match line {
            some(text) => { c.write("echo {text}\n") or |e| { return } }
            none => return
        }
    }
}

fn main() -> Result[()] {
    let cfg = net.tls_server_files(cert_path(), key_path())?
    let l = net.listen_tls("127.0.0.1:0", cfg)?
    publish(l.addr())
    let mut conns: List[Coroutine[()]] = []
    // The handshake of the first connection is over before the certificate changes.
    let first = l.accept()?
    first.handshake()?
    conns.push(go serve(first))

    use_second()
    cfg.reload()?
    step("reloaded")
    conns.push(go serve(l.accept()?))

    // A key that does not belong to the certificate: the reload fails, the certificate in use
    // stays the second one.
    break_files()
    match cfg.reload() {
        ok(_) => print("reloaded a broken pair")
        err(e) => print(describe(e))
    }
    step("broken")
    conns.push(go serve(l.accept()?))

    // A file that is gone.
    remove_files()
    match cfg.reload() {
        ok(_) => print("reloaded a missing file")
        err(e) => print(describe(e))
    }
    step("removed")
    conns.push(go serve(l.accept()?))

    for c in conns {
        c.join()
    }
    l.close()
    return ok(())
}
"#
        ),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let leaves = client.join().unwrap();
    assert_eq!(leaves[0], leaf(SERVER));
    // After the reload: the new certificate, and still after the two reloads that failed.
    assert_eq!(leaves[1], leaf(SERVER2));
    assert_eq!(leaves[2], leaf(SERVER2));
    assert_eq!(leaves[3], leaf(SERVER2));
    let out = out.contents();
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "{out}");
    assert!(
        lines[0].starts_with("Tls: ") && lines[0].contains("does not belong to the certificate"),
        "{out}"
    );
    assert!(
        lines[1].starts_with("Other: cannot read `") && lines[1].contains("cert.pem"),
        "{out}"
    );
}

#[test]
fn reload_pem_and_the_errors_of_reload() {
    let (mut vm, out) = vm_with(&[colibri::Cap::Net]);
    let (addr_tx, addr_rx) = mpsc::channel::<String>();
    let (step_tx, step_rx) = mpsc::channel::<()>();
    vm.register_fn("publish", move |a: String| addr_tx.send(a).unwrap())
        .unwrap();
    vm.register_fn("step", move || step_tx.send(()).unwrap())
        .unwrap();
    let client = thread::spawn(move || {
        let addr = addr_rx.recv_timeout(LIMIT).unwrap();
        let config = client_config(&[CA]);
        let mut a = tls_client(Arc::clone(&config), &addr, LOCALHOST);
        assert_eq!(exchange(&mut a, "x"), "echo x");
        let before = seen(&a).leaf;
        step_rx.recv_timeout(LIMIT).unwrap();
        let mut b = tls_client(config, &addr, LOCALHOST);
        assert_eq!(exchange(&mut b, "y"), "echo y");
        let after = seen(&b).leaf;
        for mut s in [a, b] {
            s.conn.send_close_notify();
            s.flush().unwrap();
            read_to_close(s.sock);
        }
        (before, after)
    });
    run(
        &mut vm,
        &format!(
            "{PRELUDE}{}",
            r#"
fn serve(c: net.Conn) {
    defer c.close()
    while true {
        let line = c.read_line() or |e| { return }
        match line {
            some(text) => { c.write("echo {text}\n") or |e| { return } }
            none => return
        }
    }
}

fn main() -> Result[()] {
    let cfg = net.tls_server(pem("server"), pem("server-key"))?
    // Made from text: there are no files to read again.
    match cfg.reload() {
        ok(_) => print("reloaded")
        err(e) => print(describe(e))
    }
    // A pair that does not match changes nothing.
    match cfg.reload_pem(pem("server2"), pem("server-key")) {
        ok(_) => print("reloaded a broken pair")
        err(e) => print(describe(e))
    }
    let l = net.listen_tls("127.0.0.1:0", cfg)?
    publish(l.addr())
    let first = go serve(l.accept()?)
    cfg.reload_pem(pem("server2"), pem("server2-key"))?
    step()
    let second = go serve(l.accept()?)
    first.join()
    second.join()
    l.close()
    return ok(())
}
"#
        ),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let (before, after) = client.join().unwrap();
    assert_eq!(before, leaf(SERVER));
    assert_eq!(after, leaf(SERVER2));
    let out = out.contents();
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "{out}");
    assert!(
        lines[0].starts_with("Tls: ") && lines[0].contains("reload_pem"),
        "{out}"
    );
    assert!(
        lines[1].contains("does not belong to the certificate"),
        "{out}"
    );
}
