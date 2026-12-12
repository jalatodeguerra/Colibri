//! `websocket`: WebSocket (RFC 6455) clients and servers on `net` connections.
//!
//! A [`Socket`] wraps a `net.Conn` (plain or TLS) and speaks frames on it. The module has no
//! thread and no wait of its own: a receive is a read of the connection whose probe says "whole
//! frame buffered" (`ws_frame::peek`), a send is one write of one whole frame, so every wait is
//! the connection's own (the poller, the turn queues, `set_timeout`, a cancel that has taken
//! nothing). A connection costs what a `net.Conn` costs, plus the message being received.
//!
//! # What a hostile peer cannot do
//!
//! A frame is judged by its header (`ws_frame::peek`) before its payload is waited for: a length
//! over the frame limit, or over what is left of the message limit, a reserved bit or opcode, a
//! control frame that is long or fragmented, a length that is not in its shortest form, a frame
//! that is masked the wrong way: each is refused at once with the close code that RFC 6455 gives
//! it (1002 protocol error, 1009 too big). The connection reads a payload into room that grows
//! with what arrives (`net`'s reader), so announcing a gigabyte holds one step of memory, and
//! what a message adds up to is reserved against the `Vm`'s memory limit before it is kept.
//! Text is checked as UTF-8 piece by piece as it arrives (1007 at the first bad byte). Each
//! ping is answered with one pong before the next frame is read.
//!
//! # Cancel, timeouts and concurrency
//!
//! `receive` consumes one frame at a time, and a message that is only half there stays in the
//! socket for the next call, so a cancelled or timed-out receive loses nothing. The timeout of
//! `set_timeout` is that of the connection and covers one call as a whole, pings included. A
//! send is one write of one frame, so sends of several coroutines never interleave, and a pong
//! the receiver owes goes out between them. `close` sends the close frame and waits for the peer's,
//! both within the close timeout (a peer that reads nothing cannot hold a close, nor the close
//! frame that ends a failed connection); `abort` ends the connection at once.

use std::any::TypeId;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use colibri_runtime::{
    Bytes, Cap, Ctx, EnumVariantDesc, Error, HostType, IntoColibri, Ref, TypeBuilder, TypeDesc,
    TypeRegistry, TypedError, Value, Vm,
};

use crate::errors::error_kind;
use crate::{needs, plain};

use super::conn::{self, Conn, on_read_with, on_write, on_write_with};
use super::error::Kind as NetKind;
use super::reader::{Probe, delim_probe, take_until};
use super::tls;
use super::tls_api::TlsClient;
use super::turn::Limit;
use super::ws_frame::{
    self as frame, BINARY, CLOSE, CLOSE_TOO_BIG, CLOSE_UTF8, CONTINUATION, Fault, MAX_CONTROL,
    PING, PONG, Peek, Rules, TEXT,
};

error_kind!(
    "websocket",
    /// Why a WebSocket call failed. Failures of the connection itself (a refused connect, a
    /// timeout, a reset, a stream that ended, TLS) are `net.Error`.
    Kind {
        /// The opening handshake failed: the URL is not a `ws` or `wss` URL, the server did not
        /// answer `101 Switching Protocols` or answered wrongly, or the request to a server was
        /// not a WebSocket request.
        Handshake,
        /// The peer broke the protocol (a frame or a message that RFC 6455 does not allow). The
        /// close frame with code 1002 was sent and the connection is finished.
        Protocol,
        /// A frame or a message went over the limit (`set_max_frame`, `set_max_message`). The
        /// close frame with code 1009 was sent and the connection is finished.
        TooBig,
        /// A text message was not UTF-8. The close frame with code 1007 was sent and the
        /// connection is finished.
        InvalidUtf8,
        /// The connection is closed: the close handshake is over, or this end has sent its close
        /// frame, or an earlier failure ended it.
        Closed,
    }
);

/// Default limits: the most one frame and one message may carry (bytes).
const DEFAULT_FRAME: usize = 16 * 1024 * 1024;
const DEFAULT_MESSAGE: usize = 16 * 1024 * 1024;
/// The most a limit may be set to.
const LIMIT_CAP: usize = 1 << 31;
/// The longest head of a handshake either way (the request or the response, with its headers).
const MAX_HEAD: usize = 16 * 1024;
/// How many seconds the opening handshake takes at most by default, and the close handshake.
const DEFAULT_HANDSHAKE_SECONDS: f64 = 30.0;
const DEFAULT_CLOSE_SECONDS: f64 = 5.0;

// ---- the settings ----

#[derive(Clone)]
struct Settings {
    headers: Vec<(String, String)>,
    protocols: Vec<String>,
    tls: Option<Arc<tls::Client>>,
    max_message: usize,
    max_frame: usize,
    handshake_seconds: f64,
    close_seconds: f64,
}

/// What a script sets for a connection: extra headers and subprotocols of a client (or the
/// subprotocols a server supports), the TLS settings of `wss`, the limits, the timeouts of the
/// handshakes.
pub(crate) struct Options {
    settings: Mutex<Settings>,
}

impl Options {
    fn new() -> Options {
        Options {
            settings: Mutex::new(Settings {
                headers: Vec::new(),
                protocols: Vec::new(),
                tls: None,
                max_message: DEFAULT_MESSAGE,
                max_frame: DEFAULT_FRAME,
                handshake_seconds: DEFAULT_HANDSHAKE_SECONDS,
                close_seconds: DEFAULT_CLOSE_SECONDS,
            }),
        }
    }

