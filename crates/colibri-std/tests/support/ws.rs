//! What the WebSocket tests share: a `Vm` that runs a script on the test's thread (or on one of its
//! own), the Colibri prelude that says which error is which, and a raw peer that writes the exact
//! bytes a test gives it (frames that no library would send) and reads frames back.
//!
//! The peers that are not raw are `tungstenite`, which has its own handshake and frame code.

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use colibri_runtime as colibri;

/// The longest a test waits for one event that has to happen.
pub const LIMIT: Duration = Duration::from_secs(30);

/// What every script starts with: `describe` names the error (`websocket.Protocol: ...`).
pub const PRELUDE: &str = r#"import net
import websocket

fn describe(e: Error) -> str {
    if let some(we) = e.as[websocket.Error]() {
        let kind = match we {
            Handshake => "Handshake"
            Protocol => "Protocol"
            TooBig => "TooBig"
            InvalidUtf8 => "InvalidUtf8"
            Closed => "Closed"
            _ => "other"
        }
        return "websocket.{kind}: {e.message()}"
    }
    if let some(ne) = e.as[net.Error]() {
        let kind = match ne {
            Tls => "Tls"
            Timeout => "Timeout"
            Reset => "Reset"
            Closed => "Closed"
            BrokenPipe => "BrokenPipe"
            UnexpectedEnd => "UnexpectedEnd"
            Refused => "Refused"
            Other => "Other"
            _ => "other"
        }
        return "net.{kind}: {e.message()}"
    }
    return "not a websocket or net error: {e.message()}"
}

fn show(m: websocket.Message?) -> str {
    return match m {
        some(msg) => match msg {
            Text(t) => "text({t})"
            Binary(b) => "binary({b.len()})"
        }
        none => "none"
    }
}

"#;

pub fn vm_with(caps: &[colibri::Cap]) -> (colibri::Vm, colibri::SharedBuffer) {
    let out = colibri::SharedBuffer::new();
    let mut builder = colibri::Vm::builder().stdout(Box::new(out.clone()));
    for cap in caps {
        builder = builder.allow(*cap);
    }
    let mut vm = builder.build();
    colibri_std::install(&mut vm).expect("installs");
    colibri_std::set_stderr(&mut vm, Box::new(std::io::sink()));
    (vm, out)
}

/// Runs `main` of `source` (after the prelude) in a `Vm` with the `net` capability and returns
/// what it printed.
pub fn run(source: &str) -> String {
    let (mut vm, out) = vm_with(&[colibri::Cap::Net]);
    run_in(&mut vm, source);
    out.contents()
}

pub fn run_in(vm: &mut colibri::Vm, source: &str) {
    vm.load_source("app/main.colibri", &format!("{PRELUDE}{source}"))
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
    vm.run_main()
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
}

/// Lines of `text` that start with `prefix`, without it.
pub fn lines_of<'a>(text: &'a str, prefix: &str) -> Vec<&'a str> {
    text.lines()
        .filter_map(|l| l.strip_prefix(prefix))
        .collect()
}

// ---- frames on the wire ----

pub const TEXT: u8 = 1;
pub const BINARY: u8 = 2;
pub const CLOSE: u8 = 8;
pub const PING: u8 = 9;
pub const PONG: u8 = 10;

