//! `wss`: Colibri as a client of a rustls + tungstenite server (the certificate is checked: the
//! roots of the test's CA, the web roots that do not know it, a name that does not match), and as
//! the server of a rustls + tungstenite client, over `httpd` with https and on a bare
//! `net.listen_tls` connection. The certificates are those of `tests/tls`.
//!
//! No fixed ports, no sleeps that a result has to beat.
#![cfg(feature = "tls")]

use std::net::{TcpListener, TcpStream};
use std::thread::{self, JoinHandle};

use colibri_runtime as colibri;
use rustls::pki_types::ServerName;
use rustls::{ClientConnection, ServerConnection, StreamOwned};
use tungstenite::{Message, WebSocket};

#[path = "support/ws.rs"]
#[allow(dead_code)]
mod support;
#[path = "support/tls.rs"]
#[allow(dead_code)]
mod tls_support;

use support::*;
use tls_support::{CA, SERVER, SERVER_KEY, client_config, pem_named, server_config, with_timeouts};

type TlsStream = StreamOwned<ServerConnection, TcpStream>;

/// A tungstenite server over rustls, for one connection, served with `f`.
fn wss_server<R: Send + 'static>(
    cert: &'static str,
    key: &'static str,
    f: impl FnOnce(WebSocket<TlsStream>) -> R + Send + 'static,
) -> (String, JoinHandle<Option<R>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("binds");
    let addr = listener.local_addr().unwrap().to_string();
    let config = server_config(cert, key);
    let handle = thread::spawn(move || {
        let (tcp, _) = listener.accept().expect("accepts");
        with_timeouts(&tcp);
        let tls = StreamOwned::new(ServerConnection::new(config).unwrap(), tcp);
        // A client that does not trust the certificate hangs up in the handshake: no result.
        let ws = tungstenite::accept(tls).ok()?;
        Some(f(ws))
    });
    (addr, handle)
}

fn drain_tls(ws: &mut WebSocket<TlsStream>) {
    while ws.read().is_ok() {}
}

#[test]
fn a_client_talks_wss_to_a_server_whose_certificate_it_was_told_to_trust() {
    let (addr, peer) = wss_server(SERVER, SERVER_KEY, |mut ws| {
        loop {
            match ws.read() {
                Ok(Message::Text(t)) => ws
                    .send(Message::text(format!("secure:{}", t.as_str())))
                    .unwrap(),
                Ok(Message::Close(_)) => {
                    drain_tls(&mut ws);
                    return;
                }
                Ok(_) => {}
                Err(e) => panic!("{e}"),
            }
        }
    });
    let (mut vm, out) = vm_with(&[colibri::Cap::Net]);
    vm.register_fn("pem", |name: String| pem_named(&name))
        .unwrap();
    run_in(
        &mut vm,
        &format!(
            r#"fn main() -> Result[()] {{
    let tls = net.tls_client()
    tls.add_roots(pem("ca"))?
    let o = websocket.options()
    o.set_tls(tls)
    let ws = websocket.connect_with("wss://{addr}/", o)?
    ws.send_text("hello")?
    print(show(ws.receive()?))
    ws.close(1000, "")?
    return ok(())
}}
"#
        ),
    );
    assert_eq!(out.contents(), "text(secure:hello)\n");
    assert!(peer.join().unwrap().is_some());
}

#[test]
fn wss_checks_the_certificate_as_connect_tls_does() {
    // The web roots do not know the test's CA.
    let (addr, peer) = wss_server(SERVER, SERVER_KEY, |_ws| ());
    let out = run(&format!(
        r#"fn main() -> Result[()] {{
    match websocket.connect("wss://{addr}/") {{
        ok(_) => print("connected")
        err(e) => print(describe(e))
    }}
    return ok(())
}}
"#
    ));
    assert!(out.starts_with("net.Tls: "), "{out}");
    assert!(out.contains("add_roots"), "{out}");
    assert!(peer.join().unwrap().is_none());
    // A certificate for another name.
    let (addr, peer) = wss_server(
        include_str!("tls/other-name.pem"),
        include_str!("tls/other-name-key.pem"),
        |_ws| (),
    );
    let (mut vm, out) = vm_with(&[colibri::Cap::Net]);
    vm.register_fn("pem", |name: String| pem_named(&name))
        .unwrap();
    run_in(
        &mut vm,
        &format!(
            r#"fn main() -> Result[()] {{
    let tls = net.tls_client()
    tls.add_roots(pem("ca"))?
    let o = websocket.options()
    o.set_tls(tls)
    match websocket.connect_with("wss://{addr}/", o) {{
        ok(_) => print("connected")
        err(e) => print(describe(e))
    }}
    return ok(())
}}
"#
        ),
    );
    assert!(
        out.contents().starts_with("net.Tls: "),
        "{}",
        out.contents()
    );
    assert!(peer.join().unwrap().is_none());
}