    fn get(&self) -> Settings {
        self.settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn edit(&self, change: impl FnOnce(&mut Settings)) {
        change(&mut self.settings.lock().unwrap_or_else(PoisonError::into_inner));
    }
}

fn limit_arg(cx: &mut Ctx, what: &str, n: i64) -> usize {
    match usize::try_from(n) {
        Ok(n) if (1..=LIMIT_CAP).contains(&n) => n,
        _ => cx.raise(format!(
            "websocket.Options.{what}: {n} is not a limit (use 1 to {LIMIT_CAP} bytes)"
        )),
    }
}

fn seconds_arg(cx: &mut Ctx, what: &str, seconds: f64) -> f64 {
    if seconds.is_finite() && seconds >= 0.0 {
        seconds
    } else {
        cx.raise(format!(
            "websocket.Options.{what}: {seconds} is not a number of seconds (it must be finite and not negative; 0 means no timeout)"
        ))
    }
}

/// Whether `name` is an HTTP token (a header name or a subprotocol).
fn is_token(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// The headers the handshake sets itself: a script cannot send its own.
const RESERVED: &[&str] = &[
    "host",
    "upgrade",
    "connection",
    "sec-websocket-key",
    "sec-websocket-version",
    "sec-websocket-protocol",
    "sec-websocket-extensions",
    "sec-websocket-accept",
    "content-length",
    "transfer-encoding",
];

impl HostType for Options {
    const NAME: &'static str = "Options";

    fn describe(d: &mut TypeBuilder<Self>) {
        d.show(|_| "<websocket.Options>".to_string());
        // A header of the handshake request (`Authorization`, `Cookie`, `Origin`, ...).
        d.method(
            "add_header",
            ["name", "value"],
            |cx: &mut Ctx, this: &Options, name: String, value: String| {
                if !is_token(&name) {
                    cx.raise(format!(
                        "websocket.Options.add_header: `{name}` is not a header name"
                    ));
                }
                if RESERVED.contains(&name.to_ascii_lowercase().as_str()) {
                    cx.raise(format!(
                        "websocket.Options.add_header: `{name}` is set by the handshake itself (use `add_subprotocol` for subprotocols)"
                    ));
                }
                if value
                    .bytes()
                    .any(|b| b == b'\r' || b == b'\n' || b == 0 || (b < 0x20 && b != b'\t'))
                {
                    cx.raise(
                        "websocket.Options.add_header: a header value cannot hold a line break or a control character"
                            .to_string(),
                    );
                }
                this.edit(|s| s.headers.push((name, value)));
            },
        );
        // A client offers it; a server supports it.
        d.method(
            "add_subprotocol",
            ["name"],
            |cx: &mut Ctx, this: &Options, name: String| {
                if !is_token(&name) {
                    cx.raise(format!(
                        "websocket.Options.add_subprotocol: `{name}` is not a subprotocol name (a token: letters, digits and !#$%&'*+-.^_`|~)"
                    ));
                }
                this.edit(|s| s.protocols.push(name));
            },
        );
        // The trust settings for `wss` (default: the web roots, as `net.tls_client()`).
        d.method(
            "set_tls",
            ["config"],
            |this: &Options, config: Ref<TlsClient>| {
                let client = config.client();
                drop(config);
                this.edit(|s| s.tls = Some(client));
            },
        );
        d.method(
            "set_max_message",
            ["bytes"],
            |cx: &mut Ctx, this: &Options, bytes: i64| {
                let n = limit_arg(cx, "set_max_message", bytes);
                this.edit(|s| s.max_message = n);
            },
        );
        d.method(
            "set_max_frame",
            ["bytes"],
            |cx: &mut Ctx, this: &Options, bytes: i64| {
                let n = limit_arg(cx, "set_max_frame", bytes);
                this.edit(|s| s.max_frame = n);
            },
        );
        d.method(
            "set_handshake_timeout",
            ["seconds"],
            |cx: &mut Ctx, this: &Options, seconds: f64| {
                let s = seconds_arg(cx, "set_handshake_timeout", seconds);
                this.edit(|o| o.handshake_seconds = s);
            },
        );
        d.method(
            "set_close_timeout",
            ["seconds"],
            |cx: &mut Ctx, this: &Options, seconds: f64| {
                let s = seconds_arg(cx, "set_close_timeout", seconds);
                this.edit(|o| o.close_seconds = s);
            },
        );
    }
}

// ---- messages ----

/// What `receive` gives: a text or a binary message, whole.
pub(crate) enum Message {
    Text(String),
    Binary(Vec<u8>),
}

impl IntoColibri for Message {
    fn ty(reg: &mut TypeRegistry) -> TypeDesc {
        let text = <String as IntoColibri>::ty(reg);
        let bytes = <Bytes as IntoColibri>::ty(reg);
        reg.define_data_enum_of(
            TypeId::of::<Message>(),
            "Message",
            vec![
                EnumVariantDesc::positional("Text", vec![text]),
                EnumVariantDesc::positional("Binary", vec![bytes]),
            ],
        )
    }

    fn into_colibri(self, cx: &mut Ctx<'_>) -> Value {
        let (index, payload) = match self {
            Message::Text(t) => (0, vec![t.into_colibri(cx)]),
            Message::Binary(b) => (1, vec![Bytes(b).into_colibri(cx)]),
        };
        cx.new_variant_payload_of(TypeId::of::<Message>(), "Message", index, payload)
    }
}

// ---- the socket ----

#[derive(PartialEq, Eq, Clone, Copy)]
enum Phase {
    Open,
    /// The close handshake is over (or the peer's close frame was answered).
    Finished,
    /// A failure ended it (protocol error, limit): the close frame with the code was sent.
    Failed,
}

struct State {
    phase: Phase,
    sent_close: bool,
    /// The code and reason of the close frame that arrived.
    close: Option<(u16, String)>,
    /// The message being put together: its first opcode (0: none), its bytes so far and how
    /// many of them are known to be valid UTF-8 (text only).
    message_op: u8,
    message: Vec<u8>,
    checked: usize,
    /// The payload of the last ping that has not been answered.
    pong: Option<Vec<u8>>,
}

/// A WebSocket connection, from `websocket.connect`, `websocket.accept` or `websocket.adopt`.
pub(crate) struct Socket {
    conn: Conn,
    client: bool,
    state: Mutex<State>,
    max_message: AtomicUsize,
    max_frame: AtomicUsize,
    close_nanos: AtomicU64,
    subprotocol: String,
    path: String,
    headers: Vec<(String, String)>,
}

impl Socket {
    fn new(conn: Conn, client: bool, settings: &Settings, subprotocol: String) -> Socket {
        Socket {
            conn,
            client,
            state: Mutex::new(State {
                phase: Phase::Open,
                sent_close: false,
                close: None,
                message_op: 0,
                message: Vec::new(),
                checked: 0,
                pong: None,
            }),
            max_message: AtomicUsize::new(settings.max_message),
            max_frame: AtomicUsize::new(settings.max_frame),
            close_nanos: AtomicU64::new(nanos(settings.close_seconds)),
            subprotocol,
            path: String::new(),
            headers: Vec::new(),
        }
    }

    fn st(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn peer(&self) -> &str {
        &self.conn.sh.peer
    }

    fn closed_error(&self, action: &str) -> TypedError {
        let why = match self.st().phase {
            Phase::Open => "this end has sent its close frame",
            Phase::Finished => "the close handshake is over",
            Phase::Failed => "it was ended by a protocol failure or a limit",
        };
        Kind::Closed.error(format!(
            "cannot {action} `{}`: the connection is closed ({why})",
            self.peer()
        ))
    }

    /// Sends one frame, whole, in one write (so no other frame is ever inside it). `limit` is the
    /// deadline of the write (`None`: the connection's timeout, counted from now).
    fn send_frame(
        &self,
        cx: &mut Ctx,
        opcode: u8,
        payload: &[u8],
        limit: Option<Limit>,
    ) -> Result<(), TypedError> {
        let mask = self.client.then(frame::random_key);
        cx.reserve_memory(payload.len() + 14);
        let wire = frame::encode(opcode, payload, mask);
        on_write_with(cx, &self.conn, limit, Bytes(wire))
    }

    /// The deadline of a close made now: the close timeout (`set_close_timeout`), which bounds
    /// the sending of the close frame as well as the wait for the peer's, so a peer that reads
    /// nothing cannot hold a close (or the end of a failed connection) for ever.
    fn close_limit(&self) -> Limit {
        let seconds = Duration::from_nanos(self.close_nanos.load(Ordering::SeqCst));
        Limit {
            deadline: (!seconds.is_zero())
                .then(|| Instant::now().checked_add(seconds))
                .flatten(),
            timeout: seconds,
        }
    }

    /// A data message or a ping: refused once this end has sent its close frame (RFC 6455 5.5.1:
    /// nothing follows a close frame).
    fn send_checked(
        &self,
        cx: &mut Ctx,
        action: &str,
        opcode: u8,
        payload: &[u8],
    ) -> Result<(), TypedError> {
        {
            let st = self.st();
            if st.sent_close || st.phase != Phase::Open {
                drop(st);
                return Err(self.closed_error(action));
            }
        }
        self.send_frame(cx, opcode, payload, None)
    }

    /// Sends the close frame, once, within `limit`. Errors of the write go to the caller.
    fn send_close(
        &self,
        cx: &mut Ctx,
        code: u16,
        reason: &str,
        limit: Limit,
    ) -> Result<(), TypedError> {
        {
            let mut st = self.st();
            if st.sent_close {
                return Ok(());
            }
            st.sent_close = true;
        }
        // A write that is cancelled or fails before the frame is out leaves no close sent.
        struct Unsent<'a>(&'a Socket, bool);
        impl Drop for Unsent<'_> {
            fn drop(&mut self) {
                if !self.1 {
                    self.0.st().sent_close = false;
                }
            }
        }
        let mut guard = Unsent(self, false);
        let mut body = Vec::with_capacity(2 + reason.len());
        if code != frame::CLOSE_NO_STATUS {
            body.extend_from_slice(&code.to_be_bytes());
            body.extend_from_slice(reason.as_bytes());
        }
        let sent = self.send_frame(cx, CLOSE, &body, Some(limit));
        guard.1 = sent.is_ok();
        sent
    }

    /// Ends the connection after a failure: the close frame with the fault's code (best effort),
    /// the writing end shut, and the error for the caller.
    fn fail(&self, cx: &mut Ctx, fault: Fault) -> TypedError {
        {
            self.st().phase = Phase::Failed;
        }
        let mut reason = fault.why.clone();
        // A close reason has at most 123 bytes; ours are short, but cut at a character anyway.
        while reason.len() > 123 {
            reason.pop();
        }
        let sent = self
            .send_close(cx, fault.code, &reason, self.close_limit())
            .is_ok();
        if sent {
            let _ = self.conn.sh.end_writing(cx);
        } else {
            // The close frame did not go out in time (a peer that reads nothing): the
            // connection ends without it.
            self.conn.sh.close();
        }
        let kind = match fault.code {
            CLOSE_TOO_BIG => Kind::TooBig,
            CLOSE_UTF8 => Kind::InvalidUtf8,
            _ => Kind::Protocol,
        };
        kind.error(format!(
            "`{}` broke the WebSocket protocol: {} (close code {} {}; the connection is finished)",
            self.peer(),
            fault.why,
            fault.code,
            if sent {
                "sent"
            } else {
                "not sent: the peer did not take it within the close timeout"
            }
        ))
    }

    /// Reads the next whole frame (or the fault that its header is). The deadline is the one
    /// the caller gives, so that a receive that steps over pings has one deadline in all.
    fn read_frame(&self, cx: &mut Ctx, limit: Limit, rules: Rules) -> Result<Got, TypedError> {
        let peer = self.peer().to_string();
        on_read_with(
            cx,
            &self.conn,
            Some(limit),
            move |r| match frame::peek(r.available(), rules) {
                Peek::Whole(_) | Peek::Bad(_) => Probe::Ready,
                Peek::More(n) => {
                    if r.eof {
                        let have = r.available().len();
                        Probe::Failed(NetKind::UnexpectedEnd.error(format!(
                            "cannot read from `{peer}`: the connection ended {} without a close frame",
                            if have == 0 {
                                "between frames".to_string()
                            } else {
                                format!("in the middle of a frame (after {have} bytes of it)")
                            }
                        )))
                    } else {
                        Probe::Pending(n)
                    }
                }
            },
            move |r| {
                match frame::peek(r.available(), rules) {
                Peek::Whole(h) => {
                    let _ = r.take(h.head_len);
                    let mut payload = r.take(h.payload);
                    if let Some(key) = h.mask {
                        frame::mask(&mut payload, key);
                    }
                    Ok(Got::Frame(h.fin, h.opcode, payload))
                }
                Peek::Bad(fault) => Ok(Got::Bad(fault)),
                Peek::More(_) => Err(NetKind::Other.error(
                    "cannot read a WebSocket frame: the buffered data is gone (a bug in `websocket`)",
                )),
            }
            },
        )
    }

    fn rules(&self, room: usize) -> Rules {
        Rules {
            client: self.client,
            max_frame: self.max_frame.load(Ordering::SeqCst),
            room,
        }
    }

    /// Sends the pong that a ping is owed, if one is, within the receive's deadline.
    fn flush_pong(&self, cx: &mut Ctx, limit: Limit) -> Result<(), TypedError> {
        let owed = {
            let mut st = self.st();
            if st.sent_close || st.phase != Phase::Open {
                st.pong = None;
                None
            } else {
                st.pong.take()
            }
        };
        match owed {
            Some(data) => self.send_frame(cx, PONG, &data, Some(limit)),
            None => Ok(()),
        }
    }

    /// The next message, or `None` when the peer's close frame ended the connection.
    fn receive(&self, cx: &mut Ctx) -> Result<Option<Message>, TypedError> {
        let limit = self.conn.sh.limit();
        let mut first = true;
        loop {
            {
                let st = self.st();
                match st.phase {
                    Phase::Open => {}
                    Phase::Finished => return Ok(None),
                    Phase::Failed => {
                        drop(st);
                        return Err(self.closed_error("read from"));
                    }
                }
            }
            // A frame that is no message (a ping, a pong, a piece of a message) does not start
            // the time over: a peer that keeps them coming faster than they are read would
            // otherwise never let a receive time out, since a read that finds a whole frame
            // buffered returns before it looks at the clock. What is owed (a pong, the message
            // so far) stays for the next call.
            if !first && limit.late() {
                return Err(self.conn.sh.timeout_error(limit, "read from", None));
            }
            first = false;
            self.flush_pong(cx, limit)?;
            let room = {
                let st = self.st();
                self.max_message
                    .load(Ordering::SeqCst)
                    .saturating_sub(st.message.len())
            };
            let got = self.read_frame(cx, limit, self.rules(room))?;
            let (fin, opcode, payload) = match got {
                Got::Frame(fin, opcode, payload) => (fin, opcode, payload),
                Got::Bad(fault) => return Err(self.fail(cx, fault)),
            };
            match opcode {
                PING => {
                    self.st().pong = Some(payload);
                }
                PONG => {}
                CLOSE => return self.peer_closed(cx, &payload),
                _ => {
                    if let Some(message) = self.data_frame(cx, fin, opcode, payload)? {
                        return Ok(Some(message));
                    }
                }
            }
        }
    }

    /// The peer's close frame: answered with the same code, and the connection ended.
    fn peer_closed(&self, cx: &mut Ctx, payload: &[u8]) -> Result<Option<Message>, TypedError> {
        let (code, reason) = match frame::parse_close(payload) {
            Ok(closing) => closing,
            Err(fault) => return Err(self.fail(cx, fault)),
        };
        let answer = {
            let mut st = self.st();
            st.close = Some((code, reason));
            st.phase = Phase::Finished;
            !st.sent_close
        };
        if answer {
            // The answer carries the code the peer sent (RFC 6455 5.5.1); a peer that sent none
            // gets none. A failure to send it changes nothing: the connection ends either way.
            let _ = self.send_close(cx, code, "", self.close_limit());
        }
        self.conn.sh.close();
        Ok(None)
    }

    /// A text, binary or continuation frame: put into the message. The message when this frame
    /// ends it.
    fn data_frame(
        &self,
        cx: &mut Ctx,
        fin: bool,
        opcode: u8,
        payload: Vec<u8>,
    ) -> Result<Option<Message>, TypedError> {
        let mut st = self.st();
        if opcode == CONTINUATION {
            if st.message_op == 0 {
                drop(st);
                return Err(self.fail(
                    cx,
                    Fault::protocol("a continuation frame comes with no message begun"),
                ));
            }
        } else if st.message_op != 0 {
            drop(st);
            return Err(self.fail(
                cx,
                Fault::protocol("a new message begins before the one before it ended"),
            ));
        } else {
            st.message_op = opcode;
        }
        if st.message.is_empty() {
            st.message = payload;
        } else {
            // The frame is already held, and so is the message so far: both are counted.
            let extra = payload.len();
            drop(st);
            cx.reserve_memory(extra);
            st = self.st();
            st.message.extend_from_slice(&payload);
        }
        if st.message_op == TEXT {
            let from = st.checked;
            match frame::utf8_upto(&st.message, from, fin) {
                Ok(upto) => st.checked = upto,
                Err(()) => {
                    drop(st);
                    return Err(self.fail(
                        cx,
                        Fault {
                            code: CLOSE_UTF8,
                            why: "a text message is not UTF-8".to_string(),
                        },
                    ));
                }
            }
        }
        if !fin {
            return Ok(None);
        }
        let op = st.message_op;
        let bytes = std::mem::take(&mut st.message);
        st.message_op = 0;
        st.checked = 0;
        drop(st);
        if op == TEXT {
            match String::from_utf8(bytes) {
                Ok(text) => Ok(Some(Message::Text(text))),
                // `utf8_upto` said the whole text is valid.
                Err(_) => Err(self.fail(
                    cx,
                    Fault {
                        code: CLOSE_UTF8,
                        why: "a text message is not UTF-8".to_string(),
                    },
                )),
            }
        } else {
            Ok(Some(Message::Binary(bytes)))
        }
    }

    /// The close handshake from this end: the close frame, then what the peer still sends is
    /// read and thrown away until its close frame (or the end of the stream, or the close
    /// timeout), and the connection is closed.
    fn close_handshake(&self, cx: &mut Ctx, code: u16, reason: &str) -> Result<(), TypedError> {
        if self.st().phase != Phase::Open {
            return Ok(());
        }
        // One deadline for the whole close: the frame going out, and the peer's coming back.
        let limit = self.close_limit();
        let result = self.send_close(cx, code, reason, limit);
        if result.is_ok() {
            // Frames are read under the frame limit alone: nothing of them is kept.
            let rules = self.rules(self.max_frame.load(Ordering::SeqCst));
            while self.st().phase == Phase::Open {
                match self.read_frame(cx, limit, rules) {
                    Ok(Got::Frame(_, CLOSE, payload)) => {
                        let mut st = self.st();
                        st.close = frame::parse_close(&payload).ok();
                        st.phase = Phase::Finished;
                    }
                    Ok(Got::Frame(..)) => {}
                    // The peer broke the rules, ended the stream, or took too long: it is over.
                    Ok(Got::Bad(_)) | Err(_) => break,
                }
            }
        }
        {
            let mut st = self.st();
            if st.phase == Phase::Open {
                st.phase = Phase::Finished;
            }
        }
        self.conn.sh.close();
        result
    }
}

/// What a frame read gave.
enum Got {
    Frame(bool, u8, Vec<u8>),
    Bad(Fault),
}

fn nanos(seconds: f64) -> u64 {
    Duration::try_from_secs_f64(seconds)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

impl HostType for Socket {
    const NAME: &'static str = "Socket";

    fn describe(d: &mut TypeBuilder<Self>) {
        d.show(|s| {
            format!(
                "<websocket.Socket {} -> {}>",
                s.conn.sh.local, s.conn.sh.peer
            )
        });
        // The next message, whole (fragments are put together). `none` when the peer closed the
        // connection with a close frame, which has been answered: `close_code` and `close_reason`
        // say what it carried. Pings are answered here and never shown.
        d.method("receive", [], |cx: &mut Ctx, this: &Socket| {
            this.receive(cx)
        });
        d.method(
            "send_text",
            ["text"],
            |cx: &mut Ctx, this: &Socket, text: String| {
                this.send_checked(cx, "write to", TEXT, text.as_bytes())
            },
        );
        d.method(
            "send_bytes",
            ["data"],
            |cx: &mut Ctx, this: &Socket, data: Bytes| {
                this.send_checked(cx, "write to", BINARY, &data.0)
            },
        );
        d.method("ping", ["data"], |cx: &mut Ctx, this: &Socket, data: Bytes| {
            if data.0.len() > MAX_CONTROL {
                cx.raise(format!(
                    "websocket.Socket.ping: {} bytes is too much for a ping (at most {MAX_CONTROL})",
                    data.0.len()
                ));
            }
            this.send_checked(cx, "write to", PING, &data.0)
        });
        d.method(
            "close",
            ["code", "reason"],
            |cx: &mut Ctx, this: &Socket, code: i64, reason: String| {
                if !frame::valid_sent_code(code) {
                    cx.raise(format!(
                        "websocket.Socket.close: {code} is not a close code that can be sent (use 1000 for a normal close, 1001 to 1003 and 1007 to 1014 as RFC 6455 defines them, or 3000 to 4999 for your own)"
                    ));
                }
                if reason.len() > 123 {
                    cx.raise(format!(
                        "websocket.Socket.close: the reason has {} bytes, and at most 123 fit in a close frame",
                        reason.len()
                    ));
                }
                this.close_handshake(cx, code as u16, &reason)
            },
        );
        d.method("abort", [], |this: &Socket| {
            {
                let mut st = this.st();
                if st.phase == Phase::Open {
                    st.phase = Phase::Failed;
                }
            }
            this.conn.sh.close();
        });
        d.method("set_timeout", ["seconds"], |cx: &mut Ctx, this: &Socket, seconds: f64| {
            if !seconds.is_finite() || seconds < 0.0 {
                cx.raise(format!(
                    "websocket.Socket.set_timeout: {seconds} is not a number of seconds (it must be finite and not negative; 0 means no timeout)"
                ));
            }
            let ns = nanos(seconds);
            let ns = if seconds > 0.0 { ns.max(1) } else { 0 };
            this.conn.sh.timeout_ns.store(ns, Ordering::SeqCst);
        });
        d.method(
            "set_max_message",
            ["bytes"],
            |cx: &mut Ctx, this: &Socket, bytes: i64| {
                let n = limit_arg(cx, "set_max_message", bytes);
                this.max_message.store(n, Ordering::SeqCst);
            },
        );
        d.method(
            "set_max_frame",
            ["bytes"],
            |cx: &mut Ctx, this: &Socket, bytes: i64| {
                let n = limit_arg(cx, "set_max_frame", bytes);
                this.max_frame.store(n, Ordering::SeqCst);
            },
        );
        // The subprotocol the handshake agreed on; "" when there is none.
        d.method("subprotocol", [], |this: &Socket| this.subprotocol.clone());
        // The close code of the peer's close frame; 1005 when it carried none; `none` before.
        d.method("close_code", [], |this: &Socket| {
            this.st().close.as_ref().map(|(code, _)| i64::from(*code))
        });
        d.method("close_reason", [], |this: &Socket| {
            this.st()
                .close
                .as_ref()
                .map(|(_, reason)| reason.clone())
                .unwrap_or_default()
        });
        // Whether messages can still be sent: no close frame sent or received, nothing failed.
        d.method("is_open", [], |this: &Socket| {
            let st = this.st();
            st.phase == Phase::Open && !st.sent_close
        });
        // `accept` only: the request target and the header of the handshake request.
        d.method("path", [], |this: &Socket| this.path.clone());
        d.method("header", ["name"], |this: &Socket, name: String| {
            let name = name.to_ascii_lowercase();
            let found: Vec<&str> = this
                .headers
                .iter()
                .filter(|(n, _)| *n == name)
                .map(|(_, v)| v.as_str())
                .collect();
            (!found.is_empty()).then(|| found.join(", "))
        });
        d.method("peer_addr", [], |this: &Socket| this.conn.sh.peer.clone());
        d.method("local_addr", [], |this: &Socket| this.conn.sh.local.clone());
    }
}

// ---- the opening handshake ----

/// The heads of both sides: the first line, and the fields (names in lower case, repeated fields
/// joined with `, `).
struct Head {
    first: String,
    fields: Vec<(String, String)>,
}

impl Head {
    fn get(&self, name: &str) -> Option<String> {
        let found: Vec<&str> = self
            .fields
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
            .collect();
        (!found.is_empty()).then(|| found.join(", "))
    }
}

fn parse_head(bytes: &[u8]) -> Result<Head, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "the head is not text".to_string())?;
    if text.contains(['\0']) {
        return Err("the head holds a NUL".to_string());
    }
    let mut lines = text.split("\r\n");
    let first = lines.next().unwrap_or("").to_string();
    let mut fields = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if line.starts_with([' ', '\t']) {
            return Err("a header line is folded (obsolete line folding)".to_string());
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(format!("`{}` is not a header line", shown(line)));
        };
        if !is_token(name) {
            return Err(format!("`{}` is not a header name", shown(name)));
        }
        fields.push((
            name.to_ascii_lowercase(),
            value.trim_matches([' ', '\t']).to_string(),
        ));
    }
    Ok(Head { first, fields })
}

