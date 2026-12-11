//! `websocket` against peers that are not Colibri: `tungstenite` (which has its own handshake and
//! frame code) and a raw peer that writes the exact bytes a test gives it, over loopback.
//! Colibri is the client of a tungstenite server and the server (`websocket.accept` on `net`, and
//! `httpd.websocket`) of a tungstenite client; the hostile cases are raw frames that no library
//! would send.
//!
//! No fixed ports, no sleeps that a result has to beat: every wait is for something that has to
//! happen, with a generous limit. A test that ends a connection reads what the peer sent first
//! (Windows resets a connection that is closed with unread data).

use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use colibri_runtime as colibri;
use tungstenite::protocol::CloseFrame;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::{Error as WsError, Message, WebSocket};

#[path = "support/ws.rs"]
#[allow(dead_code)]
mod support;

use support::*;

// ---- tungstenite as the server of a Colibri client ----

/// What the handshake request of a client said.
#[derive(Debug, Clone, Default)]
struct Seen {
    path: String,
    headers: Vec<(String, String)>,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// A tungstenite server on a free loopback port that serves one connection with `f`. It accepts
/// the subprotocol `chat` when the client offers it.
fn ts_server<R: Send + 'static>(
    f: impl FnOnce(WebSocket<TcpStream>, Seen) -> R + Send + 'static,
) -> (String, JoinHandle<R>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("binds");
    let addr = listener.local_addr().unwrap().to_string();
    let handle = thread::spawn(move || {
        let (tcp, _) = listener.accept().expect("accepts");
        tcp.set_read_timeout(Some(LIMIT)).unwrap();
        tcp.set_write_timeout(Some(LIMIT)).unwrap();
        let seen = Arc::new(Mutex::new(Seen::default()));
        let record = Arc::clone(&seen);
        let ws = tungstenite::accept_hdr(
            tcp,
            move |req: &tungstenite::handshake::server::Request,
                  mut resp: tungstenite::handshake::server::Response| {
                let mut s = record.lock().unwrap();
                s.path = req.uri().to_string();
                s.headers = req
                    .headers()
                    .iter()
                    .map(|(n, v)| (n.to_string(), v.to_str().unwrap_or("?").to_string()))
                    .collect();
                let offered = req
                    .headers()
                    .get("sec-websocket-protocol")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if offered.split(',').any(|p| p.trim() == "chat") {
                    resp.headers_mut()
                        .insert("sec-websocket-protocol", "chat".parse().unwrap());
                }
                Ok(resp)
            },
        )
        .expect("the handshake");
        let seen = seen.lock().unwrap().clone();
        f(ws, seen)
    });
    (addr, handle)
}

/// Reads until the connection is closed and returns the close frame that came, if one did.
fn drain(ws: &mut WebSocket<TcpStream>) -> Option<CloseFrame> {
    let mut close = None;
    loop {
        match ws.read() {
            Ok(Message::Close(frame)) => close = frame,
            Ok(_) => {}
            Err(WsError::ConnectionClosed | WsError::AlreadyClosed) => return close,
            Err(WsError::Io(_)) => return close,
            Err(e) => panic!("the peer's read failed: {e}"),
        }
    }
}

// ---- Colibri as a client ----