/// One frame, built by hand: `mask` is a client's key. Lengths take the shortest form.
pub fn frame(fin: bool, opcode: u8, payload: &[u8], mask: Option<[u8; 4]>) -> Vec<u8> {
    let mut out = vec![(if fin { 0x80 } else { 0 }) | opcode];
    let flag = if mask.is_some() { 0x80 } else { 0 };
    match payload.len() {
        n if n < 126 => out.push(flag | n as u8),
        n if n < 65536 => {
            out.push(flag | 126);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            out.push(flag | 127);
            out.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    match mask {
        Some(key) => {
            out.extend_from_slice(&key);
            out.extend(payload.iter().enumerate().map(|(i, b)| b ^ key[i % 4]));
        }
        None => out.extend_from_slice(payload),
    }
    out
}

pub const KEY: [u8; 4] = [0x37, 0xfa, 0x21, 0x3d];

/// A client's (masked) frame.
pub fn from_client(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
    frame(fin, opcode, payload, Some(KEY))
}

/// A server's (unmasked) frame.
pub fn from_server(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
    frame(fin, opcode, payload, None)
}

/// Just the start of a frame that is wrong: the two first bytes (`b1` without its mask bit), the
/// extended length bytes, and the mask key when `mask`. Nothing of a payload follows.
pub fn raw_head(b0: u8, b1: u8, ext: &[u8], mask: bool) -> Vec<u8> {
    let mut out = vec![b0, b1 | if mask { 0x80 } else { 0 }];
    out.extend_from_slice(ext);
    if mask {
        out.extend_from_slice(&KEY);
    }
    out
}

pub fn close_body(code: u16, reason: &str) -> Vec<u8> {
    let mut body = code.to_be_bytes().to_vec();
    body.extend_from_slice(reason.as_bytes());
    body
}

/// What reading a frame from the raw peer's stream found.
#[derive(Debug, PartialEq, Eq)]
pub enum Wire {
    Frame {
        fin: bool,
        opcode: u8,
        payload: Vec<u8>,
    },
    /// The end of the stream (or a reset) before a frame.
    End,
    /// Nothing in time.
    Silent,
}

impl Wire {
    /// The code of a close frame (and its reason), or a panic that says what came instead.
    #[track_caller]
    pub fn close(self) -> (u16, String) {
        match self {
            Wire::Frame {
                opcode: CLOSE,
                payload,
                ..
            } => {
                if payload.len() < 2 {
                    (1005, String::new())
                } else {
                    (
                        u16::from_be_bytes([payload[0], payload[1]]),
                        String::from_utf8_lossy(&payload[2..]).into_owned(),
                    )
                }
            }
            other => panic!("expected a close frame, got {other:?}"),
        }
    }
}

/// A TCP stream that speaks the bytes a test writes. Frames are read back unmasked.
pub struct Raw {
    pub tcp: TcpStream,
    buf: Vec<u8>,
}

/// Hanging up reads what the other side sent before the stream closes: on Windows a socket closed
/// with received bytes unread sends a reset, which the other side reports instead of an end.
impl Drop for Raw {
    fn drop(&mut self) {
        let _ = self.tcp.shutdown(std::net::Shutdown::Write);
        let _ = self.tcp.set_read_timeout(Some(Duration::from_secs(5)));
        let mut chunk = [0u8; 4096];
        while matches!(self.tcp.read(&mut chunk), Ok(n) if n > 0) {}
    }
}

impl Raw {
    pub fn new(tcp: TcpStream) -> Raw {
        tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        tcp.set_write_timeout(Some(LIMIT)).unwrap();
        Raw {
            tcp,
            buf: Vec::new(),
        }
    }

    pub fn send(&mut self, bytes: &[u8]) {
        self.tcp.write_all(bytes).expect("the peer writes");
    }

    fn fill(&mut self, at_least: usize) -> Result<(), Wire> {
        while self.buf.len() < at_least {
            let mut chunk = [0u8; 4096];
            match self.tcp.read(&mut chunk) {
                Ok(0) => return Err(Wire::End),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return Err(Wire::Silent);
                }
                Err(_) => return Err(Wire::End),
            }
        }
        Ok(())
    }

    /// The next frame.
    pub fn read(&mut self) -> Wire {
        match self.try_read() {
            Ok(w) | Err(w) => w,
        }
    }

    fn try_read(&mut self) -> Result<Wire, Wire> {
        self.fill(2)?;
        let (b0, b1) = (self.buf[0], self.buf[1]);
        let masked = b1 & 0x80 != 0;
        let (len_at, len) = match b1 & 0x7F {
            126 => {
                self.fill(4)?;
                (4, u64::from(u16::from_be_bytes([self.buf[2], self.buf[3]])))
            }
            127 => {
                self.fill(10)?;
                let mut n = [0u8; 8];
                n.copy_from_slice(&self.buf[2..10]);
                (10, u64::from_be_bytes(n))
            }
            n => (2, u64::from(n)),
        };
        let head = len_at + if masked { 4 } else { 0 };
        self.fill(head)?;
        let len = usize::try_from(len).expect("a length");
        self.fill(head + len)?;
        let mut payload = self.buf[head..head + len].to_vec();
        if masked {
            let key = [
                self.buf[len_at],
                self.buf[len_at + 1],
                self.buf[len_at + 2],
                self.buf[len_at + 3],
            ];
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= key[i % 4];
            }
        }
        self.buf.drain(..head + len);
        Ok(Wire::Frame {
            fin: b0 & 0x80 != 0,
            opcode: b0 & 0x0F,
            payload,
        })
    }

    /// Reads until the close frame (frames before it, pongs for instance, are skipped) and
    /// returns its code and reason.
    #[track_caller]
    pub fn read_close(&mut self) -> (u16, String) {
        loop {
            match self.read() {
                w @ Wire::Frame { opcode: CLOSE, .. } => return w.close(),
                Wire::Frame { .. } => continue,
                other => panic!("expected a close frame, got {other:?}"),
            }
        }
    }

    /// Whether the peer has closed the stream (nothing more to read), within the time.
    pub fn ended(&mut self) -> bool {
        self.tcp
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        loop {
            let mut chunk = [0u8; 4096];
            match self.tcp.read(&mut chunk) {
                Ok(0) => return true,
                Ok(_) => continue,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return false;
                }
                Err(_) => return true,
            }
        }
    }
}