/// Text from the network, cut and made printable for a message.
fn shown(text: &str) -> String {
    text.chars()
        .take(100)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// Whether the comma-separated `list` has `token` (compared without regard to case).
fn has_token(list: &str, token: &str) -> bool {
    list.split(',')
        .any(|t| t.trim().eq_ignore_ascii_case(token))
}

/// Reads up to the end of a head, from `conn`: the bytes without the blank line.
fn read_head(cx: &mut Ctx, conn: &Conn, what: &str) -> Result<Vec<u8>, TypedError> {
    let peer = conn.sh.peer.clone();
    let (a, b) = (peer.clone(), peer);
    let got = on_read_with(
        cx,
        conn,
        None,
        move |r| delim_probe(r, b"\r\n\r\n", MAX_HEAD, &a),
        move |r| take_until(r, b"\r\n\r\n", MAX_HEAD, &b),
    );
    match got {
        Ok(Some(head)) => Ok(head.0),
        Ok(None) => {
            Err(NetKind::UnexpectedEnd.error(format!("the connection ended before {what} came")))
        }
        Err(e) => Err(e),
    }
}

/// Sets the connection's timeout for the length of the handshake and puts the old one back.
struct Timeout<'a> {
    conn: &'a Conn,
    before: u64,
}

impl<'a> Timeout<'a> {
    fn set(conn: &'a Conn, seconds: f64) -> Timeout<'a> {
        let ns = if seconds > 0.0 {
            nanos(seconds).max(1)
        } else {
            0
        };
        Timeout {
            conn,
            before: conn.sh.timeout_ns.swap(ns, Ordering::SeqCst),
        }
    }
}

impl Drop for Timeout<'_> {
    fn drop(&mut self) {
        self.conn.sh.timeout_ns.store(self.before, Ordering::SeqCst);
    }
}

