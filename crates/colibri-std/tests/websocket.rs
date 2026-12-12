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
// The handshake callback's error type is tungstenite's, and large.
#[allow(clippy::result_large_err)]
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
    assert_eq!(
        seen.header("sec-websocket-protocol"),
        Some("superchat, chat")
    );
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
        ws.send(Message::Ping(b"are you there".to_vec().into()))
            .unwrap();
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
        assert!(
            e.contains(&format!("{code} is not a close code that can be sent")),
            "{code}: {e}"
        );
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

// ---- a peer that breaks the rules ----

/// One hostile input: its bytes (as the peer of a client or of a server would send them: `mask`
/// says which), the close code it must be answered with and the error it must raise.
struct Case {
    name: &'static str,
    bytes: Vec<u8>,
    code: u16,
    kind: &'static str,
}

fn cases(mask: bool) -> Vec<Case> {
    let fr = |fin: bool, op: u8, payload: &[u8]| frame(fin, op, payload, mask.then_some(KEY));
    let head = |b0: u8, b1: u8, ext: &[u8]| raw_head(b0, b1, ext, mask);
    let case = |name: &'static str, bytes: Vec<u8>, code: u16| Case {
        name,
        bytes,
        code,
        kind: match code {
            1007 => "InvalidUtf8",
            1009 => "TooBig",
            _ => "Protocol",
        },
    };
    let cat = |parts: &[Vec<u8>]| parts.concat();
    vec![
        case("a reserved bit", head(0xC1, 0, &[]), 1002),
        case("the second reserved bit", head(0xA1, 0, &[]), 1002),
        case("the third reserved bit", head(0x91, 0, &[]), 1002),
        case("the reserved opcode 3", head(0x83, 0, &[]), 1002),
        case("the reserved opcode 7", head(0x87, 0, &[]), 1002),
        case("the reserved opcode 11", head(0x8B, 0, &[]), 1002),
        case("the reserved opcode 15", head(0x8F, 0, &[]), 1002),
        case("a fragmented ping", head(0x09, 0, &[]), 1002),
        case("a fragmented close", head(0x08, 0, &[]), 1002),
        case("a ping of 126 bytes", head(0x89, 126, &[0, 126]), 1002),
        case("a close of 126 bytes", head(0x88, 126, &[0, 126]), 1002),
        case(
            "a pong of 127-form length",
            head(0x8A, 127, &[0, 0, 0, 0, 0, 0, 0, 200]),
            1002,
        ),
        case(
            "a length of 5 in the 16-bit form",
            head(0x81, 126, &[0, 5]),
            1002,
        ),
        case(
            "a length of 100 in the 64-bit form",
            head(0x82, 127, &[0, 0, 0, 0, 0, 0, 0, 100]),
            1002,
        ),
        case(
            "a 64-bit length with its top bit set",
            head(0x82, 127, &[0x80, 0, 0, 0, 0, 0, 0, 0]),
            1002,
        ),
        case(
            "a continuation with no message begun",
            fr(true, 0, b"x"),
            1002,
        ),
        case(
            "a text frame inside a fragmented message",
            cat(&[fr(false, TEXT, b"a"), fr(true, TEXT, b"b")]),
            1002,
        ),
        case(
            "a binary frame inside a fragmented message",
            cat(&[fr(false, TEXT, b"a"), fr(true, BINARY, b"b")]),
            1002,
        ),
        case("text that is not UTF-8", fr(true, TEXT, &[0xFF]), 1007),
        case("an overlong encoding", fr(true, TEXT, &[0xC0, 0x80]), 1007),
        case("a surrogate", fr(true, TEXT, &[0xED, 0xA0, 0x80]), 1007),
        case(
            "text that stops in the middle of a character",
            fr(true, TEXT, &[0xE2, 0x82]),
            1007,
        ),
        case(
            "a bad byte in the second piece of a text",
            cat(&[fr(false, TEXT, &[0xC3]), fr(true, 0, &[0x28])]),
            1007,
        ),
        case(
            "a bad byte in a piece that is not the last",
            cat(&[
                fr(false, TEXT, &[0xFF]),
                fr(false, 0, b"ok"),
                fr(true, 0, b"ok"),
            ]),
            1007,
        ),
        case(
            "a frame over the frame limit",
            head(0x82, 126, &[0x03, 0xE9]),
            1009,
        ),
        case(
            "a frame of a terabyte",
            head(0x82, 127, &[0, 0, 1, 0, 0, 0, 0, 0]),
            1009,
        ),
        case(
            "a frame of 2^63 - 1 bytes",
            head(0x82, 127, &[0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]),
            1009,
        ),
        case(
            "a binary message over the message limit in pieces",
            cat(&[
                fr(false, BINARY, &[7; 40]),
                fr(false, 0, &[7; 40]),
                fr(true, 0, &[7; 40]),
            ]),
            1009,
        ),
        case(
            "a text message over the message limit in pieces",
            cat(&[
                fr(false, TEXT, &[b'a'; 40]),
                fr(false, 0, &[b'a'; 40]),
                fr(true, 0, &[b'a'; 40]),
            ]),
            1009,
        ),
        case(
            "a close with a body of one byte",
            fr(true, CLOSE, &[3]),
            1002,
        ),
        case(
            "a close with the code 1005",
            fr(true, CLOSE, &close_body(1005, "")),
            1002,
        ),
        case(
            "a close with the code 1006",
            fr(true, CLOSE, &close_body(1006, "")),
            1002,
        ),
        case(
            "a close with the code 999",
            fr(true, CLOSE, &close_body(999, "")),
            1002,
        ),
        case(
            "a close with the code 1016",
            fr(true, CLOSE, &close_body(1016, "")),
            1002,
        ),
        case(
            "a close with the code 5000",
            fr(true, CLOSE, &close_body(5000, "")),
            1002,
        ),
        case(
            "a close whose reason is not UTF-8",
            fr(true, CLOSE, &[0x03, 0xE8, 0xFF]),
            1007,
        ),
    ]
}