/// Reads an HTTP head (up to the blank line) from `tcp`; what follows it stays unread only if it
/// arrived in a later segment, so the raw peers write nothing before they have read the head.
pub fn read_head(tcp: &mut TcpStream) -> String {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match tcp.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            other => panic!(
                "the head ended early after {:?}: {other:?}",
                String::from_utf8_lossy(&head)
            ),
        }
    }
    String::from_utf8(head).expect("a head of text")
}

/// The value of header `name` in an HTTP head.
pub fn header_of(head: &str, name: &str) -> Option<String> {
    head.lines().skip(1).find_map(|l| {
        let (n, v) = l.split_once(':')?;
        n.eq_ignore_ascii_case(name).then(|| v.trim().to_string())
    })
}

/// A raw server: accepts one connection on a free loopback port, answers the handshake as a
/// server would (101 with the right accept key), and runs `f` with the stream. Returns the
/// address and the peer's thread.
pub fn raw_server<R: Send + 'static>(
    f: impl FnOnce(Raw) -> R + Send + 'static,
) -> (String, thread::JoinHandle<R>) {
    raw_server_first(Vec::new(), f)
}

/// `raw_server`, with `first` written in the same write as the answer to the handshake: the
/// client has those bytes together with the head, so whatever it does with them does not depend
/// on when they arrive.
pub fn raw_server_first<R: Send + 'static>(
    first: Vec<u8>,
    f: impl FnOnce(Raw) -> R + Send + 'static,
) -> (String, thread::JoinHandle<R>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("binds");
    let addr = listener.local_addr().unwrap().to_string();
    let handle = thread::spawn(move || {
        let (mut tcp, _) = listener.accept().expect("accepts");
        tcp.set_read_timeout(Some(LIMIT)).unwrap();
        let head = read_head(&mut tcp);
        let key = header_of(&head, "sec-websocket-key").expect("a key");
        let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
        let mut answer = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        )
        .into_bytes();
        answer.extend_from_slice(&first);
        tcp.write_all(&answer).unwrap();
        f(Raw::new(tcp))
    });
    (addr, handle)
}

/// A raw client of `addr` (a Colibri server): writes the upgrade request for `path` with a fixed
/// key and reads the answer head. `extra` is more header lines (each ending in CRLF).
pub fn raw_client(addr: &str, path: &str, extra: &str) -> (Raw, String) {
    let mut tcp = TcpStream::connect(addr).expect("connects");
    tcp.set_read_timeout(Some(LIMIT)).unwrap();
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n{extra}\r\n"
    );
    tcp.write_all(request.as_bytes()).unwrap();
    let head = read_head(&mut tcp);
    (Raw::new(tcp), head)
}

/// Runs `source` in a `Vm` on a thread of its own, with `publish(addr)` that sends the address
/// of its server to the test. Returns the address and a channel for the script's end (its output
/// or the error).
pub fn serve(
    caps: &'static [colibri::Cap],
    source: String,
    more: impl FnOnce(&mut colibri::Vm) + Send + 'static,
) -> (String, mpsc::Receiver<Result<String, String>>) {
    let (addr_tx, addr_rx) = mpsc::channel::<String>();
    let (done_tx, done) = mpsc::channel();
    thread::spawn(move || {
        let (mut vm, out) = vm_with(caps);
        vm.register_fn("publish", move |addr: String| {
            let _ = addr_tx.send(addr);
        })
        .unwrap();
        more(&mut vm);
        let result = vm
            .load_source("app/main.colibri", &format!("{PRELUDE}{source}"))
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
    (addr, done)
}

/// What an HTTP request got: the status line, the header lines and the body (by its
/// `Content-Length`), read from `tcp` without waiting for the end of the connection.
pub struct Answer {
    pub head: String,
    pub body: String,
}

impl Answer {
    pub fn status(&self) -> &str {
        self.head.lines().next().unwrap_or("")
    }

    pub fn header(&self, name: &str) -> Option<String> {
        header_of(&self.head, name)
    }
}

pub fn answer_of(tcp: &mut TcpStream) -> Answer {
    let head = read_head(tcp);
    let length: usize = header_of(&head, "content-length")
        .map(|v| v.parse().unwrap())
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    tcp.read_exact(&mut body).expect("the body");
    Answer {
        head,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

/// Sends `request` (a whole HTTP request) on a new connection and reads the answer.
pub fn http(addr: &str, request: &str) -> Answer {
    let mut tcp = TcpStream::connect(addr).expect("connects");
    tcp.set_read_timeout(Some(LIMIT)).unwrap();
    tcp.write_all(request.as_bytes()).unwrap();
    answer_of(&mut tcp)
}