fn handshake_error(message: impl Into<String>) -> TypedError {
    Kind::Handshake.error(message)
}

/// A `ws` or `wss` URL taken apart.
#[derive(Debug, PartialEq, Eq)]
struct Target {
    secure: bool,
    /// `host:port` as `net.connect` takes it (an IPv6 host in brackets).
    addr: String,
    /// The `Host` header.
    host: String,
    /// The request target: path and query.
    path: String,
}

fn parse_url(url: &str) -> Result<Target, TypedError> {
    let bad =
        |why: &str| handshake_error(format!("`{}` is not a WebSocket URL: {why}", shown(url)));
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err(bad(
            "it has no scheme (use `ws://host/path` or `wss://host/path`)",
        ));
    };
    let secure = match scheme.to_ascii_lowercase().as_str() {
        "ws" => false,
        "wss" => true,
        _ => return Err(bad("the scheme is not `ws` or `wss`")),
    };
    if rest.contains('#') {
        return Err(bad("a WebSocket URL has no fragment"));
    }
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    if authority.contains('@') {
        return Err(bad(
            "it has user information (send credentials in a header with `add_header`)",
        ));
    }
    let default_port: u16 = if secure { 443 } else { 80 };
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let Some((v6, after)) = inner.split_once(']') else {
            return Err(bad("the IPv6 address has no closing bracket"));
        };
        let port = match after.strip_prefix(':') {
            Some(p) => Some(p),
            None if after.is_empty() => None,
            None => return Err(bad("text follows the IPv6 address")),
        };
        (format!("[{v6}]"), port)
    } else {
        match authority.rsplit_once(':') {
            // `host:80:90`, or an IPv6 address without its brackets.
            Some((h, _)) if h.contains(':') => {
                return Err(bad(
                    "the host holds a `:` (an IPv6 address goes in brackets: `ws://[::1]:8080/`)",
                ));
            }
            Some((h, p)) => (h.to_string(), Some(p)),
            None => (authority.to_string(), None),
        }
    };
    if host.is_empty() || host == "[]" {
        return Err(bad("it has no host"));
    }
    if host.bytes().any(|b| b <= b' ' || b >= 0x7F || b == b'\\') {
        return Err(bad(
            "the host holds a space, a control character or a character outside ASCII",
        ));
    }
    let port = match port {
        None => default_port,
        Some(p) => match p.parse::<u16>() {
            Ok(n) if n > 0 && p.bytes().all(|b| b.is_ascii_digit()) => n,
            _ => return Err(bad("the port is not a number from 1 to 65535")),
        },
    };
    let path = if tail.is_empty() {
        "/".to_string()
    } else if tail.starts_with('?') {
        format!("/{tail}")
    } else {
        tail.to_string()
    };
    if path.bytes().any(|b| b <= b' ' || b >= 0x7F) {
        return Err(bad(
            "the path or query holds a space, a control character or a character outside ASCII (percent-encode it)",
        ));
    }
    let host_header = if port == default_port {
        host.clone()
    } else {
        format!("{host}:{port}")
    };
    Ok(Target {
        secure,
        addr: format!("{host}:{port}"),
        host: host_header,
        path,
    })
}