/// What a script prints for a socket that got a hostile input: the error of the receive, then
/// what the next receive and a send say (the connection is finished).
const AFTERWARDS: &str = r#"    match ws.receive() {
        ok(m) => print("got {show(m)}")
        err(e) => print(describe(e))
    }
    match ws.receive() {
        ok(m) => print("again {show(m)}")
        err(e) => print(describe(e))
    }
    match ws.send_text("x") {
        ok(_) => print("sent")
        err(e) => print(describe(e))
    }
"#;

fn check_outcome(case: &Case, lines: &[&str], who: &str) {
    assert_eq!(lines.len(), 3, "{who}: {}: {lines:?}", case.name);
    assert!(
        lines[0].starts_with(&format!("websocket.{}: ", case.kind)),
        "{who}: {}: expected {}, got {}",
        case.name,
        case.kind,
        lines[0]
    );
    assert!(
        lines[1].starts_with("websocket.Closed: "),
        "{who}: {}: {}",
        case.name,
        lines[1]
    );
    assert!(
        lines[2].starts_with("websocket.Closed: "),
        "{who}: {}: {}",
        case.name,
        lines[2]
    );
}

#[test]
fn a_client_refuses_every_frame_that_breaks_the_rules_and_says_why_in_the_close_frame() {
    for case in cases(false) {
        let bytes = case.bytes.clone();
        let (addr, peer) = raw_server(move |mut raw| {
            raw.send(&bytes);
            raw.read_close()
        });
        let out = run(&format!(
            r#"fn main() -> Result[()] {{
    let o = websocket.options()
    o.set_max_frame(1000)
    o.set_max_message(100)
    let ws = websocket.connect_with("ws://{addr}/", o)?
{AFTERWARDS}    return ok(())
}}
"#
        ));
        let lines: Vec<&str> = out.lines().collect();
        check_outcome(&case, &lines, "client");
        let (code, _) = peer.join().unwrap();
        assert_eq!(code, case.code, "the close code for {}", case.name);
    }
}

/// A script that serves one WebSocket on a bare connection and then runs `after`.
fn bare_server(after: &str) -> String {
    format!(
        r#"fn main() -> Result[()] {{
    let l = net.listen("127.0.0.1:0")?
    publish(l.addr())
    let c = l.accept()?
    let o = websocket.options()
    o.set_max_frame(1000)
    o.set_max_message(100)
    o.add_subprotocol("b")
    let ws = websocket.accept(c, o)?
{after}    return ok(())
}}
"#
    )
}

#[test]
fn a_server_refuses_every_frame_that_breaks_the_rules_and_says_why_in_the_close_frame() {
    for case in cases(true) {
        let (addr, done) = serve(&[colibri::Cap::Net], bare_server(AFTERWARDS), |_| {});
        let (mut raw, head) = raw_client(&addr, "/", "");
        assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
        raw.send(&case.bytes);
        let (code, _) = raw.read_close();
        assert_eq!(code, case.code, "the close code for {}", case.name);
        let out = done
            .recv_timeout(LIMIT)
            .expect("the server ends")
            .expect("the script runs");
        let lines: Vec<&str> = out.lines().collect();
        check_outcome(&case, &lines, "server");
    }
}

#[test]
fn a_server_refuses_a_frame_that_is_not_masked_and_a_client_one_that_is() {
    // The server's side.
    let (addr, done) = serve(&[colibri::Cap::Net], bare_server(AFTERWARDS), |_| {});
    let (mut raw, _) = raw_client(&addr, "/", "");
    raw.send(&from_server(true, TEXT, b"hello"));
    assert_eq!(raw.read_close().0, 1002);
    let out = done.recv_timeout(LIMIT).unwrap().unwrap();
    assert!(out.starts_with("websocket.Protocol: "), "{out}");
    assert!(out.contains("not masked"), "{out}");
    // The client's side.
    let (addr, peer) = raw_server(|mut raw| {
        raw.send(&from_client(true, TEXT, b"hello"));
        raw.read_close()
    });
    let out = run(&format!(
        "fn main() -> Result[()] {{\n    let ws = websocket.connect(\"ws://{addr}/\")?\n{AFTERWARDS}    return ok(())\n}}\n"
    ));
    assert!(out.starts_with("websocket.Protocol: "), "{out}");
    assert!(out.contains("masked frame"), "{out}");
    assert_eq!(peer.join().unwrap().0, 1002);
}

#[test]
fn a_frame_at_the_limit_is_taken_and_one_byte_over_is_not() {
    // 1000 bytes in one frame is the frame limit; 100 in all is the message limit.
    let (addr, peer) = raw_server(|mut raw| {
        raw.send(&from_server(true, BINARY, &[1; 1000]));
        raw.send(&from_server(false, BINARY, &[2; 50]));
        raw.send(&from_server(true, 0, &[2; 50]));
        raw.send(&from_server(false, BINARY, &[3; 50]));
        raw.send(&from_server(true, 0, &[3; 51]));
        raw.read_close()
    });
    let out = run(&format!(
        r#"fn main() -> Result[()] {{
    let o = websocket.options()
    o.set_max_frame(1000)
    o.set_max_message(1000)
    let ws = websocket.connect_with("ws://{addr}/", o)?
    print(show(ws.receive()?))
    ws.set_max_message(100)
    print(show(ws.receive()?))
    match ws.receive() {{
        ok(m) => print("got {{show(m)}}")
        err(e) => print(describe(e))
    }}
    return ok(())
}}
"#
    ));
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines[0], "binary(1000)");
    assert_eq!(lines[1], "binary(100)");
    assert!(lines[2].starts_with("websocket.TooBig: "), "{}", lines[2]);
    assert_eq!(peer.join().unwrap().0, 1009);
}