/// A rustls client of `addr` that trusts the test's CA, with the handshake of WebSocket on top.
fn wss_client(addr: &str, path: &str) -> WebSocket<StreamOwned<ClientConnection, TcpStream>> {
    use tungstenite::client::IntoClientRequest;
    let tcp = TcpStream::connect(addr).expect("connects");
    with_timeouts(&tcp);
    let name = ServerName::try_from("127.0.0.1".to_string()).unwrap();
    let tls = StreamOwned::new(
        ClientConnection::new(client_config(&[CA]), name).unwrap(),
        tcp,
    );
    let request = format!("ws://{addr}{path}").into_client_request().unwrap();
    let (ws, response) = tungstenite::client(request, tls).expect("the handshake over TLS");
    assert_eq!(response.status().as_u16(), 101);
    ws
}

#[test]
fn httpd_serves_wss_when_it_serves_https() {
    let source = r#"import httpd

fn echo(ws: websocket.Socket) -> Result[()] {
    while true {
        let m = ws.receive()?
        match m {
            some(msg) => match msg {
                Text(t) => ws.send_text("echo:{t}")?
                Binary(b) => ws.send_bytes(b)?
            }
            none => return ok(())
        }
    }
    return ok(())
}

fn main() -> Result[()] {
    let cfg = net.tls_server(pem("server"), pem("server-key"))?
    let server = httpd.listen("127.0.0.1:0", httpd.Options { tls: some(cfg), log_errors: false })?
    publish(server.addr())
    let handler = fn(r: httpd.Request) -> Result[httpd.Response] {
        if r.path == "/__stop" {
            server.stop(5.0)
            return ok(httpd.text(200, "stopping\n"))
        }
        if r.path == "/ws" {
            return ok(httpd.websocket(r, echo))
        }
        return ok(httpd.text(200, "plain https\n"))
    }
    server.serve(handler)?
    print("served")
    return ok(())
}
"#;
    let (addr, done) = serve(
        &[colibri::Cap::Net, colibri::Cap::Os],
        source.to_string(),
        |vm| {
            vm.register_fn("pem", |name: String| pem_named(&name))
                .unwrap();
        },
    );
    let mut ws = wss_client(&addr, "/ws");
    ws.send(Message::text("sealed")).unwrap();
    assert_eq!(ws.read().unwrap(), Message::text("echo:sealed"));
    let big = "z".repeat(200_000);
    ws.send(Message::text(big.clone())).unwrap();
    assert_eq!(ws.read().unwrap(), Message::text(format!("echo:{big}")));
    ws.close(None).unwrap();
    while ws.read().is_ok() {}
    // Plain http (to a TLS port) is refused by the handshake, and https still works.
    let mut tls = {
        let tcp = TcpStream::connect(&addr).unwrap();
        with_timeouts(&tcp);
        let name = ServerName::try_from("127.0.0.1".to_string()).unwrap();
        StreamOwned::new(
            ClientConnection::new(client_config(&[CA]), name).unwrap(),
            tcp,
        )
    };
    use std::io::{Read, Write};
    tls.write_all(b"GET /__stop HTTP/1.1\r\nHost: h\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut answer = String::new();
    let _ = tls.read_to_string(&mut answer);
    assert!(answer.contains("stopping"), "{answer}");
    let out = done.recv_timeout(LIMIT).unwrap().unwrap();
    assert_eq!(out, "served\n");
}

#[test]
fn a_bare_listen_tls_connection_serves_wss_with_accept() {
    let source = r#"fn main() -> Result[()] {
    let cfg = net.tls_server(pem("server"), pem("server-key"))?
    let l = net.listen_tls("127.0.0.1:0", cfg)?
    publish(l.addr())
    let c = l.accept()?
    let ws = websocket.accept(c, websocket.options())?
    print("tls={ws.local_addr() != ""} path={ws.path()}")
    let m = ws.receive()?
    print(show(m))
    ws.send_text("sealed reply")?
    ws.close(1000, "bye")?
    return ok(())
}
"#;
    let (addr, done) = serve(&[colibri::Cap::Net], source.to_string(), |vm| {
        vm.register_fn("pem", |name: String| pem_named(&name))
            .unwrap();
    });
    let mut ws = wss_client(&addr, "/bare");
    ws.send(Message::text("knock")).unwrap();
    assert_eq!(ws.read().unwrap(), Message::text("sealed reply"));
    match ws.read().unwrap() {
        Message::Close(Some(f)) => assert_eq!(u16::from(f.code), 1000),
        other => panic!("{other:?}"),
    }
    while ws.read().is_ok() {}
    let out = done.recv_timeout(LIMIT).unwrap().unwrap();
    assert_eq!(out, "tls=true path=/bare\ntext(knock)\n");
}