fn connect(cx: &mut Ctx, url: &str, settings: &Settings) -> Result<Socket, TypedError> {
    let target = parse_url(url)?;
    let timeout = (settings.handshake_seconds > 0.0)
        .then(|| Duration::try_from_secs_f64(settings.handshake_seconds).ok())
        .flatten();
    let conn = if target.secure {
        let client = match &settings.tls {
            Some(c) => Arc::clone(c),
            None => Arc::new(tls::Client::new()),
        };
        conn::connect_tls(cx, target.addr.clone(), &client, timeout)?
    } else {
        conn::connect(cx, target.addr.clone(), timeout)?
    };
    match open(cx, conn, &target, settings) {
        Ok(socket) => Ok(socket),
        Err((conn, e)) => {
            conn.sh.close();
            Err(e)
        }
    }
}

/// The request and the answer, on a connection that is up. A failure gives the connection back
/// to be closed.
fn open(
    cx: &mut Ctx,
    conn: Conn,
    target: &Target,
    settings: &Settings,
) -> Result<Socket, (Conn, TypedError)> {
    let key = frame::new_handshake_key();
    let mut request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n",
        target.path, target.host
    );
    if !settings.protocols.is_empty() {
        request.push_str(&format!(
            "Sec-WebSocket-Protocol: {}\r\n",
            settings.protocols.join(", ")
        ));
    }
    for (name, value) in &settings.headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    let answered = {
        let _timeout = Timeout::set(&conn, settings.handshake_seconds);
        on_write(cx, &conn, Bytes(request.into_bytes()))
            .and_then(|()| read_head(cx, &conn, "the server's answer"))
    };
    let head = match answered {
        Ok(head) => head,
        Err(e) => return Err((conn, e)),
    };
    match check_answer(&head, &key, settings) {
        Ok(protocol) => Ok(Socket::new(conn, true, settings, protocol)),
        Err(e) => Err((conn, e)),
    }
}