#[test]
fn the_frame_limit_stands_on_its_own_when_the_message_limit_is_far_off() {
    let (addr, peer) = raw_server(|mut raw| {
        raw.send(&from_server(true, BINARY, &[1; 1000]));
        raw.send(&from_server(true, BINARY, &[1; 1001]));
        raw.read_close()
    });
    let out = run(&format!(
        r#"fn main() -> Result[()] {{
    let o = websocket.options()
    o.set_max_frame(1000)
    o.set_max_message(100000)
    let ws = websocket.connect_with("ws://{addr}/", o)?
    print(show(ws.receive()?))
    match ws.receive() {{
        ok(m) => print("got {{show(m)}}")
        err(e) => print(describe(e))
    }}
    return ok(())
}}
"#
    ));
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines[0], "binary(1000)");
    assert!(lines[1].starts_with("websocket.TooBig: "), "{}", lines[1]);
    assert!(lines[1].contains("frame limit"), "{}", lines[1]);
    assert_eq!(peer.join().unwrap().0, 1009);
}

#[test]
fn bad_utf8_in_the_first_piece_ends_the_connection_before_the_rest_arrives() {
    // The peer sends one unfinished text frame with a bad byte and then waits for the close frame:
    // it never sends the last piece, so only a check of the pieces as they come can answer.
    let (addr, peer) = raw_server(|mut raw| {
        raw.send(&from_server(false, TEXT, &[b'o', b'k', 0xFF]));
        raw.read_close()
    });
    let out = run(&format!(
        r#"fn main() -> Result[()] {{
    let ws = websocket.connect("ws://{addr}/")?
    match ws.receive() {{
        ok(m) => print("got {{show(m)}}")
        err(e) => print(describe(e))
    }}
    return ok(())
}}
"#
    ));
    assert!(out.starts_with("websocket.InvalidUtf8: "), "{out}");
    assert_eq!(peer.join().unwrap().0, 1007);
}

// ---- a peer that goes away ----

#[test]
fn a_peer_that_disappears_is_a_net_error_never_a_message() {
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("between frames", Vec::new()),
        ("in the header of a frame", vec![0x81]),
        ("in the middle of a frame", {
            let mut f = from_server(true, TEXT, b"0123456789");
            f.truncate(6);
            f
        }),
        (
            "in the middle of a message",
            from_server(false, TEXT, b"half"),
        ),
    ];
    for (name, bytes) in cases {
        let (addr, peer) = raw_server(move |mut raw| {
            raw.send(&bytes);
            // Dropping the stream ends the connection.
        });
        let out = run(&format!(
            r#"fn main() -> Result[()] {{
    let ws = websocket.connect("ws://{addr}/")?
    match ws.receive() {{
        ok(m) => print("got {{show(m)}}")
        err(e) => print(describe(e))
    }}
    match ws.receive() {{
        ok(m) => print("got {{show(m)}}")
        err(e) => print(describe(e))
    }}
    return ok(())
}}
"#
        ));
        peer.join().unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2, "{name}: {out}");
        for line in lines {
            assert!(line.starts_with("net.UnexpectedEnd: "), "{name}: {line}");
            assert!(
                line.contains("without a close frame") || line.contains("in the middle of a frame"),
                "{name}: {line}"
            );
        }
    }
}

// ---- a receive that stops part way keeps what it has ----

#[test]
fn a_receive_that_times_out_in_the_middle_of_a_message_loses_nothing() {
    // The first piece comes with the handshake answer; the rest comes only after the script has
    // seen the timeout and said so, so the timeout is the only way the first receive can end.
    let (addr, peer) = raw_server_first(from_server(false, TEXT, b"par"), |mut raw| {
        let go = raw.read();
        assert_eq!(
            go,
            Wire::Frame {
                fin: true,
                opcode: TEXT,
                payload: b"go on".to_vec()
            }
        );
        raw.send(&from_server(false, 0, b"ti"));
        raw.send(&from_server(true, 0, b"al"));
        raw.read_close()
    });
    let out = run(&format!(
        r#"fn main() -> Result[()] {{
    let ws = websocket.connect("ws://{addr}/")?
    ws.set_timeout(1.0)
    match ws.receive() {{
        ok(m) => print("got {{show(m)}}")
        err(e) => print(describe(e))
    }}
    ws.send_text("go on")?
    ws.set_timeout(0.0)
    print(show(ws.receive()?))
    ws.close(1000, "")?
    return ok(())
}}
"#
    ));
    let lines: Vec<&str> = out.lines().collect();
    assert!(lines[0].starts_with("net.Timeout: "), "{}", lines[0]);
    assert_eq!(lines[1], "text(partial)");
    assert_eq!(peer.join().unwrap().0, 1000);
}