#[test]
fn a_client_sends_and_receives_text_and_binary_messages() {
    let (addr, peer) = ts_server(|mut ws, seen| {
        // Echo until the client closes.
        loop {
            match ws.read() {
                Ok(Message::Text(t)) => ws
                    .send(Message::text(format!("echo:{}", t.as_str())))
                    .unwrap(),
                Ok(Message::Binary(b)) => ws.send(Message::Binary(b)).unwrap(),
                Ok(Message::Close(frame)) => {
                    let _ = drain(&mut ws);
                    return (seen, frame);
                }
                Ok(_) => {}
                Err(e) => panic!("the peer failed: {e}"),
            }
        }
    });
    let out = run(&format!(
        r#"import str

fn main() -> Result[()] {{
    let o = websocket.options()
    o.add_subprotocol("superchat")
    o.add_subprotocol("chat")
    o.add_header("Authorization", "Bearer abc")
    let ws = websocket.connect_with("ws://{addr}/room?x=1", o)?
    print("protocol={{ws.subprotocol()}}")
    ws.send_text("hello")?
    print(show(ws.receive()?))
    ws.send_text("")?
    print(show(ws.receive()?))
    ws.send_text("héllo €")?
    print(show(ws.receive()?))
    ws.send_bytes("abc".to_bytes())?
    print(show(ws.receive()?))
    ws.send_bytes(Bytes())?
    print(show(ws.receive()?))
    // 300 KB takes the 64-bit length form, 70 KB the 16-bit one.
    ws.send_bytes(str.repeat("0123456789", 7000).to_bytes())?
    print(show(ws.receive()?))
    ws.send_bytes(str.repeat("0123456789", 30000).to_bytes())?
    print(show(ws.receive()?))
    ws.close(1000, "bye")?
    print("open={{ws.is_open()}}")
    print(show(ws.receive()?))
    return ok(())
}}
"#
    ));
    assert_eq!(
        out,
        "protocol=chat\ntext(echo:hello)\ntext(echo:)\ntext(echo:héllo €)\nbinary(3)\nbinary(0)\nbinary(70000)\nbinary(300000)\nopen=false\nnone\n"
    );
    let (seen, close) = peer.join().unwrap();
    assert_eq!(seen.path, "/room?x=1");
    assert_eq!(seen.header("authorization"), Some("Bearer abc"));
    assert_eq!(seen.header("sec-websocket-protocol"), Some("superchat, chat"));
    assert_eq!(seen.header("sec-websocket-version"), Some("13"));
    let close = close.expect("a close frame with a code");
    assert_eq!(close.code, CloseCode::Normal);
    assert_eq!(close.reason.as_str(), "bye");
}

#[test]
fn the_close_frame_of_the_server_ends_a_receive_with_none_and_is_answered() {
    let (addr, peer) = ts_server(|mut ws, _| {
        ws.send(Message::text("last words")).unwrap();
        ws.close(Some(CloseFrame {
            code: CloseCode::Library(4001),
            reason: "see you".into(),
        }))
        .unwrap();
        drain(&mut ws)
    });
    let out = run(&format!(
        r#"fn main() -> Result[()] {{
    let ws = websocket.connect("ws://{addr}/")?
    print(show(ws.receive()?))
    print("code={{ws.close_code()}}")
    print(show(ws.receive()?))
    print("code={{ws.close_code() or 0}} reason={{ws.close_reason()}}")
    // The connection is over, and a receive says so again and again.
    print(show(ws.receive()?))
    match ws.send_text("late") {{
        ok(_) => print("sent")
        err(e) => print(describe(e))
    }}
    return ok(())
}}
"#
    ));
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines[0], "text(last words)");
    assert_eq!(lines[1], "code=none");
    assert_eq!(lines[2], "none");
    assert_eq!(lines[3], "code=4001 reason=see you");
    assert_eq!(lines[4], "none");
    assert!(lines[5].starts_with("websocket.Closed: "), "{}", lines[5]);
    // The client answered with the code it was given.
    let answer = peer.join().unwrap().expect("the client answered");
    assert_eq!(answer.code, CloseCode::Library(4001));
}

#[test]
fn a_ping_is_answered_with_a_pong_and_is_not_a_message() {
    let (addr, peer) = ts_server(|mut ws, _| {
        ws.send(Message::Ping(b"are you there".to_vec().into())).unwrap();
        ws.send(Message::text("after the ping")).unwrap();
        // The pong comes before whatever the client sends next.
        let mut pongs = Vec::new();
        loop {
            match ws.read().unwrap() {
                Message::Pong(p) => pongs.push(p.to_vec()),
                Message::Text(t) if t.as_str() == "done" => break,
                other => panic!("unexpected {other:?}"),
            }
        }
        let _ = ws.close(None);
        let _ = drain(&mut ws);
        pongs
    });
    let out = run(&format!(
        r#"fn main() -> Result[()] {{
    let ws = websocket.connect("ws://{addr}/")?
    print(show(ws.receive()?))
    ws.send_text("done")?
    print(show(ws.receive()?))
    return ok(())
}}
"#
    ));
    assert_eq!(out, "text(after the ping)\nnone\n");
    assert_eq!(peer.join().unwrap(), vec![b"are you there".to_vec()]);
}

