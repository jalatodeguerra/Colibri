//! `http.Client.set_roots`, and `https` from `httpd` fetched by Colibri's own `http` client: the
//! client trusts the certificate authority of `tests/tls` only when told to. The other side is
//! a rustls server of the test (not Colibri) in one case, and `httpd` in the other.
#![cfg(feature = "http")]

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::thread::{self, JoinHandle};

use colibri_runtime as colibri;
use rustls::{ServerConnection, StreamOwned};

#[path = "support/tls.rs"]
#[allow(dead_code)]
mod support;

use support::*;

fn run(source: &str) -> String {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(out.clone()))
        .allow(colibri::Cap::Net)
        .allow(colibri::Cap::Clock)
        .build();
    colibri_std::install(&mut vm).expect("installs");
    vm.register_fn("pem", |name: String| pem_named(&name))
        .unwrap();
    vm.load_source("app/main.colibri", source)
        .unwrap_or_else(|e| panic!("{e}"));
    vm.run_main().unwrap_or_else(|e| panic!("{e}"));
    out.contents()
}

/// What `http.Error` a failure is.
const KIND: &str = r#"
fn kind(e: Error) -> str {
    if let some(he) = e.as[http.Error]() {
        return match he {
            Tls => "Tls"
            _ => "other"
        }
    }
    return "not an http.Error"
}
"#;

/// A rustls server that answers `connections` requests, one connection each, with a small page.
/// A connection whose handshake fails is simply over.
fn page_server(connections: usize) -> (String, JoinHandle<usize>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let config = server_config(SERVER, SERVER_KEY);
    let handle = thread::spawn(move || {
        let mut served = 0;
        for _ in 0..connections {
            let (tcp, _) = l.accept().unwrap();
            with_timeouts(&tcp);
            let mut s = StreamOwned::new(ServerConnection::new(config.clone()).unwrap(), tcp);
            let mut reader = BufReader::new(&mut s);
            let mut head = String::new();
            let mut ok = false;
            loop {
                let mut l = String::new();
                match reader.read_line(&mut l) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        head.push_str(&l);
                        if l == "\r\n" {
                            ok = true;
                            break;
                        }
                    }
                }
            }
            if ok {
                let body = "a page over tls\n";
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let s = reader.get_mut();
                let _ = s.write_all(reply.as_bytes());
                s.conn.send_close_notify();
                let _ = s.flush();
                served += 1;
            }
            read_to_close(s.sock);
        }
        served
    });
    (addr, handle)
}

#[test]
fn set_roots_makes_a_private_authority_trusted_and_only_then() {
    // Four requests: trusted, trusted again by the streaming call, and the two refused before
    // the request is sent (the server then sees a failed handshake).
    let (addr, server) = page_server(5);
    let out = run(&format!(
        "{KIND}import http\n{}",
        r#"
fn main() -> Result[()] {
    let url = "https://@ADDR@/page"
    let client = http.client()

    // The built-in roots do not know the test authority.
    match client.get(url) {
        ok(r) => print("fetched without roots")
        err(e) => print("without roots: {kind(e)}")
    }

    // Roots of another authority do not help.
    client.set_roots(pem("rogue-ca"))?
    match client.get(url) {
        ok(r) => print("fetched with the wrong roots")
        err(e) => print("wrong roots: {kind(e)}")
    }

    client.set_roots(pem("ca"))?
    let r = client.get(url)?
    print("{r.status} {r.body.trim()}")

    // The streaming calls use them too.
    let s = client.get_stream(url)?
    print("stream {s.status} {s.body.read_line()?}")
    s.body.close()

    // Whitespace gives the built-in list back.
    client.set_roots("  \n")?
    match client.get(url) {
        ok(r) => print("fetched after the reset")
        err(e) => print("after reset: {kind(e)}")
    }

    // What is not a certificate is refused, and changes nothing.
    match client.set_roots("not a certificate") {
        ok(_) => print("accepted")
        err(e) => print("junk: {kind(e)}")
    }
    return ok(())
}
"#
        .replace("@ADDR@", &addr)
    ));
    assert_eq!(
        out,
        "without roots: Tls\nwrong roots: Tls\n200 a page over tls\nstream 200 some(\"a page over tls\")\nafter reset: Tls\njunk: Tls\n"
    );
    // The two requests that were answered.
    assert_eq!(server.join().unwrap(), 2);
}

#[test]
fn colibris_http_client_fetches_https_from_httpd() {
    let out = run(&format!(
        "{KIND}import httpd\nimport http\nimport net\n{}",
        r#"
fn main() -> Result[()] {
    let cfg = net.tls_server(pem("server"), pem("server-key"))?
    let server = httpd.listen("127.0.0.1:0", httpd.Options { tls: some(cfg) })?
    let serving = go server.serve(fn(r: httpd.Request) -> Result[httpd.Response] {
        return ok(httpd.text(200, "hello over tls {r.path}\n"))
    })
    let url = "https://{server.addr()}/ok"
    let client = http.client()
    match client.get(url) {
        ok(r) => print("fetched without roots")
        err(e) => print("without roots: {kind(e)}")
    }
    client.set_roots(pem("ca"))?
    let r = client.get(url)?
    print("{r.status} {r.body.trim()}")
    // The pool keeps the connection: a second request goes over the same TLS session.
    let again = client.get(url)?
    print("{again.status} {again.body.trim()}")
    // The module-level calls have the built-in roots only.
    match http.get(url) {
        ok(r) => print("module-level call fetched")
        err(e) => print("module-level: {kind(e)}")
    }
    // The server does not take plain http on that port, and says so by ending the connection.
    match client.get("http://{server.addr()}/ok") {
        ok(r) => print("plain http answered")
        err(e) => print("plain http: failed")
    }
    server.stop(1.0)
    serving.join()?
    return ok(())
}
"#
    ));
    assert_eq!(
        out,
        "without roots: Tls\n200 hello over tls /ok\n200 hello over tls /ok\nmodule-level: Tls\nplain http: failed\n"
    );
}