#[test]
fn a_receive_that_is_cancelled_in_the_middle_of_a_message_loses_nothing() {
    let (addr, peer) = raw_server_first(from_server(false, BINARY, &[1, 2]), |mut raw| {
        let go = raw.read();
        assert_eq!(
            go,
            Wire::Frame {
                fin: true,
                opcode: TEXT,
                payload: b"go on".to_vec()
            }
        );
        raw.send(&from_server(true, 0, &[3, 4, 5]));
        raw.read_close()
    });
    let out = run(&format!(
        r#"fn receiving(ws: websocket.Socket) -> str {{
    match ws.receive() {{
        ok(m) => return "got {{show(m)}}"
        err(e) => return describe(e)
    }}
}}

fn main() -> Result[()] {{
    let ws = websocket.connect("ws://{addr}/")?
    let co = go receiving(ws)
    // The coroutine has the first piece (it came with the handshake) and waits for the rest.
    wait(0.0)
    wait(0.0)
    co.cancel()
    print("cancelled: {{co.join_result().is_err()}}")
    ws.send_text("go on")?
    print(show(ws.receive()?))
    ws.close(1000, "")?
    return ok(())
}}
"#
    ));
    assert_eq!(out, "cancelled: true\nbinary(5)\n");
    assert_eq!(peer.join().unwrap().0, 1000);
}

#[test]
fn a_flood_of_pings_does_not_keep_a_receive_from_timing_out() {
    // Twenty thousand pings and then an empty text message come with the handshake answer, so
    // every frame is there to be read in one go when the receive looks for it, and answering them
    // all (a write each) takes far longer than the millisecond the receive is given. The receive
    // must end at its deadline, with the pings it did not get to still unread; one that looked at
    // the clock only while it waited for more bytes of a frame would get to the message. (The
    // message is empty so that it too is read in one go.)
    let mut first: Vec<u8> = (0..20_000)
        .flat_map(|_| from_server(true, PING, b""))
        .collect();
    first.extend_from_slice(&from_server(true, TEXT, b""));
    let (addr, peer) = raw_server_first(first, drop);
    let out = run(&format!(
        r#"fn main() -> Result[()] {{
    let ws = websocket.connect("ws://{addr}/")?
    ws.set_timeout(0.001)
    match ws.receive() {{
        ok(m) => print("got {{show(m)}}")
        err(e) => print(describe(e))
    }}
    ws.abort()
    return ok(())
}}
"#
    ));
    assert!(out.starts_with("net.Timeout: "), "{out}");
    peer.join().unwrap();
}

/// A script whose socket has a write stuck behind a peer that reads nothing (a 64 MB message in
/// another coroutine: more than the buffers of a loopback connection hold on any system) and then
/// ends the connection with `ending`, under a close timeout of half a second. The peer reads nothing until the script calls `release()` (or `LIMIT` passes) and
/// says which came first. `first` is what the peer sends with the handshake.
fn close_behind_a_stuck_write(first: Vec<u8>, ending: &str) -> (String, bool) {
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let (addr, peer) = raw_server_first(first, move |raw| {
        let released = release_rx.recv_timeout(LIMIT).is_ok();
        // Dropping `raw` reads what was sent to the end of the stream.
        drop(raw);
        released
    });
    let (mut vm, out) = vm_with(&[colibri::Cap::Net]);
    vm.register_fn("release", move || {
        let _ = release_tx.send(());
    })
    .unwrap();
    run_in(
        &mut vm,
        &format!(
            r#"import str

class Started {{
    yes: bool
}}

fn stuck(ws: websocket.Socket, big: Bytes, started: Started) {{
    started.yes = true
    match ws.send_bytes(big) {{
        ok(_) => print("big: sent")
        err(e) => print("big: {{describe(e)}}")
    }}
}}

fn main() -> Result[()] {{
    let o = websocket.options()
    o.set_close_timeout(0.5)
    let ws = websocket.connect_with("ws://{addr}/", o)?
    let started = Started {{ yes: false }}
    let co = go stuck(ws, str.repeat("0123456789", 6400000).to_bytes(), started)
    // The coroutine runs from here to the point where its write waits for the peer.
    while !started.yes {{
        wait(0.0)
    }}
{ending}
    co.join()
    release()
    return ok(())
}}
"#
        ),
    );
    drop(vm);
    (out.contents(), peer.join().unwrap())
}

#[test]
fn a_close_frame_that_cannot_be_sent_is_given_up_after_the_close_timeout() {
    // `close` queues its frame behind the stuck write: the close timeout ends the wait.
    let (out, released) = close_behind_a_stuck_write(
        Vec::new(),
        r#"    match ws.close(1000, "") {
        ok(_) => print("closed")
        err(e) => print(describe(e))
    }"#,
    );
    let lines: Vec<&str> = out.lines().collect();
    assert!(lines[0].starts_with("net.Timeout: "), "{out}");
    assert!(lines[1].starts_with("big: net."), "{out}");
    assert!(released, "the close waited for the peer to read: {out}");
}

#[test]
fn the_close_frame_of_a_failure_is_given_up_after_the_close_timeout() {
    // The peer breaks the rules (a reserved bit) and reads nothing: the receive's error does not
    // wait for the close frame it sends to get out.
    let (out, released) = close_behind_a_stuck_write(
        raw_head(0xC1, 0, &[], false),
        r#"    match ws.receive() {
        ok(m) => print("got {show(m)}")
        err(e) => print(describe(e))
    }"#,
    );
    let lines: Vec<&str> = out.lines().collect();
    assert!(lines[0].starts_with("websocket.Protocol: "), "{out}");
    assert!(lines[0].contains("close code 1002 not sent"), "{out}");
    assert!(lines[1].starts_with("big: net."), "{out}");
    assert!(released, "the failure waited for the peer to read: {out}");
}