#[test]
fn a_ping_sent_by_the_script_is_answered_by_the_peer_and_the_pong_is_not_a_message() {
    let (addr, peer) = ts_server(|mut ws, _| {
        // The first ping is read here; tungstenite answers it on the next read or flush.
        let m = ws.read().unwrap();
        assert!(matches!(m, Message::Ping(_)), "{m:?}");
        ws.send(Message::text("pinged")).unwrap();
        let _ = drain(&mut ws);
    });
    let out = run(&format!(
        r#"fn main() -> Result[()] {{
    let ws = websocket.connect("ws://{addr}/")?
    ws.ping("hi".to_bytes())?
    // The peer's pong arrives first and is skipped.
    print(show(ws.receive()?))
    ws.close(1000, "")?
    return ok(())
}}
"#
    ));
    assert_eq!(out, "text(pinged)\n");
    peer.join().unwrap();
}

/// Runs `main` of `body` against a tungstenite server that only reads until the end, and gives
/// the message of the error that stopped the script (a script's mistake is a panic).
fn raised_by(body: &str) -> String {
    let (addr, peer) = ts_server(|mut ws, _| while ws.read().is_ok() {});
    let addr_for_unblocking = addr.clone();
    let (mut vm, _out) = vm_with(&[colibri::Cap::Net]);
    let source = format!(
        "import str\nfn main() -> Result[()] {{\n    let ws = websocket.connect(\"ws://{addr}/\")?\n{body}\n    return ok(())\n}}\n"
    );
    let err = vm
        .load_source("app/main.colibri", &format!("{PRELUDE}{source}"))
        .and_then(|()| vm.run_main())
        .expect_err("the script is wrong");
    drop(vm);
    let message = err.to_string();
    // A script that did not get as far as connecting leaves the peer waiting to accept.
    if !message.contains("websocket.") {
        let _ = TcpStream::connect(addr_for_unblocking);
    }
    let _ = peer.join();
    message
}

#[test]
fn a_script_cannot_send_a_close_code_or_a_ping_that_the_protocol_forbids() {
    for code in ["0", "999", "1004", "1005", "1006", "1015", "2000", "5000"] {
        let e = raised_by(&format!("    ws.close({code}, \"\")?"));
        assert!(e.contains(&format!("{code} is not a close code that can be sent")), "{code}: {e}");
    }
    let e = raised_by(&format!("    ws.close(1000, \"{}\")?", "x".repeat(124)));
    assert!(e.contains("at most 123 fit in a close frame"), "{e}");
    let e = raised_by("    ws.ping(str.repeat(\"x\", 126).to_bytes())?");
    assert!(e.contains("too much for a ping"), "{e}");
}

// ---- fragmentation, with a raw peer ----

#[test]
fn fragmented_messages_are_put_together_with_control_frames_between_the_pieces() {
    let (addr, peer) = raw_server(|mut raw| {
        // text in three pieces with a ping and a pong between them, then binary in two
        raw.send(&from_server(false, TEXT, "hel".as_bytes()));
        raw.send(&from_server(true, PING, b"mid"));
        raw.send(&from_server(false, 0, "lo ".as_bytes()));
        raw.send(&from_server(true, PONG, b""));
        raw.send(&from_server(true, 0, "wörld".as_bytes()));
        raw.send(&from_server(false, BINARY, &[1, 2, 3]));
        raw.send(&from_server(true, 0, &[4, 5]));
        // a text message that splits a character across two pieces
        let euro = "€".as_bytes();
        raw.send(&from_server(false, TEXT, &euro[..1]));
        raw.send(&from_server(false, 0, &euro[1..2]));
        raw.send(&from_server(true, 0, &euro[2..]));
        raw.send(&from_server(true, CLOSE, &close_body(1000, "")));
        // the pong for the ping, then the answer to the close
        let first = raw.read();
        let second = raw.read();
        (first, second)
    });
    let out = run(&format!(
        r#"fn main() -> Result[()] {{
    let ws = websocket.connect("ws://{addr}/")?
    for i in 0..4 {{
        print(show(ws.receive()?))
    }}
    return ok(())
}}
"#
    ));
    assert_eq!(out, "text(hello wörld)\nbinary(5)\ntext(€)\nnone\n");
    let (first, second) = peer.join().unwrap();
    // A client's frames are masked, which `Raw` has undone.
    assert_eq!(
        first,
        Wire::Frame {
            fin: true,
            opcode: PONG,
            payload: b"mid".to_vec()
        }
    );
    assert_eq!(second.close(), (1000, String::new()));
}