/// Whether the server's answer accepts the upgrade; the subprotocol it chose ("" for none).
fn check_answer(head: &[u8], key: &str, settings: &Settings) -> Result<String, TypedError> {
    let head = parse_head(head)
        .map_err(|why| handshake_error(format!("the server's answer is not valid: {why}")))?;
    let mut status = head.first.splitn(3, ' ');
    let (version, code) = (status.next().unwrap_or(""), status.next().unwrap_or(""));
    if !version.starts_with("HTTP/1.") || code != "101" {
        let note = match code.chars().next() {
            Some('3') => " (redirects are not followed: connect to the `Location` yourself)",
            Some('4') if code == "401" || code == "403" => {
                " (the server wants credentials or refuses this client: see `add_header`)"
            }
            _ => "",
        };
        return Err(handshake_error(format!(
            "the server did not switch protocols: it answered `{}`{note}",
            shown(&head.first)
        )));
    }
    let wrong = |what: &str| handshake_error(format!("the server's answer is wrong: {what}"));
    if !head
        .get("upgrade")
        .is_some_and(|v| has_token(&v, "websocket"))
    {
        return Err(wrong("no `Upgrade: websocket`"));
    }
    if !head
        .get("connection")
        .is_some_and(|v| has_token(&v, "upgrade"))
    {
        return Err(wrong("no `Connection: Upgrade`"));
    }
    if head.get("sec-websocket-accept").as_deref() != Some(frame::accept_key(key).as_str()) {
        return Err(wrong(
            "`Sec-WebSocket-Accept` is missing or is not the one for this request's key (is this a WebSocket server?)",
        ));
    }
    if head
        .get("sec-websocket-extensions")
        .is_some_and(|v| !v.is_empty())
    {
        return Err(wrong(
            "it chose an extension, and none was offered (this module has no permessage-deflate)",
        ));
    }
    match head.get("sec-websocket-protocol") {
        None => Ok(String::new()),
        Some(chosen) => {
            if settings.protocols.contains(&chosen) {
                Ok(chosen)
            } else {
                Err(wrong(&format!(
                    "it chose the subprotocol `{}`, which was not offered",
                    shown(&chosen)
                )))
            }
        }
    }
}