#[test]
fn a_close_that_is_cancelled_before_its_frame_is_out_leaves_the_socket_open() {
    // `close` waits for its turn behind the stuck write and is cancelled there: no close frame
    // went out, so the socket must not count one as sent.
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let (addr, peer) = raw_server(move |raw| {
        let released = release_rx.recv_timeout(LIMIT).is_ok();
        drop(raw);
        released
    });
    let (mut vm, out) = vm_with(&[colibri::Cap::Net]);
    vm.register_fn("release", move || {
        let _ = release_tx.send(());
    })
    .unwrap();
    run_in(
        &mut vm,
        &format!(
            r#"import str

class Started {{
    yes: bool
}}

fn stuck(ws: websocket.Socket, big: Bytes, started: Started) {{
    started.yes = true
    let _ = ws.send_bytes(big)
}}

fn closing(ws: websocket.Socket, started: Started) {{
    started.yes = true
    let _ = ws.close(1000, "")
}}

fn main() -> Result[()] {{
    let o = websocket.options()
    o.set_close_timeout(60.0)
    let ws = websocket.connect_with("ws://{addr}/", o)?
    let writing = Started {{ yes: false }}
    let co = go stuck(ws, str.repeat("0123456789", 6400000).to_bytes(), writing)
    while !writing.yes {{
        wait(0.0)
    }}
    let waiting = Started {{ yes: false }}
    let c = go closing(ws, waiting)
    while !waiting.yes {{
        wait(0.0)
    }}
    c.cancel()
    print("cancelled: {{c.join_result().is_err()}}")
    print("open: {{ws.is_open()}}")
    ws.abort()
    co.join()
    release()
    return ok(())
}}
"#
        ),
    );
    drop(vm);
    assert_eq!(out.contents(), "cancelled: true\nopen: true\n");
    assert!(peer.join().unwrap());
}

// ---- Colibri as a server ----

/// What tungstenite connects as: a client of `addr` for `path`, offering the subprotocols.
fn ts_client(
    addr: &str,
    path: &str,
    protocols: &str,
) -> Result<
    (
        WebSocket<TcpStream>,
        tungstenite::handshake::client::Response,
    ),
    WsError,
> {
    use tungstenite::client::IntoClientRequest;
    let tcp = TcpStream::connect(addr).expect("connects");
    tcp.set_read_timeout(Some(LIMIT)).unwrap();
    tcp.set_write_timeout(Some(LIMIT)).unwrap();
    let mut request = format!("ws://{addr}{path}").into_client_request().unwrap();
    if !protocols.is_empty() {
        request
            .headers_mut()
            .insert("sec-websocket-protocol", protocols.parse().unwrap());
    }
    tungstenite::client(request, tcp).map_err(|e| match e {
        tungstenite::HandshakeError::Failure(e) => e,
        tungstenite::HandshakeError::Interrupted(_) => unreachable!("a blocking stream"),
    })
}

const ECHO: &str = r#"fn echo(ws: websocket.Socket) -> Result[()] {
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
"#;

#[test]
fn a_server_on_a_bare_connection_answers_a_tungstenite_client() {
    let (addr, done) = serve(
        &[colibri::Cap::Net],
        format!(
            r#"{ECHO}
fn main() -> Result[()] {{
    let l = net.listen("127.0.0.1:0")?
    publish(l.addr())
    let c = l.accept()?
    let o = websocket.options()
    o.add_subprotocol("b")
    o.add_subprotocol("c")
    let ws = websocket.accept(c, o)?
    print("path={{ws.path()}} protocol={{ws.subprotocol()}} agent={{ws.header("user-agent") or "-"}} peer={{ws.peer_addr() != ""}}")
    echo(ws)?
    print("code={{ws.close_code() or 0}} reason={{ws.close_reason()}}")
    return ok(())
}}
"#
        ),
        |_| {},
    );
    let (mut ws, response) = ts_client(&addr, "/chat?room=7", "a, c, b").expect("the handshake");
    assert_eq!(response.status().as_u16(), 101);
    assert_eq!(
        response.headers().get("sec-websocket-protocol").unwrap(),
        "c"
    );
    ws.send(Message::text("hi")).unwrap();
    assert_eq!(ws.read().unwrap(), Message::text("echo:hi"));
    ws.send(Message::Binary(vec![9, 8, 7].into())).unwrap();
    assert_eq!(ws.read().unwrap(), Message::Binary(vec![9, 8, 7].into()));
    let big = "x".repeat(300_000);
    ws.send(Message::text(big.clone())).unwrap();
    assert_eq!(ws.read().unwrap(), Message::text(format!("echo:{big}")));
    ws.close(Some(CloseFrame {
        code: CloseCode::Away,
        reason: "leaving".into(),
    }))
    .unwrap();
    assert!(drain(&mut ws).is_some());
    let out = done.recv_timeout(LIMIT).unwrap().unwrap();
    assert_eq!(
        out,
        "path=/chat?room=7 protocol=c agent=- peer=true\ncode=1001 reason=leaving\n"
    );
}

#[test]
fn a_server_on_a_bare_connection_refuses_what_is_not_a_websocket_request() {
    let upgrade = |extra: &str| {
        format!(
            "GET /x HTTP/1.1\r\nHost: h\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{extra}\r\n"
        )
    };
    let cases: Vec<(&str, String, &str, Option<&str>)> = vec![
        (
            "a plain GET",
            "GET /x HTTP/1.1\r\nHost: h\r\n\r\n".to_string(),
            "400",
            None,
        ),
        (
            "a wrong version",
            upgrade("Sec-WebSocket-Version: 8\r\n"),
            "426",
            Some("13"),
        ),
        ("no version", upgrade(""), "400", None),
        (
            "a POST",
            upgrade("Sec-WebSocket-Version: 13\r\n").replacen("GET", "POST", 1),
            "400",
            None,
        ),
        (
            "HTTP/1.0",
            upgrade("Sec-WebSocket-Version: 13\r\n").replacen("HTTP/1.1", "HTTP/1.0", 1),
            "400",
            None,
        ),
        (
            "a body",
            upgrade("Sec-WebSocket-Version: 13\r\nContent-Length: 2\r\n") + "hi",
            "400",
            None,
        ),
        (
            "a chunked body",
            upgrade("Sec-WebSocket-Version: 13\r\nTransfer-Encoding: chunked\r\n") + "0\r\n\r\n",
            "400",
            None,
        ),
        (
            "a key that is not 16 bytes",
            upgrade("Sec-WebSocket-Version: 13\r\n")
                .replace("dGhlIHNhbXBsZSBub25jZQ==", "c2hvcnQ="),
            "400",
            None,
        ),
    ];
    for (name, request, status, version) in cases {
        let (addr, done) = serve(
            &[colibri::Cap::Net],
            r#"fn main() -> Result[()] {
    let l = net.listen("127.0.0.1:0")?
    publish(l.addr())
    let c = l.accept()?
    match websocket.accept(c, websocket.options()) {
        ok(_) => print("accepted")
        err(e) => print(describe(e))
    }
    return ok(())
}
"#
            .to_string(),
            |_| {},
        );
        let answer = http(&addr, &request);
        assert!(
            answer.status().contains(status),
            "{name}: {}",
            answer.status()
        );
        assert_eq!(
            answer.header("sec-websocket-version").as_deref(),
            version,
            "{name}"
        );
        let out = done.recv_timeout(LIMIT).unwrap().unwrap();
        assert!(out.starts_with("websocket.Handshake: "), "{name}: {out}");
    }
}

const HTTPD_SERVER: &str = r#"import httpd

@ECHO@
fn stop_soon(ws: websocket.Socket) -> Result[()] {
    // Two messages and then it is done: the socket is closed when this returns.
    for i in 0..2 {
        let m = ws.receive()?
        if let some(Text(t)) = m {
            ws.send_text("n{i}:{t}")?
        }
    }
    return ok(())
}

fn fails(ws: websocket.Socket) -> Result[()] {
    ws.send_text("before")?
    return err(error("the handler fails"))
}

fn main() -> Result[()] {
    let server = httpd.listen("127.0.0.1:0", httpd.Options { log_errors: false @OPTIONS@ })?
    publish(server.addr())
    let handler = fn(r: httpd.Request) -> Result[httpd.Response] {
        if r.path == "/__stop" {
            server.stop(5.0)
            return ok(httpd.text(200, "stopping\n"))
        }
        if r.path == "/hello" {
            return ok(httpd.text(200, "hello\n"))
        }
        if r.path == "/ws" {
            let o = websocket.options()
            o.add_subprotocol("chat")
            o.set_max_message(1000)
            return ok(httpd.websocket(r, echo, some(o)))
        }
        if r.path == "/ws/secure" {
            if r.query != "token=letmein" {
                return err(httpd.fail(401, "no token"))
            }
            return ok(httpd.websocket(r, echo))
        }
        if r.path == "/ws/origin" {
            return ok(httpd.websocket(r, echo, none, some(["https://example.com"])))
        }
        if r.path == "/ws/two" {
            return ok(httpd.websocket(r, stop_soon))
        }
        if r.path == "/ws/fails" {
            return ok(httpd.websocket(r, fails))
        }
        return ok(httpd.text(404, "no such thing\n"))
    }
    server.serve(handler)?
    print("served")
    return ok(())
}
"#;

fn httpd_server(options: &str) -> (String, mpsc_done::Done) {
    let source = HTTPD_SERVER
        .replace("@ECHO@", ECHO)
        .replace("@OPTIONS@", options);
    serve(&[colibri::Cap::Net, colibri::Cap::Os], source, |_| {})
}

mod mpsc_done {
    pub type Done = std::sync::mpsc::Receiver<Result<String, String>>;
}

fn stop_httpd(addr: &str, done: &mpsc_done::Done) -> String {
    let answer = http(
        addr,
        "GET /__stop HTTP/1.1\r\nHost: h\r\nConnection: close\r\n\r\n",
    );
    assert!(answer.status().contains("200"), "{}", answer.status());
    done.recv_timeout(LIMIT)
        .expect("the server ends")
        .expect("the script runs")
}

#[test]
fn httpd_upgrades_a_request_and_keeps_serving_plain_http_on_the_same_port() {
    let (addr, done) = httpd_server("");
    let (mut ws, response) = ts_client(&addr, "/ws", "other, chat").expect("the handshake");
    assert_eq!(response.status().as_u16(), 101);
    assert_eq!(
        response.headers().get("sec-websocket-protocol").unwrap(),
        "chat"
    );
    assert_eq!(response.headers().get("upgrade").unwrap(), "websocket");
    ws.send(Message::text("one")).unwrap();
    assert_eq!(ws.read().unwrap(), Message::text("echo:one"));
    // Plain HTTP on the same port, while the socket is open.
    let answer = http(
        &addr,
        "GET /hello HTTP/1.1\r\nHost: h\r\nConnection: close\r\n\r\n",
    );
    assert!(answer.status().contains("200"));
    assert_eq!(answer.body, "hello\n");
    ws.send(Message::Binary(vec![1, 2, 3].into())).unwrap();
    assert_eq!(ws.read().unwrap(), Message::Binary(vec![1, 2, 3].into()));
    ws.close(None).unwrap();
    let _ = drain(&mut ws);
    assert_eq!(stop_httpd(&addr, &done), "served\n");
}