/// What a server answers to a request to upgrade: the `Sec-WebSocket-Accept` value and the
/// subprotocol it chooses ("" for none: the first of the client's offers that `supported` has).
/// `Err` says what is wrong with the request.
fn negotiate(
    upgrade: &str,
    connection: &str,
    key: &str,
    version: &str,
    offered: &str,
    supported: &[String],
) -> Result<(String, String), String> {
    if !has_token(upgrade, "websocket") {
        return Err("the request has no `Upgrade: websocket`".to_string());
    }
    if !has_token(connection, "upgrade") {
        return Err("the request has no `Connection: Upgrade`".to_string());
    }
    if version.trim() != "13" {
        return Err(format!(
            "the request's `Sec-WebSocket-Version` is `{}`, and only 13 is spoken",
            shown(version)
        ));
    }
    let key = key.trim();
    if !frame::valid_key(key) {
        return Err(
            "the request's `Sec-WebSocket-Key` is missing or is not the base64 of 16 bytes"
                .to_string(),
        );
    }
    let protocol = offered
        .split(',')
        .map(str::trim)
        .find(|o| !o.is_empty() && supported.iter().any(|s| s == o))
        .unwrap_or("")
        .to_string();
    Ok((frame::accept_key(key), protocol))
}

/// `accept`: the request is read from `conn`, answered, and the connection becomes a socket.
fn accept(cx: &mut Ctx, conn: Conn, settings: &Settings) -> Result<Socket, TypedError> {
    let bytes = {
        let _timeout = Timeout::set(&conn, settings.handshake_seconds);
        read_head(cx, &conn, "the request")?
    };
    let refuse = |cx: &mut Ctx, conn: &Conn, status: &str, why: &str, version_header: bool| {
        let mut body = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n",
            why.len() + 1
        );
        if version_header {
            body.push_str("Sec-WebSocket-Version: 13\r\n");
        }
        body.push_str("\r\n");
        body.push_str(why);
        body.push('\n');
        let _timeout = Timeout::set(conn, settings.handshake_seconds);
        let _ = on_write(cx, conn, Bytes(body.into_bytes()));
        let _ = conn.sh.end_writing(cx);
        handshake_error(format!(
            "refused a request that is not a WebSocket upgrade: {why}"
        ))
    };
    let head = match parse_head(&bytes) {
        Ok(head) => head,
        Err(why) => return Err(refuse(cx, &conn, "400 Bad Request", &why, false)),
    };
    let mut parts = head.first.splitn(3, ' ');
    let (method, target, version) = (
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
    );
    if method != "GET" || version != "HTTP/1.1" || target.is_empty() {
        return Err(refuse(
            cx,
            &conn,
            "400 Bad Request",
            "a WebSocket request is `GET <target> HTTP/1.1`",
            false,
        ));
    }
    // What follows the head is read as the client's frames: a body would be taken for them.
    if head.get("transfer-encoding").is_some()
        || head.get("content-length").is_some_and(|v| v.trim() != "0")
    {
        return Err(refuse(
            cx,
            &conn,
            "400 Bad Request",
            "a WebSocket upgrade request has no body",
            false,
        ));
    }
    let field = |name: &str| head.get(name).unwrap_or_default();
    match negotiate(
        &field("upgrade"),
        &field("connection"),
        &field("sec-websocket-key"),
        &field("sec-websocket-version"),
        &field("sec-websocket-protocol"),
        &settings.protocols,
    ) {
        Ok((accepted, protocol)) => {
            let mut reply = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accepted}\r\n"
            );
            if !protocol.is_empty() {
                reply.push_str(&format!("Sec-WebSocket-Protocol: {protocol}\r\n"));
            }
            reply.push_str("\r\n");
            {
                let _timeout = Timeout::set(&conn, settings.handshake_seconds);
                on_write(cx, &conn, Bytes(reply.into_bytes()))?;
            }
            let mut socket = Socket::new(conn, false, settings, protocol);
            socket.path = target.to_string();
            socket.headers = head.fields;
            Ok(socket)
        }
        Err(why) => {
            let wrong_version = field("sec-websocket-version").trim() != "13"
                && head.get("sec-websocket-version").is_some();
            let status = if wrong_version {
                "426 Upgrade Required"
            } else {
                "400 Bad Request"
            };
            Err(refuse(cx, &conn, status, &why, wrong_version))
        }
    }
}

// ---- registration ----

pub(crate) fn register(vm: &mut Vm) -> Result<(), Error> {
    Kind::declare(vm)?;
    let mut m = vm.std_module("websocket");
    // The signatures name `net.Conn` and `net.TlsClient`.
    m.uses("std.net")?;
    m.register_type::<Message>()?;
    m.register_type::<Options>()?;
    m.register_type::<Socket>()?;
    // The settings of a connection; the defaults are what `connect` uses.
    plain(m.register_fn_named("options", [], Options::new))?;
    // Opens a WebSocket to a `ws://` or `wss://` URL: connects, makes the handshake, and gives
    // the socket. `wss` checks the certificate as `net.connect_tls` does.
    needs(
        Cap::Net,
        m.register_fn_named("connect", ["url"], |cx: &mut Ctx, url: String| {
            connect(cx, &url, &Options::new().get())
        }),
    )?;
    needs(
        Cap::Net,
        m.register_fn_named(
            "connect_with",
            ["url", "options"],
            |cx: &mut Ctx, url: String, options: Ref<Options>| {
                let settings = options.get();
                drop(options);
                connect(cx, &url, &settings)
            },
        ),
    )?;
    // Serves the opening handshake on a connection that nothing has read yet: reads the request,
    // answers 101 (or an error status), and gives the socket.
    plain(m.register_fn_named(
        "accept",
        ["conn", "options"],
        |cx: &mut Ctx, conn: Ref<conn::Conn>, options: Ref<Options>| {
            let settings = options.get();
            drop(options);
            let conn = Conn {
                sh: Arc::clone(&conn.sh),
            };
            accept(cx, conn, &settings)
        },
    ))?;
    // What a server that has read the request itself (httpd) needs to answer it.
    plain(m.register_fn_named(
        "negotiate",
        [
            "upgrade",
            "connection",
            "key",
            "version",
            "protocols",
            "options",
        ],
        |upgrade: String,
         connection: String,
         key: String,
         version: String,
         protocols: String,
         options: Ref<Options>| {
            let supported = options.get().protocols;
            drop(options);
            negotiate(
                &upgrade,
                &connection,
                &key,
                &version,
                &protocols,
                &supported,
            )
            .map_err(handshake_error)
        },
    ))?;
    // The socket of a connection whose handshake was answered by the caller.
    plain(m.register_fn_named(
        "adopt",
        ["conn", "options", "subprotocol"],
        |conn: Ref<conn::Conn>, options: Ref<Options>, subprotocol: String| {
            let settings = options.get();
            drop(options);
            Socket::new(
                Conn {
                    sh: Arc::clone(&conn.sh),
                },
                false,
                &settings,
                subprotocol,
            )
        },
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_taken_apart() {
        let t = parse_url("ws://example.com/chat?room=1").unwrap();
        assert_eq!(
            t,
            Target {
                secure: false,
                addr: "example.com:80".into(),
                host: "example.com".into(),
                path: "/chat?room=1".into(),
            }
        );
        let t = parse_url("WSS://example.com:8443").unwrap();
        assert!(t.secure);
        assert_eq!(t.addr, "example.com:8443");
        assert_eq!(t.host, "example.com:8443");
        assert_eq!(t.path, "/");
        let t = parse_url("wss://[::1]/x").unwrap();
        assert_eq!((t.addr.as_str(), t.host.as_str()), ("[::1]:443", "[::1]"));
        let t = parse_url("ws://127.0.0.1:9?a=b").unwrap();
        assert_eq!(t.path, "/?a=b");
        for bad in [
            "http://example.com/",
            "example.com",
            "ws://",
            "ws://user:pw@host/",
            "ws://host:0/",
            "ws://host:99999/",
            "ws://host:12a/",
            "ws://host/a b",
            "ws://host/a#frag",
            "ws://[::1/x",
            "ws://::1/x",
            "ws://host:80:90/",
            "ws://ho st/",
            "ws://host/é",
        ] {
            assert!(parse_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_server_picks_the_first_offered_subprotocol_it_supports() {
        let supported = vec!["b".to_string(), "c".to_string()];
        let ok = |offered: &str| {
            negotiate(
                "WebSocket",
                "keep-alive, Upgrade",
                "dGhlIHNhbXBsZSBub25jZQ==",
                "13",
                offered,
                &supported,
            )
            .unwrap()
        };
        assert_eq!(ok("a, c, b").1, "c");
        assert_eq!(ok("a").1, "");
        assert_eq!(ok("").1, "");
        assert_eq!(ok("b").0, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        let bad = |u: &str, c: &str, k: &str, v: &str| negotiate(u, c, k, v, "", &[]).is_err();
        assert!(bad("h2c", "Upgrade", "dGhlIHNhbXBsZSBub25jZQ==", "13"));
        assert!(bad("websocket", "close", "dGhlIHNhbXBsZSBub25jZQ==", "13"));
        assert!(bad("websocket", "Upgrade", "short", "13"));
        assert!(bad("websocket", "Upgrade", "dGhlIHNhbXBsZSBub25jZQ==", "8"));
    }
}