#[test]
fn a_handler_decides_before_it_upgrades_and_the_checks_of_the_handshake_are_answered_as_http() {
    let (addr, done) = httpd_server("");
    // A handler that refuses: tungstenite sees the HTTP status.
    match ts_client(&addr, "/ws/secure", "") {
        Err(WsError::Http(r)) => assert_eq!(r.status().as_u16(), 401),
        other => panic!("expected a 401, got {:?}", other.map(|_| ())),
    }
    let (mut ws, _) = ts_client(&addr, "/ws/secure?token=letmein", "").expect("with the token");
    ws.send(Message::text("in")).unwrap();
    assert_eq!(ws.read().unwrap(), Message::text("echo:in"));
    ws.close(None).unwrap();
    let _ = drain(&mut ws);
    let upgrade = |path: &str, extra: &str| {
        format!(
            "GET {path} HTTP/1.1\r\nHost: h\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{extra}\r\n"
        )
    };
    let a = http(&addr, &upgrade("/ws", "Sec-WebSocket-Version: 12\r\n"));
    assert!(a.status().contains("426"), "{}", a.status());
    assert_eq!(a.header("sec-websocket-version").as_deref(), Some("13"));
    let a = http(
        &addr,
        &upgrade("/ws", "Sec-WebSocket-Version: 13\r\n").replacen("GET", "POST", 1),
    );
    assert!(a.status().contains("405"), "{}", a.status());
    assert_eq!(a.header("allow").as_deref(), Some("GET"));
    let a = http(
        &addr,
        &upgrade("/ws", "Sec-WebSocket-Version: 13\r\n").replace("Upgrade: websocket\r\n", ""),
    );
    assert!(a.status().contains("400"), "{}", a.status());
    let a = http(&addr, "GET /ws HTTP/1.1\r\nHost: h\r\n\r\n");
    assert!(a.status().contains("400"), "{}", a.status());
    // A body: the connection is not drained before it switches, so its bytes would be taken for
    // the client's first frames. It is refused, in both framings; an empty one is no body.
    let with_body = |framing: &str, body: &str| {
        upgrade(
            "/ws",
            &format!("Sec-WebSocket-Version: 13\r\n{framing}\r\n"),
        ) + body
    };
    let a = http(&addr, &with_body("Content-Length: 5", "hello"));
    assert!(a.status().contains("400"), "{}", a.status());
    let a = http(
        &addr,
        &with_body("Transfer-Encoding: chunked", "2\r\nhi\r\n0\r\n\r\n"),
    );
    assert!(a.status().contains("400"), "{}", a.status());
    let (mut raw, head) = raw_client(&addr, "/ws", "Content-Length: 0\r\n");
    assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
    raw.send(&from_client(true, CLOSE, &close_body(1000, "")));
    assert_eq!(raw.read_close().0, 1000);
    // Origin: listed, another, and none (a client that is not a browser).
    let a = http(
        &addr,
        &upgrade(
            "/ws/origin",
            "Sec-WebSocket-Version: 13\r\nOrigin: https://evil.example\r\n",
        ),
    );
    assert!(a.status().contains("403"), "{}", a.status());
    let (mut raw, head) = raw_client(&addr, "/ws/origin", "Origin: https://example.com\r\n");
    assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
    raw.send(&from_client(true, TEXT, b"hi"));
    assert_eq!(
        raw.read(),
        Wire::Frame {
            fin: true,
            opcode: TEXT,
            payload: b"echo:hi".to_vec()
        }
    );
    raw.send(&from_client(true, CLOSE, &close_body(1000, "")));
    assert_eq!(raw.read_close().0, 1000);
    let (mut raw, head) = raw_client(&addr, "/ws/origin", "");
    assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
    raw.send(&from_client(true, CLOSE, &close_body(1000, "")));
    assert_eq!(raw.read_close().0, 1000);
    // The server is still serving after all of it.
    assert_eq!(stop_httpd(&addr, &done), "served\n");
}

#[test]
fn a_socket_closes_when_its_closure_returns_and_says_1011_when_it_fails() {
    let (addr, done) = httpd_server("");
    let (mut ws, _) = ts_client(&addr, "/ws/two", "").unwrap();
    for i in 0..2 {
        ws.send(Message::text("x")).unwrap();
        assert_eq!(ws.read().unwrap(), Message::text(format!("n{i}:x")));
    }
    // The closure has returned: the server's close frame is next, with the normal code.
    match ws.read().unwrap() {
        Message::Close(Some(f)) => assert_eq!(f.code, CloseCode::Normal),
        other => panic!("{other:?}"),
    }
    let _ = drain(&mut ws);
    let (mut ws, _) = ts_client(&addr, "/ws/fails", "").unwrap();
    assert_eq!(ws.read().unwrap(), Message::text("before"));
    match ws.read().unwrap() {
        Message::Close(Some(f)) => assert_eq!(f.code, CloseCode::Error),
        other => panic!("{other:?}"),
    }
    let _ = drain(&mut ws);
    assert_eq!(stop_httpd(&addr, &done), "served\n");
}

#[test]
fn stopping_the_server_asks_every_open_socket_to_close_with_going_away() {
    let (addr, done) = httpd_server("");
    let (mut a, _) = ts_client(&addr, "/ws", "").unwrap();
    let (mut b, _) = ts_client(&addr, "/ws", "").unwrap();
    // Both are known to the server (each answered once) before it stops.
    for ws in [&mut a, &mut b] {
        ws.send(Message::text("up")).unwrap();
        assert_eq!(ws.read().unwrap(), Message::text("echo:up"));
    }
    let answer = http(
        &addr,
        "GET /__stop HTTP/1.1\r\nHost: h\r\nConnection: close\r\n\r\n",
    );
    assert!(answer.status().contains("200"));
    for ws in [&mut a, &mut b] {
        match ws.read().unwrap() {
            Message::Close(Some(f)) => assert_eq!(f.code, CloseCode::Away),
            other => panic!("{other:?}"),
        }
        let _ = drain(ws);
    }
    let out = done.recv_timeout(LIMIT).unwrap().unwrap();
    assert_eq!(out, "served\n");
}

#[test]
fn a_message_over_the_limit_of_the_socket_closes_it_with_1009_and_the_server_goes_on() {
    let (addr, done) = httpd_server("");
    let (mut ws, _) = ts_client(&addr, "/ws", "").unwrap();
    // The handler's limit is 1000 bytes.
    ws.send(Message::text("y".repeat(1000))).unwrap();
    assert_eq!(
        ws.read().unwrap(),
        Message::text(format!("echo:{}", "y".repeat(1000)))
    );
    ws.send(Message::text("y".repeat(1001))).unwrap();
    match ws.read().unwrap() {
        Message::Close(Some(f)) => assert_eq!(f.code, CloseCode::Size),
        other => panic!("{other:?}"),
    }
    let _ = drain(&mut ws);
    let (mut ws, _) = ts_client(&addr, "/ws", "").unwrap();
    ws.send(Message::text("again")).unwrap();
    assert_eq!(ws.read().unwrap(), Message::text("echo:again"));
    drop(ws);
    assert_eq!(stop_httpd(&addr, &done), "served\n");
}

// ---- builds without TLS ----

#[cfg(not(feature = "tls"))]
#[test]
fn wss_in_a_build_without_tls_says_so_and_ws_still_works() {
    let out = run(r#"fn main() -> Result[()] {
    match websocket.connect("wss://127.0.0.1:9/") {
        ok(_) => print("connected")
        err(e) => print(describe(e))
    }
    return ok(())
}
"#);
    assert!(out.starts_with("net.Other: "), "{out}");
    assert!(out.contains("no TLS"), "{out}");
}

#[test]
fn a_url_that_is_not_a_websocket_url_is_a_handshake_error_before_any_connect() {
    let out = run(r#"fn main() -> Result[()] {
    for url in ["http://127.0.0.1:9/", "127.0.0.1:9", "ws://user:pw@127.0.0.1:9/", "ws://127.0.0.1:9/a b"] {
        match websocket.connect(url) {
            ok(_) => print("connected")
            err(e) => print(describe(e))
        }
    }
    return ok(())
}
"#);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 4, "{out}");
    for l in lines {
        assert!(l.starts_with("websocket.Handshake: "), "{l}");
    }
}

#[test]
fn a_server_that_does_not_switch_protocols_is_a_handshake_error_that_says_what_it_answered() {
    let answers: Vec<(&str, String, &str)> = vec![
        ("a redirect", "HTTP/1.1 302 Found\r\nLocation: /elsewhere\r\nContent-Length: 0\r\n\r\n".into(), "302"),
        ("a refusal", "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n".into(), "403"),
        ("a 200", "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".into(), "200"),
        (
            "no accept key",
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n".into(),
            "Sec-WebSocket-Accept",
        ),
        (
            "a wrong accept key",
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: AAAAAAAAAAAAAAAAAAAAAAAAAAA=\r\n\r\n".into(),
            "Sec-WebSocket-Accept",
        ),
    ];
    for (name, answer, expect) in answers {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let peer = thread::spawn(move || {
            use std::io::Write;
            let (mut tcp, _) = listener.accept().unwrap();
            read_head(&mut tcp);
            tcp.write_all(answer.as_bytes()).unwrap();
            // Held open until the client has read the answer and left.
            let mut sink = [0u8; 16];
            use std::io::Read;
            let _ = tcp.read(&mut sink);
        });
        let out = run(&format!(
            r#"fn main() -> Result[()] {{
    match websocket.connect("ws://{addr}/") {{
        ok(_) => print("connected")
        err(e) => print(describe(e))
    }}
    return ok(())
}}
"#
        ));
        peer.join().unwrap();
        assert!(out.starts_with("websocket.Handshake: "), "{name}: {out}");
        assert!(out.contains(expect), "{name}: {out}");
    }
}

#[test]
fn an_extension_or_a_subprotocol_that_was_not_offered_is_refused() {
    for (name, extra, expect) in [
        (
            "an extension",
            "Sec-WebSocket-Extensions: permessage-deflate\r\n",
            "extension",
        ),
        (
            "a subprotocol nobody asked for",
            "Sec-WebSocket-Protocol: chat\r\n",
            "subprotocol",
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let peer = thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut tcp, _) = listener.accept().unwrap();
            let head = read_head(&mut tcp);
            let key = header_of(&head, "sec-websocket-key").unwrap();
            let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
            tcp.write_all(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n{extra}\r\n").as_bytes()).unwrap();
            let mut sink = [0u8; 16];
            let _ = tcp.read(&mut sink);
        });
        let out = run(&format!(
            r#"fn main() -> Result[()] {{
    match websocket.connect("ws://{addr}/") {{
        ok(_) => print("connected")
        err(e) => print(describe(e))
    }}
    return ok(())
}}
"#
        ));
        peer.join().unwrap();
        assert!(out.starts_with("websocket.Handshake: "), "{name}: {out}");
        assert!(out.contains(expect), "{name}: {out}");
    }
}
